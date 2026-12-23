# Results of building ported crates with Rattle

## One tree of 153 crates, 23 December 2026

A crate that depends on 100 popular ones was ported with `r2r tree --bold`, which brought in 153 crates in all, and built with the same Rattle compiler as below. Then `r2r cut` and the build ran in turns, four times. After each change Cargo built the whole tree on the ported copies.

| | Before `cut` | After |
|---|---|---|
| Library compiled | 72 | **82** |
| Library proved memory safe | 33 | **38** |
| Proved with its tests | 20 | **24** |

Two crates are in the first row and were counted apart. `byteorder` was built by itself, since its proof runs for minutes and then stays open. `serde_core` compiled in the fourth round, and its proof was still running after 12 minutes, with 27 GB of memory, when the disk was full. So nothing is known about its proof.

Compiled is not proved. A crate that is only compiled has open proof goals, mostly at raw pointers.

### Proved with their tests (24)

`adler2`, `approx`\*, `cfg-if`, `cpufeatures`, `equivalent`, `fnv`, `heck`, `icu_locale_fallback_data`, `icu_normalizer_data`, `icu_properties_data`, `icu_segmenter_data`, `nohash-hasher`, `num-conv`, `num-integer`, `regex-syntax`, `rustc-hash`, `smawk`, `stable_deref_trait`\*, `static_assertions`, `strsim`, `thiserror`\*, `toml_datetime`, `unicode-xid`, `void`

Only tests inside `src/` are built. The four `icu_*_data` crates are macros that hold data, so there is little in them to prove.

### Library proved (14)

`base64`, `crc32fast`, `fastdivide`, `hex`, `humantime`, `iana-time-zone`, `lexopt`, `matches`, `num-traits`, `oorandom`, `pathdiff`, `same-file`, `simd-adler32`, `unicode-width`

Most of their tests need a dev-dependency, and the tree has none.

### Compiled, with open proof goals (44)

`aho-corasick`, `base16ct`, `bit-set`, `bit-vec`, `bytecount`, `byteorder`, `chrono`, `data-encoding`, `dtoa`, `fixedbitset`, `foldhash` (two versions), `form_urlencoded`, `itoa`, `lazy_static`, `linked-hash-map`, `litemap`, `log`, `memchr`, `minimal-lexical`, `nom`, `num-bigint`, `numtoa`, `once_cell`, `ordered-float`, `percent-encoding`, `pico-args`, `regex-automata`, `ryu`, `scopeguard`, `semver`, `serde_core` (proof not finished), `siphasher`, `slab`, `subtle`, `tap`, `tinyvec`\*, `unicode-ident`, `utf8_iter`, `utf8parse`, `utf_types`, `vec_map`, `walkdir`, `zmij`

### What the ports lost

These are not the published crates byte for byte. Counting the functions in `src/` by text, against crates.io:

| Functions fewer than published | Crates |
|---|---|
| None | 61 of the 80 (without `byteorder` and `serde_core`) |
| Up to 5% | 16 |
| More | `approx` 9%, `tinyvec` 29%, `thiserror` 55% |

The count misses an impl that has no function. So the ones marked \* deserve a word:

- `thiserror`: a `Path` in a message, and a source that is a `dyn Error`, are gone. Its derive was written out by the real macro, and is not part of this count.
- `tinyvec`: indexing by range, `splice` and `BorrowMut` are gone. Don't use this copy.
- `approx`: comparing slices is gone.
- `stable_deref_trait`: the impls for `Vec`, `String`, `Cow` and references are gone, which is most of what it is for.

`regex-syntax` lost nothing: 947 functions before and after, and its proof covers all of them.

### Not compiled (71)

Among them are crates that many others need, and what stops each:

| Crate | What Rattle refuses |
|---|---|
| `serde` | Calls where a type parameter is `str`, in the code for internally tagged enums |
| `serde_json` | `Reference<'de, 's, str>`: the same |
| `regex` | The same, where it passes a `&str` to `regex-automata` |
| `libc`, `getrandom`, `rand` | Statics in an `extern` block, and what depends on them |
| `smallvec`, `zerocopy` | Unions that reinterpret bytes |
| `typenum`, `generic-array`, `sha2` | Constants computed from a generic parameter |
| `time`, `deranged` | `u128` as a const parameter |
| `hashbrown`, `indexmap` | `GlobalAlloc`, through `allocator-api2` |
| `itertools`, `either`, `anyhow` | Several, such as `Pin::get_ref` and a `dyn` with no reference |

`serde_core` compiled after it lost its impls for `Path`, `PathBuf`, `OsStr`, `OsString`, `CStr` and `Cow`, and for a `Box` of a `CStr` or an `OsStr`. A type with such a field needs a handwritten impl.

## The first batch: 32 crates, source unchanged

20 December 2026. Rattle was bootstrapped from `anthropics/rattle` at `3237c14` on a 32-vCPU x86-64 Linux machine with 64 GB of memory, which took two hours. The compiler's SHA-256 is `f33002fbf311d44a0c1d4df229dbcbed5bdb06e401a992fb12f615fdc35747e0`.

Of the 30 crates in the main batch, Bazel reported 9 targets as built, which are the 9 proved in full below. `itoa` and `clap_lex` were built in an earlier batch.

Each crate was downloaded from crates.io, laid out as `r2r port` lays it out, with its source unchanged, and built with `bazel build`. The source on the build machine was checked against the scanned source by checksum.

"What `scan` says" is the verdict of the scanner as it is now. Rules `S014` (in part), `S015` to `S018`, `S034` and `S035` were written from these builds, so the 6 blocked crates below are how the rules were found, and not an independent test of them.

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

## Did not compile, and `scan` says so (6)

| Crate | Rule | What Rattle refused |
|---|---|---|
| `itoa` 1.0.19 | `S015` | `as *const [MaybeUninit<u8>] as *const [u8]` |
| `clap_lex` 1.1.2 | `S016` | `impl OsStrExt for OsStr` |
| `glob` 0.3.4 | `S016` | `type Target = Path` |
| `foldhash` 0.2.0 | `S017` | A `thread_local!` after a `use` in the same block |
| `linked-hash-map` 0.5.6 | `S014` | Written `lt`, `le`, `gt` and `ge` |
| `heck` 0.5.0 | `S018` | `Self::Owned` as a result in an impl for `str` |

## Did not compile, and `scan` misses it (2)

| Crate | What Rattle refused |
|---|---|
| `shlex` 1.3.0 | `join` on a `Vec<Cow<[u8]>>`, which Rattle's library lacks |
| `unicode-segmentation` 1.14.0 | `char::UNICODE_VERSION`, which Rattle's library lacks, and a lifetime error |
