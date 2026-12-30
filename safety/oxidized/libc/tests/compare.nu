#!/usr/bin/env nu
# compare.nu PROJECT LIBRARY CARGO-ARGS...: links examples/compare.rs with glibc and with ours, of which LIBRARY is the directory, and fails if
# they do not do the same.
def main --wrapped [project: path, library: path, ...args: string] {
    let target = ($env.CARGO_TARGET_DIR? | default $"($project)/target")
    let run = {|name: string, flags: string|
        let args = [--release --example compare --target x86_64-unknown-linux-gnu --manifest-path $"($project)/Cargo.toml" ...$args]
        # Panics are caught in there.
        with-env {CARGO_TARGET_DIR: $"($target)/($name)", RUSTC_BOOTSTRAP: "1", RUSTFLAGS: $flags, CARGO_PROFILE_RELEASE_PANIC: "unwind", CARGO_PROFILE_RELEASE_LTO: "off"} {
            ^cargo build ...$args
        }
        let files = $"($target)/($name)/files"
        if ($files | path exists) { rm --recursive $files }
        mkdir $files
        ^$"($target)/($name)/x86_64-unknown-linux-gnu/release/examples/compare" "" $files | save --force $"($target)/($name).txt"
    }
    do $run glibc ""
    do $run ours $"-C target-feature=+crt-static -C link-arg=-nostartfiles -L native=($library)"
    let results = (["glibc" "ours"] | each {|n| open --raw $"($target)/($n).txt" })
    if $results.0 != $results.1 {
        ^diff --unified=0 $"($target)/glibc.txt" $"($target)/ours.txt" | complete | get stdout | print
        exit 1
    }
    print $"($results.0 | lines | length) lines are the same."
}
