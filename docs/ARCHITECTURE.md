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
 3. fix ───► a copy with edits, each accepted by Cargo          (`tree` does this for every dependency)
    │
    ▼
 4. build ─► Rattle's own errors and open goals                  (you run Bazel)
    │
    ▼
 5. cut ───► what Rattle refused is taken out of the copy, with Cargo as the judge. Then build again.
    │
    ▼
 6. lift ──► .rs becomes .rt with #![dialect(Rust)], ready for contracts (planned)
```

Stages 1 to 3 need no Rattle toolchain. Stages 1 and 2 run in milliseconds, and stage 3 takes as long as Cargo does. Stage 4 needs Rattle built on x86-64 Linux.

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

### 3. fix

`fix.rs` copies the crate and edits the copy by position, so comments and layout stay. It plans an edit only where the scan has a blocker of that rule on that line. All edits go in at once, and if `cargo check` fails, they are added by halves, down to single ones, and those that break it are dropped. The crate's tests are counted before and after.

- **Build scripts** (`pin.rs`). Cargo runs the script once. The `cfg`s and variables that it set are written into the source, the code that it generated is copied into `src/`, and the script goes.
- **Derives** (`expand.rs`). A throwaway binary in the same package holds the type, and `rustc` prints what the macro makes of it. So any derive works, and not a list of known ones. Then the dependency on the macro goes.
- **Whole-crate steps** (`steps.rs`): module macros, computed constants, old editions, and x86's own instructions, where a crate has portable code beside them.
- **`--bold`** (`bold.rs`) also takes things away, such as `impl Serialize for Path`. The report says `REMOVED` for each.

`tree.rs` does this for a crate and everything that it depends on, as `cargo metadata` resolves it. It writes one folder that both Bazel and Cargo build. In Cargo the copies replace the crates.io versions through `[patch]`, and `tree` checks that Cargo really took them. A crate that lost something which another one needs is ported again with what its users see left alone.

### 4 and 5. build, then cut

The scanner knows only the rules that someone wrote down. `cut.rs` reads the output of `bazel build -k` instead. For each error it takes out the smallest thing around it: a name in a `use`, a function, an impl. If Cargo then finds that something else needed that, it goes too, up to 24 things. If that doesn't end, everything comes back and the crate stays blocked. Rattle stops at a crate's first errors, so this takes a few rounds.

A cut crate is **not** the crate that was published. It has less in it, and the report lists what. Cargo only says that nothing in this tree needed it.

### 6. lift (planned)

Rename a file from `.rs` to `.rt`, add `#![dialect(Rust)]`, and rename what a `.rt` file can't spell (`ghost`, `requires`, `ensures`, `gen`). The file then means the same, and can take its first contract. Rule `S040` already reports those names.

### After that

- **contracts**: propose `requires` and `ensures` from a function's panics and tests, and hand the proofs to Rattle's own agent skill.

## Design rules

- **Every rule cites Rattle's documentation.** A rule without a source is a guess. `docs/RULES.md` has them.
- **Say what was not checked.** A file that doesn't parse is reported and skipped. "Ready" means no known rule fired.
- **Never change a source file's meaning silently.** `port` copies bytes. `fix`, `tree` and `cut` work on a copy and list their edits.
- **Fast enough to run on every save.** One pass per file, no type checking, and all cores.

## Known gaps

- Code inside a macro's body or a macro call's arguments is not parsed, so a `static mut` there is missed.
- A blocker under a `cfg` that depends on the build, such as `cfg(test)`, is reported as a blocker, unless it is an unknown macro.
- Open proof goals can't be predicted. Unsafe code usually leaves some, and safe code sometimes does: a loop, or a pointer to a generic function.
- Impls that a macro writes are not seen by `scan`. `cut` takes out the macro's call.
- Attributes on statements, expressions and parameters are not checked.
- Rattle's library lacks the rarer methods of the usual types. No rule covers that yet, since only a build can tell.
- The rules follow Rattle's initial release (`3237c14`, 17 December 2026).
