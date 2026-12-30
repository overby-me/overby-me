#!/usr/bin/env nu
# build-shared.nu [--rpath DIR] CARGO-ARGS...: cargo build, with the programs linked to libsystemd-shared-262.so, in target/shared if
# $CARGO_TARGET_DIR does not say otherwise. What shall be installed together has to be built by one call: the features of the crates,
# and with them the names of the symbols, depend on all packages that are named. Without arguments it builds all programs for
# development.
#
# Rust's standard library goes into libsystemd-shared, too. rustc does that only if there is no libstd.so to be found, so it gets a
# directory with links to the libraries of its own without that one. A program would need libstd.so as another library otherwise,
# which costs each start 0.7 ms and names it after the build of the compiler.

# Pointers that have to be relocated take a few bits instead of 24 bytes, and there is no table for dynamic linkers before 2006: 2 MB of
# 55 less. Needs glibc 2.36.
const SMALLER = "-C link-arg=-Wl,-z,pack-relative-relocs -C link-arg=-Wl,--hash-style=gnu"

def main --wrapped [--rpath: string, ...args: string] {
    let here = ($env.CURRENT_FILE | path dirname | path dirname)
    let target = ($env.CARGO_TARGET_DIR? | default $"($here)/target/shared" | path expand)
    let sysroot = (^rustc --print sysroot | str trim)
    let host = (^rustc -vV | parse --regex '(?m)^host: (?<h>.*)$' | get 0.h)
    let copy = $"($target)/sysroot-($sysroot | hash sha256 | str substring 0..15)"
    let libraries = $"lib/rustlib/($host)/lib"
    mkdir $"($copy)/($libraries)"
    for f in (ls --full-paths $"($sysroot)/($libraries)" | get name | where {|f| ($f | path basename) !~ '^libstd-.*\.so$' }) {
        ^ln -sfn $f $"($copy)/($libraries)/"
    }
    # Programs find it next to themselves, or where the package has it.
    let rpath = ($rpath | default "$ORIGIN")
    $env.CARGO_TARGET_DIR = $target
    $env.RUSTFLAGS = $"($env.RUSTFLAGS? | default '') --cfg systemd_shared --sysroot=($copy) -C link-arg=-Wl,-rpath,($rpath) ($SMALLER)"
    # The same as a cfg, by which cargo chooses the crates: see sd_basic::config.
    if $env.SYSTEMD_OPTION_CRYPTO? == "rust" { $env.RUSTFLAGS += " --cfg crypto_in_rust" }
    if $env.SYSTEMD_OPTION_CRYPTSETUP? == "rust" { $env.RUSTFLAGS += " --cfg cryptsetup_in_rust" }
    let args = (if ($args | is-empty) { ["--workspace" "--bins"] } else { $args })
    # Nothing would link it then, but cargo unites the features of all packages, and those of this one bring parsers into p256.
    let args = $args ++ (if "--workspace" in $args and $env.SYSTEMD_OPTION_CRYPTO? != "rust" { ["--exclude" "sd-crypto"] } else { [] })
    # Under the GPL, which only programs that somebody wants to have it should be.
    let args = $args ++ (if "--workspace" in $args and $env.SYSTEMD_OPTION_CRYPTSETUP? != "rust" { ["--exclude" "sd-luks"] } else { [] })
    ^cargo build --manifest-path $"($here)/Cargo.toml" ...$args
    # What rustc calls it cannot have a hyphen.
    for f in (glob $"($target)/{*,*/*}/libsystemd_shared.so") {
        let name = (^readelf -dW $f | parse --regex 'SONAME.*\[(?<n>.*)\]' | get 0.n)
        ^ln -sfn libsystemd_shared.so ($f | path dirname | path join $name)
    }
}
