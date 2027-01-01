# Epoch 2 Protobuf schemas

Reviewed `.proto` sources for L1–L3 live under `teammate/{l1,l2,l3}/v1/`
([EPOCH2.md §5](../../../docs/design/EPOCH2.md#5-schema-ownership-and-reproducible-builds)).
L0 is not Protobuf and stays in `src/l0.rs`.

After editing a schema, run `cargo xtask protocol generate` and commit the updated
`src/generated/` with it; `cargo xtask protocol check` must pass. Never edit generated
files by hand. `check` also runs `buf breaking` against `../buf-baseline.json`;
refresh that baseline with `cargo xtask protocol accept-baseline` only as a reviewed
decision (accepted unreleased schemas, or a dropped Epoch 2 release baseline).
CI additionally runs `cargo xtask protocol breaking --against-ref <base>` against the
trusted target branch's baseline; an intentional break needs the rewritten baseline
plus a `Protocol-Baseline-Accepted: <approver>` commit trailer.
Ordinary builds compile the checked-in code and need no Buf, `protoc` or plugin.
