//! RUSTC_WRAPPER mode. Two jobs:
//!
//! 1. **Transparent auto-wake** (when installed globally via `autowake`):
//!    cargo probes `rustc -vV` at startup, BEFORE planning the build. On that
//!    probe we check whether the surrounding workspace is sleeping
//!    (target/spore-sleep.spore) and rehydrate it, so cargo then plans
//!    against the restored warm state instead of rebuilding from scratch.
//!    The probe is the safe point: no fingerprints have been read yet.
//!
//! 2. **Regeneration-cost tracing** (when SPORE_TRACE_LOG is set by
//!    `observe --trace-rustc`): time each real crate compilation and append
//!    a JSONL record.
//!
//! Everything we print goes to stderr — cargo parses rustc's stdout.

use std::ffi::OsString;
use std::io::Write;
use std::path::Path;
use std::process::Command;
use std::time::Instant;

/// Returns `Some(exit_code)` if this process ran as a rustc wrapper.
///
/// Detection must cover the whole wrapper protocol, not just rustc itself:
/// with `cargo clippy` (or miri), cargo invokes
/// `$RUSTC_WRAPPER $RUSTC_WORKSPACE_WRAPPER rustc <args>`, so our first
/// argument is clippy-driver, not rustc. Failing to pass that through would
/// break `cargo clippy` for every project on the machine.
pub fn try_wrapper() -> Option<i32> {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let rustc = args.first()?;
    let first_path = Path::new(rustc);
    let stem = first_path.file_stem()?.to_string_lossy().into_owned();
    let is_rustc = stem.starts_with("rustc");
    let is_driver = stem.ends_with("-driver") || stem == "miri";
    // A path-shaped existing executable (contains a separator) is a wrapped
    // command even if we don't recognize its name. Bare subcommand words
    // ("inspect", "sleep") never match this.
    let is_command_path = first_path.components().count() > 1 && first_path.is_file();
    if !(is_rustc || is_driver || is_command_path) {
        return None;
    }

    // Auto-wake on the version probe — cargo has not planned anything yet.
    if args.iter().any(|a| a.to_str() == Some("-vV")) {
        autowake();
    }

    let start = Instant::now();
    let status = Command::new(rustc).args(&args[1..]).status();
    let wall_ms = start.elapsed().as_millis() as u64;
    let code = match &status {
        Ok(s) => {
            // If the wrapped compiler died from a signal, re-raise it so
            // cargo sees the true wait status (Ctrl-C, SIGSEGV) instead of
            // a generic exit code.
            #[cfg(unix)]
            {
                use std::os::unix::process::ExitStatusExt;
                if let Some(sig) = s.signal() {
                    unsafe { libc::raise(sig) };
                }
            }
            s.code().unwrap_or(101)
        }
        Err(e) => {
            eprintln!("cargo-spore wrapper: failed to run {}: {e}", Path::new(rustc).display());
            101
        }
    };

    if let Some(log) = std::env::var_os("SPORE_TRACE_LOG") {
        let mut crate_name = None;
        let mut it = args.iter();
        while let Some(a) = it.next() {
            if a.to_str() == Some("--crate-name") {
                crate_name = it.next().and_then(|s| s.to_str()).map(str::to_owned);
                break;
            }
        }
        if let Some(name) = crate_name {
            // O_APPEND keeps short concurrent JSONL writes intact across
            // cargo's parallel rustc jobs.
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&log) {
                let _ = writeln!(
                    f,
                    "{}",
                    serde_json::json!({ "crate_name": name, "wall_ms": wall_ms })
                );
            }
        }
    }

    Some(code)
}

/// Walk up from the current directory; if any enclosing Cargo project's
/// default target dir holds a sleep archive, wake it. Only the default
/// `<workspace>/target` layout is handled — a custom CARGO_TARGET_DIR is
/// left alone rather than guessed at.
fn autowake() {
    if std::env::var_os("CARGO_TARGET_DIR").is_some() {
        return;
    }
    let Ok(cwd) = std::env::current_dir() else { return };
    let mut dir: Option<&Path> = Some(cwd.as_path());
    while let Some(d) = dir {
        if d.join("Cargo.toml").is_file() && d.join("target/spore-sleep.spore").is_file() {
            eprintln!(
                "cargo-spore: workspace is sleeping — waking {} ...",
                d.display()
            );
            match crate::consolidate::rehydrate(d) {
                Ok(()) => eprintln!("cargo-spore: awake, continuing build"),
                Err(e) => {
                    eprintln!("cargo-spore: wake failed ({e}); cargo will rebuild instead");
                    // Quarantine so future builds don't retry a bad archive
                    // and `sleep` isn't blocked by it.
                    let archive = d.join("target/spore-sleep.spore");
                    if std::fs::rename(&archive, d.join("target/spore-sleep.spore.corrupt"))
                        .is_ok()
                    {
                        eprintln!(
                            "cargo-spore: archive quarantined as spore-sleep.spore.corrupt"
                        );
                    }
                }
            }
            return;
        }
        dir = d.parent();
    }
}
