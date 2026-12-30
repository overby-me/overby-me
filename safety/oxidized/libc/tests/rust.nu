#!/usr/bin/env nu
# rust.nu SOURCE LIBRARY OUT: the tests that Rust has for its own library, with glibc and with ours, of which LIBRARY is the directory. SOURCE is the
# directory `library` of Rust's sources, with `vendor` in it, and it has to be of the version of the compiler. Fails if ours fails where glibc does not.

const TARGET = "x86_64-unknown-linux-gnu"
const EXPECTED = {
    "std sys::pal::unix::weak::dlsym::tests::weak_existing": "a static program has no table of names, so dlsym() finds nothing"
}

def main [source: path, library: path, out: path] {
    mkdir $out
    let work = $"($out)/library"
    if not ($work | path exists) {
        ^cp --recursive --no-preserve=mode $source $work
    }
    cd $work
    let results = ({glibc: [], ours: [-Ctarget-feature=+crt-static -Clink-arg=-nostartfiles $"-Lnative=($library)"]} | items {|name, flags|
        let target_dir = $"($out)/($name)"
        let common = {
            RUSTC_BOOTSTRAP: "1", CFG_COMPILER_HOST_TRIPLE: $TARGET, __CARGO_DEFAULT_LIB_METADATA: "tests"
            CARGO_PROFILE_RELEASE_DEBUG: "0"
        }
        let args = [--offline --release --target $TARGET --manifest-path sysroot/Cargo.toml --features "panic-unwind backtrace"]
        let flags = [-Zforce-unstable-if-unmarked -Cprefer-dynamic=no ...$flags]
        # The programs with tests want a library with the same flags in the place where the compiler looks for one.
        with-env ({...$common, CARGO_TARGET_DIR: $"($target_dir)/library", RUSTFLAGS: ($flags | str join " ")}) { ^cargo build ...$args }
        let sysroot = $"($target_dir)/sysroot/lib/rustlib/($TARGET)/lib"
        mkdir $sysroot
        ^cp ...(glob $"($target_dir)/library/($TARGET)/release/deps/*.rlib") $sysroot
        let flags = [...$flags --sysroot $"($target_dir)/sysroot"]
        let programs = (with-env ({...$common, CARGO_TARGET_DIR: $"($target_dir)/tests", RUSTFLAGS: ($flags | str join " ")}) {
            ^cargo test ...$args --package std --package alloctests --package coretests --no-run --message-format json
        } | lines | each { from json } | where reason == "compiler-artifact" and executable? != null and target.kind != ["bench"])
        $programs | each {|p|
            # They look for files next to their sources.
            cd ($p.manifest_path | path dirname)
            let r = (^timeout 900 $p.executable | complete)
            let tests = ($r.stdout | parse --regex '(?m)^test (?<name>\S+)(?: - should panic)? \.\.\. (?:.*\n)*?.*?\b(?<result>ok|FAILED|ignored)\b')
            let of = $p.manifest_path | path dirname | path basename
            {of: $of, program: $p.target.name, code: $r.exit_code, tests: ($tests | insert id {|t| $"($p.target.name) ($t.name)" }), text: $r.stdout}
        } | insert library $name
    } | flatten)
    for s in ($results | group-by --to-table library of) {
        let sums = ($s.items.text | each { parse --regex '(?m)^test result: .*?(?<passed>\d+) passed; (?<failed>\d+) failed; (?<ignored>\d+) ignored' } | flatten)
        let sum = {|column: string| $sums | get --optional $column | default [] | into int | append 0 | math sum }
        print $"($s.of) with ($s.library): (do $sum passed) passed, (do $sum failed) failed, (do $sum ignored) ignored, in ($s.items | length) programs"
    }
    let failed = {|name: string| $results | where library == $name | get tests | flatten | where result == "FAILED" | get id }
    let crashed = ($results | where code not-in [0 101] | each {|r| $"($r.program) with ($r.library): ended with ($r.code)" })
    let known = ($EXPECTED | columns)
    let new = ((do $failed ours) | where $it not-in $known and $it not-in (do $failed glibc))
    for t in (do $failed glibc) { print $"with glibc: ($t) fails" }
    for t in ($EXPECTED | transpose name why) { print $"($t.name) fails, since ($t.why)" }
    for t in $new { print $"($t) fails" }
    for t in $crashed { print $t }
    let gone = ($known | where $it not-in (do $failed ours))
    for t in $gone { print $"($t) passes, but there is a reason why it should not" }
    if ($new | is-not-empty) or ($crashed | is-not-empty) or ($gone | is-not-empty) { exit 1 }
}
