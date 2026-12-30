#!/usr/bin/env nu
# compare.nu PROJECT LIBRARY CARGO-ARGS...: links examples/compare.rs with glibc and with ours, of which LIBRARY is the directory, and fails if
# they do not do the same. With bwrap in $PATH it also compares names of hosts, for which it needs a network of its own.
def main --wrapped [project: path, library: path, ...args: string] {
    let target = ($env.CARGO_TARGET_DIR? | default $"($project)/target")
    let etc = $"($target)/etc"
    mkdir $etc
    "nameserver 127.0.0.1\noptions timeout:1 attempts:1\nsearch test\n" | save --force $"($etc)/resolv.conf"
    "127.0.0.1 localhost\n10.9.8.7 in-hosts other # comment\nfe80::5%1 in-hosts\n192.0.2.5 five\n" | save --force $"($etc)/hosts"
    "http 80/tcp www # comment\ndomain 53/tcp\ndomain\t53/udp\nntp 123/udp\nbroken\nbad 99999/tcp\n" | save --force $"($etc)/services"
    "hosts: files dns\nservices: files\n" | save --force $"($etc)/nsswitch.conf"
    let sandbox = [--unshare-user --uid 0 --gid 0 --unshare-net --cap-add CAP_NET_BIND_SERVICE --cap-add CAP_NET_ADMIN --dev-bind / / --tmpfs /run --bind $etc /etc]
    let has_sandbox = (try { (^bwrap ...$sandbox true | complete).exit_code == 0 } catch { false })
    if not $has_sandbox { print "bwrap does not work here: names of hosts are not compared." }
    let run = {|name: string, flags: string|
        let args = [--release --example compare --target x86_64-unknown-linux-gnu --manifest-path $"($project)/Cargo.toml" ...$args]
        # Panics are caught in there.
        with-env {CARGO_TARGET_DIR: $"($target)/($name)", RUSTC_BOOTSTRAP: "1", RUSTFLAGS: $flags, CARGO_PROFILE_RELEASE_PANIC: "unwind", CARGO_PROFILE_RELEASE_LTO: "off"} {
            ^cargo build ...$args
        }
        let files = $"($target)/($name)/files"
        if ($files | path exists) { rm --recursive $files }
        mkdir $files
        let program = $"($target)/($name)/x86_64-unknown-linux-gnu/release/examples/compare"
        ^$program "" $files | save --force $"($target)/($name).txt"
        if $has_sandbox { ^bwrap ...$sandbox $program names | save --append $"($target)/($name).txt" }
    }
    do $run glibc ""
    do $run ours $"-C target-feature=+crt-static -C link-arg=-nostartfiles -L native=($library)"
    ^$nu.current-exe --no-config-file $"($library)/check-calls.nu" $"($target)/ours/x86_64-unknown-linux-gnu/release/examples/compare"
    let results = (["glibc" "ours"] | each {|n| open --raw $"($target)/($n).txt" })
    if $results.0 != $results.1 {
        ^diff --unified=0 $"($target)/glibc.txt" $"($target)/ours.txt" | complete | get stdout | print
        exit 1
    }
    print $"($results.0 | lines | length) lines are the same."
}
