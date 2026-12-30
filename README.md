# cargo-reap

Zero-overhead Cargo `target/` garbage collector, `rustc-wrapper` background auto-reaper, and fingerprint-thrashing `doctor`.

Cargo never deletes superseded unit artifacts in `target/`. Every dependency update, feature toggle, `RUSTFLAGS` change, or multi-target build writes new hashed artifacts into `deps/`, `build/`, `.fingerprint/`, and `incremental/`, easily bloating busy workspaces to 50–300+ GiB and burning SSD write endurance.

## Why `cargo-reap`?

- **Exact `.fingerprint` Checksum-DAG Reachability (Zero False Evictions)**: Instead of guessing by `mtime` (which breaks on macOS `noatime` and evicts warm caches) or reverse-engineering Cargo's internal `UnitHash` formula, `cargo-reap` traverses Cargo's own persisted `u64` fingerprint pointers inside `.fingerprint/*/*.json`. Coexisting crate versions (`spki 0.7` + `0.8`), host proc-macros, build-script outputs, and cross-compilation targets stay 100% intact.
- **Tames 40+ GiB `incremental/` & `.rcgu.o` Bloat**: Caps `rustc` `incremental/<crate>-<svh>` generations per crate, prunes all superseded `s-*` session snapshots inside active incremental directories, and cleans orphaned unpacked `.rcgu.o` debug objects.
- **Zero-Command Background Auto-Reap (`rustc-wrapper`)**: One line in `~/.cargo/config.toml` makes every project clean itself in the background after real compiles. Fresh (`0.3s` no-op) Cargo runs incur **0.00 ms** overhead because Cargo skips `rustc-wrapper` entirely when units are fresh. Lock hold time is minimized via `O(1)` `rename` into `.reap/trash` before releasing `.cargo-lock`.
- **`cargo reap doctor`**: Pinpoints *why* your `target/` keeps ballooning—detecting macOS unpacked `.rcgu.o` DWARF scatter, compile-time volatile timestamp/git-hash `option_env!` cache-busters, and IDE-vs-CLI fingerprint thrashing.
- **Dual-Generation Cargo Layout Support**: Works out of the box with both classic Cargo (`<= 1.99`: `.fingerprint/<pkg>-<hash>` + `deps/`) and Cargo `1.100+` unified `build-dir` (`build/<pkg>/<hash>/{fingerprint,out,run}`).
- **Tiny & Cross-Platform**: ~650–740 KiB stripped binary, compiles from scratch in ~5 seconds (only `serde` + `serde_json` + OS file locks), verified on macOS, Linux, and Windows.

## Quick Start

```bash
cargo install --path .
```

### 1. Diagnose & Reclaim Existing `target/` Bloat

```bash
# Forensic X-ray of why target/ is growing + reclaimable byte preview
cargo reap doctor

# Preview reclaimable artifacts across the current workspace or recursively across all repos
cargo reap --dry-run
cargo reap --dry-run --recursive ~/code

# Reclaim dead unit hashes, old incremental sessions, and orphaned .rcgu.o files
cargo reap
```

### 2. Enable Automatic Zero-Command Background Reaping

Add to `~/.cargo/config.toml` (run `cargo reap hook print`):

```toml
[build]
rustc-wrapper = "cargo-reap"

# Optional: chain sccache or another wrapper
# [env]
# CARGO_REAP_CHAIN_WRAPPER = "sccache"
```

### 3. Inline Wrapper Mode (`cargo reap <cargo-cmd>`)

```bash
cargo reap build --release
cargo reap test --workspace
cargo reap clippy --all-targets
```

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT License](LICENSE-MIT) at your option.
