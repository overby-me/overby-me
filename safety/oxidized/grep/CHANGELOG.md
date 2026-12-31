# Changelog

All notable changes to `oxidized-grep`. Tests refer to the GNU grep 3.12 suite.

## Unreleased

### Compared with GNU grep, pattern by pattern

About 6,400 pairs of a pattern and a text, and the options in many orders, were given to both. 39 pairs differ, by oddities of GNU grep.

- **`grep 'C++'`, `grep 'what?'` and `grep 'a|b'` took `+`, `?` and `|` for operators**, which they are only with `-E`.
- **`[[:alpha:][:digit:]]` was an error.** So were `[[.a.]]`, `\(^a\)` and `a\{,2\}`.
- The longest match: `-oE 'a|ab'` prints `ab`.
- Lists of patterns: 40,000 of them, of which some have a `.`, took 38 seconds. Now it is as fast as GNU grep.
- **Large files**: 93 MB in 90 ms, and not 1.1 s. GNU grep needs 60 ms.
- File names and lines that are not UTF-8, and `LC_ALL=C`.
- All of `GREP_COLORS`. Before, only the match had a color.
- `-I`, `--binary-files`, `--line-buffered`, `--group-separator`, `--color=auto`, and messages for numbers that are none.
- `--include` and `--exclude`: the last one that fits is right.
- `-m` leaves standard input where the next program goes on. `-r` searches while it walks.
- `-w` tries shorter matches as well. `-z` with `.`, `^` and `$`.

### In a real system

- A line is printed at once. Before, it waited for the one after it.
- `egrep` and `fgrep` by their names, `--file`, `--exclude-from`, `-f -`, a pattern after `--`, and `[[:alpha:]]` for all letters.
- Long options can be shortened, and their value can be the next argument.
- Ends quietly when nobody reads its output any more, as in `| head -1`.

### PCRE / regex

- Detect nested unbounded quantifiers in oxidized-pcre2 (e.g. `((a+)*)+$`); return
  `MatchLimit` on non-trivial inputs that fail to match, mirroring PCRE2's
  exponential-backtracking safeguard. Fixes `pcre-abort`.
- Integrate `oxidized-pcre2` for `-P` mode (replaces `fancy-regex`).
- Cross-pattern backreference validation (exit 2 for `\1` referring to a group
  outside the current `-e` pattern).
- Automatic `fancy-regex` fallback for BRE/ERE patterns containing
  backreferences (the `regex` crate does not support them).
- Prefer longest match at each position for multiple `-e` patterns.
- PCRE `-w` uses `(?<!\w)(?!\w)` instead of `\b` (matches PCRE2 semantics).
- BRE-to-ERE conversion: `^`/`$` anchor position, literal `|`, bracket
  expressions, literal `*` at start, interval validation, unmatched paren
  detection, leading `*` in ERE.
- POSIX character class validation (exit 2 for invalid names).
- Per-pattern validation for unclosed bracket expressions.
- Escape `[` inside bracket expressions for `regex` crate compatibility.
- Stack-overflow detection for deeply nested regex; print error instead of
  crashing.
- Character-class misuse warning (`[:space:]` vs `[[:space:]]`).
- Formatted regex error messages to match GNU grep style.

### Options

- `-L` (files-without-match) prints filenames but exit code tracks real matches,
  not `-L` output (GNU behaviour).
- Exit code 2 (error) now takes precedence over 0 (match), except `-q`
  short-circuits on first match.
- `-r` vs `-R` split: `-R` uses `WalkDir::follow_links(true)`, detects
  recursion loops, and reports walker errors.
- Skip-read optimisation for `-m0`, `-f /dev/null`, `-v ""`: don't open files
  when no match is possible.
- Empty `-f` pattern file no longer early-exits; `-L` can still print.
- `-f FILE` includes empty lines as empty patterns; handles `-f /dev/null`
  correctly; fixed arg-parsing bug.
- `-e` patterns split on newlines per GNU semantics.
- `-NUM` context shorthand (e.g. `-3` for `-C 3`).
- `-T`/`--initial-tab` alignment after prefix.
- `-a`/`--text` and `--binary-files=text`.
- `-D skip`/`--devices=skip` to skip device files.
- `-d`/`--directories` with skip/read/recurse.
- `--exclude-dir` option for recursive search.
- `-r` defaults to current directory when no files are given.
- `-w` with `-F` applies word boundary checking to fixed strings.
- Empty pattern with `-w` and `-x` matches only empty lines.
- `-x` line matching works for regex mode.
- `--line-buffered` accepted as a no-op.
- `--help` output goes to stdout (not stderr).

### Output

- `--color=always` emits `\033[01;31m\033[K` / `\033[m\033[K` around matches.
- `GREP_COLORS` and deprecated `GREP_COLOR` environment variables honored
  (with deprecation warning for the latter).
- Binary-file detection emits "binary file matches"; ahead-peek catches late
  NUL bytes in files.
- Write-error detection via `checked_write!`/`checked_writeln!` macros;
  `safe_exit` flushes stdout and reports failures.

### Files and I/O

- Input-is-output detection (inode comparison) prevents infinite loops when
  `grep pattern file > file`.
- `lseek` stdin after `-m` so subsequent pipeline processes can read the rest.
- Skip input=output check for `-m` (max-count limits reading).
- `--include`/`--exclude` ordering semantics match GNU grep.
- `--include` filter applied to non-recursive file arguments.
- `--exclude-dir` root handling: don't exclude the implicit default `"."` root.
- `--directories=skip` and `--exclude-dir` strip leading `./` when matching.
- Prevent stdin fallback when file arguments were given but all excluded.
- Full glob matching for `--include`/`--exclude` (`*`, `?`, `[...]`).
- Raw byte I/O for non-UTF-8 input (C locale high bytes).
- `args_os()` for non-UTF-8 command-line arguments.

### Exit codes

- Return 2 on file errors; separate `-s` (`--no-messages`) from `-q`.
- `-L` early return and exit code fixes.

### Infrastructure

- 120s test timeout in `testsuite.nix`.
- `main.rs` split into six modules (`args`, `files`, `grep`, `matcher`,
  `pattern`, `main`).
