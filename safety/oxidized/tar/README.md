# Oxidized Tar

<!-- publish:begin -->
> Part of the [overby.me monorepo](https://tangled.org/overby.me/overby.me), where this lives in
> [`safety/oxidized/tar`](https://tangled.org/overby.me/overby.me/tree/main/safety/oxidized/tar) and where all development happens.
>
> It is also published on its own, as
> [tangled.org/overby.me/oxidized-tar](https://tangled.org/overby.me/oxidized-tar) and
> [github.com/overby-me/oxidized-tar](https://github.com/overby-me/oxidized-tar). Both
> are read-only mirrors, rebuilt from the monorepo with
> [josh](https://github.com/josh-project/josh): a commit made to either is
> overwritten by the next sync, so please open issues and pull requests on the
> monorepo.
<!-- publish:end -->

A pure-Rust reimplementation of GNU `tar(1)` that aims to be output-
compatible with the upstream tool.

**Of the 227 tests of GNU tar 1.35, 196 pass, 28 skip themselves and 3 are not run** (`exclude17`, `exclude18`,
`sparsemvp`). Those that skip themselves want root, extended attributes, access control lists, or programs that the sandbox lacks.

## Building

```sh
nix build .#oxidized-tar
./result/bin/tar --help
```

A debug build is also available as `.#oxidized-tar-dev` for quick iteration.

## Running the test suite

Tests are run in a Nix sandbox. Each test comes from the GNU tar 1.35
source tarball; the upstream `tests/testsuite` (autom4te-built) runs the
selected test ID with `TAR` pointed at oxidized-tar. A shared
`gnutar-test-harness` derivation prebuilds the harness once.

```sh
# Run a single test
nix build .#checks.x86_64-linux.oxidized-tar-test-{name}

# View failure diff
nix log .#checks.x86_64-linux.oxidized-tar-test-{name}

# Run the full 224-test matrix at -j8
awk '{print ".#checks.x86_64-linux.oxidized-tar-test-"$1}' names.txt \
  | xargs nix build --max-jobs 8 --keep-going --no-link
```

See `default.nix` for the full list of test names. Tests time out after
600 s (heavy sparse + checkpoint tests like `sptrcreat` / `sptrdiff01`
need the headroom under high-parallel `nix build` swarms).

## Supported features

All GNU tar 1.35 surface area exercised by the upstream test suite,
including:

### Core operations

- `c` / `t` / `x` / `d` / `r` / `u` / `--delete` / `--test-label` for
  regular files, directories, symlinks, and hard links.
- Hard-link detection via `(dev, inode)` map; second occurrence becomes
  a `Link` entry pointing at the first archived path.
- Volume labels (`-V LABEL` / `--label=`) written as a leading `V`
  block; extract / append / update / `--test-label` fnmatch-verify.

### Path and directory handling

- Positional `-C DIR` in create, append, and extract, plus inside `-T`
  files (each path carries its own chdir context).
- `-T -` (stdin), nested `-T FILE` with recursion detection, `--null`
  with auto-fallback when a stray NUL appears.
- Archive-can't-contain-itself check so `tar cf a.tar .` doesn't recurse
  into the growing archive.
- Positional `--no-recursion` / `--recursion` (and `--no-recurs` /
  `--no-recur` abbreviations).

### Excludes and matching

- `--exclude`, `--exclude-from`, `--exclude-caches[*]`, `--exclude-tag[*]`,
  `--exclude-backups`, `--exclude-vcs`.
- `--exclude-ignore`, `--exclude-vcs-ignores`: patterns from a file in each directory, with the meaning that
  they have for GNU tar.
- Match modifiers: `--wildcards` / `--no-wildcards`, `--anchored` /
  `--no-anchored`, `--ignore-case`, `--wildcards-match-slash`.
- `--newer`, `--after-date`, `--newer-mtime`.

### Owner / group / time / mode

- `--owner-map=FILE`, `--group-map=FILE`, `--owner=NAME[:UID]`,
  `--group=NAME[:GID]`, `--numeric-owner`.
- `--mtime`, `--newer` and `--newer-mtime` take a file, `@SECONDS`, and dates such as `2020-01-02 03:04 UTC`,
  `Jan 2 2020` or `3 days ago`. `--clamp-mtime`, `--mode` with letters and numbers,
  `--preserve-permissions`, `--no-same-permissions`, `--atime-preserve`.

### Transforms and naming

- `--transform` / `--xform` with all that GNU tar knows: groups, `&`, `\U` and `\u`, `g`, `i`, `x`, a number, scopes, `flags=`,
  and several expressions with `;`.
- The formats `v7`, `oldgnu`, `gnu`, `ustar` and `posix`, with `--pax-option`. Archives are the same as those of GNU tar, byte
  for byte.
- Format-aware name-length enforcement: V7 rejects > 99 chars; strict
  ustar rejects unsplittable > 100 chars; posix/pax ride PAX extended
  headers.
- Raw GNU header path writes bypass the tar crate's `..` / absolute-path
  validation; long names trigger GNU `LongLink` blocks.

### Compression

- Built-in `--gzip` / `--bzip2` / `--xz` (written in Rust, for files of several parts too) plus `-I PROGRAM` /
  `--use-compress-program` external compressors. Non-zero child status
  surfaces GNU's `Error is not recoverable: exiting now`. Built-in
  compressors tag file-open failures `tar (child):` and bail before
  `--remove-files` runs on a half-built archive.
- Empty gzip / bzip2 / xz streams report `Child returned status 1`
  rather than `unexpected end of file`.

### Multi-volume

- `-M` / `--multi-volume`, `-L N` / `--tape-length=N` (with `K/M/G`),
  multiple `-f FILE` slots, `-R` / `--block-number`, bundled short forms
  for `M` / `R` / `n` / `w`.
- Create: `Vec<u8>`-backed split with proper GNU `M` continuation
  headers (mid-entry split markers and zero-size trailers as required).
  `--label=X -M` writes `X Volume 1`.
- Extract / list: stream concatenation that strips leading `M` blocks,
  with straddle detection for pax-format entries that fit
  header + partial data plus padding in one volume but continue in the
  next. `-tMR` walks volumes directly with proper block counts.

### Sparse files

- `--sparse` / `-S` actually emits sparse entries (oldgnu `S` typeflag
  with inline + chained `GnuExtSparseHeader` blocks).
- `--sparse-version=0.0|0.1|1.0` selects PAX-encoded sparse maps via
  `GNU.sparse.*` keys.
- `--hole-detection=raw|seek` chooses between byte-scan (always finds
  512-byte holes) and SEEK_HOLE/SEEK_DATA (faster but block-granular).
- Sparse multi-volume: parser walks the chain of ext sparse blocks so
  the splitter and stitcher keep the sparse map intact across volume
  boundaries.

### Listed-incremental (`-g` / `--listed-incremental`)

- Snapshot file I/O (GNU format 2 header + time + per-dir records).
- Per-dir dumpdir state in snapshot; child entries marked `Y`
  (changed/new), `N` (unchanged), `D` (directory).
- Directory rename detection by `(dev, inode)` match → `R old` / `T new`
  dumpdir codes; extract-side staged temp-rename pass survives cyclic
  / chained renames.
- Extract-side delete sweep removes disk children not mentioned in the
  dumpdir (gated on `-v`).
- `Directory is new` / `Directory has been renamed from` warnings
  (suppressible via `--warning=no-new-dir` / `no-rename-directory`).
- `File removed before we read it` warning when an entry vanishes
  mid-walk; the report walks up parents to surface the topmost gone
  ancestor.
- Two-pass walk (dirs then files) when positional `-C` sentinels are
  present; global cross-source sort with per-entry CWD tracking.
- Per-source dedup: if a directory's `(dev, inode)` is owned by a
  different source argument, it (and its descendants) are skipped, with
  owner tracking so the actual owning source is not locked out.
- Absolute-path source preservation in incremental mode (no leading
  `/` strip).
- `--incremental` / `-G` standalone (no snapshot file) accepted.

### Concatenate / catenate

- `-A` / `--catenate` / `--concatenate` raw-byte-copies source archive
  contents (up to EOF marker) onto the destination, then writes a new
  two-block terminator.

### Diff / extract

- Diff: `Not linked to X`, `Symlink differs`, `Mod time differs`,
  `Contents differ` with GNU wording; directory mtime omitted so child
  changes don't taint the parent.
- `tar d` comparison re-stats the on-disk file after reading the
  archive side, so a concurrent truncation reports `Size differs`.
- `PaddedReader` keeps the archive valid when a source file shrinks
  during read.
- Deferred directory-mode restore for read-only dirs; `--overwrite` +
  symlink handling honours `-h`; `--backup` renames to `NAME~`; mkdir
  failures emit GNU's `Cannot mkdir` / `Cannot open` pair using the
  archive-relative name.
- `--keep-directory-symlink` keeps a symlink-to-dir at a directory
  entry; default replaces it with a real directory.

### Checkpoints

`--checkpoint` and all of `--checkpoint-action`: `dot`, `bell`, `echo`, `ttyout`, `exec`, `sleep`, `totals` and `wait`.

### Misc options

- `--ignore-failed-read`, `--keep-old-files` / `-k`, `--skip-old-files`, `--keep-newer-files`, `--overwrite`,
  `--unlink-first`, `--recursive-unlink`, `--backup[=CONTROL]`, `--suffix`, `--remove-files`, `--verify` / `-W`,
  `--to-stdout` / `-O`, `--to-command`, `--one-top-level[=DIR]`, `--show-transformed-names`,
  `--no-overwrite-dir`, `--occurrence[=N]`, `--index-file=FILE`, `--ignore-zeros`, `--hard-dereference`,
  `--one-file-system`, `--sort=name|inode`, `--totals`, `-w`.
- `--remove-files` removes what is in the archive, after the archive is complete, and nothing else.
- `-l` / `--check-links` emits `Missing links to 'PATH'.` when a
  multi-link file is archived without all peer hard links.
- Non-printable bytes octal-escaped in `-t` and `-vc` listings.
- `--warning=no-<name>` parses for `new-dir`, `rename-directory`,
  `file-removed`.

## Known limitations

- **Extended attributes, access control lists and SELinux contexts are not kept.** `--xattrs`, `--acls` and `--selinux` say so. Do not
  use this tar for backups that need them.
- No archives on other computers: `host:file` is the name of a file here.
- `--quoting-style` knows `literal`, `escape` and `c`, not those for shells. `--quote-chars`, `--new-volume-script`, `--volno-file`,
  `--starting-file` and `--show-snapshot-field-ranges` are errors.
- Volumes that GNU tar has written in the format `posix` are not read.
- GNU tar makes some mistakes that this one does not: it never ends with `--transform 's/b*/-/g'`, and adds a second to times
  before 1970 with a fraction in its lists.

## Layout

```text
safety/oxidized/tar/
  Cargo.toml
  default.nix       # Nix package + harness + per-test flake checks
  testsuite.nix     # Per-test Nix sandbox runner
  CHANGELOG.md
  README.md
  src/
    main.rs         # Options, packing and unpacking
    member.rs       # What an archive says about a member, with its pax records and holes
    format.rs       # Writes headers in the five formats
    diff.rs, delete.rs, packed.rs    # --diff, --delete, --remove-files
    snapshot.rs     # The file of --listed-incremental
    compression.rs  # gzip, bzip2 and xz
    transform.rs, metadata.rs        # --transform; --mode, --mtime, --owner
    glob.rs, ignore.rs, posix.rs     # Patterns
    checkpoint.rs, child.rs, confirm.rs, output.rs, names.rs
```
