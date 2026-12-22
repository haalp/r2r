# Architecture

## The idea

Rattle is close enough to Rust that its compiler takes `.rs` files as they are. In that dialect, overflow and bad indices panic, casts truncate, and every type can be dropped, as in Rust. The compiler then proves the crate memory safe, often with no manual proof.

So a source-to-source translator would be the wrong tool. Most of a crate needs no change, and the part that does need one needs judgment, not rewriting rules. What a port needs is to know, quickly and exactly, **which parts Rattle refuses, and why**. `r2r` is built around that list.

## The stages

```
Cargo crate
    │
    ▼
 1. scan ──► findings (blocker, review, info), as text or JSON
    │
    ▼
 2. port ──► src/ + BUILD.bazel + MODULE.bazel + .bazelversion
    │
    ▼
 3. build ─► Rattle's own errors and open goals, as findings          (planned)
    │
    ▼
 4. fix ───► a copy with safe edits, and Cargo referees
    │
    ▼
 5. lift ──► .rs becomes .rt with #![dialect(Rust)], ready for contracts (planned)
```

Stages 1 and 2 are deterministic and need no Rattle toolchain, so they run anywhere and in milliseconds. Stage 3 onward needs Rattle built on x86-64 Linux.

### 1. scan

`manifest.rs` reads `Cargo.toml`: the edition, the features, the dependencies, a build script, a procedural-macro crate, and which roots the crate has. An optional dependency is a blocker only if a default feature turns it on.

`rules.rs` parses each `.rs` file with `syn` and walks its tree once. `scan.rs` runs that over all files in parallel with `rayon`. A syntax tree can't cross threads, so each thread returns plain findings.

Two details keep the false alarms down:

- **Macros that the crate defines.** An attribute or a derive that Rust doesn't know is a procedural macro, unless the crate has a `macro_rules!` of that name. One file can't know that, so such uses are held back until all files are read.
- **Code under a `cfg`.** Rattle erases what a false `cfg` marks before any other pass. The scanner works a `cfg` out from the features and Rattle's one target, and skips what is erased. Where a `cfg` depends on the build, an unknown macro under it is a review and not a blocker.

### 2. port

`port.rs` refuses a blocked crate unless forced. It copies `src/` unchanged, since `include_str!` and `#[path]` can name any file there, and writes:

| File | Contents |
|---|---|
| `BUILD.bazel` | A `rattle_library` or `rattle_binary`, named after the crate, with `crate_edition`, `crate_features` and, when a constant calls a function, `const_eval` |
| `MODULE.bazel` | A `local_path_override` to your checkout of Rattle |
| `.bazelversion` | The version that Rattle pins |
| `r2r.json` | The scan, for the next stage |

A Rattle package holds one crate. If the Cargo crate has both a library and a binary, `--root` chooses, and the other root stays behind.

### 3. build (done by hand, to be automated)

This was done by hand for 32 crates, and gave rules `S015` to `S017`, `S034`, `S035` and the `const_eval` detection. `docs/RESULTS.md` has the outcome. The plan is to automate it: run `bazel build` on the ported crate and parse what Rattle prints: refused syntax, missing library methods, and goals that it couldn't prove. Each becomes a finding with the same shape as stage 1's. Each one that stage 1 missed is a candidate for a new static rule, so the scanner gets better with every crate.

This stage is also the test of the scanner. A crate that scans as ready and then fails to build is a bug here.

### 4. fix

`fix.rs` copies the crate and edits the copy by position, so comments and layout stay. It plans an edit only where the scan has a blocker of that rule on that line. All edits go in at once, and if `cargo check` fails, they are added one at a time and the ones that break it are dropped. The tests are counted before and after.

The next step is an agent for what has no safe edit, such as a `static mut`, a derive or a dependency:

An agent takes the findings as its task list and edits **the Rust source**, not the port. That keeps `cargo test` as the referee: after each edit, the crate's own tests have to pass as before. Typical edits are a `static mut` to an atomic, a derive to a handwritten impl, and a dependency to a ported copy.

### 5. lift (planned)

Rename a file from `.rs` to `.rt`, add `#![dialect(Rust)]`, and rename what a `.rt` file can't spell (`ghost`, `requires`, `ensures`, `gen`). The file then means the same, and can take its first contract. Rule `S040` already reports those names.

### After that

- **deps**: read `cargo metadata`, port each crate of the graph in dependency order, and wire them together with `deps`.
- **contracts**: propose `requires` and `ensures` from a function's panics and tests, and hand the proofs to Rattle's own agent skill.

## Design rules

- **Every rule cites Rattle's documentation.** A rule without a source is a guess. `docs/RULES.md` has them.
- **Say what was not checked.** A file that doesn't parse is reported and skipped. "Ready" means no known rule fired.
- **Never change a source file's meaning silently.** `port` copies bytes. Stages that edit will show a diff.
- **Fast enough to run on every save.** One pass per file, no type checking, and all cores.

## Known gaps

- Code inside a macro's body or a macro call's arguments is not parsed, so a `static mut` there is missed.
- A blocker under a `cfg` that depends on the build, such as `cfg(test)`, is reported as a blocker, unless it is an unknown macro.
- Open proof goals can't be predicted. Unsafe code usually leaves some, and safe code sometimes does: a loop, or a pointer to a generic function.
- Impls that a macro writes are not seen. `either` has some for `str` (`AsRef<$t>`), so its fixed copy may still be refused.
- Attributes on statements, expressions and parameters are not checked.
- Rattle's library lacks the rarer methods of the usual types. No rule covers that yet, since only a build can tell.
- The rules follow Rattle's initial release (`3237c14`, 17 December 2026).
