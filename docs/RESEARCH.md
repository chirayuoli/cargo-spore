# Rust Spore: Adaptive Build-State Consolidation for Storage-Constrained Rust Development

## Engineering Research Proposal

**Status:** Exploratory design / validation required  
**Primary target:** Developers working actively on one or two Rust projects on storage-constrained machines  
**Core objective:** Preserve most of Rust's incremental-build performance while reducing the steady-state storage footprint of development artifacts by intelligently retaining, transforming, and regenerating build state.

---

## 1. Executive Summary

Rust's development experience deliberately trades storage for compilation speed.

A typical development build does not merely produce an executable. Cargo and `rustc` maintain a large collection of intermediate artifacts containing dependency metadata, compiled libraries, debug information, build-script outputs, fingerprints, incremental-compilation state, test binaries, object files, code-generation products, and historical variants resulting from changes in compiler versions, features, profiles, or dependencies.

For large projects, this state can grow from several gigabytes to tens or even hundreds of gigabytes.

The conventional choices are poor:

- retain everything and obtain fast incremental builds at the cost of continuously growing storage consumption;
- run `cargo clean` and reclaim space while destroying useful compilation state;
- disable incremental compilation and sacrifice build performance;
- reduce debug information and accept weaker debugging;
- periodically use cleanup utilities that have limited semantic understanding of compiler state;
- move the build directory elsewhere or purchase more storage.

These approaches treat the problem primarily as **artifact cleanup**.

This document proposes a different framing.

> A Rust build cache is not persistent knowledge. It is regenerable acceleration state.

The source tree, dependency graph, compiler version, build configuration, and toolchain remain the authoritative state. Everything under `target/` exists to reduce future computation.

That observation allows a more aggressive strategy.

Rather than attempting to preserve every artifact, the system should determine:

> **What is the smallest amount of retained build state that preserves most of the compilation-time advantage of the complete cache?**

We call the proposed architecture **Rust Spore**.

Rust Spore treats compilation state as a resource-managed biological system with four major behaviors:

1. **Reinforcement** — build state that repeatedly contributes to compilation speed becomes more valuable.
2. **Decay** — unused or superseded state gradually loses retention priority.
3. **Consolidation** — during idle periods, large working state is transformed into a smaller restart-oriented representation.
4. **Regeneration** — information that was intentionally discarded is recomputed when required.

The primary engineering metric is:

\[
\text{Artifact Value Density}
=
\frac{
P(\text{future reuse}) \times T_{\text{regeneration avoided}}
}{
\text{bytes retained}
}
\]

In simpler terms:

> **How many seconds of future compilation does one megabyte of cached state save?**

The first objective of the project is not to implement a new compiler cache.

It is to measure this value distribution.

If most incremental-build performance comes from a relatively small fraction of today's stored state, then a dramatically more storage-efficient build system may be possible.

The central hypothesis is:

> **A Rust project may be able to retain 80–95% of incremental compilation performance while keeping substantially less than 100% of the current build state.**

The test program in this document is designed to prove or falsify that hypothesis.

---

# 2. Problem Statement

## 2.1 Target User

This project deliberately focuses on a developer who may have only:

- one primary Rust project;
- possibly one secondary project;
- a 256 GB or 512 GB SSD;
- an IDE or editor using rust-analyzer;
- repeated `cargo check`, `cargo build`, `cargo test`, and `cargo run` cycles.

This is important because much existing discussion around build caching focuses on sharing artifacts between many repositories.

That is useful, but it does not solve this case.

A single actively developed project can itself accumulate enough build artifacts to become a storage problem.

For this user:

```text
Laptop
├── Operating system
├── Applications
├── User files
│
├── Main Rust workspace
│   └── target/
│       └── potentially many GB
│
└── Secondary project
    └── target/
        └── potentially several more GB
```

Cross-project deduplication may provide little or no benefit.

The optimization therefore needs to occur **inside the lifecycle of one active workspace**.

---

# 3. Why Rust Build State Becomes Large

A development build maintains substantially more state than the final program requires.

A simplified directory can resemble:

```text
target/debug/
│
├── deps/
│   ├── compiled libraries
│   ├── metadata
│   ├── object/code-generation products
│   ├── procedural macros
│   └── dependency information
│
├── incremental/
│   ├── compiler dependency graphs
│   ├── cached query results
│   ├── code-generation state
│   └── incremental compilation sessions
│
├── build/
│   ├── build-script binaries
│   └── generated outputs
│
├── .fingerprint/
│   └── Cargo freshness metadata
│
├── tests
├── examples
├── benches
├── debug information
│
└── final executable
```

The final executable can represent only a small portion of the total footprint.

Several factors amplify this.

### 3.1 Generics and monomorphization

Rust generates specialized machine code for many concrete generic instantiations.

Complex dependency trees therefore generate substantial object and debug information.

### 3.2 Debug metadata

Development builds retain information required for source-level debugging, backtraces, type inspection, and symbolic tooling.

For complex Rust types, async state machines, macro expansions, and generic code, this metadata can become substantial.

### 3.3 Incremental compilation

Rust intentionally stores compiler state that allows small source changes to reuse earlier compilation work.

This is one of the primary reasons Rust development can be reasonably fast despite expensive compilation.

It is also one of the major reasons `target/` becomes large.

### 3.4 Historical artifact accumulation

A single project changes over time.

For example:

```text
Day 1
compiler A
feature set X
dependencies D1

Day 8
compiler A
feature set Y
dependencies D1

Day 20
compiler B
feature set Y
dependencies D2

Day 30
compiler B
feature set Z
dependencies D2
```

Artifacts associated with earlier states may remain even when their probability of future reuse has collapsed.

### 3.5 Tests, examples, benches, and alternate binaries

Development produces more than the primary application.

A mature workspace may generate:

```text
library artifacts
application binaries
integration tests
unit-test binaries
benchmark binaries
examples
procedural macros
build scripts
different feature configurations
different profiles
```

The build directory therefore gradually becomes a historical record of development activity.

### 3.6 IDE duplication (rust-analyzer)

rust-analyzer continuously runs `cargo check` against the workspace, and there are two documented postures:

```text
default (cargo.targetDir = null)
    shared target/ — rust-analyzer and CLI cargo contend for the
    exclusive build lock, and RA checks --all-targets by default,
    compiling strictly more than a plain cargo build

cargo.targetDir = true
    isolated target/rust-analyzer — no lock contention,
    but build state is duplicated on disk
```

For the storage-constrained target user the isolated posture can approach a doubling of build state. Any measurement of `target/` growth must record which posture is in use.

(Sources: [rust-analyzer manual, `cargo.targetDir`](https://rust-analyzer.github.io/book/configuration.html#cargo.targetDir); rust-analyzer issues [#10684](https://github.com/rust-lang/rust-analyzer/issues/10684), [#6007](https://github.com/rust-lang/rust-analyzer/issues/6007).)

---

# 4. Existing Solutions and Their Limitations

## 4.1 `cargo clean`

Advantages:

- maximal immediate disk recovery;
- extremely simple;
- deterministic.

Disadvantages:

- destroys useful state;
- forces expensive rebuilding;
- treats high-value and worthless artifacts identically.

For an abandoned project this is acceptable.

For the project being actively worked on every day, it is often the wrong operation.

---

## 4.2 Disabling incremental compilation

This substantially reduces some build-state storage.

However:

```text
less disk
    ↓
less retained compiler work
    ↓
slower edit-build-test cycle
```

It directly sacrifices the performance we are attempting to preserve.

---

## 4.3 Reducing debug information

For example:

```toml
[profile.dev]
debug = "line-tables-only"   # Rust ≥ 1.71: keeps file/line backtraces,
                             # drops variable-level debug info
```

or:

```toml
[profile.dev.package."*"]
debug = 0                    # full debug info only for workspace crates
```

Verified notes (2026):

- Named debuginfo levels (`none`, `line-tables-only`, `limited`, `full`) require Rust ≥ 1.71 ([Cargo profiles reference](https://doc.rust-lang.org/cargo/reference/profiles.html#debug), [cargo#11958](https://github.com/rust-lang/cargo/pull/11958)).
- `split-debuginfo = "unpacked"` is **already Cargo's default on macOS** and is storage-neutral on Linux (it relocates DWARF into `.dwo` files rather than shrinking it) — the debug *level* is the real storage lever, split mode mainly affects build/link time.
- The dev-profile default remains `debug = 2` ("full"); the 2023 push to reduce it did not land.
- Official documentation publishes **no size numbers** for these levels; savings must be measured, not quoted from folklore.

This is often useful and may produce significant savings.

However, debug information is only one component of total build-state growth.

It does not solve:

- stale incremental sessions;
- old feature configurations;
- obsolete test artifacts;
- redundant compiler state;
- historical dependency configurations;
- other intermediate products.

---

## 4.4 Time-based cleanup tools

Utilities such as selective Cargo cleanup tools are substantially better than `cargo clean`.

However, an external cleaner generally lacks full semantic understanding of:

```text
which artifact belongs to the active dependency graph
which state is expensive to regenerate
which artifact has been superseded
which incremental object participates in current rebuilds
which compiler state provides the most performance per byte
```

Age is useful.

Age alone is not enough.

One partial exception exists: `cargo-sweep --installed` already performs a genuinely *semantic* cleanup — deleting artifacts built by rustc versions no longer installed — by parsing fingerprint data. That covers the compiler-version slice of supersession. However, cargo-sweep is now unmaintained (its README redirects users elsewhere), and no tool prunes by stale dependency versions, feature sets, or profiles.

---

## 4.5 Global artifact sharing

Shared build caches and tools such as `sccache` are valuable when repeatedly compiling similar inputs across:

- many repositories;
- CI systems;
- different worktrees;
- multiple developers.

They are less relevant to our primary problem.

If one workspace already occupies 20 GB, removing duplication between that workspace and another repository does not address its internal storage inefficiency.

Additionally, sccache **does not cache incremental compilation** — it requires `CARGO_INCREMENTAL=0` — so it accelerates clean and CI builds, not the local edit-build loop this project targets.

---

## 4.6 Upstream Cargo work (status as of 2026)

Any proposal in this space must position itself against active upstream work:

```text
STABLE    Rust 1.78            global-cache last-use tracking
STABLE    Rust 1.88 (2025-06)  automatic global-cache GC
                               (network files unused 3 months,
                                local-origin files unused 1 month)
STABLE    Rust 1.91 (2025-10)  build.build-dir — intermediate artifacts
                               separated from final ones
NIGHTLY   -Zgc                 manual `cargo clean gc` + [cache] config
OPEN      cargo#13136          target-dir GC (design stage)
OPEN      cargo#5931           per-user shared build cache (needs design;
                               was a 2024H2 Rust Project Goal)
```

The crucial fact: the stabilized GC covers only `$CARGO_HOME`. The `target/` directory — the subject of this proposal — has **no stable GC**. Sharing a `build-dir` across workspaces is deliberately unsupported today (lock serialization, cache poisoning, incremental-compilation interference).

Rust Spore therefore complements rather than duplicates upstream work. But its design should align with the fingerprint-keyed, pluggable-cache direction of cargo#5931/#13136, and Milestone 7 (upstreaming) depends on engaging those issues directly rather than arriving as a competing design.

(Sources: [Rust 1.88 announcement](https://blog.rust-lang.org/2025/06/26/Rust-1.88.0/), [Rust 1.91 announcement](https://blog.rust-lang.org/2025/10/30/Rust-1.91.0/), [cargo#12633](https://github.com/rust-lang/cargo/issues/12633), [cargo#13136](https://github.com/rust-lang/cargo/issues/13136), [cargo#5931](https://github.com/rust-lang/cargo/issues/5931), [Cargo unstable features: gc](https://doc.rust-lang.org/cargo/reference/unstable.html#gc).)

---

# 5. Reframing the Problem

The key conceptual change is:

## Build artifacts are not authoritative data.

They are derived from:

```text
source code
dependency sources
Cargo manifests
lockfiles
compiler version
compiler flags
target platform
environment/configuration
```

Therefore deleting a build artifact does not destroy program correctness.

It destroys only **future time savings**.

That changes the optimization problem.

Instead of:

> Which files are safe to delete?

we can ask:

> Which files are economically worth retaining?

A poor retention decision does not corrupt the build.

It merely causes additional computation.

This gives us unusual freedom.

---

# 6. Primary Engineering Metric

We propose defining a value score for cached state.

For artifact \(a\):

\[
V(a)=
\frac{
P_a \times R_a
}{
S_a
}
\]

where:

- \(P_a\) = estimated probability that artifact \(a\) will contribute to a future build;
- \(R_a\) = regeneration time or build latency avoided by retaining it;
- \(S_a\) = storage consumed.

A practical unit might be:

```text
milliseconds of expected build latency avoided
per megabyte retained
```

or:

```text
compilation-seconds saved per GB
```

This is substantially more useful than:

```text
last accessed timestamp
```

Consider:

### Artifact A

```text
40 MB
used almost every build
takes 6 seconds to regenerate
```

High value.

### Artifact B

```text
2.1 GB
unlikely to be reused
takes 900 ms to regenerate
```

Very low value.

A conventional LRU cache may temporarily retain B simply because it was accessed recently.

A value-density system should prefer A overwhelmingly.

---

# 7. The Rust Spore Model

The proposed system contains several states.

```text
                  BUILD ACTIVITY
                        │
                        ▼
               ┌────────────────┐
               │  ACTIVE STATE  │
               └───────┬────────┘
                       │
                 usage telemetry
                       │
                       ▼
               ┌────────────────┐
               │ VALUE ANALYSIS │
               └───────┬────────┘
                       │
            ┌──────────┼──────────┐
            │          │          │
           HOT        WARM       DEAD
            │          │          │
            │      consolidate    │
            │          │          │
            │          ▼          ▼
            │        SPORE      DELETE
            │          │
            └──────────┤
                       │
                  future build
                       │
                       ▼
                   REHYDRATE
```

---

# 8. Concept 1: Wake and Sleep Phases

A compiler should not necessarily optimize its storage representation during latency-sensitive development.

During active coding, the priority should remain:

> minimize rebuild latency.

During inactivity, priorities can change.

## 8.1 Wake phase

While development activity is occurring:

```text
preserve hot compiler state
avoid heavy compression
avoid expensive restructuring
retain speculative working state
record access information
measure regeneration value
```

The active cache may temporarily grow.

For example:

```text
morning       6 GB
afternoon    10 GB
evening      15 GB
```

This is acceptable if storage remains healthy.

## 8.2 Sleep phase

When the project becomes idle:

```text
analyze build history
identify current state
identify superseded state
calculate artifact value density
compress warm data
extract high-value state
discard low-value state
produce restart representation
```

Example:

```text
15 GB active cache
      ↓
consolidation
      ↓
5 GB restart-oriented state
```

The next development session may pay a small one-time rehydration cost rather than a full clean-build cost.

---

# 9. Concept 2: Cache Spores

Traditional cache management gives us:

```text
KEEP
or
DELETE
```

Rust Spore introduces:

```text
KEEP
SPORULATE
DELETE
```

A **spore** is not simply a compressed directory.

It is a different representation optimized for rapid reconstruction.

A hypothetical rustc spore might retain:

```text
compiler fingerprints
dependency graph information
high-value query results
selected MIR
expensive metadata
high-value code-generation products
artifact relationships
hotness information
reconstruction metadata
```

while discarding:

```text
cheaply regenerable state
obsolete code-generation products
redundant representations
temporary linker products
superseded compiler-session data
unneeded debug data
low-value test executables
```

Suppose:

```text
active cache:  8.0 GB

traditional zstd:
               3.0 GB

semantic spore:
               1.2 GB

clean:
               0 GB
```

The objective would be for spore reactivation to be dramatically closer to a warm build than to a clean build.

---

# 10. Concept 3: Reinforcement and Decay

Every retained compilation object could maintain a lightweight value record.

For example:

```text
artifact ID
size
creation generation
last-use generation
use count
estimated regeneration time
supersession state
compression ratio
retention score
```

Each meaningful reuse reinforces an artifact.

Conceptually:

\[
strength_{t+1}
=
strength_t \times decay
+
reinforcement
\]

Repeatedly used state survives.

Unused state gradually loses protection.

This resembles adaptive biological transport networks and memory reinforcement more than a conventional static build directory.

---

# 11. Concept 4: Artifact Half-Lives

Different artifact classes should decay at different rates.

Example policy:

| Artifact class | Suggested default behavior |
|---|---|
| Current fingerprint metadata | Very long retention |
| Current dependency metadata | Long retention |
| Frequently reused incremental state | Long retention |
| Current codegen state | Medium-long |
| Recently used test binaries | Medium |
| Example binaries | Short |
| Benchmark artifacts | Short unless active |
| Superseded feature variant | Very short |
| Obsolete compiler-version state | Immediate expiration |
| Invalidated target/profile state | Immediate expiration |

Reuse extends lifetime.

Supersession shortens lifetime.

Storage pressure accelerates all decay except protected high-value state.

---

# 12. Concept 5: Semantic Supersession

Age should not be the strongest cleanup signal.

Many events provide much stronger evidence that an artifact has become useless.

Examples:

```text
rustc version changed
target triple changed
dependency version replaced
feature configuration replaced
profile configuration changed
artifact hash superseded
build-script input permanently changed
```

When Cargo can prove:

```text
this artifact cannot satisfy the current build graph
```

its retention score should collapse immediately.

This gives us three broad categories:

### Active

Directly relevant to the current development state.

### Historical but plausible

Not currently active, but reasonably likely to return.

Example:

```text
feature toggled during recent experimentation
test target used yesterday
```

### Semantically dead

No realistic path to reuse.

Example:

```text
artifact generated by an incompatible compiler version
```

Semantically dead artifacts should not require a 30-day expiration timer.

## 12.1 How supersession can actually be detected (verified constraints)

Research against Cargo's internals establishes what an external detector can and cannot do:

- `.fingerprint/` stores per-unit records of rustc version, features, profile, and dependency hashes — but most fields are **opaque `u64` hashes of Cargo-internal structures**. An external tool cannot recompute the "live" hash set from `cargo metadata`; reconstructive detection would mean vendoring Cargo internals per version. ([fingerprint module docs](https://doc.rust-lang.org/beta/nightly-rustc/cargo/core/compiler/fingerprint/index.html))
- The practical external liveness oracle is **observational, not reconstructive**: run a no-op build and treat fingerprint units whose `invoked.timestamp` refreshes as the live set (optionally cross-checked against nightly `cargo --unit-graph`, which represents per-unit features that `cargo metadata` fundamentally cannot).
- Toolchain-version supersession already ships in `cargo-sweep --installed`; the novel ground is stale dependency-version, feature-set, and profile pruning.
- Safety constraints: some outputs are **not filename-hash-isolated** (dylibs; units without Metadata share fingerprint directories), so naive hash-diff deletion is unsafe; any external tool must take the `<profile>/.cargo-lock`; and the fingerprint format is internal with no stability guarantee, while the target-dir layout is actively being reorganized upstream (build-dir split, finer-grain locking).

---

# 13. Concept 6: Nutrient Resorption

Before deleting large compiler state, attempt to extract the small part that remains valuable.

Example:

```text
OLD SESSION
4.2 GB
```

Potentially contains:

```text
useful dependency information
stable hashes
expensive query summaries
debug type information
compiler hotness statistics
```

Instead of:

```text
rm -rf session
```

perform:

```text
4.2 GB historical session
       ↓
extract 250 MB valuable core
       ↓
discard 3.95 GB
```

This is **semantic decomposition** rather than simple GC.

---

# 14. Concept 7: Hot, Warm, Cold, Dead Storage

A mature implementation could use storage tiers.

## Hot

```text
uncompressed
directly mmap/readable
optimized for latency
```

Examples:

- current incremental state;
- currently active dependency metadata.

## Warm

```text
fast compression
cheap rehydration
```

Examples:

- test artifacts used recently;
- previous incremental generation.

## Cold

```text
semantic spore
heavier compression
partial regeneration acceptable
```

Examples:

- alternate configuration that might return.

## Dead

```text
delete
```

Examples:

- incompatible toolchain artifacts;
- superseded configurations with negligible reuse probability.

---

# 15. Concept 8: Disk-Pressure Homeostasis

Fixed cache limits are useful but incomplete.

The cache should respond to the actual machine.

Example behavior:

```text
> 80 GB free
normal/high-performance caching

30–80 GB free
normal consolidation

15–30 GB free
compress warm state

8–15 GB free
sporulate cold state

< 8 GB free
aggressive reclamation
protect only highest-value state
```

This can be modeled through a disk-pressure penalty.

Let \(D\) be free disk space.

Optimize:

\[
E[\text{future compilation time}]
+
\lambda(D)\times\text{storage usage}
\]

where:

```text
lots of free disk
λ(D) ≈ low

little free disk
λ(D) ≈ high
```

The system naturally shifts from:

```text
performance-first
```

to:

```text
survival-first
```

without waiting for the filesystem to reach `ENOSPC`.

An especially useful user-facing control may therefore be:

```toml
[cache]
minimum-free-space = "20GB"
```

rather than only:

```toml
max-size = "10GB"
```

---

# 16. What We Do Not Yet Know

The proposed system depends on several unanswered questions.

The most important is:

> **How much of a large Rust incremental cache actually contributes materially to the next few builds?**

Possible result A:

```text
target/incremental = 8 GB

1.5 GB contains 90% of useful speedup
remaining 6.5 GB provides diminishing returns
```

This would strongly validate Rust Spore.

Possible result B:

```text
target/incremental = 8 GB

7.2 GB required to preserve warm-build performance
```

This would imply representation-level compression or rustc architectural changes are necessary.

This question should be measured before committing to a large implementation.

---

# 17. Research Program

The project should proceed through progressively more invasive experiments.

Do not begin by modifying rustc.

First understand the build state.

---

# 18. Phase 0 — Baseline Characterization

## Objective

Determine where storage goes.

## Candidate workloads

The benchmark suite should include several project types.

### Small web service

Examples of characteristics:

```text
Tokio
Serde
Axum/Actix
SQL client
TLS
```

### Medium application

Examples:

```text
GUI or desktop application
moderate dependency graph
procedural macros
multiple binaries
```

### Large workspace

Examples:

```text
many internal crates
tests
build scripts
feature combinations
```

### Graphics-heavy project

Examples:

```text
Bevy
wgpu
large dependency graph
substantial generic code
```

### Macro-heavy project

Examples:

```text
Serde derives
SQLx macros
large procedural macro usage
```

### Real open-source compiler/tooling project

A genuinely large Rust workspace should be included to expose pathological behavior.

---

# 19. Baseline Measurements

For every project record:

```text
source size
dependency count
crate count
target directory size
file count
cold build time
warm no-op build time
single-function edit build time
cross-module edit build time
dependency/API edit build time
test build time
link time
peak disk usage
```

Break storage down into:

```text
target/debug/deps
target/debug/incremental
target/debug/build
target/debug/.fingerprint
test binaries
examples
bench artifacts
debug information
other files
```

Record both:

```text
logical file size
physical allocated size
```

because sparse/compressed filesystems can differ.

## Baseline configuration

Every baseline must first apply the free, stable configuration wins — otherwise Spore's measured savings will be inflated by storage that a `Cargo.toml` edit could have reclaimed:

```toml
[profile.dev]
debug = "line-tables-only"

[profile.dev.package."*"]
debug = 0
```

`split-debuginfo` need not be set: `unpacked` is already the macOS default, and on Linux splitting relocates rather than shrinks debug data.

Each baseline must also declare its rust-analyzer posture — shared `target/` (default) or isolated `target/rust-analyzer` (`cargo.targetDir = true`) — and count any RA duplication in disk totals.

---

# 20. Phase 1 — Artifact Access Tracing

## Objective

Determine what existing cache state is actually touched during realistic incremental builds.

Instrumentation should capture file-level access.

Verified per-platform instrumentation stack (2026):

| Platform | Primary | Fallback | Notes |
|---|---|---|---|
| Linux | fanotify (`FAN_OPEN`/`FAN_ACCESS`) | eBPF, strace | purpose-built per-file notification API, path-capable |
| macOS | `eslogger` (EndpointSecurity CLI) | `fs_usage -w -f filesys` | macOS ≥ 13; needs root + Full Disk Access; JSON output |
| Windows | ETW (`Microsoft-Windows-Kernel-File`) | ProcMon export | native kernel file-I/O provider |
| All | `RUSTC_WRAPPER` interception | — | unprivileged and stable, but sees invocations/args, not file I/O |

Constraints established by research:

```text
APFS atime updates are lazy (no strictatime by default) —
timestamps cannot answer "was this file read during the last build"
on macOS

dtrace/opensnoop are blocked by SIP on modern macOS —
not viable for a distributable tool

a custom EndpointSecurity client requires an Apple-approved
restricted entitlement — eslogger is the practical path

rustc -Zself-profile records compiler-internal queries/timings,
not OS file access

cargo --unit-graph is nightly-only; cargo --build-plan was
removed entirely — do not build on it
```

This motivates a two-tier design: a **privileged measurement tier** (fanotify / eslogger / ETW) used during the research phases, and an **unprivileged always-on tier** (`RUSTC_WRAPPER` + fingerprint `invoked.timestamp` observation) that can ship inside the tool itself.

For each build, record:

```text
artifact path
bytes read
bytes written
read count
write count
access ordering
compiler phase
wall-clock timestamp
```

Then calculate:

```text
total target size
total bytes actually read
fraction never touched during N future builds
```

Example hypothetical result:

```text
target total              14.8 GB

read in next build         3.4 GB

read in next 20 builds     5.1 GB

never touched              9.7 GB
```

That would immediately demonstrate large reclaimable potential.

---

# 21. Phase 2 — Realistic Edit Workload

A benchmark must not consist only of repeatedly building identical source.

Create a repeatable edit trace.

Example sequence:

```text
1. Modify body of local function
2. Build
3. Modify another local function
4. Build
5. Add struct field
6. Build
7. Modify trait implementation
8. Build
9. Change public function signature
10. Build
11. Add unit test
12. cargo test
13. Modify dependency-facing type
14. Build
15. Enable feature
16. Build
17. Revert feature
18. Build
19. Update dependency
20. Build
```

Replay the same trace across experimental cache policies.

For open-source projects, historical Git commit sequences can also provide realistic edit workloads.

---

# 22. Phase 3 — Artifact Ablation

This is the most important experiment.

## Objective

Estimate the performance value of different artifact groups.

Procedure:

1. Produce a stable warm build state.
2. Clone the `target/` directory.
3. Remove selected artifact groups.
4. Perform the same edit.
5. Measure build-time penalty.
6. Repeat multiple times.
7. Calculate:

\[
\frac{\text{build latency increase}}
{\text{bytes removed}}
\]

Example:

| Group removed | Space recovered | Incremental penalty |
|---|---:|---:|
| A | 1.8 GB | +0.2 s |
| B | 950 MB | +0.4 s |
| C | 600 MB | +14 s |
| D | 1.2 GB | +1.7 s |
| E | 300 MB | +19 s |

This tells us:

```text
A → excellent deletion target
B → excellent deletion target
D → probably worthwhile
C → high-value cache
E → extremely high-value cache
```

This experiment converts intuition into engineering data.

## Ablation units must align with rustc invalidation boundaries

Verified against rustc's incremental-persistence code (`rustc_incremental/src/persist/{fs,load,work_product}.rs`), the files inside an incremental session have **heterogeneous invalidation semantics**:

```text
dep-graph.bin missing or corrupt
    → rustc deletes the entire session directory contents;
      full non-incremental recompute of that crate (all-or-nothing)

query-cache.bin missing (dep graph intact)
    → source code suggests graceful fallback to an empty cache,
      but EMPIRICALLY UNSAFE: observed rustc ICE
      ("Found unstable fingerprints … incremental verify failure")

per-CGU work-product file missing
    → per the source, rustc reconciles work products at load time and
      regenerates only the affected CGUs (not yet re-verified empirically)
```

**Empirical result (2026-08, rustc 1.96.0, rust-lang/cargo workspace):** deleting all
`query-cache.bin` files while leaving `dep-graph.bin` in place produced an internal
compiler error on the next incremental build ("encountered incremental compilation
error with type_of(...)", "Found unstable fingerprints"). rustc treats a *finalized
session directory* as internally consistent; deleting individual files inside it
violates that invariant even where load-time code appears tolerant. The practical
consequence for any external tool:

> **The per-crate session directory is the atomic unit of external incremental-state
> deletion. Intra-session file deletion is not merely costly — it can break the
> compiler.**

This also refines the proposal's correctness invariant: "a missing cache entry may
cause additional compilation but must never alter output semantics" holds only at
rustc's supported granularities, not for arbitrary byte-level ablation.

Valid ablation units for external tools, coarse to fine:

1. entire `incremental/` directory — total incremental loss, always safe
2. per-crate incremental dir (`incremental/{crate}-{hash}/`) — total incremental loss for one crate
3. per-crate `deps/*.rlib` + `.rmeta` + `.fingerprint/` entry — controls whole-crate rebuild decisions

Finer intra-session units (query cache, individual work products) must be treated as
research-only until each is empirically validated per rustc version — never ablate
`dep-graph.bin`, `work-products.bin`, or `query-cache.bin` individually.

Two further facts constrain the experiment design:

- Cargo's `.fingerprint` freshness check gates whether rustc runs at all, so incremental-file ablation only manifests on the next *source-changing* rebuild, not on a no-op build.
- rustc already garbage-collects old finalized session directories at startup, keeping only the newest per crate — so long-term `incremental/` accumulation is bounded, and Phase 0's size breakdown should verify where accumulation actually concentrates (`deps/`, debug info, stale top-level artifacts).

---

# 23. Phase 4 — Build the Cache Value Curve

Rank artifacts or artifact groups by measured value density.

Then progressively retain:

```text
top 5%
top 10%
top 20%
top 40%
top 60%
top 80%
100%
```

At each level measure build time.

Plot:

```text
incremental build performance
versus
retained cache size
```

The most important question is whether a knee exists.

Example desirable result:

```text
cache retained      speedup retained

10%                 55%
20%                 78%
30%                 91%
40%                 95%
60%                 98%
100%                100%
```

If 30% of storage yields 91% of warm-cache benefit, the project becomes extremely promising.

If the curve is almost linear, semantic pruning has limited potential.

---

# 24. Phase 5 — Compression Characterization

For each artifact category benchmark:

```text
LZ4
Zstd level 1
Zstd level 3
filesystem-native compression
no compression
```

Measure:

```text
compression ratio
compression throughput
decompression throughput
CPU overhead
build latency impact
memory usage
energy use if practical
```

The important metric is not merely compression ratio.

It is:

\[
\frac{\text{bytes saved}}
{\text{additional build latency}}
\]

Some artifacts may compress exceptionally well and still remain cheap to access.

Others may not justify compression.

---

# 25. Phase 6 — Hot/Warm Tier Prototype

Before changing rustc internals, implement an external prototype.

Possible design:

```text
target/
   hot/

.spore/
   warm/
```

When idle:

```text
low-value artifact
      ↓
compress
      ↓
move to warm tier
```

Before build:

```text
required artifact absent?
      ↓
restore from warm
      ↓
or allow rustc to regenerate
```

This prototype will reveal whether transparent storage tiering alone provides sufficient benefit.

---

# 26. Phase 7 — Sleep Consolidation Experiment

Simulate a development day.

Example:

```text
200 edit/build cycles
20 test cycles
3 feature changes
2 dependency changes
```

At the end:

```text
target = 17 GB
```

Run consolidation.

Compare strategies:

### Strategy A

No cleanup.

### Strategy B

`cargo clean`.

### Strategy C

Age-based cleanup.

### Strategy D

LRU.

### Strategy E

Compression only.

### Strategy F

Value-density retention.

### Strategy G

Value-density + compression.

### Strategy H

Semantic spore prototype.

Next morning run the same representative edit.

Record:

```text
disk footprint after sleep
first build latency
second build latency
time to return to warm state
CPU cost of consolidation
I/O cost of consolidation
```

---

# 27. Phase 8 — Semantic Spore Prototype

If previous phases show that substantial state can be discarded safely, begin modifying compiler integration.

The spore format should initially target coarse-grained state.

Potential candidates:

```text
dependency graph summaries
selected compiler query outputs
stable hashes
selected MIR
metadata
hot code-generation units
artifact value statistics
```

The design goal is not maximum compression.

It is:

> maximum warm-build performance per retained byte.

---

# 28. Phase 9 — Rehydration Benchmark

For each spore build measure:

```text
normal warm build
spore activation build
partially cold build
fully clean build
```

Example success profile:

```text
warm                 2.5 s
spore                3.5 s
cold                75.0 s
```

while storage might be:

```text
warm cache           8.0 GB
spore                 1.5 GB
clean                 0 GB
```

This would represent:

```text
81% disk reduction
with only
1 second additional startup-build latency
```

That would be highly compelling.

---

# 29. Phase 10 — Resource-Pressure Testing

Artificially constrain free storage.

Example environment:

```text
100 GB free
50 GB free
25 GB free
15 GB free
8 GB free
4 GB free
```

Observe whether the system gradually changes behavior.

Desired:

```text
storage pressure rises
        ↓
cold compression increases
        ↓
low-value state is discarded
        ↓
high-value state protected
        ↓
build continues successfully
```

Undesired:

```text
storage pressure rises
        ↓
cache continues growing
        ↓
filesystem full
        ↓
linker/compiler failure
```

---

# 30. Phase 11 — Supersession Testing

Generate artifacts under:

```text
compiler version A
dependency graph A
feature set A
profile A
```

Then transition independently to:

```text
compiler version B
dependency graph B
feature set B
profile B
```

Verify the system correctly detects which artifacts:

```text
remain useful
could plausibly return
are semantically dead
```

This test is critical because supersession-based deletion should produce essentially free storage wins.

---

# 31. Phase 12 — Correctness Testing

Rust Spore must never change compilation correctness.

The invariant is:

> A missing cache entry may cause additional compilation but must never alter output semantics.

Testing should include:

```text
clean build hashes
spore build hashes
incremental build hashes
test outcomes
compiler diagnostics
debugging behavior
```

Where reproducible output is expected, outputs should match.

Where binaries are nondeterministic because of timestamps or metadata, semantic/test equivalence should be verified.

---

# 32. Failure-Mode Tests

Explicitly test:

### Interrupted consolidation

Kill the process mid-consolidation.

Expected:

```text
no corruption of source
cache safely recoverable
compiler can rebuild
```

### Power loss

Simulate incomplete metadata update.

Expected:

```text
transactional manifest recovery
or safe cache invalidation
```

### Corrupted spore

Expected:

```text
detect corruption
discard state
recompile
```

### Rust compiler upgrade

Expected:

```text
incompatible state invalidated
```

### Disk becomes full during build

Expected:

```text
emergency reclamation where safe
clear error otherwise
never corrupt project
```

### Concurrent Cargo processes

Expected:

```text
correct locking
no cross-process corruption
```

---

# 33. Performance Success Criteria

The first serious prototype should target measurable goals.

## Minimum viable success

On representative large Rust projects:

```text
≥ 30% reduction in steady-state target storage

while preserving

≥ 90% of warm incremental-build performance
```

## Strong success

```text
≥ 50% storage reduction

while preserving

≥ 95% of warm incremental-build performance
```

## Breakthrough result

```text
≥ 70% storage reduction

while preserving

≥ 90–95% of warm incremental performance
```

across several major workload classes.

---

# 34. User Experience

The ideal user should not need to understand the architecture.

Normal workflow remains:

```bash
cargo build
cargo test
cargo run
```

Optional configuration might be:

```toml
[build-cache]
mode = "adaptive"
minimum-free-space = "20GB"
idle-consolidation = true
```

Advanced users might specify:

```toml
[build-cache]
target-size = "8GB"
preserve-incremental-performance = 0.95
compression = "adaptive"
```

The system could expose diagnostics:

```bash
cargo cache status
```

Example:

```text
Rust Build Cache

Current size                  8.7 GB
Configured soft budget       10.0 GB
Free system storage          34.2 GB

Active incremental state      3.1 GB
Current dependencies          2.4 GB
Debug information             1.0 GB
Warm compressed state         1.3 GB
Cold state                    0.6 GB
Immediately reclaimable       0.3 GB

Estimated clean-build cost   84.7 s
Estimated protected speedup  79.2 s

Cache efficiency:
9.1 build-seconds saved / GB
```

And:

```bash
cargo cache explain
```

could show:

```text
Why is target using 8.7 GB?

3.1 GB retained because it participated in 91% of recent builds.
2.4 GB represents active dependency artifacts.
1.0 GB contains current debugging information.
1.3 GB is compressed historical state.
0.6 GB represents recently used tests.
0.3 GB is reclaimable and will be removed during idle consolidation.
```

This would also solve a major observability problem.

Today developers often know only:

```bash
du -sh target
```

They do not know **why** those bytes exist.

---

# 35. Proposed Internal Architecture

A possible high-level implementation:

```text
                     Cargo
                       │
                       │ build graph
                       ▼
              ┌──────────────────┐
              │ Artifact Registry│
              └────────┬─────────┘
                       │
        ┌──────────────┼───────────────┐
        │              │               │
        ▼              ▼               ▼
  Access Tracker   Cost Profiler   Supersession
                                      Detector
        │              │               │
        └──────────────┼───────────────┘
                       ▼
               ┌──────────────┐
               │Value Engine  │
               └──────┬───────┘
                      │
       ┌──────────────┼─────────────┐
       │              │             │
       ▼              ▼             ▼
     HOT            WARM          DEAD
       │              │             │
       │              ▼             ▼
       │         Compressor       Delete
       │              │
       │              ▼
       │             SPORE
       │              │
       └──────────────┤
                      ▼
                  Rehydrator
```

---

# 36. Artifact Registry

Every managed unit requires metadata.

Potential structure:

```rust
struct ArtifactRecord {
    artifact_id: ArtifactId,
    kind: ArtifactKind,
    size_bytes: u64,

    created_generation: u64,
    last_used_generation: u64,
    use_count: u64,

    estimated_regeneration_ns: u64,

    compiler_version: CompilerVersion,
    target: TargetTriple,
    profile: ProfileHash,
    dependency_hash: Hash,

    superseded: bool,

    compression_ratio: Option<f32>,

    retention_score: f64,
}
```

This does not imply that every filesystem object needs individual tracking forever.

Artifacts can initially be grouped at coarse granularity.

---

# 37. Retention Score

A starting model:

\[
score(a)=
\frac{
reuse(a)
\times
regen(a)
\times
relevance(a)
}{
size(a)
}
\]

where:

### Reuse

Derived from:

```text
frequency
recency
build-pattern recurrence
```

### Regeneration

Measured rather than guessed when possible.

### Relevance

Includes:

```text
current compiler compatibility
current feature graph
current dependency graph
active target/profile
```

### Size

Actual physical storage consumed.

Then:

```text
high score → protect
medium score → compress
low score → sporulate or delete
zero score → delete
```

---

# 38. Prediction Without Machine Learning

No AI model is required initially.

A surprisingly capable predictor can use:

```text
exponential recency decay
access count
dependency-graph proximity
artifact class
regeneration measurement
supersession
recent edit locality
```

Only after this baseline should ML be considered.

A complex model is unjustified unless it materially beats simple policies.

---

# 39. Why This May Beat LRU

LRU tracks one dimension:

```text
recent access
```

Rust Spore tracks:

```text
recent access
frequency
size
rebuild cost
semantic compatibility
graph locality
supersession
compression potential
storage pressure
```

LRU may keep:

```text
2 GB artifact used once yesterday
```

and remove:

```text
100 MB artifact used constantly until two days ago
```

A value-density policy can make the opposite—and likely better—decision.

---

# 40. Dependency-Graph Locality

Source activity may predict future build activity.

If the developer repeatedly edits:

```text
parser
```

and its active compilation neighborhood is:

```text
lexer
  ↓
parser
  ↓
AST
  ↓
type checking
```

that region should receive additional retention weight.

Rarely touched branches can decay faster.

This could provide a useful signal without any generalized AI prediction.

---

# 41. Why Transparent Compression Alone Is Insufficient

Compression is valuable but not enough.

Suppose:

```text
target = 12 GB
```

and compression yields:

```text
6 GB
```

Useful.

But if 4 GB of the compressed state will never be reused, we're spending:

```text
CPU
I/O
metadata
complexity
```

preserving worthless data.

The proper sequence is:

```text
1. determine value
2. delete dead state
3. semantically reduce low-value state
4. compress retained state
```

not:

```text
compress everything
```

---

# 42. Why Garbage Collection Alone Is Insufficient

GC can eliminate stale state.

But assume the active useful state itself is:

```text
8 GB
```

on a storage-constrained machine.

GC cannot solve that without harming build time.

At that point we need:

```text
semantic reduction
compression
alternative restart representation
```

The project therefore intentionally distinguishes:

```text
garbage problem
```

from:

```text
representation problem
```

---

# 43. Open Research Questions

The most important unresolved questions are:

1. **What fraction of current Rust build-state storage is semantically dead?**

2. **What fraction is active but low-value?**

3. **Which artifact categories dominate storage?**

4. **Which categories dominate incremental performance?**

5. **Does incremental performance exhibit diminishing returns with retained state?**

6. **How compressible are each of the major artifact classes?**

7. **Can frequently needed compiler state be identified reliably from access history?**

8. **Can some compiler representations be regenerated more cheaply than they are stored?**

9. **Can old incremental sessions be semantically reduced rather than deleted?**

10. **What is the minimum restart state required to approach warm-build performance?**

11. **Can consolidation run entirely during idle time without affecting development latency?**

12. **How should cache policy react to SSD pressure?**

13. **Can compiler-version and feature supersession eliminate significant storage immediately?**

14. **How should concurrent builds affect artifact fitness?**

15. **Would reducing filesystem object count itself improve build performance?**

That last question matters because excessive artifact accumulation may eventually hurt filesystem and Cargo lookup behavior.

The storage optimization may therefore sometimes improve compilation speed rather than merely preserve it.

---

# 44. Engineering Risks

## Risk 1 — Most state may genuinely be necessary

If performance degrades nearly linearly with retained cache size, semantic pruning has weak upside.

Mitigation:

Perform the ablation study before implementing a large architecture.

---

## Risk 2 — Measuring regeneration cost may itself be expensive

Mitigation:

Use coarse artifact groups and statistical sampling first.

---

## Risk 3 — Compression may increase build latency

Mitigation:

Only compress warm/cold state and use fast algorithms.

---

## Risk 4 — Artifact semantics may be deeply coupled to rustc internals

Mitigation:

Begin outside rustc.

Move into compiler integration only after empirical evidence justifies it.

---

## Risk 5 — Access history may poorly predict future use

Mitigation:

Combine history with semantic signals such as:

```text
active dependency graph
current compiler version
feature configuration
edit locality
```

---

## Risk 6 — Complexity could outweigh storage benefit

Mitigation:

Benchmark against simple baselines:

```text
cargo clean
age-based GC
LRU
compression only
```

A complex system should only survive if it meaningfully outperforms them.

---

## Risk 7 — Upstream Cargo work may obsolete the tool

Target-dir GC (cargo#13136) and the per-user shared build cache (cargo#5931) are open upstream design work. If they land, an external tool that only does GC duplicates them.

Mitigation:

Build the observability and value-measurement layers first — they remain valuable regardless of who ships the GC. Align the design with the fingerprint-keyed, pluggable-cache direction upstream, and treat Milestone 7 as engagement with those issues rather than a competing proposal.

---

## Risk 8 — Cargo's internal formats are unstable

`.fingerprint/` is an internal format with no stability guarantee, and the target-dir layout is actively being reorganized (build-dir split, finer-grain locking).

Mitigation:

Pin supported Cargo versions per release. Prefer observational signals (`invoked.timestamp` refresh on a no-op build) over parsing internal hashes. On any parse failure or unknown layout, fail safe to "keep".

---

## Risk 9 — The value curve may be discontinuous, and fine-grained ablation can be unsafe

This sharpens Risk 1 with verified compiler behavior: `dep-graph.bin` is all-or-nothing per crate. Worse, empirical testing (2026-08, rustc 1.96.0, cargo workspace) showed that deleting `query-cache.bin` inside finalized sessions — which a source reading suggested was graceful — actually **ICEs the compiler** ("incremental verify failure"). If most incremental value sits at per-crate session granularity, retention collapses into a per-crate keep/drop decision and the "retain the top N% of bytes" strategy loses resolution — and sub-session retention may be impossible without rustc changes.

Mitigation:

Run Phase 3 ablation strictly at the empirically validated units (whole sessions, per-crate dirs) before designing any retention policy; report the value curve per unit class, not per byte; and treat every finer granularity as requiring per-rustc-version empirical validation. Sub-session semantic spores (Concept 2) are therefore a rustc-integration deliverable, not an external-tool deliverable.

---

## Risk 10 — Measurement itself requires privileges on macOS and Windows

`eslogger` needs root plus Full Disk Access; ETW needs administrator rights; APFS timestamps cannot substitute. A shipped developer tool cannot depend on any of these.

Mitigation:

Two-tier instrumentation: privileged OS tracing only during the research phases, and an unprivileged `RUSTC_WRAPPER` + fingerprint-timestamp tier inside the shipped tool.

---

# 45. Development Roadmap

## Milestone 1 — Observability

Deliver:

```text
target analyzer
artifact categorization
size attribution
access tracing
```

Output:

```text
where every GB went
```

This alone could become a useful developer tool.

---

## Milestone 2 — Value profiler

Deliver:

```text
artifact access history
regeneration-cost estimates
value-per-byte ranking
```

Output:

```text
which bytes are actually buying compile speed
```

---

## Milestone 3 — Offline pruning simulator

Do not delete live state.

Instead simulate policies against recorded workloads:

```text
LRU
age-based
size-based
value-density
supersession-aware
```

Estimate:

```text
storage footprint
expected build penalty
```

---

## Milestone 4 — Safe external prototype

Build an opt-in tool capable of:

```text
identifying dead state
compressing cold state
restoring state when necessary
```

No rustc patches required.

---

## Milestone 5 — Adaptive resource-pressure policy

Add:

```text
minimum-free-disk guarantees
soft cache budgets
automatic idle consolidation
```

---

## Milestone 6 — rustc integration experiment

Only now explore:

```text
incremental-state decomposition
semantic spores
partial query retention
compiler-aware rehydration
```

---

## Milestone 7 — Upstream proposal

If results are strong, prepare a formal proposal containing:

```text
benchmark data
storage/performance curves
architecture
failure analysis
compatibility model
prototype results
```

for Cargo/rustc maintainers.

---

# 46. First Prototype That Should Actually Be Built

The first implementation should **not** attempt to solve everything.

Build:

## `cargo-spore inspect`

Its job:

```text
observe one workspace
```

and answer:

```text
What is consuming storage?

Which artifacts were actually read during subsequent builds?

How old are they?

Which build configuration produced them?

How compressible are they?

How expensive are they to regenerate?

Which appear semantically obsolete?
```

Example:

```text
$ cargo spore inspect

Workspace build state: 14.8 GB

ACTIVE HIGH-VALUE
4.1 GB
Estimated build time protected: 71.4 s

ACTIVE LOW-VALUE
2.0 GB
Estimated build time protected: 3.2 s

HISTORICAL / POSSIBLY REUSABLE
3.3 GB

SEMANTICALLY OBSOLETE
3.7 GB

UNCATEGORIZED
1.7 GB

Potential immediate recovery:
3.7 GB

Potential recovery with <5% predicted build penalty:
5.4 GB
```

That would give us the empirical foundation required before implementing automatic deletion.

---

# 47. Experimental Decision Gate

After the measurement phases, stop and evaluate.

Proceed with semantic-cache development only if the data demonstrates something similar to:

```text
≤ 40% of build-state bytes
deliver
≥ 85–90% of incremental-build benefit
```

If instead:

```text
80% of bytes
deliver
80% of benefit
```

then selective retention is unlikely to transform the problem.

The project should then pivot toward:

```text
compiler representation compression
restructured incremental state
debug-info architecture
filesystem/object-layout optimization
```

The experiment therefore protects the team from falling in love with the hypothesis.

---

# 48. Long-Term Vision

The ideal Rust development system would behave roughly as follows.

A developer opens a project.

During active work:

```text
Cargo aggressively optimizes for iteration speed.
```

Artifacts repeatedly contributing to builds become strongly reinforced.

State associated with current edits remains hot.

Tests and alternate configurations remain available while actively used.

When the developer stops:

```text
the workspace enters consolidation.
```

Cargo/rustc:

```text
removes impossible-to-reuse state
extracts useful information from superseded sessions
compresses warm artifacts
creates restart-oriented spores
preserves expensive high-value state
```

If the SSD becomes constrained:

```text
low-value state disappears first.
```

The system never needs to ask:

> Should I wipe the entire cache?

The next morning, the project resumes with a minor rehydration cost rather than a clean build.

Over months of development:

```text
target/
```

does not become an archaeological record of every compilation state the project has ever experienced.

It becomes a **self-regulating working memory**.

---

# 49. Core Principle

The fundamental insight of Rust Spore is not compression.

It is not garbage collection.

It is not deduplication.

It is this:

> **A build system should store computation according to the future time that computation is expected to save, not merely because the computation happened once.**

The correct unit of value is therefore not:

```text
artifact
file
timestamp
```

but:

```text
future compilation time saved
per byte retained
```

Once that becomes the optimization target, many previously separate ideas fit naturally together:

```text
garbage collection
compression
incremental compilation
artifact aging
disk budgets
compiler profiling
cache eviction
semantic reduction
idle consolidation
```

They become different mechanisms serving the same objective.

---

# 50. Final Hypothesis

Today's Rust development cache effectively assumes:

> If intermediate state might help later, keep it.

Rust Spore proposes:

> Keep intermediate state only in proportion to the expected future computation it saves.

And when a project becomes inactive:

> Do not preserve the entire working compiler state. Preserve the smallest restart representation capable of recovering most of its benefit.

In biological terms:

```text
do not preserve the tree

preserve the seed
```

In compiler terms:

```text
do not preserve every expensive intermediate artifact

preserve the information that makes reconstructing the useful ones cheap
```

The project succeeds if we can demonstrate that the useful performance information encoded in a multi-gigabyte Rust build directory has a substantially smaller **effective representation**.

The first job of the engineering team is therefore not to design that representation.

It is to discover whether it exists.

That discovery should be driven by instrumentation, ablation, realistic edit traces, compression analysis, regeneration measurements, and performance-per-byte curves.

If the resulting measurements reveal a strong knee in the curve, Rust Spore becomes more than a storage-cleanup utility.

It becomes a new model for incremental compiler-state management:

**fast while awake, compact while dormant, adaptive under pressure, and always safely regenerable.**

---

# Appendix A — First prototype measurements (2026-08)

All numbers from the `cargo-spore` prototype on rust-lang/cargo @ 0.97.0
(rustc 1.96.0 stable, aarch64-apple-darwin, check profile; probe edit =
touch `src/cargo/lib.rs`; warm baseline 1.97 s median).

## A.1 Ablation (Phase 3, invalidation-aligned units)

| Group | Freed | Rebuild | Penalty | Value density |
|---|---:|---:|---:|---:|
| query-cache.bin only | 51.2 MiB | ICE | — | UNSAFE (reproducible rustc ICE) |
| dep-graph.bin only | 168.5 MiB | 9.28 s | +7.31 s | ≡ whole-session loss |
| incremental/ (all) | 240.5 MiB | 9.32 s | +7.34 s | ~31 s/GiB |
| build/ | 97.3 MiB | 30.77 s | +28.79 s | ~303 s/GiB |
| .fingerprint/ | 460.8 KiB | 22.68 s | +20.70 s | ~47,000 s/GiB |

Findings: (1) value density spans three orders of magnitude across artifact
classes, confirming the core hypothesis; (2) deleting dep-graph.bin is
empirically identical to deleting the whole session, as the source analysis
predicted; (3) intra-session deletion (query-cache.bin) is compiler-breaking,
not merely costly — the session directory is the atomic external unit.

## A.2 Sleep/wake prototype (Concept 8.1/8.2, Milestone 4)

| Strategy | Sleeping size | Reduction | Wake | First build | Second build |
|---|---:|---:|---:|---:|---:|
| Compress all (LZ4) | 369 MiB | 47.1% | 5.97 s | 5.06 s | ~2.0 s |
| Drop incremental + compress | 192 MiB | 71.5% | 3.78 s | 12.76 s | 1.98 s |

The second strategy — directly justified by the ablation value table — meets
the §33 "breakthrough" criterion: ≥70% storage reduction with warm performance
fully preserved after a one-time wake build. Phase 1 participation data from
the same workspace: a one-file edit rebuilds 3 of 393 units and leaves 96% of
stored bytes untouched.

## A.3 Engineering lessons paid for empirically

- Restored artifacts must preserve executable permissions (build scripts
  otherwise fail with "Permission denied") **and exact mtimes** — restore-order
  timestamps caused cargo to treat 246/393 units as stale (86.6 s of rustc
  recompilation) because freshness compares fingerprint vs dependency-output
  mtimes.
- Setting RUSTC_WRAPPER for tracing causes no fingerprint invalidation on
  stable Cargo (traced no-op check: 0/393 units rebuilt) — regeneration-cost
  measurement is free.

## A.4 Cross-project and multi-workspace generality

The same sleep policy (drop incremental + LZ4-archive the rest, exact
mtime/permission preservation) was validated on four project classes:

| Project | Class | Build | Warm | Sleeping reduction | Wake | 1st build | 2nd build |
|---|---|---|---:|---:|---:|---:|---:|
| cargo 0.97.0 | large workspace | check | 1.97 s | 71.5% | 3.8 s | 12.8 s | 1.98 s |
| ripgrep | CLI | full build | 1.2 s | 64.5% | 2.5 s | 2.0 s | 0.8 s |
| helix | editor workspace | check | 3.4 s | 72.3% | 2.9 s | 6.7 s | 3.1 s |
| zola | dependency-heavy app | check | 1.6 s | 59.4% | 5.2 s | 9.9 s | 0.8 s |
| bevy + examples | graphics engine (222.3 GiB) | full build | 3.7 s | **98.0%** | 11.8 s | 70.8 s | 3.6 s |

The bevy case is the §3.5 story measured at extreme scale: 86.6% of the
222.3 GiB was linked example binaries (~1 GiB each, ~84% DWARF per
bevyengine/bevy#21938), i.e. pure relink products. Deleting them plus
incremental (201.2 GiB total) and archiving the 13.4 GiB core at LZ4 ratio
0.34 left 4.5 GiB — sleep took 46 s, wake 11.8 s, and the second post-wake
build matched the warm baseline exactly.

Fleet mode (the multi-project story of §2.1) slept five workspaces at once:
**2.1 GiB active → 799 MiB (62% fleet-wide reduction)**, woke all five in
16.9 s, with warm builds verified intact afterward. Reduction is consistently
59–72% regardless of project class or build profile, with wake costs in
seconds — strong evidence the approach generalizes beyond a single workload.