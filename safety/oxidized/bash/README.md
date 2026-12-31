# Oxidized Bash

<!-- publish:begin -->
> Part of the [overby.me monorepo](https://tangled.org/overby.me/overby.me), where this lives in
> [`safety/oxidized/bash`](https://tangled.org/overby.me/overby.me/tree/main/safety/oxidized/bash) and where all development happens.
>
> It is also published on its own, as
> [tangled.org/overby.me/oxidized-bash](https://tangled.org/overby.me/oxidized-bash) and
> [github.com/overby-me/oxidized-bash](https://github.com/overby-me/oxidized-bash). Both
> are read-only mirrors, rebuilt from the monorepo with
> [josh](https://github.com/josh-project/josh): a commit made to either is
> overwritten by the next sync, so please open issues and pull requests on the
> monorepo.
<!-- publish:end -->

A Bash-compatible shell written in Rust, targeting full compatibility with GNU Bash 5.3.

## Status

**77 of the 86 tests of bash 5.3 are run, and all 77 pass**, against the bash of the nixpkgs that this repository uses. The other nine are not run: `complete`, `dbg-support`, `dbg-support2`, `histexpand`, `history`, `intl`, `invocation`, `jobs` and `rsh`.

[`compare/`](compare) runs 615 small scripts with bash and with this one, and output and exit status are the same. Of 4,311 shell scripts of a NixOS system, none is refused here that bash accepts. Scripts of NixOS run with it, see [`../nixos`](../nixos).

It is a shell for scripts. For people it lacks line editing, history, `/etc/profile`, `~/.bashrc` and job control.

What is known to differ:

- Extended patterns such as `@(a|b)` are always understood. bash refuses them without `shopt -s extglob`.
- After a `$(` that is not closed, or has an error in it, the exit status can be another one.
- `x=08; echo $((x + 1))` is 9, not an error.
- `a|ab` in `[[ =~ ]]` fits the first alternative, not the longest.

See [`CHANGELOG.md`](CHANGELOG.md) for the full fix history (300+ fixes across 117 phases).

## Features

- POSIX-compatible command execution with Bash extensions
- Indexed and associative arrays
- Nameref variables (`declare -n`)
- Arithmetic evaluation (`(( ))`, `$(( ))`, `let`)
- Extended globbing (`extglob`, `globstar`)
- Process substitution (`<()`, `>()`)
- Coprocesses (`coproc`)
- Here documents and here strings
- Brace expansion
- Command substitution (`` `...` `` and `$(...)`)
- Variable redirections (`{varname}>file`)
- `set -e`, `set -x`, pipefail, lastpipe
- Builtins: `declare`, `local`, `export`, `unset`, `read`, `printf`, `mapfile`, `trap`, `type`, `command`, `hash`, `enable`, `shopt`, `set`, `getopts`, `select`, and more
- Built-in help data extracted from Bash 5.3 `.def` files

## Building

Requires a Rust toolchain (edition 2024).

```bash
cargo build           # debug build
cargo build --release # optimized build with LTO
```

The binary is named `bash` and also symlinks to `sh` when installed via Nix.

### With Nix

```bash
nix build .#oxidized-bash          # release build
nix build .#oxidized-bash-dev      # debug build (faster compile)
```

## Testing

### Nix test harness (77 tests)

```bash
# Run a single test
nix build .#checks.x86_64-linux.oxidized-bash-test-NAME

# Run all tests (continue on failure)
nix build --keep-going .#checks.x86_64-linux.oxidized-bash-test-{alias,appendop,arith,array,...}

# View failure diff
nix log .#checks.x86_64-linux.oxidized-bash-test-NAME
```

### Local testing

```bash
cd /tmp/bash-5.3/tests
export THIS_SH=/path/to/target/debug/bash

# Single test diff against reference bash
diff <("$THIS_SH" ./NAME.tests 2>&1) <(bash ./NAME.tests 2>&1)

# Run all 83 local tests
for test in $(ls *.tests | sed 's/.tests$//' | sort); do
  diff_lines=$(timeout 60 diff <("$THIS_SH" ./${test}.tests 2>&1) \
    <(bash ./${test}.tests 2>&1) 2>&1 | wc -l)
  [ "$diff_lines" -gt 0 ] && echo "DIFF($diff_lines): $test" || echo "OK: $test"
done
```

**Note:** Some tests show spurious diffs when run in parallel due to race conditions on shared temp files. Run sequentially for accurate results. The `ifs-posix` test takes ~4 minutes (6856 subtests) — use `timeout 300`.

## Architecture

| Directory / File | Description |
|---|---|
| `src/main.rs` | Entry point, SIGPIPE handling, interactive/script/stdin modes |
| `src/ast.rs` | AST types (`WordPart`, `Command`, `ForClause`, etc.) |
| `src/lexer/` | Tokenizer — heredocs, `${}` parsing, `$(...)` comsub, compound arrays |
| `src/parser.rs` | Recursive-descent parser, array elements, heredoc body resolution |
| `src/expand/` | Word expansion, parameter expansion (`${...}` operators), IFS splitting, pattern matching, arithmetic expansion, process substitution |
| `src/interpreter/` | Shell state, command execution, pipelines, redirections, arithmetic eval, variable/nameref resolution |
| `src/builtins/` | Built-in commands — `declare`, `read`, `printf`, `trap`, `type`, `set`, `shopt`, etc. |
| `default.nix` | Nix package definitions (release and dev builds) |
| `testsuite.nix` | Nix test harness with path/PID normalization |

## Dependencies

- [`nix`](https://crates.io/crates/nix) — Unix syscalls (process, signal, fd, poll)
- [`glob`](https://crates.io/crates/glob) — Filename globbing
- [`libc`](https://crates.io/crates/libc) — Low-level C bindings
- [`regex-lite`](https://crates.io/crates/regex-lite) — Lightweight regex (for `=~` operator)

## License

MIT
