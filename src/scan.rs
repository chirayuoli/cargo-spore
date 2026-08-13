//! Single read-only walk of `target/`, aggregating everything the report needs.

use crate::fingerprint::{self, UnitInfo};
use anyhow::Result;
use serde::Serialize;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use walkdir::WalkDir;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Serialize)]
pub enum Category {
    Deps,
    Incremental,
    BuildScripts,
    Fingerprint,
    Examples,
    Doc,
    FinalArtifacts,
    Other,
}

impl Category {
    pub fn label(self) -> &'static str {
        match self {
            Category::Deps => "deps/ (libraries, metadata, test & bin executables)",
            Category::Incremental => "incremental/ (rustc incremental sessions)",
            Category::BuildScripts => "build/ (build scripts & outputs)",
            Category::Fingerprint => ".fingerprint/ (freshness metadata)",
            Category::Examples => "examples/",
            Category::Doc => "doc/ (rustdoc output)",
            Category::FinalArtifacts => "top-level artifacts",
            Category::Other => "other",
        }
    }
}

#[derive(Default, Clone, Serialize)]
pub struct Agg {
    pub bytes: u64,
    pub physical_bytes: u64,
    pub files: u64,
}

impl Agg {
    fn add(&mut self, size: u64, physical: u64) {
        self.bytes += size;
        self.physical_bytes += physical;
        self.files += 1;
    }
}

#[derive(Clone, Serialize)]
pub struct CompressEstimate {
    pub sampled_files: usize,
    pub sampled_bytes: u64,
    pub compressed_bytes: u64,
}

pub struct ScanResult {
    pub total: Agg,
    pub by_category: BTreeMap<Category, Agg>,
    /// Bytes per age bucket (see [`AGE_LABELS`]) per category.
    pub age_buckets: BTreeMap<Category, [u64; 5]>,
    pub deps_classes: BTreeMap<&'static str, Agg>,
    /// Trailing unit hash -> bytes of matching files in deps/.
    pub deps_by_hash: BTreeMap<String, u64>,
    /// Incremental crate dir -> (bytes, session dir names).
    pub incremental: BTreeMap<String, (u64, BTreeSet<String>)>,
    pub units: Vec<UnitInfo>,
    pub compress: BTreeMap<Category, CompressEstimate>,
    pub now: SystemTime,
}

pub const AGE_LABELS: [&str; 5] = ["<1 day", "1–7 days", "7–30 days", "30–90 days", ">90 days"];

pub fn scan(target: &Path, sample: usize) -> Result<ScanResult> {
    let now = SystemTime::now();
    let mut total = Agg::default();
    let mut by_category: BTreeMap<Category, Agg> = BTreeMap::new();
    let mut age_buckets: BTreeMap<Category, [u64; 5]> = BTreeMap::new();
    let mut deps_classes: BTreeMap<&'static str, Agg> = BTreeMap::new();
    let mut deps_by_hash: BTreeMap<String, u64> = BTreeMap::new();
    let mut incremental: BTreeMap<String, (u64, BTreeSet<String>)> = BTreeMap::new();
    let mut fingerprint_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    let mut heaps: BTreeMap<Category, BinaryHeap<Reverse<(u64, PathBuf)>>> = BTreeMap::new();

    for entry in WalkDir::new(target).into_iter().filter_map(|e| e.ok()) {
        if !entry.file_type().is_file() {
            continue;
        }
        let Ok(md) = entry.metadata() else { continue };
        let size = md.len();
        let physical = physical_size(&md).unwrap_or(size);
        let rel = entry.path().strip_prefix(target).unwrap_or(entry.path());
        let cat = categorize(rel);

        total.add(size, physical);
        by_category.entry(cat).or_default().add(size, physical);
        let bucket = age_bucket(now, md.modified().ok());
        age_buckets.entry(cat).or_insert([0u64; 5])[bucket] += size;

        match cat {
            Category::Deps => {
                deps_classes.entry(deps_class(rel)).or_default().add(size, physical);
                if let Some(stem) = rel.file_stem().and_then(|s| s.to_str()) {
                    if let Some(h) = fingerprint::trailing_hash(stem) {
                        *deps_by_hash.entry(h).or_default() += size;
                    }
                }
            }
            Category::Incremental => {
                if let Some((krate, session)) = incremental_group(rel) {
                    let e = incremental.entry(krate).or_default();
                    e.0 += size;
                    if let Some(s) = session {
                        e.1.insert(s);
                    }
                }
            }
            Category::Fingerprint => {
                if let Some(d) = fingerprint_unit_dir(entry.path()) {
                    fingerprint_dirs.insert(d);
                }
            }
            _ => {}
        }

        if sample > 0 {
            let heap = heaps.entry(cat).or_default();
            heap.push(Reverse((size, entry.path().to_path_buf())));
            if heap.len() > sample {
                heap.pop();
            }
        }
    }

    let units: Vec<UnitInfo> = fingerprint_dirs.iter().map(|d| fingerprint::scan_unit(d)).collect();

    let mut compress = BTreeMap::new();
    for (cat, heap) in heaps {
        let paths: Vec<PathBuf> = heap.into_iter().map(|Reverse((_, p))| p).collect();
        let est = estimate_compression(&paths);
        if est.sampled_bytes > 0 {
            compress.insert(cat, est);
        }
    }

    Ok(ScanResult {
        total,
        by_category,
        age_buckets,
        deps_classes,
        deps_by_hash,
        incremental,
        units,
        compress,
        now,
    })
}

pub fn categorize(rel: &Path) -> Category {
    for c in rel.components() {
        match c.as_os_str().to_str() {
            Some("deps") => return Category::Deps,
            Some("incremental") => return Category::Incremental,
            Some("build") => return Category::BuildScripts,
            Some(".fingerprint") => return Category::Fingerprint,
            Some("examples") => return Category::Examples,
            Some("doc") => return Category::Doc,
            _ => {}
        }
    }
    if rel.components().count() <= 2 {
        Category::FinalArtifacts
    } else {
        Category::Other
    }
}

fn deps_class(rel: &Path) -> &'static str {
    match rel.extension().and_then(|e| e.to_str()) {
        Some("rlib") => "rlib (compiled libraries)",
        Some("rmeta") => "rmeta (crate metadata)",
        Some("d") => "dep-info",
        Some("so") | Some("dylib") | Some("dll") => "dylib / proc-macro",
        Some("o") => "object files",
        Some("exe") | None => "executables (bins & tests)",
        _ => "other",
    }
}

/// `incremental/<crate>/<session>/<file>` -> (crate, Some(session));
/// files directly under the crate dir (e.g. `s-*.lock`) get no session.
fn incremental_group(rel: &Path) -> Option<(String, Option<String>)> {
    let comps: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    let idx = comps.iter().position(|c| c == "incremental")?;
    let krate = comps.get(idx + 1)?.clone();
    let session = if comps.len() > idx + 3 {
        Some(comps[idx + 2].clone())
    } else {
        None
    };
    Some((krate, session))
}

fn fingerprint_unit_dir(p: &Path) -> Option<PathBuf> {
    let comps: Vec<_> = p.components().collect();
    let idx = comps.iter().position(|c| c.as_os_str() == ".fingerprint")?;
    if comps.len() > idx + 2 {
        Some(comps[..=idx + 1].iter().map(|c| c.as_os_str()).collect())
    } else {
        None
    }
}

pub fn age_bucket(now: SystemTime, mtime: Option<SystemTime>) -> usize {
    let days = mtime
        .and_then(|m| now.duration_since(m).ok())
        .map(|d| d.as_secs() / 86_400)
        .unwrap_or(u64::MAX);
    match days {
        0 => 0,
        1..=6 => 1,
        7..=29 => 2,
        30..=89 => 3,
        _ => 4,
    }
}

#[cfg(unix)]
fn physical_size(md: &std::fs::Metadata) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    Some(md.blocks() * 512)
}

#[cfg(not(unix))]
fn physical_size(_md: &std::fs::Metadata) -> Option<u64> {
    None
}

/// LZ4-compress up to 1 MiB of each sampled file; a fast lower bound on
/// compressibility (zstd typically does better).
fn estimate_compression(paths: &[PathBuf]) -> CompressEstimate {
    const CAP: usize = 1 << 20;
    let mut est = CompressEstimate {
        sampled_files: 0,
        sampled_bytes: 0,
        compressed_bytes: 0,
    };
    let mut buf = vec![0u8; CAP];
    for p in paths {
        let Ok(mut f) = std::fs::File::open(p) else { continue };
        let mut read = 0usize;
        loop {
            match std::io::Read::read(&mut f, &mut buf[read..]) {
                Ok(0) => break,
                Ok(n) => {
                    read += n;
                    if read == CAP {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        if read == 0 {
            continue;
        }
        let comp = lz4_flex::compress(&buf[..read]);
        est.sampled_files += 1;
        est.sampled_bytes += read as u64;
        est.compressed_bytes += comp.len() as u64;
    }
    est
}
