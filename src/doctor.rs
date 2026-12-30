use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::reap::{ReapConfig, WorkspaceReapReport, reap_target_dir};
use crate::scan::{
    WorkspaceInfo, count_rcgu_objects_in_profile, discover_profile_dirs,
    inspect_codegen_hashes_in_profile, path_size_bytes, read_recent_unit_touches,
    scan_fingerprint_units,
};

#[derive(Debug, Clone, Serialize)]
pub struct DoctorFinding {
    pub check: String,
    pub status: &'static str, // "ok" | "warn" | "info"
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remediation: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    pub workspace_root: String,
    pub target_dir: String,
    pub target_total_bytes: u64,
    pub reclaimable_bytes: u64,
    pub rcgu_object_count: usize,
    pub rcgu_object_bytes: u64,
    pub findings: Vec<DoctorFinding>,
    pub dry_run_preview: WorkspaceReapReport,
}

pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.2} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

pub fn run_doctor(ws: &WorkspaceInfo) -> Result<DoctorReport, String> {
    let target_total_bytes = path_size_bytes(&ws.target_dir);
    let preview = reap_target_dir(
        &ws.target_dir,
        &ws.member_names,
        &ReapConfig {
            dry_run: true,
            ..Default::default()
        },
        false,
    )?;

    let mut rcgu_count = 0usize;
    let mut rcgu_bytes = 0u64;
    let profiles = discover_profile_dirs(&ws.target_dir, None);
    for prof in &profiles {
        let (c, b) = count_rcgu_objects_in_profile(&prof.path);
        rcgu_count += c;
        rcgu_bytes = rcgu_bytes.saturating_add(b);
    }

    let mut findings = Vec::new();

    // Finding 1: Reclaimable artifacts overview
    if preview.total_bytes_reclaimed > 64 * 1024 * 1024 {
        findings.push(DoctorFinding {
            check: "reclaimable-artifacts".to_owned(),
            status: "warn",
            summary: format!(
                "{} of {} in target/ consists of superseded unit hashes, stale incremental sessions, or dead objects",
                format_bytes(preview.total_bytes_reclaimed),
                format_bytes(target_total_bytes)
            ),
            remediation: Some("Run `cargo reap` to reclaim immediately without invalidating active build caches.".to_owned()),
        });
    } else {
        findings.push(DoctorFinding {
            check: "reclaimable-artifacts".to_owned(),
            status: "ok",
            summary: format!(
                "target/ is compact ({}, reclaimable: {})",
                format_bytes(target_total_bytes),
                format_bytes(preview.total_bytes_reclaimed)
            ),
            remediation: None,
        });
    }

    // Finding 2: macOS unpacked `.rcgu.o` DWARF scatter
    let root_manifest_str =
        fs::read_to_string(ws.workspace_root.join("Cargo.toml")).unwrap_or_default();
    let has_packed_cfg = root_manifest_str.contains("split-debuginfo");
    if rcgu_count > 1000 || (cfg!(target_os = "macos") && !has_packed_cfg) {
        findings.push(DoctorFinding {
            check: "split-debuginfo".to_owned(),
            status: "warn",
            summary: format!(
                "Found {rcgu_count} unpacked `.rcgu.o` debug object files ({}); macOS defaults to `unpacked` DWARF which scatters tens of thousands of object files",
                format_bytes(rcgu_bytes)
            ),
            remediation: Some(
                "Add `split-debuginfo = \"packed\"` under `[profile.dev]` and `[profile.test]` in Cargo.toml.".to_owned(),
            ),
        });
    } else {
        findings.push(DoctorFinding {
            check: "split-debuginfo".to_owned(),
            status: "ok",
            summary: format!("No unpacked `.rcgu.o` explosion detected ({rcgu_count} files)"),
            remediation: None,
        });
    }

    // Finding 3: Volatile compile-time env vars in workspace source / build.rs
    let volatile_hits = scan_volatile_compile_env(&ws.workspace_root);
    if !volatile_hits.is_empty() {
        let preview_list = volatile_hits
            .iter()
            .take(4)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        findings.push(DoctorFinding {
            check: "volatile-compile-env".to_owned(),
            status: "warn",
            summary: format!(
                "Detected {} compile-time volatile env reference(s) ({preview_list}) that can bust Cargo fingerprints on every build",
                volatile_hits.len()
            ),
            remediation: Some(
                "Replace compile-time build timestamps/git hashes (`option_env!`/`rerun-if-env-changed`) with a post-link static binary stamp slot or confine them strictly to the top-level binary crate.".to_owned(),
            ),
        });
    } else {
        findings.push(DoctorFinding {
            check: "volatile-compile-env".to_owned(),
            status: "ok",
            summary: "No volatile timestamp/commit `env!`/`option_env!` cache-busters found in workspace crates".to_owned(),
            remediation: None,
        });
    }

    // Finding 4: Multi-fingerprint thrashing across workspace crates
    let thrashing = detect_fingerprint_thrashing(&profiles, &ws.member_names);
    if !thrashing.is_empty() {
        findings.push(DoctorFinding {
            check: "fingerprint-thrashing".to_owned(),
            status: "warn",
            summary: format!(
                "Workspace crate slots with >=4 coexisting unit hashes: {}",
                thrashing.join(", ")
            ),
            remediation: Some(
                "Unify `RUSTFLAGS` and platform env vars (such as `MACOSX_DEPLOYMENT_TARGET`) in `.cargo/config.toml` at repo root so terminal `cargo`, scripts, and IDE share one cache.".to_owned(),
            ),
        });
    } else {
        findings.push(DoctorFinding {
            check: "fingerprint-thrashing".to_owned(),
            status: "ok",
            summary: "No multi-fingerprint slot thrashing detected across workspace crates"
                .to_owned(),
            remediation: None,
        });
    }

    // Finding 5: `rustc-wrapper` hook status
    let hook = inspect_hook_status(&ws.workspace_root);
    findings.push(hook);

    Ok(DoctorReport {
        workspace_root: ws.workspace_root.display().to_string(),
        target_dir: ws.target_dir.display().to_string(),
        target_total_bytes,
        reclaimable_bytes: preview.total_bytes_reclaimed,
        rcgu_object_count: rcgu_count,
        rcgu_object_bytes: rcgu_bytes,
        findings,
        dry_run_preview: preview,
    })
}

fn detect_fingerprint_thrashing(
    profiles: &[crate::scan::ProfileDir],
    members: &[String],
) -> Vec<String> {
    let member_set: HashSet<String> = members
        .iter()
        .flat_map(|m| [m.clone(), m.replace('_', "-"), m.replace('-', "_")])
        .collect();
    let mut offenders = Vec::new();
    for prof in profiles {
        let (codegen_map, _) = inspect_codegen_hashes_in_profile(&prof.path);
        let recent = read_recent_unit_touches(&prof.path);
        let Ok(units) = scan_fingerprint_units(&prof.path, &codegen_map, &recent) else {
            continue;
        };
        let mut counts: BTreeMap<(String, String, bool), usize> = BTreeMap::new();
        for u in units {
            if !member_set.is_empty() && !member_set.contains(&u.slot.pkg_stem) {
                continue;
            }
            *counts
                .entry((
                    u.slot.pkg_stem,
                    u.slot.role_signature,
                    u.slot.has_codegen_artifact,
                ))
                .or_insert(0) += 1;
        }
        for ((pkg, role, _), cnt) in counts {
            if cnt >= 4 {
                offenders.push(format!("{}:{pkg}({role})={cnt}", prof.display_label()));
            }
        }
    }
    offenders.truncate(6);
    offenders
}

fn scan_volatile_compile_env(workspace_root: &Path) -> Vec<String> {
    let mut hits = Vec::new();
    walk_rs_for_volatile_env(workspace_root, workspace_root, &mut hits);
    hits
}

fn is_volatile_var_name(var: &str) -> bool {
    let upper = var.to_ascii_uppercase();
    [
        "BUILD_TIME",
        "BUILD_DATE",
        "BUILD_TIMESTAMP",
        "TIMESTAMP",
        "GIT_COMMIT",
        "GIT_SHA",
        "GIT_HASH",
        "COMMIT_HASH",
        "COMMIT_SHA",
    ]
    .iter()
    .any(|needle| upper.contains(needle))
}

fn walk_rs_for_volatile_env(root: &Path, dir: &Path, hits: &mut Vec<String>) {
    if hits.len() >= 12 {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.')
                || matches!(name.as_str(), "target" | "node_modules" | "vendor" | "ref")
            {
                continue;
            }
            walk_rs_for_volatile_env(root, &path, hits);
        } else if ft.is_file() && path.extension().and_then(|s| s.to_str()) == Some("rs") {
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            for (idx, line) in text.lines().enumerate() {
                let trimmed = line.trim();
                if trimmed.starts_with("//") {
                    continue;
                }
                for marker in ["option_env!(\"", "env!(\"", "rerun-if-env-changed="] {
                    if let Some(pos) = trimmed.find(marker) {
                        if marker == "env!(\"" && trimmed[..pos].ends_with("option_") {
                            continue;
                        }
                        let after = &trimmed[pos + marker.len()..];
                        let end = after
                            .find(|c: char| c == '"' || c.is_whitespace() || c == ')')
                            .unwrap_or(after.len());
                        let var_name = &after[..end];
                        if is_volatile_var_name(var_name) {
                            let rel = path.strip_prefix(root).unwrap_or(&path);
                            let entry = format!("{}:{} ({var_name})", rel.display(), idx + 1);
                            if !hits.contains(&entry) {
                                hits.push(entry);
                            }
                        }
                    }
                }
            }
        }
    }
}

pub fn inspect_hook_status(workspace_root: &Path) -> DoctorFinding {
    let mut configs: Vec<PathBuf> = Vec::new();
    let mut cur = Some(workspace_root);
    while let Some(d) = cur {
        configs.push(d.join(".cargo").join("config.toml"));
        configs.push(d.join(".cargo").join("config"));
        cur = d.parent();
    }
    if let Some(home) = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(|h| PathBuf::from(h).join(".cargo"))
        })
    {
        configs.push(home.join("config.toml"));
        configs.push(home.join("config"));
    }

    let env_wrapper = std::env::var("RUSTC_WRAPPER").unwrap_or_default();
    if env_wrapper.contains("cargo-reap") {
        return DoctorFinding {
            check: "rustc-wrapper-hook".to_owned(),
            status: "ok",
            summary: format!("Automatic background reaping active via RUSTC_WRAPPER={env_wrapper}"),
            remediation: None,
        };
    }

    let mut existing_other_wrapper: Option<String> = None;
    for cfg_path in configs {
        let Ok(content) = fs::read_to_string(&cfg_path) else {
            continue;
        };
        for line in content.lines() {
            let t = line.trim();
            if t.starts_with('#') || !t.contains("rustc-wrapper") {
                continue;
            }
            if t.contains("cargo-reap") {
                return DoctorFinding {
                    check: "rustc-wrapper-hook".to_owned(),
                    status: "ok",
                    summary: format!(
                        "Automatic background reaping active in {}",
                        cfg_path.display()
                    ),
                    remediation: None,
                };
            }
            if let Some((_, rhs)) = t.split_once('=') {
                let val = rhs.trim().trim_matches('"').trim_matches('\'');
                if !val.is_empty() {
                    existing_other_wrapper = Some(val.to_owned());
                }
            }
        }
    }

    let hint = match existing_other_wrapper {
        Some(other) => format!(
            "Set `rustc-wrapper = \"cargo-reap\"` and `[env] CARGO_REAP_CHAIN_WRAPPER = \"{other}\"` in `~/.cargo/config.toml` (run `cargo reap hook print`)."
        ),
        None => "Add `[build]\nrustc-wrapper = \"cargo-reap\"` to `~/.cargo/config.toml` for zero-command background reaping (run `cargo reap hook print`).".to_owned(),
    };

    DoctorFinding {
        check: "rustc-wrapper-hook".to_owned(),
        status: "info",
        summary: "Automatic `rustc-wrapper` hook is not enabled yet (manual `cargo reap` / `cargo reap build` works anytime)".to_owned(),
        remediation: Some(hint),
    }
}
