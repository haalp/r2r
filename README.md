# r2r

Rattle everything which is written with Rust.

[Rattle](https://github.com/anthropics/rattle) is Anthropic's Rust-like, dependently typed language, whose compiler proves a program correct down to the bytes of its executable. It reads `.rs` files directly as a Rust dialect, and proves them memory safe with no contracts. So moving a crate to Rattle is not a rewrite. It is three jobs:

1. **Find what Rattle refuses**, such as `static mut`, `union`, procedural macros, build scripts and crates.io dependencies.
2. **Lay the crate out** the way Rattle's Bazel rules expect, with the edition and features that Cargo had.
3. **Lift it**, file by file, from `.rs` to `.rt`, where contracts and proofs can be added.

`r2r` does the first two today, and `r2r fix` removes some of what the first one finds. It is written in Rust, parses every file in parallel, and scans the 50,000 lines of `syn` in about 0.13 seconds on two cores.

> Unofficial, and not affiliated with Anthropic. Rattle is an unmaintained research preview, so its rules may change under this tool.

## Install

```sh
cargo install --path .
```

## Use

```sh
r2r scan path/to/crate            # what stands in the way
r2r scan path/to/crate --json     # the same, for a script or an agent
r2r fix path/to/crate --out fixed         # a copy with blockers fixed, checked by Cargo
r2r port path/to/crate --out ported --rattle ~/rattle/rattle
```

`scan` exits with 0 when it finds no blocker, and with 2 when it finds one.

```
$ r2r scan itoa-1.0.19
itoa: 2 files, 494 lines, 12 functions, 9 unsafe blocks, 0 tests

INFO (3)
  M008 Cargo.toml  `tests/` is not ported. Only the crate's own `src/` moves.
  M008 Cargo.toml  `benches/` is not ported. Only the crate's own `src/` moves.
  M009 Cargo.toml  `no-panic` is an optional dependency that the default features leave off. Turning it on would need it ported.

READY: no known blocker found. Run `r2r port` to lay the crate out. Only a Rattle build can confirm it.
```

`port` copies `src/` byte for byte and writes `BUILD.bazel`, `MODULE.bazel`, `.bazelversion` and the scan as `r2r.json`:

```
load("@rattle//bazel:rules.bzl", "rattle_library")

rattle_library(
    name = "itoa",
    crate_edition = "2021",
    deps = ["@rattle//library/std"],
)
```

Then, on x86-64 Linux with Rattle built, `bazel build //:itoa` proves the crate memory safe or names what it can't prove.

## Fix

`r2r fix` writes a copy of the crate and leaves the crate itself alone. It makes only edits that keep the meaning of ordinary Rust, so the copy has no `cfg` for Rattle in it:

| Rule | The edit |
|---|---|
| `M010` | Moves a root such as `lib.rs` into `src/` |
| `S006` | Writes the bytes of an `include_bytes!` as an array, up to 64 KiB |
| `S009` | `extern "system"` to `extern "C"`, the same ABI on x86-64 |
| `S014` | Deletes a written `final` method such as `lt` or `clone_from`, so the trait's own is used |
| `S015` | `&*(s as *const [A] as *const [B])` to `core::slice::from_raw_parts(..)` |
| `S017` | Writes full paths in a `thread_local!` |
| `S018` | `Self::Owned` to `String` or `Vec<T>` in an impl for `str` or a slice |

Cargo is the referee. An edit that breaks `cargo check` is dropped, and the crate's tests are run before and after. **That runs the crate's code, its build script included**, so use `fix` only on crates that you would build anyway.

| Crate | Blockers before | After | Its tests |
|---|---|---|---|
| `itoa` 1.0.19 | 1 | 0 | 13 pass, as before |
| `heck` 0.5.0 | 4 | 0 | 127 pass, as before |
| `foldhash` 0.2.0 | 1 | 0 | 4 pass, as before |
| `fnv` 1.0.7 | 1 | 0 | 3 pass, as before |
| `linked-hash-map` 0.5.6 | 4 | 0 | Don't pass here before any edit |
| `slab` 0.4.12 | 1 | 0 | 84 of 85. The last one tests that `clone_from` reuses its memory. |
| `arrayvec` 0.7.9 | 23 | 5 | 99 pass, as before |

These copies have **not been built with Rattle yet**. `itoa` keeps unsafe code, so expect open proof goals there.

## What a finding means

| Level | Meaning |
|---|---|
| `BLOCKER` | Rattle refuses this. The crate won't build until it is gone. |
| `REVIEW` | Rattle accepts this, but it may behave differently or need a decision. |
| `INFO` | Worth knowing. Nothing to do before a port. |

[docs/RULES.md](docs/RULES.md) lists every rule and where in Rattle's documentation it comes from.

## Status

| Stage | State |
|---|---|
| `scan`: blockers, reviews and notes from the manifest and the source | Works |
| `port`: a Rattle crate with its Bazel files | Works |
| `build`: run Rattle and turn its errors into findings | Done by hand once, not automated |
| `fix`: remove blockers, with `cargo check` and `cargo test` as the referees | Works for seven rules |
| `lift`: `.rs` to `.rt` with `#![dialect(Rust)]` | Planned |
| `deps`: port a whole dependency graph into one Bazel module | Planned |

## Checked against real Rattle builds

The compiler was bootstrapped from source (`anthropics/rattle` at `3237c14`), and 32 published crates were ported and built with it. [docs/RESULTS.md](docs/RESULTS.md) has every crate.

| What `scan` said | Crates | What Rattle did |
|---|---|---|
| Blocked | 6 | All 6 failed to compile |
| Ready | 26 | 24 compiled, 2 did not |

Of the 24 that compiled:

- **9 were proved in full**, tests included, with no change to their source: `adler2`, `cfg-if`, `equivalent`, `fastrand`, `nohash-hasher`, `rustc-hash`, `static_assertions`, `strsim`, `unicode-xid`.
- **7 had their library proved**, and only their tests failed, mostly on dev-dependencies (rule `M004`).
- **8 were left with open proof goals**. All but one have unsafe code, which `scan` reports as a review (rule `S034`).

The 2 that `scan` misses, `shlex` and `unicode-segmentation`, need parts of the library that Rattle lacks, which no rule covers yet. So "ready" means that no known rule fired, and a build is still the test.

Two more checks:

- A ported binary, [tests/fixtures/clean](tests/fixtures/clean), was proved, and it prints the same output as the Cargo build.
- **An independent test**: [rust-on-rattle](https://github.com/vibed-and-tested/rust-on-rattle) built 20 crates of its own choice with Rattle. Before its results were used here, `scan` had cleared all 12 that compiled (and asked for the same move of `fnv`'s root), and had blocked 6 of the 8 that didn't. It now blocks 7, and misses `shlex`.
- The scanner finds no blocker in any of the 132 crates with a `.rs` root in Rattle's own tests and examples.

[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) explains the design and the stages to come.

## License

[MIT](LICENSE)
