//! Turns a `ScanResult` into the report structure and renders it.

use crate::fingerprint::unix_secs;
use crate::scan::{ScanResult, AGE_LABELS};
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Serialize)]
pub struct Report {
    pub generated_unix: u64,
    pub total_bytes: u64,
    pub total_physical_bytes: u64,
    pub total_files: u64,
    pub categories: Vec<CategoryRow>,
    pub deps_classes: Vec<ClassRow>,
    pub incremental_crates: Vec<IncrRow>,
    pub age_distribution: Vec<AgeRow>,
    pub toolchain_cohorts: Vec<CohortRow>,
    pub stale: StaleSummary,
    pub compressibility: Vec<CompressRow>,
    pub notes: Vec<String>,
}

#[derive(Serialize)]
pub struct CategoryRow {
    pub category: String,
    pub bytes: u64,
    pub physical_bytes: u64,
    pub files: u64,
    pub percent: f64,
}

#[derive(Serialize)]
pub struct ClassRow {
    pub class: String,
    pub bytes: u64,
    pub files: u64,
    pub percent_of_deps: f64,
}

#[derive(Serialize)]
pub struct IncrRow {
    pub crate_dir: String,
    pub bytes: u64,
    pub sessions: u64,
}

#[derive(Serialize)]
pub struct AgeRow {
    pub category: String,
    pub bucket_bytes: [u64; 5],
}

#[derive(Serialize)]
pub struct CohortRow {
    pub rustc_hash: String,
    pub units: u64,
    pub newest_use_days: Option<u64>,
    pub fingerprint_bytes: u64,
    pub deps_bytes: u64,
    pub likely_superseded: bool,
}

#[derive(Serialize)]
pub struct StaleSummary {
    pub threshold_days: u64,
    pub units: u64,
    pub fingerprint_bytes: u64,
    pub deps_bytes: u64,
    pub top: Vec<StaleUnit>,
}

#[derive(Serialize)]
pub struct StaleUnit {
    pub name: String,
    pub days_since_use: u64,
    pub fingerprint_bytes: u64,
    pub deps_bytes: u64,
}

#[derive(Serialize)]
pub struct CompressRow {
    pub category: String,
    pub sampled_files: u64,
    pub sampled_bytes: u64,
    pub lz4_ratio: f64,
    pub projected_savings_bytes: u64,
}

pub fn build(s: ScanResult, stale_days: u64) -> Report {
    let now_unix = unix_secs(s.now).unwrap_or(0);
    let total = s.total.bytes.max(1);

    let mut categories: Vec<CategoryRow> = s
        .by_category
        .iter()
        .map(|(c, a)| CategoryRow {
            category: c.label().to_string(),
            bytes: a.bytes,
            physical_bytes: a.physical_bytes,
            files: a.files,
            percent: a.bytes as f64 * 100.0 / total as f64,
        })
        .collect();
    categories.sort_by_key(|r| std::cmp::Reverse(r.bytes));

    let deps_total = s.deps_classes.values().map(|a| a.bytes).sum::<u64>().max(1);
    let mut deps_classes: Vec<ClassRow> = s
        .deps_classes
        .iter()
        .map(|(k, a)| ClassRow {
            class: k.to_string(),
            bytes: a.bytes,
            files: a.files,
            percent_of_deps: a.bytes as f64 * 100.0 / deps_total as f64,
        })
        .collect();
    deps_classes.sort_by_key(|r| std::cmp::Reverse(r.bytes));

    let mut incremental_crates: Vec<IncrRow> = s
        .incremental
        .iter()
        .map(|(k, (b, sessions))| IncrRow {
            crate_dir: k.clone(),
            bytes: *b,
            sessions: sessions.len() as u64,
        })
        .collect();
    incremental_crates.sort_by_key(|r| std::cmp::Reverse(r.bytes));
    incremental_crates.truncate(15);

    let age_distribution: Vec<AgeRow> = s
        .age_buckets
        .iter()
        .map(|(c, b)| AgeRow {
            category: c.label().to_string(),
            bucket_bytes: *b,
        })
        .collect();

    // Toolchain/config cohorts, grouped by the fingerprint's opaque rustc hash.
    struct CohortAcc {
        units: u64,
        newest_days: Option<u64>,
        fp_bytes: u64,
        deps_bytes: u64,
    }
    let mut cohorts: BTreeMap<String, CohortAcc> = BTreeMap::new();
    for u in &s.units {
        let key = u
            .rustc_hash
            .map(|h| format!("{h:016x}"))
            .unwrap_or_else(|| "unknown".into());
        let days = u.invoked_unix.map(|t| now_unix.saturating_sub(t) / 86_400);
        let dep_b = u
            .hash
            .as_ref()
            .and_then(|h| s.deps_by_hash.get(h))
            .copied()
            .unwrap_or(0);
        let acc = cohorts.entry(key).or_insert(CohortAcc {
            units: 0,
            newest_days: None,
            fp_bytes: 0,
            deps_bytes: 0,
        });
        acc.units += 1;
        acc.fp_bytes += u.dir_bytes;
        acc.deps_bytes += dep_b;
        acc.newest_days = match (acc.newest_days, days) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
    }
    let global_newest = cohorts.values().filter_map(|c| c.newest_days).min();
    let multi = cohorts.len() > 1;
    let mut toolchain_cohorts: Vec<CohortRow> = cohorts
        .into_iter()
        .map(|(k, c)| CohortRow {
            rustc_hash: k,
            units: c.units,
            newest_use_days: c.newest_days,
            fingerprint_bytes: c.fp_bytes,
            deps_bytes: c.deps_bytes,
            likely_superseded: multi
                && matches!((c.newest_days, global_newest), (Some(a), Some(g)) if a > g),
        })
        .collect();
    toolchain_cohorts.sort_by_key(|r| r.newest_use_days.unwrap_or(u64::MAX));

    let mut stale_units: Vec<StaleUnit> = s
        .units
        .iter()
        .filter_map(|u| {
            let t = u.invoked_unix?;
            let days = now_unix.saturating_sub(t) / 86_400;
            if days < stale_days {
                return None;
            }
            Some(StaleUnit {
                name: u.name.clone(),
                days_since_use: days,
                fingerprint_bytes: u.dir_bytes,
                deps_bytes: u
                    .hash
                    .as_ref()
                    .and_then(|h| s.deps_by_hash.get(h))
                    .copied()
                    .unwrap_or(0),
            })
        })
        .collect();
    stale_units.sort_by_key(|u| std::cmp::Reverse(u.deps_bytes + u.fingerprint_bytes));
    let stale = StaleSummary {
        threshold_days: stale_days,
        units: stale_units.len() as u64,
        fingerprint_bytes: stale_units.iter().map(|u| u.fingerprint_bytes).sum(),
        deps_bytes: stale_units.iter().map(|u| u.deps_bytes).sum(),
        top: stale_units.into_iter().take(10).collect(),
    };

    let compressibility: Vec<CompressRow> = s
        .compress
        .iter()
        .map(|(cat, e)| {
            let ratio = e.compressed_bytes as f64 / e.sampled_bytes as f64;
            let cat_bytes = s.by_category.get(cat).map(|a| a.bytes).unwrap_or(0);
            CompressRow {
                category: cat.label().to_string(),
                sampled_files: e.sampled_files as u64,
                sampled_bytes: e.sampled_bytes,
                lz4_ratio: ratio,
                projected_savings_bytes: (cat_bytes as f64 * (1.0 - ratio)).max(0.0) as u64,
            }
        })
        .collect();

    let notes = vec![
        "This tool is read-only: it never deletes or modifies build state.".into(),
        "Liveness is observational (fingerprint invoked.timestamp mtimes). Run a \
         normal build immediately before inspecting for the most accurate live-set signal."
            .into(),
        "The unit→deps association joins on the trailing filename hash and is heuristic: \
         Cargo's fingerprint and extra-filename hashes are internal and not guaranteed to \
         match, and dylibs/some units are not hash-isolated."
            .into(),
        "Compressibility is LZ4 on sampled file heads — a fast lower bound; zstd \
         typically achieves better ratios."
            .into(),
        "Sizes are logical; physical (allocated) sizes are shown in the summary where \
         available."
            .into(),
    ];

    Report {
        generated_unix: now_unix,
        total_bytes: s.total.bytes,
        total_physical_bytes: s.total.physical_bytes,
        total_files: s.total.files,
        categories,
        deps_classes,
        incremental_crates,
        age_distribution,
        toolchain_cohorts,
        stale,
        compressibility,
        notes,
    }
}

pub fn print_human(r: &Report, target: &Path) {
    println!("cargo-spore inspect — read-only build-state analysis");
    println!("target: {}", target.display());
    println!();
    println!(
        "Total build state: {} logical / {} physical, {} files",
        human(r.total_bytes),
        human(r.total_physical_bytes),
        r.total_files
    );

    println!("\nBY CATEGORY");
    for c in &r.categories {
        println!(
            "  {:<52} {:>10}  {:>5.1}%  {:>7} files",
            c.category,
            human(c.bytes),
            c.percent,
            c.files
        );
    }

    if !r.deps_classes.is_empty() {
        println!("\nDEPS BREAKDOWN");
        for c in &r.deps_classes {
            println!(
                "  {:<52} {:>10}  {:>5.1}%  {:>7} files",
                c.class,
                human(c.bytes),
                c.percent_of_deps,
                c.files
            );
        }
    }

    if !r.incremental_crates.is_empty() {
        println!("\nINCREMENTAL STATE (top crates)");
        for i in &r.incremental_crates {
            println!(
                "  {:<52} {:>10}  {:>3} session(s)",
                i.crate_dir,
                human(i.bytes),
                i.sessions
            );
        }
    }

    let mut bucket_totals = [0u64; 5];
    for row in &r.age_distribution {
        for (i, b) in row.bucket_bytes.iter().enumerate() {
            bucket_totals[i] += b;
        }
    }
    println!("\nAGE OF BYTES (by mtime)");
    for (label, bytes) in AGE_LABELS.iter().zip(bucket_totals.iter()) {
        let pct = *bytes as f64 * 100.0 / r.total_bytes.max(1) as f64;
        println!("  {:<12} {:>10}  {:>5.1}%", label, human(*bytes), pct);
    }

    if !r.toolchain_cohorts.is_empty() {
        println!("\nTOOLCHAIN/CONFIG COHORTS (by fingerprint rustc hash)");
        for c in &r.toolchain_cohorts {
            let age = c
                .newest_use_days
                .map(|d| format!("{d}d ago"))
                .unwrap_or_else(|| "unknown".into());
            let flag = if c.likely_superseded {
                "  [likely superseded]"
            } else {
                ""
            };
            println!(
                "  rustc {:<18} {:>5} units  last used {:>9}  ~{} deps{}",
                &c.rustc_hash[..c.rustc_hash.len().min(16)],
                c.units,
                age,
                human(c.deps_bytes),
                flag
            );
        }
    }

    println!("\nSTALE UNITS (no build participation in {}+ days)", r.stale.threshold_days);
    if r.stale.units == 0 {
        println!("  none");
    } else {
        println!(
            "  {} units, ~{} in deps/ + {} fingerprint metadata (heuristic)",
            r.stale.units,
            human(r.stale.deps_bytes),
            human(r.stale.fingerprint_bytes)
        );
        for u in &r.stale.top {
            println!(
                "    {:<48} {:>5}d  ~{}",
                u.name,
                u.days_since_use,
                human(u.deps_bytes + u.fingerprint_bytes)
            );
        }
    }

    if !r.compressibility.is_empty() {
        println!("\nCOMPRESSIBILITY (LZ4 lower bound, sampled)");
        for c in &r.compressibility {
            println!(
                "  {:<52} ratio {:.2}  → projected savings ~{}",
                c.category,
                c.lz4_ratio,
                human(c.projected_savings_bytes)
            );
        }
    }

    println!("\nNOTES");
    for n in &r.notes {
        println!("  - {n}");
    }
}

pub fn human(b: u64) -> String {
    const U: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < 4 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{b} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}
