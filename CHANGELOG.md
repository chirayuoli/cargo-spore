# Changelog

## 0.1.0 — 2026-08-14

Initial release.

### Core

- `sleep` / `wake` — value-informed consolidation: drops measured-low-value state
  (incremental sessions, example binaries), archives the high-value core into a
  single LZ4-frame archive with exact preservation of contents, permissions,
  mtimes, and symlinks. Measured 59–98% dormant-size reduction across five real
  projects (318 MiB — 222 GiB) with warm build performance fully restored.
- `autowake` — global rustc-wrapper that transparently restores a sleeping
  workspace on the next `cargo build`, intercepting cargo's `rustc -vV` startup
  probe. Passes through clippy-driver/miri wrapper chains and re-raises compiler
  signals.
- `autosleep` — scheduled daily idle sweep (launchd on macOS; crontab line
  elsewhere).
- `fleet` — multi-workspace survey and bulk sleep/wake.

### Measurement suite

- `inspect` — size attribution by artifact class, age histograms, stale-unit
  detection, toolchain cohorts, compressibility estimates.
- `observe` — per-build participation diffing via fingerprint timestamps;
  `--trace-rustc` records per-crate compile wall time through `RUSTC_WRAPPER`.
- `ablate` — invalidation-aligned artifact-group deletion with rebuild-penalty
  measurement; records compiler-breaking groups as UNSAFE.

### Safety

- Archive format SPORE4: entries validated against path traversal on restore;
  partial-write atomicity for both the archive and every restored file;
  flock-based serialization of concurrent sleep/wake; refusal to consolidate
  while cargo holds a build lock; corrupt archives quarantined rather than
  retried; restore never overwrites newer files.
