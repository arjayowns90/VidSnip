use crate::audio::{start_wasapi_capture, AudioSource, WasapiCaptureHandle};
#[cfg(windows)]
use crate::dxgi_cap::{spawn_dxgi_pipe, DxgiPipeHandle};
use crate::monitors::CaptureTarget;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

static FFMPEG_PATH: OnceLock<PathBuf> = OnceLock::new();
static BEST_ENCODER: OnceLock<String> = OnceLock::new();

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordingResult {
    pub path: String,
    pub file_name: String,
    pub duration_sec: f64,
    pub size_bytes: u64,
    pub width: u32,
    pub height: u32,
    pub has_pc_audio: bool,
    pub has_mic_audio: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrimResult {
    pub path: String,
    pub file_name: String,
    pub duration_sec: f64,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GifResult {
    pub path: String,
    pub file_name: String,
    pub size_bytes: u64,
}

pub fn hidden_command(exe: &Path) -> Command {
    let mut cmd = Command::new(exe);
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Locate ffmpeg.exe (adjacent bundled binary, PATH, or WinGet Gyan.FFmpeg install).
pub fn find_ffmpeg() -> Result<PathBuf, String> {
    if let Some(p) = FFMPEG_PATH.get() {
        return Ok(p.clone());
    }

    // 1. Adjacent to executable
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let local = dir.join("ffmpeg.exe");
            if local.is_file() {
                let _ = FFMPEG_PATH.set(local.clone());
                return Ok(local);
            }
        }
    }

    // 2. PATH via direct test
    let direct = PathBuf::from("ffmpeg.exe");
    if hidden_command(&direct)
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
    {
        let _ = FFMPEG_PATH.set(direct.clone());
        return Ok(direct);
    }

    // 3. Common WinGet links & package directories (even if launched with minimal PATH)
    let local_app = std::env::var("LOCALAPPDATA")
        .ok()
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var("USERPROFILE")
                .ok()
                .map(|u| PathBuf::from(u).join("AppData\\Local"))
        });

    if let Some(la) = local_app {
        let winget_link = la.join("Microsoft\\WinGet\\Links\\ffmpeg.exe");
        if winget_link.is_file() {
            let _ = FFMPEG_PATH.set(winget_link.clone());
            return Ok(winget_link);
        }
        let winget_pkgs = la.join("Microsoft\\WinGet\\Packages");
        if let Ok(entries) = fs::read_dir(&winget_pkgs) {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().to_lowercase();
                if name.contains("ffmpeg") {
                    if let Some(found) = walk_for_exe(&e.path(), "ffmpeg.exe", 5) {
                        let _ = FFMPEG_PATH.set(found.clone());
                        return Ok(found);
                    }
                }
            }
        }
    }

    Err("ffmpeg.exe was not found on PATH or in WinGet packages. Install FFmpeg to record.".to_string())
}

fn walk_for_exe(dir: &Path, target: &str, depth: usize) -> Option<PathBuf> {
    if depth == 0 {
        return None;
    }
    let rd = fs::read_dir(dir).ok()?;
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_file() {
            if p.file_name()
                .map(|n| n.to_string_lossy().eq_ignore_ascii_case(target))
                .unwrap_or(false)
            {
                return Some(p);
            }
        } else if p.is_dir() {
            if let Some(f) = walk_for_exe(&p, target, depth - 1) {
                return Some(f);
            }
        }
    }
    None
}

/// Detect the fastest working H.264 encoder (AMF / NVENC / QSV / libx264).
pub fn detect_best_encoder(ffmpeg: &Path) -> String {
    if let Some(enc) = BEST_ENCODER.get() {
        return enc.clone();
    }
    let candidates = ["h264_amf", "h264_nvenc", "h264_qsv", "libx264"];
    for enc in candidates {
        // Test-encode 2 synthetic frames to be 100% certain the GPU driver actually supports it.
        let ok = hidden_command(ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=128x128:d=0.05:r=30",
                "-c:v",
                enc,
                "-pix_fmt",
                "yuv420p",
                "-f",
                "null",
                "-",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            let chosen = enc.to_string();
            let _ = BEST_ENCODER.set(chosen.clone());
            return chosen;
        }
    }
    let fallback = "libx264".to_string();
    let _ = BEST_ENCODER.set(fallback.clone());
    fallback
}

/// Default output folder: %USERPROFILE%\Videos\Screen Recordings
pub fn recordings_dir() -> Result<PathBuf, String> {
    let base = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .map(PathBuf::from)
        .map_err(|_| "Could not determine user profile folder".to_string())?;
    let dir = base.join("Videos").join("Screen Recordings");
    fs::create_dir_all(&dir).map_err(|e| format!("Failed to create recordings folder: {e}"))?;
    Ok(dir)
}

pub fn timestamp_slug() -> String {
    // Format local YYYY-MM-DD_HH-MM-SS via Win32 SYSTEMTIME (zero chrono dependency!).
    #[cfg(windows)]
    {
        use windows::Win32::System::SystemInformation::GetLocalTime;
        let st = unsafe { GetLocalTime() };
        return format!(
            "{:04}-{:02}-{:02}_{:02}-{:02}-{:02}",
            st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond
        );
    }
    #[cfg(not(windows))]
    {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        format!("{secs}")
    }
}

/// Hardware H.264 encoders (AMF / NVENC / QSV) cap frame dimensions at 4096 px.
/// For ultrawide / 5K captures (e.g. 5120x1440), automatically use libx264 ultrafast so H.264 MP4 never fails!
pub fn choose_encoder_for_size<'a>(detected: &'a str, width: u32, height: u32) -> &'a str {
    if width > 4096 || height > 4096 {
        "libx264"
    } else {
        detected
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureBackend {
    DxgiNative,
    DdaHdr,
    DdaSdr,
    GdiGrab,
}

/// Net pipeline compensation (seconds): video capture+low-latency encode (~50 ms) minus
/// WASAPI shared-mode loopback latency (~15 ms) ≈ 35 ms.
const PIPELINE_COMPENSATION_SEC: f64 = 0.035;

/// Compute the audio head trim offset in seconds from the tightest observed
/// `(wall_elapsed_since_audio_start - ffmpeg_out_time_sec)` sample, clamped to the WAV length.
pub fn compute_audio_head_offset(min_observed_offset_sec: Option<f64>, wav_duration_sec: Option<f64>) -> f64 {
    let raw = min_observed_offset_sec
        .map(|v| (v - PIPELINE_COMPENSATION_SEC).max(0.0))
        .unwrap_or(0.0);
    if let Some(wav_dur) = wav_duration_sec {
        raw.min((wav_dur - 0.05).max(0.0))
    } else {
        raw
    }
}

#[derive(Default)]
struct ProgressSync {
    min_offset_sec: Option<f64>,
}

pub struct RecordedSegment {
    pub video_path: PathBuf,
    pub pc_wav: Option<PathBuf>,
    pub mic_wav: Option<PathBuf>,
    pub audio_head_offset_sec: f64,
}

pub struct ActiveRecording {
    pub target: CaptureTarget,
    pub fps: u32,
    pub want_pc_audio: bool,
    pub want_mic_audio: bool,
    pub pc_audio_enabled: bool,
    pub mic_audio_enabled: bool,
    pub work_dir: PathBuf,
    pub ffmpeg: PathBuf,
    pub encoder: String,
    pub segments: Vec<RecordedSegment>,
    pub current_video_path: Option<PathBuf>,
    pub current_child: Option<Child>,
    #[cfg(windows)]
    current_dxgi: Option<DxgiPipeHandle>,
    current_audio_t0: Option<Instant>,
    pub current_pc_audio: Option<WasapiCaptureHandle>,
    pub current_mic_audio: Option<WasapiCaptureHandle>,
    current_progress: Option<Arc<Mutex<ProgressSync>>>,
    current_progress_thread: Option<JoinHandle<()>>,
    pub paused: bool,
    pub elapsed_before_pause: Duration,
    pub segment_started_at: Option<Instant>,
}

impl ActiveRecording {
    pub fn start(
        target: CaptureTarget,
        fps: u32,
        pc_audio: bool,
        mic_audio: bool,
    ) -> Result<Self, String> {
        let ffmpeg = find_ffmpeg()?;
        let encoder = detect_best_encoder(&ffmpeg);
        let mut work_dir = std::env::temp_dir().join(format!(
            "vidsnip_rec_{}_{}",
            std::process::id(),
            timestamp_slug()
        ));
        if work_dir.exists() {
            work_dir = std::env::temp_dir().join(format!(
                "vidsnip_rec_{}_{}_{}",
                std::process::id(),
                timestamp_slug(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.subsec_nanos())
                    .unwrap_or(0)
            ));
        }
        fs::create_dir_all(&work_dir).map_err(|e| format!("Failed to create temp dir: {e}"))?;

        let mut rec = Self {
            target,
            fps: fps.clamp(15, 60),
            want_pc_audio: pc_audio,
            want_mic_audio: mic_audio,
            pc_audio_enabled: false,
            mic_audio_enabled: false,
            work_dir,
            ffmpeg,
            encoder,
            segments: Vec::new(),
            current_video_path: None,
            current_child: None,
            #[cfg(windows)]
            current_dxgi: None,
            current_audio_t0: None,
            current_pc_audio: None,
            current_mic_audio: None,
            current_progress: None,
            current_progress_thread: None,
            paused: false,
            elapsed_before_pause: Duration::ZERO,
            segment_started_at: None,
        };

        rec.spawn_segment()?;
        Ok(rec)
    }

    fn write_hdr_shader(&self) -> Result<String, String> {
        let sdr_scale = (80.0f32 / self.target.sdr_white_nits.max(80.0)).clamp(0.05, 1.0);
        // Exact 2cord hdrcap.cpp scRGB -> SDR tone-mapper (1.0 = 80 nits linear -> scaled by 80/sdrWhiteNits,
        // hue-preserving smooth highlight roll-off above knee 0.80, then standard sRGB OETF).
        let glsl = format!(
            "//!HOOK MAIN\n\
//!BIND HOOKED\n\
vec3 toSrgb(vec3 c) {{\n\
    c = clamp(c, 0.0, 1.0);\n\
    vec3 lo = c * 12.92;\n\
    vec3 hi = 1.055 * pow(c, vec3(1.0 / 2.4)) - 0.055;\n\
    return mix(lo, hi, step(vec3(0.0031308), c));\n\
}}\n\
vec4 hook() {{\n\
    vec4 s = HOOKED_tex(HOOKED_pos);\n\
    vec3 c = max(s.rgb, vec3(0.0)) * {sdr_scale:.6};\n\
    float m = max(c.r, max(c.g, c.b));\n\
    float knee = 0.80;\n\
    float peak = 5.00;\n\
    if (m > knee) {{\n\
        float a = max(1.0, (peak - knee) / (1.0 - knee));\n\
        float t = clamp((m - knee) / max(1e-4, peak - knee), 0.0, 1.0);\n\
        float mapped = knee + (1.0 - knee) * (1.0 - pow(1.0 - t, a));\n\
        c *= mapped / m;\n\
    }}\n\
    return vec4(toSrgb(c), 1.0);\n\
}}\n"
        );
        let shader_path = self.work_dir.join("hdr2sdr.glsl");
        fs::write(&shader_path, glsl).map_err(|e| format!("Failed writing HDR shader: {e}"))?;
        let escaped = shader_path
            .to_string_lossy()
            .replace('\\', "/")
            .replace(':', "\\:");
        Ok(escaped)
    }

    fn spawn_segment(&mut self) -> Result<(), String> {
        let idx = self.segments.len();
        let seg_path = self.work_dir.join(format!("seg_{idx:03}.mkv"));

        // Start per-segment WASAPI capture right before spawning FFmpeg and stamp exact audio_t0;
        // FFmpeg's -progress pipe:1 stream then measures the exact wall-clock startup offset to frame #1.
        let pc_handle = if self.want_pc_audio {
            start_wasapi_capture(
                AudioSource::SystemLoopback,
                &self.work_dir.join(format!("pc_{idx:03}.wav")),
                false,
            )
            .ok()
        } else {
            None
        };
        let mic_handle = if self.want_mic_audio {
            start_wasapi_capture(
                AudioSource::Microphone,
                &self.work_dir.join(format!("mic_{idx:03}.wav")),
                false,
            )
            .ok()
        } else {
            None
        };
        let audio_t0 = Instant::now();

        if pc_handle.is_some() {
            self.pc_audio_enabled = true;
        }
        if mic_handle.is_some() {
            self.mic_audio_enabled = true;
        }

        // Single-monitor capture prefers our native Rust DXGI Desktop Duplication (`DuplicateOutput1`)
        // ported from 2cord: ZERO Windows 10 yellow border, ZERO black box around cursor, and exact
        // 2cord HDR-to-SDR tone-mapping! Falls back cleanly to ddagrab -> gdigrab (never WGC on Win10).
        let backends: &[CaptureBackend] = if !self.target.spans_multiple_monitors && self.target.hdr_enabled {
            &[
                CaptureBackend::DxgiNative,
                CaptureBackend::DdaHdr,
                CaptureBackend::DdaSdr,
                CaptureBackend::GdiGrab,
            ]
        } else if !self.target.spans_multiple_monitors {
            &[
                CaptureBackend::DxgiNative,
                CaptureBackend::DdaSdr,
                CaptureBackend::GdiGrab,
            ]
        } else {
            &[CaptureBackend::GdiGrab]
        };

        let primary_enc = choose_encoder_for_size(&self.encoder, self.target.width, self.target.height);
        let encoders: Vec<&str> = if primary_enc == "libx264" {
            vec!["libx264"]
        } else {
            vec![primary_enc, "libx264"]
        };

        #[cfg(windows)]
        let mut dxgi_handle: Option<DxgiPipeHandle> = None;

        let mut spawned: Result<(Child, Arc<Mutex<ProgressSync>>, JoinHandle<()>), String> =
            Err("No capture backend succeeded.".to_string());
        'outer: for &enc in &encoders {
            for &backend in backends {
                if backend == CaptureBackend::DxgiNative {
                    #[cfg(windows)]
                    match self.spawn_dxgi_ffmpeg_segment(&seg_path, enc, audio_t0) {
                        Ok((c, dx, ps, pt)) => {
                            dxgi_handle = Some(dx);
                            spawned = Ok((c, ps, pt));
                            break 'outer;
                        }
                        Err(e) => {
                            spawned = Err(e);
                            continue;
                        }
                    }
                    #[cfg(not(windows))]
                    continue;
                }
                match self.spawn_ffmpeg_segment(&seg_path, backend, enc, audio_t0) {
                    Ok(v) => {
                        spawned = Ok(v);
                        break 'outer;
                    }
                    Err(e) => {
                        spawned = Err(e);
                    }
                }
            }
        }

        let (child, progress_sync, progress_thread) = match spawned {
            Ok(v) => v,
            Err(e) => {
                if let Some(a) = pc_handle {
                    let _ = a.stop();
                }
                if let Some(m) = mic_handle {
                    let _ = m.stop();
                }
                return Err(e);
            }
        };

        self.current_video_path = Some(seg_path);
        self.current_child = Some(child);
        #[cfg(windows)]
        {
            self.current_dxgi = dxgi_handle;
        }
        self.current_audio_t0 = Some(audio_t0);
        self.current_pc_audio = pc_handle;
        self.current_mic_audio = mic_handle;
        self.current_progress = Some(progress_sync);
        self.current_progress_thread = Some(progress_thread);
        self.segment_started_at = Some(Instant::now());
        Ok(())
    }

    #[cfg(windows)]
    fn spawn_dxgi_ffmpeg_segment(
        &self,
        out_path: &Path,
        encoder: &str,
        audio_t0: Instant,
    ) -> Result<(Child, DxgiPipeHandle, Arc<Mutex<ProgressSync>>, JoinHandle<()>), String> {
        let mut cmd = hidden_command(&self.ffmpeg);
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-progress",
            "pipe:1",
            "-stats_period",
            "0.05",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "nv12",
            "-color_primaries",
            "bt709",
            "-color_trc",
            "bt709",
            "-colorspace",
            "bt709",
            "-color_range",
            "tv",
            "-video_size",
            &format!("{}x{}", self.target.width, self.target.height),
            "-framerate",
            &self.fps.to_string(),
            "-i",
            "pipe:0",
        ]);

        Self::apply_encoder_args(&mut cmd, encoder, self.fps);
        cmd.arg(out_path);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Failed to start FFmpeg NV12 pipe: {e}"))?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "FFmpeg stdin pipe unavailable".to_string())?;

        let dxgi = match spawn_dxgi_pipe(self.target.clone(), self.fps, stdin) {
            Ok(h) => h,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
        };

        let (progress_sync, progress_thread, first_frame_seen) =
            Self::spawn_progress_reader(&mut child, audio_t0)?;

        // Wait briefly to verify FFmpeg accepted the encoder + first NV12 frame cleanly.
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let Ok(Some(status)) = child.try_wait() {
                dxgi.stop();
                let _ = progress_thread.join();
                let mut err_msg = String::new();
                if let Some(mut se) = child.stderr.take() {
                    use std::io::Read;
                    let _ = se.read_to_string(&mut err_msg);
                }
                return Err(format!(
                    "FFmpeg NV12 encoder exited ({status}): {}",
                    err_msg.trim()
                ));
            }
            if first_frame_seen.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        Ok((child, dxgi, progress_sync, progress_thread))
    }

    fn apply_encoder_args(cmd: &mut Command, encoder: &str, fps: u32) {
        match encoder {
            "h264_amf" => {
                cmd.args([
                    "-c:v", "h264_amf", "-usage", "lowlatency", "-quality", "balanced",
                    "-rc", "vbr_peak", "-b:v", "8M", "-maxrate", "12M", "-bufsize", "16M",
                ]);
            }
            "h264_nvenc" => {
                cmd.args([
                    "-c:v", "h264_nvenc", "-preset", "p4", "-bf", "0", "-rc", "vbr",
                    "-b:v", "8M", "-maxrate", "12M", "-bufsize", "16M",
                ]);
            }
            "h264_qsv" => {
                cmd.args([
                    "-c:v", "h264_qsv", "-preset", "veryfast", "-bf", "0",
                    "-b:v", "8M", "-maxrate", "12M", "-bufsize", "16M",
                ]);
            }
            _ => {
                cmd.args([
                    "-c:v", "libx264", "-preset", "ultrafast", "-tune", "zerolatency", "-crf", "23",
                    "-maxrate", "10M", "-bufsize", "16M",
                ]);
            }
        }
        cmd.args([
            "-pix_fmt",
            "yuv420p",
            "-color_primaries",
            "bt709",
            "-color_trc",
            "bt709",
            "-colorspace",
            "bt709",
            "-r",
            &fps.to_string(),
        ]);
    }

    fn spawn_progress_reader(
        child: &mut Child,
        audio_t0: Instant,
    ) -> Result<(Arc<Mutex<ProgressSync>>, JoinHandle<()>, Arc<AtomicBool>), String> {
        let progress_sync = Arc::new(Mutex::new(ProgressSync::default()));
        let first_frame_seen = Arc::new(AtomicBool::new(false));
        let sync_clone = progress_sync.clone();
        let seen_clone = first_frame_seen.clone();
        let stdout = child.stdout.take();

        let progress_thread = std::thread::Builder::new()
            .name("vidsnip-ffprog".into())
            .spawn(move || {
                let Some(out) = stdout else { return };
                let reader = BufReader::new(out);
                for line in reader.lines().map_while(Result::ok) {
                    if let Some(val) = line.strip_prefix("out_time_us=") {
                        if let Ok(us) = val.trim().parse::<i64>() {
                            if us > 0 {
                                let now = Instant::now();
                                let wall_sec = now.saturating_duration_since(audio_t0).as_secs_f64();
                                let raw_offset = (wall_sec - (us as f64 / 1_000_000.0)).max(0.0);
                                if let Ok(mut g) = sync_clone.lock() {
                                    g.min_offset_sec = Some(match g.min_offset_sec {
                                        Some(prev) => prev.min(raw_offset),
                                        None => raw_offset,
                                    });
                                }
                                seen_clone.store(true, Ordering::SeqCst);
                            }
                        }
                    }
                }
            })
            .map_err(|e| format!("Failed to spawn progress reader: {e}"))?;

        Ok((progress_sync, progress_thread, first_frame_seen))
    }

    fn spawn_ffmpeg_segment(
        &self,
        out_path: &Path,
        backend: CaptureBackend,
        encoder: &str,
        audio_t0: Instant,
    ) -> Result<(Child, Arc<Mutex<ProgressSync>>, JoinHandle<()>), String> {
        let mut cmd = hidden_command(&self.ffmpeg);
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-progress",
            "pipe:1",
            "-stats_period",
            "0.02",
        ]);

        match backend {
            CaptureBackend::DxgiNative => unreachable!(),
            CaptureBackend::DdaHdr => {
                let shader_esc = self.write_hdr_shader()?;
                let filter = format!(
                    "ddagrab=output_idx={}:framerate={}:offset_x={}:offset_y={}:video_size={}x{}:output_fmt=rgbaf16:force_fmt=1:draw_mouse=1,hwdownload,format=rgbaf16le,libplacebo=custom_shader_path='{shader_esc}':colorspace=bt709:color_primaries=bt709:color_trc=linear:range=tv:tonemapping=clip:format=yuv420p,setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709:range=tv",
                    self.target.output_idx,
                    self.fps,
                    self.target.local_x,
                    self.target.local_y,
                    self.target.width,
                    self.target.height
                );
                cmd.args(["-filter_complex", &filter]);
            }
            CaptureBackend::DdaSdr => {
                let filter = format!(
                    "ddagrab=output_idx={}:framerate={}:offset_x={}:offset_y={}:video_size={}x{}:draw_mouse=1,hwdownload,format=bgra,format=yuv420p,setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709:range=tv",
                    self.target.output_idx,
                    self.fps,
                    self.target.local_x,
                    self.target.local_y,
                    self.target.width,
                    self.target.height
                );
                cmd.args(["-filter_complex", &filter]);
            }
            CaptureBackend::GdiGrab => {
                cmd.args([
                    "-f",
                    "gdigrab",
                    "-framerate",
                    &self.fps.to_string(),
                    "-offset_x",
                    &self.target.abs_x.to_string(),
                    "-offset_y",
                    &self.target.abs_y.to_string(),
                    "-video_size",
                    &format!("{}x{}", self.target.width, self.target.height),
                    "-draw_mouse",
                    "1",
                    "-i",
                    "desktop",
                    "-vf",
                    "format=yuv420p",
                ]);
            }
        }

        Self::apply_encoder_args(&mut cmd, encoder, self.fps);
        cmd.arg(out_path);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Failed to start FFmpeg capture: {e}"))?;

        let (progress_sync, progress_thread, first_frame_seen) =
            Self::spawn_progress_reader(&mut child, audio_t0)?;

        // Wait on real observable state: FFmpeg finishes initializing ddagrab + libplacebo + encoder
        // and emits its first real encoded frame (out_time_us > 0), OR exits immediately on error.
        let init_deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < init_deadline {
            if let Ok(Some(status)) = child.try_wait() {
                let _ = progress_thread.join();
                let mut err_msg = String::new();
                if let Some(mut se) = child.stderr.take() {
                    use std::io::Read;
                    let _ = se.read_to_string(&mut err_msg);
                }
                return Err(format!(
                    "FFmpeg exited immediately ({status}): {}",
                    err_msg.trim()
                ));
            }
            if first_frame_seen.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        if let Ok(Some(status)) = child.try_wait() {
            let _ = progress_thread.join();
            return Err(format!("FFmpeg exited before first frame ({status})"));
        }

        Ok((child, progress_sync, progress_thread))
    }

    fn stop_current_segment(&mut self) {
        if let Some(t0) = self.segment_started_at.take() {
            self.elapsed_before_pause += t0.elapsed();
        }
        // If native DXGI pipe is running, stop it FIRST — closing FFmpeg's stdin sends clean EOF
        // so FFmpeg flushes every single frame cleanly with zero polling delay!
        #[cfg(windows)]
        let dxgi_first_frame = if let Some(dx) = self.current_dxgi.take() {
            let t0 = dx.first_frame_at.lock().ok().and_then(|g| *g);
            dx.stop();
            t0
        } else {
            None
        };
        #[cfg(not(windows))]
        let dxgi_first_frame: Option<Instant> = None;

        // Stop FFmpeg (or wait for EOF flush if DXGI pipe already closed stdin)
        if let Some(mut child) = self.current_child.take() {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(b"q\n");
                let _ = stdin.flush();
            }
            let deadline = Instant::now() + Duration::from_secs(6);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                }
            }
        }
        // Stop WASAPI immediately after FFmpeg exits, then collect exact head offset.
        let pc_wav = self.current_pc_audio.take().and_then(|h| h.stop().ok());
        let mic_wav = self.current_mic_audio.take().and_then(|h| h.stop().ok());
        if let Some(t) = self.current_progress_thread.take() {
            let _ = t.join();
        }
        let audio_t0 = self.current_audio_t0.take();
        let min_offset = self
            .current_progress
            .take()
            .and_then(|p| p.lock().ok().and_then(|g| g.min_offset_sec));

        if let Some(video_path) = self.current_video_path.take() {
            let ref_wav = pc_wav.as_ref().or(mic_wav.as_ref());
            let wav_dur = ref_wav.and_then(|w| probe_duration(&self.ffmpeg, w));
            // For native DXGI pipe we know the EXACT wall-clock instant video frame #0 was grabbed!
            let audio_head_offset_sec = if let (Some(a0), Some(v0)) = (audio_t0, dxgi_first_frame) {
                let exact = v0.saturating_duration_since(a0).as_secs_f64();
                if let Some(wd) = wav_dur {
                    exact.min((wd - 0.05).max(0.0))
                } else {
                    exact
                }
            } else {
                compute_audio_head_offset(min_offset, wav_dur)
            };
            self.segments.push(RecordedSegment {
                video_path,
                pc_wav,
                mic_wav,
                audio_head_offset_sec,
            });
        }
    }

    pub fn elapsed_sec(&self) -> f64 {
        let active = self
            .segment_started_at
            .map(|t| t.elapsed())
            .unwrap_or(Duration::ZERO);
        (self.elapsed_before_pause + active).as_secs_f64()
    }

    pub fn pause(&mut self) -> Result<(), String> {
        if self.paused {
            return Ok(());
        }
        self.paused = true;
        self.stop_current_segment();
        Ok(())
    }

    pub fn resume(&mut self) -> Result<(), String> {
        if !self.paused {
            return Ok(());
        }
        self.paused = false;
        self.spawn_segment()
    }

    pub fn discard(mut self) {
        self.stop_current_segment();
        let _ = fs::remove_dir_all(&self.work_dir);
    }

    fn mux_segment(
        &self,
        seg: &RecordedSegment,
        out_mp4: &Path,
        faststart: bool,
    ) -> Result<(bool, bool), String> {
        let pc_ok = seg
            .pc_wav
            .as_ref()
            .filter(|p| fs::metadata(p).map(|m| m.len() > 64).unwrap_or(false))
            .cloned();
        let mic_ok = seg
            .mic_wav
            .as_ref()
            .filter(|p| fs::metadata(p).map(|m| m.len() > 64).unwrap_or(false))
            .cloned();

        let offset_arg = format!("{:.3}", seg.audio_head_offset_sec.max(0.0));
        let mut mux = hidden_command(&self.ffmpeg);
        mux.args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
            .arg(&seg.video_path);

        match (&pc_ok, &mic_ok) {
            (Some(pc), Some(mic)) => {
                mux.args(["-ss", &offset_arg])
                    .arg("-i")
                    .arg(pc)
                    .args(["-ss", &offset_arg])
                    .arg("-i")
                    .arg(mic);
                mux.args([
                    "-filter_complex",
                    "[1:a][2:a]amix=inputs=2:duration=longest:dropout_transition=0:normalize=0[aout]",
                    "-map",
                    "0:v:0",
                    "-map",
                    "[aout]",
                    "-c:v",
                    "copy",
                    "-video_track_timescale",
                    "60000",
                    "-c:a",
                    "aac",
                    "-b:a",
                    "192k",
                    "-ar",
                    "48000",
                    "-ac",
                    "2",
                    "-shortest",
                ]);
            }
            (Some(a), None) | (None, Some(a)) => {
                mux.args(["-ss", &offset_arg]).arg("-i").arg(a);
                mux.args([
                    "-map",
                    "0:v:0",
                    "-map",
                    "1:a:0",
                    "-c:v",
                    "copy",
                    "-video_track_timescale",
                    "60000",
                    "-c:a",
                    "aac",
                    "-b:a",
                    "192k",
                    "-ar",
                    "48000",
                    "-ac",
                    "2",
                    "-shortest",
                ]);
            }
            (None, None) => {
                mux.args(["-c:v", "copy", "-video_track_timescale", "60000", "-an"]);
            }
        }

        if faststart {
            mux.args(["-movflags", "+faststart"]);
        }
        mux.arg(out_mp4);

        let out = mux
            .output()
            .map_err(|e| format!("Failed muxing MP4: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "FFmpeg mux error: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        Ok((pc_ok.is_some(), mic_ok.is_some()))
    }

    pub fn finish(self) -> Result<RecordingResult, String> {
        let out_dir = recordings_dir()?;
        self.finish_in_dir(&out_dir)
    }

    pub fn finish_in_dir(mut self, out_dir: &Path) -> Result<RecordingResult, String> {
        self.stop_current_segment();

        let valid_segments: Vec<&RecordedSegment> = self
            .segments
            .iter()
            .filter(|s| fs::metadata(&s.video_path).map(|m| m.len() > 256).unwrap_or(false))
            .collect();

        if valid_segments.is_empty() {
            let _ = fs::remove_dir_all(&self.work_dir);
            return Err("No video frames were captured.".to_string());
        }

        fs::create_dir_all(out_dir).map_err(|e| format!("Failed creating output folder: {e}"))?;
        let file_name = format!("VidSnip_{}.mp4", timestamp_slug());
        let final_path = out_dir.join(&file_name);

        let (has_pc_audio, has_mic_audio) = if valid_segments.len() == 1 {
            match self.mux_segment(valid_segments[0], &final_path, true) {
                Ok(flags) => flags,
                Err(e) => {
                    let _ = fs::remove_dir_all(&self.work_dir);
                    return Err(e);
                }
            }
        } else {
            // Pause/Resume: mux each segment with its own exact A/V head offset, then concat cleanly!
            let mut muxed_paths: Vec<PathBuf> = Vec::with_capacity(valid_segments.len());
            let mut any_pc = false;
            let mut any_mic = false;
            for (i, seg) in valid_segments.iter().enumerate() {
                let seg_mp4 = self.work_dir.join(format!("muxed_{i:03}.mp4"));
                match self.mux_segment(seg, &seg_mp4, false) {
                    Ok((pc, mic)) => {
                        any_pc |= pc;
                        any_mic |= mic;
                        muxed_paths.push(seg_mp4);
                    }
                    Err(e) => {
                        let _ = fs::remove_dir_all(&self.work_dir);
                        return Err(e);
                    }
                }
            }
            let list_file = self.work_dir.join("concat.txt");
            let mut list_body = String::new();
            for p in &muxed_paths {
                let s = p.to_string_lossy().replace('\'', "'\\''");
                list_body.push_str(&format!("file '{s}'\n"));
            }
            if let Err(e) = fs::write(&list_file, list_body) {
                let _ = fs::remove_dir_all(&self.work_dir);
                return Err(format!("Failed writing concat list: {e}"));
            }
            let out = hidden_command(&self.ffmpeg)
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-y",
                    "-f",
                    "concat",
                    "-safe",
                    "0",
                    "-i",
                ])
                .arg(&list_file)
                .args(["-c", "copy", "-movflags", "+faststart"])
                .arg(&final_path)
                .output()
                .map_err(|e| format!("Failed concatenating segments: {e}"))?;
            if !out.status.success() {
                let _ = fs::remove_dir_all(&self.work_dir);
                return Err(format!(
                    "FFmpeg concat error: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
            (any_pc, any_mic)
        };

        let _ = fs::remove_dir_all(&self.work_dir);

        let size_bytes = fs::metadata(&final_path).map(|m| m.len()).unwrap_or(0);
        let duration_sec = probe_duration(&self.ffmpeg, &final_path).unwrap_or(self.elapsed_sec());

        Ok(RecordingResult {
            path: final_path.to_string_lossy().to_string(),
            file_name,
            duration_sec,
            size_bytes,
            width: self.target.width,
            height: self.target.height,
            has_pc_audio,
            has_mic_audio,
        })
    }
}

/// Probe media duration in seconds using ffmpeg/ffprobe without console flash.
pub fn probe_duration(ffmpeg: &Path, media_path: &Path) -> Option<f64> {
    let ffprobe = ffmpeg.with_file_name("ffprobe.exe");
    let probe_bin = if ffprobe.is_file() {
        ffprobe
    } else {
        PathBuf::from("ffprobe.exe")
    };
    let out = hidden_command(&probe_bin)
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(media_path)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout).trim().parse::<f64>().ok()
}

/// Quick-trim a video between start_sec and end_sec into a new MP4 (frame-accurate re-encode).
pub fn trim_video(
    input_path: &Path,
    start_sec: f64,
    end_sec: f64,
    replace_original: bool,
) -> Result<TrimResult, String> {
    if !input_path.is_file() {
        return Err("Video file no longer exists.".to_string());
    }
    let start = start_sec.max(0.0);
    let dur = (end_sec - start).max(0.1);
    if end_sec <= start + 0.05 {
        return Err("Trim end must be after trim start.".to_string());
    }

    let ffmpeg = find_ffmpeg()?;
    let encoder = detect_best_encoder(&ffmpeg);

    let stem = input_path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "VidSnip".to_string());
    let parent = input_path.parent().unwrap_or_else(|| Path::new("."));
    let temp_out = parent.join(format!("{stem}_trim_{}.mp4", timestamp_slug()));

    let mut cmd = hidden_command(&ffmpeg);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-ss",
        &format!("{start:.3}"),
        "-i",
    ])
    .arg(input_path)
    .args(["-t", &format!("{dur:.3}")]);

    match encoder.as_str() {
        "h264_amf" => {
            cmd.args(["-c:v", "h264_amf", "-quality", "balanced", "-rc", "cqp", "-qp_i", "19", "-qp_p", "21"]);
        }
        "h264_nvenc" => {
            cmd.args(["-c:v", "h264_nvenc", "-preset", "p4", "-cq", "20"]);
        }
        "h264_qsv" => {
            cmd.args(["-c:v", "h264_qsv", "-preset", "veryfast", "-global_quality", "20"]);
        }
        _ => {
            cmd.args(["-c:v", "libx264", "-preset", "veryfast", "-crf", "19"]);
        }
    }

    cmd.args(["-pix_fmt", "yuv420p", "-c:a", "aac", "-b:a", "192k", "-movflags", "+faststart"])
        .arg(&temp_out);

    let out = cmd.output().map_err(|e| format!("Failed trimming video: {e}"))?;
    if !out.status.success() {
        let _ = fs::remove_file(&temp_out);
        return Err(format!(
            "Trim failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }

    let final_path = if replace_original {
        fs::rename(&temp_out, input_path).map_err(|e| format!("Could not replace file: {e}"))?;
        input_path.to_path_buf()
    } else {
        temp_out
    };

    let size_bytes = fs::metadata(&final_path).map(|m| m.len()).unwrap_or(0);
    let duration_sec = probe_duration(&ffmpeg, &final_path).unwrap_or(dur);
    let file_name = final_path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();

    Ok(TrimResult {
        path: final_path.to_string_lossy().to_string(),
        file_name,
        duration_sec,
        size_bytes,
    })
}

/// Export up to 30 seconds of a recording to a crisp palette-optimized animated GIF.
pub fn export_gif(
    input_path: &Path,
    start_sec: f64,
    end_sec: f64,
    fps: u32,
    max_width: u32,
) -> Result<GifResult, String> {
    if !input_path.is_file() {
        return Err("Video file no longer exists.".to_string());
    }
    let start = start_sec.max(0.0);
    let raw_dur = (end_sec - start).max(0.1);
    let dur = raw_dur.min(30.0); // Match Windows 11 Snipping Tool 30-second GIF cap cleanly
    let fps = fps.clamp(8, 25);
    let max_w = max_width.clamp(320, 1280);

    let ffmpeg = find_ffmpeg()?;
    let stem = input_path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "VidSnip".to_string());
    let parent = input_path.parent().unwrap_or_else(|| Path::new("."));
    let gif_path = parent.join(format!("{stem}.gif"));

    let vf = format!(
        "fps={fps},scale='min({max_w},iw)':-1:flags=lanczos,split[s0][s1];[s0]palettegen=max_colors=256:stats_mode=diff[p];[s1][p]paletteuse=dither=sierra2_4a"
    );

    let out = hidden_command(&ffmpeg)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-ss",
            &format!("{start:.3}"),
            "-t",
            &format!("{dur:.3}"),
            "-i",
        ])
        .arg(input_path)
        .args(["-vf", &vf, "-loop", "0"])
        .arg(&gif_path)
        .output()
        .map_err(|e| format!("Failed exporting GIF: {e}"))?;

    if !out.status.success() {
        return Err(format!(
            "GIF export failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }

    let size_bytes = fs::metadata(&gif_path).map(|m| m.len()).unwrap_or(0);
    let file_name = gif_path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();

    Ok(GifResult {
        path: gif_path.to_string_lossy().to_string(),
        file_name,
        size_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::monitors::{query_desktop_layout, resolve_capture_target, Rect};

    #[test]
    fn ultrawide_above_4096_uses_libx264_fallback() {
        assert_eq!(choose_encoder_for_size("h264_amf", 5120, 1440), "libx264");
        assert_eq!(choose_encoder_for_size("h264_amf", 2560, 1440), "h264_amf");
        assert_eq!(choose_encoder_for_size("h264_nvenc", 4096, 2160), "h264_nvenc");
        assert_eq!(choose_encoder_for_size("h264_nvenc", 4098, 1080), "libx264");
    }

    #[test]
    fn audio_head_offset_compensates_and_clamps() {
        assert!((compute_audio_head_offset(Some(0.550), Some(3.0)) - 0.515).abs() < 1e-6);
        assert_eq!(compute_audio_head_offset(Some(0.020), Some(3.0)), 0.0);
        assert_eq!(compute_audio_head_offset(None, Some(3.0)), 0.0);
        assert!((compute_audio_head_offset(Some(1.2), Some(0.4)) - 0.35).abs() < 1e-6);
    }

    #[test]
    fn finds_ffmpeg_and_hardware_encoder() {
        let ff = find_ffmpeg().expect("ffmpeg should be installed on this machine");
        let enc = detect_best_encoder(&ff);
        assert!(
            matches!(enc.as_str(), "h264_amf" | "h264_nvenc" | "h264_qsv" | "libx264"),
            "unexpected encoder: {enc}"
        );
    }

    #[test]
    #[ignore]
    fn real_capture_pause_resume_trim_and_gif_roundtrip() {
        let layout = query_desktop_layout();
        assert!(!layout.monitors.is_empty(), "need at least 1 monitor");
        let m = &layout.monitors[0];
        let sel = Rect {
            x: m.x + 100,
            y: m.y + 100,
            width: 640,
            height: 360,
        };
        let target = resolve_capture_target(&sel, &layout.monitors).unwrap();
        let mut rec = ActiveRecording::start(target, 30, true, false).expect("start recording");
        std::thread::sleep(Duration::from_millis(1200));
        rec.pause().expect("pause");
        std::thread::sleep(Duration::from_millis(400));
        rec.resume().expect("resume");
        std::thread::sleep(Duration::from_millis(1200));
        let res = rec.finish().expect("finish recording");

        println!(
            "CAPTURE_OK: {} | {}x{} | {:.2}s | {} bytes | pc_audio={} | encoder={}",
            res.file_name,
            res.width,
            res.height,
            res.duration_sec,
            res.size_bytes,
            res.has_pc_audio,
            detect_best_encoder(&find_ffmpeg().unwrap())
        );

        let mp4 = PathBuf::from(&res.path);
        assert!(mp4.is_file() && res.size_bytes > 5_000, "MP4 must be valid");
        assert!(res.duration_sec >= 1.2, "duration too short: {}", res.duration_sec);

        let trimmed = trim_video(&mp4, 0.2, 1.3, false).expect("trim video");
        println!(
            "TRIM_OK: {} | {:.2}s | {} bytes",
            trimmed.file_name, trimmed.duration_sec, trimmed.size_bytes
        );
        let trim_path = PathBuf::from(&trimmed.path);
        assert!(trim_path.is_file() && trimmed.size_bytes > 2_000);

        let gif = export_gif(&trim_path, 0.0, 1.0, 15, 480).expect("export gif");
        println!("GIF_OK: {} | {} bytes", gif.file_name, gif.size_bytes);
        let gif_path = PathBuf::from(&gif.path);
        assert!(gif_path.is_file() && gif.size_bytes > 500);

        // Clean up temporary test artifacts from Rob's Screen Recordings folder!
        let _ = fs::remove_file(&mp4);
        let _ = fs::remove_file(&trim_path);
        let _ = fs::remove_file(&gif_path);
    }
}
