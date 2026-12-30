#!/usr/bin/env nu
# program-as-library.nu RUSTC ARGS...: cargo calls this in place of rustc for the crates of the workspace. If $SYSTEMD_PROGRAMS names a directory, a program
# becomes a library there with its `main()` in `__main()`, from which build-static.nu makes one program. cargo gets an empty file where it looks for
# the program.
use build-static.nu ALONE

# Not a library for the dynamic linker, but one for ours.
def nss-module [rustc: string, args: list<string>] {
    let dir = ($args | get (($args | enumerate | where item == "--out-dir" | get 0.index) + 1))
    let i = ($args | enumerate | where item == "cdylib" | get --optional 0.index)
    ^$rustc ...(if $i == null { $args } else { $args | drop nth ($i - 1) $i })
    if $i != null { "" | save --force $"($dir)/libnss_systemd.so" }
    # cargo leaves the hash out of the names of libraries like this one.
    if $env.SYSTEMD_PROGRAMS? != null { cp $"($dir)/libnss_systemd.rlib" $"($env.SYSTEMD_PROGRAMS)/" }
}

def main --wrapped [rustc: string, ...args: string] {
    let value = {|flag: string| let i = ($args | enumerate | where item == $flag | get --optional 0.index); if $i != null { $args | get ($i + 1) } }
    let name = $env.CARGO_BIN_NAME?
    let root = ($args | where {|a| $a ends-with ".rs" } | get --optional 0)
    if (do $value "--crate-name") == "nss_systemd" { return (nss-module $rustc $args) }
    if $env.SYSTEMD_PROGRAMS? == null or $name == null or (do $value "--crate-type") != "bin" or $name in $ALONE or not (open --raw $root | str contains "link_shared_library!") {
        exec $rustc ...$args
    }
    let crate = (do $value "--crate-name")
    let dir = (do $value "--out-dir")
    let hash = ($args | where {|a| $a starts-with "extra-filename=" } | first | str replace "extra-filename=" "")
    let i = ($args | enumerate | where item == "--crate-type" | get 0.index)
    ^$rustc ...($args | update ($i + 1) "rlib")
    let file = $"($env.SYSTEMD_PROGRAMS)/lib($crate)($hash).rlib"
    mv --force $"($dir)/lib($crate)($hash).rlib" $file
    "" | save --force $"($dir)/($crate)($hash)"
    let native = ($args | where {|a| $a starts-with "native=" })
    {name: $name, file: $file, dir: $dir, native: $native} | save --force $"($env.SYSTEMD_PROGRAMS)/($name).nuon"
}
