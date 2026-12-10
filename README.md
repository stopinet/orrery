# Orrery

A fast, native, multi-cluster Kubernetes desktop client written in Rust with GPUI ([gpui-kit](https://github.com/longbridge/gpui-kit)) and [kube-rs](https://kube.rs).

Connect every kubeconfig context as an independent live session, browse workloads and GitOps across clusters in one combined view, inspect resource graphs and merged logs, and make safe, guarded changes.

![Cluster hub](docs/screenshots/hub.png)

| | |
| --- | --- |
| ![Pods across clusters](docs/screenshots/pods.png) | ![Health overview](docs/screenshots/health.png) |
| ![Logs merged across replicas](docs/screenshots/logs-all-replicas.png) | ![Flux resource graph](docs/screenshots/flux-graph.png) |
| ![Pod summary](docs/screenshots/pod-summary.png) | ![Command palette](docs/screenshots/palette.png) |

## Features

- **Multi-cluster views**: Independent live session per kubeconfig context (with standard `KUBECONFIG` merging and exec auth plugins like `aws`, `gcloud`, and `kubelogin`), multi-select cluster scope, combined tables, and cross-cluster YAML diffs.
- **Workloads, CRDs & Helm**: Live filtered/sorted tables for built-in resources, Helm releases, and discovered Custom Resources (with CRD printer columns), plus CPU/memory usage bars and 15-minute sparklines via `metrics.k8s.io`.
- **Flux GitOps & resource graphs**: Interactive dependency graphs for Flux Kustomizations, HelmReleases, workloads, Services, Ingresses, Pods, and Nodes—with automatic root-cause tracing when resources are unhealthy.
- **Logs, Shell & Port Forwarding**: Multi-replica merged log streaming with search and highlighting; an embedded `alacritty_terminal` container shell with scrollback search, mouse support, and ephemeral debug containers; and Pod/Service port forwarding with optional restore on startup.
- **Safe mutations**: Production contexts stay read-only until explicitly unlocked (`Allow changes…`). Supports dry-run reviewed YAML editing and multi-document YAML apply, workload restart/scale/pause/rollback, CronJob suspend/run-now, node cordon, pod delete, and Flux reconcile/suspend—all with RBAC pre-checks and UID guards. Secret values are never shown in the clear.
- **Fast navigation**: Split-pane view with independent per-pane history and cluster scope, plus a fuzzy command palette for jumping to resources or triggering actions.

## Install

Prebuilt packages are published on [GitHub Releases](https://github.com/stopinet/orrery/releases) (builds are not yet code-signed/notarized):

| Platform | Package |
| --- | --- |
| Windows 10/11 (x64) | `.msi` installer (per-user, no admin required) or `.zip` |
| macOS 15+ (Apple Silicon) | `.dmg` disk image |
| Ubuntu 24.04+ / Debian 13+ | `.deb` (`sudo apt install ./orrery_*.deb`) |
| Fedora 40+ | `.rpm` (`sudo dnf install ./orrery-*.rpm`) |
| Other Linux (x86_64, glibc 2.39+) | `.tar.gz` (requires Vulkan or EGL, `libxkbcommon`, `libxcb`) |

## Build from source

Requires **Rust 1.95+** (stable).

On Linux (Debian/Ubuntu), install system dependencies first:

```bash
sudo apt-get install -y \
  libfontconfig-dev libwayland-dev libxkbcommon-x11-dev libx11-xcb-dev \
  libssl-dev libzstd-dev libasound2-dev libvulkan1
```

Build and run:

```bash
cargo run --release
```

## Keyboard shortcuts

| Shortcut | Action |
| --- | --- |
| `Ctrl+K` / `⌘K` | Open command palette |
| `Ctrl+\` / `⌘\` | Open split view |
| `Ctrl+Click` / `⌘+Click` | Open link in the other pane |
| `F6` | Switch active pane |
| `Alt+←` / `Alt+→` or `Ctrl+[` / `Ctrl+]` | Navigate back / forward |
| `Ctrl+Shift+F` / `⌘F` | Find in terminal scrollback |

## Configuration

Orrery reads `~/.kube/config` (or `KUBECONFIG`) out of the box and never writes credentials to disk.

| Environment variable | Purpose |
| --- | --- |
| `KUBECONFIG` | Colon/semicolon-separated kubeconfig paths (merged like `kubectl`) |
| `ORRERY_PRODUCTION` | Comma-separated words marking contexts as production (default: `prod,production,prd`; set empty to disable) |
| `ORRERY_CONFIG_DIR` | Override config folder (`forwards.json`, `layout.json`) |
| `ORRERY_LOG_DIR` | Override log folder (default: `~/.local/state/orrery`, `~/Library/Logs/Orrery`, `%LOCALAPPDATA%\Orrery\logs`) |
| `RUST_LOG` | Log filter (default: `orrery=info,orrery_kube=info,warn`) |

## Architecture

```text
crates/
  orrery-app      GPUI / gpui-kit desktop UI (no kube-rs imports)
  orrery-core     Domain types, shared Store, view models, graphs, diffs
  orrery-kube     ClusterManager, per-context sessions, lazy watches, metrics, logs, exec, port-forward
  orrery-connect  ConnectionProvider trait and Direct provider
```

## Development & testing

Run unit tests and lints:

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

Spin up local `kind` dev clusters (`kind-orrery-dev` and `kind-orrery-prod`) with sample workloads and run integration tests:

```bash
scripts/dev-cluster.sh up
cargo test -p orrery-kube --test kind -- --ignored --test-threads=1
```

## License

Licensed under the [Apache License, Version 2.0](LICENSE). Third-party font, icon, and crate licenses are listed in [packaging/THIRD-PARTY-NOTICES.txt](packaging/THIRD-PARTY-NOTICES.txt) and bundled with every release.
