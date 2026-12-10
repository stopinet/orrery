//! Registry of custom resource kinds found by discovery.
//!
//! Discovery in each cluster registers the custom kinds it serves; the same
//! `(group, kind)` in several clusters is one [`Kind::Custom`] id, so combined
//! tables work exactly as for built-in kinds. Entries are never removed (a kind no
//! cluster serves any more is simply not offered), and their metadata is leaked so
//! it can be handed out as `'static` like the built-in table. The number of CRDs is
//! bounded, so this is a few kilobytes at most.

use std::collections::HashMap;
use std::sync::{LazyLock, RwLock};

use crate::generic::FieldSpec;
use crate::kind::{Kind, KindMeta, Section};

/// A CRD `additionalPrinterColumns` entry (priority 0 only).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PrinterColumn {
    pub name: String,
    pub json_path: String,
    /// `string`, `integer`, `number`, `boolean` or `date`.
    pub type_: String,
}

struct Entry {
    meta: &'static KindMeta,
    single: &'static [Kind],
    group: u32,
    columns: &'static [PrinterColumn],
    fields: &'static [FieldSpec],
    /// Reuses previously leaked slices so clusters serving different column sets
    /// for the same `(group, kind)` cannot leak memory unboundedly.
    column_cache: HashMap<Vec<PrinterColumn>, (&'static [PrinterColumn], &'static [FieldSpec])>,
}

#[derive(Default)]
struct Registry {
    entries: Vec<Entry>,
    by_name: HashMap<(String, String), u32>,
    groups: Vec<&'static str>,
    group_ids: HashMap<String, u32>,
    revision: u64,
}

static REG: LazyLock<RwLock<Registry>> = LazyLock::new(Default::default);

fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

/// `Certificate` -> `Certificates`, `Policy` -> `Policies`, `Ingress` -> `Ingresses`.
pub fn pluralize(kind: &str) -> String {
    let lower = kind.to_ascii_lowercase();
    if lower.ends_with('y')
        && !lower.ends_with("ay")
        && !lower.ends_with("ey")
        && !lower.ends_with("oy")
    {
        format!("{}ies", &kind[..kind.len() - 1])
    } else if lower.ends_with('s')
        || lower.ends_with('x')
        || lower.ends_with("ch")
        || lower.ends_with("sh")
    {
        format!("{kind}es")
    } else {
        format!("{kind}s")
    }
}

/// Registers (or finds) a custom kind and returns it.
pub fn register(group: &str, kind: &str, plural: &str, namespaced: bool) -> Kind {
    let key = (group.to_string(), kind.to_string());
    if let Some(id) = REG.read().unwrap().by_name.get(&key) {
        return Kind::Custom(*id);
    }
    let mut reg = REG.write().unwrap();
    if let Some(id) = reg.by_name.get(&key) {
        return Kind::Custom(*id);
    }
    let id = reg.entries.len() as u32;
    let gid = match reg.group_ids.get(group) {
        Some(g) => *g,
        None => {
            let g = reg.groups.len() as u32;
            reg.groups.push(leak(group.to_string()));
            reg.group_ids.insert(group.to_string(), g);
            g
        }
    };
    let meta: &'static KindMeta = Box::leak(Box::new(KindMeta {
        group: leak(group.to_string()),
        version: "",
        kind: leak(kind.to_string()),
        plural: leak(plural.to_string()),
        title: leak(pluralize(kind)),
        short: leak(kind.to_string()),
        slug: leak(format!("{plural}.{group}")),
        namespaced,
        section: Section::CustomResources,
    }));
    let single: &'static [Kind] = Box::leak(Box::new([Kind::Custom(id)]));
    reg.entries.push(Entry {
        meta,
        single,
        group: gid,
        columns: &[],
        fields: &[],
        column_cache: HashMap::new(),
    });
    reg.by_name.insert(key, id);
    reg.revision += 1;
    Kind::Custom(id)
}

/// Finds a registered custom kind.
pub fn lookup(group: &str, kind: &str) -> Option<Kind> {
    REG.read()
        .unwrap()
        .by_name
        .get(&(group.to_string(), kind.to_string()))
        .map(|id| Kind::Custom(*id))
}

static UNKNOWN: KindMeta = KindMeta {
    group: "",
    version: "",
    kind: "Unknown",
    plural: "unknown",
    title: "Unknown",
    short: "?",
    slug: "unknown",
    namespaced: true,
    section: Section::CustomResources,
};

pub(crate) fn meta(id: u32) -> &'static KindMeta {
    REG.read()
        .unwrap()
        .entries
        .get(id as usize)
        .map(|e| e.meta)
        .unwrap_or(&UNKNOWN)
}

pub(crate) fn single(kind: Kind) -> &'static [Kind] {
    match kind {
        Kind::Custom(id) => REG
            .read()
            .unwrap()
            .entries
            .get(id as usize)
            .map(|e| e.single)
            .unwrap_or(&[]),
        _ => &[],
    }
}

/// Width left for printer columns next to Cluster, Namespace, Name and Age.
const FIELD_BUDGET: f32 = crate::view::TABLE_WIDTH_BUDGET - 140. - 120. - 220. - 64.;

/// Sets the printer columns of a custom kind. Returns whether they changed.
pub fn set_columns(kind: Kind, columns: Vec<PrinterColumn>) -> bool {
    let Kind::Custom(id) = kind else { return false };
    let mut reg = REG.write().unwrap();
    let Some(e) = reg.entries.get_mut(id as usize) else {
        return false;
    };
    if e.columns == columns.as_slice() {
        return false;
    }
    let (leaked_cols, leaked_fields) = if let Some(&cached) = e.column_cache.get(&columns) {
        cached
    } else {
        let n = columns.len().max(1) as f32;
        let width = (FIELD_BUDGET / n).clamp(80., 220.);
        let fields: Vec<FieldSpec> = columns
            .iter()
            .map(|c| FieldSpec {
                title: leak(c.name.clone()),
                width,
                numeric: matches!(c.type_.as_str(), "integer" | "number" | "date"),
            })
            .collect();
        let leaked_fields: &'static [FieldSpec] = Box::leak(fields.into_boxed_slice());
        let leaked_cols: &'static [PrinterColumn] = Box::leak(columns.clone().into_boxed_slice());
        e.column_cache.insert(columns, (leaked_cols, leaked_fields));
        (leaked_cols, leaked_fields)
    };
    e.fields = leaked_fields;
    e.columns = leaked_cols;
    reg.revision += 1;
    true
}

pub fn printer_columns(kind: Kind) -> &'static [PrinterColumn] {
    match kind {
        Kind::Custom(id) => REG
            .read()
            .unwrap()
            .entries
            .get(id as usize)
            .map(|e| e.columns)
            .unwrap_or(&[]),
        _ => &[],
    }
}

pub(crate) fn fields(kind: Kind) -> &'static [FieldSpec] {
    match kind {
        Kind::Custom(id) => REG
            .read()
            .unwrap()
            .entries
            .get(id as usize)
            .map(|e| e.fields)
            .unwrap_or(&[]),
        _ => &[],
    }
}

/// Changes whenever a kind is registered or its columns change.
pub fn revision() -> u64 {
    REG.read().unwrap().revision
}

/// API group id of a custom kind (for the sidebar).
pub fn group_of(kind: Kind) -> Option<u32> {
    match kind {
        Kind::Custom(id) => REG
            .read()
            .unwrap()
            .entries
            .get(id as usize)
            .map(|e| e.group),
        _ => None,
    }
}

pub fn group_name(group: u32) -> &'static str {
    REG.read()
        .unwrap()
        .groups
        .get(group as usize)
        .copied()
        .unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registers_once_and_hands_out_metadata() {
        let a = register("example.orrery.dev", "Widget", "widgets", true);
        let b = register("example.orrery.dev", "Widget", "widgets", true);
        assert_eq!(a, b);
        assert_eq!(a.title(), "Widgets");
        assert_eq!(a.slug(), "widgets.example.orrery.dev");
        assert!(a.is_custom() && a.namespaced());
        assert_eq!(a.page_kinds(), &[a]);
        assert_eq!(lookup("example.orrery.dev", "Widget"), Some(a));
        let g = group_of(a).unwrap();
        assert_eq!(group_name(g), "example.orrery.dev");
        let other = register("example.orrery.dev", "Gadget", "gadgets", false);
        assert_eq!(group_of(other), Some(g));
    }

    #[test]
    fn columns_become_fields() {
        let k = register("columns.orrery.dev", "Thing", "things", true);
        let cols = vec![
            PrinterColumn {
                name: "Ready".into(),
                json_path: ".status.ready".into(),
                type_: "string".into(),
            },
            PrinterColumn {
                name: "Replicas".into(),
                json_path: ".spec.replicas".into(),
                type_: "integer".into(),
            },
        ];
        assert!(set_columns(k, cols.clone()));
        assert!(!set_columns(k, cols.clone()));
        let first_ptr = printer_columns(k).as_ptr();
        let alt = vec![PrinterColumn {
            name: "Phase".into(),
            json_path: ".status.phase".into(),
            type_: "string".into(),
        }];
        assert!(set_columns(k, alt));
        assert!(set_columns(k, cols));
        assert_eq!(
            printer_columns(k).as_ptr(),
            first_ptr,
            "flip-flopping column sets reuses cached slices instead of leaking"
        );
        let spec = crate::generic::spec(k).unwrap();
        assert_eq!(spec.fields.len(), 2);
        assert_eq!(spec.fields[1].title, "Replicas");
        assert!(spec.fields[1].numeric);
    }

    #[test]
    fn plurals() {
        assert_eq!(pluralize("Certificate"), "Certificates");
        assert_eq!(pluralize("NetworkPolicy"), "NetworkPolicies");
        assert_eq!(pluralize("Gateway"), "Gateways");
        assert_eq!(pluralize("Ingress"), "Ingresses");
    }
}
