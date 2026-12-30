# Contributing to `cargo-reap`

Thank you for your interest in contributing to `cargo-reap`!

## Core Design Invariants

1. **Zero False Cache Evictions (`100% fresh: true`)**:
   Reaping must never invalidate artifacts required by the kept build generation(s). Any change to reachability or slot grouping in `src/scan.rs` / `src/reap.rs` must preserve 100% `fresh: true` under `cargo build --message-format=json`.
2. **Cargo Lock Discipline & Minimal Lock Window**:
   Never mutate a profile directory without holding `.reap/worker.lock` and Cargo's advisory locks (`.cargo-lock`, `.cargo-build-lock`, `.cargo-artifact-lock`) via `ProfileLockGuard`. Move directories into `.reap/trash` via `O(1)` `fs::rename` and drop Cargo locks before recursive deletion.
3. **Dual-Generation Cargo Layout Compatibility**:
   Support both classic Cargo (`<= 1.99`: `.fingerprint/<pkg>-<16hex>` + `deps/`) and Cargo `1.100+` unified `build-dir` (`build/<pkg>/<16hex>/{fingerprint,out,run}`).
4. **Zero Dependency Bloat**:
   Keep the dependency tree minimal (`serde`, `serde_json`, `libc` on Unix, `windows-sys` on Windows) so `cargo install cargo-reap` compiles from scratch in ~5 seconds and produces a ~700 KiB binary.

## Codebase Overview

- `src/cli.rs` — Fast `argv` dispatcher distinguishing `rustc-wrapper`, internal `__bg-reap`, and CLI subcommands.
- `src/lock.rs` — Cross-platform advisory file locks (`flock` on Unix, `LockFileEx`/`UnlockFileEx` on Windows).
- `src/scan.rs` — Workspace discovery, nested `CARGO_TARGET_DIR` detection, and `.fingerprint` `u64` DAG parsing.
- `src/reap.rs` — Slot seeding, transitive BFS reachability, `incremental/` session pruning, and `.reap/trash` sweeping.
- `src/trace.rs` — Streaming `--message-format=json-diagnostic-rendered-ansi` tracer for `cargo reap <cmd>`.
- `src/wrapper.rs` — `rustc-wrapper` hot path, wrapper chaining (`CARGO_REAP_CHAIN_WRAPPER`), and detached worker spawning.
- `src/doctor.rs` — Forensic `target/` bloat and cache-buster diagnostics.
- `tests/integration.rs` — End-to-end integration tests verifying DAG reaping, `100% fresh` warm cache hits, background `rustc-wrapper` reaping, and `doctor` diagnostics.

## Local Development & Verification

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```
