#!/usr/bin/env nu
# link-shared.nu WORKSPACE [--write] [PACKAGE...]: every program has to be linked to libsystemd-shared-262.so when the workspace
# is built with --cfg systemd_shared. That takes a dependency in its Cargo.toml and a line in its root. Names the programs without
# them and exits with 7, or adds them with --write, which can be repeated at any time. Without packages: all of them.
#
# What is loaded into the processes of others stays self-contained: PAM and NSS modules (cdylib), and the plugins for cryptsetup.

const LINE = "sd_basic::link_shared_library!();"
const SECTION = "[target.'cfg(systemd_shared)'.dependencies]"
const DEPENDENCY = 'systemd-shared = { path = "../systemd-shared" }'

# Below the inner attributes and doc comments, and below #[macro_use(...)] extern crate, which is usually found there.
export def insert-at [lines: list<string>] {
    mut i = 0
    mut at = 0
    while $i < ($lines | length) {
        let l = ($lines | get $i | str trim)
        if ($l | str starts-with "//!") {
            $at = $i + 1
        } else if ($l | str starts-with "#![") {
            # It may take several lines.
            while not ($lines | get $i | str trim | str ends-with "]") { $i += 1 }
            $at = $i + 1
        } else if ($l | str starts-with "#[macro_use") and ($lines | get --optional ($i + 1) | default "" | str starts-with "extern crate ") {
            $i += 1
            $at = $i + 1
        } else if $l != "" and not ($l | str starts-with "//") { break }
        $i += 1
    }
    $at
}

def add-line [root: path] {
    let lines = (open --raw $root | decode utf-8 | lines)
    let at = (insert-at $lines)
    let before = ($lines | take $at)
    let after = ($lines | skip $at | skip while {|l| ($l | str trim) == "" })
    [...$before (if ($before | is-empty) { null } else { "" }) $LINE "" ...$after] | compact | str join "\n" | $"($in)\n"
}

def add-dependency [manifest: path] {
    let text = (open --raw $manifest | decode utf-8 | str trim --right)
    if ($text | str contains $SECTION) { $text | str replace $SECTION $"($SECTION)\n($DEPENDENCY)" } else { $"($text)\n\n($SECTION)\n($DEPENDENCY)" } | $"($in)\n"
}

# In one step, so that nobody reads half a file.
def replace [file: path, text: string] {
    let new = $"($file).($nu.pid)"
    $text | save --raw $new
    ^chmod $"--reference=($file)" $new
    mv --force $new $file
}

def main [workspace: path, --write, ...packages: string] {
    let meta = (^cargo metadata --offline --no-deps --format-version 1 --manifest-path $"($workspace)/Cargo.toml" | from json)
    let missing = ($meta.packages
        | where {|p| ($packages | is-empty) or $p.name in $packages }
        | where {|p| $p.dependencies.name | any {|d| $d == "sd-basic" } }
        | where {|p| not ($p.name | str starts-with "cryptsetup-token-") }
        | each {|p|
            let roots = ($p.targets | where {|t| "bin" in $t.kind } | get src_path)
            if ($roots | is-empty) { return null }
            let dependency = (not ($p.dependencies | any {|d| $d.name == "systemd-shared" }))
            let lines = ($roots | where {|r| $LINE not-in (open --raw $r | decode utf-8 | lines) })
            if $dependency or ($lines | is-not-empty) { {name: $p.name, manifest: (if $dependency { $p.manifest_path }), roots: $lines} }
        } | compact)
    for m in $missing {
        if $write {
            if $m.manifest != null { replace $m.manifest (add-dependency $m.manifest) }
            for r in $m.roots { replace $r (add-line $r) }
            print $"linked: ($m.name)"
        } else {
            print --stderr $"($m.name): not linked to libsystemd-shared, run link-shared.nu --write"
        }
    }
    # A library crate that is not in there would end up in each program again.
    let shared = ($meta.packages | where name == "systemd-shared" | get --optional 0.dependencies.name | default [])
    let left_out = ($meta.packages
        | where {|p| $p.name starts-with "sd-" and ($p.targets | any {|t| "lib" in $t.kind }) and $p.name not-in $shared }
        | where {|p| ($packages | is-empty) or $p.name in $packages })
    for p in $left_out { print --stderr $"($p.name): not in libsystemd-shared, add it to crates/systemd-shared" }
    if ($left_out | is-not-empty) or ((not $write) and ($missing | is-not-empty)) { exit 7 }
}
