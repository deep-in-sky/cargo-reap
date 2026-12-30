use std::ffi::OsString;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub enum Invocation {
    /// Invoked by Cargo as `rustc-wrapper`: `cargo-reap <path/to/rustc> <rustc-args...>`
    RustcWrapper {
        rustc: OsString,
        args: Vec<OsString>,
    },
    /// Internal detached background worker spawned by `RustcWrapper`
    BackgroundWorker { profile_dir: PathBuf },
    /// User-facing CLI: `cargo reap ...` or `cargo-reap ...`
    Cli(CliCommand),
}

#[derive(Debug, Clone)]
pub enum CliCommand {
    Reap(ReapOptions),
    Exec {
        dry_run: bool,
        cargo_args: Vec<String>,
    },
    Doctor(DoctorOptions),
    Hook(HookAction),
    Help,
    Version,
}

#[derive(Debug, Clone)]
pub struct ReapOptions {
    pub manifest_path: Option<PathBuf>,
    pub root_dir: PathBuf,
    pub recursive: bool,
    pub dry_run: bool,
    pub trace: bool,
    pub profile_filter: Option<String>,
    pub keep_generations: Option<usize>,
    pub keep_incremental: Option<usize>,
    pub max_age_days: u64,
    pub grace_secs: u64,
    pub json: bool,
    pub verbose: bool,
}

impl Default for ReapOptions {
    fn default() -> Self {
        Self {
            manifest_path: None,
            root_dir: PathBuf::from("."),
            recursive: false,
            dry_run: false,
            trace: false,
            profile_filter: None,
            keep_generations: None,
            keep_incremental: None,
            max_age_days: 14,
            grace_secs: 0,
            json: false,
            verbose: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DoctorOptions {
    pub manifest_path: Option<PathBuf>,
    pub json: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookAction {
    Status,
    Print,
}

fn looks_like_compiler_driver(arg: &OsString) -> bool {
    let p = Path::new(arg);
    let Some(stem) = p.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    let lower = stem.to_ascii_lowercase();
    lower == "rustc"
        || lower == "clippy-driver"
        || lower == "rustdoc"
        || lower.starts_with("rustc-")
}

pub fn parse_invocation(raw_args: Vec<OsString>) -> Result<Invocation, String> {
    if raw_args.len() >= 2 {
        if raw_args[1] == "__bg-reap" {
            let mut profile_dir: Option<PathBuf> = None;
            let mut idx = 2;
            while idx < raw_args.len() {
                if raw_args[idx] == "--profile-dir" && idx + 1 < raw_args.len() {
                    profile_dir = Some(PathBuf::from(&raw_args[idx + 1]));
                    idx += 2;
                } else {
                    idx += 1;
                }
            }
            let dir = profile_dir.ok_or_else(|| "__bg-reap requires --profile-dir".to_owned())?;
            return Ok(Invocation::BackgroundWorker { profile_dir: dir });
        }

        if looks_like_compiler_driver(&raw_args[1]) {
            return Ok(Invocation::RustcWrapper {
                rustc: raw_args[1].clone(),
                args: raw_args[2..].to_vec(),
            });
        }
    }

    let mut strs: Vec<String> = raw_args
        .into_iter()
        .skip(1)
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    if strs.first().map(String::as_str) == Some("reap") {
        strs.remove(0);
    }

    parse_cli_args(&strs).map(Invocation::Cli)
}

fn parse_cli_args(args: &[String]) -> Result<CliCommand, String> {
    if let Some(first) = args.first().map(String::as_str) {
        match first {
            "-h" | "--help" | "help" => return Ok(CliCommand::Help),
            "-V" | "--version" | "version" => return Ok(CliCommand::Version),
            "doctor" => return parse_doctor_args(&args[1..]),
            "hook" => return parse_hook_args(&args[1..]),
            "exec" => return parse_exec_args(&args[1..]),
            "build" | "check" | "test" | "clippy" | "run" | "bench" | "nextest" => {
                return Ok(CliCommand::Exec {
                    dry_run: false,
                    cargo_args: args.to_vec(),
                });
            }
            "clean" => return parse_reap_args(&args[1..]),
            _ => {}
        }
    }
    parse_reap_args(args)
}

fn parse_doctor_args(args: &[String]) -> Result<CliCommand, String> {
    let mut opts = DoctorOptions {
        manifest_path: None,
        json: false,
    };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => opts.json = true,
            "--manifest-path" => {
                i += 1;
                let val = args.get(i).ok_or("--manifest-path requires a value")?;
                opts.manifest_path = Some(PathBuf::from(val));
            }
            "-h" | "--help" => return Ok(CliCommand::Help),
            other => return Err(format!("unknown doctor option: {other}")),
        }
        i += 1;
    }
    Ok(CliCommand::Doctor(opts))
}

fn parse_hook_args(args: &[String]) -> Result<CliCommand, String> {
    match args.first().map(String::as_str) {
        None | Some("status") => Ok(CliCommand::Hook(HookAction::Status)),
        Some("print") => Ok(CliCommand::Hook(HookAction::Print)),
        Some("-h" | "--help") => Ok(CliCommand::Help),
        Some(other) => Err(format!(
            "unknown hook subcommand: {other} (expected 'status' or 'print')"
        )),
    }
}

fn parse_exec_args(args: &[String]) -> Result<CliCommand, String> {
    let mut dry_run = false;
    let mut idx = 0;
    while idx < args.len() {
        match args[idx].as_str() {
            "-n" | "--dry-run" => {
                dry_run = true;
                idx += 1;
            }
            "--" => {
                idx += 1;
                break;
            }
            _ => break,
        }
    }
    let cargo_args = args[idx..].to_vec();
    if cargo_args.is_empty() {
        return Err(
            "cargo reap exec requires cargo arguments (e.g. `cargo reap exec -- build --release`)"
                .to_owned(),
        );
    }
    Ok(CliCommand::Exec {
        dry_run,
        cargo_args,
    })
}

fn parse_reap_args(args: &[String]) -> Result<CliCommand, String> {
    let mut opts = ReapOptions::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => return Ok(CliCommand::Help),
            "-V" | "--version" => return Ok(CliCommand::Version),
            "-n" | "--dry-run" => opts.dry_run = true,
            "-r" | "--recursive" => opts.recursive = true,
            "--trace" => opts.trace = true,
            "--json" => opts.json = true,
            "-v" | "--verbose" => opts.verbose = true,
            "--manifest-path" => {
                i += 1;
                let val = args.get(i).ok_or("--manifest-path requires a path")?;
                opts.manifest_path = Some(PathBuf::from(val));
            }
            "--profile" => {
                i += 1;
                let val = args.get(i).ok_or("--profile requires a name")?;
                opts.profile_filter = Some(val.clone());
            }
            "--keep" => {
                i += 1;
                let val = args.get(i).ok_or("--keep requires a positive integer")?;
                let n: usize = val
                    .parse()
                    .map_err(|_| format!("invalid --keep value: {val}"))?;
                if n == 0 {
                    return Err("--keep must be >= 1".to_owned());
                }
                opts.keep_generations = Some(n);
            }
            "--keep-incremental" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or("--keep-incremental requires an integer")?;
                let n: usize = val
                    .parse()
                    .map_err(|_| format!("invalid --keep-incremental value: {val}"))?;
                opts.keep_incremental = Some(n);
            }
            "--max-age-days" => {
                i += 1;
                let val = args.get(i).ok_or("--max-age-days requires an integer")?;
                opts.max_age_days = val
                    .parse()
                    .map_err(|_| format!("invalid --max-age-days value: {val}"))?;
            }
            "--grace-secs" => {
                i += 1;
                let val = args.get(i).ok_or("--grace-secs requires an integer")?;
                opts.grace_secs = val
                    .parse()
                    .map_err(|_| format!("invalid --grace-secs value: {val}"))?;
            }
            other if !other.starts_with('-') => {
                opts.root_dir = PathBuf::from(other);
            }
            other => return Err(format!("unknown option: {other} (run `cargo reap --help`)")),
        }
        i += 1;
    }
    Ok(CliCommand::Reap(opts))
}

pub fn print_help() {
    println!(
        "cargo-reap {ver} — Zero-overhead Cargo target/ GC, rustc-wrapper & cache doctor\n\
\n\
USAGE:\n\
    cargo reap [OPTIONS] [PATH]\n\
    cargo reap <build|check|test|clippy|nextest> [CARGO_ARGS...]\n\
    cargo reap exec [--dry-run] -- <CARGO_ARGS...>\n\
    cargo reap doctor [--manifest-path <PATH>] [--json]\n\
    cargo reap hook [status|print]\n\
\n\
OPTIONS:\n\
    -n, --dry-run                 Preview reclaimable artifacts without deleting\n\
        --trace                   Trace exact live unit hashes via `cargo check --message-format=json`\n\
    -r, --recursive               Recursively discover and reap Cargo workspaces under [PATH]\n\
        --manifest-path <PATH>    Path to Cargo.toml\n\
        --profile <NAME>          Only reap a specific profile (e.g. debug, release)\n\
        --keep <N>                Generations to keep per (crate, target-slot) [default: debug=2, release=1]\n\
        --keep-incremental <N>    Incremental crate-hash dirs to keep per crate [default: debug=3, release=1]\n\
        --max-age-days <DAYS>     Reap untouched unit artifacts older than DAYS [default: 14]\n\
        --json                    Emit machine-readable JSON summary\n\
    -v, --verbose                 Print each reaped artifact path\n\
    -h, --help                    Print help\n\
    -V, --version                 Print version",
        ver = env!("CARGO_PKG_VERSION")
    );
}
