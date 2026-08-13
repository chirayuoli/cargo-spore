mod ablate;
mod autosleep;
mod autowake;
mod consolidate;
mod fingerprint;
mod fleet;
mod observe;
mod report;
mod scan;
mod wrapper;

use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand};
use std::path::{Path, PathBuf};

#[derive(Parser)]
#[command(
    name = "cargo-spore",
    version,
    about = "Read-only analyzer for Rust target/ build state (Rust Spore, Milestone 1)"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Analyze a target directory: size attribution, age, liveness, compressibility
    Inspect(InspectArgs),
    /// Run one build command and report which units/files actually participated
    Observe(ObserveArgs),
    /// Delete artifact groups and measure the rebuild penalty (NOT read-only)
    Ablate(AblateArgs),
    /// Sleep: archive all profile dirs into one LZ4 file and delete the originals
    Consolidate(ConsolidateArgs),
    /// Wake: restore a sleep archive and delete it
    Rehydrate(PathArg),
    /// Survey and manage build state across multiple workspaces under a root
    Fleet(FleetArgs),
    /// Sleep this workspace (drops incremental+examples, archives the rest)
    Sleep(SleepArgs),
    /// Wake this workspace (restore the sleep archive)
    Wake(PathArg),
    /// Install/remove a daily scheduled fleet sweep that sleeps idle projects
    Autosleep(AutosleepArgs),
    /// Install/remove the global rustc-wrapper that wakes sleeping projects on build
    Autowake(AutowakeArgs),
}

#[derive(Args)]
struct AutowakeArgs {
    /// Actually install into ~/.cargo/config.toml (default is a dry run)
    #[arg(long)]
    install: bool,

    /// Remove the wrapper configuration
    #[arg(long)]
    uninstall: bool,
}

#[derive(Args)]
struct SleepArgs {
    /// Workspace root or target directory
    #[arg(default_value = ".")]
    path: PathBuf,

    /// Archive incremental state instead of dropping it (bigger archive, faster first wake build)
    #[arg(long)]
    keep_incremental: bool,

    /// Archive example binaries instead of dropping them
    #[arg(long)]
    keep_examples: bool,
}

#[derive(Args)]
struct AutosleepArgs {
    /// Directory containing your Cargo projects
    #[arg(default_value = ".")]
    root: PathBuf,

    /// Sleep projects not built for this many days
    #[arg(long, default_value_t = 7)]
    idle_days: u64,

    /// Actually install the scheduled job (default is a dry run)
    #[arg(long)]
    install: bool,

    /// Remove the scheduled job
    #[arg(long)]
    uninstall: bool,
}

#[derive(Args)]
struct FleetArgs {
    /// Directory containing multiple Cargo projects
    #[arg(default_value = ".")]
    root: PathBuf,

    /// Sleep (consolidate) every workspace idle for this many days or more
    #[arg(long)]
    sleep_idle_days: Option<u64>,

    /// When sleeping, drop incremental state instead of archiving it
    #[arg(long)]
    drop_incremental: bool,

    /// Wake (rehydrate) every sleeping workspace
    #[arg(long)]
    rehydrate_all: bool,
}

#[derive(Args)]
struct ConsolidateArgs {
    /// Workspace root or target directory
    #[arg(default_value = ".")]
    path: PathBuf,

    /// Delete incremental/ instead of archiving it (measured lowest value density)
    #[arg(long)]
    drop_incremental: bool,

    /// Delete examples/ (linked example binaries) instead of archiving them
    #[arg(long)]
    drop_examples: bool,
}

#[derive(Args)]
struct PathArg {
    /// Workspace root or target directory
    #[arg(default_value = ".")]
    path: PathBuf,
}

#[derive(Args)]
struct AblateArgs {
    /// Workspace root or target directory
    #[arg(long, default_value = ".")]
    path: PathBuf,

    /// Source file to touch before each timed build (relative to workspace)
    #[arg(long)]
    probe: PathBuf,

    /// Comma-separated groups: query-cache, dep-graph, incremental, build, fingerprint
    #[arg(long, value_delimiter = ',', default_value = "query-cache,dep-graph,incremental,build")]
    groups: Vec<String>,

    /// Number of baseline probe-touch rebuilds (median is used)
    #[arg(long, default_value_t = 3)]
    baseline_runs: usize,

    /// Emit machine-readable JSON instead of the human report
    #[arg(long)]
    json: bool,

    /// Build command, e.g. `-- cargo check`
    #[arg(last = true, required = true)]
    command: Vec<String>,
}

#[derive(Args)]
struct ObserveArgs {
    /// Workspace root or target directory
    #[arg(long, default_value = ".")]
    path: PathBuf,

    /// Emit machine-readable JSON instead of the human report
    #[arg(long)]
    json: bool,

    /// Also trace per-crate rustc wall time via RUSTC_WRAPPER
    #[arg(long)]
    trace_rustc: bool,

    /// Build command to observe, e.g. `-- cargo check`
    #[arg(last = true, required = true)]
    command: Vec<String>,
}

#[derive(Args)]
struct InspectArgs {
    /// Workspace root or target directory
    #[arg(default_value = ".")]
    path: PathBuf,

    /// Emit machine-readable JSON instead of the human report
    #[arg(long)]
    json: bool,

    /// Days without build participation before a unit counts as stale
    #[arg(long, default_value_t = 30)]
    stale_days: u64,

    /// Files sampled per category for compressibility estimates (0 = skip)
    #[arg(long, default_value_t = 16)]
    sample: usize,
}

fn main() -> Result<()> {
    // When Cargo invokes us as RUSTC_WRAPPER, act as the tracing wrapper.
    if let Some(code) = wrapper::try_wrapper() {
        std::process::exit(code);
    }

    // Support both `cargo-spore inspect` and `cargo spore inspect`.
    let mut argv: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if argv.get(1).map(|s| s.to_str() == Some("spore")).unwrap_or(false) {
        argv.remove(1);
    }
    let cli = Cli::parse_from(argv);
    match cli.cmd {
        Cmd::Inspect(a) => inspect(a),
        Cmd::Observe(a) => observe::run(&a.path, &a.command, a.trace_rustc, a.json),
        Cmd::Ablate(a) => ablate::run(
            &a.path,
            &a.probe,
            &a.groups,
            a.baseline_runs,
            &a.command,
            a.json,
        ),
        Cmd::Consolidate(a) => {
            consolidate::consolidate(&a.path, a.drop_incremental, a.drop_examples)
        }
        Cmd::Rehydrate(a) => consolidate::rehydrate(&a.path),
        Cmd::Fleet(a) => fleet::run(
            &a.root,
            a.sleep_idle_days,
            a.drop_incremental,
            a.rehydrate_all,
        ),
        Cmd::Sleep(a) => {
            consolidate::consolidate(&a.path, !a.keep_incremental, !a.keep_examples)
        }
        Cmd::Wake(a) => consolidate::rehydrate(&a.path),
        Cmd::Autosleep(a) => autosleep::run(&a.root, a.idle_days, a.install, a.uninstall),
        Cmd::Autowake(a) => autowake::run(a.install, a.uninstall),
    }
}

fn inspect(a: InspectArgs) -> Result<()> {
    let target = resolve_target(&a.path)?;
    let scan = scan::scan(&target, a.sample).context("scanning target directory")?;
    let rep = report::build(scan, a.stale_days);
    if a.json {
        println!("{}", serde_json::to_string_pretty(&rep)?);
    } else {
        report::print_human(&rep, &target);
    }
    Ok(())
}

fn resolve_target(path: &Path) -> Result<PathBuf> {
    let p = path
        .canonicalize()
        .with_context(|| format!("path not found: {}", path.display()))?;
    let cand = if p.file_name().map(|n| n == "target").unwrap_or(false) {
        p
    } else {
        p.join("target")
    };
    if !cand.is_dir() {
        bail!(
            "no target directory found at {} (pass a workspace root or a target dir)",
            cand.display()
        );
    }
    Ok(cand)
}
