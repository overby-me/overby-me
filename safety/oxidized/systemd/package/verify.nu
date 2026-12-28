#!/usr/bin/env nu
# verify.nu UPSTREAM OURS [UPSTREAM OURS]...: fails if a file that comes from upstream is not what upstream's build has made of it. Takes
# each output of that build with the one that was made from it, and in the current directory what install.nu has written.
#
# Two differences are meant: a store path in a text leads to our output, and upstream's tests have another RUNPATH.

# Names and sizes, without those that hold the RUNPATH.
def sections [file: path] {
    ^readelf --section-headers --wide $file | lines
        | parse --regex '^ +\[ *\d+\] (?<name>\S+) +\S+ +[0-9a-f]+ [0-9a-f]+ (?<size>[0-9a-f]+) '
        | where name not-in [.dynstr .dynamic] | sort-by name size
}

# How a file is different from upstream's.
def compare-file [from: path, to: path, outputs: table<from: string, to: string>] {
    if not ($to | path exists) { return "missing" }
    if (^cmp --silent $from $to | complete).exit_code == 0 { return "same" }
    let theirs = (open --raw $from | into binary)
    if ($theirs | bytes starts-with 0x[7f454c46]) {
        if $to !~ '/lib/systemd/tests/' { return "changed" }
        let sections = (sections $from)
        return (if ($sections | is-not-empty) and $sections == (sections $to) { "other RUNPATH" } else { "other sections" })
    }
    let expected = ($outputs | reduce --fold $theirs {|o, text| $text | bytes replace --all ($o.from | into binary) ($o.to | into binary) })
    if $expected == (open --raw $to | into binary) { "other store paths" } else { "changed" }
}

def main [...outputs: path] {
    let outputs = ($outputs | chunks 2 | each {|o| {from: $o.0, to: $o.1} })
    let ours = (open installed.txt | lines)
    let moved = (open moved.nuon)
    let files = ($outputs | each {|o|
        ^find $o.from -type f -printf '%P\n' | lines | each {|f| {from: $"($o.from)/($f)", to: $"($o.to)/($f)"} }
    } | flatten | where to not-in $ours)
    let results = ($files | par-each {|f|
        let place = ($moved | where from == $f.to | get 0?)
        if $place == null {
            {file: $f.to, result: (compare-file $f.from $f.to $outputs)}
        } else if $place.to != null {
            {file: $place.to, result: (compare-file $f.from $place.to $outputs)}
        }
    })
    let wrong = ($results | where result in [missing changed "other sections"] | sort-by file)
    for w in $wrong { print --stderr $"($w.file): not as upstream's build has made it, ($w.result)" }
    print ($results | group-by result --to-table | each {|g| $"($g.items | length) ($g.result)" } | str join ", " | $"Files of upstream's: ($in)")
    if ($wrong | is-not-empty) or ($results | where result == same | is-empty) { exit 1 }
}
