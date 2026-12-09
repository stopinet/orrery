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

#[derive(Clone, Debug, PartialEq)]
pub struct Layout {
    pub panes: Vec<SavedPane>,
    pub active: usize,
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
    let doc = json!({ "panes": panes, "active": layout.active });
    serde_json::to_string_pretty(&doc).unwrap_or_default() + "\n"
}

fn page_json(page: &Page) -> Value {
    match page {
        Page::Clusters => json!({ "page": "clusters" }),
        Page::Health => json!({ "page": "health" }),
        Page::Flux => json!({ "page": "flux" }),
        Page::Connections => json!({ "page": "connections" }),
        Page::Apply => json!({ "page": "apply" }),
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
    Some(Layout {
        active: active.min(panes.len() - 1),
        panes,
    })
}

fn parse_page(p: &Value) -> Option<Page> {
    let kind = || kind_named(p["kind"].as_str()?);
    Some(match p["page"].as_str()? {
        "clusters" => Page::Clusters,
        "health" => Page::Health,
        "flux" => Page::Flux,
        "connections" => Page::Connections,
        "apply" => Page::Apply,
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
        };
        assert_eq!(parse(&serialize(&layout)), Some(layout));
        for page in [
            Page::Clusters,
            Page::Health,
            Page::Flux,
            Page::Connections,
            Page::Apply,
        ] {
            let one = Layout {
                panes: vec![SavedPane {
                    page,
                    scope: Some(Vec::new()),
                }],
                active: 0,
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
        };
        assert_eq!(parse(&serialize(&one)), Some(one));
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
