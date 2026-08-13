//! `autowake`: register this binary as the global rustc-wrapper in
//! ~/.cargo/config.toml so sleeping workspaces wake transparently on the
//! next `cargo build`/`check`/`run` — no manual `cargo spore wake` needed.
//!
//! Config editing is line-based with a marker comment on every line we add,
//! so uninstall is exact and never disturbs user configuration.

use anyhow::{bail, Context, Result};
use std::path::PathBuf;

const MARKER: &str = "# cargo-spore-autowake";

pub fn run(install: bool, uninstall: bool) -> Result<()> {
    let config = config_path()?;
    let text = std::fs::read_to_string(&config).unwrap_or_default();

    if uninstall {
        if !text.lines().any(|l| l.contains(MARKER)) {
            println!("autowake is not installed");
            return Ok(());
        }
        // Remove our marker lines — but if the user added keys under a
        // [build] table WE created, keep a plain [build] header so their
        // keys don't end up dangling in the wrong table.
        let lines: Vec<&str> = text.lines().collect();
        let mut cleaned: Vec<String> = Vec::new();
        for (i, l) in lines.iter().enumerate() {
            if !l.contains(MARKER) {
                cleaned.push((*l).to_string());
                continue;
            }
            if l.trim_start().starts_with("[build]") {
                let user_keys_follow = lines[i + 1..]
                    .iter()
                    .take_while(|l2| !l2.trim_start().starts_with('['))
                    .any(|l2| !l2.trim().is_empty() && !l2.contains(MARKER));
                if user_keys_follow {
                    cleaned.push("[build]".to_string());
                }
            }
        }
        write_atomic(&config, &(cleaned.join("\n").trim_end().to_string() + "\n"))?;
        println!("autowake uninstalled ({} cleaned)", config.display());
        return Ok(());
    }

    let exe = std::env::current_exe().context("resolving own binary path")?;
    if text.lines().any(|l| l.contains(MARKER)) {
        bail!("autowake is already installed — run `cargo spore autowake --uninstall` first");
    }
    let has_real_wrapper = text.lines().any(|l| {
        let t = l.trim_start();
        !t.starts_with('#') && t.starts_with("rustc-wrapper")
    });
    if has_real_wrapper {
        bail!(
            "{} already configures a rustc-wrapper (sccache?) — autowake cannot be \
             installed alongside it",
            config.display()
        );
    }

    let exe_str = exe.display().to_string();
    let new_text = if text.lines().any(|l| l.trim_start().starts_with("[build]")) {
        // Insert into the existing [build] table.
        text.lines()
            .map(|l| {
                if l.trim_start().starts_with("[build]") {
                    format!("{l}\nrustc-wrapper = \"{exe_str}\" {MARKER}")
                } else {
                    l.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n"
    } else {
        format!(
            "{}\n[build] {MARKER}\nrustc-wrapper = \"{exe_str}\" {MARKER}\n",
            text.trim_end()
        )
    };

    if install {
        write_atomic(&config, &new_text)?;
        println!("autowake installed in {}", config.display());
        println!("  sleeping workspaces now wake automatically on the next cargo build");
        println!("  remove with: cargo spore autowake --uninstall");
        if !exe_str.contains(".cargo/bin") {
            println!(
                "  note: points at {exe_str} — run `cargo install --path .` and re-install\n  autowake for a stable binary path (a moved/deleted wrapper breaks cargo builds)."
            );
        }
    } else {
        println!("dry run — `--install` would set in {}:", config.display());
        println!("  rustc-wrapper = \"{exe_str}\"");
    }
    Ok(())
}

/// A crash mid-write must never truncate the user's global cargo config.
fn write_atomic(path: &PathBuf, content: &str) -> Result<()> {
    let tmp = path.with_extension("spore-tmp");
    std::fs::write(&tmp, content)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn config_path() -> Result<PathBuf> {
    let home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cargo")))
        .context("neither CARGO_HOME nor HOME is set")?;
    let modern = home.join("config.toml");
    let legacy = home.join("config");
    // When both exist cargo reads the extensionless one — editing the other
    // would be silently ineffective.
    Ok(if legacy.exists() { legacy } else { modern })
}
