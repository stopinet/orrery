//! GPUI bridge for [`orrery_update::UpdateManager`].
//!
//! Mirrors the updater's `tokio::sync::watch::Receiver<UpdateState>` into a GPUI
//! global on the GPUI executor so views read update state synchronously without
//! ever blocking the UI thread.

use std::sync::Arc;

use gpui_kit::component::WindowExt as _;
use gpui_kit::component::notification::Notification;
use gpui_kit::*;
use orrery_update::{InstallMode, UpdateConfig, UpdateManager, UpdateState};

/// Application version compiled from `Cargo.toml`.
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

struct UpdaterGlobal {
    manager: Arc<UpdateManager>,
    state: UpdateState,
}

impl Global for UpdaterGlobal {}

/// Starts the background updater and bridges its state changes into GPUI.
pub fn init(auto_update: bool, cx: &mut App) {
    let config = UpdateConfig::for_app(CURRENT_VERSION, auto_update);
    let manager = UpdateManager::start(config);
    let mut rx = manager.subscribe();
    let initial = rx.borrow().clone();
    cx.set_global(UpdaterGlobal {
        manager,
        state: initial,
    });
    cx.spawn(async move |cx| {
        while rx.changed().await.is_ok() {
            let next = rx.borrow().clone();
            cx.update(|cx| {
                if cx.has_global::<UpdaterGlobal>() {
                    cx.global_mut::<UpdaterGlobal>().state = next;
                }
                cx.refresh_windows();
            });
        }
    })
    .detach();
}

/// Stops background update checks on application quit.
pub fn shutdown(cx: &App) {
    if let Some(g) = cx.try_global::<UpdaterGlobal>() {
        g.manager.shutdown();
    }
}

/// Returns the latest observed [`UpdateState`].
pub fn state(cx: &App) -> UpdateState {
    cx.try_global::<UpdaterGlobal>()
        .map(|g| g.state.clone())
        .unwrap_or_default()
}

/// Returns the detected [`InstallMode`] (self-update vs notify-only).
pub fn install_mode(cx: &App) -> Option<InstallMode> {
    cx.try_global::<UpdaterGlobal>()
        .map(|g| g.manager.install_mode().clone())
}

/// Updates whether periodic background checks are enabled.
pub fn set_auto_update(enabled: bool, cx: &App) {
    if let Some(g) = cx.try_global::<UpdaterGlobal>() {
        g.manager.set_auto_update(enabled);
    }
}

/// Triggers an immediate update check (Settings page shows live status inline).
pub fn check_now(cx: &App) {
    if let Some(g) = cx.try_global::<UpdaterGlobal>() {
        g.manager.check_now();
    }
}

/// Triggers an immediate update check and pushes a toast notification once the
/// check settles (used from the command palette when the user is on any page).
pub fn check_now_with_toast(window: &mut Window, cx: &mut App) {
    let Some(manager) = cx.try_global::<UpdaterGlobal>().map(|g| g.manager.clone()) else {
        return;
    };
    let mut rx = manager.subscribe();
    manager.check_now();
    window
        .spawn(cx, async move |cx| {
            while rx.changed().await.is_ok() {
                let st = rx.borrow().clone();
                let toast = match st {
                    UpdateState::UpToDate => Some(
                        Notification::success(format!("Orrery v{CURRENT_VERSION} is up to date."))
                            .title("No updates available"),
                    ),
                    UpdateState::ReadyToRestart { version, .. } => Some(
                        Notification::success(format!(
                            "Orrery v{version} is ready. Click \"Restart to update\" in the title bar."
                        ))
                        .title("Update ready"),
                    ),
                    UpdateState::UpdateAvailable { version, .. } => Some(
                        Notification::info(format!(
                            "Orrery v{version} is available on GitHub Releases."
                        ))
                        .title("Update available"),
                    ),
                    UpdateState::Failed(err) => Some(
                        Notification::warning(format!("Could not check for updates: {err}"))
                            .title("Update check failed"),
                    ),
                    UpdateState::Idle
                    | UpdateState::Checking
                    | UpdateState::Downloading { .. }
                    | UpdateState::Installing { .. } => None,
                };
                if let Some(n) = toast {
                    let _ = cx.update(|window, cx| window.push_notification(n, cx));
                    break;
                }
            }
        })
        .detach();
}

/// Spawns the detached restart helper and quits Orrery cleanly so the staged
/// update takes effect.
pub fn restart_to_update(window: &mut Window, cx: &mut App) {
    let Some(manager) = cx.try_global::<UpdaterGlobal>().map(|g| g.manager.clone()) else {
        return;
    };
    match manager.restart_and_apply() {
        Ok(()) => cx.quit(),
        Err(err) => {
            tracing::error!(target: "orrery::update", "restart failed: {err}");
            window.push_notification(
                Notification::error(format!("Could not restart to apply update: {err}"))
                    .title("Update restart failed"),
                cx,
            );
        }
    }
}

/// Formats a compact download progress label (e.g. `42%` or `3.4 MB`).
pub fn format_progress(downloaded: u64, total: Option<u64>) -> String {
    if let Some(total) = total
        && total > 0
    {
        let pct = ((downloaded as f64 / total as f64) * 100.0).clamp(0.0, 100.0);
        return format!("{pct:.0}%");
    }
    let mb = downloaded as f64 / (1024.0 * 1024.0);
    if mb >= 1.0 {
        format!("{mb:.1} MB")
    } else {
        format!("{} KB", downloaded / 1024)
    }
}
