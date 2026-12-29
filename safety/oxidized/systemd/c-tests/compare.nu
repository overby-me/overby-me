#!/usr/bin/env nu
# compare.nu --reference DIR --ours DIR [NAMES]: runs each program here, compiled against upstream's headers, once with upstream's
# libraries and once with ours, and compares what it prints. DIR has libsystemd.so.0 and libudev.so.1.
#
# Some programs do more if a variable is set. $HWDB_BIN is a database for the functions of sd-hwdb.h. $JOURNAL_DATA is a directory that
# journal-data.nu has filled, for the functions that read a journal. $DBUS_DAEMON is the program for bus-daemon.c. $ALL_DEVICES lets the
# programs about devices ask about all of them and cause events: only in a virtual machine, as root.
#
# A program that knows $PEER_LIBRARIES has a server in a process of its own. It runs with each library on both ends, and all four have to
# print the same, which includes the bytes that went over the wire.
#
# Upstream's have to be built with the same prefix as ours: sd_path_lookup() returns it.
const HERE = (path self | path dirname)

# What a program printed, without its PID in names. Some of it is no UTF-8 on purpose, so each byte becomes a character.
def normalize []: any -> string {
    into binary | decode "iso-8859-1" | str replace --all --regex 'oxidized-(\w+)-\d+' 'oxidized-$1-N'
}

def main [
    --reference (-r): path # upstream's libraries
    --ours (-o): path
    --headers: path # a directory with systemd/*.h and libudev.h
    ...names: string # all if none is given
] {
    let work = (mktemp --directory --tmpdir)
    let names = (if ($names | is-empty) { glob $"($HERE)/*.c" | path parse | get stem | sort } else { $names })
    let failed = ($names | where {|name|
        (^($env.CC? | default "cc") -std=gnu17 -O1 -Wno-deprecated-declarations -I $headers
            -o $"($work)/($name)" $"($HERE)/($name).c" $"-L($reference)" -Wl,--as-needed -lsystemd -ludev)
        let results = ([$reference $ours] | each {|libraries|
            # Always the same path, since LD_LIBRARY_PATH is one of the results.
            ^ln -sfn ($libraries | path expand) $"($work)/lib"
            with-env {LD_LIBRARY_PATH: $"($work)/lib", REFERENCE: ($reference | path expand)} { ^timeout 300 $"($work)/($name)" | complete }
        })
        let lines = ($results | each {|r| $r.stdout | normalize | lines })
        let different = ($lines.0 | zip $lines.1 | where {|l| $l.0 != $l.1 })
        for l in ($different | first 20) { print --stderr $"  C:    ($l.0)\n  ours: ($l.1)" }
        let peers = (if (open --raw $"($HERE)/($name).c" | str contains "PEER_LIBRARIES") {
            [[$reference $reference] [$reference $ours] [$ours $reference] [$ours $ours]] | each {|ends|
                with-env {LD_LIBRARY_PATH: ($ends.0 | path expand), PEER_LIBRARIES: ($ends.1 | path expand)} { ^timeout 120 $"($work)/($name)" | complete }
            }
        } else { [] })
        let peers_agree = ($peers | all {|r| $r.exit_code == 0 and $r.stdout == $peers.0.stdout })
        if ($peers | is-not-empty) {
            print $"($name): with both libraries on either end ($peers.0.stdout | lines | length) lines, (if $peers_agree { 'all four the same' } else { 'different' })"
        }
        let same = $peers_agree and ($different | is-empty) and ($lines.0 | length) == ($lines.1 | length) and $results.0.exit_code == 0 and $results.1.exit_code == 0
        print ($"($name): ($lines.0 | length) lines with C, exit status ($results.0.exit_code); "
            + $"($lines.1 | length) with ours, exit status ($results.1.exit_code); ($different | length) different")
        not $same
    })
    ^rm --recursive $work
    if ($failed | is-not-empty) { exit 1 }
}
