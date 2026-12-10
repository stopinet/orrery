//! Orrery domain types, the shared resource store and UI-agnostic view models.
//!
//! This crate has no UI and no kube-rs dependency: `orrery-kube` converts API objects
//! into [`object::Object`] summaries and writes them into the [`store::Store`];
//! `orrery-app` reads the store through the view models here.

pub mod actions;
pub mod apply;
pub mod cluster;
pub mod compare;
pub mod custom;
pub mod diff;
pub mod edit;
pub mod export;
pub mod fluxview;
pub mod gauge;
pub mod generic;
pub mod graph;
pub mod health;
pub mod history;
pub mod inventory;
pub mod jsonpath;
pub mod kind;
pub mod logs;
pub mod object;
pub mod owners;
pub mod quantity;
pub mod rollout;
pub mod search;
pub mod store;
pub mod time;
pub mod view;
pub mod yaml;

pub use cluster::{ClusterId, ClusterInfo, SessionState};
pub use kind::{Gvk, Kind, Section};
pub use object::{Object, ObjectData, ObjectKey};
pub use store::Store;
