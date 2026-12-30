use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
#[cfg(unix)]
use std::process::Stdio;

use crate::lock::is_existing_lock_held;
use crate::reap::{ReapConfig, reap_target_dir};
use crate::scan::{is_unit_hash, mtime_unix_secs, now_unix_secs};

const DEFAULT_INTERVAL_SECS: u64 = 30;
const MAX_RECENT_LOG_BYTES: u64 = 256 * 1024;

pub fn run_rustc_wrapper(rustc: OsString, args: Vec<OsString>) -> i32 {
    if std::env::var_os("CARGO_REAP_DISABLE").as_deref() != Some("1".as_ref()) {
        observe_and_maybe_spawn_bg(&args);
    }
    exec_compiler(rustc, args)
}

/// Resolves `(profile_dir, inferred_unit_hash_from_path)` from `rustc`'s `--out-dir`
/// across both classic `<profile>/deps` and Cargo `1.100+` `<profile>/build/<pkg>/<16hex>/out`.
fn resolve_profile_from_out_dir(od: &Path) -> Option<(PathBuf, Option<String>)> {
    let leaf = od.file_name().and_then(|n| n.to_str())?;
    if leaf == "deps" {
        return od.parent().map(|p| (p.to_path_buf(), None));
    }
    if leaf == "out" {
        let unit_dir = od.parent()?;
        let hash_candidate = unit_dir.file_name().and_then(|n| n.to_str())?;
        // On Windows Cargo 1.100+ may format `build\pkg/16hex\out`; handle embedded `/` safely.
        let clean_hash = hash_candidate.rsplit('/').next().unwrap_or(hash_candidate);
        if is_unit_hash(clean_hash) {
            let mut cur = unit_dir.parent();
            while let Some(dir) = cur {
                if dir.file_name().and_then(|n| n.to_str()) == Some("build") {
                    if let Some(prof) = dir.parent() {
                        return Some((prof.to_path_buf(), Some(clean_hash.to_owned())));
                    }
                }
                cur = dir.parent();
            }
        }
    }
    None
}

fn observe_and_maybe_spawn_bg(args: &[OsString]) {
    let mut out_dir: Option<PathBuf> = None;
    let mut crate_name: Option<String> = None;
    let mut extra_hash: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        let s = args[i].to_string_lossy();
        if s == "--out-dir" {
            if let Some(next) = args.get(i + 1) {
                out_dir = Some(PathBuf::from(next));
                i += 2;
                continue;
            }
        } else if let Some(rest) = s.strip_prefix("--out-dir=") {
            out_dir = Some(PathBuf::from(rest));
        } else if s == "--crate-name" {
            if let Some(next) = args.get(i + 1) {
                crate_name = Some(next.to_string_lossy().into_owned());
                i += 2;
                continue;
            }
        } else if let Some(rest) = s.strip_prefix("--crate-name=") {
            crate_name = Some(rest.to_owned());
        } else if s == "-C" {
            if let Some(next) = args.get(i + 1) {
                let ns = next.to_string_lossy();
                if let Some(ef) = ns.strip_prefix("extra-filename=-") {
                    if ef.len() == 16 && ef.bytes().all(|b| b.is_ascii_hexdigit()) {
                        extra_hash = Some(ef.to_ascii_lowercase());
                    }
                }
                i += 2;
                continue;
            }
        } else if let Some(ef) = s.strip_prefix("-Cextra-filename=-") {
            if ef.len() == 16 && ef.bytes().all(|b| b.is_ascii_hexdigit()) {
                extra_hash = Some(ef.to_ascii_lowercase());
            }
        }
        i += 1;
    }

    let Some(od) = out_dir else {
        return;
    };
    let Some((profile_dir, path_hash)) = resolve_profile_from_out_dir(&od) else {
        return;
    };
    let effective_hash = extra_hash.or(path_hash);

    let reap_dir = profile_dir.join(".reap");
    if fs::create_dir_all(&reap_dir).is_err() {
        return;
    }

    let now = now_unix_secs();
    if let (Some(cn), Some(h)) = (crate_name.as_deref(), effective_hash.as_deref()) {
        let log_path = reap_dir.join("recent-units.log");
        let rotate = fs::metadata(&log_path)
            .map(|m| m.len() > MAX_RECENT_LOG_BYTES)
            .unwrap_or(false);
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(rotate)
            .append(!rotate)
            .open(&log_path)
        {
            let _ = writeln!(f, "{now}\t{cn}\t{h}");
        }
    }

    if std::env::var_os("CARGO_PRIMARY_PACKAGE").is_some() {
        if let Ok(pkg_name) = std::env::var("CARGO_PKG_NAME") {
            let prim_path = reap_dir.join("primary-packages.txt");
            let already_listed = fs::read_to_string(&prim_path)
                .map(|s| s.lines().any(|l| l.trim() == pkg_name))
                .unwrap_or(false);
            if !already_listed {
                if let Ok(mut f) = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&prim_path)
                {
                    let _ = writeln!(f, "{pkg_name}");
                }
            }
        }
    }

    let interval = std::env::var("CARGO_REAP_INTERVAL_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_INTERVAL_SECS);

    let stamp_path = reap_dir.join("stamp");
    let last_stamp = fs::metadata(&stamp_path)
        .map(|m| mtime_unix_secs(&m))
        .unwrap_or(0);
    if now.saturating_sub(last_stamp) < interval {
        return;
    }
    if is_existing_lock_held(&reap_dir.join("worker.lock")) {
        return;
    }
    let _ = fs::write(&stamp_path, now.to_string());
    let _ = spawn_detached_reaper(&profile_dir);
}

#[cfg(unix)]
fn spawn_detached_reaper(profile_dir: &Path) -> std::io::Result<()> {
    use std::os::unix::process::CommandExt;
    let exe = std::env::current_exe()?;
    let mut cmd = Command::new(exe);
    cmd.arg("__bg-reap")
        .arg("--profile-dir")
        .arg(profile_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    let _child = cmd.spawn()?;
    Ok(())
}

#[cfg(windows)]
fn append_win_quoted_arg(cmd: &mut Vec<u16>, arg: &std::ffi::OsStr) {
    use std::os::windows::ffi::OsStrExt;
    const QUOTE: u16 = b'"' as u16;
    const BSLASH: u16 = b'\\' as u16;
    cmd.push(QUOTE);
    let mut backslashes = 0usize;
    for ch in arg.encode_wide() {
        if ch == BSLASH {
            backslashes += 1;
        } else if ch == QUOTE {
            cmd.extend(std::iter::repeat_n(BSLASH, backslashes * 2 + 1));
            cmd.push(QUOTE);
            backslashes = 0;
        } else {
            cmd.extend(std::iter::repeat_n(BSLASH, backslashes));
            cmd.push(ch);
            backslashes = 0;
        }
    }
    cmd.extend(std::iter::repeat_n(BSLASH, backslashes * 2));
    cmd.push(QUOTE);
}

#[cfg(windows)]
fn spawn_detached_reaper(profile_dir: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DETACHED_PROCESS,
        PROCESS_INFORMATION, STARTUPINFOW,
    };

    let exe = std::env::current_exe()?;
    let app_wide: Vec<u16> = exe
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    let mut cmd_wide = Vec::new();
    append_win_quoted_arg(&mut cmd_wide, exe.as_os_str());
    cmd_wide.extend(" __bg-reap --profile-dir ".encode_utf16());
    append_win_quoted_arg(&mut cmd_wide, profile_dir.as_os_str());
    cmd_wide.push(0);

    let mut si: STARTUPINFOW = unsafe { std::mem::zeroed() };
    si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };

    // CRITICAL: `bInheritHandles = 0` prevents the background worker from inheriting Cargo's
    // stdout/stderr diagnostic pipes (which would deadlock Cargo waiting for pipe EOF while
    // the background worker waits for Cargo to release `.cargo-lock`).
    let ok = unsafe {
        CreateProcessW(
            app_wide.as_ptr(),
            cmd_wide.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            DETACHED_PROCESS | CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
            std::ptr::null(),
            std::ptr::null(),
            &si,
            &mut pi,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    unsafe {
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
    }
    Ok(())
}

fn exec_compiler(rustc: OsString, args: Vec<OsString>) -> i32 {
    let chain = std::env::var_os("CARGO_REAP_CHAIN_WRAPPER").filter(|v| !v.is_empty());
    let mut cmd = if let Some(wrapper) = chain {
        let mut c = Command::new(wrapper);
        c.arg(rustc).args(args);
        c
    } else {
        let mut c = Command::new(rustc);
        c.args(args);
        c
    };

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = cmd.exec();
        eprintln!("cargo-reap failed to exec rustc: {err}");
        101
    }
    #[cfg(not(unix))]
    {
        match cmd.status() {
            Ok(st) => st.code().unwrap_or(1),
            Err(err) => {
                eprintln!("cargo-reap failed to spawn rustc: {err}");
                101
            }
        }
    }
}

#[cfg(unix)]
fn close_inherited_extra_fds() {
    // Cargo's GNU Make jobserver passes open pipe FDs (without FD_CLOEXEC) to RUSTC_WRAPPER.
    // Close all non-stdio FDs >= 3 in the detached reaper before waiting on `.cargo-lock`.
    let max_fd = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) };
    let limit = if max_fd > 3 && max_fd <= 4096 {
        max_fd as i32
    } else {
        1024
    };
    for fd in 3..limit {
        unsafe {
            let _ = libc::close(fd);
        }
    }
}

pub fn run_background_worker(profile_dir: &Path) -> Result<(), String> {
    #[cfg(unix)]
    close_inherited_extra_fds();

    let Some(parent) = profile_dir.parent() else {
        return Ok(());
    };
    let prof_name = profile_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_owned();
    let parent_name = parent.file_name().and_then(|s| s.to_str()).unwrap_or("");

    // Detect `target/<triple>/<profile>` vs `target/<profile>`.
    let (target_dir, filter) = if parent_name.contains('-')
        && parent.parent().is_some_and(|gp| {
            gp.join("CACHEDIR.TAG").is_file()
                || gp.join(".rustc_info.json").is_file()
                || gp.join("debug").is_dir()
                || gp.join("release").is_dir()
        }) {
        (
            parent.parent().unwrap().to_path_buf(),
            format!("{parent_name}/{prof_name}"),
        )
    } else {
        (parent.to_path_buf(), prof_name)
    };

    let grace = std::env::var("CARGO_REAP_GRACE_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(90);

    let cfg = ReapConfig {
        dry_run: false,
        profile_filter: Some(filter),
        grace_secs: grace,
        wait_for_cargo_lock: true,
        skip_if_worker_active: true,
        ..Default::default()
    };
    let _ = reap_target_dir(&target_dir, &[], &cfg, false)?;
    Ok(())
}
