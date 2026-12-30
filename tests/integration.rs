use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(label: &str) -> Self {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "cargo-reap-it-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn cargo_reap_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_cargo-reap"))
}

fn create_two_crate_workspace(root: &Path) {
    fs::create_dir_all(root.join("core_lib/src")).unwrap();
    fs::create_dir_all(root.join("app_bin/src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"core_lib\", \"app_bin\"]\n",
    )
    .unwrap();
    fs::write(
        root.join("core_lib/Cargo.toml"),
        "[package]\nname = \"core_lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        root.join("core_lib/src/lib.rs"),
        "pub fn compute(x: i32) -> i32 { x + 1 }\n",
    )
    .unwrap();
    fs::write(
        root.join("app_bin/Cargo.toml"),
        "[package]\nname = \"app_bin\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ncore_lib = { path = \"../core_lib\" }\n",
    )
    .unwrap();
    fs::write(
        root.join("app_bin/src/main.rs"),
        "fn main() { println!(\"{}\", core_lib::compute(41)); }\n",
    )
    .unwrap();
}

fn count_fingerprint_dirs(profile_dir: &Path) -> usize {
    let classic = fs::read_dir(profile_dir.join(".fingerprint"))
        .map(|rd| rd.flatten().filter(|e| e.path().is_dir()).count())
        .unwrap_or(0);
    let nested = fs::read_dir(profile_dir.join("build"))
        .map(|pkg_rd| {
            pkg_rd
                .flatten()
                .filter(|e| e.path().is_dir())
                .map(|pkg| {
                    fs::read_dir(pkg.path())
                        .map(|h_rd| {
                            h_rd.flatten()
                                .filter(|h| h.path().join("fingerprint").is_dir())
                                .count()
                        })
                        .unwrap_or(0)
                })
                .sum::<usize>()
        })
        .unwrap_or(0);
    classic + nested
}

fn assert_build_is_100_percent_fresh(root: &Path, rustflags: Option<&str>) {
    let mut cmd = Command::new("cargo");
    cmd.current_dir(root)
        .args(["build", "--message-format=json"]);
    if let Some(rf) = rustflags {
        cmd.env("RUSTFLAGS", rf);
    } else {
        cmd.env_remove("RUSTFLAGS");
    }
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "cargo build failed");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut saw_artifact = false;
    for line in stdout.lines() {
        let v: serde_json::Value = serde_json::from_str(line).unwrap();
        if v.get("reason").and_then(|r| r.as_str()) == Some("compiler-artifact") {
            saw_artifact = true;
            assert_eq!(
                v.get("fresh").and_then(|f| f.as_bool()),
                Some(true),
                "expected 100% warm cache hit without recompilation, got non-fresh unit: {line}"
            );
        }
    }
    assert!(
        saw_artifact,
        "expected at least one compiler-artifact message"
    );
}

#[test]
fn reaps_superseded_unit_hashes_and_incremental_sessions_keeping_latest_build_warm() {
    let tmp = TempDirGuard::new("dag-reap");
    create_two_crate_workspace(tmp.path());

    for flag in ["--cfg rev1", "--cfg rev2", "--cfg rev3"] {
        thread::sleep(Duration::from_millis(1100));
        let st = Command::new("cargo")
            .current_dir(tmp.path())
            .env("RUSTFLAGS", flag)
            .arg("build")
            .status()
            .unwrap();
        assert!(st.success());
    }
    // Mutate source under rev3 to generate multiple `s-*` incremental session directories
    thread::sleep(Duration::from_millis(1100));
    fs::write(
        tmp.path().join("core_lib/src/lib.rs"),
        "pub fn compute(x: i32) -> i32 { x + 2 }\n",
    )
    .unwrap();
    let st = Command::new("cargo")
        .current_dir(tmp.path())
        .env("RUSTFLAGS", "--cfg rev3")
        .arg("build")
        .status()
        .unwrap();
    assert!(st.success());

    let debug_dir = tmp.path().join("target/debug");
    let before_fp = count_fingerprint_dirs(&debug_dir);
    assert!(
        before_fp >= 6,
        "expected >=6 fingerprint dirs before reap, got {before_fp}"
    );

    let out = Command::new(cargo_reap_bin())
        .current_dir(tmp.path())
        .args(["reap", "--keep", "1", "--keep-incremental", "1", "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let reports: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let reclaimed = reports[0]["total_bytes_reclaimed"].as_u64().unwrap();
    assert!(reclaimed > 0, "expected positive bytes reclaimed");

    let after_fp = count_fingerprint_dirs(&debug_dir);
    assert_eq!(
        after_fp, 2,
        "expected exactly 2 live units (core_lib + app_bin), got {after_fp}"
    );

    // Crucial invariant: the kept latest generation (`--cfg rev3`) MUST stay 100% warm (`fresh: true`)!
    assert_build_is_100_percent_fresh(tmp.path(), Some("--cfg rev3"));
}

#[test]
fn rustc_wrapper_auto_reaps_in_background_after_build() {
    let tmp = TempDirGuard::new("wrapper");
    create_two_crate_workspace(tmp.path());

    for (idx, flag) in ["--cfg w1", "--cfg w2", "--cfg w3"].iter().enumerate() {
        if idx > 0 {
            thread::sleep(Duration::from_millis(1100));
        }
        let st = Command::new("cargo")
            .current_dir(tmp.path())
            .env("RUSTC_WRAPPER", cargo_reap_bin())
            .env("CARGO_REAP_INTERVAL_SECS", "0")
            .env("CARGO_REAP_GRACE_SECS", "0")
            .env("RUSTFLAGS", flag)
            .arg("build")
            .status()
            .unwrap();
        assert!(st.success());
    }

    // Wait briefly for the detached background reaper to acquire `.cargo-lock` and prune w1 (debug default keep=2 -> keeps w3 & w2, reaps w1).
    let debug_dir = tmp.path().join("target/debug");
    assert!(
        count_fingerprint_dirs(&debug_dir) >= 4,
        "expected >=4 fingerprint dirs to have been created"
    );
    let mut fp_count = 0;
    for _ in 0..40 {
        fp_count = count_fingerprint_dirs(&debug_dir);
        if fp_count <= 4 {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    assert!(
        fp_count <= 4,
        "expected detached rustc-wrapper worker to prune w1 down to <=4 fp dirs, got {fp_count}"
    );
}

#[test]
fn doctor_flags_volatile_compile_time_env_and_exec_mode_sweeps() {
    let tmp = TempDirGuard::new("doctor-exec");
    create_two_crate_workspace(tmp.path());
    fs::write(
        tmp.path().join("core_lib/src/lib.rs"),
        "pub fn stamp() -> &'static str { option_env!(\"APP_BUILD_TIME\").unwrap_or(\"dev\") }\npub fn compute(x: i32) -> i32 { x + 1 }\n",
    )
    .unwrap();

    let st1 = Command::new("cargo")
        .current_dir(tmp.path())
        .env("RUSTFLAGS", "--cfg old_exec")
        .arg("build")
        .status()
        .unwrap();
    assert!(st1.success());

    thread::sleep(Duration::from_millis(1100));
    let st2 = Command::new(cargo_reap_bin())
        .current_dir(tmp.path())
        .env_remove("RUSTFLAGS")
        .args(["reap", "build"])
        .status()
        .unwrap();
    assert!(st2.success());
    assert_eq!(count_fingerprint_dirs(&tmp.path().join("target/debug")), 2);
    assert_build_is_100_percent_fresh(tmp.path(), None);

    let doc_out = Command::new(cargo_reap_bin())
        .current_dir(tmp.path())
        .args(["reap", "doctor", "--json"])
        .output()
        .unwrap();
    assert!(doc_out.status.success());
    let doc: serde_json::Value = serde_json::from_slice(&doc_out.stdout).unwrap();
    let findings = doc["findings"].as_array().unwrap();
    let volatile = findings
        .iter()
        .find(|f| f["check"].as_str() == Some("volatile-compile-env"))
        .unwrap();
    assert_eq!(volatile["status"].as_str(), Some("warn"));
    assert!(
        volatile["summary"]
            .as_str()
            .unwrap()
            .contains("APP_BUILD_TIME")
    );
}
