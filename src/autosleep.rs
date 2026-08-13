//! `autosleep`: remove the manual step — install a scheduled job that runs
//! `cargo-spore fleet <root> --sleep-idle-days N` once a day, so workspaces
//! you have not built for N days consolidate themselves.
//!
//! macOS: a launchd user agent (~/Library/LaunchAgents). Elsewhere: prints
//! the equivalent crontab line. Default action (no flags) is a dry run that
//! shows exactly what --install would do.

use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

const LABEL: &str = "com.cargo-spore.autosleep";

pub fn run(root: &Path, idle_days: u64, install: bool, uninstall: bool) -> Result<()> {
    let root = root
        .canonicalize()
        .with_context(|| format!("path not found: {}", root.display()))?;
    let exe = std::env::current_exe().context("resolving own binary path")?;

    if uninstall {
        return do_uninstall();
    }

    if cfg!(target_os = "macos") {
        let plist = plist_content(&exe, &root, idle_days);
        let path = plist_path()?;
        if install {
            std::fs::create_dir_all(path.parent().unwrap())?;
            std::fs::write(&path, &plist)?;
            let status = Command::new("launchctl")
                .args(["load", "-w"])
                .arg(&path)
                .status()?;
            if !status.success() {
                bail!("launchctl load failed");
            }
            println!("autosleep installed: {}", path.display());
            println!("  runs daily at 03:00: fleet {} --sleep-idle-days {}", root.display(), idle_days);
            println!("  log: /tmp/cargo-spore-autosleep.log");
            println!("  remove with: cargo spore autosleep --uninstall");
            if !exe.to_string_lossy().contains(".cargo/bin") {
                println!(
                    "  note: the agent points at {} — run `cargo install --path .` and\n  re-install autosleep if you want a stable binary path.",
                    exe.display()
                );
            }
        } else {
            println!("dry run — `--install` would write {} :", plist_path()?.display());
            println!("{plist}");
        }
    } else {
        println!("non-macOS: add this crontab line (crontab -e):");
        println!(
            "0 3 * * * {} fleet {} --sleep-idle-days {}",
            exe.display(),
            root.display(),
            idle_days
        );
    }
    Ok(())
}

fn do_uninstall() -> Result<()> {
    if !cfg!(target_os = "macos") {
        println!("non-macOS: remove the crontab line you added (crontab -e).");
        return Ok(());
    }
    let path = plist_path()?;
    if path.exists() {
        let _ = Command::new("launchctl").arg("unload").arg(&path).status();
        std::fs::remove_file(&path)?;
        println!("autosleep uninstalled ({} removed)", path.display());
    } else {
        println!("autosleep is not installed");
    }
    Ok(())
}

fn plist_path() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").context("HOME not set")?;
    Ok(PathBuf::from(home)
        .join("Library/LaunchAgents")
        .join(format!("{LABEL}.plist")))
}

fn plist_content(exe: &Path, root: &Path, idle_days: u64) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key><string>{LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>fleet</string>
        <string>{root}</string>
        <string>--sleep-idle-days</string>
        <string>{idle_days}</string>
    </array>
    <key>StartCalendarInterval</key>
    <dict><key>Hour</key><integer>3</integer><key>Minute</key><integer>0</integer></dict>
    <key>StandardOutPath</key><string>/tmp/cargo-spore-autosleep.log</string>
    <key>StandardErrorPath</key><string>/tmp/cargo-spore-autosleep.log</string>
</dict>
</plist>
"#,
        exe = exe.display(),
        root = root.display(),
    )
}
