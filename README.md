# cargo-spore

**Your Rust build cache, 59–98% smaller while you're not using it — and back at full speed seconds after you return.**

[![crates.io](https://img.shields.io/crates/v/cargo-spore.svg)](https://crates.io/crates/cargo-spore)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)
[![Rust](https://img.shields.io/badge/rust-stable-orange.svg)](https://www.rust-lang.org)
[![Status](https://img.shields.io/badge/status-research%20prototype-yellow.svg)](#project-status)

`target/` directories grow without bound. We measured a single project — the Bevy
engine with its examples — at **222.3 GiB**. Rust's built-in answer is all-or-nothing:
keep everything, or `cargo clean` and lose every second of compilation the cache was
saving you.

cargo-spore takes a third path, and it is measurement-driven: **store build state in
proportion to the future compile time it saves.**

```text
             222.3 GiB                    4.5 GiB                     222.3 GiB-worth of speed
  ┌─────────────────────────┐   sleep   ┌──────────┐    wake    ┌─────────────────────────┐
  │  bevy target/ (awake)   │  ───────▶ │  1 file  │  ───────▶  │  warm build: 3.6 s      │
  │  119,504 files          │   46 s    │  (98.0%  │   11.8 s   │  (baseline was 3.7 s)   │
  └─────────────────────────┘           │  smaller)│            └─────────────────────────┘
                                        └──────────┘
```

*Don't preserve the tree. Preserve the seed.*

---

## Measured results

Five real project classes, from 318 MiB to 222 GiB, on both `cargo check` and full
`cargo build` profiles:

| Project | Class | Warm build | Awake size | Sleeping size | Reduction | Wake | 2nd build after wake |
|---|---|---:|---:|---:|---:|---:|---:|
| **bevy** + examples | graphics engine | 3.7 s | **222.3 GiB** | **4.5 GiB** | **98.0%** | 11.8 s | 3.6 s |
| helix | editor workspace | 3.4 s | 577 MiB | 160 MiB | 72.3% | 2.9 s | 3.1 s |
| cargo itself | large workspace | 2.0 s | 673 MiB | 192 MiB | 71.5% | 3.8 s | 2.0 s |
| ripgrep | CLI (full build) | 1.2 s | 318 MiB | 113 MiB | 64.5% | 2.5 s | 0.8 s |
| zola | dependency-heavy app | 1.6 s | 633 MiB | 257 MiB | 59.4% | 5.2 s | 0.8 s |

Warm build performance is **fully restored** in every case. The first build after
waking pays a one-time cost to regenerate deliberately dropped state; every build
after that matches the original warm baseline exactly.

Fleet mode slept five workspaces at once: **2.1 GiB → 799 MiB**, woke all five in
17 s, warm builds verified intact.

---

## Quick start

```bash
cargo install cargo-spore       # installs the `cargo spore` subcommand

cargo spore sleep               # shrink the current project
cargo spore wake                # restore it (or just build — see autowake)
cargo spore fleet ~/code        # survey every project: size, activity, sleep state
```

Fully automatic mode — set it and forget it:

```bash
cargo spore autowake --install               # sleeping projects wake themselves
                                             #   on your next cargo build/check/run
cargo spore autosleep ~/code --idle-days 7 --install
                                             # daily sweep: projects untouched for
                                             #   7 days go to sleep on their own
```

With both installed, projects you drift away from shrink by 59–98% automatically,
and the moment you return and type `cargo build`, the project restores itself
*before* cargo plans the build. Measured end-to-end: **~1.5 s** wake-plus-check on a
550 MiB project.

---

## How it works

```mermaid
flowchart LR
    A["ACTIVE<br/>uncompressed, full speed<br/>cargo works untouched"]
    S["SLEEPING<br/>one LZ4 archive<br/>59–98% smaller"]
    A -- "cargo spore sleep<br/>or idle autosleep" --> S
    S -- "cargo build (autowake)<br/>or cargo spore wake" --> A
```

Everything under `target/` is *regenerable acceleration state* — deleting it can
never break your code, only cost future compile time. That turns retention into an
economic question: **how many seconds of future compilation does each megabyte buy?**

We measured it (see [the ablation study](#the-research-behind-it)), and the answer
spans **three orders of magnitude**:

| Artifact class | Share of a 222 GiB bevy target | Value density |
|---|---:|---|
| example/test binaries | 86.6% | near zero — pure relink products |
| incremental sessions | 7.8% | ~31 s/GiB |
| build-script outputs | <0.1% | ~303 s/GiB |
| `.fingerprint/` freshness metadata | ~0.0002% | **~47,000 s/GiB** |

So `sleep` does the obvious-in-hindsight thing:

1. **Deletes** what is provably cheap to regenerate (incremental sessions, example
   binaries) — the bulk of the bytes, the least of the value.
2. **Archives** the expensive-to-recreate core (compiled dependencies, crate
   metadata, build-script outputs, freshness metadata) into a single LZ4 stream,
   preserving every byte, permission bit, and mtime exactly.
3. **`wake`** restores the archive byte-for-byte; cargo sees an ordinary warm
   directory and rebuilds only what was deliberately dropped — once.

**Transparent wake** works by registering cargo-spore as the global `rustc-wrapper`:
cargo probes `rustc -vV` at startup, *before* reading any build state, and the
wrapper uses that moment to restore a sleeping workspace. Cargo then plans against
the warm state, never knowing it was gone.

---

## Command reference

| Command | What it does |
|---|---|
| `cargo spore sleep` | Shrink this project (`--keep-incremental` trades a bigger archive for a faster first wake build) |
| `cargo spore wake` | Restore the sleep archive |
| `cargo spore fleet <root>` | Survey all projects under a directory; `--sleep-idle-days N` bulk-sleeps idle ones, `--rehydrate-all` wakes everything |
| `cargo spore autowake --install` | Global rustc-wrapper: sleeping projects wake on the next build |
| `cargo spore autosleep <root> --idle-days N --install` | Daily scheduled idle sweep (launchd on macOS, prints a crontab line elsewhere) |
| `cargo spore inspect` | Read-only analysis: size attribution by artifact class, age histogram, stale units, toolchain cohorts, compressibility |
| `cargo spore observe -- <build cmd>` | Run one build and report exactly which units and files participated; `--trace-rustc` adds per-crate compile wall time |
| `cargo spore ablate --probe <file> -- <build cmd>` | Research harness: delete artifact groups and measure the rebuild penalty |
| `cargo spore consolidate` / `rehydrate` | The low-level archive engine behind sleep/wake |

Every command accepts `--json` where a report is produced.

---

## Safety model

- **Only regenerable state is ever touched.** Everything cargo-spore deletes or
  archives lives under `target/` and can be rebuilt from source. Source code is
  never modified.
- **Exact restoration.** Verified byte-for-byte: 2,417 files hashed before sleep and
  after wake — zero content differences, zero permission differences, zero mtime
  differences. (mtimes matter: cargo's freshness checks compare them, and a naive
  restore invalidates most of the workspace. We learned this by measurement.)
- **Graceful failure.** A corrupted archive is detected, quarantined as
  `spore-sleep.spore.corrupt`, and cargo simply rebuilds — tested by overwriting an
  archive with random bytes mid-experiment. The worst case is always "slower than it
  could have been," never "broken."
- **Session atomicity respected.** rustc's incremental session directories are
  archived and restored only as whole units. Our ablation study found that deleting
  individual files *inside* a session (e.g. `query-cache.bin`) reproducibly crashes
  rustc with an internal compiler error — so the tool never does that.
- **Plays fair with the ecosystem.** `autowake` refuses to install over an existing
  rustc-wrapper (sccache), leaves custom `CARGO_TARGET_DIR` layouts alone, and both
  installers have exact `--uninstall`s.

---

## The research behind it

cargo-spore is the working prototype of **Rust Spore**, a research proposal on
adaptive build-state consolidation ([docs/RESEARCH.md](docs/RESEARCH.md)). The
measurement phases produced findings worth knowing independently of the tool:

- **The value-density hypothesis holds.** Ranking artifact groups by
  *rebuild-seconds-per-byte* spans three orders of magnitude (table above), measured
  by deleting invalidation-aligned groups on the rust-lang/cargo workspace and
  timing the penalty.
- **Intra-session deletion breaks rustc.** Removing `query-cache.bin` while leaving
  `dep-graph.bin` produces a reproducible ICE ("Found unstable fingerprints…") on
  rustc 1.96.0 — the finalized session directory is the atomic unit of external
  cache management, even where the compiler's load path looks tolerant.
- **A single file edit touches almost nothing.** Access tracing on the cargo
  workspace: one edit rebuilt 3 of 393 units and left 96% of stored bytes unread.
- **Restore fidelity is everything.** Losing execute bits breaks build scripts;
  losing mtime ordering made cargo rebuild 246 of 393 units. Both are preserved
  exactly, and both lessons were paid for empirically.
- **`RUSTC_WRAPPER` is free.** Installing a wrapper causes zero fingerprint
  invalidation on stable cargo (traced no-op check: 0 units rebuilt), which is what
  makes transparent autowake viable.

---

## Repository layout

```text
cargo-spore/
├── src/
│   ├── main.rs          CLI entry, subcommand definitions
│   ├── consolidate.rs   sleep/wake archive engine (LZ4 frame, modes + mtimes)
│   ├── wrapper.rs       RUSTC_WRAPPER: transparent auto-wake + rustc tracing
│   ├── fleet.rs         multi-workspace survey and bulk sleep
│   ├── autowake.rs      global wrapper installer (~/.cargo/config.toml)
│   ├── autosleep.rs     scheduled idle-sweep installer (launchd / cron)
│   ├── scan.rs          target/ walker: categorization, sizes, ages
│   ├── fingerprint.rs   read-only .fingerprint observation (liveness signal)
│   ├── observe.rs       build participation diffing
│   ├── ablate.rs        artifact-group value measurement harness
│   └── report.rs        report model and rendering
├── docs/
│   └── RESEARCH.md      the full Rust Spore proposal + measured appendices
├── CHANGELOG.md
├── LICENSE-MIT
└── LICENSE-APACHE
```

---

## Project status

A **working research prototype**: every number above is a real measurement from
this codebase, and the daily-driver loop (sleep / wake / fleet / autowake /
autosleep) is functional and tested on macOS. Not yet battle-hardened: Linux/Windows
schedulers, concurrent-build locking, and archive format stability are open work —
see the roadmap in [docs/RESEARCH.md](docs/RESEARCH.md).

## Roadmap

- [ ] Multi-probe edit-trace benchmarks (workload-level value curves)
- [ ] Disk-pressure homeostasis (`minimum-free-space = "20GB"` policy)
- [ ] Offline pruning simulator over recorded workloads
- [ ] Linux (systemd timer) and Windows (Task Scheduler) autosleep
- [x] Concurrent-cargo locking — sleep/wake are flock-serialized and consolidate
      refuses to run while cargo holds a build lock
- [ ] Upstream conversation: align with cargo's GC work (rust-lang/cargo#13136)

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.
