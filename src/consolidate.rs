//! `consolidate` / `rehydrate`: the sleep/wake archive engine.
//!
//! Format SPORE4, an LZ4-frame stream:
//!   magic  b"SPORE4\n"
//!   entry  u32 path_len, path bytes (UTF-8, relative, validated on restore),
//!          u8 kind (0 = regular file, 1 = symlink)
//!          kind 0: u64 size, u32 mode, u64 mtime_nanos, payload
//!          kind 1: u32 target_len, link target bytes
//!
//! Safety properties (each one paid for by a real incident or review finding):
//! - Whole directories only — rustc incremental session dirs are atomic;
//!   partial contents can ICE the compiler.
//! - Modes and mtimes survive exactly: build scripts break without the
//!   execute bit, and cargo's freshness checks compare mtimes.
//! - The archive is written as *.partial, synced, then renamed — a killed
//!   sleep never leaves a plausible-looking truncated archive, and the
//!   originals are deleted only after the rename.
//! - Restored files are written as *.spore-tmp then renamed — a killed wake
//!   never leaves torn files hiding behind the skip-existing check.
//! - Restore rejects absolute paths and any `..`/root component: archives
//!   from untrusted repositories must not write outside target/.
//! - A `.spore-lock` flock serializes sleep/wake across processes, and
//!   consolidate refuses to run while cargo holds a profile `.cargo-lock`.
//! - Restore never overwrites an existing file: newer truth wins.

use crate::report::human;
use anyhow::{bail, Context, Result};
use lz4_flex::frame::{FrameDecoder, FrameEncoder};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::Instant;
use walkdir::WalkDir;

const MAGIC: &[u8] = b"SPORE4\n";
const ARCHIVE_NAME: &str = "spore-sleep.spore";
const KIND_FILE: u8 = 0;
const KIND_SYMLINK: u8 = 1;

pub fn consolidate(root: &Path, drop_incremental: bool, drop_examples: bool) -> Result<()> {
    let target = resolve_target(root)?;
    let archive_path = target.join(ARCHIVE_NAME);
    if archive_path.exists() {
        bail!(
            "archive already exists: {} — rehydrate first",
            archive_path.display()
        );
    }

    let profiles: Vec<PathBuf> = std::fs::read_dir(&target)?
        .flatten()
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .map(|e| e.path())
        .collect();
    if profiles.is_empty() {
        bail!("no profile directories under {}", target.display());
    }
    for p in &profiles {
        if cargo_build_in_progress(p) {
            bail!(
                "a cargo build is running in {} — refusing to consolidate",
                p.display()
            );
        }
    }
    let _lock = spore_lock(&target)?;

    let t0 = Instant::now();

    // Value-informed policy: incremental state measured cheapest to
    // regenerate (~31 s/GiB vs ~300 s/GiB for build/ and ~47,000 s/GiB for
    // .fingerprint/), and example binaries are pure relink products.
    let mut dropped_bytes = 0u64;
    let mut drop_dirs: Vec<&str> = Vec::new();
    if drop_incremental {
        drop_dirs.push("incremental");
    }
    if drop_examples {
        drop_dirs.push("examples");
    }
    for name in drop_dirs {
        for profile in &profiles {
            let d = profile.join(name);
            if d.is_dir() {
                for e in WalkDir::new(&d).into_iter().filter_map(|e| e.ok()) {
                    if e.file_type().is_file() {
                        dropped_bytes += e.metadata().map(|m| m.len()).unwrap_or(0);
                    }
                }
                remove_dir_all_retry(&d)
                    .with_context(|| format!("removing {}", d.display()))?;
            }
        }
    }

    let partial_path = target.join(format!("{ARCHIVE_NAME}.partial"));
    let _ = std::fs::remove_file(&partial_path);
    let mut files = 0u64;
    let mut symlinks = 0u64;
    let mut bytes_in = 0u64;
    {
        let f = std::fs::File::create(&partial_path)
            .with_context(|| format!("creating {}", partial_path.display()))?;
        let mut enc = FrameEncoder::new(BufWriter::new(f));
        enc.write_all(MAGIC)?;
        let mut buf = vec![0u8; 1 << 20];
        for profile in &profiles {
            for entry in WalkDir::new(profile).into_iter().filter_map(|e| e.ok()) {
                let ft = entry.file_type();
                let rel = entry
                    .path()
                    .strip_prefix(&target)
                    .unwrap_or(entry.path())
                    .to_string_lossy()
                    .into_owned();
                if ft.is_symlink() {
                    let link = std::fs::read_link(entry.path())
                        .with_context(|| format!("readlink {}", entry.path().display()))?;
                    let link_str = link.to_string_lossy();
                    enc.write_all(&(rel.len() as u32).to_le_bytes())?;
                    enc.write_all(rel.as_bytes())?;
                    enc.write_all(&[KIND_SYMLINK])?;
                    enc.write_all(&(link_str.len() as u32).to_le_bytes())?;
                    enc.write_all(link_str.as_bytes())?;
                    symlinks += 1;
                    continue;
                }
                if !ft.is_file() {
                    continue;
                }
                let md = entry.metadata()?;
                let size = md.len();
                enc.write_all(&(rel.len() as u32).to_le_bytes())?;
                enc.write_all(rel.as_bytes())?;
                enc.write_all(&[KIND_FILE])?;
                enc.write_all(&size.to_le_bytes())?;
                enc.write_all(&file_mode(&md).to_le_bytes())?;
                let mtime_nanos: u64 = md
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos().min(u64::MAX as u128) as u64)
                    .unwrap_or(0);
                enc.write_all(&mtime_nanos.to_le_bytes())?;
                let mut src = std::fs::File::open(entry.path())
                    .with_context(|| format!("reading {}", entry.path().display()))?;
                let mut left = size;
                while left > 0 {
                    let n = src.read(&mut buf)?;
                    if n == 0 {
                        bail!("file shrank while archiving: {}", entry.path().display());
                    }
                    enc.write_all(&buf[..n])?;
                    left = left.saturating_sub(n as u64);
                }
                files += 1;
                bytes_in += size;
            }
        }
        let w = enc.finish().context("finalizing archive")?;
        w.into_inner()
            .map_err(|e| anyhow::anyhow!("flushing archive: {e}"))?
            .sync_all()?;
    }
    // Durable partial -> real name; only now may the originals go.
    std::fs::rename(&partial_path, &archive_path)?;
    for profile in &profiles {
        remove_dir_all_retry(profile)
            .with_context(|| format!("removing {}", profile.display()))?;
    }
    let archive_bytes = archive_path.metadata()?.len();
    let secs = t0.elapsed().as_secs_f64();

    println!("cargo-spore consolidate — sleep archive written");
    if dropped_bytes > 0 {
        println!(
            "  dropped:    {} of low-value regenerable state (incremental/examples)",
            human(dropped_bytes)
        );
    }
    println!(
        "  archived:   {} files{}, {}",
        files,
        if symlinks > 0 {
            format!(" + {symlinks} symlinks")
        } else {
            String::new()
        },
        human(bytes_in)
    );
    println!(
        "  archive:    {} ({}, ratio {:.2})",
        archive_path.display(),
        human(archive_bytes),
        archive_bytes as f64 / bytes_in.max(1) as f64
    );
    println!(
        "  freed:      {} ({:.1}% reduction)",
        human((bytes_in + dropped_bytes).saturating_sub(archive_bytes)),
        (1.0 - archive_bytes as f64 / (bytes_in + dropped_bytes).max(1) as f64) * 100.0
    );
    println!("  wall time:  {secs:.2} s");
    println!("  wake with:  cargo spore wake");
    Ok(())
}

pub fn rehydrate(root: &Path) -> Result<()> {
    let target = resolve_target(root)?;
    let archive_path = target.join(ARCHIVE_NAME);
    if !archive_path.is_file() {
        bail!("no sleep archive at {}", archive_path.display());
    }
    let _lock = spore_lock(&target)?;
    // Another process may have completed the wake while we waited.
    if !archive_path.is_file() {
        eprintln!("cargo-spore: workspace already awake");
        return Ok(());
    }

    let t0 = Instant::now();
    let f = std::fs::File::open(&archive_path)?;
    let mut dec = FrameDecoder::new(BufReader::new(f));

    let mut magic = [0u8; 7];
    dec.read_exact(&mut magic)?;
    if magic != MAGIC {
        bail!("not a spore archive (bad or outdated magic — re-sleep with this version)");
    }

    let mut files = 0u64;
    let mut skipped = 0u64;
    let mut bytes = 0u64;
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let mut len4 = [0u8; 4];
        match dec.read_exact(&mut len4) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e.into()),
        }
        let path_len = u32::from_le_bytes(len4) as usize;
        let mut path_bytes = vec![0u8; path_len];
        dec.read_exact(&mut path_bytes)?;
        let rel = String::from_utf8(path_bytes).context("archive path not UTF-8")?;
        if !safe_relative(&rel) {
            bail!("unsafe path in archive (possible tampering): {rel:?}");
        }
        let mut kind = [0u8; 1];
        dec.read_exact(&mut kind)?;
        let dest = target.join(&rel);

        match kind[0] {
            KIND_SYMLINK => {
                let mut len4 = [0u8; 4];
                dec.read_exact(&mut len4)?;
                let mut t = vec![0u8; u32::from_le_bytes(len4) as usize];
                dec.read_exact(&mut t)?;
                let link_target = String::from_utf8(t).context("symlink target not UTF-8")?;
                if dest.symlink_metadata().is_ok() {
                    skipped += 1;
                    continue;
                }
                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                make_symlink(&link_target, &dest)?;
                files += 1;
            }
            KIND_FILE => {
                let mut size8 = [0u8; 8];
                dec.read_exact(&mut size8)?;
                let size = u64::from_le_bytes(size8);
                let mut mode4 = [0u8; 4];
                dec.read_exact(&mut mode4)?;
                let mode = u32::from_le_bytes(mode4);
                let mut mtime8 = [0u8; 8];
                dec.read_exact(&mut mtime8)?;
                let mtime_nanos = u64::from_le_bytes(mtime8);

                if dest.exists() {
                    // Newer truth wins: skip the payload.
                    skip_exact(&mut dec, size, &mut buf)?;
                    skipped += 1;
                    continue;
                }
                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                // Write to a temp name, finish completely, then rename —
                // a killed wake must never leave a torn file at the real path.
                let tmp = temp_name(&dest);
                {
                    let mut out = BufWriter::new(std::fs::File::create(&tmp)?);
                    let mut left = size;
                    while left > 0 {
                        let want = (left as usize).min(buf.len());
                        dec.read_exact(&mut buf[..want])?;
                        out.write_all(&buf[..want])?;
                        left -= want as u64;
                    }
                    out.flush()?;
                    let fh = out
                        .into_inner()
                        .map_err(|e| anyhow::anyhow!("flushing {}: {e}", tmp.display()))?;
                    if mtime_nanos > 0 {
                        let t = std::time::UNIX_EPOCH
                            + std::time::Duration::from_nanos(mtime_nanos);
                        fh.set_modified(t)?;
                    }
                }
                set_file_mode(&tmp, mode)?;
                std::fs::rename(&tmp, &dest)?;
                files += 1;
                bytes += size;
            }
            k => bail!("unknown entry kind {k} in archive"),
        }
    }
    std::fs::remove_file(&archive_path)?;
    let secs = t0.elapsed().as_secs_f64();

    // stderr, not stdout: in wrapper/auto-wake mode cargo parses our stdout
    // as rustc's output, and any report line there would corrupt it.
    eprintln!("cargo-spore rehydrate — build state restored");
    eprintln!("  restored:  {} files, {}", files, human(bytes));
    if skipped > 0 {
        eprintln!("  skipped:   {skipped} entries that already existed (newer truth kept)");
    }
    eprintln!("  wall time: {secs:.2} s");
    Ok(())
}

/// Relative, and every component a plain name — no `..`, no root, no prefix.
fn safe_relative(rel: &str) -> bool {
    let p = Path::new(rel);
    !rel.is_empty()
        && p.components()
            .all(|c| matches!(c, Component::Normal(_)))
}

fn temp_name(dest: &Path) -> PathBuf {
    let mut name = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    name.push_str(".spore-tmp");
    dest.with_file_name(name)
}

#[cfg(unix)]
fn make_symlink(link_target: &str, dest: &Path) -> Result<()> {
    std::os::unix::fs::symlink(link_target, dest)
        .with_context(|| format!("creating symlink {}", dest.display()))
}

#[cfg(not(unix))]
fn make_symlink(link_target: &str, dest: &Path) -> Result<()> {
    eprintln!(
        "cargo-spore: skipping symlink {} -> {link_target} (unsupported on this platform)",
        dest.display()
    );
    Ok(())
}

/// Exclusive advisory lock serializing sleep/wake for one target dir.
/// The returned handle holds the lock until dropped.
fn spore_lock(target: &Path) -> Result<std::fs::File> {
    let path = target.join(".spore-lock");
    let f = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } != 0 {
            bail!(
                "locking {}: {}",
                path.display(),
                std::io::Error::last_os_error()
            );
        }
    }
    Ok(f)
}

/// True when cargo currently holds this profile's build lock.
fn cargo_build_in_progress(profile: &Path) -> bool {
    let lock = profile.join(".cargo-lock");
    let Ok(f) = std::fs::OpenOptions::new().write(true).open(&lock) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return true;
        }
        unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_UN) };
    }
    let _ = f;
    false
}

/// remove_dir_all can transiently fail with ENOTEMPTY on APFS when racing
/// filesystem indexing over very large trees — retry with backoff.
fn remove_dir_all_retry(p: &Path) -> std::io::Result<()> {
    let mut last = None;
    for _ in 0..5 {
        match std::fs::remove_dir_all(p) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                last = Some(e);
                std::thread::sleep(std::time::Duration::from_millis(300));
            }
        }
    }
    Err(last.unwrap())
}

#[cfg(unix)]
fn file_mode(md: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    md.permissions().mode()
}

#[cfg(not(unix))]
fn file_mode(_md: &std::fs::Metadata) -> u32 {
    0
}

#[cfg(unix)]
fn set_file_mode(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if mode != 0 {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn set_file_mode(_path: &Path, _mode: u32) -> Result<()> {
    Ok(())
}

fn skip_exact(r: &mut impl Read, mut n: u64, buf: &mut [u8]) -> Result<()> {
    while n > 0 {
        let want = (n as usize).min(buf.len());
        r.read_exact(&mut buf[..want])?;
        n -= want as u64;
    }
    Ok(())
}

fn resolve_target(root: &Path) -> Result<PathBuf> {
    let p = root
        .canonicalize()
        .with_context(|| format!("path not found: {}", root.display()))?;
    let cand = if p.file_name().map(|n| n == "target").unwrap_or(false) {
        p
    } else {
        p.join("target")
    };
    if !cand.is_dir() {
        bail!("no target directory at {}", cand.display());
    }
    Ok(cand)
}
