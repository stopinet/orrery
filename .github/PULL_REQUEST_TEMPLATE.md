## Summary

<!-- Briefly describe what this PR changes and why. -->

Fixes #

## Testing

<!-- Describe how you verified the change (unit tests, kind integration tests, manual UI check). -->

- [ ] `cargo fmt --all --check`
- [ ] `cargo clippy --workspace --all-targets -- -D warnings`
- [ ] `cargo test --workspace`
- [ ] `cargo test -p orrery-kube --test kind -- --ignored --test-threads=1` *(if touching `orrery-kube`)*

## Checklist

- [ ] PR title follows [Conventional Commits](https://www.conventionalcommits.org/) (e.g. `feat(app): ...`, `fix(kube): ...`)
- [ ] Any new runtime dependencies match `packaging/about.toml` (and `packaging/THIRD-PARTY-NOTICES.txt` is updated if bundled assets changed)
- [ ] No Secret values are exposed in UI, diffs, logs, or persisted files
