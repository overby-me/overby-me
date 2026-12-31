#!/usr/bin/env nu
# Packs a tree of files with GNU tar and with ours, unpacks both archives with both, with different options and umasks, and compares
# names, kinds, modes, owners, times, links and sizes. Then the same for archives that want to write elsewhere.
#
#   nu compare.nu GNU_TAR OUR_TAR
#
# As root there are owners and devices as well. utilities-test.nix in ../nixos does that in a virtual machine.

const OPTIONS = [[] [-p] [--no-same-permissions] [-m] [--no-same-owner] [--numeric-owner] [-k] [--skip-old-files] [-h] [--strip-components=1]]

# A build of Nix may not set the setuid and setgid bits. The virtual machine has files with them.
def set-mode [mode: string, path: path] {
    if (^chmod $mode $path | complete).exit_code != 0 { ^chmod ($mode | str substring (-3)..) $path }
}

def make-tree [tree: path] {
    let long = ("n" | fill -c "n" -w 120)
    mkdir ($tree | path join "d/deep")
    for file in [[name content mode]; ["a" "a" "644"] ["suid" "suid" "4755"] ["ro" "ro" "444"] ["open" "open" "666"] [$long "long" "600"]] {
        let path = ($tree | path join $file.name)
        $file.content | save $path
        set-mode $file.mode $path
    }
    for link in [["a" "link"] ["../a" "d/up"] ["/etc/passwd" "d/abs"] ["nowhere" "d/broken"] [$long "to-long"]] { ^ln -s $link.0 ($tree | path join $link.1) }
    ^ln ($tree | path join "a") ($tree | path join "d/hard")
    ^ln -P ($tree | path join "d/up") ($tree | path join "d/up-too")
    ^mkfifo ($tree | path join "fifo")
    set-mode "2775" ($tree | path join "d")
    if (is-admin) {
        ^mknod ($tree | path join "null") c 1 3
        ^mknod ($tree | path join "loop") b 7 0
        ^chown 1:2 ($tree | path join "fifo")
        ^chown -h 3:4 ($tree | path join "link")
        ^chown 5:6 ($tree | path join "d")
    }
    ^find $tree -exec touch -h -d "2001-02-03 04:05:06" "{}" +
}

# What is new gets the time "now", since it differs from run to run.
def describe [tree: path] {
    let now = (date now)
    ^find $tree -mindepth 1 -printf "%P\t%y %m %U:%G %n %s %l\t%T@\n" | lines | each {|line|
        let part = ($line | split row "\t")
        let age = ($now - ($part.2 | split row "." | first | into int | $in * 1_000_000_000 | into datetime))
        $"($part.0) ($part.1) (if $age < 1hr { 'now' } else { $part.2 })"
    } | sort
}

def unpack [tar: path, archive: path, options: list<string>, umask: string, times: int] {
    let into = (^mktemp -d | str trim)
    let runs = (1..$times | each { ^bash -c $"umask ($umask); exec \"$@\"" - $tar -C $into ...$options -xf $archive | complete })
    let result = {status: ($runs | last | get exit_code), tree: (describe $into)}
    ^find $into -delete
    $result
}

def main [gnu: path, ours: path] {
    if (^$gnu --version | str contains "oxidized") { error make {msg: $"($gnu) is ours, not the original"} }
    let directory = (^mktemp -d | str trim)
    let tree = ($directory | path join "tree")
    make-tree $tree
    let names = (ls --short-names $tree | get name | sort)
    let archives = ({gnu: $gnu, ours: $ours} | transpose who tar | each {|by|
        let archive = ($directory | path join $"($by.who).tar")
        ^$by.tar -C $tree -cf $archive ...$names
        $archive
    })
    mut different = []
    if (open --raw $archives.0) != (open --raw $archives.1) { $different ++= ["the archives"] }
    for list in [[-tvf] [--numeric-owner -tvf] [--full-time -tvf]] {
        let theirs = (^$gnu ...$list $archives.0 | lines)
        let mine = (^$ours ...$list $archives.0 | lines)
        if $theirs != $mine {
            $different ++= [$"the list of an archive with ($list | str join ' ')"]
            for line in ($theirs | where {|line| $line not-in $mine }) { print $"    GNU  ($line)" }
            for line in ($mine | where {|line| $line not-in $theirs }) { print $"    ours ($line)" }
        }
    }
    for options in $OPTIONS { for umask in ["022" "077" "002"] { for times in [1 2] {
        let what = $"unpacked ($times) times with ($options | str join ' ') and umask ($umask)"
        let theirs = (unpack $gnu $archives.0 $options $umask $times)
        let mine = (unpack $ours $archives.0 $options $umask $times)
        if $theirs != $mine {
            $different ++= [$what]
            print $"DIFFERENT ($what): exit ($theirs.status) and ($mine.status)"
            print ($theirs.tree | where {|line| $line not-in $mine.tree } | each {|line| $"    GNU  ($line)" } | str join "\n")
            print ($mine.tree | where {|line| $line not-in $theirs.tree } | each {|line| $"    ours ($line)" } | str join "\n")
        }
    } } }

    # Out of the directory: through a link, by an absolute name, and by `..`.
    let outside = ($directory | path join "outside")
    mkdir $outside ($directory | path join "link") ($directory | path join "file/x") ($directory | path join "up/a/b")
    ^ln -s $outside ($directory | path join "link/x")
    "gotcha" | save ($directory | path join "file/x/file")
    "gotcha" | save ($directory | path join "up/file")
    let link = ($directory | path join "link.tar")
    ^$gnu -C ($directory | path join "link") -cf $link x
    ^$gnu -C ($directory | path join "file") -rf $link x/file
    let absolute = ($directory | path join "absolute.tar")
    ^$gnu -P -cf $absolute --transform $"s,^.*/up/file,($outside)/file," ($directory | path join "up/file")
    let up = ($directory | path join "up.tar")
    ^$gnu -P -C ($directory | path join "up/a/b") -cf $up --transform $"s,^.*,../outside/file," ../../file
    for archive in [$link $absolute $up] {
        let into = ($directory | path join $"into-($archive | path parse | get stem)")
        mkdir $into
        let run = (^$ours -C $into -xf $archive | complete)
        if (ls $outside | is-not-empty) {
            $different ++= [$"($archive | path basename) wrote outside of the directory"]
            ^find $outside -mindepth 1 -delete
        }
    }
    ^find $directory -delete
    for what in $different { print $"DIFFERENT: ($what)" }
    print $"(($OPTIONS | length) * 6) ways to unpack, 3 archives that lead elsewhere: ($different | length) different"
    if ($different | is-not-empty) { exit 1 }
}
