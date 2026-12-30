# Changelog

All notable changes to `cargo-reap` will be documented in this file.

The format is based on Keep a Changelog, and this project adheres to Semantic Versioning.

## [0.1.0] - 2026-12-30

### Added
- **Offline `.fingerprint` `u64` Checksum-DAG Engine**: Exact cross-profile mark-and-sweep garbage collection with zero false cache evictions across multi-version dependencies, host `proc-macro` crates, `build.rs` outputs, and `#![no_std]` `-Z build-std` builds.
- **Dual-Generation Cargo Layout Support**: Full compatibility with both classic Cargo (`<= 1.99`: `.fingerprint/<pkg>-<hash>` + `deps/`) and Cargo `1.100+` unified `build-dir` (`build/<pkg>/<hash>/{fingerprint,out,run}`).
- **`incremental/` & `.rcgu.o` Compaction**: Per-target `incremental/<crate>-<svh>` generation capping, non-blocking OS lock probing for residual `s-*.lock` files, superseded `s-*` session pruning, and orphaned `.rcgu.o` sweeping.
- **Zero-Overhead `rustc-wrapper` Auto-Reaper**: Background detached worker with `O(1)` `.reap/trash` lock-minimal eviction, Unix jobserver FD isolation, Windows handle-inheritance isolation, and `CARGO_REAP_CHAIN_WRAPPER` support (e.g. `sccache`).
- **`cargo reap doctor` Diagnostics**: Automated detection of macOS unpacked `.rcgu.o` DWARF scatter, compile-time volatile timestamp/git-hash `env!`/`option_env!` cache-busters, and multi-fingerprint slot thrashing.
- **Inline Traced Mode & Recursive Discovery**: `cargo reap <build|check|test|clippy>` JSON artifact streaming, `[workspace] exclude` sub-workspace discovery, and nested `.rustc_info.json` `CARGO_TARGET_DIR` matrix support.
- **Multi-Language Documentation**: Complete documentation in English (`README.md`), Simplified Chinese (`README.zh-CN.md`), and Japanese (`README.ja.md`).
