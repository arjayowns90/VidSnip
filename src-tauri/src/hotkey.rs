/// Native Windows global hotkey listener for Win + Shift + R (zero extra crate dependencies).
#[cfg(windows)]
pub fn spawn_global_hotkey<F>(on_trigger: F) -> Result<(), String>
where
    F: Fn() + Send + 'static,
{
    use std::sync::mpsc;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN,
    };
    use windows::Win32::UI::WindowsAndMessaging::{GetMessageW, MSG, WM_HOTKEY};

    const HOTKEY_ID: i32 = 0x5653; // 'VS'
    const VK_R: u32 = 0x52;

    let (tx, rx) = mpsc::channel::<Result<(), String>>();

    std::thread::Builder::new()
        .name("vidsnip-hotkey".into())
        .spawn(move || unsafe {
            let mods = HOT_KEY_MODIFIERS(MOD_WIN.0 | MOD_SHIFT.0 | MOD_NOREPEAT.0);
            if let Err(e) = RegisterHotKey(None, HOTKEY_ID, mods, VK_R) {
                let _ = tx.send(Err(format!(
                    "Could not register Win+Shift+R (another app may hold it): {e}"
                )));
                return;
            }
            let _ = tx.send(Ok(()));

            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                if msg.message == WM_HOTKEY && msg.wParam.0 as i32 == HOTKEY_ID {
                    on_trigger();
                }
            }
            let _ = UnregisterHotKey(None, HOTKEY_ID);
        })
        .map_err(|e| format!("Failed to spawn hotkey thread: {e}"))?;

    rx.recv()
        .unwrap_or_else(|_| Err("Hotkey thread terminated unexpectedly".to_string()))
}

#[cfg(not(windows))]
pub fn spawn_global_hotkey<F>(_on_trigger: F) -> Result<(), String>
where
    F: Fn() + Send + 'static,
{
    Ok(())
}
