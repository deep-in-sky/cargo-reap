use std::path::{Path, PathBuf};
use std::process::ExitCode;

use cargo_reap::cli::{
    CliCommand, DoctorOptions, HookAction, Invocation, ReapOptions, parse_invocation, print_help,
};
use cargo_reap::doctor::{format_bytes, inspect_hook_status, run_doctor};
use cargo_reap::reap::{ReapConfig, WorkspaceReapReport, reap_target_dir};
use cargo_reap::scan::{discover_workspaces_recursive, resolve_workspace};
use cargo_reap::trace::{run_traced_cargo, trace_existing_profiles};
use cargo_reap::wrapper::{run_background_worker, run_rustc_wrapper};

fn main() -> ExitCode {
    let raw_args: Vec<_> = std::env::args_os().collect();
    let inv = match parse_invocation(raw_args) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };

    match inv {
        Invocation::RustcWrapper { rustc, args } => {
            let code = run_rustc_wrapper(rustc, args);
            ExitCode::from(code.clamp(0, 255) as u8)
        }
        Invocation::BackgroundWorker { profile_dir } => {
            let _ = run_background_worker(&profile_dir);
            ExitCode::SUCCESS
        }
        Invocation::Cli(cmd) => match execute_cli(cmd) {
            Ok(code) => ExitCode::from(code.clamp(0, 255) as u8),
            Err(e) => {
                eprintln!("error: {e}");
                ExitCode::from(1)
            }
        },
    }
}

fn execute_cli(cmd: CliCommand) -> Result<i32, String> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    match cmd {
        CliCommand::Help => {
            print_help();
            Ok(0)
        }
        CliCommand::Version => {
            println!("cargo-reap {}", env!("CARGO_PKG_VERSION"));
            Ok(0)
        }
        CliCommand::Hook(action) => {
            match action {
                HookAction::Status => {
                    let f = inspect_hook_status(&cwd);
                    println!(
                        "[{}] {}: {}",
                        f.status.to_ascii_uppercase(),
                        f.check,
                        f.summary
                    );
                    if let Some(rem) = f.remediation {
                        println!("  -> {rem}");
                    }
                }
                HookAction::Print => {
                    println!(
                        "# Add to ~/.cargo/config.toml (or <repo>/.cargo/config.toml):\n\
[build]\n\
rustc-wrapper = \"cargo-reap\"\n\
\n\
# Optional: if you also use sccache, chain it via [env]:\n\
# [env]\n\
# CARGO_REAP_CHAIN_WRAPPER = \"sccache\""
                    );
                }
            }
            Ok(0)
        }
        CliCommand::Doctor(DoctorOptions {
            manifest_path,
            json,
        }) => {
            let ws = resolve_workspace(manifest_path.as_deref(), &cwd)?;
            let rep = run_doctor(&ws)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&rep).map_err(|e| e.to_string())?
                );
            } else {
                println!(
                    "Cargo Reap Doctor ({})\n  target dir : {}\n  total size : {} (reclaimable now: {})\n",
                    rep.workspace_root,
                    rep.target_dir,
                    format_bytes(rep.target_total_bytes),
                    format_bytes(rep.reclaimable_bytes),
                );
                for f in &rep.findings {
                    let badge = match f.status {
                        "ok" => "OK  ",
                        "warn" => "WARN",
                        _ => "INFO",
                    };
                    println!("  [{badge}] {:24} {}", f.check, f.summary);
                    if let Some(ref rem) = f.remediation {
                        println!("         -> fix: {rem}");
                    }
                }
            }
            Ok(0)
        }
        CliCommand::Exec {
            dry_run,
            cargo_args,
        } => {
            let ws = resolve_workspace(None, &cwd)?;
            let outcome = run_traced_cargo(&cargo_args, &cwd)?;
            if outcome.exit_code != 0 {
                return Ok(outcome.exit_code);
            }
            // Zero-overhead skip when Cargo build was 100% fresh and not dry_run!
            if !outcome.any_recompiled && !dry_run {
                return Ok(0);
            }
            for (prof_path, hashes) in outcome.live_hashes_by_profile {
                let prof_name = prof_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_owned();
                let mut exact = std::collections::HashMap::new();
                exact.insert(prof_path, hashes);
                let cfg = ReapConfig {
                    dry_run,
                    profile_filter: Some(prof_name),
                    keep_generations: Some(1),
                    exact_live_hashes: Some(exact),
                    ..Default::default()
                };
                let rep = reap_target_dir(&ws.target_dir, &ws.member_names, &cfg, false)?;
                print_brief_reap_notice(&rep);
            }
            Ok(0)
        }
        CliCommand::Reap(opts) => run_reap_command(opts, &cwd),
    }
}

fn run_reap_command(opts: ReapOptions, cwd: &Path) -> Result<i32, String> {
    let workspaces = if opts.recursive {
        let root = if opts.root_dir.is_absolute() {
            opts.root_dir.clone()
        } else {
            cwd.join(&opts.root_dir)
        };
        discover_workspaces_recursive(&root)
    } else {
        let base = if opts.manifest_path.is_some() || opts.root_dir == Path::new(".") {
            cwd.to_path_buf()
        } else {
            cwd.join(&opts.root_dir)
        };
        vec![resolve_workspace(opts.manifest_path.as_deref(), &base)?]
    };

    let mut reports: Vec<WorkspaceReapReport> = Vec::new();
    let mut grand_total = 0u64;

    for ws in workspaces {
        let exact_live = if opts.trace && ws.target_dir.is_dir() {
            Some(trace_existing_profiles(
                opts.manifest_path.as_deref(),
                &ws.workspace_root,
                &ws.target_dir,
                opts.profile_filter.as_deref(),
            )?)
        } else {
            None
        };
        let cfg = ReapConfig {
            dry_run: opts.dry_run,
            profile_filter: opts.profile_filter.clone(),
            keep_generations: opts.keep_generations,
            keep_incremental: opts.keep_incremental,
            max_age_days: opts.max_age_days,
            grace_secs: opts.grace_secs,
            wait_for_cargo_lock: true,
            skip_if_worker_active: false,
            exact_live_hashes: exact_live,
        };
        let rep = reap_target_dir(&ws.target_dir, &ws.member_names, &cfg, opts.verbose)?;
        grand_total = grand_total.saturating_add(rep.total_bytes_reclaimed);
        reports.push(rep);
    }

    if opts.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&reports).map_err(|e| e.to_string())?
        );
    } else {
        let action_word = if opts.dry_run {
            "Would reclaim"
        } else {
            "Reclaimed"
        };
        for rep in &reports {
            if rep.total_bytes_reclaimed > 0 || opts.verbose {
                println!("==> {}", rep.target_dir);
            }
            for p in &rep.profiles {
                if p.bytes_reclaimed == 0 && !opts.verbose {
                    continue;
                }
                println!(
                    "  [{}] {}: {} ({} units, {} files, {} inc dirs, {} inc sessions, {} .rcgu.o)",
                    p.profile,
                    action_word,
                    format_bytes(p.bytes_reclaimed),
                    p.reaped_units,
                    p.reaped_files,
                    p.reaped_incremental_dirs,
                    p.reaped_incremental_sessions,
                    p.reaped_rcgu_objects,
                );
                for path in &p.removed_paths {
                    println!("    - {path}");
                }
            }
        }
        println!(
            "{action_word} {} across {} workspace(s).",
            format_bytes(grand_total),
            reports.len()
        );
    }
    Ok(0)
}

fn print_brief_reap_notice(rep: &WorkspaceReapReport) {
    if rep.total_bytes_reclaimed == 0 {
        return;
    }
    for p in &rep.profiles {
        if p.bytes_reclaimed > 0 {
            eprintln!(
                "   [cargo-reap] Reclaimed {} ({} stale units, {} inc caches) in {}",
                format_bytes(p.bytes_reclaimed),
                p.reaped_units,
                p.reaped_incremental_dirs + p.reaped_incremental_sessions,
                p.profile
            );
        }
    }
}
