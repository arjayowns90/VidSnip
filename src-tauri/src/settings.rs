//! Persistent VidSnip settings (%APPDATA%\VidSnip\settings.json),
//! clip history scanning, and safe auto-cleanup of old unpinned VidSnip clips.

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppSettings {
    /// Auto-delete unpinned VidSnip clips older than this many days (0 = Off, default = 7).
    pub auto_delete_days: u32,
    /// Optional custom save folder; None/empty uses %USERPROFILE%\Videos\Screen Recordings.
    pub save_dir: Option<String>,
    pub default_pc_audio: bool,
    pub default_mic_audio: bool,
    pub default_format: String, // "mp4" | "gif"
    /// Basenames (e.g. "VidSnip_2026-12-19_17-00-00.mp4") protected from auto-delete.
    #[serde(default)]
    pub pinned_files: Vec<String>,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            auto_delete_days: 7,
            save_dir: None,
            default_pc_audio: true,
            default_mic_audio: false,
            default_format: "mp4".to_string(),
            pinned_files: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipEntry {
    pub file_name: String,
    pub path: String,
    pub format: String, // "mp4" | "gif"
    pub size_bytes: u64,
    pub modified_ms: u64,
    pub pinned: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CleanupReport {
    pub deleted_count: u32,
    pub freed_bytes: u64,
}

pub fn settings_file_path() -> PathBuf {
    let base = std::env::var("APPDATA")
        .or_else(|_| std::env::var("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir());
    base.join("VidSnip").join("settings.json")
}

pub fn default_save_dir() -> Result<PathBuf, String> {
    let base = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .map(PathBuf::from)
        .map_err(|_| "Could not determine user profile folder".to_string())?;
    let dir = base.join("Videos").join("Screen Recordings");
    fs::create_dir_all(&dir).map_err(|e| format!("Failed to create recordings folder: {e}"))?;
    Ok(dir)
}

pub fn resolve_save_dir(settings: &AppSettings) -> Result<PathBuf, String> {
    if let Some(ref custom) = settings.save_dir {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            fs::create_dir_all(&p)
                .map_err(|e| format!("Failed to access save folder '{}': {e}", p.display()))?;
            return Ok(p);
        }
    }
    default_save_dir()
}

pub fn load_settings() -> AppSettings {
    let path = settings_file_path();
    let Ok(raw) = fs::read_to_string(&path) else {
        return AppSettings::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

pub fn save_settings(settings: &AppSettings) -> Result<(), String> {
    let path = settings_file_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Failed creating settings dir: {e}"))?;
    }
    let json = serde_json::to_string_pretty(settings)
        .map_err(|e| format!("Failed serializing settings: {e}"))?;
    fs::write(&path, json).map_err(|e| format!("Failed writing settings: {e}"))
}

/// Only manage files created by VidSnip (never touch unrelated videos/files in the folder!).
pub fn is_vidsnip_clip_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    (lower.starts_with("vidsnip_") || lower.starts_with("videosnip_"))
        && (lower.ends_with(".mp4") || lower.ends_with(".gif"))
}

pub fn list_clips_in_dir(dir: &Path, pinned: &[String]) -> Vec<ClipEntry> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut items: Vec<ClipEntry> = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().map(|s| s.to_string_lossy().to_string()) else {
            continue;
        };
        if !is_vidsnip_clip_name(&name) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let modified_ms = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let format = if name.to_ascii_lowercase().ends_with(".gif") {
            "gif".to_string()
        } else {
            "mp4".to_string()
        };
        let is_pinned = pinned.iter().any(|p| p.eq_ignore_ascii_case(&name));
        items.push(ClipEntry {
            file_name: name,
            path: path.to_string_lossy().to_string(),
            format,
            size_bytes: meta.len(),
            modified_ms,
            pinned: is_pinned,
        });
    }
    items.sort_by(|a, b| b.modified_ms.cmp(&a.modified_ms));
    items
}

pub fn cleanup_old_clips_in_dir(
    dir: &Path,
    max_age_days: u32,
    pinned: &[String],
    now: SystemTime,
) -> CleanupReport {
    if max_age_days == 0 {
        return CleanupReport {
            deleted_count: 0,
            freed_bytes: 0,
        };
    }
    let cutoff = Duration::from_secs(u64::from(max_age_days) * 86_400);
    let Ok(rd) = fs::read_dir(dir) else {
        return CleanupReport {
            deleted_count: 0,
            freed_bytes: 0,
        };
    };
    let mut deleted_count = 0u32;
    let mut freed_bytes = 0u64;

    for entry in rd.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().map(|s| s.to_string_lossy().to_string()) else {
            continue;
        };
        if !is_vidsnip_clip_name(&name) {
            continue;
        }
        if pinned.iter().any(|p| p.eq_ignore_ascii_case(&name)) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let Ok(modified) = meta.modified() else {
            continue;
        };
        let Ok(age) = now.duration_since(modified) else {
            continue;
        };
        if age >= cutoff {
            let sz = meta.len();
            if fs::remove_file(&path).is_ok() {
                deleted_count += 1;
                freed_bytes = freed_bytes.saturating_add(sz);
            }
        }
    }
    CleanupReport {
        deleted_count,
        freed_bytes,
    }
}

pub fn cleanup_old_clips(settings: &AppSettings) -> CleanupReport {
    let Ok(dir) = resolve_save_dir(settings) else {
        return CleanupReport {
            deleted_count: 0,
            freed_bytes: 0,
        };
    };
    cleanup_old_clips_in_dir(
        &dir,
        settings.auto_delete_days,
        &settings.pinned_files,
        SystemTime::now(),
    )
}

/// Reveal a specific file in Windows File Explorer (`explorer.exe /select,"<path>"`),
/// or open the folder directly if the path is a directory.
#[cfg(windows)]
pub fn open_in_explorer(target: &Path) -> Result<(), String> {
    use std::process::Command;
    if target.is_file() {
        Command::new("explorer.exe")
            .arg(format!("/select,{}", target.display()))
            .spawn()
            .map_err(|e| format!("Failed opening Explorer: {e}"))?;
    } else {
        let dir = if target.is_dir() {
            target
        } else {
            target.parent().unwrap_or(target)
        };
        Command::new("explorer.exe")
            .arg(dir)
            .spawn()
            .map_err(|e| format!("Failed opening folder: {e}"))?;
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn open_in_explorer(_target: &Path) -> Result<(), String> {
    Ok(())
}

/// Open a native Windows folder picker dialog (IFileOpenDialog with FOS_PICKFOLDERS).
#[cfg(windows)]
pub fn pick_folder_dialog(initial_dir: Option<&Path>) -> Result<Option<String>, String> {
    use windows::core::PCWSTR;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::UI::Shell::{
        FileOpenDialog, IFileOpenDialog, IShellItem, SHCreateItemFromParsingName,
        FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
    };

    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        struct Guard;
        impl Drop for Guard {
            fn drop(&mut self) {
                unsafe {
                    CoUninitialize();
                }
            }
        }
        let _g = Guard;

        let dlg: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| format!("FileOpenDialog failed: {e}"))?;
        let opts = dlg.GetOptions().unwrap_or_default();
        let _ = dlg.SetOptions(opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM);
        let title: Vec<u16> = "Choose VidSnip Save Folder\0".encode_utf16().collect();
        let _ = dlg.SetTitle(PCWSTR(title.as_ptr()));

        if let Some(dir) = initial_dir {
            let wide: Vec<u16> = dir
                .to_string_lossy()
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            if let Ok(item) = SHCreateItemFromParsingName::<PCWSTR, _, IShellItem>(
                PCWSTR(wide.as_ptr()),
                None,
            ) {
                let _ = dlg.SetFolder(&item);
            }
        }

        if dlg.Show(None).is_err() {
            return Ok(None);
        }
        let result = dlg
            .GetResult()
            .map_err(|e| format!("GetResult failed: {e}"))?;
        let pwstr = result
            .GetDisplayName(SIGDN_FILESYSPATH)
            .map_err(|e| format!("GetDisplayName failed: {e}"))?;
        let path_str = pwstr
            .to_string()
            .map_err(|e| format!("Invalid folder path: {e}"))?;
        CoTaskMemFree(Some(pwstr.0 as *const _));
        Ok(Some(path_str))
    }
}

#[cfg(not(windows))]
pub fn pick_folder_dialog(_initial_dir: Option<&Path>) -> Result<Option<String>, String> {
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_name_filter_only_matches_vidsnip_media() {
        assert!(is_vidsnip_clip_name("VidSnip_2026-12-19_17-00-00.mp4"));
        assert!(is_vidsnip_clip_name("VidSnip_2026-12-19_17-00-00.gif"));
        assert!(is_vidsnip_clip_name("VideoSnip_2026-12-19_12-00-00.mp4"));
        assert!(!is_vidsnip_clip_name("family_movie.mp4"));
        assert!(!is_vidsnip_clip_name("VidSnip_notes.txt"));
    }

    #[test]
    fn cleanup_respects_age_pins_and_unrelated_files() {
        let dir = std::env::temp_dir().join(format!("vidsnip_cleanup_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let old_clip = dir.join("VidSnip_2026-12-01_10-00-00.mp4");
        let pinned_clip = dir.join("VidSnip_2026-12-01_11-00-00.mp4");
        let fresh_clip = dir.join("VidSnip_2026-12-19_17-00-00.mp4");
        let unrelated = dir.join("unrelated.mp4");

        fs::write(&old_clip, vec![1u8; 100]).unwrap();
        fs::write(&pinned_clip, vec![2u8; 100]).unwrap();
        fs::write(&fresh_clip, vec![3u8; 100]).unwrap();
        fs::write(&unrelated, vec![4u8; 100]).unwrap();

        // Simulate `now` being 10 days in the future for old/pinned/unrelated, and check fresh stays if cutoff > 0
        let future = SystemTime::now() + Duration::from_secs(10 * 86_400);
        let pinned = vec!["VidSnip_2026-12-01_11-00-00.mp4".to_string()];

        // First test auto_delete_days = 0 (Off) deletes nothing
        let off = cleanup_old_clips_in_dir(&dir, 0, &pinned, future);
        assert_eq!(off.deleted_count, 0);
        assert!(old_clip.exists());

        // With 7-day cutoff and `now` 10 days ahead: old_clip + fresh_clip deleted, pinned + unrelated kept!
        let rep = cleanup_old_clips_in_dir(&dir, 7, &pinned, future);
        assert_eq!(rep.deleted_count, 2);
        assert_eq!(rep.freed_bytes, 200);
        assert!(!old_clip.exists());
        assert!(pinned_clip.exists(), "pinned clip must never be auto-deleted");
        assert!(unrelated.exists(), "unrelated file must never be touched");

        let _ = fs::remove_dir_all(&dir);
    }
}
