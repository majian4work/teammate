## Summary

<!-- Briefly describe the motivation, scope, and changed crates. -->

## Verification

- [ ] `cargo fmt --all -- --check`
- [ ] `cargo clippy --workspace --all-targets -- -D warnings` (or headless exclude)
- [ ] `cargo test --workspace` (or targeted tests)

## Design & Protocol Checklist

- [ ] Changes design/ownership? If yes, `docs/design/DECISIONS.md` entry + user approval linked
- [ ] 是否改动 L0？若是，已更新快照（`crates/protocol/snapshots/l0/`）、跨版本测试通过（`l0_golden_snapshots` / `l0_cross_version` / runner re-attach）、兼容窗口说明（`COMPAT(sunset, scope: l0)`，`>= 12 months / >= 2 minor releases`）
