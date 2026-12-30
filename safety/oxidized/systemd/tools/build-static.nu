#!/usr/bin/env nu
# build-static.nu --libc DIR [--stay FILE] [--separate | --test] CARGO-ARGS...: cargo build of programs without a C library, all if no package is named.
# DIR has the libc.a of ../../libc, which stands in for glibc, and its check-calls.nu. They are in target/static if $CARGO_TARGET_DIR does not
# say otherwise: PID 1, systemd-executor, and `systemd-programs`, which is all the others and does what the one would do whose name it is called
# by. Those in FILE, of ../package/stays.nu, are not in there. With --separate each is a file of its own. --test is for `cargo test` on this library.
#
# Programs that load modules in C, and shared libraries, cannot be built like this: see docs/ARCHITECTURE.md.

const HERE = (path self | path dirname)

# These are loaded by programs of others, or load what others write. nss-systemd is as well, but the C library has a place for it.
const LEFT_OUT = [
    cryptsetup-token-fido2 cryptsetup-token-pkcs11 cryptsetup-token-tpm2 libsystemd libudev nss-myhostname nss-mymachines nss-resolve pam-systemd
    pam-systemd-home pam-systemd-loadkey systemd-driver-host systemd-shared
]
# PID 1 has no `main()` of Rust. systemd-executor starts every service, and a small program starts in a third of the time.
export const ALONE = [systemd systemd-executor]

def main --wrapped [--libc: path, --separate, --test, --stay: path, ...args: string] {
    let project = ($HERE | path dirname)
    let target = ($env.CARGO_TARGET_DIR? | default $"($project)/target/static" | path expand)
    let host = (^rustc -vV | parse --regex '(?m)^host: (?<h>.*)$' | get 0.h)
    $env.CARGO_TARGET_DIR = $target
    # systemd-driver-host, on glibc, loads the drivers for all of them.
    $env.SYSTEMD_OPTION_DRIVERS = "process"
    let flags = $"-C target-feature=+crt-static -C link-arg=-nostartfiles -L native=($libc) -C link-arg=-Wl,-z,pack-relative-relocs --cfg libc_in_rust"
    $env.RUSTFLAGS = $"($env.RUSTFLAGS? | default '') ($flags)"
    if $env.SYSTEMD_OPTION_CRYPTO? == "rust" { $env.RUSTFLAGS += " --cfg crypto_in_rust" }
    if $env.SYSTEMD_OPTION_CRYPTSETUP? == "rust" { $env.RUSTFLAGS += " --cfg cryptsetup_in_rust" }
    let programs = $"($target)/programs"
    # For the examples in comments.
    if $test { $env.RUSTDOCFLAGS = $"($env.RUSTDOCFLAGS? | default '') ($env.RUSTFLAGS)" }
    $env.RUSTC_WORKSPACE_WRAPPER = $"($HERE)/program-as-library.nu"
    if not ($separate or $test) {
        mkdir $programs
        $env.RUSTFLAGS += " --cfg systemd_multicall"
        $env.SYSTEMD_PROGRAMS = $programs
    }
    let args = (if ([-p --package --workspace] | any {|a| $a in $args }) { $args } else { [--workspace --bins --lib ...($LEFT_OUT | each {|p| [--exclude $p] } | flatten) ...$args] })
    # With a target cargo leaves build scripts and macros alone, which run on glibc.
    ^cargo (if $test { "test" } else { "build" }) --target $host --manifest-path $"($project)/Cargo.toml" ...$args
    if $separate or $test { return }

    # What was built by this call or by an earlier one, by its name.
    let stays = (if $stay != null { open $stay | where not also | get name } else { [] })
    let left_out = $ALONE ++ $stays
    let found = (glob $"($programs)/*.nuon" | each {|f| open $f } | where name not-in $left_out | sort-by name)
    let deps = ($found | get 0.dir)
    # The library of a crate, which stands for users that services know, is no program.
    let module = $"($programs)/libnss_systemd.rlib"
    let calls = ($found | enumerate | each {|p| $"    \(\"($p.item.name)\", p($p.index)::__main\)," } | str join "\n")
    let crates = ($found | enumerate | each {|p| $"extern crate p($p.index);" } | str join "\n")
    $"($crates)\nextern crate nss_systemd as _;\n\nconst PROGRAMS: &[\(&str, fn\(\) -> std::process::ExitCode\)] = &[\n($calls)\n];\n\n(open --raw $"($HERE)/multicall.rs" | decode utf-8)" | save --force $"($programs)/main.rs"
    {programs: ($found | get name), alone: ($ALONE | where {|p| $p not-in $stays })} | save --force $"($deps | path dirname)/static.nuon"
    let options = (if "--release" in $args { [-C opt-level=2 -C panic=abort -C codegen-units=1] } else { [] })
    let externs = ($found | enumerate | each {|p| [--extern $"p($p.index)=($p.item.file)"] } | flatten)
    let out = ($deps | path dirname | path join systemd-programs)
    (^rustc --edition 2024 --crate-name systemd_programs --crate-type bin --target $host ...($flags | split row " ") ...$options ...$externs
        -L $"dependency=($deps)" -L $"dependency=($target)/(if '--release' in $args { 'release' } else { 'debug' })/deps" ...($found | get native | flatten | uniq | each {|l| [-L $l] } | flatten)
        --extern $"nss_systemd=($module)" -C link-arg=-Wl,-u,_nss_systemd_getpwnam_r -o $out $"($programs)/main.rs")
    # The linker is content with functions that nobody has, if only the name is weak.
    ^$nu.current-exe --no-config-file $"($libc)/check-calls.nu" ...($ALONE | where {|p| $p not-in $stays } | each {|p| $"($deps | path dirname)/($p)" }) $out
}
