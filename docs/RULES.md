# Rules

Each rule comes from Rattle's own documentation at its initial release (`anthropics/rattle` at `3237c14`), or from a build with that compiler. Paths below are in that repository. "Build" means that a small crate with only that construct was built, and Rattle refused it; the accepted neighbors are in `tests/cli.rs`.

## From `Cargo.toml`

| Rule | Level | What it finds | Source |
|---|---|---|---|
| `M001` | Blocker | A build script | `rattle/docs/REFERENCE.md`, "What is missing" |
| `M002` | Blocker | A procedural-macro crate | same |
| `M003` | Blocker | A dependency that is on by default. Rattle has no package manager. | same |
| `M004` | Review | A dev-dependency. `#[test]` functions are proved with the crate. | `rattle/docs/REFERENCE.md`, "A crate" |
| `M005` | Review | An edition inherited from a workspace | `rattle/tests/dialect/README.md`, "Older editions" |
| `M006` | Review | More than one binary | `rattle/docs/REFERENCE.md`, "A crate" |
| `M007` | Review | Both a library and a binary | same |
| `M008` | Info | `tests/`, `benches/` or `examples/`, which are not ported | |
| `M009` | Info | An optional dependency that the default features leave off | |
| `M010` | Blocker | A crate root outside `src/` | `rattle/docs/REFERENCE.md`, "A crate" |

## From the source

| Rule | Level | What it finds | Source |
|---|---|---|---|
| `S000` | Review | A file that doesn't parse as Rust, and so was not checked | |
| `S001` | Blocker | `static mut` | `rattle/docs/REFERENCE.md`, "What is missing" |
| `S002` | Blocker | `union` | same |
| `S003` | Blocker | `repr(packed)`, and `repr(C)` or a 128-bit `repr` on an enum | same |
| `S004` | Blocker | `asm!`, `global_asm!`, `naked_asm!` | same |
| `S005` | Blocker | `core::arch`, `std::arch` | same |
| `S006` | Blocker | `include_bytes!` | same |
| `S007` | Blocker | A derive that is a procedural macro, or a definition of one | same |
| `S008` | Blocker | An attribute that is a procedural macro | same |
| `S009` | Blocker | `#[link]`, `extern "system"`, a static in an `extern` block | same |
| `S010` | Blocker | `GlobalAlloc`, `#[global_allocator]`, `read_volatile` | same |
| `S011` | Blocker | `std::process::Command`. The library can't start a process. | same |
| `S013` | Review | Foreign code: an `extern` block, `#[no_mangle]`, `#[export_name]` | same, "Proofs of foreign code" |
| `S014` | Blocker | A written `final` method: `clone_from`, `ne`, `lt`, `le`, `gt`, `ge`, `max`, `min`, `clamp` | `rattle/tests/dialect/README.md`, "Limits", and build |
| `S015` | Blocker | A raw pointer or `NonNull` to a slice, `str` or `dyn` | Build |
| `S016` | Blocker | A trait impl for `OsStr`, `Path`, `CStr` or a `dyn`, and an associated type set to one of the first three | Build |
| `S017` | Blocker | A `thread_local!` with a name that a `use` in the same block brings in | Build |
| `S018` | Blocker | `Self::..` as a result in an impl for `str` or a slice | Build (`heck`) |
| `S019` | Blocker | An impl for `str` or a slice, of another crate's trait or with an associated type. `str`, a slice or a `dyn` as the argument of any trait but `AsRef`, `AsMut` and `Borrow`. | `rattle/compiler/resolve/src/headers/sizes.rt`, `rattle/tests/errors/missing/unsized_headers.stderr`, and build |
| `S020` | Blocker | `include!` | Build (`thiserror`) |
| `S021` | Blocker | An associated constant that is computed from a generic parameter, or in a trait from `Self`. Passing on a bound's constant as it is works. | Build (`num-traits`, `memchr`, `libm`, `lazy_static`) |
| `S022` | | A macro whose body declares `mod name;`. `scan` doesn't report it yet; `fix` writes it out. | Build (`serde_core`) |
| `S023` | Blocker | An `extern` block that isn't `unsafe extern` | Build (`libc`) |
| `S024` | Blocker | `ONCE_INIT`, which the library lacks | Build (`lazy_static`) |
| `S028` | Blocker | A C function with a variable number of arguments | Build (`libc`) |
| `S030` | Info | A `cfg` that never holds on x86-64 Linux | `rattle/tests/dialect/README.md`, "Conditions" |
| `S031` | Review | `target_feature`, which never holds | same |
| `S032` | Review | `#![feature(..)]` | |
| `S033` | Review | A glob import that brings unchecked library functions into scope | `rattle/tests/dialect/README.md`, "Gotchas in lookup" |
| `S034` | Review | Unsafe blocks, once for each file. What Rattle can't prove by itself needs a handwritten proof. | Build |
| `S035` | Review | `RandomState`. Rattle's `HashMap` hashes with `FoldState` unless told otherwise. | Build |
| `S040` | Info | `ghost`, `requires`, `ensures` or `gen` as a name, which a `.rt` file can't spell | `rattle/tests/dialect/README.md`, "`.rs` files" |

## Conditions

A `cfg` is worked out where it can be: Rattle's target is x86-64 Linux, and the features come from `Cargo.toml` and `--features`.

- What a false `cfg` marks is not scanned, since Rattle erases it first. That holds for a file whose `mod` line is under a false `cfg`, too.
- Where a `cfg` depends on the build, as `test` does, `S007` and `S008` are reviews.
- `S007` and `S008` are dropped when the crate has a `macro_rules!` of that name.

## Set by `port`

`port` writes `const_eval = True` when a constant, a static or a `const` block calls a function, or a macro's body declares a constant. Rattle then refuses the crate without it (build).

## Steps of `fix` with a number and no finding

These are things that only a build showed, and that `fix` does to every crate where they apply: `S025` writes `dyn` in an old edition's bare trait objects, `S026` drops `#![crate_name]`, `S027` (with `--bold`) writes a fixed number for a function's address, and `S029` writes `crate::` in the 2015 edition's paths.
