# Oxidized Grep

<!-- publish:begin -->
> Part of the [overby.me monorepo](https://tangled.org/overby.me/overby.me), where this lives in
> [`safety/oxidized/grep`](https://tangled.org/overby.me/overby.me/tree/main/safety/oxidized/grep) and where all development happens.
>
> It is also published on its own, as
> [tangled.org/overby.me/oxidized-grep](https://tangled.org/overby.me/oxidized-grep) and
> [github.com/overby-me/oxidized-grep](https://github.com/overby-me/oxidized-grep). Both
> are read-only mirrors, rebuilt from the monorepo with
> [josh](https://github.com/josh-project/josh): a commit made to either is
> overwritten by the next sync, so please open issues and pull requests on the
> monorepo.
<!-- publish:end -->

A pure-Rust reimplementation of GNU `grep(1)` that aims to be output-compatible
with the upstream tool.

**Of the 128 tests of GNU grep 3.12, 109 pass, 5 skip themselves, 12 fail and 2 are not run** (see
[below](#tests-that-fail)). Until 2026-12-31 this said that all pass: 53 had skipped themselves, most as the
sandbox had no locales.

Uses `oxidized-pcre2` (pure Rust) for `-P` (Perl-compatible) mode, `fancy-regex` for patterns with
references such as `\1`, `aho-corasick` for text without special characters, and the automata of the `regex` crate
otherwise. Of those the longest match is taken, as POSIX says.

## Building

```sh
nix build .#oxidized-grep
./result/bin/grep --help
```

The package installs `grep`, `egrep`, and `fgrep` (symlinks) into `$out/bin`.

## Running the test suite

Tests are run in a Nix sandbox. Each test script comes from the GNU grep source
tarball; oxidized-grep is placed first on `PATH` (as `grep`/`egrep`/`fgrep`) and the
script is executed against it.

```sh
# Run a single test
nix build .#checks.x86_64-linux.oxidized-grep-test-{name}

# View failure diff
nix log .#checks.x86_64-linux.oxidized-grep-test-{name}
```

See `default.nix` for the full list of test names. Tests time out after 120s.

### Tests that fail

They are not among the checks.

- `-P` works on bytes, not on UTF-8, so `.` does not fit `é`: `pcre-ascii-digits`, `pcre-infloop`,
  `pcre-invalid-utf8-infloop`, `pcre-invalid-utf8-input`, `pcre-utf8`, `pcre-utf8-bug224`, `pcre-utf8-w`. And its
  limits are lower: `pcre-jitstack`
- Other locales than UTF-8 and C: `euc-mb`, `false-match-mb-non-utf8`
- `equiv-classes`: `[[=a=]]` fits only `a`. It is one that GNU grep fails too, if it is built without the C library's patterns
- `hangul-syllable`: the last 128 characters of Unicode, U+10FF80 and up, which nobody uses, do not fit `.`. They stand for bytes
  that are not UTF-8

Not run: `filename-lineno.pl`, `help-version`.

## Supported features

All GNU grep 3.12 features exercised by the upstream test suite, including:

- Basic, extended, Perl (`-G`/`-E`/`-P`), and fixed-string (`-F`) matching
- Multiple patterns via repeated `-e` or `-f FILE`
- `-i`, `-v`, `-w`, `-x`, `-c`, `-l`/`-L`, `-m`, `-n`, `-b`, `-o`, `-H`/`-h`, `-q`, `-s`
- `-A`/`-B`/`-C NUM` and `-NUM` context
- `-r`/`-R` recursive search with `--include`, `--exclude`, `--exclude-dir`
- `-z` NUL-delimited I/O
- `--color=always/never/auto` with `GREP_COLORS` support
- Binary file detection, device-file skip (`-D skip`), `-a`, `-I`, `--binary-files`
- `-T`/`--initial-tab`, `--label`, `--line-buffered`, `--group-separator`

## Known limitations

`\K` in `-P` mode is not supported.

`[a-z]` is about the numbers of characters. For GNU grep `é` can be in it, which depends on the locale.

Patterns with nested unbounded quantifiers (e.g. `((a+)*)+`) trigger a
`MatchLimit`-style error in `-P` mode on non-trivial inputs, mirroring PCRE2's
exponential-backtracking safeguard. Short inputs and successful matches are
unaffected.

## Layout

```text
safety/oxidized/grep/
  Cargo.toml
  default.nix       # Nix package + test checks
  testsuite.nix     # Per-test Nix sandbox runner
  CHANGELOG.md
  README.md
  src/
    main.rs         # CLI entrypoint and exit codes
    args.rs         # Argument parsing
    files.rs        # File and directory walking
    grep.rs         # Per-file matching, context, output formatting
    matcher.rs      # Pattern compilation and matching dispatch
    posix.rs        # The patterns of POSIX, for the regex crate
    print.rs        # Lines, their prefixes and colors
    glob.rs         # --include and --exclude
    names.rs        # Bytes that are not UTF-8
```
