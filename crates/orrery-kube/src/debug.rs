//! Debug containers (`kubectl debug -it --target`): an ephemeral container
//! with a shell and tools, added to a running pod whose own images have
//! none (distroless).
//!
//! The container shares the target container's processes, so `ps` shows the
//! application. Closing its view leaves the shell running, to attach to
//! again (`PodInfo::attachable`); typing `exit` ends it. Ephemeral
//! containers cannot be removed: it stays in the pod, stopped once its shell
//! exits, until the pod is replaced.

use std::time::Duration;

use k8s_openapi::api::core::v1::{ContainerStatus, Pod};
use kube::api::{Api, Patch, PatchParams};
use serde_json::json;

/// The image a debug container runs unless another is asked for: small, and
/// with a shell and the usual tools (ps, wget, nslookup, vi).
pub const DEFAULT_IMAGE: &str = "busybox:1.37";

/// How long a debug container may take to start (pulling its image, mostly).
const START_TIMEOUT: Duration = Duration::from_secs(120);
const POLL: Duration = Duration::from_millis(500);

#[derive(Clone, Debug)]
pub struct DebugRequest {
    pub namespace: String,
    pub pod: String,
    /// Expected pod UID, if known from the store, so a recreated pod is not
    /// silently mutated.
    pub expected_uid: Option<String>,
    /// The container whose processes the debug container sees.
    pub target: String,
    pub image: String,
}

/// Adds the debug container and waits until it runs; its name, or why it
/// could not start (a sentence that says it is about a debug container).
pub(crate) async fn start(api: Api<Pod>, req: &DebugRequest) -> Result<String, String> {
    let pod = api.get(&req.pod).await.map_err(|e| api_error(&e))?;
    if let Some(expected) = &req.expected_uid
        && pod.metadata.uid.as_deref() != Some(expected.as_str())
    {
        return Err("The pod was replaced before the debug container could be added".into());
    }
    let uid = req.expected_uid.as_deref().or(pod.metadata.uid.as_deref());
    let name = debug_name(
        &pod,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos()),
    );
    tracing::info!(
        target: "orrery::actions",
        namespace = %req.namespace, pod = %req.pod, target = %req.target,
        image = %req.image, container = %name, "adding debug container"
    );
    let mut patch = json!({
        "spec": {
            "ephemeralContainers": [{
                "name": name,
                "image": req.image,
                "targetContainerName": req.target,
                // A shell to attach to, whatever the image runs by default
                // (some debug images run nothing, or a tool).
                "command": ["sh"],
                // Its terminal stays open for attaching again: closing the
                // view does not end a shell on a terminal.
                "stdin": true,
                "tty": true,
                "terminationMessagePolicy": "File",
            }]
        }
    });
    if let Some(uid) = uid {
        patch["metadata"] = json!({ "uid": uid });
    }
    let params = PatchParams {
        field_manager: Some(orrery_core::actions::FIELD_MANAGER.into()),
        ..Default::default()
    };
    api.patch_subresource(
        "ephemeralcontainers",
        &req.pod,
        &params,
        &Patch::Strategic(&patch),
    )
    .await
    .map_err(|e| api_error(&e))?;
    let deadline = tokio::time::Instant::now() + START_TIMEOUT;
    loop {
        tokio::time::sleep(POLL).await;
        let pod = api.get(&req.pod).await.map_err(|e| api_error(&e))?;
        match state(&pod, &name) {
            State::Running => return Ok(name),
            State::Failed(why) => return Err(why),
            State::Starting(_) if tokio::time::Instant::now() >= deadline => {
                return Err(format!(
                    "The debug container did not start within {} seconds",
                    START_TIMEOUT.as_secs()
                ));
            }
            State::Starting(_) => {}
        }
    }
}

/// `debugger-` and five letters or digits, not taken by another container
/// of the pod. `seed` varies the name (the time, in practice).
fn debug_name(pod: &Pod, seed: u128) -> String {
    let taken: Vec<&str> = pod
        .spec
        .iter()
        .flat_map(|s| {
            let main = s.containers.iter().map(|c| c.name.as_str());
            let init = s.init_containers.iter().flatten().map(|c| c.name.as_str());
            let eph = s
                .ephemeral_containers
                .iter()
                .flatten()
                .map(|c| c.name.as_str());
            main.chain(init).chain(eph)
        })
        .collect();
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut n = seed;
    loop {
        let mut suffix = String::new();
        let mut m = n;
        for _ in 0..5 {
            suffix.push(ALPHABET[(m % ALPHABET.len() as u128) as usize] as char);
            m /= ALPHABET.len() as u128;
        }
        let name = format!("debugger-{suffix}");
        if !taken.contains(&name.as_str()) {
            return name;
        }
        n = n.wrapping_add(1);
    }
}

#[derive(Debug, PartialEq)]
enum State {
    /// Not running yet: the reason it waits, when the kubelet gave one.
    Starting(Option<String>),
    Running,
    Failed(String),
}

/// Waiting reasons that will not pass by themselves.
const STUCK: [&str; 5] = [
    "ErrImagePull",
    "ImagePullBackOff",
    "InvalidImageName",
    "CreateContainerError",
    "CreateContainerConfigError",
];

/// Where debug container `name` of `pod` is.
fn state(pod: &Pod, name: &str) -> State {
    let status: Option<&ContainerStatus> = pod
        .status
        .as_ref()
        .and_then(|s| s.ephemeral_container_statuses.as_ref())
        .and_then(|all| all.iter().find(|c| c.name == name));
    let Some(state) = status.and_then(|s| s.state.as_ref()) else {
        return State::Starting(None);
    };
    if state.running.is_some() {
        return State::Running;
    }
    if let Some(t) = &state.terminated {
        let why = t
            .message
            .as_deref()
            .filter(|m| !m.trim().is_empty())
            .or(t.reason.as_deref())
            .unwrap_or("it exited");
        return State::Failed(format!("The debug container stopped: {}", why.trim()));
    }
    let waiting = state.waiting.as_ref();
    let reason = waiting.and_then(|w| w.reason.clone());
    match reason.as_deref() {
        Some(r) if STUCK.contains(&r) => {
            let detail = waiting
                .and_then(|w| w.message.as_deref())
                .filter(|m| !m.is_empty())
                .unwrap_or(r);
            State::Failed(format!("The debug container could not start: {}", detail))
        }
        _ => State::Starting(reason),
    }
}

/// A refused request as a sentence, with the API server's message.
fn api_error(e: &kube::Error) -> String {
    let why = match e {
        kube::Error::Api(status) if !status.message.is_empty() => status.message.clone(),
        other => crate::session::error_chain(other),
    };
    format!("Could not add a debug container: {why}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use k8s_openapi::api::core::v1::{
        Container, ContainerState, ContainerStateRunning, ContainerStateTerminated,
        ContainerStateWaiting, EphemeralContainer, PodSpec, PodStatus,
    };

    fn pod(containers: &[&str], ephemeral: &[&str], status: Vec<ContainerStatus>) -> Pod {
        Pod {
            spec: Some(PodSpec {
                containers: containers
                    .iter()
                    .map(|n| Container {
                        name: n.to_string(),
                        ..Default::default()
                    })
                    .collect(),
                ephemeral_containers: Some(
                    ephemeral
                        .iter()
                        .map(|n| EphemeralContainer {
                            name: n.to_string(),
                            ..Default::default()
                        })
                        .collect(),
                ),
                ..Default::default()
            }),
            status: Some(PodStatus {
                ephemeral_container_statuses: Some(status),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn status(name: &str, state: ContainerState) -> ContainerStatus {
        ContainerStatus {
            name: name.into(),
            state: Some(state),
            ..Default::default()
        }
    }

    #[test]
    fn names_are_new() {
        let p = pod(&["web"], &[], vec![]);
        assert_eq!(debug_name(&p, 0), "debugger-aaaaa");
        assert_eq!(debug_name(&p, 37), "debugger-bbaaa");
        // Taken: the next one.
        let p = pod(&["web"], &["debugger-aaaaa"], vec![]);
        assert_eq!(debug_name(&p, 0), "debugger-baaaa");
    }

    #[test]
    fn states_say_when_to_attach_and_why_not() {
        let d = "debugger-x";
        assert_eq!(
            state(&pod(&["web"], &[d], vec![]), d),
            State::Starting(None)
        );
        let running = ContainerState {
            running: Some(ContainerStateRunning::default()),
            ..Default::default()
        };
        assert_eq!(
            state(&pod(&["web"], &[d], vec![status(d, running.clone())]), d),
            State::Running
        );
        // Another debug container running says nothing about this one.
        assert_eq!(
            state(&pod(&["web"], &[d], vec![status("other", running)]), d),
            State::Starting(None)
        );
        let waiting = |reason: &str, message: Option<&str>| ContainerState {
            waiting: Some(ContainerStateWaiting {
                reason: Some(reason.into()),
                message: message.map(Into::into),
            }),
            ..Default::default()
        };
        assert_eq!(
            state(
                &pod(
                    &["web"],
                    &[d],
                    vec![status(d, waiting("ContainerCreating", None))]
                ),
                d
            ),
            State::Starting(Some("ContainerCreating".into()))
        );
        assert_eq!(
            state(
                &pod(
                    &["web"],
                    &[d],
                    vec![status(
                        d,
                        waiting("ErrImagePull", Some("pull access denied for nope"))
                    )]
                ),
                d
            ),
            State::Failed(
                "The debug container could not start: pull access denied for nope".into()
            )
        );
        assert_eq!(
            state(
                &pod(
                    &["web"],
                    &[d],
                    vec![status(d, waiting("ImagePullBackOff", None))]
                ),
                d
            ),
            State::Failed("The debug container could not start: ImagePullBackOff".into())
        );
        let stopped = ContainerState {
            terminated: Some(ContainerStateTerminated {
                reason: Some("Error".into()),
                exit_code: 1,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            state(&pod(&["web"], &[d], vec![status(d, stopped)]), d),
            State::Failed("The debug container stopped: Error".into())
        );
    }
}
