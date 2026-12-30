#!/usr/bin/env nu
# install-static.nu PROGRAMS TREE: puts what tools/build-static.nu has left in PROGRAMS into TREE, in which install.nu has put programs of ours that
# need the C library. They take the place of all but those in ./c-library.nuon, which stay.

const HERE = path self .

def main [programs: path, tree: path] {
    let tree = ($tree | path expand)
    let dir = $"($tree)/lib/systemd"
    let stay = (open $"($HERE)/c-library.nuon" | default false also)
    let names = (open $"($programs)/names.nuon")
    let installed = (open installed.txt | lines)
    for s in $stay {
        let file = ($installed | where {|f| ($f | path basename) == $s.name } | get --optional 0)
        if $file == null { print --stderr $"package/c-library.nuon: ($s.name) is not installed"; exit 1 }
        if $s.also { ^cp --preserve=mode $file $"($file)-c" }
    }
    for p in [systemd systemd-executor systemd-programs] { ^install -m 755 $"($programs)/($p)" $"($dir)/($p)" }
    let stay = ($stay | where not also | get name)
    let replaced = ($installed | where {|f| ($f | path basename) in $names and ($f | path basename) not-in $stay and ($f | path type) == file })
    for f in $replaced {
        let up = ($f | path relative-to $tree | path dirname | path split | each { ".." })
        rm $f
        # By what it was called or executed the program knows what to do.
        ^ln -s (if ($f | path dirname) == $dir { "systemd-programs" } else { [...$up lib systemd systemd-programs] | path join }) $f
    }
    print $"($replaced | length) programs without a C library in systemd-programs, and two of their own. ($stay | length) stay with it."
}
