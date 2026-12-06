//! Forwards restored when Orrery starts, when the user asks for that
//! (*Restore at start* on Connections).
//!
//! While it is on, every forward the user starts is remembered with the
//! local port it got, and forgotten when stopped; at the next start each is
//! started again on that port once its cluster is connected. A forward that
//! cannot start then (its cluster stays offline, the port is taken) stays
//! remembered for the start after. While it is off nothing is written.
//!
//! The file holds no secrets: contexts, namespaces, names and port numbers,
//! in `forwards.json` in the platform's configuration folder.

use std::path::{Path, PathBuf};
use std::time::Duration;

use gpui_kit::*;
use orrery_core::{ClusterId, Kind, ObjectKey};
use serde_json::{Value, json};

use crate::state::AppState;

/// How long restoring waits for clusters to connect.
const RESTORE_FOR: Duration = Duration::from_secs(120);

#[derive(Clone, Debug, PartialEq)]
pub struct Saved {
    pub target: ObjectKey,
    pub port: u16,
    pub local: u16,
}

/// What is remembered, as a global.
#[derive(Default)]
pub struct SavedForwards {
    path: Option<PathBuf>,
    pub restore: bool,
    pub forwards: Vec<Saved>,
    /// Remembered forwards that did not come back at this start, and why;
    /// shown on Connections until started again or restoring is turned off.
    pub failed: Vec<(Saved, String)>,
}

impl Global for SavedForwards {}

/// Loads what was saved and, when restoring is on, starts it again as
/// clusters connect.
pub fn init(state: Entity<AppState>, cx: &mut App) {
    let path = config_dir().map(|d| d.join("forwards.json"));
    let (restore, forwards) = path
        .as_deref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|text| parse(&text))
        .unwrap_or_default();
    cx.set_global(SavedForwards {
        path,
        restore,
        forwards: forwards.clone(),
        failed: Vec::new(),
    });
    if !restore || forwards.is_empty() {
        return;
    }
    cx.spawn(async move |cx| {
        let mut pending = forwards;
        let start = std::time::Instant::now();
        while !pending.is_empty() && start.elapsed() < RESTORE_FOR {
            cx.background_executor().timer(Duration::from_secs(1)).await;
            let (manager, wanted) = cx.update(|cx| {
                let saved = cx.global::<SavedForwards>();
                let wanted = if saved.restore {
                    saved.forwards.clone()
                } else {
                    Vec::new()
                };
                (state.read(cx).manager.clone(), wanted)
            });
            // Restoring was turned off, or the user stopped one meanwhile.
            pending.retain(|s| wanted.contains(s));
            let running = manager.forwards();
            let mut failed = Vec::new();
            pending.retain(|s| {
                // The user started it again meanwhile.
                if running
                    .iter()
                    .any(|f| f.target == s.target && f.port == s.port)
                {
                    return false;
                }
                // Not yet: the cluster is not connected (or the account may
                // not forward, which may change once it has said so).
                if manager.forward_blocked(&s.target).is_some() {
                    return true;
                }
                match manager.start_forward(&s.target, s.port, Some(s.local)) {
                    Ok(_) => false,
                    Err(why) => {
                        tracing::warn!(
                            target: "orrery::forward",
                            name = %s.target.name, port = s.port, local = s.local,
                            "could not restore the forward: {why}"
                        );
                        failed.push((s.clone(), why));
                        false
                    }
                }
            });
            if !failed.is_empty() {
                cx.update(|cx| report(failed, cx));
            }
        }
        let late: Vec<_> = pending
            .into_iter()
            .map(|s| {
                tracing::warn!(
                    target: "orrery::forward",
                    name = %s.target.name, port = s.port,
                    "not restored: the cluster did not connect"
                );
                let why = match cx.update(|cx| state.read(cx).manager.forward_blocked(&s.target)) {
                    Some(why) => why,
                    None => "Its cluster did not connect in time".to_string(),
                };
                (s, why)
            })
            .collect();
        if !late.is_empty() {
            cx.update(|cx| report(late, cx));
        }
    })
    .detach();
}

/// Shows forwards that could not be restored.
fn report(failed: Vec<(Saved, String)>, cx: &mut App) {
    let saved = cx.global_mut::<SavedForwards>();
    if !saved.restore {
        return;
    }
    saved.failed.extend(failed);
    cx.refresh_windows();
}

/// Remembers a forward the user started (when restoring is on).
pub fn remember(target: &ObjectKey, port: u16, local: u16, cx: &mut App) {
    let saved = cx.global_mut::<SavedForwards>();
    saved
        .failed
        .retain(|(s, _)| !(s.target == *target && s.port == port));
    if !saved.restore {
        return;
    }
    saved
        .forwards
        .retain(|s| !(s.target == *target && s.port == port));
    saved.forwards.push(Saved {
        target: target.clone(),
        port,
        local,
    });
    write(saved);
}

/// Forgets a forward the user stopped.
pub fn forget(target: &ObjectKey, port: u16, cx: &mut App) {
    let saved = cx.global_mut::<SavedForwards>();
    saved
        .failed
        .retain(|(s, _)| !(s.target == *target && s.port == port));
    let before = saved.forwards.len();
    saved
        .forwards
        .retain(|s| !(s.target == *target && s.port == port));
    if saved.forwards.len() != before {
        write(saved);
    }
}

/// Turns restoring on (remembering the forwards running now) or off
/// (forgetting all).
pub fn set_restore(on: bool, running: Vec<Saved>, cx: &mut App) {
    let saved = cx.global_mut::<SavedForwards>();
    saved.restore = on;
    saved.forwards = if on { running } else { Vec::new() };
    saved.failed.clear();
    write(saved);
}

/// Remembered forwards that did not come back, and why.
pub fn failed(cx: &App) -> Vec<(Saved, String)> {
    cx.try_global::<SavedForwards>()
        .map(|s| s.failed.clone())
        .unwrap_or_default()
}

pub fn restoring(cx: &App) -> bool {
    cx.try_global::<SavedForwards>().is_some_and(|s| s.restore)
}

fn write(saved: &SavedForwards) {
    let Some(path) = &saved.path else {
        return;
    };
    let text = serialize(saved.restore, &saved.forwards);
    if let Err(e) = write_file(path, &text) {
        tracing::warn!(target: "orrery::forward", "could not save the forwards: {e}");
    }
}

fn write_file(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Written aside and renamed, so a crash never leaves half a file.
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

fn serialize(restore: bool, forwards: &[Saved]) -> String {
    let list: Vec<Value> = forwards
        .iter()
        .map(|s| {
            json!({
                "context": s.target.cluster.as_str(),
                "kind": s.target.kind.meta().kind,
                "namespace": s.target.namespace.as_deref(),
                "name": &*s.target.name,
                "port": s.port,
                "local": s.local,
            })
        })
        .collect();
    let doc = json!({ "restore": restore, "forwards": list });
    serde_json::to_string_pretty(&doc).unwrap_or_default() + "\n"
}

/// What a saved file says; entries it cannot read are skipped.
fn parse(text: &str) -> (bool, Vec<Saved>) {
    let Ok(doc) = serde_json::from_str::<Value>(text) else {
        return (false, Vec::new());
    };
    let restore = doc["restore"].as_bool().unwrap_or(false);
    let forwards = doc["forwards"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|f| {
            let kind = match f["kind"].as_str()? {
                "Pod" => Kind::Pod,
                "Service" => Kind::Service,
                _ => return None,
            };
            let port = |k: &str| f[k].as_u64().and_then(|n| u16::try_from(n).ok());
            Some(Saved {
                target: ObjectKey::new(
                    ClusterId::new(f["context"].as_str()?),
                    kind,
                    Some(f["namespace"].as_str()?),
                    f["name"].as_str()?,
                ),
                port: port("port").filter(|p| *p > 0)?,
                local: port("local")?,
            })
        })
        .collect();
    (restore, forwards)
}

/// Orrery's configuration folder, or `None` without a home directory.
/// `ORRERY_CONFIG_DIR` overrides it.
fn config_dir() -> Option<PathBuf> {
    config_dir_for(std::env::consts::OS, |k| std::env::var_os(k))
}

fn config_dir_for(os: &str, env: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
    let var = |k: &str| env(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(d) = var("ORRERY_CONFIG_DIR") {
        return Some(d);
    }
    match os {
        "macos" => {
            var("HOME").map(|h| h.join("Library").join("Application Support").join("Orrery"))
        }
        "windows" => var("APPDATA")
            .or_else(|| var("USERPROFILE").map(|h| h.join("AppData").join("Roaming")))
            .map(|d| d.join("Orrery")),
        _ => var("XDG_CONFIG_HOME")
            .or_else(|| var("HOME").map(|h| h.join(".config")))
            .map(|d| d.join("orrery")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::prelude::rust_2024::test;

    #[test]
    fn forwards_survive_a_round_trip() {
        let forwards = vec![
            Saved {
                target: ObjectKey::new(ClusterId::new("kind-dev"), Kind::Pod, Some("web"), "web-1"),
                port: 8080,
                local: 8080,
            },
            Saved {
                target: ObjectKey::new(ClusterId::new("prod"), Kind::Service, Some("api"), "api"),
                port: 443,
                local: 18443,
            },
        ];
        let text = serialize(true, &forwards);
        assert_eq!(parse(&text), (true, forwards));
        // Unreadable entries are skipped, the rest kept; a broken file is
        // nothing.
        let mixed = r#"{"restore": true, "forwards": [
            {"context": "c", "kind": "Deployment", "namespace": "n", "name": "x", "port": 1, "local": 1},
            {"context": "c", "kind": "Pod", "namespace": "n", "name": "x", "port": 70000, "local": 1},
            {"context": "c", "kind": "Pod", "namespace": "n", "name": "ok", "port": 80, "local": 0}
        ]}"#;
        let (restore, read) = parse(mixed);
        assert!(restore);
        assert_eq!(read.len(), 1);
        assert_eq!(&*read[0].target.name, "ok");
        assert_eq!(parse("{nope"), (false, Vec::new()));
    }

    #[test]
    fn config_folder_per_platform() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| std::ffi::OsString::from(v))
            }
        };
        assert_eq!(
            config_dir_for("linux", env(&[("HOME", "/h")])),
            Some(PathBuf::from("/h/.config/orrery"))
        );
        assert_eq!(
            config_dir_for("linux", env(&[("HOME", "/h"), ("XDG_CONFIG_HOME", "/x")])),
            Some(PathBuf::from("/x/orrery"))
        );
        assert_eq!(
            config_dir_for("macos", env(&[("HOME", "/h")])),
            Some(PathBuf::from("/h/Library/Application Support/Orrery"))
        );
        assert_eq!(
            config_dir_for("windows", env(&[("APPDATA", "C:\\A")])),
            Some(PathBuf::from("C:\\A").join("Orrery"))
        );
        assert_eq!(
            config_dir_for("linux", env(&[("HOME", "/h"), ("ORRERY_CONFIG_DIR", "/o")])),
            Some(PathBuf::from("/o"))
        );
        assert_eq!(config_dir_for("linux", env(&[])), None);
    }
}
