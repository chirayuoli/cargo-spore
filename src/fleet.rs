//! `fleet`: manage build state across MULTIPLE workspaces at once.
//!
//! Discovers Cargo projects under a root, reports each one's build-state
//! size, last build activity, and sleep status; optionally consolidates
//! every workspace idle for N+ days (the "secondary project" story from the
//! proposal: sleep what you're not working on) or wakes everything.

use crate::consolidate;
use crate::report::human;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use walkdir::WalkDir;

struct Project {
    dir: PathBuf,
    name: String,
    state: State,
}

enum State {
    /// target/ present: (bytes, days since last build activity if known)
    Active(u64, Option<u64>),
    /// spore-sleep.spore present: archive bytes
    Sleeping(u64),
    NoBuildState,
}

pub fn run(
    root: &Path,
    sleep_idle_days: Option<u64>,
    drop_incremental: bool,
    rehydrate_all: bool,
) -> Result<()> {
    let root = root
        .canonicalize()
        .with_context(|| format!("path not found: {}", root.display()))?;

    // Project roots: dirs with Cargo.toml whose ancestors (within root) are
    // not themselves projects — workspace members share the root's target/.
    let mut candidates: Vec<PathBuf> = WalkDir::new(&root)
        .max_depth(4)
        .into_iter()
        .filter_entry(|e| e.file_name() != "target" && e.file_name() != ".git")
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file() && e.file_name() == "Cargo.toml")
        .filter_map(|e| e.path().parent().map(Path::to_path_buf))
        .collect();
    // Sort so ancestors precede descendants regardless of readdir order,
    // then keep only outermost project roots (members share the root target).
    candidates.sort();
    let mut roots: Vec<PathBuf> = Vec::new();
    for dir in candidates {
        if !roots.iter().any(|r| dir.starts_with(r) && dir != *r) {
            roots.push(dir);
        }
    }
    if roots.is_empty() {
        println!("no Cargo projects found under {}", root.display());
        return Ok(());
    }

    let now = SystemTime::now();
    let mut projects: Vec<Project> = roots
        .into_iter()
        .map(|dir| {
            let name = dir
                .strip_prefix(&root)
                .ok()
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|| {
                    dir.file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| dir.display().to_string())
                });
            let target = dir.join("target");
            let archive = target.join("spore-sleep.spore");
            let state = if archive.is_file() {
                State::Sleeping(archive.metadata().map(|m| m.len()).unwrap_or(0))
            } else if target.is_dir() {
                let (bytes, last_use) = survey_target(&target, now);
                State::Active(bytes, last_use)
            } else {
                State::NoBuildState
            };
            Project { dir, name, state }
        })
        .collect();
    projects.sort_by_key(|p| match p.state {
        State::Active(b, _) => std::cmp::Reverse(b),
        State::Sleeping(b) => std::cmp::Reverse(b),
        State::NoBuildState => std::cmp::Reverse(0),
    });

    println!("cargo-spore fleet — {} project(s) under {}", projects.len(), root.display());
    println!();
    let mut total_active = 0u64;
    let mut total_sleeping = 0u64;
    for p in &projects {
        match &p.state {
            State::Active(bytes, last) => {
                total_active += bytes;
                let age = last
                    .map(|d| format!("{d}d ago"))
                    .unwrap_or_else(|| "unknown".into());
                println!(
                    "  {:<28} ACTIVE    {:>10}   last build {}",
                    p.name,
                    human(*bytes),
                    age
                );
            }
            State::Sleeping(bytes) => {
                total_sleeping += bytes;
                println!("  {:<28} SLEEPING  {:>10}   (archive)", p.name, human(*bytes));
            }
            State::NoBuildState => {
                println!("  {:<28} no build state", p.name);
            }
        }
    }
    println!();
    println!(
        "  total: {} active + {} sleeping",
        human(total_active),
        human(total_sleeping)
    );

    if rehydrate_all {
        for p in &projects {
            if matches!(p.state, State::Sleeping(_)) {
                println!("\nfleet: waking {} ...", p.name);
                consolidate::rehydrate(&p.dir)?;
            }
        }
        return Ok(());
    }

    if let Some(days) = sleep_idle_days {
        let mut slept = 0u32;
        for p in &mut projects {
            if let State::Active(_, last) = p.state {
                let idle = last.map(|d| d >= days).unwrap_or(false);
                if idle {
                    println!("\nfleet: sleeping {} (idle {}+ days) ...", p.name, days);
                    consolidate::consolidate(&p.dir, drop_incremental, false)?;
                    slept += 1;
                }
            }
        }
        if slept == 0 {
            println!("\nfleet: no workspace idle for {days}+ days; nothing to sleep");
        }
    }
    Ok(())
}

/// Total bytes under target/, and days since the newest invoked.timestamp
/// (build participation signal; falls back to None when absent).
fn survey_target(target: &Path, now: SystemTime) -> (u64, Option<u64>) {
    let mut bytes = 0u64;
    let mut newest: Option<SystemTime> = None;
    for e in WalkDir::new(target).into_iter().filter_map(|e| e.ok()) {
        if !e.file_type().is_file() {
            continue;
        }
        let Ok(md) = e.metadata() else { continue };
        bytes += md.len();
        if e.file_name() == "invoked.timestamp" {
            if let Ok(m) = md.modified() {
                newest = Some(newest.map_or(m, |n| n.max(m)));
            }
        }
    }
    let days = newest
        .and_then(|m| now.duration_since(m).ok())
        .map(|d| d.as_secs() / 86_400);
    (bytes, days)
}
