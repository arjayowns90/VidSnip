use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioSource {
    SystemLoopback,
    Microphone,
}

pub struct WasapiCaptureHandle {
    stop_flag: Arc<AtomicBool>,
    paused_flag: Arc<AtomicBool>,
    reset_clock_flag: Arc<AtomicBool>,
    join: Option<JoinHandle<Result<PathBuf, String>>>,
    pub path: PathBuf,
}

impl WasapiCaptureHandle {
    pub fn set_paused(&self, paused: bool) {
        self.paused_flag.store(paused, Ordering::SeqCst);
    }

    /// Unpause capture and reset its wall-clock baseline to zero (called the instant video frame #1 arrives).
    pub fn start_synced_now(&self) {
        self.reset_clock_flag.store(true, Ordering::SeqCst);
        self.paused_flag.store(false, Ordering::SeqCst);
    }

    pub fn stop(mut self) -> Result<PathBuf, String> {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(j) = self.join.take() {
            match j.join() {
                Ok(res) => res,
                Err(_) => Err("Audio capture thread panicked".to_string()),
            }
        } else {
            Ok(self.path)
        }
    }
}

/// Write a standard 44-byte RIFF WAVE header for 16-bit signed PCM.
fn write_wav_header<W: Write>(w: &mut W, sample_rate: u32, channels: u16, data_bytes: u32) -> std::io::Result<()> {
    let byte_rate = sample_rate * (channels as u32) * 2;
    let block_align = channels * 2;
    let riff_size = 36u32.saturating_add(data_bytes);

    w.write_all(b"RIFF")?;
    w.write_all(&riff_size.to_le_bytes())?;
    w.write_all(b"WAVE")?;
    w.write_all(b"fmt ")?;
    w.write_all(&16u32.to_le_bytes())?; // PCM fmt chunk size
    w.write_all(&1u16.to_le_bytes())?; // WAVE_FORMAT_PCM
    w.write_all(&channels.to_le_bytes())?;
    w.write_all(&sample_rate.to_le_bytes())?;
    w.write_all(&byte_rate.to_le_bytes())?;
    w.write_all(&block_align.to_le_bytes())?;
    w.write_all(&16u16.to_le_bytes())?; // bits per sample
    w.write_all(b"data")?;
    w.write_all(&data_bytes.to_le_bytes())?;
    Ok(())
}

/// Convert float32 or int16/24/32 interleaved WASAPI samples into 16-bit signed PCM.
pub fn convert_to_pcm16(raw: &[u8], is_float: bool, bits_per_sample: u16, out: &mut Vec<u8>) {
    out.clear();
    if is_float && bits_per_sample == 32 {
        out.reserve(raw.len() / 2);
        for chunk in raw.chunks_exact(4) {
            let f = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            let clamped = f.clamp(-1.0, 1.0);
            let s = (clamped * 32767.0) as i16;
            out.extend_from_slice(&s.to_le_bytes());
        }
    } else if bits_per_sample == 16 {
        out.extend_from_slice(raw);
    } else if bits_per_sample == 32 {
        out.reserve(raw.len() / 2);
        for chunk in raw.chunks_exact(4) {
            let v = i32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            let s = (v >> 16) as i16;
            out.extend_from_slice(&s.to_le_bytes());
        }
    } else if bits_per_sample == 24 {
        out.reserve((raw.len() / 3) * 2);
        for chunk in raw.chunks_exact(3) {
            let s = i16::from_le_bytes([chunk[1], chunk[2]]);
            out.extend_from_slice(&s.to_le_bytes());
        }
    }
}

#[cfg(windows)]
pub fn start_wasapi_capture(
    source: AudioSource,
    out_path: &Path,
    start_paused: bool,
) -> Result<WasapiCaptureHandle, String> {
    use std::sync::mpsc;

    let path = out_path.to_path_buf();
    let path_thread = path.clone();
    let stop_flag = Arc::new(AtomicBool::new(false));
    let paused_flag = Arc::new(AtomicBool::new(start_paused));
    let reset_clock_flag = Arc::new(AtomicBool::new(false));
    let stop_c = stop_flag.clone();
    let paused_c = paused_flag.clone();
    let reset_c = reset_clock_flag.clone();

    let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();

    let join = std::thread::Builder::new()
        .name(format!("vidsnip-audio-{source:?}"))
        .spawn(move || run_wasapi_thread(source, path_thread, stop_c, paused_c, reset_c, ready_tx))
        .map_err(|e| format!("Failed to spawn audio thread: {e}"))?;

    match ready_rx.recv_timeout(Duration::from_secs(4)) {
        Ok(Ok(())) => Ok(WasapiCaptureHandle {
            stop_flag,
            paused_flag,
            reset_clock_flag,
            join: Some(join),
            path,
        }),
        Ok(Err(e)) => {
            stop_flag.store(true, Ordering::SeqCst);
            let _ = join.join();
            Err(e)
        }
        Err(_) => {
            stop_flag.store(true, Ordering::SeqCst);
            let _ = join.join();
            Err(format!("Timed out initializing {source:?} audio capture"))
        }
    }
}

#[cfg(windows)]
fn run_wasapi_thread(
    source: AudioSource,
    out_path: PathBuf,
    stop_flag: Arc<AtomicBool>,
    paused_flag: Arc<AtomicBool>,
    reset_clock_flag: Arc<AtomicBool>,
    ready_tx: std::sync::mpsc::Sender<Result<(), String>>,
) -> Result<PathBuf, String> {
    use windows::Win32::Media::Audio::{
        eCapture, eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator,
        MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
        AUDCLNT_STREAMFLAGS_LOOPBACK, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
    };
    use windows::core::GUID;
    use windows::Win32::Media::Multimedia::WAVE_FORMAT_IEEE_FLOAT;
    const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID =
        GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
        COINIT_MULTITHREADED,
    };

    const WAVE_FORMAT_EXTENSIBLE_TAG: u16 = 0xFFFE;

    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }

    struct ComGuard;
    impl Drop for ComGuard {
        fn drop(&mut self) {
            unsafe {
                CoUninitialize();
            }
        }
    }
    let _com = ComGuard;

    let init_res = unsafe {
        (|| -> Result<(IAudioClient, IAudioCaptureClient, u32, u16, u16, bool), String> {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                    .map_err(|e| format!("MMDeviceEnumerator failed: {e}"))?;
            let data_flow = match source {
                AudioSource::SystemLoopback => eRender,
                AudioSource::Microphone => eCapture,
            };
            let device = enumerator
                .GetDefaultAudioEndpoint(data_flow, eConsole)
                .map_err(|e| format!("No default {source:?} device found: {e}"))?;

            let client: IAudioClient = device
                .Activate(CLSCTX_ALL, None)
                .map_err(|e| format!("IAudioClient Activate failed: {e}"))?;

            let fmt_ptr: *mut WAVEFORMATEX = client
                .GetMixFormat()
                .map_err(|e| format!("GetMixFormat failed: {e}"))?;

            let fmt = *fmt_ptr;
            let sample_rate = fmt.nSamplesPerSec;
            let channels = fmt.nChannels;
            let bits_per_sample = fmt.wBitsPerSample;
            let is_float = if fmt.wFormatTag == WAVE_FORMAT_IEEE_FLOAT as u16 {
                true
            } else if fmt.wFormatTag == WAVE_FORMAT_EXTENSIBLE_TAG {
                let ext = *(fmt_ptr as *const WAVEFORMATEXTENSIBLE);
                let sub = ext.SubFormat;
                sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
            } else {
                false
            };

            let stream_flags = match source {
                AudioSource::SystemLoopback => AUDCLNT_STREAMFLAGS_LOOPBACK,
                AudioSource::Microphone => 0,
            };

            // 100 ms buffer in 100-nanosecond units
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    stream_flags,
                    1_000_000,
                    0,
                    fmt_ptr,
                    None,
                )
                .map_err(|e| format!("IAudioClient Initialize failed: {e}"))?;

            CoTaskMemFree(Some(fmt_ptr as *const _));

            let capture: IAudioCaptureClient = client
                .GetService()
                .map_err(|e| format!("IAudioCaptureClient GetService failed: {e}"))?;

            client
                .Start()
                .map_err(|e| format!("IAudioClient Start failed: {e}"))?;

            Ok((client, capture, sample_rate, channels, bits_per_sample, is_float))
        })()
    };

    let (client, capture, sample_rate, channels, bits_per_sample, is_float) = match init_res {
        Ok(v) => v,
        Err(e) => {
            let _ = ready_tx.send(Err(e.clone()));
            return Err(e);
        }
    };

    let file = match File::create(&out_path) {
        Ok(f) => f,
        Err(e) => {
            let msg = format!("Failed to create wav file: {e}");
            let _ = ready_tx.send(Err(msg.clone()));
            return Err(msg);
        }
    };
    let mut writer = BufWriter::new(file);
    if let Err(e) = write_wav_header(&mut writer, sample_rate, channels, 0) {
        let msg = format!("Failed to write wav header: {e}");
        let _ = ready_tx.send(Err(msg.clone()));
        return Err(msg);
    }

    let _ = ready_tx.send(Ok(()));

    let bytes_per_frame_out = (channels as usize) * 2;
    let bytes_per_frame_in = (channels as usize) * ((bits_per_sample as usize) / 8);
    let mut total_data_bytes: u64 = 0;
    let mut pcm_buf: Vec<u8> = Vec::with_capacity(16384);
    let mut active_frames_written: u64 = 0;
    let mut active_duration = Duration::ZERO;
    let mut last_tick = Instant::now();

    while !stop_flag.load(Ordering::Relaxed) {
        let now = Instant::now();
        if reset_clock_flag.swap(false, Ordering::SeqCst) {
            last_tick = now;
        }
        let dt = now.saturating_duration_since(last_tick);
        last_tick = now;
        let is_paused = paused_flag.load(Ordering::Relaxed);
        if !is_paused {
            active_duration += dt;
        }

        let mut got_packet = false;
        unsafe {
            loop {
                let pkt_len = match capture.GetNextPacketSize() {
                    Ok(n) => n,
                    Err(_) => break,
                };
                if pkt_len == 0 {
                    break;
                }
                let mut data_ptr: *mut u8 = std::ptr::null_mut();
                let mut num_frames = 0u32;
                let mut flags = 0u32;
                if capture
                    .GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)
                    .is_err()
                {
                    break;
                }
                got_packet = true;
                if !is_paused && num_frames > 0 {
                    // Only pad real silent loopback gaps (> 50 ms = 5 missed WASAPI packets) so
                    // continuous playing audio NEVER gets false silence injected from 10 ms jitter.
                    let expected_frames =
                        ((active_duration.as_secs_f64()) * (sample_rate as f64)) as u64;
                    if source == AudioSource::SystemLoopback
                        && expected_frames > active_frames_written + (sample_rate as u64 / 20)
                    {
                        let gap_frames = expected_frames
                            .saturating_sub(active_frames_written)
                            .saturating_sub(num_frames as u64);
                        if gap_frames > 0 {
                            let gap_bytes = (gap_frames as usize) * bytes_per_frame_out;
                            let zeros = vec![0u8; gap_bytes.min(192_000)];
                            let mut rem = gap_bytes;
                            while rem > 0 {
                                let n = rem.min(zeros.len());
                                let _ = writer.write_all(&zeros[..n]);
                                total_data_bytes += n as u64;
                                rem -= n;
                            }
                            active_frames_written += gap_frames;
                        }
                    }

                    if (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0 || data_ptr.is_null() {
                        let nbytes = (num_frames as usize) * bytes_per_frame_out;
                        pcm_buf.clear();
                        pcm_buf.resize(nbytes, 0);
                        let _ = writer.write_all(&pcm_buf);
                        total_data_bytes += nbytes as u64;
                    } else {
                        let raw_len = (num_frames as usize) * bytes_per_frame_in;
                        let slice = std::slice::from_raw_parts(data_ptr, raw_len);
                        convert_to_pcm16(slice, is_float, bits_per_sample, &mut pcm_buf);
                        let _ = writer.write_all(&pcm_buf);
                        total_data_bytes += pcm_buf.len() as u64;
                    }
                    active_frames_written += num_frames as u64;
                }
                let _ = capture.ReleaseBuffer(num_frames);
            }
        }

        // If loopback is completely silent (Windows emits 0 packets during silence), pad silence
        // only once > 50 ms behind and keep a 20 ms cushion so we never overtake a queued packet.
        if !got_packet && !is_paused && source == AudioSource::SystemLoopback {
            let expected_frames = ((active_duration.as_secs_f64()) * (sample_rate as f64)) as u64;
            let cushion = sample_rate as u64 / 50;
            if expected_frames > active_frames_written + (sample_rate as u64 / 20) {
                let pad_frames = expected_frames
                    .saturating_sub(cushion)
                    .saturating_sub(active_frames_written);
                if pad_frames > 0 {
                    let pad_bytes = (pad_frames as usize) * bytes_per_frame_out;
                    pcm_buf.clear();
                    pcm_buf.resize(pad_bytes.min(96_000), 0);
                    let mut rem = pad_bytes;
                    while rem > 0 {
                        let n = rem.min(pcm_buf.len());
                        let _ = writer.write_all(&pcm_buf[..n]);
                        total_data_bytes += n as u64;
                        rem -= n;
                    }
                    active_frames_written += pad_frames;
                }
            }
        }

        std::thread::sleep(Duration::from_millis(5));
    }

    unsafe {
        let _ = client.Stop();
    }

    let _ = writer.flush();
    if let Ok(mut f) = writer.into_inner() {
        let _ = f.seek(SeekFrom::Start(0));
        let capped = total_data_bytes.min(u32::MAX as u64) as u32;
        let _ = write_wav_header(&mut f, sample_rate, channels, capped);
        let _ = f.flush();
    }

    Ok(out_path)
}

#[cfg(not(windows))]
pub fn start_wasapi_capture(
    _source: AudioSource,
    out_path: &Path,
    _start_paused: bool,
) -> Result<WasapiCaptureHandle, String> {
    Err(format!("WASAPI audio capture is Windows-only ({})", out_path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_ieee_float_to_pcm16() {
        let samples: [f32; 3] = [-1.0, 0.0, 1.0];
        let mut raw = Vec::new();
        for s in samples {
            raw.extend_from_slice(&s.to_le_bytes());
        }
        let mut out = Vec::new();
        convert_to_pcm16(&raw, true, 32, &mut out);
        assert_eq!(out.len(), 6);
        assert_eq!(i16::from_le_bytes([out[0], out[1]]), -32767);
        assert_eq!(i16::from_le_bytes([out[2], out[3]]), 0);
        assert_eq!(i16::from_le_bytes([out[4], out[5]]), 32767);
    }
}
