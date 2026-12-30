use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::Deserialize;

use crate::scan::{
    discover_profile_dirs, is_profile_dir_candidate, is_unit_hash, split_stem_and_unit_hash,
};

#[derive(Debug, Default)]
pub struct CargoTraceOutcome {
    pub exit_code: i32,
    pub any_recompiled: bool,
    pub live_hashes_by_profile: HashMap<PathBuf, HashSet<String>>,
}

#[derive(Deserialize)]
struct CargoJsonLine {
    reason: Option<String>,
    #[serde(default)]
    fresh: Option<bool>,
    #[serde(default)]
    filenames: Vec<String>,
    #[serde(default)]
    out_dir: Option<String>,
    #[serde(default)]
    message: Option<CargoRenderedMessage>,
}

#[derive(Deserialize)]
struct CargoRenderedMessage {
    rendered: Option<String>,
}

fn supports_message_format_injection(cargo_args: &[String]) -> bool {
    let Some(sub) = cargo_args.iter().find(|a| !a.starts_with('-')) else {
        return false;
    };
    if !matches!(
        sub.as_str(),
        "build" | "b" | "check" | "c" | "test" | "t" | "clippy" | "bench" | "run" | "r"
    ) {
        return false;
    }
    !cargo_args
        .iter()
        .take_while(|a| a.as_str() != "--")
        .any(|a| a == "--message-format" || a.starts_with("--message-format="))
}

fn infer_profile_dir_from_artifact_path(p: &Path) -> Option<PathBuf> {
    let mut cur = p.parent();
    while let Some(dir) = cur {
        let name = dir.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if matches!(name, "deps" | "build" | "examples" | ".fingerprint") {
            return dir.parent().map(Path::to_path_buf);
        }
        cur = dir.parent();
    }
    // Top-level linked artifact directly inside `<profile>/<bin>` (common in Cargo 1.100+ `[[bin]]`).
    if let Some(parent) = p.parent() {
        let name = parent.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if is_profile_dir_candidate(parent, name) {
            return Some(parent.to_path_buf());
        }
    }
    None
}

fn record_hashes_from_artifact_path(
    p: &Path,
    live_hashes_by_profile: &mut HashMap<PathBuf, HashSet<String>>,
) {
    let Some(prof_dir) = infer_profile_dir_from_artifact_path(p) else {
        return;
    };
    let set = live_hashes_by_profile.entry(prof_dir).or_default();
    for comp in p.components() {
        let raw = comp.as_os_str().to_string_lossy();
        // Cargo 1.100+ on Windows sometimes emits `build\pkg/16hex\out` (mixed `/` inside `\`).
        for seg in raw.split('/') {
            if is_unit_hash(seg) {
                set.insert(seg.to_owned());
            } else if let Some((_, h)) = split_stem_and_unit_hash(seg) {
                set.insert(h.to_owned());
            }
        }
    }
}

pub fn run_traced_cargo(cargo_args: &[String], cwd: &Path) -> Result<CargoTraceOutcome, String> {
    let inject_json = supports_message_format_injection(cargo_args);
    let mut cmd = Command::new("cargo");
    cmd.current_dir(cwd);

    if inject_json {
        let split_pos = cargo_args
            .iter()
            .position(|a| a == "--")
            .unwrap_or(cargo_args.len());
        cmd.args(&cargo_args[..split_pos]);
        cmd.arg("--message-format=json-diagnostic-rendered-ansi");
        cmd.args(&cargo_args[split_pos..]);
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::inherit());
    } else {
        cmd.args(cargo_args);
        let status = cmd
            .status()
            .map_err(|e| format!("failed to run cargo: {e}"))?;
        return Ok(CargoTraceOutcome {
            exit_code: status.code().unwrap_or(1),
            any_recompiled: true,
            live_hashes_by_profile: HashMap::new(),
        });
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn cargo: {e}"))?;
    let stdout = child.stdout.take().ok_or("missing cargo stdout pipe")?;
    let reader = BufReader::new(stdout);

    let mut outcome = CargoTraceOutcome::default();
    let mut build_finished = false;

    for line_res in reader.lines() {
        let line = line_res.map_err(|e| format!("error reading cargo output: {e}"))?;
        if !build_finished && line.starts_with('{') {
            if let Ok(parsed) = serde_json::from_str::<CargoJsonLine>(&line) {
                match parsed.reason.as_deref() {
                    Some("compiler-artifact") => {
                        if parsed.fresh == Some(false) {
                            outcome.any_recompiled = true;
                        }
                        for fn_str in &parsed.filenames {
                            record_hashes_from_artifact_path(
                                Path::new(fn_str),
                                &mut outcome.live_hashes_by_profile,
                            );
                        }
                        continue;
                    }
                    Some("build-script-executed") => {
                        if let Some(ref od) = parsed.out_dir {
                            record_hashes_from_artifact_path(
                                Path::new(od),
                                &mut outcome.live_hashes_by_profile,
                            );
                        }
                        continue;
                    }
                    Some("compiler-message") => {
                        if let Some(rendered) = parsed.message.and_then(|m| m.rendered) {
                            let _ = io::stderr().write_all(rendered.as_bytes());
                        }
                        continue;
                    }
                    Some("build-finished") => {
                        build_finished = true;
                        continue;
                    }
                    Some(_) => continue,
                    None => {}
                }
            }
        }
        println!("{line}");
    }

    let status = child
        .wait()
        .map_err(|e| format!("failed waiting for cargo: {e}"))?;
    outcome.exit_code = status.code().unwrap_or(1);
    Ok(outcome)
}

/// Traces existing warm profiles in `target_dir` using `cargo check`.
pub fn trace_existing_profiles(
    manifest_path: Option<&Path>,
    workspace_root: &Path,
    target_dir: &Path,
    profile_filter: Option<&str>,
) -> Result<HashMap<PathBuf, HashSet<String>>, String> {
    let profiles = discover_profile_dirs(target_dir, profile_filter);
    let mut combined: HashMap<PathBuf, HashSet<String>> = HashMap::new();
    for prof in profiles {
        let mut args = vec!["check".to_owned(), "--workspace".to_owned()];
        if let Some(mp) = manifest_path {
            args.push("--manifest-path".to_owned());
            args.push(mp.display().to_string());
        }
        if prof.profile_name == "release" {
            args.push("--release".to_owned());
        } else if prof.profile_name == "debug" {
            args.push("--all-targets".to_owned());
        } else {
            args.push("--profile".to_owned());
            args.push(prof.profile_name.clone());
        }
        if let Some(ref triple) = prof.triple {
            args.push("--target".to_owned());
            args.push(triple.clone());
        }
        let res = run_traced_cargo(&args, workspace_root)?;
        if res.exit_code == 0 {
            for (k, v) in res.live_hashes_by_profile {
                combined.entry(k).or_default().extend(v);
            }
        }
    }
    Ok(combined)
}
