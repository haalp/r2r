# Rules

Each rule comes from Rattle's own documentation at its initial release (`anthropics/rattle` at `3237c14`). Paths below are in that repository.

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
| `S014` | Blocker | A written `clone_from` | `rattle/tests/dialect/README.md`, "Limits" |
| `S030` | Info | A `cfg` that never holds on x86-64 Linux | `rattle/tests/dialect/README.md`, "Conditions" |
| `S031` | Review | `target_feature`, which never holds | same |
| `S032` | Review | `#![feature(..)]` | |
| `S033` | Review | A glob import that brings unchecked library functions into scope | `rattle/tests/dialect/README.md`, "Gotchas in lookup" |
| `S040` | Info | `ghost`, `requires`, `ensures` or `gen` as a name, which a `.rt` file can't spell | `rattle/tests/dialect/README.md`, "`.rs` files" |

`S007` and `S008` are reviews when the item is under a `cfg`, and are dropped when the crate has a `macro_rules!` of that name.
