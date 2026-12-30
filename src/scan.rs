use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Deserialize;

#[derive(Debug, Clone)]
pub struct WorkspaceInfo {
    pub workspace_root: PathBuf,
    pub target_dir: PathBuf,
    pub member_names: Vec<String>,
}

#[derive(Deserialize)]
struct CargoMetadataMinimal {
    workspace_root: String,
    target_directory: String,
    #[serde(default)]
    packages: Vec<CargoPackageMinimal>,
}

#[derive(Deserialize)]
struct CargoPackageMinimal {
    name: String,
}

pub fn resolve_workspace(
    manifest_path: Option<&Path>,
    cwd: &Path,
) -> Result<WorkspaceInfo, String> {
    let mut cmd = Command::new("cargo");
    cmd.arg("metadata")
        .arg("--no-deps")
        .arg("--format-version")
        .arg("1");
    if let Some(mp) = manifest_path {
        cmd.arg("--manifest-path").arg(mp);
    } else {
        cmd.current_dir(cwd);
    }
    let out = cmd
        .output()
        .map_err(|e| format!("failed to execute `cargo metadata`: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("`cargo metadata` failed: {}", stderr.trim()));
    }
    let parsed: CargoMetadataMinimal = serde_json::from_slice(&out.stdout)
        .map_err(|e| format!("failed to parse `cargo metadata` JSON: {e}"))?;
    Ok(WorkspaceInfo {
        workspace_root: PathBuf::from(parsed.workspace_root),
        target_dir: PathBuf::from(parsed.target_directory),
        member_names: parsed.packages.into_iter().map(|p| p.name).collect(),
    })
}

pub fn discover_workspaces_recursive(root: &Path) -> Vec<WorkspaceInfo> {
    let mut manifests = Vec::new();
    collect_manifests(root, &mut manifests);
    let mut seen_targets = BTreeSet::new();
    let mut workspaces = Vec::new();
    for mp in manifests {
        if let Ok(ws) = resolve_workspace(Some(&mp), root) {
            if ws.target_dir.is_dir() && seen_targets.insert(ws.target_dir.clone()) {
                workspaces.push(ws);
            }
        }
    }
    workspaces
}

fn collect_manifests(dir: &Path, out: &mut Vec<PathBuf>) {
    let manifest = dir.join("Cargo.toml");
    if manifest.is_file() {
        let has_local_target = dir.join("target").is_dir();
        let has_env_target = std::env::var_os("CARGO_TARGET_DIR").is_some();
        if has_local_target || has_env_target {
            out.push(manifest);
        }
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let s = name.to_string_lossy();
        if s.starts_with('.')
            || matches!(
                s.as_ref(),
                "target" | "node_modules" | "vendor" | "dist" | "out" | "ref"
            )
        {
            continue;
        }
        collect_manifests(&entry.path(), out);
    }
}

#[derive(Debug, Clone)]
pub struct ProfileDir {
    pub path: PathBuf,
    pub profile_name: String,
    pub triple: Option<String>,
}

impl ProfileDir {
    pub fn is_release_like(&self) -> bool {
        !matches!(self.profile_name.as_str(), "debug" | "test")
    }

    pub fn display_label(&self) -> String {
        match &self.triple {
            Some(t) => format!("{t}/{}", self.profile_name),
            None => self.profile_name.clone(),
        }
    }
}

pub fn is_profile_dir_candidate(path: &Path, name: &str) -> bool {
    if name.starts_with('.')
        || name.starts_with("flycheck")
        || matches!(name, "tmp" | "doc" | "package")
    {
        return false;
    }
    // Supports both classic Cargo (`<= 1.99`: `.fingerprint/` + `deps/`)
    // and Cargo `1.100+` unified build-dir layout (`build/<pkg>/<16hex>/fingerprint`).
    path.join(".fingerprint").is_dir() || path.join("deps").is_dir() || path.join("build").is_dir()
}

/// Discovers nested `CARGO_TARGET_DIR` roots placed inside a parent `target/` directory
/// by matrix build scripts (identified generically by `.rustc_info.json` or `CACHEDIR.TAG`
/// without descending into profile artifact directories).
pub fn discover_nested_target_dirs(root_target_dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    walk_nested_targets(root_target_dir, root_target_dir, 0, &mut out);
    out.sort();
    out
}

fn walk_nested_targets(root: &Path, dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 4 {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.')
            || name.starts_with("flycheck")
            || matches!(
                name.as_str(),
                "deps" | "build" | "incremental" | "examples" | "doc" | "package" | "tmp"
            )
            || is_profile_dir_candidate(&path, &name)
        {
            continue;
        }
        // Cargo writes `.rustc_info.json` exclusively at `CARGO_TARGET_DIR` roots (never inside `<triple>/`).
        if path != root && path.join(".rustc_info.json").is_file() {
            out.push(path.clone());
            continue;
        }
        // At depth 0 of a target root, skip `<triple>` dirs whose immediate children are profile dirs.
        let is_triple_of_root = depth == 0
            && name.contains('-')
            && fs::read_dir(&path)
                .map(|sub_rd| {
                    sub_rd.flatten().any(|s| {
                        let sp = s.path();
                        let sn = s.file_name().to_string_lossy().into_owned();
                        sp.is_dir() && is_profile_dir_candidate(&sp, &sn)
                    })
                })
                .unwrap_or(false);
        if is_triple_of_root {
            continue;
        }
        walk_nested_targets(root, &path, depth + 1, out);
    }
}

pub fn discover_profile_dirs(target_dir: &Path, profile_filter: Option<&str>) -> Vec<ProfileDir> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(target_dir) else {
        return out;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_profile_dir_candidate(&path, &name) {
            if profile_filter.is_none_or(|f| f == name) {
                out.push(ProfileDir {
                    path,
                    profile_name: name,
                    triple: None,
                });
            }
            continue;
        }
        // Cross-compilation triple subdirectory: `target/<triple>/<profile>`
        if name.contains('-') && !name.starts_with('.') {
            let Ok(sub_rd) = fs::read_dir(&path) else {
                continue;
            };
            for sub in sub_rd.flatten() {
                let sub_path = sub.path();
                if !sub_path.is_dir() {
                    continue;
                }
                let prof_name = sub.file_name().to_string_lossy().into_owned();
                if is_profile_dir_candidate(&sub_path, &prof_name)
                    && profile_filter.is_none_or(|f| f == prof_name)
                {
                    out.push(ProfileDir {
                        path: sub_path,
                        profile_name: prof_name,
                        triple: Some(name.clone()),
                    });
                }
            }
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

/// Checks if `s` is an exact 16-character lowercase hex Cargo unit hash.
pub fn is_unit_hash(s: &str) -> bool {
    s.len() == 16
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Extracts `(stem, 16_lowercase_hex_hash)` from any classic Cargo artifact name in `.fingerprint/`, `deps/`, or `build/`.
pub fn split_stem_and_unit_hash(name: &str) -> Option<(&str, &str)> {
    let before_dot = name.split('.').next().unwrap_or(name);
    let (stem, hash) = before_dot.rsplit_once('-')?;
    if !stem.is_empty() && is_unit_hash(hash) {
        Some((stem, hash))
    } else {
        None
    }
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn mtime_unix_secs(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn path_size_bytes(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }
    let mut total = 0u64;
    let Ok(rd) = fs::read_dir(path) else {
        return 0;
    };
    for entry in rd.flatten() {
        total = total.saturating_add(path_size_bytes(&entry.path()));
    }
    total
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct UnitSlotKey {
    pub pkg_stem: String,
    pub role_signature: String,
    pub has_codegen_artifact: bool,
}

#[derive(Debug, Clone)]
pub struct FingerprintUnit {
    pub hash: String,
    pub fp_dir: PathBuf,
    pub slot: UnitSlotKey,
    pub last_touched_secs: u64,
}

pub fn read_recent_unit_touches(profile_dir: &Path) -> HashMap<String, u64> {
    let mut map = HashMap::new();
    let log_path = profile_dir.join(".reap").join("recent-units.log");
    let Ok(content) = fs::read_to_string(log_path) else {
        return map;
    };
    for line in content.lines() {
        let mut parts = line.split('\t');
        if let (Some(ts_s), Some(_crate_name), Some(hash)) =
            (parts.next(), parts.next(), parts.next())
        {
            if let Ok(ts) = ts_s.parse::<u64>() {
                let entry = map.entry(hash.to_owned()).or_insert(0);
                if ts > *entry {
                    *entry = ts;
                }
            }
        }
    }
    map
}

/// Inspects both classic `<profile>/deps` and Cargo `1.100+` `<profile>/build/<pkg>/<16hex>/{out,run}`
/// to determine `(has_codegen_map, has_packed_debug_map)` keyed by 16-hex unit hash.
pub fn inspect_codegen_hashes_in_profile(
    profile_dir: &Path,
) -> (HashMap<String, bool>, HashMap<String, bool>) {
    let mut has_codegen: HashMap<String, bool> = HashMap::new();
    let mut has_packed_debug: HashMap<String, bool> = HashMap::new();

    // 1. Classic `<profile>/deps/*-<16hex>*`
    if let Ok(rd) = fs::read_dir(profile_dir.join("deps")) {
        for entry in rd.flatten() {
            let fname = entry.file_name();
            let name = fname.to_string_lossy();
            let Some((_, hash)) = split_stem_and_unit_hash(&name) else {
                continue;
            };
            classify_artifact_filename(&name, hash, &mut has_codegen, &mut has_packed_debug);
        }
    }

    // 2. Cargo `1.100+` `<profile>/build/<pkg>/<16hex>/{out,run}`
    for (_pkg_stem, hash, unit_root) in iter_nested_build_units(profile_dir) {
        if unit_root.join("run").is_dir() {
            has_codegen.insert(hash.clone(), true);
        }
        if let Ok(out_rd) = fs::read_dir(unit_root.join("out")) {
            for entry in out_rd.flatten() {
                let fname = entry.file_name();
                let name = fname.to_string_lossy();
                classify_artifact_filename(&name, &hash, &mut has_codegen, &mut has_packed_debug);
            }
        }
    }

    (has_codegen, has_packed_debug)
}

fn classify_artifact_filename(
    name: &str,
    hash: &str,
    has_codegen: &mut HashMap<String, bool>,
    has_packed_debug: &mut HashMap<String, bool>,
) {
    if name.ends_with(".dSYM") || name.ends_with(".pdb") {
        has_packed_debug.insert(hash.to_owned(), true);
        return;
    }
    if name.ends_with(".rmeta") || name.ends_with(".d") || name.ends_with(".rcgu.o") {
        has_codegen.entry(hash.to_owned()).or_insert(false);
    } else {
        has_codegen.insert(hash.to_owned(), true);
    }
}

/// Yields `(pkg_stem, hash, unit_root_dir)` for Cargo `1.100+` nested `<profile>/build/<pkg>/<16hex>` units.
pub fn iter_nested_build_units(profile_dir: &Path) -> Vec<(String, String, PathBuf)> {
    let mut out = Vec::new();
    let build_root = profile_dir.join("build");
    let Ok(pkg_rd) = fs::read_dir(&build_root) else {
        return out;
    };
    for pkg_entry in pkg_rd.flatten() {
        let pkg_path = pkg_entry.path();
        if !pkg_path.is_dir() {
            continue;
        }
        let pkg_name = pkg_entry.file_name().to_string_lossy().into_owned();
        // Classic `build/<pkg>-<16hex>` has `out` directly inside it, not `<16hex>/fingerprint`.
        let Ok(hash_rd) = fs::read_dir(&pkg_path) else {
            continue;
        };
        for hash_entry in hash_rd.flatten() {
            let unit_root = hash_entry.path();
            if !unit_root.is_dir() {
                continue;
            }
            let hash_name = hash_entry.file_name().to_string_lossy().into_owned();
            if is_unit_hash(&hash_name) && unit_root.join("fingerprint").is_dir() {
                out.push((pkg_name.clone(), hash_name, unit_root));
            }
        }
    }
    out
}

/// Counts unpacked `.rcgu.o` files and their total bytes across both classic `deps/` and Cargo `1.100+` `build/<pkg>/<hash>/out/`.
pub fn count_rcgu_objects_in_profile(profile_dir: &Path) -> (usize, u64) {
    let mut count = 0usize;
    let mut bytes = 0u64;
    if let Ok(rd) = fs::read_dir(profile_dir.join("deps")) {
        for e in rd.flatten() {
            if e.file_name().to_string_lossy().ends_with(".rcgu.o") {
                count += 1;
                bytes = bytes.saturating_add(e.metadata().map(|m| m.len()).unwrap_or(0));
            }
        }
    }
    for (_pkg, _hash, unit_root) in iter_nested_build_units(profile_dir) {
        if let Ok(rd) = fs::read_dir(unit_root.join("out")) {
            for e in rd.flatten() {
                if e.file_name().to_string_lossy().ends_with(".rcgu.o") {
                    count += 1;
                    bytes = bytes.saturating_add(e.metadata().map(|m| m.len()).unwrap_or(0));
                }
            }
        }
    }
    (count, bytes)
}

#[derive(Deserialize)]
struct FingerprintJsonDeps {
    #[serde(default)]
    deps: Vec<serde_json::Value>,
}

#[derive(Debug, Clone)]
pub struct DagFingerprintUnit {
    pub profile_idx: usize,
    pub hash: String,
    pub fp_dir: PathBuf,
    pub slot: UnitSlotKey,
    pub last_touched_secs: u64,
    pub marker_ids: Vec<String>,
    pub dep_marker_ids: Vec<String>,
}

/// Enumerates all fingerprint directories `(pkg_stem, hash, fp_dir, default_has_codegen)`
/// across both classic `<profile>/.fingerprint/<pkg>-<16hex>` and Cargo `1.100+` `<profile>/build/<pkg>/<16hex>/fingerprint`.
fn enumerate_profile_fingerprint_dirs(
    profile_dir: &Path,
) -> io::Result<Vec<(String, String, PathBuf, bool)>> {
    let mut entries = Vec::new();
    let mut seen_hashes = BTreeSet::new();

    // 1. Classic `<profile>/.fingerprint/<pkg>-<16hex>`
    let classic_fp = profile_dir.join(".fingerprint");
    if classic_fp.is_dir() {
        for entry in fs::read_dir(&classic_fp)?.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let dir_name = entry.file_name().to_string_lossy().into_owned();
            let Some((pkg_stem, hash)) = split_stem_and_unit_hash(&dir_name) else {
                continue;
            };
            if seen_hashes.insert(hash.to_owned()) {
                let is_classic_build_unit = profile_dir.join("build").join(&dir_name).is_dir();
                entries.push((
                    pkg_stem.to_owned(),
                    hash.to_owned(),
                    path,
                    is_classic_build_unit,
                ));
            }
        }
    }

    // 2. Cargo `1.100+` `<profile>/build/<pkg>/<16hex>/fingerprint`
    for (pkg_stem, hash, unit_root) in iter_nested_build_units(profile_dir) {
        if seen_hashes.insert(hash.clone()) {
            let fp_dir = unit_root.join("fingerprint");
            let is_run_unit = unit_root.join("run").is_dir();
            entries.push((pkg_stem, hash, fp_dir, is_run_unit));
        }
    }

    Ok(entries)
}

pub fn scan_fingerprint_units(
    profile_dir: &Path,
    has_codegen_map: &HashMap<String, bool>,
    recent_touches: &HashMap<String, u64>,
) -> io::Result<Vec<FingerprintUnit>> {
    let dag = scan_dag_fingerprint_units(0, profile_dir, has_codegen_map, recent_touches)?;
    Ok(dag
        .into_iter()
        .map(|u| FingerprintUnit {
            hash: u.hash,
            fp_dir: u.fp_dir,
            slot: u.slot,
            last_touched_secs: u.last_touched_secs,
        })
        .collect())
}

pub fn scan_dag_fingerprint_units(
    profile_idx: usize,
    profile_dir: &Path,
    has_codegen_map: &HashMap<String, bool>,
    recent_touches: &HashMap<String, u64>,
) -> io::Result<Vec<DagFingerprintUnit>> {
    let fp_dirs = enumerate_profile_fingerprint_dirs(profile_dir)?;
    let mut units = Vec::with_capacity(fp_dirs.len());

    for (pkg_stem, hash, fp_dir, default_has_codegen) in fp_dirs {
        let mut newest_mtime = fs::metadata(&fp_dir)
            .map(|m| mtime_unix_secs(&m))
            .unwrap_or(0);
        if let Some(&logged) = recent_touches.get(&hash) {
            if logged > newest_mtime {
                newest_mtime = logged;
            }
        }
        let mut roles = Vec::new();
        let mut marker_ids = Vec::new();
        let mut dep_marker_ids = Vec::new();

        if let Ok(inner_rd) = fs::read_dir(&fp_dir) {
            for inner in inner_rd.flatten() {
                let inner_path = inner.path();
                if let Ok(m) = inner.metadata() {
                    let ts = mtime_unix_secs(&m);
                    if ts > newest_mtime {
                        newest_mtime = ts;
                    }
                }
                let iname = inner.file_name().to_string_lossy().into_owned();
                if iname == "invoked.timestamp"
                    || iname.starts_with("dep-")
                    || iname.starts_with("output-")
                {
                    continue;
                }
                if iname.ends_with(".json") {
                    if let Ok(bytes) = fs::read(&inner_path) {
                        if let Ok(parsed) = serde_json::from_slice::<FingerprintJsonDeps>(&bytes) {
                            for item in parsed.deps {
                                if let Some(arr) = item.as_array() {
                                    if let Some(dep_fp_u64) = arr.get(3).and_then(|v| v.as_u64()) {
                                        dep_marker_ids.push(encode_le_u64_hex(dep_fp_u64));
                                    }
                                }
                            }
                        }
                    }
                    continue;
                }
                roles.push(iname);
                if let Ok(raw) = fs::read_to_string(&inner_path) {
                    let trimmed = raw.trim();
                    if trimmed.len() == 16 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
                        marker_ids.push(trimmed.to_ascii_lowercase());
                    }
                }
            }
        }

        roles.sort();
        let role_signature = if roles.is_empty() {
            "default".to_owned()
        } else {
            roles.join("+")
        };
        let has_codegen = has_codegen_map
            .get(&hash)
            .copied()
            .unwrap_or(default_has_codegen);
        units.push(DagFingerprintUnit {
            profile_idx,
            hash,
            fp_dir,
            slot: UnitSlotKey {
                pkg_stem,
                role_signature,
                has_codegen_artifact: has_codegen,
            },
            last_touched_secs: newest_mtime,
            marker_ids,
            dep_marker_ids,
        });
    }
    Ok(units)
}

fn encode_le_u64_hex(val: u64) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let bytes = val.to_le_bytes();
    let mut out = [0u8; 16];
    for (i, &b) in bytes.iter().enumerate() {
        out[i * 2] = HEX[(b >> 4) as usize];
        out[i * 2 + 1] = HEX[(b & 0x0f) as usize];
    }
    String::from_utf8(out.to_vec()).unwrap_or_default()
}
