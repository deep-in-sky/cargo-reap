use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Serialize;

use crate::lock::{ProfileLockGuard, is_existing_lock_held};
use crate::scan::{
    DagFingerprintUnit, ProfileDir, UnitSlotKey, discover_nested_target_dirs,
    discover_profile_dirs, inspect_codegen_hashes_in_profile, iter_nested_build_units,
    mtime_unix_secs, now_unix_secs, path_size_bytes, read_recent_unit_touches,
    scan_dag_fingerprint_units, split_stem_and_unit_hash,
};

static TRASH_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone)]
pub struct ReapConfig {
    pub dry_run: bool,
    pub profile_filter: Option<String>,
    pub keep_generations: Option<usize>,
    pub keep_incremental: Option<usize>,
    pub max_age_days: u64,
    pub grace_secs: u64,
    pub wait_for_cargo_lock: bool,
    pub skip_if_worker_active: bool,
    /// Optional exact reachable hashes per profile path (from `--trace` / `exec`).
    pub exact_live_hashes: Option<HashMap<PathBuf, HashSet<String>>>,
}

impl Default for ReapConfig {
    fn default() -> Self {
        Self {
            dry_run: false,
            profile_filter: None,
            keep_generations: None,
            keep_incremental: None,
            max_age_days: 14,
            grace_secs: 0,
            wait_for_cargo_lock: true,
            skip_if_worker_active: false,
            exact_live_hashes: None,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ProfileReapReport {
    pub profile: String,
    pub path: String,
    pub reaped_units: usize,
    pub reaped_files: usize,
    pub reaped_incremental_dirs: usize,
    pub reaped_incremental_sessions: usize,
    pub reaped_rcgu_objects: usize,
    pub bytes_reclaimed: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub removed_paths: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct WorkspaceReapReport {
    pub target_dir: String,
    pub dry_run: bool,
    pub total_bytes_reclaimed: u64,
    pub profiles: Vec<ProfileReapReport>,
}

pub fn persist_workspace_members(target_dir: &Path, members: &[String]) {
    if members.is_empty() || !target_dir.is_dir() {
        return;
    }
    let reap_dir = target_dir.join(".reap");
    if fs::create_dir_all(&reap_dir).is_ok() {
        let body = members.join("\n");
        let _ = fs::write(reap_dir.join("members.txt"), body);
    }
}

pub fn load_cached_workspace_members(target_dir: &Path) -> Vec<String> {
    let mut set = BTreeSet::new();
    if let Ok(s) = fs::read_to_string(target_dir.join(".reap").join("members.txt")) {
        for line in s.lines() {
            let t = line.trim();
            if !t.is_empty() {
                set.insert(t.to_owned());
            }
        }
    }
    for prof in discover_profile_dirs(target_dir, None) {
        let p = prof.path.join(".reap").join("primary-packages.txt");
        if let Ok(s) = fs::read_to_string(p) {
            for line in s.lines() {
                let t = line.trim();
                if !t.is_empty() {
                    set.insert(t.to_owned());
                }
            }
        }
    }
    set.into_iter().collect()
}

pub fn reap_target_dir(
    target_dir: &Path,
    member_names: &[String],
    cfg: &ReapConfig,
    collect_paths: bool,
) -> Result<WorkspaceReapReport, String> {
    if !target_dir.is_dir() {
        return Ok(WorkspaceReapReport {
            target_dir: target_dir.display().to_string(),
            dry_run: cfg.dry_run,
            total_bytes_reclaimed: 0,
            profiles: Vec::new(),
        });
    }
    let mut combined = reap_single_target_root(target_dir, member_names, cfg, collect_paths)?;
    for nested_td in discover_nested_target_dirs(target_dir) {
        let sub_rep = reap_single_target_root(&nested_td, member_names, cfg, collect_paths)?;
        let rel_prefix = nested_td
            .strip_prefix(target_dir)
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| nested_td.display().to_string());
        combined.total_bytes_reclaimed = combined
            .total_bytes_reclaimed
            .saturating_add(sub_rep.total_bytes_reclaimed);
        for mut prof_rep in sub_rep.profiles {
            prof_rep.profile = format!("{rel_prefix}/{}", prof_rep.profile);
            combined.profiles.push(prof_rep);
        }
    }
    Ok(combined)
}

fn reap_single_target_root(
    target_dir: &Path,
    member_names: &[String],
    cfg: &ReapConfig,
    collect_paths: bool,
) -> Result<WorkspaceReapReport, String> {

    if !cfg.dry_run {
        persist_workspace_members(target_dir, member_names);
    }
    let effective_members: Vec<String> = if !member_names.is_empty() {
        member_names.to_vec()
    } else {
        load_cached_workspace_members(target_dir)
    };

    // Always scan ALL profiles in `target_dir` so cross-profile edges (e.g. target -> host proc-macro) stay live.
    let all_profiles = discover_profile_dirs(target_dir, None);
    if all_profiles.is_empty() {
        return Ok(WorkspaceReapReport {
            target_dir: target_dir.display().to_string(),
            dry_run: cfg.dry_run,
            total_bytes_reclaimed: 0,
            profiles: Vec::new(),
        });
    }

    // Acquire locks on profiles we intend to mutate (when not dry_run).
    let mut selected_indices = Vec::new();
    let mut locks = Vec::new();
    for (idx, prof) in all_profiles.iter().enumerate() {
        if let Some(ref filter) = cfg.profile_filter {
            if &prof.profile_name != filter && &prof.display_label() != filter {
                continue;
            }
        }
        if !cfg.dry_run {
            match ProfileLockGuard::acquire(
                &prof.path,
                cfg.wait_for_cargo_lock,
                cfg.skip_if_worker_active,
            ) {
                Ok(Some(guard)) => locks.push(guard),
                Ok(None) => continue,
                Err(e) => return Err(format!("failed to lock {}: {e}", prof.path.display())),
            }
        }
        selected_indices.push(idx);
    }

    let now = now_unix_secs();
    let max_age_secs = if cfg.max_age_days == 0 {
        u64::MAX
    } else {
        cfg.max_age_days.saturating_mul(86_400)
    };

    // Build global fingerprint DAG across all profiles in `target_dir` (classic + Cargo 1.100+).
    let mut all_units: Vec<DagFingerprintUnit> = Vec::new();
    let mut packed_debug_by_prof: Vec<HashMap<String, bool>> =
        Vec::with_capacity(all_profiles.len());
    for (idx, prof) in all_profiles.iter().enumerate() {
        let (codegen_map, packed_map) = inspect_codegen_hashes_in_profile(&prof.path);
        packed_debug_by_prof.push(packed_map);
        let recent = read_recent_unit_touches(&prof.path);
        if let Ok(mut u) = scan_dag_fingerprint_units(idx, &prof.path, &codegen_map, &recent) {
            all_units.append(&mut u);
        }
    }

    let live_hashes_by_prof = compute_live_unit_hashes(
        &all_profiles,
        &all_units,
        &effective_members,
        cfg,
        now,
        max_age_secs,
    );

    let base_member_stems: HashSet<String> = effective_members
        .iter()
        .map(|m| m.replace('-', "_"))
        .collect();
    let mut live_crate_stems_by_prof: Vec<HashSet<String>> =
        vec![base_member_stems; all_profiles.len()];
    for unit in &all_units {
        if live_hashes_by_prof[unit.profile_idx].contains(&unit.hash) {
            let stems = &mut live_crate_stems_by_prof[unit.profile_idx];
            stems.insert(unit.slot.pkg_stem.replace('-', "_"));
            for role in unit.slot.role_signature.split('+') {
                if let Some(target_stem) = extract_crate_stem_from_role(role) {
                    stems.insert(target_stem);
                }
            }
        }
    }

    let mut pending_trash_dirs: Vec<PathBuf> = Vec::new();
    let mut reports = Vec::new();
    let mut total_bytes = 0u64;

    for idx in selected_indices {
        let prof = &all_profiles[idx];
        let live_hashes = &live_hashes_by_prof[idx];
        let packed_debug = &packed_debug_by_prof[idx];
        let live_crate_stems = &live_crate_stems_by_prof[idx];
        let ctx = SweepContext {
            live_hashes,
            packed_debug,
            live_crate_stems,
            cfg,
            now,
            max_age_secs,
            collect_paths,
        };
        let (rep, trash_opt) = sweep_single_profile(prof, &ctx);
        if let Some(td) = trash_opt {
            pending_trash_dirs.push(td);
        }
        total_bytes = total_bytes.saturating_add(rep.bytes_reclaimed);
        reports.push(rep);
    }

    // Release Cargo locks BEFORE recursively deleting `.reap/trash/*`!
    drop(locks);
    if !cfg.dry_run {
        for td in pending_trash_dirs {
            let _ = fs::remove_dir_all(&td);
        }
        for prof in &all_profiles {
            let trash_root = prof.path.join(".reap").join("trash");
            if trash_root.is_dir() {
                let _ = fs::remove_dir_all(&trash_root);
            }
        }
    }

    Ok(WorkspaceReapReport {
        target_dir: target_dir.display().to_string(),
        dry_run: cfg.dry_run,
        total_bytes_reclaimed: total_bytes,
        profiles: reports,
    })
}

fn compute_live_unit_hashes(
    all_profiles: &[ProfileDir],
    all_units: &[DagFingerprintUnit],
    member_names: &[String],
    cfg: &ReapConfig,
    now: u64,
    max_age_secs: u64,
) -> Vec<HashSet<String>> {
    let mut marker_to_unit_indices: HashMap<&str, Vec<usize>> = HashMap::new();
    for (u_idx, unit) in all_units.iter().enumerate() {
        for mid in &unit.marker_ids {
            marker_to_unit_indices
                .entry(mid.as_str())
                .or_default()
                .push(u_idx);
        }
    }

    let member_set: HashSet<String> = member_names
        .iter()
        .flat_map(|m| [m.clone(), m.replace('_', "-"), m.replace('-', "_")])
        .collect();

    // Compute in-degrees as fallback when workspace member names are unknown.
    let mut has_incoming = vec![false; all_units.len()];
    for unit in all_units {
        for dep_m in &unit.dep_marker_ids {
            if let Some(targets) = marker_to_unit_indices.get(dep_m.as_str()) {
                for &t_idx in targets {
                    has_incoming[t_idx] = true;
                }
            }
        }
    }

    let mut root_unit_indices: Vec<usize> = Vec::new();
    let mut visited = vec![false; all_units.len()];

    // Group candidate roots per `(profile_idx, UnitSlotKey)`.
    let mut slots: BTreeMap<(usize, UnitSlotKey), Vec<usize>> = BTreeMap::new();
    for (u_idx, unit) in all_units.iter().enumerate() {
        if cfg.grace_secs > 0 && now.saturating_sub(unit.last_touched_secs) <= cfg.grace_secs {
            root_unit_indices.push(u_idx);
        }
        let is_candidate = if !member_set.is_empty() {
            member_set.contains(&unit.slot.pkg_stem)
        } else {
            !has_incoming[u_idx]
        };
        if is_candidate {
            slots
                .entry((unit.profile_idx, unit.slot.clone()))
                .or_default()
                .push(u_idx);
        }
    }

    for ((prof_idx, _slot), mut u_indices) in slots {
        let prof = &all_profiles[prof_idx];
        let traced_profile = cfg
            .exact_live_hashes
            .as_ref()
            .is_some_and(|m| m.contains_key(&prof.path));
        u_indices.sort_by(|&a, &b| {
            all_units[b]
                .last_touched_secs
                .cmp(&all_units[a].last_touched_secs)
                .then_with(|| all_units[a].hash.cmp(&all_units[b].hash))
        });
        let default_keep = if prof.is_release_like() { 1 } else { 2 };
        let keep_n = if traced_profile {
            1
        } else {
            cfg.keep_generations.unwrap_or(default_keep)
        };
        for (rank, &u_idx) in u_indices.iter().enumerate() {
            let age = now.saturating_sub(all_units[u_idx].last_touched_secs);
            // Always preserve rank 0 (the latest warm build generation, including `-Z build-std`
            // `std` units compiled weeks ago and reused on every build without mtime updates);
            // apply `keep_n` and `max_age_secs` to secondary generations (`rank >= 1`).
            if (rank == 0 && keep_n > 0) || (rank < keep_n && age <= max_age_secs) {
                root_unit_indices.push(u_idx);
            }
        }
    }

    if let Some(ref exact_map) = cfg.exact_live_hashes {
        for (u_idx, unit) in all_units.iter().enumerate() {
            let p_path = &all_profiles[unit.profile_idx].path;
            if let Some(traced_set) = exact_map.get(p_path) {
                if traced_set.contains(&unit.hash) {
                    root_unit_indices.push(u_idx);
                }
            }
        }
    }

    // Transitive BFS across Cargo's fingerprint dependency pointers!
    let mut queue = Vec::new();
    for u_idx in root_unit_indices {
        if !visited[u_idx] {
            visited[u_idx] = true;
            queue.push(u_idx);
        }
    }
    while let Some(cur_idx) = queue.pop() {
        for dep_marker in &all_units[cur_idx].dep_marker_ids {
            if let Some(next_indices) = marker_to_unit_indices.get(dep_marker.as_str()) {
                for &nxt in next_indices {
                    if !visited[nxt] {
                        visited[nxt] = true;
                        queue.push(nxt);
                    }
                }
            }
        }
    }

    let mut out = vec![HashSet::new(); all_profiles.len()];
    for (u_idx, unit) in all_units.iter().enumerate() {
        if visited[u_idx] {
            out[unit.profile_idx].insert(unit.hash.clone());
        }
    }
    if let Some(ref exact_map) = cfg.exact_live_hashes {
        for (p_idx, prof) in all_profiles.iter().enumerate() {
            if let Some(traced_set) = exact_map.get(&prof.path) {
                for h in traced_set {
                    out[p_idx].insert(h.clone());
                }
            }
        }
    }
    out
}

fn extract_crate_stem_from_role(role: &str) -> Option<String> {
    const PREFIXES: &[&str] = &[
        "test-integration-test-",
        "run-build-script-",
        "build-script-",
        "test-example-",
        "test-bench-",
        "test-lib-",
        "test-bin-",
        "proc-macro-",
        "example-",
        "bench-",
        "test-",
        "lib-",
        "bin-",
    ];
    for p in PREFIXES {
        if let Some(rest) = role.strip_prefix(p) {
            if !rest.is_empty() {
                return Some(rest.replace('-', "_"));
            }
        }
    }
    None
}

struct SweepContext<'a> {
    live_hashes: &'a HashSet<String>,
    packed_debug: &'a HashMap<String, bool>,
    live_crate_stems: &'a HashSet<String>,
    cfg: &'a ReapConfig,
    now: u64,
    max_age_secs: u64,
    collect_paths: bool,
}

fn sweep_single_profile(
    prof: &ProfileDir,
    ctx: &SweepContext<'_>,
) -> (ProfileReapReport, Option<PathBuf>) {
    let SweepContext {
        live_hashes,
        packed_debug,
        live_crate_stems,
        cfg,
        now,
        max_age_secs,
        collect_paths,
    } = *ctx;
    let mut report = ProfileReapReport {
        profile: prof.display_label(),
        path: prof.path.display().to_string(),
        ..Default::default()
    };

    let trash_dir = if cfg.dry_run {
        None
    } else {
        let seq = TRASH_SEQ.fetch_add(1, Ordering::Relaxed);
        let td = prof
            .path
            .join(".reap")
            .join("trash")
            .join(format!("{}-{now}-{seq}", std::process::id()));
        let _ = fs::create_dir_all(&td);
        Some(td)
    };
    let mut trash_counter = 0usize;

    let mut remove_entry = |path: &Path, is_dir: bool, rep: &mut ProfileReapReport| {
        let sz = path_size_bytes(path);
        rep.bytes_reclaimed = rep.bytes_reclaimed.saturating_add(sz);
        if collect_paths {
            rep.removed_paths.push(path.display().to_string());
        }
        if cfg.dry_run {
            return;
        }
        if is_dir {
            if let Some(ref td) = trash_dir {
                trash_counter += 1;
                let dst = td.join(format!("d-{trash_counter}"));
                if fs::rename(path, &dst).is_ok() {
                    return;
                }
            }
            let _ = fs::remove_dir_all(path);
        } else {
            let _ = fs::remove_file(path);
        }
    };

    // 1a. Sweep classic `.fingerprint/<pkg>-<16hex>` and classic `build/<pkg>-<16hex>`
    for sub_name in [".fingerprint", "build"] {
        let sub_dir = prof.path.join(sub_name);
        let Ok(rd) = fs::read_dir(&sub_dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            let fname = entry.file_name().to_string_lossy().into_owned();
            let Some((_, hash)) = split_stem_and_unit_hash(&fname) else {
                continue;
            };
            if live_hashes.contains(hash) {
                continue;
            }
            if cfg.grace_secs > 0 {
                if let Ok(m) = entry.metadata() {
                    if now.saturating_sub(mtime_unix_secs(&m)) <= cfg.grace_secs {
                        continue;
                    }
                }
            }
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            if sub_name == ".fingerprint" {
                report.reaped_units += 1;
            }
            remove_entry(&path, is_dir, &mut report);
        }
    }

    // 1b. Sweep Cargo `1.100+` nested `build/<pkg>/<16hex>` units (and obsolete `.rcgu.o` inside live units)
    let mut touched_pkg_dirs = BTreeSet::new();
    for (_pkg_stem, hash, unit_root) in iter_nested_build_units(&prof.path) {
        if !live_hashes.contains(&hash) {
            if cfg.grace_secs > 0 {
                if let Ok(m) = fs::metadata(&unit_root) {
                    if now.saturating_sub(mtime_unix_secs(&m)) <= cfg.grace_secs {
                        continue;
                    }
                }
            }
            if let Some(pkg_dir) = unit_root.parent() {
                touched_pkg_dirs.insert(pkg_dir.to_path_buf());
            }
            report.reaped_units += 1;
            remove_entry(&unit_root, true, &mut report);
            continue;
        }
        // Inside live Cargo 1.100+ units, sweep superseded unpacked `.rcgu.o` if packed debug exists.
        if packed_debug.get(&hash).copied().unwrap_or(false) {
            if let Ok(out_rd) = fs::read_dir(unit_root.join("out")) {
                for entry in out_rd.flatten() {
                    let fname = entry.file_name().to_string_lossy().into_owned();
                    if fname.ends_with(".rcgu.o") {
                        report.reaped_rcgu_objects += 1;
                        remove_entry(&entry.path(), false, &mut report);
                    }
                }
            }
        }
    }
    if !cfg.dry_run {
        for pkg_dir in touched_pkg_dirs {
            if fs::read_dir(&pkg_dir)
                .map(|mut rd| rd.next().is_none())
                .unwrap_or(false)
            {
                let _ = fs::remove_dir(&pkg_dir);
            }
        }
    }

    // 2. Sweep classic `deps/` (dead unit hashes + obsolete unpacked `.rcgu.o` objects)
    let deps_dir = prof.path.join("deps");
    if let Ok(rd) = fs::read_dir(&deps_dir) {
        for entry in rd.flatten() {
            let path = entry.path();
            let fname = entry.file_name().to_string_lossy().into_owned();
            let is_rcgu = fname.ends_with(".rcgu.o");
            let Some((_, hash)) = split_stem_and_unit_hash(&fname) else {
                continue;
            };
            let dead_unit = !live_hashes.contains(hash);
            let superseded_rcgu = is_rcgu && packed_debug.get(hash).copied().unwrap_or(false);
            if !dead_unit && !superseded_rcgu {
                continue;
            }
            if cfg.grace_secs > 0 {
                if let Ok(m) = entry.metadata() {
                    if now.saturating_sub(mtime_unix_secs(&m)) <= cfg.grace_secs {
                        continue;
                    }
                }
            }
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            if is_rcgu {
                report.reaped_rcgu_objects += 1;
            } else {
                report.reaped_files += 1;
            }
            remove_entry(&path, is_dir, &mut report);
        }
    }

    // 3. Sweep `incremental/` (per-crate generation cap + single newest `s-*` session pruning!)
    let inc_dir = prof.path.join("incremental");
    if let Ok(rd) = fs::read_dir(&inc_dir) {
        struct IncCandidate {
            newest_ts: u64,
            path: PathBuf,
            sessions: Vec<(u64, PathBuf)>,
            actively_locked: bool,
        }
        let mut by_crate: BTreeMap<String, Vec<IncCandidate>> = BTreeMap::new();
        for entry in rd.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let dname = entry.file_name().to_string_lossy().into_owned();
            let Some((crate_stem, _svh)) = dname.rsplit_once('-') else {
                continue;
            };
            let mut newest_ts = entry
                .metadata()
                .map(|m| mtime_unix_secs(&m))
                .unwrap_or(0);
            let mut sessions = Vec::new();
            let mut actively_locked = false;
            if let Ok(s_rd) = fs::read_dir(&path) {
                for sub in s_rd.flatten() {
                    let sname = sub.file_name().to_string_lossy().into_owned();
                    let sub_ts = sub.metadata().map(|m| mtime_unix_secs(&m)).unwrap_or(0);
                    if sub_ts > newest_ts {
                        newest_ts = sub_ts;
                    }
                    if sname.ends_with(".lock") {
                        if is_existing_lock_held(&sub.path()) {
                            actively_locked = true;
                        }
                    } else if sub.file_type().map(|t| t.is_dir()).unwrap_or(false)
                        && sname.starts_with("s-")
                    {
                        sessions.push((sub_ts, sub.path()));
                    }
                }
            }
            sessions.sort_by_key(|b| std::cmp::Reverse(b.0));
            by_crate
                .entry(crate_stem.to_owned())
                .or_default()
                .push(IncCandidate {
                    newest_ts,
                    path,
                    sessions,
                    actively_locked,
                });
        }

        let default_inc_keep = if prof.is_release_like() { 1 } else { 3 };
        let keep_inc = cfg.keep_incremental.unwrap_or(default_inc_keep);
        for (crate_stem, mut items) in by_crate {
            items.sort_by_key(|b| std::cmp::Reverse(b.newest_ts));
            let removed_target = !live_crate_stems.is_empty()
                && !live_crate_stems.contains(&crate_stem)
                && crate_stem != "build_script_build";
            for (rank, item) in items.into_iter().enumerate() {
                let age = now.saturating_sub(item.newest_ts);
                let in_grace = cfg.grace_secs > 0 && age <= cfg.grace_secs;
                if item.actively_locked || in_grace {
                    continue;
                }
                if removed_target || rank >= keep_inc || (rank > 0 && age > max_age_secs) {
                    report.reaped_incremental_dirs += 1;
                    remove_entry(&item.path, true, &mut report);
                } else {
                    // Keep only the single newest `s-*` session inside each active incremental dir!
                    for (_ts, sp) in item.sessions.into_iter().skip(1) {
                        let maybe_lock = sp
                            .file_name()
                            .and_then(|n| n.to_str())
                            .and_then(|s| s.rsplit_once('-').map(|(prefix, _)| prefix.to_owned()))
                            .map(|prefix| item.path.join(format!("{prefix}.lock")));
                        report.reaped_incremental_sessions += 1;
                        remove_entry(&sp, true, &mut report);
                        if !cfg.dry_run {
                            if let Some(lp) = maybe_lock {
                                if lp.is_file() && !is_existing_lock_held(&lp) {
                                    let _ = fs::remove_file(&lp);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    (report, trash_dir)
}
