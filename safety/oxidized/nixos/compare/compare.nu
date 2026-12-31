#!/usr/bin/env nu
# Everyday command lines of grep, sed, awk, gzip, xz and tar, with the originals and with ours: is it the same output, exit status
# and directory?
#
#   nu compare.nu "DIRECTORIES OF THE ORIGINALS, WITH A COLON BETWEEN" "THOSE OF OURS"
#   nu compare.nu ORIGINALS OURS --only tar
#
# Messages on standard error are not compared: ours have other words.

const FILES = {
    "in": "abc\naab x\nn=42 a\n\nb.b a.b\nbb\ttab\nABC\n"
    "in2": "xyz\nabc 7\n"
    "pats": "x\nn=\n"
    "nonl": "a\nb"
    "col": "a:b:c\nd:e:f\n"
    "para": "a b\nc\n\nd\n"
    "list": "in\ndir/a.txt\n"
    "script": "s/a/X/\n2d\n"
    "prog.awk": "BEGIN { FS=\" \" }\n{ n += NF }\nEND { print n }\n"
    "dir/a.txt": "a\n"
    "dir/b.c": "b\n"
    "dir/sub/c.txt": "ca\n"
}

def in-new-directory [path: string, command: string] {
    let directory = (^mktemp -d | str trim)
    mkdir ($directory | path join "dir/sub")
    for file in ($FILES | transpose name content) { $file.content | save ($directory | path join $file.name) }
    0x[61 00 62 00 63 61 00] | save --raw ($directory | path join "nul")
    0x[61 00 01 ff 62 0a 61 0a] | save --raw ($directory | path join "bin")
    ^find $directory -exec touch -d "@1000000000" "{}" +
    let run = (with-env {PATH: ($path | split row ":" | append $env.PATH), LC_ALL: "C.UTF-8", TZ: "UTC", HOME: $directory, FOO: "bar"} {
        do { cd $directory; ^bash -c $"ulimit -c 0 -v 4000000; exec timeout 20 bash -c \"$1\" < /dev/null" - $command | complete }
    })
    # Not the size of what is compressed: ours compresses in another way.
    let left = (^find $directory -printf "%P %y %s\n" | lines | sort | str replace --regex '(\.(gz|tgz|z|x|xz|txz|lzma|zst|tar\.xz) f) .*' '$1')
    ^find $directory -delete
    {output: $run.stdout, status: $run.exit_code, left: $left}
}

# replacement.nix gives ours the names of the originals, also in the Nix store. Compared with itself anything is the same.
def check-originals [path: string] {
    for name in [grep sed awk tar gzip xz] {
        let version = (with-env {PATH: ($path | split row ":")} { ^$name --version | complete }).stdout
        if ($version =~ "oxidized") or ($version | is-empty) { error make {msg: $"($name) in ($path) is not the original"} }
    }
}

def main [originals: string, ours: string, --cases: path, --only: string] {
    check-originals $originals
    let cases = (open --raw ($cases | default ($env.FILE_PWD | path join "cases.txt")) | lines
        | where {|line| $line != "" and not ($line starts-with "#") and ($only == null or ($line starts-with $only)) })
    let different = ($cases | par-each --keep-order --threads 4 {|case|
        let original = (in-new-directory $originals $case)
        let mine = (in-new-directory $ours $case)
        if $original != $mine { $"DIFFERENT ($case)\n    original ($original | to nuon | str substring 0..300)\n    ours     ($mine | to nuon | str substring 0..300)" }
    } | compact)
    for line in $different { print $line }
    print $"($cases | length) command lines: ($different | length) different"
    if ($different | is-not-empty) { exit 1 }
}
