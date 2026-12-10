//! Kubeconfig discovery: honours `KUBECONFIG` (several files, merged in order like
//! kubectl) and falls back to `~/.kube/config`. Credentials are never copied: the
//! merged in-memory `Kubeconfig` is handed to kube-rs, which runs exec plugins
//! (aws, gcloud, kubelogin) itself.

use std::path::{Path, PathBuf};

use kube::config::Kubeconfig;

/// One context, as shown on the hub.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextEntry {
    pub name: String,
    pub cluster: String,
    pub server: String,
    pub user: String,
    pub namespace: Option<String>,
    /// Name of the exec plugin command, if the user authenticates with one.
    pub exec: Option<String>,
    /// File the context was first defined in.
    pub source: PathBuf,
}

/// The merged kubeconfig plus per-context metadata.
#[derive(Clone, Debug, Default)]
pub struct KubeconfigSet {
    pub merged: Kubeconfig,
    pub contexts: Vec<ContextEntry>,
    pub sources: Vec<PathBuf>,
    pub current_context: Option<String>,
    /// Files that exist but could not be parsed.
    pub errors: Vec<(PathBuf, String)>,
}

/// Paths to read: `KUBECONFIG` (platform path separator), else `~/.kube/config`.
pub fn kubeconfig_paths(env: Option<&str>, home: Option<&Path>) -> Vec<PathBuf> {
    match env {
        Some(v) if !v.trim().is_empty() => {
            let sep = if cfg!(windows) { ';' } else { ':' };
            let mut out: Vec<PathBuf> = Vec::new();
            for p in v.split(sep).filter(|p| !p.is_empty()) {
                let p = PathBuf::from(p);
                if !out.contains(&p) {
                    out.push(p);
                }
            }
            out
        }
        _ => home
            .map(|h| vec![h.join(".kube").join("config")])
            .unwrap_or_default(),
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

/// Paths to read: `KUBECONFIG` (or `~/.kube/config`), followed by any extra
/// kubeconfig files configured by the user (deduplicated, preserving order).
pub fn resolve_paths(extra: &[PathBuf]) -> Vec<PathBuf> {
    let env = std::env::var("KUBECONFIG").ok();
    let mut paths = kubeconfig_paths(env.as_deref(), home_dir().as_deref());
    for p in extra {
        if !p.as_os_str().is_empty() && !paths.contains(p) {
            paths.push(p.clone());
        }
    }
    paths
}

/// Lightweight metadata snapshot of the candidate kubeconfig paths, used to
/// detect creations, deletions, and atomic rewrites without parsing YAML.
pub(crate) type PathFingerprint = Vec<(PathBuf, Option<(u64, Option<std::time::SystemTime>)>)>;

pub(crate) fn fingerprint_paths(paths: &[PathBuf]) -> PathFingerprint {
    paths
        .iter()
        .map(|p| {
            let meta = std::fs::metadata(p)
                .ok()
                .map(|m| (m.len(), m.modified().ok()));
            (p.clone(), meta)
        })
        .collect()
}

/// Whether `entry` resolves to the exact same cluster and user definitions in
/// both merged kubeconfigs (so its running session can stay undisturbed across
/// a kubeconfig reload).
pub(crate) fn context_config_equal(a: &Kubeconfig, b: &Kubeconfig, entry: &ContextEntry) -> bool {
    let cluster_of = |cfg: &Kubeconfig| {
        cfg.clusters
            .iter()
            .find(|c| c.name == entry.cluster)
            .and_then(|c| serde_json::to_value(c).ok())
    };
    let user_of = |cfg: &Kubeconfig| {
        cfg.auth_infos
            .iter()
            .find(|u| u.name == entry.user)
            .and_then(|u| serde_json::to_value(u).ok())
    };
    cluster_of(a) == cluster_of(b) && user_of(a) == user_of(b)
}

/// Loads and merges the given files (missing files are skipped, like kubectl).
pub fn load_paths(paths: &[PathBuf]) -> KubeconfigSet {
    let mut set = KubeconfigSet::default();
    let mut merged: Option<Kubeconfig> = None;
    let mut first_def: Vec<(String, PathBuf)> = Vec::new();
    for path in paths {
        if !path.exists() {
            continue;
        }
        match Kubeconfig::read_from(path) {
            Ok(cfg) => {
                let names: Vec<String> = cfg.contexts.iter().map(|c| c.name.clone()).collect();
                let result = match merged.take() {
                    None => Ok(cfg),
                    Some(m) => m.clone().merge(cfg).map_err(|e| (m, e.to_string())),
                };
                match result {
                    Ok(x) => {
                        merged = Some(x);
                        // Record the file only once its contents are part of the merge.
                        for name in names {
                            if !first_def.iter().any(|(n, _)| n == &name) {
                                first_def.push((name, path.clone()));
                            }
                        }
                        set.sources.push(path.clone());
                    }
                    Err((m, e)) => {
                        merged = Some(m);
                        set.errors.push((path.clone(), e));
                    }
                }
            }
            Err(e) => set.errors.push((path.clone(), e.to_string())),
        }
    }
    let merged = merged.unwrap_or_default();
    set.contexts = contexts_of(&merged, &first_def);
    set.current_context = merged.current_context.clone();
    set.merged = merged;
    set
}

/// Parses kubeconfig YAML text (used by tests and by `load_paths`).
pub fn from_yaml(text: &str, source: &Path) -> Result<KubeconfigSet, String> {
    let cfg = Kubeconfig::from_yaml(text).map_err(|e| e.to_string())?;
    let defs: Vec<(String, PathBuf)> = cfg
        .contexts
        .iter()
        .map(|c| (c.name.clone(), source.to_path_buf()))
        .collect();
    Ok(KubeconfigSet {
        contexts: contexts_of(&cfg, &defs),
        current_context: cfg.current_context.clone(),
        sources: vec![source.to_path_buf()],
        merged: cfg,
        errors: Vec::new(),
    })
}

fn contexts_of(cfg: &Kubeconfig, defs: &[(String, PathBuf)]) -> Vec<ContextEntry> {
    cfg.contexts
        .iter()
        .map(|named| {
            let ctx = named.context.clone().unwrap_or_default();
            let server = cfg
                .clusters
                .iter()
                .find(|c| c.name == ctx.cluster)
                .and_then(|c| c.cluster.as_ref())
                .and_then(|c| c.server.clone())
                .unwrap_or_default();
            let user = ctx.user.clone().unwrap_or_default();
            let exec = cfg
                .auth_infos
                .iter()
                .find(|a| a.name == user)
                .and_then(|a| a.auth_info.as_ref())
                .and_then(|a| a.exec.as_ref())
                .and_then(|e| e.command.clone())
                .map(|cmd| {
                    Path::new(&cmd)
                        .file_name()
                        .map(|f| f.to_string_lossy().to_string())
                        .unwrap_or(cmd)
                });
            ContextEntry {
                name: named.name.clone(),
                cluster: ctx.cluster.clone(),
                server,
                user,
                namespace: ctx.namespace.clone(),
                exec,
                source: defs
                    .iter()
                    .find(|(n, _)| n == &named.name)
                    .map(|(_, p)| p.clone())
                    .unwrap_or_default(),
            }
        })
        .collect()
}

/// Guesses the distribution from the server URL and version string.
pub fn guess_distribution(server: &str, git_version: &str) -> Option<String> {
    let v = git_version.to_ascii_lowercase();
    let s = server.to_ascii_lowercase();
    let d = if v.contains("eks") || s.contains(".eks.amazonaws.com") {
        "EKS"
    } else if v.contains("gke") || s.contains("container.googleapis.com") {
        "GKE"
    } else if s.contains("azmk8s.io") {
        "AKS"
    } else if v.contains("k3s") {
        "k3s"
    } else if v.contains("rke2") {
        "RKE2"
    } else if s.contains("127.0.0.1") || s.contains("localhost") {
        "kind"
    } else {
        return None;
    };
    Some(d.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = r#"
apiVersion: v1
kind: Config
current-context: kind-dev
clusters:
- name: kind-dev
  cluster:
    server: https://127.0.0.1:6443
    insecure-skip-tls-verify: true
- name: eks-prod
  cluster:
    server: https://ABC.gr7.eu-central-1.eks.amazonaws.com
contexts:
- name: kind-dev
  context: {cluster: kind-dev, user: kind-dev, namespace: payments}
- name: prod-eu-1
  context: {cluster: eks-prod, user: aws}
users:
- name: kind-dev
  user: {token: abc}
- name: aws
  user:
    exec:
      apiVersion: client.authentication.k8s.io/v1beta1
      command: /usr/local/bin/aws
      args: [eks, get-token, --cluster-name, prod]
"#;

    const B: &str = r#"
apiVersion: v1
kind: Config
clusters:
- name: k3s
  cluster: {server: https://10.0.0.5:6443}
contexts:
- name: dev-k3s
  context: {cluster: k3s, user: k3s}
- name: kind-dev
  context: {cluster: k3s, user: k3s}
users:
- name: k3s
  user: {token: xyz}
"#;

    #[test]
    fn parses_contexts() {
        let set = from_yaml(A, Path::new("/tmp/a")).unwrap();
        assert_eq!(set.current_context.as_deref(), Some("kind-dev"));
        assert_eq!(set.contexts.len(), 2);
        let dev = &set.contexts[0];
        assert_eq!(dev.server, "https://127.0.0.1:6443");
        assert_eq!(dev.namespace.as_deref(), Some("payments"));
        assert_eq!(dev.exec, None);
        let prod = &set.contexts[1];
        assert_eq!(prod.exec.as_deref(), Some("aws"));
        assert_eq!(prod.cluster, "eks-prod");
    }

    #[test]
    fn merges_multiple_files_first_wins() {
        let dir = std::env::temp_dir().join(format!("orrery-kc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a");
        let b = dir.join("b");
        std::fs::write(&a, A).unwrap();
        std::fs::write(&b, B).unwrap();
        let missing = dir.join("missing");
        let set = load_paths(&[a.clone(), missing, b.clone()]);
        let names: Vec<_> = set.contexts.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["kind-dev", "prod-eu-1", "dev-k3s"]);
        // kind-dev from the first file keeps its server.
        assert_eq!(set.contexts[0].server, "https://127.0.0.1:6443");
        assert_eq!(set.contexts[0].source, a);
        assert_eq!(set.contexts[2].source, b);
        assert_eq!(set.sources.len(), 2);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn env_paths() {
        let home = Path::new("/home/u");
        assert_eq!(
            kubeconfig_paths(None, Some(home)),
            vec![PathBuf::from("/home/u/.kube/config")]
        );
        #[cfg(not(windows))]
        assert_eq!(
            kubeconfig_paths(Some("/a:/b::/a"), Some(home)),
            vec![PathBuf::from("/a"), PathBuf::from("/b")]
        );
        assert_eq!(kubeconfig_paths(Some(""), Some(home)).len(), 1);
    }

    #[test]
    fn distributions() {
        assert_eq!(
            guess_distribution("https://x.eks.amazonaws.com", "v1.34.1-eks-1").as_deref(),
            Some("EKS")
        );
        assert_eq!(
            guess_distribution("https://127.0.0.1:6443", "v1.35.0").as_deref(),
            Some("kind")
        );
        assert_eq!(
            guess_distribution("https://10.0.0.1", "v1.33.2+k3s1").as_deref(),
            Some("k3s")
        );
        assert_eq!(guess_distribution("https://10.0.0.1", "v1.33.2"), None);
    }
}
