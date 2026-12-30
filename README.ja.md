# cargo-reap

[English](README.md) | [简体中文](README.zh-CN.md) | **日本語**

オーバーヘッドゼロの Cargo `target/` ガベージコレクタ、`rustc-wrapper` バックグラウンド自動クリーナー、およびフィンガープリント膨張診断ツール（`doctor`）。

Cargo は `target/` 内の古くなったビルド成果物を自動的に削除しません。依存関係の更新、Feature フラグや `RUSTFLAGS` の切り替え、ブランチ移動、クロスコンパイルを繰り返すたびに、`deps/`、`build/`、`.fingerprint/`、`incremental/` に新しいハッシュ付きファイルが蓄積され、アクティブなワークスペースでは容易に **15〜300+ GiB** まで肥大化し、SSD の書き込み寿命（TBW）や CI キャッシュ上限を圧迫します。

`cargo-reap` は最新のビルドキャッシュを **100% ウォーム（`fresh: true`、再コンパイルゼロ）** に保ったまま、`target/` の **40%〜80%** を数百ミリ秒で安全に回収します。

## 既存ツールとの比較

| 機能 | `cargo clean` | `cargo-sweep` | `cargo-gc` | **`cargo-reap`** |
| :--- | :---: | :---: | :---: | :---: |
| 最新ビルドを 100% ウォーム維持（`fresh: true`） | 不可（全再ビルド） | 一部（`mtime` 依存で誤削除あり） | 対応 | **対応（`.fingerprint` `u64` DAG 到達可能性解析）** |
| `incremental/` 世代制限と古い `s-*` セッション削除 | 全削除 | 非対応 | 非対応 | **対応（ターゲット単位の世代管理 + 最新 `s-*` 1件維持）** |
| macOS の未パック `.rcgu.o` デバッグオブジェクト掃除 | 全削除 | 一部 | 一部 | **対応** |
| Cargo `1.100+` 新 `build/<pkg>/<hash>` レイアウト対応 | 対応 | 非対応 | 非対応 | **両対応（`<= 1.99` 旧レイアウト & `1.100+` 新レイアウト）** |
| コマンド不要の自動背景回収（`rustc-wrapper`） | なし | なし | なし（`cargo gc <cmd>`） | **対応（`fresh` 時 `0.00 ms`、`sccache` 連結対応）** |
| `#![no_std]` `-Z build-std`・ネスト `CARGO_TARGET_DIR` | 全削除 | 一部 | 非対応 | **対応** |
| `doctor` 肥大化原因の診断 | なし | なし | なし | **対応（`.rcgu.o`、変動環境変数 `option_env!`、スラッシング検知）** |
| バイナリサイズ / ビルド時間 | 組込 | ~4 MiB / 50+ crates | ~2 MiB | **~700 KiB / 依存 4 個（約 5 秒でビルド完了）** |

## 仕組み

```mermaid
flowchart LR
    A["ワークスペース Cargo.toml + 全 Profile"] --> B["スロット分類 (lib / bin / test, check vs codegen)"]
    B --> C["各スロット最新 N 世代を保持 (debug=2, release=1)"]
    C --> D[".fingerprint/*.json の u64 エッジを横断 BFS"]
    D --> E[".cargo-lock 取得 -> O(1) rename で .reap/trash へ退避"]
    E --> F["即座にロック解放 -> 非同期で物理削除"]
```

1. **`.fingerprint` チェックサム DAG による厳密な到達可能性判定（誤削除ゼロ）**：
   不安定なファイルのタイムスタンプ（`noatime` 環境で破綻）や Cargo 内部ハッシュ式の逆算ではなく、Cargo 自身が保存する 16 桁 hex マーカーと `.json` 内の `"deps"` `u64` ポインタを辿ります。複数バージョンの同名クレート共存（`syn 1` + `syn 2`）、ホスト側 `proc-macro`、`build.rs` 出力、`-Z build-std` 標準ライブラリも 100% 保護されます。
2. **`check`（`rust-analyzer`）と `build` / `test` のスロット分離**：
   `(パッケージ名, ロール, コード生成有無)` ごとにスロットを分離しているため、`--keep 1` 指定時でも `rust-analyzer` や `cargo check`（`.rmeta` のみ）が `cargo build` や `cargo test` のバイナリキャッシュを追い出すことはありません。
3. **`incremental/` と残留 0 バイト `.lock` ファイルの適切な処理**：
   非ブロッキング OS ファイルロック検査（Unix `flock` / Windows `LockFileEx`）により、`rustc` 終了後に残る空の `s-*.lock` に惑わされず、古い `incremental/<crate>-<svh>` 世代と不要な `s-*` セッションスナップショットを確実に整理します。

## ベンチマーク（macOS / Linux / Windows）

すべてのベンチマークにおいて、実際のコミット履歴リプレイや Feature 切り替えを実行後に `cargo-reap` を走らせ、直後の **`cargo <cmd> --message-format=json` が全ユニット `100% fresh: true`（誤削除による再コンパイル 0 件）** であることを検証しています。

| プロジェクトと負荷内容 | macOS `arm64` (APFS, Cargo 1.96) | Linux `x86_64` (WSL2 ext4, Cargo 1.98) | Windows 10 `x86_64` (NTFS, Cargo 1.100 MSVC) | 回収後のキャッシュ検証 |
| :--- | :--- | :--- | :--- | :--- |
| **`BurntSushi/ripgrep`**（9 ステップ履歴 + `pcre2` C FFI + `release`） | `1.72 GiB -> 566.2 MiB`（**-67.8%** / `361 ms`） | `2.52 GiB -> 941.8 MiB`（**-63.4%** / `241 ms`） | `1.90 GiB -> 753.0 MiB`（**-61.4%** / `572 ms`） | **100% `fresh`**（`0.04–0.18s`） |
| **`tokio-rs/tokio`**（Workspace + `tokio-macros` + Feature 切替 + 統合テスト） | `1.09 GiB -> 710.9 MiB`（**-36.4%** / `90 ms`） | `1.33 GiB -> 910.3 MiB`（**-33.0%** / `50 ms`） | `1.40 GiB -> 925.9 MiB`（**-35.5%** / `292 ms`） | **100% `fresh`**（`0.06–0.19s`） |
| **`sharkdp/fd`**（コミット履歴 + `completions` `build.rs` + Linux C `jemalloc`） | `373.7 MiB -> 173.3 MiB`（**-53.6%** / `111 ms`） | `817.0 MiB -> 402.3 MiB`（**-50.8%** / `86 ms`） | `477.6 MiB -> 255.9 MiB`（**-46.4%** / `244 ms`） | **100% `fresh`**（`0.04–0.17s`） |
| **`sharkdp/bat`**（262–285 ユニット + C `onig_sys` + 構文圧縮 `build.rs`） | `2.11 GiB -> 957.9 MiB`（**-55.6%** / `491 ms`） | `2.96 GiB -> 1.34 GiB`（**-54.7%** / `274 ms`） | `3.55 GiB -> 1.70 GiB`（**-52.3%** / `1.33s`） | **100% `fresh`**（`0.15–0.25s`） |
| **`nushell/nushell`**（46 クレート・**714 ユニット**、`RUSTFLAGS` 切替） | `16.77 GiB -> 8.08 GiB`（**-51.8% / -8.69 GiB** / `2.14s`） | — | — | **100% `fresh`**（`714/714` `check` `0.53s`） |

## インストールと使い方

```bash
# crates.io からインストール（約 5 秒でビルド完了）
cargo install cargo-reap

# または cargo-binstall でビルド済みバイナリを取得
cargo binstall cargo-reap
```

### 1. 診断と手動クリーンアップ

```bash
# target/ 肥大化の原因を診断
cargo reap doctor

# 回収可能サイズをプレビュー（単一ワークスペース / ディレクトリ再帰スキャン）
cargo reap --dry-run
cargo reap --dry-run --recursive ~/code

# 不要な成果物を回収（デフォルト: debug 2世代・release 1世代を保持）
cargo reap

# 最大限の圧縮（最新 1 世代のみ保持）
cargo reap --keep 1 --keep-incremental 1
```

### 2. 自動バックグラウンド回収（`~/.cargo/config.toml`）

`~/.cargo/config.toml` に以下を追加すると（`cargo reap hook print` で出力可能）、実際のコンパイルが発生した後にバックグラウンドで自動整理されます（`sccache` との連結にも対応）：

```toml
[build]
rustc-wrapper = "cargo-reap"

# sccache を併用する場合:
# [env]
# CARGO_REAP_CHAIN_WRAPPER = "sccache"
```

### 3. GitHub Actions CI キャッシュのスリム化

```yaml
- name: Compact target/ before saving CI cache
  run: |
    cargo binstall -y cargo-reap || cargo install cargo-reap
    cargo reap --keep 1 --keep-incremental 1
```

## ライセンス

[Apache License, Version 2.0](LICENSE-APACHE) または [MIT License](LICENSE-MIT) のデュアルライセンスです。
