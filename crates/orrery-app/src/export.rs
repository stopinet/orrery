//! Shared clipboard copy and file export helpers with user notifications.

use std::path::PathBuf;

use gpui_kit::component::WindowExt as _;
use gpui_kit::component::notification::Notification;
use gpui_kit::*;

/// Copies `text` to the system clipboard and pushes a confirmation toast.
pub fn copy_text(text: String, label: impl Into<String>, window: &mut Window, cx: &mut App) {
    let label = label.into();
    cx.write_to_clipboard(ClipboardItem::new_string(text));
    window.push_notification(Notification::success(format!("Copied {label}.")), cx);
}

/// Opens a save dialog for `suggested_name`, writes `text` on a background
/// thread, and reports success or failure via a notification.
pub fn save_text(
    suggested_name: String,
    label: String,
    text: String,
    window: &mut Window,
    cx: &mut App,
) {
    let dir = default_export_dir();
    let picked = cx.prompt_for_new_path(&dir, Some(&suggested_name));
    window
        .spawn(cx, async move |cx| {
            let path = match picked.await {
                Ok(Ok(Some(path))) => path,
                Ok(Err(e)) => {
                    let _ = cx.update(|window, cx| {
                        window.push_notification(
                            Notification::error(format!("Could not open save dialog: {e}")),
                            cx,
                        );
                    });
                    return;
                }
                _ => return,
            };
            let write_path = path.clone();
            let result = cx
                .background_executor()
                .spawn(async move { std::fs::write(&write_path, text.as_bytes()) })
                .await;
            let _ = cx.update(|window, cx| match result {
                Ok(()) => {
                    let file = path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| path.display().to_string());
                    window.push_notification(
                        Notification::success(format!("Saved {label} to {file}.")),
                        cx,
                    );
                }
                Err(e) => {
                    window.push_notification(
                        Notification::error(format!("Could not save {label}: {e}")),
                        cx,
                    );
                }
            });
        })
        .detach();
}

fn default_export_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}
