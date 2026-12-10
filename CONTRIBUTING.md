# Contributing to Orrery

Thanks for your interest in contributing to Orrery!

## Getting Started

1. Install **Rust 1.95+** (`stable` toolchain with `rustfmt` and `clippy`).
2. On Linux (Debian/Ubuntu), install the native dependencies:
   ```bash
   sudo apt-get install -y \
     libfontconfig-dev libwayland-dev libxkbcommon-x11-dev libx11-xcb-dev \
     libssl-dev libzstd-dev libasound2-dev libvulkan1
   ```
3. Run the app locally:
   ```bash
   cargo run
   ```

For local multi-cluster testing, you can spin up two pre-populated `kind` clusters (`kind-orrery-dev` and `kind-orrery-prod`):

```bash
scripts/dev-cluster.sh up
```

## Architecture & Conventions

See [AGENTS.md](AGENTS.md) for the crate boundaries, safety invariants (production guard, Secret redaction, lazy watches), and workspace conventions.

Key rules to keep in mind:
- **Crate boundaries**: keep `kube` and `k8s-openapi` inside `orrery-kube`; keep `orrery-core` free of UI and Kubernetes client imports.
- **Licenses**: any new runtime dependency must use a license listed in [packaging/about.toml](packaging/about.toml) (checked by `cargo-about` during releases). If you add or update bundled fonts or icons under `crates/orrery-app/assets/`, update [packaging/THIRD-PARTY-NOTICES.txt](packaging/THIRD-PARTY-NOTICES.txt) to match.
- **No Secret leakage**: never display, diff, or log plaintext Kubernetes Secret values.

## Verification

Before opening a pull request, run:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

If your changes touch cluster sessions, watches, actions, exec, apply, or port-forwarding in `orrery-kube`, also run the `kind` integration suite:

```bash
cargo test -p orrery-kube --test kind -- --ignored --test-threads=1
```

## Commits & Pull Requests

All **commit messages and PR titles** must follow [Conventional Commits](https://www.conventionalcommits.org/):

```text
<type>(<optional-scope>): <concise imperative summary>
```

- **Types**: `feat`, `fix`, `docs`, `refactor`, `perf`, `test`, `build`, `ci`, `chore`
- **Examples**: `feat(apply): support List manifests`, `fix(shell): preserve scrollback find highlight`, `docs: add contributing guide`
- Keep PRs focused on a single change. For large features or architectural changes, open an issue first to discuss the approach.

## Code of Conduct

Participation in this project is governed by the [Code of Conduct](CODE_OF_CONDUCT.md).
