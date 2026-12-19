//! Native Windows DXGI Desktop Duplication (`IDXGIOutput6::DuplicateOutput1`) + D3D11 GPU
//! pipeline ported directly from 2cord's `capture/gpu.rs` & `capture/hdr.rs`:
//! - ZERO Windows 10 yellow capture border (never uses Windows.Graphics.Capture)
//! - Clean transparent hardware cursor compositing (alpha + invert passes; ZERO black/white box!)
//! - Exact 2cord scRGB 16-bit float HDR -> SDR hue-preserving tone-mapper
//! - Direct GPU crop + rotation + BT.709 limited-range NV12 atlas -> raw NV12 pipe to FFmpeg.

use crate::monitors::CaptureTarget;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[cfg(windows)]
mod win_impl {
    use super::*;
    use std::collections::HashMap;
    use windows::core::{Interface, PCSTR};
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
    use windows::Win32::Graphics::Direct3D::{
        ID3DBlob, D3D_DRIVER_TYPE_UNKNOWN, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
        D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP,
    };
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT,
        DXGI_FORMAT_R8_UNORM, DXGI_MODE_ROTATION, DXGI_MODE_ROTATION_ROTATE180,
        DXGI_MODE_ROTATION_ROTATE270, DXGI_MODE_ROTATION_ROTATE90, DXGI_SAMPLE_DESC,
    };
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, IDXGIAdapter, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1,
        IDXGIOutput6, IDXGIOutputDuplication, IDXGIResource, DXGI_ERROR_WAIT_TIMEOUT,
        DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_POINTER_SHAPE_INFO,
        DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME,
        DXGI_OUTPUT_DESC,
    };

    const HLSL: &str = r#"
Texture2D src : register(t0);
Texture2D<float4> outTex : register(t1);
SamplerState smp : register(s0);
cbuffer P : register(b0) { float sdrScale; float peak; float knee; float mode; float4 uvRect; float4 rot; float2 rotOff; float flipY; float padP; };
struct V { float4 pos : SV_Position; float2 uv : TEXCOORD0; };
V vs(uint id : SV_VertexID) { V o; o.uv = float2((id << 1) & 2, id & 2); o.pos = float4(o.uv * float2(2, -2) + float2(-1, 1), 0, 1); return o; }
float3 toSrgb(float3 c) { c = saturate(c); float3 lo = c * 12.92; float3 hi = 1.055 * pow(c, 1.0 / 2.4) - 0.055; return lerp(lo, hi, step(0.0031308, c)); }
float4 ps(V i) : SV_Target {
    float2 d = lerp(uvRect.xy, uvRect.zw, i.uv);
    float2 uv = float2(dot(rot.xy, d), dot(rot.zw, d)) + rotOff;
    if (flipY > 0.5) uv.y = 1.0 - uv.y;
    float4 s = src.Sample(smp, uv);
    if (mode < 0.5) return float4(s.rgb, 1);
    float3 c = max(s.rgb, 0) * sdrScale;
    float m = max(c.r, max(c.g, c.b));
    if (m > knee && knee < 0.999) {
        float a = max(1.0, (peak - knee) / (1.0 - knee));
        float t = saturate((m - knee) / max(1e-4, peak - knee));
        float mapped = knee + (1.0 - knee) * (1.0 - pow(1.0 - t, a));
        c *= mapped / m;
    }
    return float4(toSrgb(c), 1);
}
cbuffer Q : register(b1) { float4 rect; };
V vsq(uint id : SV_VertexID) { V o; float2 c = float2(id & 1, id >> 1); o.uv = c; o.pos = float4(lerp(rect.x, rect.z, c.x), lerp(rect.y, rect.w, c.y), 0, 1); return o; }
float4 psq(V i) : SV_Target { return src.Sample(smp, i.uv); }
float psY(V i) : SV_Target {
    float3 c = outTex.Load(int3(int2(i.pos.xy), 0)).rgb;
    return (16.0 + 219.0 * dot(c, float3(0.2126, 0.7152, 0.0722))) / 255.0;
}
float psUV(V i) : SV_Target {
    uint w, h; outTex.GetDimensions(w, h);
    int x = int(i.pos.x);
    int2 p = int2((x / 2) * 2, (int(i.pos.y) - int(h)) * 2);
    float3 c = (outTex.Load(int3(p, 0)).rgb + outTex.Load(int3(p + int2(1, 0), 0)).rgb + outTex.Load(int3(p + int2(0, 1), 0)).rgb + outTex.Load(int3(p + int2(1, 1), 0)).rgb) * 0.25;
    if ((x & 1) == 0) return (128.0 + 224.0 * dot(c, float3(-0.114572, -0.385428, 0.5))) / 255.0;
    return (128.0 + 224.0 * dot(c, float3(0.5, -0.454153, -0.045847))) / 255.0;
}
"#;

    const ENTRY_POINTS: [(&str, &str); 6] = [
        ("vs", "vs_5_0"),
        ("ps", "ps_5_0"),
        ("vsq", "vs_5_0"),
        ("psq", "ps_5_0"),
        ("psY", "ps_5_0"),
        ("psUV", "ps_5_0"),
    ];

    fn compile_entry(entry: &str, target: &str) -> Result<Vec<u8>, String> {
        let e = std::ffi::CString::new(entry).map_err(|e| e.to_string())?;
        let t = std::ffi::CString::new(target).map_err(|e| e.to_string())?;
        let mut code: Option<ID3DBlob> = None;
        let mut err: Option<ID3DBlob> = None;
        const OPT3: u32 = 1 << 15;
        let r = unsafe {
            D3DCompile(
                HLSL.as_ptr() as *const _,
                HLSL.len(),
                PCSTR(c"vidsnip-dxgi.hlsl".as_ptr() as *const u8),
                None,
                None,
                PCSTR(e.as_ptr() as *const u8),
                PCSTR(t.as_ptr() as *const u8),
                OPT3,
                0,
                &mut code,
                Some(&mut err),
            )
        };
        let to_bytes = |b: &ID3DBlob| unsafe {
            std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize())
                .to_vec()
        };
        match (r, code) {
            (Ok(()), Some(c)) => Ok(to_bytes(&c)),
            (r, _) => {
                let msg = err
                    .as_ref()
                    .map(|b| String::from_utf8_lossy(&to_bytes(b)).trim_end_matches('\0').to_string())
                    .unwrap_or_default();
                Err(format!("D3DCompile {entry}: {:?} {msg}", r.err()))
            }
        }
    }

    fn bytecode(entry: &str) -> Result<&'static [u8], String> {
        static CACHE: OnceLock<Result<HashMap<&'static str, Vec<u8>>, String>> = OnceLock::new();
        let all = CACHE.get_or_init(|| {
            ENTRY_POINTS
                .iter()
                .map(|(e, t)| compile_entry(e, t).map(|c| (*e, c)))
                .collect()
        });
        match all {
            Ok(m) => m
                .get(entry)
                .map(Vec::as_slice)
                .ok_or_else(|| format!("missing shader {entry}")),
            Err(e) => Err(e.clone()),
        }
    }

    fn hr<T>(what: &str, r: windows::core::Result<()>, v: Option<T>) -> Result<T, String> {
        r.map_err(|e| format!("{what}: {e}"))?;
        v.ok_or_else(|| format!("{what}: null output"))
    }

    #[derive(Clone, Copy)]
    enum Rotation {
        Identity,
        Rotate90,
        Rotate180,
        Rotate270,
    }

    impl Rotation {
        fn from_dxgi(r: DXGI_MODE_ROTATION) -> Self {
            match r {
                DXGI_MODE_ROTATION_ROTATE90 => Rotation::Rotate90,
                DXGI_MODE_ROTATION_ROTATE180 => Rotation::Rotate180,
                DXGI_MODE_ROTATION_ROTATE270 => Rotation::Rotate270,
                _ => Rotation::Identity,
            }
        }
        fn matrix(self) -> ([f32; 4], [f32; 2]) {
            match self {
                Rotation::Identity => ([1.0, 0.0, 0.0, 1.0], [0.0, 0.0]),
                Rotation::Rotate90 => ([0.0, 1.0, -1.0, 0.0], [0.0, 1.0]),
                Rotation::Rotate180 => ([-1.0, 0.0, 0.0, -1.0], [1.0, 1.0]),
                Rotation::Rotate270 => ([0.0, -1.0, 1.0, 0.0], [1.0, 0.0]),
            }
        }
    }

    struct CursorTex {
        color: Option<ID3D11ShaderResourceView>,
        invert: Option<ID3D11ShaderResourceView>,
        width: u32,
        height: u32,
    }

    fn create_tex(
        dev: &ID3D11Device,
        w: u32,
        h: u32,
        fmt: DXGI_FORMAT,
        usage: D3D11_USAGE,
        bind: u32,
        cpu: u32,
        init: Option<(&[u8], u32)>,
    ) -> Result<ID3D11Texture2D, String> {
        let td = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: fmt,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: usage,
            BindFlags: bind,
            CPUAccessFlags: cpu,
            MiscFlags: 0,
        };
        let sd = init.map(|(b, pitch)| D3D11_SUBRESOURCE_DATA {
            pSysMem: b.as_ptr() as *const _,
            SysMemPitch: pitch,
            SysMemSlicePitch: 0,
        });
        let mut t = None;
        let r = unsafe { dev.CreateTexture2D(&td, sd.as_ref().map(|s| s as *const _), Some(&mut t)) };
        hr("CreateTexture2D", r, t)
    }

    fn create_srv(dev: &ID3D11Device, t: &ID3D11Texture2D) -> Result<ID3D11ShaderResourceView, String> {
        let mut v = None;
        let r = unsafe { dev.CreateShaderResourceView(t, None, Some(&mut v)) };
        hr("CreateSRV", r, v)
    }

    fn create_rtv(dev: &ID3D11Device, t: &ID3D11Texture2D) -> Result<ID3D11RenderTargetView, String> {
        let mut v = None;
        let r = unsafe { dev.CreateRenderTargetView(t, None, Some(&mut v)) };
        hr("CreateRTV", r, v)
    }

    /// Port of 2cord `shape_pixels`: cleanly decodes DXGI Monochrome, Color, and Masked-Color
    /// pointer shapes into separate alpha-blended color & invert-blended XOR textures (ZERO black box!).
    pub fn decode_cursor_shape(
        si: &DXGI_OUTDUPL_POINTER_SHAPE_INFO,
        d: &[u8],
    ) -> Option<(u32, u32, Option<Vec<u32>>, Option<Vec<u32>>)> {
        let mono = si.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32;
        let (w, h) = (si.Width, if mono { si.Height / 2 } else { si.Height });
        if w == 0 || h == 0 || w > 1024 || h > 1024 {
            return None;
        }
        let pitch = si.Pitch as usize;
        let need = if mono {
            (2 * h as usize - 1) * pitch + (w as usize).div_ceil(8)
        } else {
            (h as usize - 1) * pitch + w as usize * 4
        };
        if d.len() < need {
            return None;
        }
        let mut col = vec![0u32; (w * h) as usize];
        let mut inv = vec![0u32; (w * h) as usize];
        let (mut any_col, mut any_inv) = (false, false);

        for y in 0..h as usize {
            for x in 0..w as usize {
                let i = y * w as usize + x;
                if mono {
                    let bit = 0x80u8 >> (x % 8);
                    let a = d[y * pitch + x / 8] & bit != 0;
                    let xr = d[(y + h as usize) * pitch + x / 8] & bit != 0;
                    if !a {
                        col[i] = if xr { 0xFFFF_FFFF } else { 0xFF00_0000 };
                    } else if xr {
                        inv[i] = 0xFFFF_FFFF;
                        any_inv = true;
                    }
                } else {
                    let o = y * pitch + x * 4;
                    let p = u32::from_le_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]]);
                    if si.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32 {
                        col[i] = p;
                    } else if p >> 24 == 0 {
                        col[i] = p | 0xFF00_0000;
                    } else if p & 0x00FF_FFFF != 0 {
                        inv[i] = p | 0xFF00_0000;
                        any_inv = true;
                    }
                }
                if col[i] >> 24 != 0 {
                    any_col = true;
                }
            }
        }
        Some((w, h, any_col.then_some(col), any_inv.then_some(inv)))
    }

    fn upload_cursor(
        dev: &ID3D11Device,
        si: &DXGI_OUTDUPL_POINTER_SHAPE_INFO,
        shape: &[u8],
    ) -> Option<CursorTex> {
        let (w, h, col, inv) = decode_cursor_shape(si, shape)?;
        let make = |px: &[u32]| -> Option<ID3D11ShaderResourceView> {
            let bytes =
                unsafe { std::slice::from_raw_parts(px.as_ptr() as *const u8, px.len() * 4) };
            let t = create_tex(
                dev,
                w,
                h,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                D3D11_USAGE_IMMUTABLE,
                D3D11_BIND_SHADER_RESOURCE.0 as u32,
                0,
                Some((bytes, w * 4)),
            )
            .ok()?;
            create_srv(dev, &t).ok()
        };
        Some(CursorTex {
            color: col.as_deref().and_then(make),
            invert: inv.as_deref().and_then(make),
            width: w,
            height: h,
        })
    }

    fn find_output(ax: i32, ay: i32) -> Result<(IDXGIAdapter1, IDXGIOutput6, DXGI_OUTPUT_DESC), String> {
        unsafe {
            let factory: IDXGIFactory1 =
                CreateDXGIFactory1().map_err(|e| format!("CreateDXGIFactory1: {e}"))?;
            let mut a = 0;
            while let Ok(adapter) = factory.EnumAdapters1(a) {
                let mut n = 0;
                while let Ok(o) = adapter.EnumOutputs(n) {
                    if let Ok(desc) = o.GetDesc() {
                        let r = desc.DesktopCoordinates;
                        if ax >= r.left && ax < r.right && ay >= r.top && ay < r.bottom {
                            let out6: IDXGIOutput6 =
                                o.cast().map_err(|e| format!("IDXGIOutput6: {e}"))?;
                            return Ok((adapter, out6, desc));
                        }
                    }
                    n += 1;
                }
                a += 1;
            }
        }
        Err("No DXGI output contains target rect".into())
    }

    struct DxgiSession {
        dev: ID3D11Device,
        ctx: ID3D11DeviceContext,
        out6: IDXGIOutput6,
        dup: IDXGIOutputDuplication,
        desk_w: u32,
        desk_h: u32,
        rotation: Rotation,
        hdr: bool,
        peak: f32,
        sdr_white: f32,
        // Pipeline state
        vs: ID3D11VertexShader,
        ps: ID3D11PixelShader,
        vsq: ID3D11VertexShader,
        psq: ID3D11PixelShader,
        ps_y: ID3D11PixelShader,
        ps_uv: ID3D11PixelShader,
        cb: ID3D11Buffer,
        cbq: ID3D11Buffer,
        smp: ID3D11SamplerState,
        blend_alpha: ID3D11BlendState,
        blend_invert: ID3D11BlendState,
        no_cull: ID3D11RasterizerState,
        // Frame + targets
        frame_tex: Option<ID3D11Texture2D>,
        frame_srv: Option<ID3D11ShaderResourceView>,
        out_rtv: ID3D11RenderTargetView,
        out_srv: ID3D11ShaderResourceView,
        atlas_tex: ID3D11Texture2D,
        atlas_rtv: ID3D11RenderTargetView,
        staging_tex: ID3D11Texture2D,
        // Cursor state
        cursor: Option<CursorTex>,
        cur_visible: bool,
        cur_pos: (i32, i32),
        shape_buf: Vec<u8>,
        // Target crop
        crop_x: u32,
        crop_y: u32,
        out_w: u32,
        out_h: u32,
    }

    impl DxgiSession {
        fn open(target: &CaptureTarget) -> Result<Self, String> {
            let (adapter, out6, desc) = find_output(target.abs_x + 8, target.abs_y + 8)?;
            let adapter_base: IDXGIAdapter =
                adapter.cast().map_err(|e| format!("IDXGIAdapter cast: {e}"))?;
            let mut dev_opt = None;
            let mut ctx_opt = None;
            unsafe {
                D3D11CreateDevice(
                    &adapter_base,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut dev_opt),
                    None,
                    Some(&mut ctx_opt),
                )
            }
            .map_err(|e| format!("D3D11CreateDevice: {e}"))?;
            let dev = dev_opt.ok_or("D3D11CreateDevice returned null device")?;
            let ctx = ctx_opt.ok_or("D3D11CreateDevice returned null context")?;
            if let Ok(dx) = dev.cast::<IDXGIDevice>() {
                unsafe {
                    let _ = dx.SetGPUThreadPriority(5);
                }
            }

            let (dup, hdr, rotation, peak) =
                Self::create_dup(&dev, &out6, target.sdr_white_nits)?;

            let vsh = |entry: &str| -> Result<ID3D11VertexShader, String> {
                let code = bytecode(entry)?;
                let mut s = None;
                let r = unsafe { dev.CreateVertexShader(code, None, Some(&mut s)) };
                hr(entry, r, s)
            };
            let psh = |entry: &str| -> Result<ID3D11PixelShader, String> {
                let code = bytecode(entry)?;
                let mut s = None;
                let r = unsafe { dev.CreatePixelShader(code, None, Some(&mut s)) };
                hr(entry, r, s)
            };
            let mk_cb = |bytes: u32| -> Result<ID3D11Buffer, String> {
                let bd = D3D11_BUFFER_DESC {
                    ByteWidth: bytes,
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                    ..Default::default()
                };
                let mut b = None;
                let r = unsafe { dev.CreateBuffer(&bd, None, Some(&mut b)) };
                hr("cbuffer", r, b)
            };

            let sd = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MaxLOD: D3D11_FLOAT32_MAX,
                ..Default::default()
            };
            let mut smp_opt = None;
            let r = unsafe { dev.CreateSamplerState(&sd, Some(&mut smp_opt)) };
            let smp = hr("sampler", r, smp_opt)?;

            let mut bd = D3D11_BLEND_DESC::default();
            bd.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                SrcBlend: D3D11_BLEND_SRC_ALPHA,
                DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOp: D3D11_BLEND_OP_ADD,
                SrcBlendAlpha: D3D11_BLEND_ZERO,
                DestBlendAlpha: D3D11_BLEND_ONE,
                BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            };
            let mut ba = None;
            let r = unsafe { dev.CreateBlendState(&bd, Some(&mut ba)) };
            let blend_alpha = hr("blend_alpha", r, ba)?;

            bd.RenderTarget[0].SrcBlend = D3D11_BLEND_INV_DEST_COLOR;
            bd.RenderTarget[0].DestBlend = D3D11_BLEND_INV_SRC_COLOR;
            let mut bi = None;
            let r = unsafe { dev.CreateBlendState(&bd, Some(&mut bi)) };
            let blend_invert = hr("blend_invert", r, bi)?;

            let rs = D3D11_RASTERIZER_DESC {
                FillMode: D3D11_FILL_SOLID,
                CullMode: D3D11_CULL_NONE,
                DepthClipEnable: true.into(),
                ..Default::default()
            };
            let mut nc = None;
            let r = unsafe { dev.CreateRasterizerState(&rs, Some(&mut nc)) };
            let no_cull = hr("no_cull", r, nc)?;

            let ow = (target.width & !1).max(2);
            let oh = (target.height & !1).max(2);
            let out_tex = create_tex(
                &dev,
                ow,
                oh,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                D3D11_USAGE_DEFAULT,
                (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
                0,
                None,
            )?;
            let out_rtv = create_rtv(&dev, &out_tex)?;
            let out_srv = create_srv(&dev, &out_tex)?;

            let atlas_h = oh * 3 / 2;
            let atlas_tex = create_tex(
                &dev,
                ow,
                atlas_h,
                DXGI_FORMAT_R8_UNORM,
                D3D11_USAGE_DEFAULT,
                D3D11_BIND_RENDER_TARGET.0 as u32,
                0,
                None,
            )?;
            let atlas_rtv = create_rtv(&dev, &atlas_tex)?;

            let staging_tex = create_tex(
                &dev,
                ow,
                atlas_h,
                DXGI_FORMAT_R8_UNORM,
                D3D11_USAGE_STAGING,
                0,
                D3D11_CPU_ACCESS_READ.0 as u32,
                None,
            )?;

            let r_dc = desc.DesktopCoordinates;
            let desk_w = (r_dc.right - r_dc.left).max(1) as u32;
            let desk_h = (r_dc.bottom - r_dc.top).max(1) as u32;

            let vs = vsh("vs")?;
            let ps = psh("ps")?;
            let vsq = vsh("vsq")?;
            let psq = psh("psq")?;
            let ps_y = psh("psY")?;
            let ps_uv = psh("psUV")?;
            let cb = mk_cb(64)?;
            let cbq = mk_cb(16)?;

            Ok(Self {
                dev,
                ctx,
                out6,
                dup,
                desk_w,
                desk_h,
                rotation,
                hdr,
                peak,
                sdr_white: target.sdr_white_nits.max(80.0),
                vs,
                ps,
                vsq,
                psq,
                ps_y,
                ps_uv,
                cb,
                cbq,
                smp,
                blend_alpha,
                blend_invert,
                no_cull,
                frame_tex: None,
                frame_srv: None,
                out_rtv,
                out_srv,
                atlas_tex,
                atlas_rtv,
                staging_tex,
                cursor: None,
                cur_visible: false,
                cur_pos: (0, 0),
                shape_buf: Vec::new(),
                crop_x: target.local_x,
                crop_y: target.local_y,
                out_w: ow,
                out_h: oh,
            })
        }

        fn create_dup(
            dev: &ID3D11Device,
            out6: &IDXGIOutput6,
            sdr_white_nits: f32,
        ) -> Result<(IDXGIOutputDuplication, bool, Rotation, f32), String> {
            let formats = [DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_B8G8R8A8_UNORM];
            let dup = unsafe { out6.DuplicateOutput1(dev, 0, &formats) }
                .map_err(|e| format!("DuplicateOutput1: {e}"))?;
            let dd = unsafe { dup.GetDesc() };
            let hdr = dd.ModeDesc.Format == DXGI_FORMAT_R16G16B16A16_FLOAT;
            let rot = Rotation::from_dxgi(dd.Rotation);
            let sdr_w = sdr_white_nits.max(80.0);
            let max_lum = unsafe { out6.GetDesc1() }
                .map(|d1| d1.MaxLuminance)
                .unwrap_or(0.0);
            let max_nits = if max_lum > sdr_w {
                max_lum
            } else {
                1000.0f32.max(sdr_w * 2.0)
            };
            let peak = (max_nits / sdr_w).max(1.0);
            Ok((dup, hdr, rot, peak))
        }

        fn reopen_dup(&mut self) -> bool {
            self.frame_tex = None;
            self.frame_srv = None;
            self.cursor = None;
            self.cur_visible = false;
            if let Ok((dup, hdr, rot, peak)) =
                Self::create_dup(&self.dev, &self.out6, self.sdr_white)
            {
                self.dup = dup;
                self.hdr = hdr;
                self.rotation = rot;
                self.peak = peak;
                true
            } else {
                false
            }
        }

        /// Poll DXGI for a new desktop frame or pointer update. Returns:
        /// `Ok(true)` if desktop or pointer changed, `Ok(false)` on timeout, `Err(())` if lost.
        fn poll(&mut self, wait_ms: u32) -> Result<bool, ()> {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut res: Option<IDXGIResource> = None;
            if let Err(e) = unsafe { self.dup.AcquireNextFrame(wait_ms, &mut info, &mut res) } {
                return if e.code() == DXGI_ERROR_WAIT_TIMEOUT {
                    Ok(false)
                } else {
                    Err(())
                };
            }
            let mut changed = false;
            if info.LastMouseUpdateTime != 0 {
                let vis = info.PointerPosition.Visible.as_bool();
                let pos = (info.PointerPosition.Position.x, info.PointerPosition.Position.y);
                if vis != self.cur_visible || (vis && pos != self.cur_pos) {
                    changed = true;
                }
                self.cur_visible = vis;
                if vis {
                    self.cur_pos = pos;
                }
                if info.PointerShapeBufferSize > 0 {
                    self.shape_buf.resize(info.PointerShapeBufferSize as usize, 0);
                    let mut need = 0u32;
                    let mut si = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
                    if unsafe {
                        self.dup.GetFramePointerShape(
                            self.shape_buf.len() as u32,
                            self.shape_buf.as_mut_ptr() as *mut _,
                            &mut need,
                            &mut si,
                        )
                    }
                    .is_ok()
                    {
                        self.cursor = upload_cursor(
                            &self.dev,
                            &si,
                            &self.shape_buf[..(need as usize).min(self.shape_buf.len())],
                        );
                        changed = true;
                    }
                }
            }
            if info.LastPresentTime != 0 {
                if let Some(r) = res {
                    if let Ok(tex) = r.cast::<ID3D11Texture2D>() {
                        if self.frame_tex.is_none() {
                            let mut td = D3D11_TEXTURE2D_DESC::default();
                            unsafe { tex.GetDesc(&mut td) };
                            if let Ok(copy) = create_tex(
                                &self.dev,
                                td.Width,
                                td.Height,
                                td.Format,
                                D3D11_USAGE_DEFAULT,
                                D3D11_BIND_SHADER_RESOURCE.0 as u32,
                                0,
                                None,
                            ) {
                                if let Ok(sv) = create_srv(&self.dev, &copy) {
                                    self.frame_tex = Some(copy);
                                    self.frame_srv = Some(sv);
                                }
                            }
                        }
                        if let Some(ref ft) = self.frame_tex {
                            unsafe {
                                self.ctx.CopySubresourceRegion(ft, 0, 0, 0, 0, &tex, 0, None);
                            }
                            changed = true;
                        }
                    }
                }
            }
            unsafe {
                let _ = self.dup.ReleaseFrame();
            }
            Ok(changed)
        }

        /// Render cropped HDR->SDR desktop + clean cursor + BT.709 NV12 atlas -> `nv12_out`.
        fn render_nv12(&self, nv12_out: &mut Vec<u8>) -> Result<(), String> {
            let Some(ref src_srv) = self.frame_srv else {
                return Err("No desktop frame yet".into());
            };
            let dw = self.desk_w.max(1) as f32;
            let dh = self.desk_h.max(1) as f32;
            let (m, off) = self.rotation.matrix();
            let sdr_scale = (80.0f32 / self.sdr_white).clamp(0.05, 1.0);
            let params: [f32; 16] = [
                sdr_scale,
                self.peak,
                0.80,
                if self.hdr { 1.0 } else { 0.0 },
                self.crop_x as f32 / dw,
                self.crop_y as f32 / dh,
                (self.crop_x + self.out_w) as f32 / dw,
                (self.crop_y + self.out_h) as f32 / dh,
                m[0],
                m[1],
                m[2],
                m[3],
                off[0],
                off[1],
                0.0,
                0.0,
            ];
            let ow = self.out_w as f32;
            let oh = self.out_h as f32;

            unsafe {
                // Pass 1: crop + rotation + HDR-to-SDR into BGRA out target
                self.ctx
                    .UpdateSubresource(&self.cb, 0, None, params.as_ptr() as *const _, 0, 0);
                self.ctx
                    .OMSetRenderTargets(Some(&[Some(self.out_rtv.clone())]), None);
                self.ctx.RSSetViewports(Some(&[D3D11_VIEWPORT {
                    TopLeftX: 0.0,
                    TopLeftY: 0.0,
                    Width: ow,
                    Height: oh,
                    MinDepth: 0.0,
                    MaxDepth: 1.0,
                }]));
                self.ctx.RSSetState(&self.no_cull);
                self.ctx.OMSetBlendState(None, None, 0xFFFF_FFFF);
                self.ctx.IASetInputLayout(None);
                self.ctx
                    .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                self.ctx.VSSetShader(&self.vs, None);
                self.ctx.PSSetShader(&self.ps, None);
                self.ctx
                    .VSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
                self.ctx
                    .PSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
                self.ctx
                    .PSSetSamplers(0, Some(&[Some(self.smp.clone())]));
                self.ctx
                    .PSSetShaderResources(0, Some(&[Some(src_srv.clone())]));
                self.ctx.Draw(3, 0);
                self.ctx.PSSetShaderResources(0, Some(&[None]));

                // Pass 2: clean transparent hardware pointer (invert XOR + alpha color)
                if self.cur_visible {
                    if let Some(ref cur) = self.cursor {
                        let cx = (self.cur_pos.0 - self.crop_x as i32) as f32;
                        let cy = (self.cur_pos.1 - self.crop_y as i32) as f32;
                        let cw = cur.width as f32;
                        let ch = cur.height as f32;
                        if cx + cw > 0.0 && cy + ch > 0.0 && cx < ow && cy < oh {
                            let rect = [
                                cx / ow * 2.0 - 1.0,
                                1.0 - cy / oh * 2.0,
                                (cx + cw) / ow * 2.0 - 1.0,
                                1.0 - (cy + ch) / oh * 2.0,
                            ];
                            self.ctx.UpdateSubresource(
                                &self.cbq,
                                0,
                                None,
                                rect.as_ptr() as *const _,
                                0,
                                0,
                            );
                            self.ctx
                                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
                            self.ctx.VSSetShader(&self.vsq, None);
                            self.ctx.PSSetShader(&self.psq, None);
                            self.ctx
                                .VSSetConstantBuffers(1, Some(&[Some(self.cbq.clone())]));
                            if let Some(ref inv) = cur.invert {
                                self.ctx
                                    .OMSetBlendState(&self.blend_invert, None, 0xFFFF_FFFF);
                                self.ctx
                                    .PSSetShaderResources(0, Some(&[Some(inv.clone())]));
                                self.ctx.Draw(4, 0);
                            }
                            if let Some(ref col) = cur.color {
                                self.ctx
                                    .OMSetBlendState(&self.blend_alpha, None, 0xFFFF_FFFF);
                                self.ctx
                                    .PSSetShaderResources(0, Some(&[Some(col.clone())]));
                                self.ctx.Draw(4, 0);
                            }
                            self.ctx.OMSetBlendState(None, None, 0xFFFF_FFFF);
                            self.ctx.PSSetShaderResources(0, Some(&[None]));
                        }
                    }
                }
                self.ctx.OMSetRenderTargets(Some(&[None]), None);

                // Pass 3: BT.709 limited-range NV12 atlas (Y in 0..h, interleaved UV in h..3h/2)
                self.ctx
                    .OMSetRenderTargets(Some(&[Some(self.atlas_rtv.clone())]), None);
                self.ctx
                    .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                self.ctx.VSSetShader(&self.vs, None);
                self.ctx
                    .PSSetShaderResources(1, Some(&[Some(self.out_srv.clone())]));
                self.ctx.RSSetViewports(Some(&[D3D11_VIEWPORT {
                    TopLeftX: 0.0,
                    TopLeftY: 0.0,
                    Width: ow,
                    Height: oh,
                    MinDepth: 0.0,
                    MaxDepth: 1.0,
                }]));
                self.ctx.PSSetShader(&self.ps_y, None);
                self.ctx.Draw(3, 0);
                self.ctx.RSSetViewports(Some(&[D3D11_VIEWPORT {
                    TopLeftX: 0.0,
                    TopLeftY: oh,
                    Width: ow,
                    Height: oh * 0.5,
                    MinDepth: 0.0,
                    MaxDepth: 1.0,
                }]));
                self.ctx.PSSetShader(&self.ps_uv, None);
                self.ctx.Draw(3, 0);
                self.ctx.PSSetShaderResources(1, Some(&[None]));
                self.ctx.OMSetRenderTargets(Some(&[None]), None);

                // Copy GPU NV12 atlas -> CPU staging texture and pack rows cleanly
                self.ctx.CopyResource(&self.staging_tex, &self.atlas_tex);
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.ctx
                    .Map(&self.staging_tex, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .map_err(|e| format!("Map staging: {e}"))?;

                let rows = (self.out_h * 3 / 2) as usize;
                let row_w = self.out_w as usize;
                let pitch = mapped.RowPitch as usize;
                let total = row_w * rows;
                nv12_out.resize(total, 0);
                let src_base = mapped.pData as *const u8;
                if pitch == row_w {
                    std::ptr::copy_nonoverlapping(src_base, nv12_out.as_mut_ptr(), total);
                } else {
                    for y in 0..rows {
                        std::ptr::copy_nonoverlapping(
                            src_base.add(y * pitch),
                            nv12_out.as_mut_ptr().add(y * row_w),
                            row_w,
                        );
                    }
                }
                self.ctx.Unmap(&self.staging_tex, 0);
            }
            Ok(())
        }
    }

    pub struct DxgiPipeHandle {
        stop_flag: Arc<AtomicBool>,
        join: Option<JoinHandle<()>>,
        pub first_frame_at: Arc<Mutex<Option<Instant>>>,
    }

    impl DxgiPipeHandle {
        pub fn stop(mut self) {
            self.stop_flag.store(true, Ordering::SeqCst);
            if let Some(j) = self.join.take() {
                let _ = j.join();
            }
        }
    }

    /// Spawn a dedicated DXGI Desktop Duplication thread that streams paced BT.709 NV12 frames
    /// directly into `pipe_in` (FFmpeg stdin), returning once the first real desktop frame is live.
    pub fn spawn_dxgi_pipe(
        target: CaptureTarget,
        fps: u32,
        mut pipe_in: std::process::ChildStdin,
    ) -> Result<DxgiPipeHandle, String> {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_c = stop_flag.clone();
        let first_frame_at = Arc::new(Mutex::new(None));
        let first_c = first_frame_at.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();

        let join = std::thread::Builder::new()
            .name("vidsnip-dxgi".into())
            .spawn(move || {
                let mut sess = match DxgiSession::open(&target) {
                    Ok(s) => s,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };

                // Acquire the initial desktop frame (up to 1.5s) before signalling live.
                let init_deadline = Instant::now() + Duration::from_millis(1500);
                while sess.frame_srv.is_none() && Instant::now() < init_deadline {
                    if stop_c.load(Ordering::Relaxed) {
                        let _ = ready_tx.send(Err("Stopped before first frame".into()));
                        return;
                    }
                    match sess.poll(40) {
                        Ok(_) => {}
                        Err(()) => {
                            std::thread::sleep(Duration::from_millis(50));
                            let _ = sess.reopen_dup();
                        }
                    }
                }
                if sess.frame_srv.is_none() {
                    let _ = ready_tx.send(Err("DXGI timed out waiting for first desktop frame".into()));
                    return;
                }

                let mut nv12_buf: Vec<u8> = Vec::with_capacity((sess.out_w * sess.out_h * 3 / 2) as usize);
                if let Err(e) = sess.render_nv12(&mut nv12_buf) {
                    let _ = ready_tx.send(Err(e));
                    return;
                }

                let t0 = Instant::now();
                if let Ok(mut g) = first_c.lock() {
                    *g = Some(t0);
                }
                let _ = ready_tx.send(Ok(()));

                if pipe_in.write_all(&nv12_buf).is_err() {
                    return;
                }

                let frame_step = Duration::from_secs_f64(1.0 / (fps.max(1) as f64));
                let mut frame_idx: u64 = 1;
                let mut dirty = false;

                while !stop_c.load(Ordering::Relaxed) {
                    let due = t0 + frame_step.mul_f64(frame_idx as f64);
                    let now = Instant::now();
                    let wait_ms = if due > now {
                        due.saturating_duration_since(now).as_millis().min(12) as u32
                    } else {
                        0
                    };

                    match sess.poll(wait_ms) {
                        Ok(true) => dirty = true,
                        Ok(false) => {}
                        Err(()) => {
                            std::thread::sleep(Duration::from_millis(100));
                            let _ = sess.reopen_dup();
                            dirty = true;
                        }
                    }

                    let now = Instant::now();
                    if now >= due {
                        if dirty {
                            if sess.render_nv12(&mut nv12_buf).is_ok() {
                                dirty = false;
                            }
                        }
                        // Catch up if a single OS stall skipped >1 frame slot so A/V stays locked 1:1.
                        let target_idx = ((now.saturating_duration_since(t0).as_secs_f64() * (fps as f64))
                            .floor() as u64)
                            .max(frame_idx);
                        let writes = (target_idx - frame_idx + 1).min(4);
                        for _ in 0..writes {
                            if stop_c.load(Ordering::Relaxed) {
                                break;
                            }
                            if pipe_in.write_all(&nv12_buf).is_err() {
                                return;
                            }
                            frame_idx += 1;
                        }
                    }
                }
                let _ = pipe_in.flush();
                // Dropping pipe_in sends clean EOF to FFmpeg stdin so it flushes all frames cleanly!
            })
            .map_err(|e| format!("Failed spawning DXGI capture thread: {e}"))?;

        match ready_rx.recv_timeout(Duration::from_secs(4)) {
            Ok(Ok(())) => Ok(DxgiPipeHandle {
                stop_flag,
                join: Some(join),
                first_frame_at,
            }),
            Ok(Err(e)) => {
                stop_flag.store(true, Ordering::SeqCst);
                let _ = join.join();
                Err(e)
            }
            Err(_) => {
                stop_flag.store(true, Ordering::SeqCst);
                let _ = join.join();
                Err("Timed out waiting for DXGI Desktop Duplication".into())
            }
        }
    }
}

#[cfg(windows)]
pub use win_impl::{decode_cursor_shape, spawn_dxgi_pipe, DxgiPipeHandle};

#[cfg(test)]
#[cfg(windows)]
mod tests {
    use super::decode_cursor_shape;
    use windows::Win32::Graphics::Dxgi::{
        DXGI_OUTDUPL_POINTER_SHAPE_INFO, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR,
        DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME,
    };

    #[test]
    fn monochrome_cursor_transparent_pixels_stay_zero_alpha() {
        // 2x2 monochrome pointer:
        // AND mask row 0: 0b1000_0000 (px 0 transparent, px 1 opaque)
        // AND mask row 1: 0b1100_0000 (px 0 transparent, px 1 invert)
        // XOR mask row 0: 0b0100_0000 (px 0=0 -> transparent, px 1=1 -> opaque white)
        // XOR mask row 1: 0b0100_0000 (px 0=0 -> transparent, px 1=1 -> invert)
        let si = DXGI_OUTDUPL_POINTER_SHAPE_INFO {
            Type: DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32,
            Width: 2,
            Height: 4,
            Pitch: 1,
            ..Default::default()
        };
        let data = [0b1000_0000, 0b1100_0000, 0b0100_0000, 0b0100_0000];
        let (w, h, col, inv) = decode_cursor_shape(&si, &data).unwrap();
        assert_eq!((w, h), (2, 2));
        let col = col.unwrap();
        let inv = inv.unwrap();
        assert_eq!(col[0], 0); // transparent — NO black box!
        assert_eq!(col[1], 0xFFFF_FFFF); // opaque white
        assert_eq!(col[2], 0); // transparent — NO black box!
        assert_eq!(inv[3], 0xFFFF_FFFF); // invert pixel
    }

    #[test]
    fn masked_color_cursor_transparent_background_stays_zero() {
        // 2x1 masked-color: pixel 0 has alpha=0xFF & rgb=0x000000 (transparent!), pixel 1 has alpha=0 & rgb=white (opaque!)
        let si = DXGI_OUTDUPL_POINTER_SHAPE_INFO {
            Type: DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32,
            Width: 2,
            Height: 1,
            Pitch: 8,
            ..Default::default()
        };
        let mut data = Vec::new();
        data.extend_from_slice(&0xFF00_0000u32.to_le_bytes()); // transparent!
        data.extend_from_slice(&0x00FF_FFFFu32.to_le_bytes()); // opaque white!
        let (w, h, col, inv) = decode_cursor_shape(&si, &data).unwrap();
        assert_eq!((w, h), (2, 1));
        assert!(inv.is_none());
        let col = col.unwrap();
        assert_eq!(col[0], 0); // transparent — NO black box!
        assert_eq!(col[1], 0xFFFF_FFFF); // opaque white
    }
}
