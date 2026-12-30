# cargo-reap

[English](README.md) | **简体中文** | [日本語](README.ja.md)

零热编译开销的 Cargo `target/` 编译缓存垃圾回收器、`rustc-wrapper` 无感后台自动清理插件与指纹震荡体检工具（`doctor`）。

Cargo 从不主动删除 `target/` 中被新编译取代的旧哈希产物。每次升级依赖、切换 `--features`、调整 `RUSTFLAGS`、切换分支或交叉编译，都会往 `deps/`、`build/`、`.fingerprint/` 和 `incremental/` 里不断追加新文件——活跃项目动辄膨胀到 **15–300+ GiB**，不仅挤爆硬盘与 CI 缓存上限，还会持续消耗 SSD 写入寿命。

`cargo-reap` 能在几百毫秒内安全回收 `target/` 中 **40%–80%** 的过期产物，同时保证当前最新编译缓存 **100% 热命中（`fresh: true`，零误删重编）**。

## 同类方案横向对比

| 能力维度 | `cargo clean` | `cargo-sweep` | `cargo-gc` | **`cargo-reap`** |
| :--- | :---: | :---: | :---: | :---: |
| 保留最新构建 100% 热命中（`fresh: true`） | 否（全量冷重编） | 部分（按文件时间盲猜易误删） | 是 | **是（精确解析 `.fingerprint` `u64` 依赖图）** |
| 清理占半壁江山的 `incremental/` 与 `s-*` 会话 | 全删 | 不支持 | 不支持 | **支持（按目标限代 + 仅留最新 1 个 `s-*` 快照）** |
| 清理 macOS 散落的 `.rcgu.o` DWARF 对象文件 | 全删 | 部分 | 部分 | **支持** |
| 兼容 Cargo `1.100+` 全新 `build/<pkg>/<hash>` 布局 | 支持 | 失效 | 失效 | **原生双代兼容（`<= 1.99` 经典布局 & `1.100+`）** |
| 零命令无感后台自动清理（`rustc-wrapper`） | 无 | 无 | 无（需敲 `cargo gc <cmd>`） | **支持（热命中 `0.00 ms` 开销，可串联 `sccache`）** |
| 支持 `#![no_std]` `-Z build-std` 与嵌套 `CARGO_TARGET_DIR` | 全删 | 部分 | 不支持 | **原生支持** |
| `doctor` 膨胀病因诊断 | 无 | 无 | 无 | **支持（检测 `.rcgu.o`、易变 `option_env!`、指纹震荡）** |
| 二进制体积与冷编译安装耗时 | 内置 | ~4 MiB / 50+ 依赖 | ~2 MiB | **~700 KiB / 仅 4 个基础依赖（~5 秒编完）** |

## 工作原理

```mermaid
flowchart LR
    A["工作区 Cargo.toml + 全部 Profile"] --> B["按槽位分组 (lib / bin / test, check vs 代码生成)"]
    B --> C["每个槽位保留最新 N 代根节点 (debug=2, release=1)"]
    C --> D["沿 .fingerprint/*.json 的 u64 指纹边做跨 Profile BFS"]
    D --> E["获取 .cargo-lock -> O(1) rename 移入 .reap/trash"]
    E --> F["立即释放 Cargo 锁 -> 后台异步物理删除"]
```

1. **离线 `.fingerprint` `u64` 校验和依赖图可达性（零误删）**：
   不依赖不可靠的文件 `mtime`/`atime`（在 `noatime` 文件系统下极易误杀未改动的底层依赖），也不手工逆向拼凑 Cargo 内部随版本变化的 `SipHash` 公式，而是直接读取 Cargo 自己落盘的 16 位十六进制指纹文件与 `.json` 中的 `"deps"` `u64` 指针做跨 Profile 传递闭包。同名多版本依赖共存（如 `syn 1` + `syn 2`）、宿主 `proc-macro`、`build.rs` 输出及 `-Z build-std` 标准库缓存均 100% 精准保留。
2. **槽位严格隔离（`rust-analyzer` / `cargo check` 绝不误杀 `cargo build` / `cargo test`）**：
   编译单元按 `(包名, 目标角色, 是否含代码生成产物)` 独立分槽。仅产出 `.rmeta` 的 `cargo check` / `rust-analyzer` 与产出二进制/`.rlib` 的 `cargo build` / `cargo test` 各自独立保留代数——即便使用最激进的 `--keep 1`，保存文件触发 IDE 检查也绝不会顶掉你刚编好的二进制缓存。
3. **彻底治理 `incremental/` 与残留空 `.lock` 文件**：
   每当编译参数或元数据变化，`rustc` 都会新建 `incremental/<crate>-<svh>` 目录且永不清理旧 `<svh>`。`cargo-reap` 从活跃单元精确提取目标 stem，限制每个目标的 `<svh>` 代数，使用非阻塞系统文件锁探测（Unix `flock` / Windows `LockFileEx`）跳过残留的 `0` 字节 `s-*.lock` 空锁文件，并将活跃增量目录内的历史 `s-*` 会话裁剪为仅保留最新 1 个。
4. **`O(1)` 瞬时锁持有窗口**：
   清理前按确定性顺序获取 `.reap/worker.lock` 与 Cargo 原生 `.cargo-lock`、`.cargo-build-lock`、`.cargo-artifact-lock`，在锁内仅执行同盘 `O(1)` `rename` 移入 `.reap/trash` 便立即释放 Cargo 锁，随后再异步删除磁盘文件，绝不阻塞下一次编译。

## 三大平台实测基准（macOS / Linux / Windows）

以下每项测试均回放真实的多提交演进、Feature 切换与多 Profile 混合构建负载，执行清理后立即运行 **`cargo <cmd> --message-format=json` 断言 `100% fresh: true`（零误删重编）**。

### 1. 跨平台开源项目瘦身实测（`--keep 1 --keep-incremental 1`）

| 开源项目与压测负载 | macOS `arm64` (APFS, Cargo 1.96) | Linux `x86_64` (WSL2 ext4, Cargo 1.98) | Windows 10 `x86_64` (NTFS, Cargo 1.100 MSVC) | 清理后热编译命中校验 |
| :--- | :--- | :--- | :--- | :--- |
| **`BurntSushi/ripgrep`**（9 轮历史提交回放 + `pcre2` C 库 + `check`/`test`/`release`） | `1.72 GiB -> 566.2 MiB`（**-67.8%**，`361 ms`，`.rcgu.o` `5,052 -> 1,413`） | `2.52 GiB -> 941.8 MiB`（**-63.4%**，`241 ms`） | `1.90 GiB -> 753.0 MiB`（**-61.4%**，`572 ms`） | **100% `fresh`**（`50–52` Debug + `50–52` Release 单元，`0.04–0.18s`） |
| **`tokio-rs/tokio`**（多包工作区 + `tokio-macros` + 3 组 Feature + `clippy` + `sync_mpsc` 集成测试） | `1.09 GiB -> 710.9 MiB`（**-36.4%**，`90 ms`） | `1.33 GiB -> 910.3 MiB`（**-33.0%**，`50 ms`） | `1.40 GiB -> 925.9 MiB`（**-35.5%**，`292 ms`） | **100% `fresh`**（`35–36` 工作区 + `78–86` 测试单元，`0.06–0.19s`） |
| **`sharkdp/fd`**（历史提交回放 + `completions` `build.rs` + Linux C `jemalloc`） | `373.7 MiB -> 173.3 MiB`（**-53.6%**，`111 ms`） | `817.0 MiB -> 402.3 MiB`（**-50.8%**，`86 ms`） | `477.6 MiB -> 255.9 MiB`（**-46.4%**，`244 ms`） | **100% `fresh`**（`69–71` 单元含 `jemalloc`，`0.04–0.17s`） |
| **`sharkdp/bat`**（262–285 单元 + C 库 `onig_sys` + 语法包压缩 `build.rs`） | `2.11 GiB -> 957.9 MiB`（**-55.6%**，`491 ms`） | `2.96 GiB -> 1.34 GiB`（**-54.7%**，`274 ms`） | `3.55 GiB -> 1.70 GiB`（**-52.3%**，`1.33s`） | **100% `fresh`**（`262–285` 单元含 C 库 `onig_sys`，`0.15–0.25s`） |
| **`nushell/nushell`**（46 个工作区子包、**714 个编译单元**，macOS 仅 2 次 `RUSTFLAGS` 切换） | `16.77 GiB -> 8.08 GiB`（**-51.8% / 立减 8.69 GiB**，`2.14s`） | — | — | **100% `fresh`**（`714/714` `check` `0.53s`，`697/697` `build` `0.33s`） |

### 2. 全程常驻 `RUSTC_WRAPPER=cargo-reap` 开销对照（`ripgrep` 连续 9 轮构建，默认 `debug` 留 2 代 / `release` 留 1 代）

| 测试平台 | 裸 Cargo 9 轮总耗时 / 最终 `target/` | 常驻 `RUSTC_WRAPPER=cargo-reap` 总耗时 / 最终 `target/` | 全自动节省空间 |
| :--- | :--- | :--- | :--- |
| **macOS `arm64` (Cargo 1.96)** | `42.9s` / `1.72 GiB` | `43.9s` / **`887.0 MiB`** | **-49.5%**（`0.05s` `100% fresh`） |
| **Linux `x86_64` (Cargo 1.98)** | `42.6s` / `2.52 GiB` | `42.9s`（9 轮总计仅 `+0.3s`） / **`1.32 GiB`** | **-47.6%**（`0.13s` `100% fresh`） |
| **Windows 10 `x86_64` (Cargo 1.100)** | `49.0s` / `1.90 GiB` | `50.6s` / **`1.13 GiB`** | **-40.8%**（`0.17s` `100% fresh`） |

### 3. `cargo reap doctor` 真实诊断示例（以 macOS 上的 `nushell/nushell` 为例）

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

## 安装方式

```bash
# 从 crates.io 源码编译安装（仅 4 个轻量依赖，约 5 秒完成）
cargo install cargo-reap

# 或通过 cargo-binstall 一秒拉取预编译二进制
cargo binstall cargo-reap

# 或从本地仓库安装
cargo install --path .
```

## 快速上手

### 1. 体检与清理存量 `target/` 膨胀

```bash
# 深度体检 target/ 持续膨胀的根因并预览可回收体积
cargo reap doctor

# 只读预览当前工作区（或递归扫描整个代码目录下所有 Rust 仓库）的可回收空间
cargo reap --dry-run
cargo reap --dry-run --recursive ~/code

# 立即清理过期产物（默认 debug 保留最近 2 代热缓存，release 保留最近 1 代）
cargo reap

# 极致瘦身模式：所有槽位严格仅保留当前最新 1 代热缓存
cargo reap --keep 1 --keep-incremental 1
```

### 2. 开启“配一次就忘”的全局后台自动清理（`rustc-wrapper`）

在 `~/.cargo/config.toml` 中加入两行配置（可运行 `cargo reap hook print` 打印模板，或 `cargo reap hook status` 检查生效状态）：

```toml
[build]
rustc-wrapper = "cargo-reap"
```

- **热缓存构建零开销**：当所有编译单元均为 `fresh` 时，Cargo 根本不会调用 `rustc-wrapper`，开销严格为 **`0.00 ms`**。
- **与 `sccache` 串联共存**：如果你已经在使用 `sccache`，只需通过 `[env]` 串联即可，无需二选一：

```toml
[build]
rustc-wrapper = "cargo-reap"

[env]
CARGO_REAP_CHAIN_WRAPPER = "sccache"
```

### 3. 内联命令追踪模式（`cargo reap <cargo-cmd>`）

```bash
cargo reap build --release
cargo reap test --workspace
cargo reap clippy --all-targets
```

### 4. GitHub Actions CI 缓存瘦身

Rust 项目的 `actions/cache` 经常因为 `target/` 突破 GitHub 10 GB 上限而被频繁驱逐失效。在保存缓存前加一步 `cargo reap --keep 1 --keep-incremental 1`，可将 CI 缓存体积直接压缩 **50%–65%** 且下次 CI 依然 100% 命中：

```yaml
- name: Build & Test
  run: cargo test --workspace

- name: 保存 CI 缓存前瘦身 target/
  run: |
    cargo binstall -y cargo-reap || cargo install cargo-reap
    cargo reap --keep 1 --keep-incremental 1
```

## 命令行参数与环境变量速查

### CLI 参数

| 参数 / 子命令 | 说明 |
| :--- | :--- |
| `cargo reap [PATH]` | 清理当前或指定工作区的过期编译产物 |
| `cargo reap --dry-run` (`-n`) | 只读预览各 Profile 可回收字节数，不修改任何文件 |
| `cargo reap --recursive <DIR>` (`-r`) | 递归发现并清理 `<DIR>` 下所有 Cargo 工作区（含 `[workspace] exclude` 独立子包与嵌套矩阵目录） |
| `--keep <N>` | 每个 `(包名, 角色, 代码生成)` 槽位保留的活跃指纹代数（默认：`release` 为 `1`，`debug` 为 `2`） |
| `--keep-incremental <N>` | 每个活跃目标保留的 `incremental/<crate>-<svh>` 目录数（默认：`release` 为 `1`，`debug` 为 `3`，且内部仅留最新 1 个 `s-*` 会话） |
| `--max-age-days <DAYS>` | 淘汰超过 `<DAYS>` 天的次新历史代 `rank >= 1`（默认：`14`；最新一代 `rank 0` 永久保活） |
| `--grace-secs <SECS>` | 保护最近 `<SECS>` 秒内刚触碰过的编译单元（默认：CLI 为 `0`，后台工人为 `90`） |
| `--profile <NAME>` | 仅清理指定 Profile（如 `debug`、`release`、`aarch64-linux-android/release`） |
| `--trace` | 先运行 `cargo check` JSON 追踪精确交集活跃哈希 |
| `--json` / `--verbose` (`-v`) | 输出结构化 JSON 报告，或逐行打印所有清理路径 |
| `cargo reap doctor` | 诊断 `target/` 膨胀根因（未打包 `.rcgu.o`、易变编译期环境变量、多指纹震荡） |
| `cargo reap hook [status\|print]` | 查看或打印 `~/.cargo/config.toml` 的 `rustc-wrapper` 配置 |

### 环境变量（`rustc-wrapper` 模式）

| 变量名 | 默认值 | 说明 |
| :--- | :--- | :--- |
| `CARGO_REAP_CHAIN_WRAPPER` | *（未设置）* | 串联下游编译器包装器路径或命令名（例如 `sccache`） |
| `CARGO_REAP_INTERVAL_SECS` | `30` | 同一 Profile 两次后台回收派生的最小冷却间隔（秒） |
| `CARGO_REAP_GRACE_SECS` | `90` | 后台自动回收时保护新近产物的宽限时间窗口（秒） |
| `CARGO_REAP_DISABLE` | `0` | 设为 `1` 时临时跳过观察与后台清理（无需改动 `config.toml`） |

## 常见问题（FAQ）

**Q：IDE 里的 `rust-analyzer` 或运行 `cargo check` 会把我刚编好的 `cargo build` 缓存删掉吗？**
不会。`cargo-reap` 按 `(包名, 目标角色, 是否有代码生成产物)` 划分槽位。仅生成 `.rmeta` 元数据的 `cargo check` / `rust-analyzer` 与生成二进制/`.rlib` 的 `cargo build` / `cargo test` 分属不同槽位，即使在 `--keep 1` 下也绝不互相挤占。

**Q：为什么 `debug` 默认保留 2 代（`--keep 2`）而不是 1 代？**
日常本地调试时，开发者经常在两种开关状态间来回切换（例如开关某个 `--features` 或调试 `--cfg`）。默认保留 2 代能让你来回切换都秒命中缓存，同时又把无限膨胀彻底封顶；在 CI 或追求极致腾空间时传 `--keep 1 --keep-incremental 1` 即可。

**Q：如果另一个终端正在跑 `cargo build`，同时触发了 `cargo reap` 安全吗？**
完全安全。修改任何 Profile 前，`cargo-reap` 都会通过操作系统原生文件锁（Unix `flock` / Windows `LockFileEx`）等待并获取 Cargo 自身的 `.cargo-lock`、`.cargo-build-lock` 与 `.cargo-artifact-lock`，完成毫秒级 `O(1)` 目录重命名后立即释放锁。

**Q：支持最新的 Cargo `1.100+` 新目录结构吗？**
原生支持。Cargo `1.100` 将传统的 `.fingerprint/` + `deps/` 重构为了 `target/<profile>/build/<pkg>/<16hex>/{fingerprint,out,run}` 统一目录布局，`cargo-reap` 同时兼容 `<= 1.99` 经典布局与 `1.100+` 新布局。

## 参与贡献

欢迎提交 Issue、PR 或分享特殊的工程目录结构！详见 [CONTRIBUTING.md](CONTRIBUTING.md) 与 [CHANGELOG.md](CHANGELOG.md)。

## 开源许可

本项目采用 [Apache License, Version 2.0](LICENSE-APACHE) 或 [MIT License](LICENSE-MIT) 双重许可，你可任选其一。
