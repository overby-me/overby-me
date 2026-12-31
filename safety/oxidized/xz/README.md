# Oxidized XZ

<!-- publish:begin -->
> Part of the [overby.me monorepo](https://tangled.org/overby.me/overby.me), where this lives in
> [`safety/oxidized/xz`](https://tangled.org/overby.me/overby.me/tree/main/safety/oxidized/xz) and where all development happens.
>
> It is also published on its own, as
> [tangled.org/overby.me/oxidized-xz](https://tangled.org/overby.me/oxidized-xz) and
> [github.com/overby-me/oxidized-xz](https://github.com/overby-me/oxidized-xz). Both
> are read-only mirrors, rebuilt from the monorepo with
> [josh](https://github.com/josh-project/josh): a commit made to either is
> overwritten by the next sync, so please open issues and pull requests on the
> monorepo.
<!-- publish:end -->

`xz(1)` in Rust. No library in C is used: LZMA and its filters are from the crate `lzma-rust2`, and the format `.xz` around them is
[written here](src/container.rs), with all that upstream checks in a file.

**Of 105 Nix checks 104 pass and one skips itself. 101 of them are upstream's**: its 95 test files, with what comes out compared with the
original, and its six shell scripts. Upstream's 12 tests of the functions of liblzma are not run, since that library is not here.

What it packs is about as small as with the original: a program of 3.5 MB becomes 1,144,668 bytes, and 1,143,308 with xz 5.8.4, in 1.4 s and
1.2 s. Not byte for byte the same.

## Building

```sh
nix build .#oxidized-xz
./result/bin/xz --help
```

A debug build is also available as `.#oxidized-xz-dev` for quick
iteration. The standard symlinks (`unxz`, `xzcat`, `lzma`,
`unlzma`, `lzcat`) are installed alongside the main `xz` binary.

## Running the test suite

Tests run inside a Nix sandbox. The upstream test artifacts are
extracted from `pkgs.xz.src` (xz-utils 5.8.1) and pointed at our
`oxidized-xz-dev` binary. Each logical test is a separate Nix check
derivation so failures are isolated.

```sh
# A single per-file decode check.
nix build .#checks.x86_64-linux.\"oxidized-xz-good-1-arm64-lzma2-1.xz\"

# An upstream shell script.
nix build .#checks.x86_64-linux.oxidized-xz-test-files

# View a failing log.
nix log .#checks.x86_64-linux.oxidized-xz-fuzz
```

In-tree `cargo` tests (39 unit tests, 1 fuzz harness and 4 properties) run without Nix:

```sh
cd safety/oxidized/xz
cargo test
cargo bench --bench roundtrip   # criterion throughput suite
```

## Test inventory (105 Nix checks)

| Category | Count | Notes |
|-|-|-|
| Per-file decode (`good-*` / `bad-*` / `unsupported-*`) | 95 | Every file in `xz-5.8.1/tests/files/`. `good-*` must decode to what the original makes of it; `bad-*` and `unsupported-*` must be rejected. |
| Upstream shell scripts | 6 | `test_files.sh`, `test_suffix.sh`, `test_compress_generated_{abc,random,text}`, `test_scripts.sh` (skipped: needs `xzdiff`/`xzgrep` we don't ship) |
| `oxidized-xz-roundtrip` | 1 | Random-input compress/decompress at every preset 0-9. |
| `oxidized-xz-list` | 1 | End-to-end smoke test of `xz -l` output. |
| `oxidized-xz-filters` | 1 | End-to-end BCJ + LZMA2 filter chain via `--x86`/`--filters=`. |
| `oxidized-xz-fuzz` | 1 | Decoder-stability harness: feeds every corpus file plus prefix-truncated and bit-flipped mutations through the decoder, asserting no panics. |

The `script` helper in `testsuite.nix` treats `exit 77` (skip) as a
**failure** by default. Only `test_scripts.sh` is allowed to skip
(`allowSkip = true`), because it needs the `xzdiff` and `xzgrep`
shell wrappers we don't ship. This keeps a misconfigured test from
silently flagging the matrix green — see the Round-2 false-pass
correction in `CHANGELOG.md`.

## Supported features

All options of xz 5.8, but for those [below](#known-limitations), with the same messages. `xz --help` has the list.

- Formats: `.xz` and `.lzma` both ways, `.lz` (versions 0 and 1) to unpack, and raw data with a chain of filters.
- `--threads`: blocks are packed in as many threads as there are processors and a quarter of the memory allows, as in the original.
  `--block-size`, `--block-list` with `--filters1` to `--filters9`.
- `--lzma1`, `--lzma2`, `--filters` and the filters for machine code with all their options, `--delta`.
- `--check`, `--ignore-check`, `--single-stream`, `--memlimit-compress`, `--memlimit-decompress`, `--no-adjust`.
- `-l` with `-v`, `-vv` and `--robot`. The index at the end of each stream is read, and nothing is unpacked.
- `XZ_DEFAULTS` and `XZ_OPT`. `--files` and `--files0`, also from standard input.
- Rows of zeros become holes in a file, unless there is `--no-sparse`.

### `-dfc` passthrough

When `-d -f -c` are all set and the input does not look like a
recognised compressed stream (no `.xz` magic, no `LZIP` magic), the
bytes are copied verbatim to stdout — matching upstream xz's
"force-decode-cat passes plain text through" behaviour. Triggered
on `Format::Auto` after a 6-byte peek.

## Layout

```text
safety/oxidized/xz/
  Cargo.toml
  default.nix         # Nix package + per-test flake checks
  testsuite.nix       # Per-test Nix sandbox runners (script/file/cTest/...)
  CHANGELOG.md
  README.md
  benches/
    roundtrip.rs      # Criterion throughput benches
  src/
    main.rs           # Thin shim: parse args, dispatch
    lib.rs            # Re-exports the modules so benches/tests/fuzz share code
    cli.rs            # Argv → Options
    codec.rs          # Which format a file is in; .lzma, .lz and raw data
    container.rs      # The format .xz, to read and to write, in threads
    filter.rs         # Chains of filters, their options and their headers
    check.rs          # CRC32, CRC64 and SHA-256
    input.rs          # A reader that can look ahead
    list.rs           # `xz -l`
    names.rs          # Names of files that are not UTF-8
    options.rs        # What the user wants, and what fits into the memory
    processor.rs      # Per-file driver (open, route, suffix dance, cleanup)
    replacement.rs    # The new file: owner, permissions, time, no half of it left behind
    suffix.rs         # Suffix mapping for compress / decompress
    bin/
      oxidized-xz-fuzz.rs # Standalone decoder-stability fuzz harness
  tests/
    fuzz_corpus.rs    # Local mirror of the Nix `oxidized-xz-fuzz` check
    proptest_roundtrip.rs # Property-based round-trip tests
```

## Performance

| | xz 5.8.4 | this one |
|-|-|-|
| pack a program of 3.5 MB, `-0` | 0.35 s, 1,298,588 bytes | 0.50 s, 1,278,488 bytes |
| the same, `-6` | 1.24 s, 1,143,308 bytes | 1.44 s, 1,144,668 bytes |
| unpack it | 0.05 s | 0.07 s |
| pack 70 MB of numbers, `-6` | 15.7 s, 579,916 bytes | 19.6 s, 656,504 bytes |
| unpack them | 0.33 s | 0.49 s |

All with one thread. `cargo bench --bench roundtrip` measures more.

## Known limitations

- `--flush-timeout` is an error.
- A file is unpacked in one thread, even if it has several blocks.
- `mf=hc3`, `bt2` and `bt3` are taken for `hc4` and `bt4`.
- `-v` shows what became what, and no progress.
- A bit that is wrong in the last four bytes of a `.lzma` file is not noticed. The data before it is right then. Of 8,000 files that were damaged at
  random, this was the only one of which xz 5.8.4 and this one thought differently.
- `xzdiff`, `xzgrep` and the like are not here.
