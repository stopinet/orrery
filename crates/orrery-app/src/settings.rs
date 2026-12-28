//! User preferences persisted in `settings.json` in the configuration folder:
//! appearance theme and extra kubeconfig file paths.
//!
//! Only file paths and UI preferences are saved here—never kubeconfig contents,
//! tokens, or secrets.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui_kit::component::WindowExt as _;
use gpui_kit::component::notification::Notification;
use gpui_kit::*;
use orrery_kube::{ClusterManager, ReloadSummary};
use serde_json::{Value, json};

use crate::state::AppState;

/// Appearance preference.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ThemeMode {
    #[default]
    Dark,
    Light,
    System,
}

impl ThemeMode {
    pub const ALL: [Self; 3] = [Self::Dark, Self::Light, Self::System];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
            Self::System => "system",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Dark => "Dark",
            Self::Light => "Light",
            Self::System => "System",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "dark" => Some(Self::Dark),
            "light" => Some(Self::Light),
            "system" => Some(Self::System),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub theme: ThemeMode,
    /// Additional kubeconfig files merged after `KUBECONFIG` / `~/.kube/config`.
    pub extra_kubeconfigs: Vec<PathBuf>,
    /// Whether Orrery checks for (and stages) updates automatically in the background.
    pub auto_update: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: ThemeMode::default(),
            extra_kubeconfigs: Vec::new(),
            auto_update: true,
        }
    }
}

#[derive(Default)]
struct SettingsGlobal {
    path: Option<PathBuf>,
    data: Settings,
}

impl Global for SettingsGlobal {}

/// Loads saved settings from disk (before the cluster manager or window opens).
pub fn load() -> Settings {
    crate::config::dir()
        .map(|d| d.join("settings.json"))
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|text| parse(&text))
        .unwrap_or_default()
}

/// Installs the loaded settings as a GPUI global.
pub fn init(data: Settings, cx: &mut App) {
    let path = crate::config::dir().map(|d| d.join("settings.json"));
    cx.set_global(SettingsGlobal { path, data });
}

pub fn theme_mode(cx: &App) -> ThemeMode {
    cx.try_global::<SettingsGlobal>()
        .map(|g| g.data.theme)
        .unwrap_or_default()
}

pub fn extra_kubeconfigs(cx: &App) -> Vec<PathBuf> {
    cx.try_global::<SettingsGlobal>()
        .map(|g| g.data.extra_kubeconfigs.clone())
        .unwrap_or_default()
}

pub fn auto_update(cx: &App) -> bool {
    cx.try_global::<SettingsGlobal>()
        .map(|g| g.data.auto_update)
        .unwrap_or(true)
}

pub fn set_auto_update(enabled: bool, cx: &mut App) {
    let changed = {
        let g = cx.default_global::<SettingsGlobal>();
        if g.data.auto_update == enabled {
            false
        } else {
            g.data.auto_update = enabled;
            true
        }
    };
    if changed {
        persist(cx);
    }
    crate::updater::set_auto_update(enabled, cx);
    cx.refresh_windows();
}

pub fn set_theme(mode: ThemeMode, window: &Window, cx: &mut App) {
    let changed = {
        let g = cx.default_global::<SettingsGlobal>();
        if g.data.theme == mode {
            false
        } else {
            g.data.theme = mode;
            true
        }
    };
    if changed {
        persist(cx);
    }
    crate::theme::apply(mode, window.appearance(), cx);
    cx.refresh_windows();
}

/// Opens a file picker to add one or more kubeconfig files, persists their
/// paths, and reloads `ClusterManager` live.
pub fn prompt_add_kubeconfig(state: Entity<AppState>, window: &mut Window, cx: &mut App) {
    let picked = cx.prompt_for_paths(PathPromptOptions {
        files: true,
        directories: false,
        multiple: true,
        prompt: Some("Add kubeconfig".into()),
    });
    window
        .spawn(cx, async move |cx| {
            let paths = match picked.await {
                Ok(Ok(Some(paths))) if !paths.is_empty() => paths,
                Ok(Err(e)) => {
                    let _ = cx.update(|window, cx| {
                        window.push_notification(
                            Notification::error(format!("Could not open file picker: {e}")),
                            cx,
                        );
                    });
                    return;
                }
                _ => return,
            };
            let rx = cx.update(|_, cx| {
                let manager = state.read(cx).manager.clone();
                let updated = update_extra_kubeconfigs(cx, |list| {
                    for p in paths {
                        if !p.as_os_str().is_empty() && !list.contains(&p) {
                            list.push(p);
                        }
                    }
                });
                manager.set_extra_kubeconfigs(updated)
            });
            if let Ok(rx) = rx
                && let Ok(summary) = rx.await
            {
                let _ = cx.update(|window, cx| notify_reload(summary, window, cx));
            }
        })
        .detach();
}

/// Removes a user-added extra kubeconfig path and reloads `ClusterManager`.
pub fn remove_kubeconfig(
    path: PathBuf,
    manager: Arc<ClusterManager>,
    window: &mut Window,
    cx: &mut App,
) {
    let updated = update_extra_kubeconfigs(cx, |list| list.retain(|p| p != &path));
    let rx = manager.set_extra_kubeconfigs(updated);
    window
        .spawn(cx, async move |cx| {
            if let Ok(summary) = rx.await {
                let _ = cx.update(|window, cx| notify_reload(summary, window, cx));
            }
        })
        .detach();
}

/// Reloads kubeconfig files on demand and shows a status toast.
pub fn reload_kubeconfig(state: Entity<AppState>, window: &mut Window, cx: &mut App) {
    let rx = state.read(cx).manager.reload_kubeconfig();
    window
        .spawn(cx, async move |cx| {
            if let Ok(summary) = rx.await {
                let _ = cx.update(|window, cx| notify_reload(summary, window, cx));
            }
        })
        .detach();
}

fn update_extra_kubeconfigs(cx: &mut App, f: impl FnOnce(&mut Vec<PathBuf>)) -> Vec<PathBuf> {
    let list = {
        let g = cx.default_global::<SettingsGlobal>();
        f(&mut g.data.extra_kubeconfigs);
        g.data.extra_kubeconfigs.clone()
    };
    persist(cx);
    list
}

fn notify_reload(summary: ReloadSummary, window: &mut Window, cx: &mut App) {
    if let Some(first) = summary.errors.first() {
        let more = if summary.errors.len() > 1 {
            format!(" (+{} more)", summary.errors.len() - 1)
        } else {
            String::new()
        };
        window.push_notification(
            Notification::warning(format!("Kubeconfig error: {first}{more}")),
            cx,
        );
        return;
    }
    let msg = reload_message(&summary);
    window.push_notification(Notification::success(msg).title("Kubeconfig reloaded"), cx);
}

fn reload_message(summary: &ReloadSummary) -> String {
    let mut parts = Vec::new();
    if summary.added > 0 {
        parts.push(format!("{} added", summary.added));
    }
    if summary.updated > 0 {
        parts.push(format!("{} updated", summary.updated));
    }
    if summary.removed > 0 {
        parts.push(format!("{} removed", summary.removed));
    }
    let noun = if summary.total == 1 {
        "context"
    } else {
        "contexts"
    };
    if parts.is_empty() {
        format!("Up to date ({} {noun}).", summary.total)
    } else {
        format!("{} ({} {noun} total).", parts.join(", "), summary.total)
    }
}

fn persist(cx: &App) {
    let Some(g) = cx.try_global::<SettingsGlobal>() else {
        return;
    };
    let Some(path) = g.path.as_deref() else {
        return;
    };
    let text = serialize(&g.data);
    save(path, &text);
}

fn save(path: &Path, text: &str) {
    crate::config::write_file_async(path.to_path_buf(), text.to_string(), "settings");
}

pub fn serialize(settings: &Settings) -> String {
    let paths: Vec<String> = settings
        .extra_kubeconfigs
        .iter()
        .filter_map(|p| p.to_str().map(str::to_string))
        .collect();
    let doc = json!({
        "theme": settings.theme.as_str(),
        "extra_kubeconfigs": paths,
        "auto_update": settings.auto_update,
    });
    serde_json::to_string_pretty(&doc).unwrap_or_default() + "\n"
}

pub fn parse(text: &str) -> Settings {
    let Ok(doc) = serde_json::from_str::<Value>(text) else {
        return Settings::default();
    };
    let theme = doc["theme"]
        .as_str()
        .and_then(ThemeMode::parse)
        .unwrap_or_default();
    let mut extra_kubeconfigs = Vec::new();
    if let Some(arr) = doc["extra_kubeconfigs"].as_array() {
        for item in arr.iter().filter_map(|v| v.as_str()) {
            if item.is_empty() {
                continue;
            }
            let p = PathBuf::from(item);
            if !extra_kubeconfigs.contains(&p) {
                extra_kubeconfigs.push(p);
            }
        }
    }
    let auto_update = doc["auto_update"].as_bool().unwrap_or(true);
    Settings {
        theme,
        extra_kubeconfigs,
        auto_update,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::prelude::rust_2024::test;

    #[test]
    fn settings_round_trip() {
        let s = Settings {
            theme: ThemeMode::Light,
            extra_kubeconfigs: vec![
                PathBuf::from("/home/user/.kube/work.yaml"),
                PathBuf::from("/home/user/.kube/staging.yaml"),
            ],
            auto_update: false,
        };
        assert_eq!(parse(&serialize(&s)), s);
    }

    #[test]
    fn invalid_or_unknown_settings_fall_back_safely() {
        assert_eq!(parse("{broken"), Settings::default());
        assert_eq!(
            parse(r#"{"theme": "neon", "extra_kubeconfigs": ["", "/a", "/a", "/b"]}"#),
            Settings {
                theme: ThemeMode::Dark,
                extra_kubeconfigs: vec![PathBuf::from("/a"), PathBuf::from("/b")],
                auto_update: true,
            }
        );
    }

    #[test]
    fn reload_message_formats_changes() {
        assert_eq!(
            reload_message(&ReloadSummary {
                total: 2,
                ..Default::default()
            }),
            "Up to date (2 contexts)."
        );
        assert_eq!(
            reload_message(&ReloadSummary {
                added: 1,
                updated: 2,
                removed: 1,
                total: 3,
                errors: vec![],
            }),
            "1 added, 2 updated, 1 removed (3 contexts total)."
        );
    }
}
