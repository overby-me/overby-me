#!/usr/bin/env nu
# install-static.nu PROGRAMS TREE STAYS: puts what tools/build-static.nu has left in PROGRAMS into TREE, in which install.nu has put programs of ours that
# need the C library. They take the place of all but those in STAYS, which comes from ./stays.nu.
def main [programs: path, tree: path, stays: path] {
    let tree = ($tree | path expand)
    let dir = $"($tree)/lib/systemd"
    let stays = (open $stays)
    let installed = (open installed.txt | lines)
    for s in ($stays | where also) {
        let file = ($installed | where {|f| ($f | path basename) == $s.name } | get 0)
        ^cp --preserve=mode $file $"($file)-c"
    }
    let static = (open $"($programs)/static.nuon")
    for p in $static.alone { ^install -m 755 $"($programs)/($p)" $"($dir)/($p)" }
    ^install -m 755 $"($programs)/systemd-programs" $"($dir)/systemd-programs"
    let replaced = ($installed | where {|f| ($f | path basename) in $static.programs and ($f | path type) == file })
    for f in $replaced {
        let up = ($f | path relative-to $tree | path dirname | path split | each { ".." })
        rm $f
        # By what it was called or executed the program knows what to do.
        ^ln -s (if ($f | path dirname) == $dir { "systemd-programs" } else { [...$up lib systemd systemd-programs] | path join }) $f
    }
    print $"($replaced | length) programs without a C library in systemd-programs, ($static.alone | length) of their own. With it:"
    for s in $stays { print $"  ($s.name)(if $s.also { '-c' }): ($s.loads | str join ', ')" }
}
