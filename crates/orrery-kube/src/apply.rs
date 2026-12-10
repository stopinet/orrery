//! Applying YAML files on a cluster: the dry run that checks each object
//! and the apply that sends the checked ones (see [`orrery_core::apply`]).

use std::collections::HashMap;
use std::time::{Duration, Instant};

use kube::Client;
use kube::api::{Api, Patch, PatchParams};
use kube::core::{DynamicObject, GroupVersionKind};
use kube::discovery::{ApiResource, Scope};
use orrery_core::actions::FIELD_MANAGER;
use orrery_core::apply::{self, Checked, Outcome};
use serde_json::Value;

use crate::manager::{action_error, capitalized};

/// How long an object waits for the CustomResourceDefinition applied just
/// before it to be served.
const DEFINITION_WAIT: Duration = Duration::from_secs(20);

/// Why an object's kind cannot be used.
enum Unresolved {
    /// The cluster does not serve the kind (yet).
    NotServed,
    Failed(String),
}

/// The API resource for each apiVersion and kind, asked once per run.
#[derive(Default)]
struct Kinds {
    known: HashMap<(String, String), (ApiResource, bool)>,
}

impl Kinds {
    async fn resolve(
        &mut self,
        client: &Client,
        api_version: &str,
        kind: &str,
    ) -> Result<(ApiResource, bool), Unresolved> {
        let key = (api_version.to_string(), kind.to_string());
        if let Some(found) = self.known.get(&key) {
            return Ok(found.clone());
        }
        let gvk =
            GroupVersionKind::gvk(apply::group(api_version), apply::version(api_version), kind);
        match kube::discovery::pinned_kind(client, &gvk).await {
            Ok((ar, caps)) => {
                let found = (ar, caps.scope == Scope::Namespaced);
                self.known.insert(key, found.clone());
                Ok(found)
            }
            Err(kube::Error::Discovery(_)) => Err(Unresolved::NotServed),
            Err(kube::Error::Api(s)) if s.code == 404 => Err(Unresolved::NotServed),
            Err(e) => Err(Unresolved::Failed(action_error(&e))),
        }
    }
}

fn str_at<'a>(v: &'a Value, path: &str) -> &'a str {
    v.pointer(path).and_then(Value::as_str).unwrap_or_default()
}

fn api_for(client: &Client, ar: &ApiResource, body: &Value) -> Api<DynamicObject> {
    match apply::namespace(body) {
        Some(ns) => Api::namespaced_with(client.clone(), ns, ar),
        None => Api::all_with(client.clone(), ar),
    }
}

fn params(force: bool, dry_run: bool) -> PatchParams {
    let mut p = PatchParams::apply(FIELD_MANAGER);
    if force {
        p = p.force();
    }
    if dry_run {
        p = p.dry_run();
    }
    p
}

/// A refusal from the field managers' bookkeeping: fields another manager
/// owns would change. (A changed resource version or uid is a 409 Conflict
/// too; see [`is_changed`].)
fn is_field_conflict(err: &kube::Error) -> bool {
    matches!(err, kube::Error::Api(s) if s.code == 409 && s.reason == "Conflict")
        && !is_changed(err)
}

/// A refusal by the guard (see [`apply::guard`]): the object changed, or
/// was deleted or created again, after it was read.
fn is_changed(err: &kube::Error) -> bool {
    matches!(err, kube::Error::Api(s)
        if s.code == 409
            && (s.message.contains("has been modified")
                || s.message.contains("uid mismatch")
                || (s.message.contains("UID") && s.message.contains("recondition"))))
}

/// Whether the API server refused because `namespace` does not exist.
fn namespace_missing(err: &kube::Error, namespace: Option<&str>) -> bool {
    match (err, namespace) {
        (kube::Error::Api(s), Some(ns)) => {
            s.code == 404
                && s.message
                    .contains(&format!("namespaces \"{ns}\" not found"))
        }
        _ => false,
    }
}

const WAITS_FOR_DEFINITION: &str =
    "Sent after its CustomResourceDefinition, which this file creates; it cannot be tried before";

/// Tries every object in a dry run (nothing is stored) and compares the
/// result with the object on the cluster. `namespace` is given to
/// namespaced objects that name none; `force` takes over fields other
/// field managers own.
pub(crate) async fn check(
    client: Client,
    mut objects: Vec<Value>,
    namespace: &str,
    force: bool,
) -> Vec<Checked> {
    apply::order(&mut objects);
    let mut kinds = Kinds::default();
    let mut out = Vec::with_capacity(objects.len());
    for mut body in objects.iter().cloned() {
        let (api_version, kind) = (
            str_at(&body, "/apiVersion").to_string(),
            str_at(&body, "/kind").to_string(),
        );
        let (ar, namespaced) = match kinds.resolve(&client, &api_version, &kind).await {
            Ok(found) => found,
            Err(why) => {
                let defined = apply::defined_scope(&objects, &api_version, &kind);
                if let Some(namespaced) = defined {
                    // Shown with the namespace it will be created in.
                    apply::place(&mut body, namespaced, namespace);
                }
                let label = apply::label(&body);
                let outcome = match why {
                    Unresolved::NotServed if defined.is_some() => {
                        if out
                            .iter()
                            .any(|c: &Checked| apply::same_object(&c.body, &body))
                        {
                            Outcome::Failed(format!("{label} appears twice in the file"))
                        } else {
                            Outcome::Waits(WAITS_FOR_DEFINITION.into())
                        }
                    }
                    Unresolved::NotServed => Outcome::Failed(format!(
                        "The cluster does not serve {kind} in {api_version}"
                    )),
                    Unresolved::Failed(why) => Outcome::Failed(why),
                };
                out.push(Checked {
                    label,
                    body,
                    outcome,
                });
                continue;
            }
        };
        apply::place(&mut body, namespaced, namespace);
        let label = apply::label(&body);
        // The same object twice once namespaces are filled in.
        if out
            .iter()
            .any(|c: &Checked| apply::same_object(&c.body, &body))
        {
            out.push(Checked {
                outcome: Outcome::Failed(format!("{label} appears twice in the file")),
                label,
                body,
            });
            continue;
        }
        let api = api_for(&client, &ar, &body);
        let name = str_at(&body, "/metadata/name").to_string();
        let current = match api.get_opt(&name).await {
            Ok(found) => found.map(|o| serde_json::to_value(o).unwrap_or_default()),
            Err(e) => {
                out.push(Checked {
                    label,
                    body,
                    outcome: Outcome::Failed(action_error(&e)),
                });
                continue;
            }
        };
        apply::guard(&mut body, current.as_ref().unwrap_or(&Value::Null));
        let tried = api
            .patch(&name, &params(force, true), &Patch::Apply(&body))
            .await;
        let outcome = match tried {
            Ok(result) => {
                let result = serde_json::to_value(result).unwrap_or_default();
                apply::review(current.as_ref(), &result)
            }
            Err(e) if is_changed(&e) => Outcome::Failed(CHANGED_DURING_CHECK.into()),
            Err(e) if is_field_conflict(&e) => Outcome::Conflict(conflict_message(&e)),
            Err(e)
                if namespace_missing(&e, apply::namespace(&body))
                    && apply::creates_namespace(
                        &objects,
                        apply::namespace(&body).unwrap_or_default(),
                    ) =>
            {
                Outcome::Waits(
                    "Sent after its Namespace, which this file creates; it cannot be tried before"
                        .into(),
                )
            }
            Err(e) => Outcome::Failed(action_error(&e)),
        };
        out.push(Checked {
            label,
            body,
            outcome,
        });
    }
    out
}

/// The conflicting fields, as the API server lists them.
fn conflict_message(err: &kube::Error) -> String {
    match err {
        kube::Error::Api(s) => capitalized(&s.message),
        other => action_error(other),
    }
}

/// An object that changed between its read and its dry run.
const CHANGED_DURING_CHECK: &str = "It changed on the cluster during the check; check again";

/// Sends the checked objects that change something, in the checked order.
/// Each is sent with the uid and resource version its check saw, so one
/// changed meanwhile is refused. The first refusal stops the rest (objects
/// that waited for the file's own Namespace or definition were not tried
/// before): they are reported as not sent.
pub(crate) async fn send(
    client: Client,
    checked: Vec<Checked>,
    namespace: &str,
    force: bool,
) -> Vec<(String, Result<(), String>)> {
    let bodies: Vec<Value> = checked
        .iter()
        .filter(|c| c.outcome.sends())
        .map(|c| c.body.clone())
        .collect();
    let mut kinds = Kinds::default();
    let mut out = Vec::new();
    let mut refused: Option<String> = None;
    for item in checked.into_iter().filter(|c| c.outcome.sends()) {
        if let Some(first) = &refused {
            out.push((
                item.label,
                Err(format!("Not sent: {first} was refused before it")),
            ));
            continue;
        }
        // Only a kind the file defines is waited for.
        let defined = apply::defines_kind(
            &bodies,
            str_at(&item.body, "/apiVersion"),
            str_at(&item.body, "/kind"),
        );
        let result = send_one(&client, &mut kinds, item.body, namespace, force, defined).await;
        if result.is_err() {
            refused = Some(item.label.clone());
        }
        match &result {
            Ok(()) => tracing::info!(target: "orrery::actions", object = %item.label, "applied"),
            Err(e) => tracing::warn!(
                target: "orrery::actions", object = %item.label, error = %e, "apply refused"
            ),
        }
        out.push((item.label, result));
    }
    out
}

async fn send_one(
    client: &Client,
    kinds: &mut Kinds,
    mut body: Value,
    namespace: &str,
    force: bool,
    defined: bool,
) -> Result<(), String> {
    let (api_version, kind) = (
        str_at(&body, "/apiVersion").to_string(),
        str_at(&body, "/kind").to_string(),
    );
    // A kind defined by the file is served shortly after its definition
    // is created.
    let started = Instant::now();
    let (ar, namespaced) = loop {
        match kinds.resolve(client, &api_version, &kind).await {
            Ok(found) => break found,
            Err(Unresolved::NotServed) if defined && started.elapsed() < DEFINITION_WAIT => {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            Err(Unresolved::NotServed) => {
                return Err(format!(
                    "The cluster does not serve {kind} in {api_version}"
                ));
            }
            Err(Unresolved::Failed(why)) => return Err(why),
        }
    };
    apply::place(&mut body, namespaced, namespace);
    let name = str_at(&body, "/metadata/name").to_string();
    api_for(client, &ar, &body)
        .patch(&name, &params(force, false), &Patch::Apply(&body))
        .await
        .map(drop)
        .map_err(|e| send_error(&e))
}

/// What a refused apply means for the user.
fn send_error(err: &kube::Error) -> String {
    match err {
        e if is_changed(e) => CHANGED_SINCE_CHECK.into(),
        other => action_error(other),
    }
}

/// An object refused because it changed after the check.
pub const CHANGED_SINCE_CHECK: &str =
    "It changed on the cluster after the check; it was not sent. Check again";

#[cfg(test)]
mod tests {
    use super::*;

    fn api(code: u16, reason: &str, message: &str) -> kube::Error {
        let mut s = kube::core::Status::failure(message, reason);
        s.code = code;
        kube::Error::Api(Box::new(s))
    }

    #[test]
    fn a_changed_object_is_not_a_field_conflict() {
        let fields = api(
            409,
            "Conflict",
            "Apply failed with 1 conflict: conflict with \"kubectl-create\" using v1: .data.mode",
        );
        assert!(is_field_conflict(&fields) && !is_changed(&fields));
        for changed in [
            "Operation cannot be fulfilled on configmaps \"a\": the object has been modified; please apply your changes to the latest version and try again",
            "Operation cannot be fulfilled on configmaps \"a\": uid mismatch: the provided object specified uid u-1, and no existing object was found",
            "Precondition failed: UID in precondition: u-1, UID in object meta: u-2",
        ] {
            let e = api(409, "Conflict", changed);
            assert!(is_changed(&e), "{changed}");
            assert!(!is_field_conflict(&e), "{changed}");
            assert_eq!(send_error(&e), CHANGED_SINCE_CHECK);
        }
        // Not a 409: neither.
        let forbidden = api(403, "Forbidden", "configmaps \"a\" is forbidden");
        assert!(!is_changed(&forbidden) && !is_field_conflict(&forbidden));
    }
}
