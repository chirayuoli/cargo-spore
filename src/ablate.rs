//! `ablate`: measure the rebuild-time value of artifact groups by deleting
//! them and timing the next incremental build (Phase 3 of the proposal).
//!
//! Groups are aligned with rustc/cargo invalidation boundaries (verified
//! against rustc_incremental/src/persist/): random-file deletion would
//! produce meaningless data. Deletion is safe by construction — everything
//! removed is regenerable build state strictly under target/ — but this
//! command is explicitly NOT read-only.
//!
//! Protocol per group: (baseline is the median of N probe-touch rebuilds)
//!   1. delete the group's paths, recording bytes freed
//!   2. touch the probe file, run a timed build  -> penalty vs baseline
//!   3. run one more probe-touch rebuild         -> recovery (back to warm?)

use crate::report::human;
use anyhow::{bail, Context, Result};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Instant, SystemTime};
use walkdir::WalkDir;

pub const GROUPS: [(&str, &str); 5] = [
    ("query-cache", "incremental sessions' query-cache.bin only (predicted: graceful)"),
    ("dep-graph", "incremental sessions' dep-graph.bin only (predicted: whole-session loss)"),
    ("incremental", "entire incremental/ directories"),
    ("build", "build/ (build scripts and their outputs)"),
    ("fingerprint", ".fingerprint/ (cargo freshness metadata)"),
];

#[derive(Serialize)]
pub struct AblateReport {
    pub probe: String,
    pub command: String,
    pub baseline_runs: Vec<f64>,
    pub baseline_median_secs: f64,
    pub results: Vec<GroupResult>,
    pub notes: Vec<String>,
}

#[derive(Serialize)]
pub struct GroupResult {
    pub group: String,
    pub bytes_freed: u64,
    pub files_deleted: u64,
    /// True when the post-deletion build failed (e.g. a rustc ICE): the group
    /// is UNSAFE to delete externally, which is itself a key measurement.
    pub build_failed: bool,
    pub failure: Option<String>,
    pub rebuild_secs: Option<f64>,
    pub penalty_secs: Option<f64>,
    pub recovery_secs: f64,
    /// penalty seconds per GiB freed — the proposal's value-density metric.
    pub penalty_secs_per_gib: Option<f64>,
}

pub fn run(
    root: &Path,
    probe: &Path,
    groups: &[String],
    baseline_runs: usize,
    command: &[String],
    json: bool,
) -> Result<()> {
    let root = root
        .canonicalize()
        .with_context(|| format!("path not found: {}", root.display()))?;
    let (workdir, target) = if root.file_name().map(|n| n == "target").unwrap_or(false) {
        (root.parent().unwrap_or(&root).to_path_buf(), root.clone())
    } else {
        (root.clone(), root.join("target"))
    };
    if !target.is_dir() {
        bail!("no target directory at {}", target.display());
    }
    let probe = workdir.join(probe);
    if !probe.is_file() {
        bail!("probe file not found: {}", probe.display());
    }
    for g in groups {
        if !GROUPS.iter().any(|(n, _)| n == g) {
            bail!(
                "unknown group '{g}'; known: {}",
                GROUPS.iter().map(|(n, _)| *n).collect::<Vec<_>>().join(", ")
            );
        }
    }

    eprintln!("ablate: measuring baseline ({baseline_runs} probe-touch rebuilds)...");
    let mut baseline = Vec::new();
    for i in 0..baseline_runs.max(1) {
        let t = timed_build(&workdir, &probe, command)?;
        eprintln!("  baseline run {}: {:.2} s", i + 1, t);
        baseline.push(t);
    }
    let mut sorted = baseline.clone();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let baseline_median = sorted[sorted.len() / 2];

    let mut results = Vec::new();
    for g in groups {
        let paths = resolve_group(&target, g);
        let (bytes, files) = measure(&paths);
        if bytes == 0 {
            eprintln!("ablate: group '{g}' matched nothing, skipping");
            continue;
        }
        eprintln!(
            "ablate: deleting group '{g}' ({} in {} files)...",
            human(bytes),
            files
        );
        delete(&target, &paths)?;
        match timed_build(&workdir, &probe, command) {
            Ok(rebuild) => {
                let recovery = timed_build(&workdir, &probe, command)?;
                let penalty = rebuild - baseline_median;
                eprintln!(
                    "  rebuild {:.2} s (penalty {:+.2} s), recovery {:.2} s",
                    rebuild, penalty, recovery
                );
                results.push(GroupResult {
                    group: g.clone(),
                    bytes_freed: bytes,
                    files_deleted: files,
                    build_failed: false,
                    failure: None,
                    rebuild_secs: Some(rebuild),
                    penalty_secs: Some(penalty),
                    recovery_secs: recovery,
                    penalty_secs_per_gib: Some(
                        penalty / (bytes as f64 / (1u64 << 30) as f64),
                    ),
                });
            }
            Err(e) => {
                let msg = e.to_string();
                let headline = msg
                    .lines()
                    .find(|l| l.contains("internal compiler error") || l.starts_with("error"))
                    .unwrap_or(msg.lines().next().unwrap_or("build failed"))
                    .chars()
                    .take(200)
                    .collect::<String>();
                eprintln!(
                    "  build FAILED after deleting '{g}' — group is UNSAFE to ablate.\n  {headline}\n  recovering (wiping incremental state)..."
                );
                // Known-good reset for corrupted incremental state, then rebuild.
                let inc = resolve_group(&target, "incremental");
                delete(&target, &inc)?;
                let recovery = timed_build(&workdir, &probe, command)
                    .context("recovery build failed even after wiping incremental state")?;
                eprintln!("  recovered in {:.2} s", recovery);
                results.push(GroupResult {
                    group: g.clone(),
                    bytes_freed: bytes,
                    files_deleted: files,
                    build_failed: true,
                    failure: Some(headline),
                    rebuild_secs: None,
                    penalty_secs: None,
                    recovery_secs: recovery,
                    penalty_secs_per_gib: None,
                });
                // Re-warm so the next group starts from a steady state.
                let _ = timed_build(&workdir, &probe, command)?;
            }
        }
    }

    let rep = AblateReport {
        probe: probe.display().to_string(),
        command: command.join(" "),
        baseline_runs: baseline,
        baseline_median_secs: baseline_median,
        results,
        notes: vec![
            "Groups align with rustc invalidation boundaries; deleting arbitrary file \
             subsets would not produce meaningful value data."
                .into(),
            "Each group's rebuild regenerates the deleted state, so later groups start \
             from a re-warmed cache. Penalties are relative to the probe-touch baseline."
                .into(),
            "All deletions are strictly under target/ and regenerable; sources are never \
             modified beyond the probe file's mtime."
                .into(),
            "Penalty reflects only the probe edit's rebuild path: deleted state belonging \
             to crates the probe does not rebuild is freed but not exercised, so \
             penalty-per-GiB understates the value of the probe-relevant portion. Use \
             varied probes (Phase 2 edit traces) for workload-level curves."
                .into(),
        ],
    };

    if json {
        println!("{}", serde_json::to_string_pretty(&rep)?);
    } else {
        print_human(&rep);
    }
    Ok(())
}

fn timed_build(workdir: &Path, probe: &Path, command: &[String]) -> Result<f64> {
    // Portable "touch": bump the probe's mtime so cargo sees it as changed.
    std::fs::File::options()
        .write(true)
        .open(probe)?
        .set_modified(SystemTime::now())?;
    let t0 = Instant::now();
    let out = Command::new(&command[0])
        .args(&command[1..])
        .current_dir(workdir)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .with_context(|| format!("running {:?}", command.join(" ")))?;
    let secs = t0.elapsed().as_secs_f64();
    if !out.status.success() {
        bail!(
            "build failed ({}):\n{}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(secs)
}

/// Profile dirs are the direct child directories of target/.
fn profile_dirs(target: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(target)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .map(|e| e.path())
        .collect()
}

fn resolve_group(target: &Path, group: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    match group {
        "incremental" | "build" | "fingerprint" => {
            let dir_name = match group {
                "incremental" => "incremental",
                "build" => "build",
                _ => ".fingerprint",
            };
            for p in profile_dirs(target) {
                let d = p.join(dir_name);
                if d.is_dir() {
                    out.push(d);
                }
            }
        }
        "query-cache" | "dep-graph" => {
            let file_name = match group {
                "query-cache" => "query-cache.bin",
                _ => "dep-graph.bin",
            };
            for p in profile_dirs(target) {
                let inc = p.join("incremental");
                if !inc.is_dir() {
                    continue;
                }
                for e in WalkDir::new(inc).into_iter().filter_map(|e| e.ok()) {
                    if e.file_type().is_file() && e.file_name() == file_name {
                        out.push(e.path().to_path_buf());
                    }
                }
            }
        }
        _ => {}
    }
    out
}

fn measure(paths: &[PathBuf]) -> (u64, u64) {
    let mut bytes = 0u64;
    let mut files = 0u64;
    for p in paths {
        if p.is_file() {
            bytes += p.metadata().map(|m| m.len()).unwrap_or(0);
            files += 1;
        } else {
            for e in WalkDir::new(p).into_iter().filter_map(|e| e.ok()) {
                if e.file_type().is_file() {
                    bytes += e.metadata().map(|m| m.len()).unwrap_or(0);
                    files += 1;
                }
            }
        }
    }
    (bytes, files)
}

fn delete(target: &Path, paths: &[PathBuf]) -> Result<()> {
    for p in paths {
        // Safety invariant: never delete anything outside target/.
        if !p.starts_with(target) {
            bail!("refusing to delete outside target/: {}", p.display());
        }
        if p.is_file() {
            std::fs::remove_file(p).with_context(|| format!("deleting {}", p.display()))?;
        } else if p.is_dir() {
            std::fs::remove_dir_all(p).with_context(|| format!("deleting {}", p.display()))?;
        }
    }
    Ok(())
}

fn print_human(r: &AblateReport) {
    println!("cargo-spore ablate — artifact-group value measurement");
    println!("command: {}", r.command);
    println!("probe:   {}", r.probe);
    println!(
        "baseline: {:.2} s median over {} probe-touch rebuilds ({})",
        r.baseline_median_secs,
        r.baseline_runs.len(),
        r.baseline_runs
            .iter()
            .map(|t| format!("{t:.2}"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    println!();
    println!(
        "{:<14} {:>11} {:>8} {:>10} {:>10} {:>10} {:>14}",
        "GROUP", "FREED", "FILES", "REBUILD", "PENALTY", "RECOVERY", "PENALTY/GiB"
    );
    for g in &r.results {
        if g.build_failed {
            println!(
                "{:<14} {:>11} {:>8}   BUILD FAILED — UNSAFE TO ABLATE ({})",
                g.group,
                human(g.bytes_freed),
                g.files_deleted,
                g.failure.as_deref().unwrap_or("unknown error")
            );
        } else {
            println!(
                "{:<14} {:>11} {:>8} {:>9.2}s {:>+9.2}s {:>9.2}s {:>12.1}s",
                g.group,
                human(g.bytes_freed),
                g.files_deleted,
                g.rebuild_secs.unwrap_or(f64::NAN),
                g.penalty_secs.unwrap_or(f64::NAN),
                g.recovery_secs,
                g.penalty_secs_per_gib.unwrap_or(f64::NAN)
            );
        }
    }
    println!("\nNOTES");
    for n in &r.notes {
        println!("  - {n}");
    }
}
