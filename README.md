# cargo-reap

**English** | [简体中文](README.zh-CN.md) | [日本語](README.ja.md)

Zero-overhead Cargo `target/` garbage collector, `rustc-wrapper` background auto-reaper, and fingerprint-thrashing `doctor`.

Cargo never deletes superseded unit artifacts in `target/`. Every dependency update, feature toggle, `RUSTFLAGS` change, branch switch, or multi-target build writes new hashed files into `deps/`, `build/`, `.fingerprint/`, and `incremental/`—easily bloating active workspaces to **15–300+ GiB**, busting CI cache limits, and burning SSD write endurance.

`cargo-reap` reclaims **40%–80%** of `target/` in milliseconds while keeping your active build **100% warm (`fresh: true`)**.

## How `cargo-reap` Compares

| Capability | `cargo clean` | `cargo-sweep` | `cargo-gc` | **`cargo-reap`** |
| :--- | :---: | :---: | :---: | :---: |
| Keeps latest build 100% warm (`fresh: true`) | No (cold rebuild) | Partial (`mtime` heuristics) | Yes | **Yes (exact `.fingerprint` `u64` DAG)** |
| Prunes `incremental/` generations & `s-*` sessions | Wipes all | No | No | **Yes (caps generations + keeps 1 live `s-*` session)** |
| Sweeps macOS unpacked `.rcgu.o` debug objects | Wipes all | Partial | Partial | **Yes** |
| Cargo `1.100+` unified `build-dir` (`build/<pkg>/<hash>`) | Yes | Broken | Broken | **Yes (supports both `<= 1.99` & `1.100+`)** |
| Zero-command background mode (`rustc-wrapper`) | No | No | No (`cargo gc <cmd>`) | **Yes (`0.00 ms` on fresh builds, chains `sccache`)** |
| `#![no_std]` `-Z build-std` & nested `CARGO_TARGET_DIR` | Wipes all | Partial | No | **Yes** |
| `doctor` root-cause diagnostics | No | No | No | **Yes (`.rcgu.o`, volatile `option_env!`, thrashing)** |
| Binary size & cold compile time | Built-in | ~4 MiB / 50+ crates | ~2 MiB | **~700 KiB / 4 crates (~5s build)** |

## How It Works

```mermaid
flowchart LR
    A["Workspace Cargo.toml + All Profiles"] --> B["Slot Seeds (lib / bin / test, check vs codegen)"]
    B --> C["Keep N Latest Generations (debug=2, release=1)"]
    C --> D["Transitive BFS over .fingerprint/*.json u64 Edges"]
    D --> E["Lock .cargo-lock -> O(1) rename Dead Units & Stale incremental/s-* to .reap/trash"]
    E --> F["Unlock Immediately -> Async Delete .reap/trash"]
```

1. **Exact `.fingerprint` Checksum-DAG Reachability (Zero False Evictions)**:
   Instead of relying on filesystem `mtime`/`atime` (which breaks under `noatime` and evicts untouched transitive dependencies) or reverse-engineering Cargo's internal `SipHash` formula (which changes across Rust versions), `cargo-reap` reads Cargo's own persisted 16-hex fingerprint markers and `.json` `"deps"` `u64` pointers. Coexisting duplicate crate versions (`syn 1` + `syn 2`), cross-profile host `proc-macro` crates, `build.rs` outputs, and `-Z build-std` sysroot crates stay 100% reachable.
2. **Independent Slot Isolation (`check` / `rust-analyzer` vs `build` vs `test`)**:
   Compilation units are grouped by `(package_stem, target_role, has_codegen_artifact)`. Running `cargo check` or saving a file in `rust-analyzer` (`.rmeta`-only slot) will **never** evict your compiled `cargo build` or `cargo test` binaries—even under `--keep 1`.
3. **Taming `incremental/` & Residual `.lock` Files**:
   `rustc` creates a new `incremental/<crate>-<svh>` directory whenever crate metadata/flags change and never deletes older `<svh>` directories. `cargo-reap` maps active target stems from live units, caps `<svh>` generations per target, probes advisory locks non-blockingly (`flock` / `LockFileEx`) so leftover 0-byte `s-*.lock` files never block cleanup, and trims superseded `s-*` session snapshots inside active directories.
4. **Sub-Millisecond Lock Hold via `O(1)` Trash Rename**:
   Before mutating a profile, `cargo-reap` acquires `.reap/worker.lock` plus Cargo's `.cargo-lock`, `.cargo-build-lock`, and `.cargo-artifact-lock` in deterministic order, moves dead directories into `.reap/trash/` via same-filesystem `O(1)` `rename`, and releases Cargo's locks **before** unlinking files from disk.

## Benchmarks (macOS, Linux, Windows)

Every benchmark below replays real multi-commit, feature-toggle, and profile churn workloads, runs `cargo-reap`, and immediately asserts **`cargo <cmd> --message-format=json` achieves `100% fresh: true` (zero false recompilations)**.

### 1. Cross-Platform Open-Source Suite (`--keep 1 --keep-incremental 1`)

| Project & Churn Workload | macOS `arm64` (APFS, Cargo 1.96) | Linux `x86_64` (WSL2 ext4, Cargo 1.98) | Windows 10 `x86_64` (NTFS, Cargo 1.100 MSVC) | Post-Reap Warm Cache Hit |
| :--- | :--- | :--- | :--- | :--- |
| **`BurntSushi/ripgrep`** (9-step commit replay + `pcre2` C FFI + `check`/`test`/`release`) | `1.72 GiB -> 566.2 MiB` (**-67.8%** in `361 ms`, `5,052 -> 1,413` `.rcgu.o`) | `2.52 GiB -> 941.8 MiB` (**-63.4%** in `241 ms`) | `1.90 GiB -> 753.0 MiB` (**-61.4%** in `572 ms`) | **100% `fresh`** (`50–52` debug + `50–52` release units in `0.04–0.18s`) |
| **`tokio-rs/tokio`** (workspace + `tokio-macros` + 3 feature sets + `clippy` + `sync_mpsc` test) | `1.09 GiB -> 710.9 MiB` (**-36.4%** in `90 ms`) | `1.33 GiB -> 910.3 MiB` (**-33.0%** in `50 ms`) | `1.40 GiB -> 925.9 MiB` (**-35.5%** in `292 ms`) | **100% `fresh`** (`35–36` workspace + `78–86` test units in `0.06–0.19s`) |
| **`sharkdp/fd`** (commit replay + `completions` `build.rs` + C `jemalloc` on Linux) | `373.7 MiB -> 173.3 MiB` (**-53.6%** in `111 ms`) | `817.0 MiB -> 402.3 MiB` (**-50.8%** in `86 ms`) | `477.6 MiB -> 255.9 MiB` (**-46.4%** in `244 ms`) | **100% `fresh`** (`69–71` units incl. `jemalloc` in `0.04–0.17s`) |
| **`sharkdp/bat`** (262–285 units + C `onig_sys` + syntax asset compression `build.rs`) | `2.11 GiB -> 957.9 MiB` (**-55.6%** in `491 ms`) | `2.96 GiB -> 1.34 GiB` (**-54.7%** in `274 ms`) | `3.55 GiB -> 1.70 GiB` (**-52.3%** in `1.33s`) | **100% `fresh`** (`262–285` units incl. C `onig_sys` in `0.15–0.25s`) |
| **`nushell/nushell`** (46 workspace crates, **714 units**, 2 `RUSTFLAGS` switches on macOS) | `16.77 GiB -> 8.08 GiB` (**-51.8% / -8.69 GiB** in `2.14s`) | — | — | **100% `fresh`** (`714/714` `check` in `0.53s`, `697/697` `build` in `0.33s`) |

### 2. Continuous `RUSTC_WRAPPER=cargo-reap` Overhead (`ripgrep` 9-Build Replay, Default `keep=2` Debug / `keep=1` Release)

| Platform | Plain Cargo Total Time / Final `target/` | `RUSTC_WRAPPER=cargo-reap` Total Time / Final `target/` | Automatic Space Saved |
| :--- | :--- | :--- | :--- |
| **macOS `arm64` (Cargo 1.96)** | `42.9s` / `1.72 GiB` | `43.9s` / **`887.0 MiB`** | **-49.5%** (`100% fresh` in `0.05s`) |
| **Linux `x86_64` (Cargo 1.98)** | `42.6s` / `2.52 GiB` | `42.9s` (`+0.3s` across 9 builds) / **`1.32 GiB`** | **-47.6%** (`100% fresh` in `0.13s`) |
| **Windows 10 `x86_64` (Cargo 1.100)** | `49.0s` / `1.90 GiB` | `50.6s` / **`1.13 GiB`** | **-40.8%** (`100% fresh` in `0.17s`) |

### 3. Sample `cargo reap doctor` Output (`nushell/nushell` on macOS)

```text
Cargo Reap Doctor (/path/to/nushell)
  target dir : /path/to/nushell/target
  total size : 16.77 GiB (reclaimable now: 2.35 GiB)

  [WARN] reclaimable-artifacts    2.35 GiB of 16.77 GiB in target/ consists of superseded unit hashes, stale incremental sessions, or dead objects
         -> fix: Run `cargo reap` to reclaim immediately without invalidating active build caches.
  [WARN] split-debuginfo          Found 13628 unpacked `.rcgu.o` debug object files (3.36 GiB); macOS defaults to `unpacked` DWARF which scatters tens of thousands of object files
         -> fix: Add `split-debuginfo = "packed"` under `[profile.dev]` and `[profile.test]` in Cargo.toml.
  [WARN] volatile-compile-env     Detected 2 compile-time volatile env reference(s) (crates/nu-cmd-lang/build.rs:10 (NU_COMMIT_HASH), crates/nu-cmd-lang/src/core_commands/version.rs:169 (NU_COMMIT_HASH)) that can bust Cargo fingerprints on every build
         -> fix: Replace compile-time build timestamps/git hashes (`option_env!`/`rerun-if-env-changed`) with a post-link static binary stamp slot or confine them strictly to the top-level binary crate.
```

## Installation

```bash
# From crates.io (compiles in ~5 seconds; zero heavy dependencies)
cargo install cargo-reap

# Or download prebuilt binary instantly via cargo-binstall
cargo binstall cargo-reap

# Or from local source
cargo install --path .
```

## Usage Guide

### 1. Diagnose & Reclaim Existing `target/` Bloat

```bash
# Forensic X-ray of why target/ is growing + reclaimable byte preview
cargo reap doctor

# Preview reclaimable bytes in the current workspace or recursively across all your Rust projects
cargo reap --dry-run
cargo reap --dry-run --recursive ~/code

# Reclaim stale artifacts (default: keeps 2 latest debug generations & 1 latest release generation)
cargo reap

# Maximum compaction: keep strictly the single latest generation per slot
cargo reap --keep 1 --keep-incremental 1
```

### 2. Zero-Command Automatic Background Reaping (`rustc-wrapper`)

Set `cargo-reap` once in `~/.cargo/config.toml` (run `cargo reap hook print` to generate, or `cargo reap hook status` to verify):

```toml
[build]
rustc-wrapper = "cargo-reap"
```

- **Zero overhead on warm builds**: When Cargo determines all units are `fresh`, Cargo does not invoke `rustc-wrapper` at all (**`0.00 ms`** cost).
- **Chaining `sccache` or another wrapper**: If you already use `sccache`, chain it via `[env]` in `~/.cargo/config.toml`:

```toml
[build]
rustc-wrapper = "cargo-reap"

[env]
CARGO_REAP_CHAIN_WRAPPER = "sccache"
```

### 3. Inline Traced Commands (`cargo reap <cargo-cmd>`)

Run any Cargo command directly through `cargo-reap` to stream JSON compiler artifacts and sweep dead units right after a real compile:

```bash
cargo reap build --release
cargo reap test --workspace
cargo reap clippy --all-targets
```

### 4. Slimming GitHub Actions CI Caches

Rust CI caches frequently breach GitHub Actions' 10 GB cache limit and trigger constant cache evictions. Add a single step before saving `target/` to shrink your CI cache by **50%–65%** while keeping the next CI run 100% warm:

```yaml
- name: Build & Test
  run: cargo test --workspace

- name: Compact target/ before saving CI cache
  run: |
    cargo binstall -y cargo-reap || cargo install cargo-reap
    cargo reap --keep 1 --keep-incremental 1
```

## CLI & Environment Reference

### CLI Options

| Flag / Subcommand | Description |
| :--- | :--- |
| `cargo reap [PATH]` | Reap stale artifacts in the current or specified workspace |
| `cargo reap --dry-run` (`-n`) | Preview reclaimable bytes per profile without modifying files |
| `cargo reap --recursive <DIR>` (`-r`) | Discover and reap all Cargo workspaces (including `[workspace] exclude` sub-crates) under `<DIR>` |
| `--keep <N>` | Active fingerprint generations to keep per `(crate, role, codegen)` slot (default: `1` release, `2` debug) |
| `--keep-incremental <N>` | `incremental/<crate>-<svh>` directories to keep per active target (default: `1` release, `3` debug; each pruned to 1 newest `s-*` session) |
| `--max-age-days <DAYS>` | Evict secondary (`rank >= 1`) generations older than `<DAYS>` (default: `14`; `rank 0` is always kept warm) |
| `--grace-secs <SECS>` | Protect any unit touched within the last `<SECS>` seconds (default: `0` CLI, `90` background worker) |
| `--profile <NAME>` | Restrict reaping to a specific profile (e.g. `debug`, `release`, `aarch64-linux-android/release`) |
| `--trace` | Run `cargo check` JSON trace first to intersect exact active hashes |
| `--json` / `--verbose` (`-v`) | Emit machine-readable JSON report or list every removed path |
| `cargo reap doctor` | Diagnose `target/` bloat root causes (`split-debuginfo`, volatile compile-time env vars, slot thrashing) |
| `cargo reap hook [status\|print]` | Inspect or print `~/.cargo/config.toml` `rustc-wrapper` configuration |

### Environment Variables (`rustc-wrapper` Mode)

| Variable | Default | Description |
| :--- | :--- | :--- |
| `CARGO_REAP_CHAIN_WRAPPER` | *(unset)* | Downstream compiler wrapper executable to chain (e.g. `sccache`) |
| `CARGO_REAP_INTERVAL_SECS` | `30` | Minimum cooldown in seconds between background reap spawns per profile |
| `CARGO_REAP_GRACE_SECS` | `90` | Grace window protecting recently created artifacts during background sweeps |
| `CARGO_REAP_DISABLE` | `0` | Set to `1` to bypass observation/reaping temporarily while keeping `rustc-wrapper` configured |

## FAQ

**Q: Will `rust-analyzer` or `cargo check` wipe out my `cargo build` cache?**
No. `cargo-reap` partitions unit slots by `(pkg_stem, role_signature, has_codegen_artifact)`. Metadata-only builds (`.rmeta` from `cargo check` / `rust-analyzer`) and codegen builds (`.rlib` / binaries from `cargo build` / `cargo test`) live in separate slots and never evict each other, even when `--keep 1` is used.

**Q: Why does `debug` default to keeping 2 generations (`--keep 2`) instead of 1?**
During local development, you frequently toggle between two states (e.g., enabling/disabling a feature flag or switching between slightly different IDE and terminal flags). Keeping 2 debug generations lets you bounce back and forth without recompiling, while capping unbounded `target/` growth. For CI or maximum disk reclamation, pass `--keep 1 --keep-incremental 1`.

**Q: Is it safe if another terminal or IDE is running `cargo` at the same time?**
Yes. Before touching any profile, `cargo-reap` acquires Cargo's own advisory locks (`.cargo-lock`, `.cargo-build-lock`, `.cargo-artifact-lock`) using native OS locks (`flock` on Unix, `LockFileEx` on Windows), performs fast `O(1)` directory renames into `.reap/trash`, and releases Cargo's locks immediately before deleting files.

**Q: Does it work with Cargo `1.100+`'s new `build-dir` layout?**
Yes. Cargo `1.100` unified `.fingerprint/` and `deps/` into `target/<profile>/build/<pkg>/<16hex>/{fingerprint,out,run}`. `cargo-reap` natively supports both classic Cargo (`<= 1.99`) and Cargo `1.100+` out of the box.

## Contributing

Contributions, bug reports, and edge-case workspace layouts are welcome! See [CONTRIBUTING.md](CONTRIBUTING.md) and [CHANGELOG.md](CHANGELOG.md).

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT License](LICENSE-MIT) at your option.
