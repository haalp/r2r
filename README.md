# rust2rattle

Rattle everything which is written with Rust.

[Rattle](https://github.com/anthropics/rattle) is Anthropic's Rust-like, dependently typed language, whose compiler proves a program correct down to the bytes of its executable. It reads `.rs` files directly as a Rust dialect, and proves them memory safe with no contracts. So moving a crate to Rattle is not a rewrite. It is three jobs:

1. **Find what Rattle refuses**, such as `static mut`, `union`, procedural macros, build scripts and crates.io dependencies.
2. **Lay the crate out** the way Rattle's Bazel rules expect, with the edition and features that Cargo had.
3. **Lift it**, file by file, from `.rs` to `.rt`, where contracts and proofs can be added.

`rust2rattle` does the first two today. It is written in Rust, parses every file in parallel, and scans the 50,000 lines of `syn` in about 0.13 seconds on two cores.

> Unofficial, and not affiliated with Anthropic. Rattle is an unmaintained research preview, so its rules may change under this tool.

## Install

```sh
cargo install --path .
```

## Use

```sh
rust2rattle scan path/to/crate            # what stands in the way
rust2rattle scan path/to/crate --json     # the same, for a script or an agent
rust2rattle port path/to/crate --out ported --rattle ~/rattle/rattle
```

`scan` exits with 0 when it finds no blocker, and with 2 when it finds one.

```
$ rust2rattle scan itoa-1.0.19
itoa: 2 files, 494 lines, 12 functions, 9 unsafe blocks, 0 tests

INFO (3)
  M008 Cargo.toml  `tests/` is not ported. Only the crate's own `src/` moves.
  M008 Cargo.toml  `benches/` is not ported. Only the crate's own `src/` moves.
  M009 Cargo.toml  `no-panic` is an optional dependency that the default features leave off. Turning it on would need it ported.

READY: no known blocker found. Run `rust2rattle port` to lay the crate out. Only a Rattle build can confirm it.
```

`port` copies `src/` byte for byte and writes `BUILD.bazel`, `MODULE.bazel`, `.bazelversion` and the scan as `rust2rattle.json`:

```
load("@rattle//bazel:rules.bzl", "rattle_library")

rattle_library(
    name = "itoa",
    crate_edition = "2021",
    deps = ["@rattle//library/std"],
)
```

Then, on x86-64 Linux with Rattle built, `bazel build //:itoa` proves the crate memory safe or names what it can't prove.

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
| `fix`: an agent removes blockers, with `cargo test` as the referee | Planned |
| `lift`: `.rs` to `.rt` with `#![dialect(Rust)]` | Planned |
| `deps`: port a whole dependency graph into one Bazel module | Planned |

## Checked against real Rattle builds

The compiler was bootstrapped from source (`anthropics/rattle` at `3237c14`), and 32 published crates were ported and built with it. [docs/RESULTS.md](docs/RESULTS.md) has every crate.

| What `scan` said | Crates | What Rattle did |
|---|---|---|
| Blocked | 5 | All 5 failed to compile, at the lines that `scan` named |
| Ready | 27 | 24 compiled, 3 did not |

Of the 24 that compiled:

- **9 were proved in full**, tests included, with no change to their source: `adler2`, `cfg-if`, `equivalent`, `fastrand`, `nohash-hasher`, `rustc-hash`, `static_assertions`, `strsim`, `unicode-xid`.
- **7 had their library proved**, and only their tests failed, mostly on dev-dependencies (rule `M004`).
- **8 were left with open proof goals**. All but one have unsafe code, which `scan` reports as a review (rule `S034`).

The 3 that `scan` missed fail on gaps in Rattle's library and compiler that no static rule covers yet. So "ready" means that no known rule fired, and a build is still the test.

Two more checks:

- A ported binary, [tests/fixtures/clean](tests/fixtures/clean), was proved, and it prints the same output as the Cargo build.
- The scanner finds no blocker in any of the 132 crates with a `.rs` root in Rattle's own tests and examples.

[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) explains the design and the stages to come.

## License

[MIT](LICENSE)
