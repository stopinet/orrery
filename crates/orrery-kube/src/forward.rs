//! Port-forwarding (`kubectl port-forward`): a local TCP port whose
//! connections each open a forwarding stream to a port of a pod.
//!
//! A Service is forwarded to one of its ready pods, chosen for each new
//! connection from its EndpointSlices, so a forward outlives the pods behind
//! it (`kubectl port-forward svc/…` picks one pod once).
//!
//! The listener binds on 127.0.0.1 only, so nothing else on the network can
//! use the forward. Dropping a [`PortForward`] closes the listener and every
//! connection through it.

use std::net::{Ipv4Addr, SocketAddr, TcpListener as StdListener};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::FusedFuture as _;
use k8s_openapi::api::core::v1::{Pod, Service};
use k8s_openapi::api::discovery::v1::EndpointSlice;
use kube::Client;
use kube::api::{Api, ListParams};
use orrery_core::{Kind, ObjectKey};
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::Handle;
use tokio::task::{JoinHandle, JoinSet};

/// What a forward is doing, for showing it.
#[derive(Clone, Debug, PartialEq)]
pub struct ForwardInfo {
    pub id: u64,
    /// The pod or Service forwarded to.
    pub target: ObjectKey,
    /// Its port (a Service's own port, not its pods').
    pub port: u16,
    /// For a Service: the pod the latest connection that found one went to.
    pub via: Option<String>,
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
    target: ObjectKey,
    port: u16,
    local: SocketAddr,
    state: Arc<State>,
    task: JoinHandle<()>,
}

struct State {
    connections: AtomicUsize,
    error: Mutex<Option<String>>,
    via: Mutex<Option<String>>,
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

/// The same wait when nothing came back from the pod, as when a port is
/// refused: the error can trail the closed stream by more than
/// [`ERROR_GRACE`] on a busy node, and would otherwise be lost.
const REFUSAL_GRACE: Duration = Duration::from_secs(5);

impl PortForward {
    /// Listens on 127.0.0.1:`local_port` (any free port for 0) and forwards
    /// each connection to `port` of `target`, a pod or a Service. Fails at
    /// once when the local port is taken.
    pub(crate) fn start(
        client: ClientSource,
        handle: &Handle,
        id: u64,
        target: ObjectKey,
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
        let namespace = target.namespace.as_deref().unwrap_or_default().to_string();
        let state = Arc::new(State {
            connections: AtomicUsize::new(0),
            error: Mutex::new(None),
            via: Mutex::new(None),
            notify,
        });
        let to = match target.kind {
            Kind::Service => Target::Service(target.name.to_string()),
            _ => Target::Pod(target.name.to_string()),
        };
        let task = handle.spawn(serve(
            listener,
            client,
            namespace.clone(),
            to,
            port,
            state.clone(),
        ));
        tracing::info!(
            target: "orrery::forward",
            kind = target.kind.meta().kind, name = %target.name, namespace = %namespace,
            port, local = %local, "forwarding"
        );
        Ok(Self {
            id,
            target,
            port,
            local,
            state,
            task,
        })
    }

    pub fn info(&self) -> ForwardInfo {
        ForwardInfo {
            id: self.id,
            target: self.target.clone(),
            port: self.port,
            via: self.state.via.lock().unwrap().clone(),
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
            name = %self.target.name, port = self.port, local = %self.local, "forward stopped"
        );
        // The connections live in the task's JoinSet, so they end with it.
        self.task.abort();
    }
}

#[derive(Clone)]
enum Target {
    Pod(String),
    Service(String),
}

/// Accepts connections until aborted, each forwarded on its own stream.
async fn serve(
    listener: StdListener,
    client: ClientSource,
    namespace: String,
    target: Target,
    port: u16,
    state: Arc<State>,
) {
    let listener = match TcpListener::from_std(listener) {
        Ok(l) => l,
        Err(e) => {
            *state.error.lock().unwrap() = Some(format!("Could not listen: {e}"));
            (state.notify)();
            return;
        }
    };
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((socket, _)) => {
                    let client = client();
                    let (namespace, target, state) =
                        (namespace.clone(), target.clone(), state.clone());
                    connections.spawn(async move {
                        let _guard = ConnectionGuard::enter(state.clone());
                        let result = async {
                            let client = client.ok_or("The cluster is not connected")?;
                            let (pod, pod_port) = match &target {
                                Target::Pod(pod) => (pod.clone(), port),
                                Target::Service(service) => {
                                    let found =
                                        backend(client.clone(), &namespace, service, port).await;
                                    // The pod this connection went to. A
                                    // failed lookup leaves the last one: other
                                    // connections may still be using it, and
                                    // the failure is shown on its own.
                                    if let Ok((pod, _)) = &found {
                                        *state.via.lock().unwrap() = Some(pod.clone());
                                        (state.notify)();
                                    }
                                    found?
                                }
                            };
                            let api: Api<Pod> = Api::namespaced(client, &namespace);
                            forward(socket, &api, &pod, pod_port).await
                        }
                        .await;
                        // The latest outcome: a working connection clears an
                        // older failure.
                        *state.error.lock().unwrap() = result.err();
                    });
                }
                Err(e) => {
                    tracing::warn!(target: "orrery::forward", "accept failed: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            },
            // Reaps finished connections so the set does not grow.
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
}

/// Keeps `state.connections` accurate even if a connection task panics or is
/// aborted on shutdown.
struct ConnectionGuard {
    state: Arc<State>,
}

impl ConnectionGuard {
    fn enter(state: Arc<State>) -> Self {
        state.connections.fetch_add(1, Ordering::Relaxed);
        (state.notify)();
        Self { state }
    }
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.state.connections.fetch_sub(1, Ordering::Relaxed);
        (self.state.notify)();
    }
}

/// The ready pod, and its port, that `port` of Service `service` sends a new
/// connection to.
async fn backend(
    client: Client,
    namespace: &str,
    service: &str,
    port: u16,
) -> Result<(String, u16), String> {
    let refused = |e: kube::Error| crate::manager::capitalized(&crate::session::error_chain(&e));
    let svc = Api::<Service>::namespaced(client.clone(), namespace)
        .get(service)
        .await
        .map_err(refused)?;
    let service_port = svc
        .spec
        .as_ref()
        .and_then(|s| s.ports.as_ref())
        .and_then(|ports| {
            ports.iter().find(|p| {
                p.port == i32::from(port) && p.protocol.as_deref().unwrap_or("TCP") == "TCP"
            })
        })
        .ok_or_else(|| format!("Service {service} has no TCP port {port}"))?;
    let slices = Api::<EndpointSlice>::namespaced(client, namespace)
        .list(&ListParams::default().labels(&format!("kubernetes.io/service-name={service}")))
        .await
        .map_err(refused)?;
    pick_backend(&slices.items, service_port.name.as_deref())
        .ok_or_else(|| format!("No ready pod serves port {port} of Service {service}"))
}

/// The first ready pod in `slices` with the Service port named `port_name`
/// (unnamed: the only one), and the pod's port number for it.
fn pick_backend(slices: &[EndpointSlice], port_name: Option<&str>) -> Option<(String, u16)> {
    let wanted = port_name.unwrap_or_default();
    slices.iter().find_map(|slice| {
        let port = slice.ports.iter().flatten().find(|p| {
            p.name.as_deref().unwrap_or_default() == wanted
                && p.protocol.as_deref().unwrap_or("TCP") == "TCP"
        })?;
        let number = u16::try_from(port.port?).ok()?;
        slice.endpoints.iter().find_map(|e| {
            // An endpoint without a ready condition counts as ready.
            let ready = e.conditions.as_ref().and_then(|c| c.ready) != Some(false);
            let terminating = e.conditions.as_ref().and_then(|c| c.terminating) == Some(true);
            let pod = e
                .target_ref
                .as_ref()
                .filter(|r| r.kind.as_deref() == Some("Pod"))?;
            if !ready || terminating {
                return None;
            }
            Some((pod.name.clone()?, number))
        })
    })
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
        .ok_or("The cluster opened no error stream for the port")?
        .fuse();
    tokio::pin!(errors);
    let result = tokio::select! {
        copied = tokio::io::copy_bidirectional(&mut socket, &mut upstream) => {
            match copied {
                // A refused port also ends the copy, often first: its error
                // follows on the error stream.
                Ok((_, from_pod)) => {
                    if errors.is_terminated() {
                        Ok(())
                    } else {
                        let grace = if from_pod == 0 { REFUSAL_GRACE } else { ERROR_GRACE };
                        match tokio::time::timeout(grace, &mut errors).await {
                            Ok(Some(message)) => Err(crate::manager::capitalized(&message)),
                            _ => Ok(()),
                        }
                    }
                }
                Err(e) => Err(format!("The connection broke: {e}")),
            }
        }
        // The cluster reports a refused or unreachable port here ("connection
        // refused" when nothing listens on it in the pod). `None` means the
        // stream ended without one: this branch is then disabled.
        Some(message) = &mut errors, if !errors.is_terminated() => {
            Err(crate::manager::capitalized(&message))
        }
    };
    forwarder.abort();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use k8s_openapi::api::core::v1::ObjectReference;
    use k8s_openapi::api::discovery::v1::{Endpoint, EndpointConditions, EndpointPort};

    fn endpoint(pod: &str, ready: Option<bool>, terminating: Option<bool>) -> Endpoint {
        Endpoint {
            conditions: Some(EndpointConditions {
                ready,
                terminating,
                ..Default::default()
            }),
            target_ref: Some(ObjectReference {
                kind: Some("Pod".into()),
                name: Some(pod.into()),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn slice(ports: &[(Option<&str>, i32)], endpoints: Vec<Endpoint>) -> EndpointSlice {
        EndpointSlice {
            ports: Some(
                ports
                    .iter()
                    .map(|(name, port)| EndpointPort {
                        name: name.map(Into::into),
                        port: Some(*port),
                        protocol: Some("TCP".into()),
                        ..Default::default()
                    })
                    .collect(),
            ),
            endpoints,
            ..Default::default()
        }
    }

    #[test]
    fn services_go_to_a_ready_pod_on_the_named_port() {
        let slices = vec![
            slice(
                &[(Some("http"), 8080), (Some("metrics"), 9090)],
                vec![
                    endpoint("web-old", Some(true), Some(true)),
                    endpoint("web-starting", Some(false), None),
                    endpoint("web-1", Some(true), None),
                ],
            ),
            slice(&[(Some("http"), 8080)], vec![endpoint("web-2", None, None)]),
        ];
        // Terminating and unready pods are passed over; the named port's
        // number is the pod's (a Service's targetPort may be a name).
        assert_eq!(
            pick_backend(&slices, Some("http")),
            Some(("web-1".into(), 8080))
        );
        assert_eq!(
            pick_backend(&slices, Some("metrics")),
            Some(("web-1".into(), 9090))
        );
        assert_eq!(pick_backend(&slices, Some("grpc")), None);
        // An unnamed Service port matches the slice's unnamed port.
        let unnamed = vec![slice(&[(None, 80)], vec![endpoint("solo", None, None)])];
        assert_eq!(pick_backend(&unnamed, None), Some(("solo".into(), 80)));
        // No ready pod at all.
        let none = vec![slice(&[(None, 80)], vec![endpoint("x", Some(false), None)])];
        assert_eq!(pick_backend(&none, None), None);
    }
}
