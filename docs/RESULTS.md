# Results of building ported crates with Rattle

20 December 2026. Rattle was bootstrapped from `anthropics/rattle` at `3237c14` on a 32-vCPU x86-64 Linux machine with 64 GB of memory, which took two hours. The compiler's SHA-256 is `f33002fbf311d44a0c1d4df229dbcbed5bdb06e401a992fb12f615fdc35747e0`.

Of the 30 crates in the main batch, Bazel reported 9 targets as built, which are the 9 proved in full below. `itoa` and `clap_lex` were built in an earlier batch.

Each crate was downloaded from crates.io, laid out as `rust2rattle port` lays it out, with its source unchanged, and built with `bazel build`. The source on the build machine was checked against the scanned source by checksum.

"What `scan` says" is the verdict of the scanner as it is now. Rules `S014` (in part), `S015`, `S016`, `S017`, `S034` and `S035` were written from these builds, so the 5 blocked crates below are how the rules were found, and not an independent test of them.

## Proved in full, tests included (9)

| Crate | What `scan` says |
|---|---|
| `adler2` 2.0.1 | Ready |
| `cfg-if` 1.0.5 | Ready |
| `equivalent` 1.0.3 | Ready |
| `fastrand` 2.5.0 | Ready, dev-dependencies to review |
| `nohash-hasher` 0.2.0 | Ready |
| `rustc-hash` 2.1.5 | Ready |
| `static_assertions` 1.1.0 | Ready |
| `strsim` 0.11.1 | Ready |
| `unicode-xid` 0.2.6 | Ready, a dev-dependency to review |

The binary in `tests/fixtures/clean` was proved too, and printed the same output as its Cargo build.

## Library proved, tests failed (7)

| Crate | What `scan` says | Why the tests failed |
|---|---|---|
| `hex` 0.4.3 | Ready, `M004` | A dev-dependency, `pretty_assertions` |
| `humantime` 2.4.0 | Ready, `M004` | Dev-dependencies, `rand` and `time` |
| `oorandom` 11.1.5 | Ready, `M004` | Dev-dependencies |
| `pathdiff` 0.2.3 | Ready, `M004` | A dev-dependency, `cfg-if` |
| `bitflags` 2.13.2 | Ready, `M004` | A macro call in the tests that Rattle can't parse |
| `lexopt` 0.3.2 | Ready | `as_ref` is ambiguous in one test |
| `unicode-width` 0.2.3 | Ready | A test constant too long for a proof |

## Compiled, with open proof goals (8)

| Crate | What `scan` says | What was left |
|---|---|---|
| `ryu` 1.0.23 | Ready, `S034` | Raw pointer writes |
| `dtoa` 1.0.11 | Ready, `S034` | Raw pointer writes |
| `numtoa` 0.2.4 | Ready, `S034` | Goals in every `numtoa_str` |
| `semver` 1.0.28 | Ready, `S034` | Goals in `identifier.rs` and `parse.rs`, and a cast from a number to a pointer |
| `scopeguard` 1.2.0 | Ready, `S034` | An `unsafe impl Sync`, and goals in `into_inner` and `drop` |
| `unicode-ident` 1.0.27 | Ready, `S034` | Goals in `is_xid_start` and `is_xid_continue` |
| `byteorder` 1.5.1 | Ready, `S034`, `M004` | Goals in 7 functions, such as `write_i64_into`. Its tests also need `quickcheck` and `rand`. |
| `pico-args` 0.5.0 | Ready | A pointer to a generic function, with no unsafe code |

## Did not compile, and `scan` says so (5)

| Crate | Rule | What Rattle refused |
|---|---|---|
| `itoa` 1.0.19 | `S015` | `as *const [MaybeUninit<u8>] as *const [u8]` |
| `clap_lex` 1.1.2 | `S016` | `impl OsStrExt for OsStr` |
| `glob` 0.3.4 | `S016` | `type Target = Path` |
| `foldhash` 0.2.0 | `S017` | A `thread_local!` after a `use` in the same block |
| `linked-hash-map` 0.5.6 | `S014` | Written `lt`, `le`, `gt` and `ge` |

## Did not compile, and `scan` misses it (3)

| Crate | What Rattle refused |
|---|---|
| `heck` 0.5.0 | `Self::Owned` as a return type in an impl for `str` |
| `shlex` 1.3.0 | `join` on a `Vec<Cow<[u8]>>`, which Rattle's library lacks |
| `unicode-segmentation` 1.14.0 | `char::UNICODE_VERSION`, which Rattle's library lacks, and a lifetime error |
