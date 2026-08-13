//! `observe`: snapshot the target dir, run one build command, snapshot again,
//! and report exactly which units participated (Phase 1's unprivileged tier).
//!
//! Participation is unit-level via `.fingerprint/*/invoked.timestamp`, which
//! Cargo refreshes for every unit taking part in a build. File-level diffs
//! capture writes; reads are not observable without privileged OS tracing.

use crate::fingerprint::trailing_hash;
use crate::report::human;
use crate::scan::{categorize, Category};
use anyhow::{Context, Result};
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Instant, UNIX_EPOCH};
use walkdir::WalkDir;

#[derive(Default)]
pub struct Snapshot {
    /// rel path -> (size, mtime nanos)
    files: BTreeMap<PathBuf, (u64, u128)>,
    /// fingerprint unit dir name -> invoked.timestamp mtime nanos
    units: BTreeMap<String, u128>,
    /// trailing unit hash -> bytes in deps/
    deps_by_hash: BTreeMap<String, u64>,
}

#[derive(Serialize)]
pub struct ObserveReport {
    pub command: String,
    pub exit_code: Option<i32>,
    pub wall_secs: f64,
    pub units_total: u64,
    pub units_participated: u64,
    pub live_deps_bytes: u64,
    pub dormant_units: u64,
    pub dormant_deps_bytes: u64,
    pub files_created: u64,
    pub bytes_created: u64,
    pub files_modified: u64,
    pub bytes_modified: u64,
    pub files_deleted: u64,
    pub untouched_bytes: u64,
    pub untouched_percent: f64,
    pub touched_by_category: Vec<CatBytes>,
    pub rustc_invocations: u64,
    pub rustc_total_ms: u64,
    pub rustc_per_crate: Vec<CrateCost>,
    pub notes: Vec<String>,
}

#[derive(Serialize)]
pub struct CatBytes {
    pub category: String,
    pub bytes: u64,
}

#[derive(Serialize)]
pub struct CrateCost {
    pub crate_name: String,
    pub wall_ms: u64,
    pub invocations: u32,
}

pub fn run(root: &Path, command: &[String], trace: bool, json: bool) -> Result<()> {
    let root = root
        .canonicalize()
        .with_context(|| format!("path not found: {}", root.display()))?;
    let (workdir, target) = if root.file_name().map(|n| n == "target").unwrap_or(false) {
        (root.parent().unwrap_or(&root).to_path_buf(), root.clone())
    } else {
        (root.clone(), root.join("target"))
    };

    let before = take(&target);

    let log = std::env::temp_dir().join(format!("cargo-spore-trace-{}.jsonl", std::process::id()));
    let _ = std::fs::remove_file(&log);

    let t0 = Instant::now();
    let mut cmd = Command::new(&command[0]);
    cmd.args(&command[1..]).current_dir(&workdir);
    if trace {
        cmd.env("RUSTC_WRAPPER", std::env::current_exe()?);
        cmd.env("SPORE_TRACE_LOG", &log);
    }
    let status = cmd
        .status()
        .with_context(|| format!("running {:?}", command.join(" ")))?;
    let wall_secs = t0.elapsed().as_secs_f64();

    let after = take(&target);

    let mut per_crate: BTreeMap<String, (u64, u32)> = BTreeMap::new();
    if trace {
        if let Ok(text) = std::fs::read_to_string(&log) {
            for line in text.lines() {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(line) {
                    if let (Some(n), Some(ms)) = (
                        v.get("crate_name").and_then(|x| x.as_str()),
                        v.get("wall_ms").and_then(|x| x.as_u64()),
                    ) {
                        let e = per_crate.entry(n.to_string()).or_default();
                        e.0 += ms;
                        e.1 += 1;
                    }
                }
            }
        }
        let _ = std::fs::remove_file(&log);
    }

    let rep = build_report(
        &before,
        &after,
        command.join(" "),
        status.code(),
        wall_secs,
        per_crate,
        trace,
    );

    if json {
        println!("{}", serde_json::to_string_pretty(&rep)?);
    } else {
        print_human(&rep);
    }
    Ok(())
}

fn take(target: &Path) -> Snapshot {
    let mut s = Snapshot::default();
    if !target.is_dir() {
        return s;
    }
    for entry in WalkDir::new(target).into_iter().filter_map(|e| e.ok()) {
        if !entry.file_type().is_file() {
            continue;
        }
        let Ok(md) = entry.metadata() else { continue };
        let nanos = md
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let rel = entry.path().strip_prefix(target).unwrap_or(entry.path());
        s.files.insert(rel.to_path_buf(), (md.len(), nanos));

        let in_fingerprint = rel.components().any(|c| c.as_os_str() == ".fingerprint");
        if in_fingerprint && entry.file_name() == "invoked.timestamp" {
            if let Some(unit) = entry
                .path()
                .parent()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned())
            {
                s.units.insert(unit, nanos);
            }
        }

        if categorize(rel) == Category::Deps {
            if let Some(h) = rel
                .file_stem()
                .and_then(|x| x.to_str())
                .and_then(trailing_hash)
            {
                *s.deps_by_hash.entry(h).or_default() += md.len();
            }
        }
    }
    s
}

fn build_report(
    before: &Snapshot,
    after: &Snapshot,
    command: String,
    exit_code: Option<i32>,
    wall_secs: f64,
    per_crate: BTreeMap<String, (u64, u32)>,
    trace: bool,
) -> ObserveReport {
    let mut units_participated = 0u64;
    let mut live_deps_bytes = 0u64;
    let mut dormant_units = 0u64;
    let mut dormant_deps_bytes = 0u64;
    for (name, nanos) in &after.units {
        let deps_b = trailing_hash(name)
            .and_then(|h| after.deps_by_hash.get(&h))
            .copied()
            .unwrap_or(0);
        let participated = match before.units.get(name) {
            None => true,
            Some(old) => nanos > old,
        };
        if participated {
            units_participated += 1;
            live_deps_bytes += deps_b;
        } else {
            dormant_units += 1;
            dormant_deps_bytes += deps_b;
        }
    }

    let mut files_created = 0u64;
    let mut bytes_created = 0u64;
    let mut files_modified = 0u64;
    let mut bytes_modified = 0u64;
    let mut untouched_bytes = 0u64;
    let mut touched: BTreeMap<Category, u64> = BTreeMap::new();
    for (rel, (size, nanos)) in &after.files {
        match before.files.get(rel) {
            None => {
                files_created += 1;
                bytes_created += size;
                *touched.entry(categorize(rel)).or_default() += size;
            }
            Some((osize, onanos)) if nanos != onanos || size != osize => {
                files_modified += 1;
                bytes_modified += size;
                *touched.entry(categorize(rel)).or_default() += size;
            }
            Some(_) => untouched_bytes += size,
        }
    }
    let files_deleted = before
        .files
        .keys()
        .filter(|k| !after.files.contains_key(*k))
        .count() as u64;

    let before_total: u64 = before.files.values().map(|(s, _)| s).sum();
    let untouched_percent = untouched_bytes as f64 * 100.0 / before_total.max(1) as f64;

    let mut touched_by_category: Vec<CatBytes> = touched
        .into_iter()
        .map(|(c, b)| CatBytes {
            category: c.label().to_string(),
            bytes: b,
        })
        .collect();
    touched_by_category.sort_by_key(|r| std::cmp::Reverse(r.bytes));

    let rustc_invocations: u64 = per_crate.values().map(|(_, c)| *c as u64).sum();
    let rustc_total_ms: u64 = per_crate.values().map(|(ms, _)| ms).sum();
    let mut rustc_per_crate: Vec<CrateCost> = per_crate
        .into_iter()
        .map(|(k, (ms, c))| CrateCost {
            crate_name: k,
            wall_ms: ms,
            invocations: c,
        })
        .collect();
    rustc_per_crate.sort_by_key(|r| std::cmp::Reverse(r.wall_ms));

    let mut notes = vec![
        "Participation is unit-level via invoked.timestamp: a participating unit read its \
         inputs. File-level diffs capture writes only — reads of untouched files are not \
         observable without privileged OS tracing."
            .into(),
        "The unit→deps byte attribution joins on the trailing filename hash (heuristic)."
            .into(),
    ];
    if trace {
        notes.push(
            "RUSTC_WRAPPER was set for this run; if that differs from your normal \
             configuration, Cargo may rebuild more than an ordinary warm build."
                .into(),
        );
    }

    ObserveReport {
        command,
        exit_code,
        wall_secs,
        units_total: after.units.len() as u64,
        units_participated,
        live_deps_bytes,
        dormant_units,
        dormant_deps_bytes,
        files_created,
        bytes_created,
        files_modified,
        bytes_modified,
        files_deleted,
        untouched_bytes,
        untouched_percent,
        touched_by_category,
        rustc_invocations,
        rustc_total_ms,
        rustc_per_crate,
        notes,
    }
}

fn print_human(r: &ObserveReport) {
    println!("cargo-spore observe — build participation report");
    println!(
        "command: {}   (exit: {})",
        r.command,
        r.exit_code.map(|c| c.to_string()).unwrap_or_else(|| "?".into())
    );
    println!("wall time: {:.2} s", r.wall_secs);

    println!("\nUNITS (fingerprint invoked.timestamp)");
    println!("  participated: {} / {}", r.units_participated, r.units_total);
    println!("  live deps bytes (heuristic):    {}", human(r.live_deps_bytes));
    println!(
        "  dormant units: {} (~{} in deps/)",
        r.dormant_units,
        human(r.dormant_deps_bytes)
    );

    println!("\nFILES IN target/");
    println!("  created:  {:>6} files  {}", r.files_created, human(r.bytes_created));
    println!("  modified: {:>6} files  {}", r.files_modified, human(r.bytes_modified));
    println!("  deleted:  {:>6} files", r.files_deleted);
    println!(
        "  untouched: {} ({:.1}% of pre-build bytes)",
        human(r.untouched_bytes),
        r.untouched_percent
    );

    if !r.touched_by_category.is_empty() {
        println!("\nTOUCHED BYTES BY CATEGORY");
        for c in &r.touched_by_category {
            println!("  {:<52} {:>10}", c.category, human(c.bytes));
        }
    }

    if r.rustc_invocations > 0 {
        println!(
            "\nRUSTC WALL TIME PER CRATE ({} invocations, {:.1} s total)",
            r.rustc_invocations,
            r.rustc_total_ms as f64 / 1000.0
        );
        for c in r.rustc_per_crate.iter().take(12) {
            println!(
                "  {:<40} {:>8.2} s  ({} invocation{})",
                c.crate_name,
                c.wall_ms as f64 / 1000.0,
                c.invocations,
                if c.invocations == 1 { "" } else { "s" }
            );
        }
    }

    println!("\nNOTES");
    for n in &r.notes {
        println!("  - {n}");
    }
}
