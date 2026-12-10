//! Orrery's cluster layer on kube-rs and tokio.
//!
//! [`ClusterManager`] owns a tokio runtime and one [`session::ClusterSession`] per
//! kubeconfig context. Watchers convert API objects into `orrery_core` summaries and
//! write them into the shared [`orrery_core::Store`]. The UI only uses this crate's
//! non-blocking API and core types; it never touches kube-rs.

pub(crate) mod apply;
pub(crate) mod convert;
pub(crate) mod debug;
pub(crate) mod exec;
pub(crate) mod forward;
pub(crate) mod generic;
pub(crate) mod helm;
pub(crate) mod kubeconfig;
pub(crate) mod logs;
pub(crate) mod manager;
pub(crate) mod session;
pub(crate) mod synthetic;

pub use apply::CHANGED_SINCE_CHECK;
pub use debug::{DEFAULT_IMAGE as DEFAULT_DEBUG_IMAGE, DebugRequest};
pub use exec::{NO_SHELL, ShellEvent, ShellEvents, ShellRequest, ShellSession};
pub use forward::ForwardInfo;
pub use logs::{LogRequest, LogSession, LogSource};
pub use manager::{CHANGED_MEANWHILE, ClusterManager, ReloadSummary};
