# AGENTS.md

Project conventions and invariants for working in Orrery.

## Architecture invariants

- **Crate boundaries**:
  - `orrery-app` owns GPUI / `gpui-kit` UI and talks to clusters exclusively through `orrery-kube::ClusterManager` and `orrery-core::Store`. Keep `kube` and `k8s-openapi` types inside `orrery-kube`.
  - `orrery-core` holds domain types, `Store`, view models, graphs, and diffs with zero UI or Kubernetes client imports.
  - `orrery-connect` defines `ConnectionProvider` with zero workspace dependencies.
- **Async separation**: Run all Kubernetes and network I/O on `ClusterManager`'s tokio runtime. UI code awaits runtime-agnostic channels on the GPUI executor and stays non-blocking.
- **Lazy watches**: Views declare the kinds they display; keep ConfigMaps and Secrets on metadata-only watches.

## Safety & dependencies

- **Production guard**: Enforce production read-only locks inside `ClusterManager` itself in addition to UI state. Guard mutating requests with object UID checks and RBAC pre-checks (`SelfSubjectAccessReview`).
- **Secrets**: Redact Secret values everywhere—UI, YAML views, diffs, logs, and persisted config. Compare Secret keys via fingerprints computed on fetch.
- **Licenses**: Every new runtime crate must match the allowlist in `packaging/about.toml` (checked by `cargo-about` during release). When adding or updating bundled fonts or icons under `crates/orrery-app/assets/`, update `packaging/THIRD-PARTY-NOTICES.txt` to match (enforced by unit tests).

## Verification

Before considering a change done, run and pass:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

When changing cluster, watch, action, exec, apply, or port-forward logic in `orrery-kube`, also run the `kind` integration suite (starts two local clusters via `scripts/dev-cluster.sh up`):

```bash
cargo test -p orrery-kube --test kind -- --ignored --test-threads=1
```

## Commits & PR titles

Use [Conventional Commits](https://www.conventionalcommits.org/) for **all commit messages and PR titles**:

```text
<type>(<optional-scope>): <concise imperative summary>
```

- **Types**: `feat`, `fix`, `docs`, `refactor`, `perf`, `test`, `build`, `ci`, `chore`
- **Scopes** (optional, match the area touched): `app`, `core`, `kube`, `connect`, `actions`, `apply`, `shell`, `forward`, `flux`, `helm`, `ci`
- **Breaking changes**: Add `!` before `:` (e.g. `feat(core)!: ...`) or a `BREAKING CHANGE:` footer.
- **Style**: Lowercase summary, imperative mood, no trailing period (e.g. `fix(apply): stop at the first refusal`). Keep the body focused on *why* and non-obvious trade-offs.
