//! Orrery's cluster layer on kube-rs and tokio.
//!
//! [`ClusterManager`] owns a tokio runtime and one [`session::ClusterSession`] per
//! kubeconfig context. Watchers convert API objects into `orrery_core` summaries and
//! write them into the shared [`orrery_core::Store`]. The UI only uses this crate's
//! non-blocking API and core types; it never touches kube-rs.

pub mod apply;
pub mod convert;
pub mod debug;
pub mod exec;
pub mod forward;
pub mod generic;
pub mod helm;
pub mod kubeconfig;
pub mod logs;
pub mod manager;
pub mod session;
pub mod synthetic;

pub use debug::DebugRequest;
pub use exec::{ShellEvent, ShellEvents, ShellRequest, ShellSession};
pub use forward::ForwardInfo;
pub use logs::{LogRequest, LogSession, LogSource};
pub use manager::{CHANGED_MEANWHILE, ClusterManager};
