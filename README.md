# r2r

Rattle everything which is written with Rust.

[Rattle](https://github.com/anthropics/rattle) is Anthropic's Rust-like, dependently typed language, whose compiler proves a program correct down to the bytes of its executable. It reads `.rs` files directly as a Rust dialect, and proves them memory safe with no contracts. So moving a crate to Rattle is not a rewrite. It is three jobs:

1. **Find what Rattle refuses**, such as `static mut`, `union`, procedural macros, build scripts and crates.io dependencies.
2. **Lay the crate out** the way Rattle's Bazel rules expect, with the edition and features that Cargo had.
3. **Lift it**, file by file, from `.rs` to `.rt`, where contracts and proofs can be added.

`r2r` does the first two, for one crate or for a crate with everything that it depends on. It is written in Rust, parses every file in parallel, and scans the 50,000 lines of `syn` in about 0.13 seconds on two cores.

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
r2r tree path/to/crate --out all --rattle ~/rattle/rattle --bold   # the same, with every dependency
r2r cut all --log bazel.log               # take out what a Rattle build refused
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

## Port a crate with its dependencies

```sh
r2r tree my-crate --out all --rattle ~/rattle/rattle --bold
cd all && bazel build -k //my-crate/... //serde/... 2>&1 | tee ../bazel.log
r2r cut all --log bazel.log      # then build again
```

`tree` resolves the graph with Cargo, fixes each crate in it, and writes one folder that both Bazel and Cargo build. It then has Cargo build your crate on those copies, checks that Cargo really took them, and runs your crate's tests before and after.

- **Any derive** is written out by the real macro, through `rustc`, so `serde`, `thiserror` and the rest need no special case.
- **A build script** runs once. What it set and generated goes into the source, and the script goes.
- **`cut`** reads Rattle's errors, takes out what it refused, and keeps the result only if Cargo still builds the whole tree. It never touches your own crate, a crate that compiled, or a test, and it gives a crate back whole if one refused thing has to stay or if more than a twentieth of its functions would go in one round.

`fix` and `tree` make edits that keep the meaning of ordinary Rust. With `--bold` they, and `cut` always, **also take things away**, such as `impl Serialize for Path`. Each one is listed as `REMOVED`. Such a copy is not the published crate any more: Cargo only says that nothing in your tree needed what is gone.

Cargo is the referee everywhere, and that **runs the crates' code, build scripts included**. So use these only on crates that you would build anyway. [docs/RULES.md](docs/RULES.md) lists the edits.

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
| `fix`: remove blockers, with Cargo as the referee | Works |
| `tree`: the same for a whole dependency graph, in one Bazel module | Works |
| `cut`: take out what a Rattle build refused | Works. You run the build. |
| `lift`: `.rs` to `.rt` with `#![dialect(Rust)]` | Planned |

## Checked against real Rattle builds

The compiler was bootstrapped from source (`anthropics/rattle` at `3237c14`). [docs/RESULTS.md](docs/RESULTS.md) has every crate, what each port lost, and what stops the rest.

**One tree of 153 crates**, 100 popular ones and what they depend on, ported by `tree --bold` and then `cut`:

| | Crates |
|---|---|
| Library compiled | 82 of 153 |
| Library proved memory safe | 38 |
| Proved with its own tests | 24 |

- `regex-syntax` is proved in full, tests included, with none of its 947 functions lost. `num-traits` is proved too, and its tests are not.
- `memchr`, `aho-corasick`, `regex-automata`, `nom`, `chrono`, `num-bigint` and `log` compile, with proof goals left open. `serde_core` compiles, and its proof did not finish here.
- 61 of 80 ports have as many functions as the published crate, and 16 have lost up to 5%. `thiserror`, `tinyvec` and `approx` lost more, and are listed with what is gone.
- **`serde`, `serde_json`, `regex`, `libc`, `rand`, `hashbrown`, `itertools` and `time` don't compile yet.** Most of the reasons are limits of Rattle, such as a type parameter that can't be `str`.

**Crates with their source unchanged**: of 32, `scan` blocked 6, and all 6 failed to compile. Of the 26 that it called ready, 24 compiled. So "ready" means that no known rule fired, and a build is still the test.

Two more checks:

- **An independent test**: [rust-on-rattle](https://github.com/vibed-and-tested/rust-on-rattle) built 20 crates of its own choice with Rattle. Before its results were used here, `scan` had cleared all 12 that compiled, and had blocked 6 of the 8 that didn't. It now blocks 7, and misses `shlex`.
- The scanner finds no blocker in any of the 132 crates with a `.rs` root in Rattle's own tests and examples.

[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) explains the design and the stages to come.

## License

[MIT](LICENSE)
