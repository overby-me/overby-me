# Changelog

All notable changes to oxidized-awk.

## [Unreleased]

### Compared with gawk, program by program

- **`print (a > b)`, `print (1, 2) in x` and `if (a &&` with a line break were syntax errors.** `-2^2` was 4.
- **Whole numbers above 10^16 are printed in full**, as `fact(20)`. `%g` and `print 1e-7` have the form of C. `%d` has no largest number.
- `switch`, `**`, `**=`, `\u20ac`, octal numbers such as `011`, a string that goes on in the next line.
- **The longest match**: `sub(/a|ab/, "x")` makes `x` of `ab`. `.` fits a line break.
- **`split`** with a pattern keeps empty parts at the ends, an empty text has none, and the separators go to a fourth array.
- `gsub(/x*/, "-")` where gawk puts them, `gensub` with a number, `&` and `\\` in replacements, `m[1, "start"]` of `match`.
- `print > (directory "/" name)`, and `> "/dev/stdout"` in the right order.
- `asort` sorts numbers from the input as numbers, with an order as third argument. `PROCINFO["sorted_in"]`.
- `-F` with escapes. `-F ''` splits into characters.
- `^*a` and `a{}` as in gawk: 2,126 pairs of a pattern and a text give the same with both, but for one with `[=a=]`.
- An error if `printf` has too few arguments. `srand()` gives the last seed.

### gawk 5.4

- Patterns are checked as gawk 5.4 does it, before anything runs, and with its messages: `+a`, `[a-c-e]`, `[z-a]`, `a{2` and `[[:foo:]]` are
  errors, `^+` repeats the start of the line, `)` and `{` can stand for themselves.
- **A division by zero is an error.** Before, `1/x` was `inf` and `1%x` was 0.
- `\<`, `\>`, `\y`, `` \` `` and `\'` in patterns. `&&` in brackets, and `[.a.]`, stand for their characters.
- A warning for an `OFMT` or `CONVFMT` that is not a format for numbers.

### In a real system

- Records are read when they are needed, from files, pipes and `getline`. Before, awk read all of its input first.
- Characters are those of UTF-8 if the locale has it: in `length`, `substr`, patterns and `-F`.
- `name=value` among the files, files from `ARGV` as the program leaves it, `nextfile`, `ENVIRON`, `fflush`, `strftime`, `mktime`, `strtonum`,
  `and`, `or`, `xor`, `lshift`, `rshift`, `compl`, and `length` without parentheses.
- `-v n=5` is a number if it looks like one. `\r` at the end of a line stays.
- `--assign`, `--field-separator`, `--file`, `--source`, `-e`.
- Long options can be shortened, and their value can be the next argument.
- Ends quietly when nobody reads its output any more, as in `| head -1`.

### Test suite compatibility

Of the 458 tests of gawk 5.4.1 that are a script with or without an input, 313 pass. Until 2026-12-31 this counted 268 of the 303
`BASIC_TESTS`, 21 of them without the option that they are about, and none of the other groups.

### Encoding and I/O

- Byte-preserving I/O via Latin-1 mapping. Input bytes 0–255 decode to
  Unicode chars U+0000–U+00FF through `bytes_to_string`; output via
  `write_awk` emits those chars as single bytes and higher code points
  as UTF-8. Round-trips non-UTF-8 bytes through the interpreter and
  matches gawk's C-locale byte semantics (rebt8b1, gsubnulli18n,
  trailbs, getnr2tm).
- `print`/`printf` to stdout, files, append files, and pipes all go
  through `write_awk` for consistent byte output.
- Input reader and `-f` source reader use `bytes_to_string` so binary
  input and non-UTF-8 source files (e.g. ISO-8859-encoded scripts in
  the gawk test suite) parse.

### Random numbers

- Port of gawk's bundled BSD `random()` (`support/random.c`) as
  `GawkRng`: TYPE_4 variant with 63-element LFSR state, Park–Miller
  seed-expand via `good_rand`, 512-slot shuffle buffer. Produces
  bit-identical output to gawk for any `srand(seed)` (rand).

### Lexer

- `/=` disambiguation via `slash_eq_looks_like_regex`. When the
  previous two tokens are both value-like (ident/string/regex/number/
  close paren/bracket) *and* a closing `/` appears before any
  statement terminator, the lexer emits a Regex with body starting at
  `=`. Otherwise emits `SlashAssign`. Mirrors gawk's `want_regexp`
  parser-feedback scheme narrowly enough to parse `print $re c /= d/`
  as concatenation of three values while preserving ordinary
  `a /= b` compound assignment (parsefld).
- Binary-operator tokens (`+`, `-`, `*`, `%`) included in the
  can-be-regex context so `print /a/ + /b/` sums regex-match results.
- Regex literal bracket-class state: `/` inside `[...]` doesn't
  terminate the regex; a leading `]` (or `]` after `^`) stays literal
  (regexpbrack).

### Parser

- `getline $target` absorbs one post-inc/dec into the target
  (`$ non_post_simp_exp opt_incdec` production). `parse_postfix` lets
  a Getline result be wrapped in at most one PostInc/PostDec. A
  further `++`/`--` in concat position errors immediately with the
  caret at the offending token (getlnfa).
- Lvalue check for field post-increment assignment (`$i++ = 3`)
  reports the caret at the end of the rhs expression (badassign1).
- `Token::Regex` triggers concatenation in `parse_concatenation` so
  `c /regex/` (regex after a value) produces a Concat.
- Function-name pre-scan for forward references (avoids false
  "unknown function" on `a (b)` concatenation).
- Adjacent-paren function calls for non-declared functions
  (callparam).
- For-loop empty-body semicolon handling (forsimp).
- `$` field-ref with unary/prefix operators (`$+i++`).
- Pre-execution scan for function-as-gsub-target errors (gsubasgn).
- Compile-time div-by-zero check (divzero).
- `$` postfix binding with per-level `++` (parse1).

### Regex compilation pipeline

- `expand_hex_escapes` pre-expands `\xHH` to literal characters before
  bracket-class parsing, so `[^[]\x5b` becomes `[^[][` — an
  unbalanced class that gawk (and now oxidized-awk) rejects at compile
  (regexpbad).
- Octal escape `\ddd` (1–3 octal digits) converts to `\x{HEX}` so
  Rust's regex crate accepts it (`[\300-\337]` works — range2).
- `[` inside a class is auto-escaped except when introducing a POSIX
  named class like `[[:upper:]]` (rebrackloc).
- Leading `]` in a class becomes `\]` so Rust doesn't read `[]` as
  empty (POSIX literal-first).
- Leading `-` followed by `-X` emits `\x{2D}` so the range survives
  Rust's parse (regrange).
- POSIX single-char collating elements `[.c.]` rewrite to `c`.

### Record and field handling

- RS splitting tracks the matched separator per record and populates
  `RT`. Shared `split_by_rs()` between `process_stream` and pipe
  getline (`pipe_records: HashMap<String, PipeRecordState>` cache
  keyed by command string).
- Paragraph mode (`RS = ""`): skips leading newlines, uses `\n\n+`
  regex, keeps trailing newline as the last record's `RT` (rsnullre,
  rsnulw, rsnul1nl; no regression on swaplns).
- Zero-width regex RS (e.g. `RS = "()"`) treated as no-split — whole
  input becomes one record with `RT = ""`.
- Single-char RS splitting reads full input then splits.
- Range pattern same-line end detection (`/foo/,/bar/` on a line
  containing both).
- Always rebuild `$0` on field assignment (fscaret).

### Arrays and function parameters

- Per-frame alias map (`array_aliases: HashMap<String, String>`) on
  the interpreter. `resolve_array_name()` runs before every
  `self.arrays.*` access. Call setup builds aliases for Var args,
  flattens chains through the caller's aliases, skips self-aliases,
  and for scalar params whose name coincides with a canonical alias
  target it skips the `arrays[name]` save/remove so the caller's
  array isn't orphaned. Multiple function parameters sharing the same
  caller array now see each other's writes; uninitialized vars
  passed by reference promote to arrays (aryprm8, arryref2 and
  siblings).
- Scalar/array conflict detection with provenance chains through
  aliased parameters (aryprm1–7, arryref3–5, fnaryscl, arrayparm).
- Array auto-vivification on element read.

### `sub` / `gsub` / `gensub`

- String patterns treated as regex (not escaped).
- Backslash handling: `\\` at end preserved, `\\&` → `\` + matched
  (backgsub, subback).
- `split()` anchor edge cases: empty leading/trailing elements from
  `^`/`$` removed.
- Split `awk_replace` (sub/gsub) from `gensub_replace` (backrefs).

### Getline

- `cmd | getline` honors non-default RS by caching the full pipe
  output on first access and splitting by the current RS. Subsequent
  getlines advance through cached records so paragraph-mode reads see
  every paragraph (rstest5).
- Bare getline reads from the current input stream via pre-read
  records.

### Printf / sprintf

- All standard specifiers: `%d`/`%i`/`%o`/`%x`/`%X`/`%e`/`%E`/`%f`/
  `%F`/`%g`/`%G`/`%s`/`%c`/`%%`.
- Width, precision, flags (`-`, `+`, `0`, `#`, space).
- Dynamic width `*` (negative = left-align).
- `%s` width uses character count (not bytes) so U+FFFD pads the
  same visual width as gawk's byte count on pre-decode bytes.
- `%c` prefers first char of a string over numeric conversion.
- `%.0d` with zero precision suppresses zero output; zero-flag
  ignored when precision is given for integers (POSIX).
- Infinity/NaN formatting; `%#g` keeps trailing zeros, `%#f` forces
  decimal point.
- `OFMT` for numeric `print`; `CONVFMT` for string concatenation.
- Parenthesized `printf(fmt, args...)`.
- Unary plus, hex literal parsing in `parse_num`, hex parsing removed
  from `parse_num` (lexer-only per POSIX).

### Errors and diagnostics

- Runtime regex errors for dynamic patterns use gawk's
  `(FILENAME=- FNR=1) fatal: invalid regexp: Trailing backslash:
  /regex/` format, written via `write_awk` (trailbs).
- Syntax errors with source line and caret position (parseme,
  noparms, synerr1–3).
- Function-as-array/variable detection (delfunc, fnarray, fnarray2,
  fnamedat, fnasgnm, gsubasgn target).
- Function-as-variable error with space between name and `(`.
- Compile-time division-by-zero.
- `NF` assignment with negative value fatal.
- Scalar parameter error message.

### Values

- `StrNum` type for input strings and fields: numeric
  boolean/comparison semantics.
- Fields stored as Value (preserves Str vs StrNum from assignment vs
  input).
- `$0` assignment from string literal preserves Str type for
  boolean.
