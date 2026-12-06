//! Port-forwarding (`kubectl port-forward`): a local TCP port whose
//! connections each open a forwarding stream to a port of a pod.
//!
//! The listener binds on 127.0.0.1 only, so nothing else on the network can
//! use the forward. Dropping a [`PortForward`] closes the listener and every
//! connection through it.

use std::net::{Ipv4Addr, SocketAddr, TcpListener as StdListener};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use k8s_openapi::api::core::v1::Pod;
use kube::Client;
use kube::api::Api;
use orrery_core::ObjectKey;
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::Handle;
use tokio::task::{JoinHandle, JoinSet};

/// What a forward is doing, for showing it.
#[derive(Clone, Debug, PartialEq)]
pub struct ForwardInfo {
    pub id: u64,
    /// The pod forwarded to.
    pub pod: ObjectKey,
    pub port: u16,
    /// Where to connect: always on 127.0.0.1.
    pub local: SocketAddr,
    /// Connections open right now.
    pub connections: usize,
    /// The last connection's failure, if it failed (the pod went away, the
    /// port is not listening).
    pub error: Option<String>,
}

/// A running forward. Dropping it stops it.
pub struct PortForward {
    id: u64,
    pod: ObjectKey,
    port: u16,
    local: SocketAddr,
    state: Arc<State>,
    task: JoinHandle<()>,
}

struct State {
    connections: AtomicUsize,
    error: Mutex<Option<String>>,
    /// Called when the connections or the error change, so they are shown.
    notify: Notify,
}

type Notify = Arc<dyn Fn() + Send + Sync>;
/// The cluster's client as it is now: a session replaces its client when it
/// reconnects or signs in again, and each connection must use the current one.
pub(crate) type ClientSource = Arc<dyn Fn() -> Option<Client> + Send + Sync>;

/// How long a finished copy waits for the cluster's word on the port: a
/// refused port closes the stream and reports on the error stream at about
/// the same moment.
const ERROR_GRACE: Duration = Duration::from_millis(500);

impl PortForward {
    /// Listens on 127.0.0.1:`local_port` (any free port for 0) and forwards
    /// each connection to `port` of `pod`. Fails at once when the local port
    /// is taken.
    pub(crate) fn start(
        client: ClientSource,
        handle: &Handle,
        id: u64,
        pod: ObjectKey,
        port: u16,
        local_port: u16,
        notify: Notify,
    ) -> Result<Self, String> {
        let listener =
            StdListener::bind((Ipv4Addr::LOCALHOST, local_port)).map_err(|e| match e.kind() {
                std::io::ErrorKind::AddrInUse => {
                    format!("Local port {local_port} is already in use")
                }
                _ => format!("Could not listen on local port {local_port}: {e}"),
            })?;
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("Could not listen: {e}"))?;
        let local = listener
            .local_addr()
            .map_err(|e| format!("Could not listen: {e}"))?;
        let namespace = pod.namespace.as_deref().unwrap_or_default().to_string();
        let state = Arc::new(State {
            connections: AtomicUsize::new(0),
            error: Mutex::new(None),
            notify,
        });
        let name = pod.name.to_string();
        let task = handle.spawn(serve(
            listener,
            client,
            namespace.clone(),
            name,
            port,
            state.clone(),
        ));
        tracing::info!(
            target: "orrery::forward",
            pod = %pod.name, namespace = %namespace, port, local = %local, "forwarding"
        );
        Ok(Self {
            id,
            pod,
            port,
            local,
            state,
            task,
        })
    }

    pub fn info(&self) -> ForwardInfo {
        ForwardInfo {
            id: self.id,
            pod: self.pod.clone(),
            port: self.port,
            local: self.local,
            connections: self.state.connections.load(Ordering::Relaxed),
            error: self.state.error.lock().unwrap().clone(),
        }
    }
}

impl Drop for PortForward {
    fn drop(&mut self) {
        tracing::info!(
            target: "orrery::forward",
            pod = %self.pod.name, port = self.port, local = %self.local, "forward stopped"
        );
        // The connections live in the task's JoinSet, so they end with it.
        self.task.abort();
    }
}

/// Accepts connections until aborted, each forwarded on its own stream.
async fn serve(
    listener: StdListener,
    client: ClientSource,
    namespace: String,
    pod: String,
    port: u16,
    state: Arc<State>,
) {
    let listener = match TcpListener::from_std(listener) {
        Ok(l) => l,
        Err(e) => {
            *state.error.lock().unwrap() = Some(format!("Could not listen: {e}"));
            return;
        }
    };
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((socket, _)) => {
                    let client = client();
                    let (namespace, pod, state) = (namespace.clone(), pod.clone(), state.clone());
                    connections.spawn(async move {
                        state.connections.fetch_add(1, Ordering::Relaxed);
                        (state.notify)();
                        let result = match client {
                            Some(client) => {
                                let api: Api<Pod> = Api::namespaced(client, &namespace);
                                forward(socket, &api, &pod, port).await
                            }
                            None => Err("The cluster is not connected".into()),
                        };
                        state.connections.fetch_sub(1, Ordering::Relaxed);
                        // The latest outcome: a working connection clears an
                        // older failure.
                        *state.error.lock().unwrap() = result.err();
                        (state.notify)();
                    });
                }
                Err(e) => {
                    tracing::warn!(target: "orrery::forward", "accept failed: {e}");
                }
            },
            // Reaps finished connections so the set does not grow.
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
}

/// Copies one local connection to and from `port` of `pod` until either side
/// closes.
async fn forward(
    mut socket: TcpStream,
    api: &Api<Pod>,
    pod: &str,
    port: u16,
) -> Result<(), String> {
    let mut forwarder = api
        .portforward(pod, &[port])
        .await
        .map_err(|e| crate::manager::capitalized(&crate::session::error_chain(&e)))?;
    let mut upstream = forwarder
        .take_stream(port)
        .ok_or("The cluster opened no stream for the port")?;
    let errors = forwarder
        .take_error(port)
        .ok_or("The cluster opened no error stream for the port")?;
    tokio::pin!(errors);
    let result = tokio::select! {
        copied = tokio::io::copy_bidirectional(&mut socket, &mut upstream) => {
            match copied {
                // A refused port also ends the copy, often first: its error
                // follows on the error stream.
                Ok(_) => match tokio::time::timeout(ERROR_GRACE, &mut errors).await {
                    Ok(Some(message)) => Err(crate::manager::capitalized(&message)),
                    _ => Ok(()),
                },
                Err(e) => Err(format!("The connection broke: {e}")),
            }
        }
        // The cluster reports a refused or unreachable port here ("connection
        // refused" when nothing listens on it in the pod). `None` means the
        // stream ended without one: this branch is then skipped.
        Some(message) = &mut errors => Err(crate::manager::capitalized(&message)),
    };
    forwarder.abort();
    result
}
