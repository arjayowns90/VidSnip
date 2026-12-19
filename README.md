# VidSnip

Lightweight, headless Windows 10 video snipping tool inspired by Windows 11 Snipping Tool.

## What it does
- Runs silently in the background (no main window, no tray clutter) and starts automatically with Windows.
- Press **`Win + Shift + R`** anywhere to drag a capture box on any monitor.
- Floating pill bar sits outside your capture area (auto-hides on full-monitor captures) and stays pinned above apps/players when you click play behind it:
  - **`● Record`** for manual start/stop, or one-click **`5s` / `10s` / `15s` / `30s`** timed clips.
  - **`MP4`** or **`GIF`** output.
  - **`🔊 PC Audio`** (native Win32 WASAPI loopback) & **`🎙 Mic`** toggles with automatic A/V startup-offset alignment.
- Automatic behind-the-scenes **HDR-to-SDR GPU tone-mapping** on Windows HDR displays (`ddagrab` 16-bit scRGB + `libplacebo` custom GLSL shader).
- Automatically copies the finished clip straight to your clipboard (`Ctrl + V` into chat/Discord/anywhere) and saves to `%USERPROFILE%\Videos\Screen Recordings`.

## Requirements
- Windows 10 (64-bit) with WebView2 Runtime
- `ffmpeg` and `ffprobe` on `PATH` (hardware-accelerated via `h264_amf`, `h264_nvenc`, `h264_qsv`, or `libx264` fallback)

## Build
```powershell
npm test
npm run build
```
