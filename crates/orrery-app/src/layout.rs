//! The panes, the page each shows and its clusters, restored when Orrery
//! starts.
//!
//! Written to `layout.json` in the configuration folder whenever they
//! change. It holds no secrets: page names, contexts, namespaces and object
//! names. A page that cannot be shown again (a custom resource, which is
//! only known once its cluster is read, or an object on a context that is
//! gone) comes back as the cluster hub.

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;

use gpui_kit::*;
use orrery_core::{ClusterId, Kind, ObjectKey};
use serde_json::{Value, json};

use crate::nav::Page;
use crate::state::AppState;

/// One pane as saved.
#[derive(Clone, Debug, PartialEq)]
pub struct SavedPane {
    pub page: Page,
    /// Its clusters; `None` for every cluster (so contexts added later are
    /// in it too).
    pub scope: Option<Vec<ClusterId>>,
}

/// Saved window geometry and state.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SavedWindow {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub maximized: bool,
    pub fullscreen: bool,
}

impl SavedWindow {
    pub fn from_window_bounds(wb: WindowBounds) -> Self {
        let b = wb.get_bounds();
        Self {
            x: f32::from(b.origin.x).round(),
            y: f32::from(b.origin.y).round(),
            width: f32::from(b.size.width).round(),
            height: f32::from(b.size.height).round(),
            maximized: matches!(wb, WindowBounds::Maximized(_)),
            fullscreen: matches!(wb, WindowBounds::Fullscreen(_)),
        }
    }

    pub fn is_valid(self) -> bool {
        [self.x, self.y, self.width, self.height]
            .into_iter()
            .all(f32::is_finite)
            && self.width >= 400.
            && self.height >= 300.
    }

    /// Converts saved geometry to GPUI [`WindowBounds`], ensuring the window
    /// overlaps at least one active display (re-centering onto the primary
    /// display if saved on a now-disconnected monitor).
    pub fn to_window_bounds_on(self, displays: &[Bounds<Pixels>]) -> Option<WindowBounds> {
        if !self.is_valid() {
            return None;
        }
        let w = self.width.clamp(960., 16384.);
        let h = self.height.clamp(600., 16384.);
        let mut rect = Bounds::new(point(px(self.x), px(self.y)), size(px(w), px(h)));
        if !displays.is_empty() && !displays.iter().any(|d| visible_on(rect, *d)) {
            let primary = displays[0];
            let pw = f32::from(primary.size.width);
            let ph = f32::from(primary.size.height);
            let fw = w.min(pw).max(960.0_f32.min(pw));
            let fh = h.min(ph).max(600.0_f32.min(ph));
            let fx = f32::from(primary.origin.x) + ((pw - fw) / 2.0).max(0.0);
            let fy = f32::from(primary.origin.y) + ((ph - fh) / 2.0).max(0.0);
            rect = Bounds::new(
                point(px(fx.round()), px(fy.round())),
                size(px(fw.round()), px(fh.round())),
            );
        }
        Some(if self.fullscreen {
            WindowBounds::Fullscreen(rect)
        } else if self.maximized {
            WindowBounds::Maximized(rect)
        } else {
            WindowBounds::Windowed(rect)
        })
    }
}

/// Whether `win` overlaps `display` enough to be visible and draggable.
fn visible_on(win: Bounds<Pixels>, display: Bounds<Pixels>) -> bool {
    let wx0 = f32::from(win.origin.x);
    let wy0 = f32::from(win.origin.y);
    let wx1 = wx0 + f32::from(win.size.width);
    let wy1 = wy0 + f32::from(win.size.height);
    let dx0 = f32::from(display.origin.x);
    let dy0 = f32::from(display.origin.y);
    let dx1 = dx0 + f32::from(display.size.width);
    let dy1 = dy0 + f32::from(display.size.height);
    let overlap_w = wx1.min(dx1) - wx0.max(dx0);
    let overlap_h = wy1.min(dy1) - wy0.max(dy0);
    overlap_w >= 100. && overlap_h >= 80.
}

#[derive(Clone, Debug, PartialEq)]
pub struct Layout {
    pub panes: Vec<SavedPane>,
    pub active: usize,
    /// First pane's share of the content width when split.
    pub split_ratio: Option<f32>,
    /// Last window position, size, and state.
    pub window: Option<SavedWindow>,
}

/// Reads the saved layout from disk, if present and valid.
pub fn load() -> Option<Layout> {
    let path = crate::config::dir()?.join("layout.json");
    let text = std::fs::read_to_string(path).ok()?;
    parse(&text)
}

/// Restores the saved layout and saves it again as it changes.
pub fn init(state: Entity<AppState>, cx: &mut App) {
    let Some(path) = crate::config::dir().map(|d| d.join("layout.json")) else {
        return;
    };
    let text = std::fs::read_to_string(&path).ok();
    if let Some(layout) = text.as_deref().and_then(parse) {
        state.update(cx, |s, cx| s.restore_layout(layout, cx));
    }
    // What is on disk, so an unchanged layout is not written again.
    let last = Rc::new(RefCell::new(text.unwrap_or_default()));
    let save_now = move |state: &Entity<AppState>, cx: &mut App| {
        let s = state.read(cx);
        // Without a single context (a kubeconfig missing for now) the
        // panes are not what the user left; keep the saved ones.
        if s.clusters.is_empty() {
            return;
        }
        let now = serialize(&s.layout());
        let mut last = last.borrow_mut();
        if *last != now {
            save(&path, &now);
            *last = now;
        }
    };
    let on_state = Rc::new(save_now);
    let on_tick = on_state.clone();
    cx.observe(&state, move |state, cx| on_state(&state, cx))
        .detach();
    // Switching panes notifies only the pane tick (so pages are not
    // refreshed for it).
    let tick = state.read(cx).pane_tick.clone();
    cx.observe(&tick, move |_, cx| on_tick(&state, cx)).detach();
}

fn save(path: &Path, text: &str) {
    if let Err(e) = crate::config::write_file(path, text) {
        tracing::warn!(target: "orrery::layout", "could not save the layout: {e}");
    }
}

pub fn serialize(layout: &Layout) -> String {
    let panes: Vec<Value> = layout
        .panes
        .iter()
        .map(|p| {
            let mut v = page_json(&p.page);
            v["scope"] = match &p.scope {
                Some(ids) => ids.iter().map(|c| c.as_str()).collect::<Vec<_>>().into(),
                None => Value::Null,
            };
            v
        })
        .collect();
    let mut doc = json!({ "panes": panes, "active": layout.active });
    if let Some(ratio) = layout.split_ratio {
        let clamped = (crate::nav::pane_share(ratio, 0.5) * 10_000.0).round() / 10_000.0;
        doc["split_ratio"] = json!(clamped);
    }
    if let Some(w) = layout.window {
        doc["window"] = json!({
            "x": w.x,
            "y": w.y,
            "width": w.width,
            "height": w.height,
            "maximized": w.maximized,
            "fullscreen": w.fullscreen,
        });
    }
    serde_json::to_string_pretty(&doc).unwrap_or_default() + "\n"
}

fn page_json(page: &Page) -> Value {
    match page {
        Page::Clusters => json!({ "page": "clusters" }),
        Page::Health => json!({ "page": "health" }),
        Page::Flux => json!({ "page": "flux" }),
        Page::Connections => json!({ "page": "connections" }),
        Page::Apply => json!({ "page": "apply" }),
        Page::Settings => json!({ "page": "settings" }),
        Page::Resources(k) => json!({ "page": "resources", "kind": kind_name(*k) }),
        Page::Detail(key) => json!({
            "page": "detail",
            "context": key.cluster.as_str(),
            "kind": kind_name(key.kind),
            "namespace": key.namespace.as_deref(),
            "name": &*key.name,
        }),
    }
}

/// A built-in kind's name in the file; custom kinds have none (their ids
/// are handed out anew at each start).
fn kind_name(kind: Kind) -> Option<String> {
    (!kind.is_custom()).then(|| format!("{kind:?}"))
}

fn kind_named(name: &str) -> Option<Kind> {
    Kind::ALL.into_iter().find(|k| format!("{k:?}") == name)
}

/// What a saved file says; `None` when it has no pane to show. A page it
/// cannot read is the cluster hub.
pub fn parse(text: &str) -> Option<Layout> {
    let doc = serde_json::from_str::<Value>(text).ok()?;
    let panes: Vec<SavedPane> = doc["panes"]
        .as_array()?
        .iter()
        .map(|p| SavedPane {
            page: parse_page(p).unwrap_or(Page::Clusters),
            scope: p["scope"].as_array().map(|ids| {
                ids.iter()
                    .filter_map(|c| c.as_str())
                    .map(ClusterId::new)
                    .collect()
            }),
        })
        .collect();
    if panes.is_empty() {
        return None;
    }
    let active = doc["active"].as_u64().unwrap_or(0) as usize;
    let split_ratio = doc["split_ratio"]
        .as_f64()
        .map(|r| crate::nav::pane_share(r as f32, 0.5));
    let window = parse_window(&doc["window"]);
    Some(Layout {
        active: active.min(panes.len() - 1),
        panes,
        split_ratio,
        window,
    })
}

fn parse_window(v: &Value) -> Option<SavedWindow> {
    let x = v["x"].as_f64()? as f32;
    let y = v["y"].as_f64()? as f32;
    let width = v["width"].as_f64()? as f32;
    let height = v["height"].as_f64()? as f32;
    let w = SavedWindow {
        x,
        y,
        width,
        height,
        maximized: v["maximized"].as_bool().unwrap_or(false),
        fullscreen: v["fullscreen"].as_bool().unwrap_or(false),
    };
    w.is_valid().then_some(w)
}

fn parse_page(p: &Value) -> Option<Page> {
    let kind = || kind_named(p["kind"].as_str()?);
    Some(match p["page"].as_str()? {
        "clusters" => Page::Clusters,
        "health" => Page::Health,
        "flux" => Page::Flux,
        "connections" => Page::Connections,
        "apply" => Page::Apply,
        "settings" => Page::Settings,
        "resources" => Page::Resources(kind()?),
        "detail" => Page::Detail(ObjectKey::new(
            ClusterId::new(p["context"].as_str()?),
            kind()?,
            p["namespace"].as_str(),
            p["name"].as_str()?,
        )),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::prelude::rust_2024::test;

    #[test]
    fn a_layout_survives_a_round_trip() {
        let layout = Layout {
            panes: vec![
                SavedPane {
                    page: Page::Detail(ObjectKey::new(
                        ClusterId::new("kind-dev"),
                        Kind::Deployment,
                        Some("web"),
                        "api",
                    )),
                    scope: None,
                },
                SavedPane {
                    page: Page::Resources(Kind::Node),
                    scope: Some(vec![ClusterId::new("prod"), ClusterId::new("stage")]),
                },
            ],
            active: 1,
            split_ratio: Some(0.35),
            window: Some(SavedWindow {
                x: 120.,
                y: 80.,
                width: 1600.,
                height: 1000.,
                maximized: false,
                fullscreen: false,
            }),
        };
        assert_eq!(parse(&serialize(&layout)), Some(layout));
        for page in [
            Page::Clusters,
            Page::Health,
            Page::Flux,
            Page::Connections,
            Page::Apply,
            Page::Settings,
        ] {
            let one = Layout {
                panes: vec![SavedPane {
                    page,
                    scope: Some(Vec::new()),
                }],
                active: 0,
                split_ratio: None,
                window: None,
            };
            assert_eq!(parse(&serialize(&one)), Some(one));
        }
        // A cluster-wide object has no namespace.
        let node = Page::Detail(ObjectKey::new(ClusterId::new("c"), Kind::Node, None, "n1"));
        let one = Layout {
            panes: vec![SavedPane {
                page: node,
                scope: None,
            }],
            active: 0,
            split_ratio: None,
            window: None,
        };
        assert_eq!(parse(&serialize(&one)), Some(one));
    }

    #[test]
    fn invalid_window_bounds_and_split_ratios_are_sanitized() {
        let text = r#"{
            "panes": [{"page": "clusters"}],
            "active": 0,
            "split_ratio": 0.99,
            "window": {"x": 0, "y": 0, "width": 50, "height": 50}
        }"#;
        let layout = parse(text).unwrap();
        assert_eq!(layout.split_ratio, Some(0.8));
        assert_eq!(layout.window, None);
    }

    #[test]
    fn offscreen_saved_window_recenters_onto_primary_display() {
        let primary = Bounds::new(point(px(0.), px(0.)), size(px(1920.), px(1080.)));
        let saved = SavedWindow {
            x: 3200.,
            y: 100.,
            width: 1400.,
            height: 900.,
            maximized: false,
            fullscreen: false,
        };
        let restored = saved.to_window_bounds_on(&[primary]).unwrap().get_bounds();
        assert_eq!(f32::from(restored.origin.x), 260.);
        assert_eq!(f32::from(restored.origin.y), 90.);
        assert_eq!(f32::from(restored.size.width), 1400.);
        assert_eq!(f32::from(restored.size.height), 900.);

        // An on-screen window keeps its exact saved coordinates.
        let onscreen = SavedWindow {
            x: 120.,
            y: 80.,
            ..saved
        };
        let kept = onscreen
            .to_window_bounds_on(&[primary])
            .unwrap()
            .get_bounds();
        assert_eq!(f32::from(kept.origin.x), 120.);
        assert_eq!(f32::from(kept.origin.y), 80.);
    }

    #[test]
    fn what_cannot_be_read_falls_back() {
        // A custom kind, an unknown kind or page: the hub; `active` is kept
        // inside the panes.
        let text = r#"{"panes": [
            {"page": "resources", "kind": "Custom(3)"},
            {"page": "detail", "context": "c", "kind": "Pod", "name": "p", "scope": ["c"]},
            {"page": "somewhere"}
        ], "active": 9}"#;
        let layout = parse(text).unwrap();
        assert_eq!(layout.panes.len(), 3);
        assert_eq!(layout.panes[0].page, Page::Clusters);
        assert_eq!(layout.panes[2].page, Page::Clusters);
        assert!(matches!(&layout.panes[1].page, Page::Detail(k) if k.kind == Kind::Pod));
        assert_eq!(layout.panes[1].scope, Some(vec![ClusterId::new("c")]));
        assert_eq!(layout.active, 2);
        // Custom kinds are not written by name.
        assert_eq!(kind_name(Kind::Custom(3)), None);
        assert_eq!(parse(r#"{"panes": []}"#), None);
        assert_eq!(parse("{nope"), None);
    }

    #[test]
    fn every_built_in_kind_reads_back() {
        for k in Kind::ALL {
            assert_eq!(kind_named(&kind_name(k).unwrap()), Some(k));
        }
    }
}
