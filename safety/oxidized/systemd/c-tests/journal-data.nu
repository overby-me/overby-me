#!/usr/bin/env nu
# journal-data.nu --upstream USR DIR: makes the journal files that journal-read.c reads, with upstream's programs in USR (what is /usr
# where it is installed). They have random IDs, so both libraries have to read the same ones. Then: with-env {JOURNAL_DATA: DIR} { compare.nu ... }

const BOOTS = ["0123456789abcdef0123456789abcdef" "fedcba9876543210fedcba9876543210"]

def field [name: string, value: any]: nothing -> binary {
    let value = ($value | into binary)
    # What has a newline or no printable text needs its length.
    if ($value | decode "iso-8859-1") =~ '[^ -~]' {
        [($"($name)\n" | into binary) ($value | bytes length | into binary) $value ("\n" | into binary)] | bytes collect
    } else {
        [($"($name)=" | into binary) $value ("\n" | into binary)] | bytes collect
    }
}

# Number I of N entries of a file that begins at START seconds.
def entry [name: string, i: int, start: int, n: int]: nothing -> binary {
    let time = (1_700_000_000 + $start + $i * 2) * 1_000_000
    let boot = (if $i < $n / 2 { 0 } else { 1 })
    [
        (field "__REALTIME_TIMESTAMP" ($time | into string))
        (field "__MONOTONIC_TIMESTAMP" (($start + $i * 2) * 1_000_000 | into string))
        (field "_BOOT_ID" ($BOOTS | get $boot))
        (field "MESSAGE" $"($name) says ($i)")
        (field "PRIORITY" ($i mod 8 | into string))
        (field "_PID" ($i // 10 + 1 | into string))
        (field "FILE" $name)
        (field "SAME" "value")
        (if $i mod 3 == 0 { field "TWICE" "one" } else { 0x[] })
        (if $i mod 3 == 0 { field "TWICE" $"($i)" } else { 0x[] })
        (if $i mod 5 == 0 { field "BINARY" 0x[00 01 ff 0a 00] } else { 0x[] })
        # Large enough to be compressed, and to be cut off by the threshold.
        (if $i mod 7 == 0 { field "LARGE" (1..($i * 40 + 100) | each {|k| $"($name) ($i) ($k mod 10) " } | str join) } else { 0x[] })
        (if $i mod 7 == 0 { field "LARGER" (1..9000 | each { "larger than the threshold " } | str join) } else { 0x[] })
        (if $i mod 11 == 0 { field "MESSAGE_ID" "39f53479d3a045ac8e11786248231fbf" } else { 0x[] })
        (if $i mod 11 == 0 { field "UNIT" (if $i == 0 { 0x[ff 2e 73] } else { "a.service" }) } else { 0x[] })
        (if $i mod 13 == 0 { field "MESSAGE_ID" "nonsense" } else { 0x[] })
        ("\n" | into binary)
    ] | bytes collect
}

def main [--upstream (-u): path, dir: path] {
    let dir = ($dir | path expand)
    mkdir $"($dir)/files" $"($dir)/root/var/log/journal/($BOOTS.0)" $"($dir)/root/var/log/journal/($BOOTS.0).space" $"($dir)/root/usr/lib/systemd"
    let files = [
        [name compress compact keyed start n];
        ["system" "zstd" "1" "1" 0 60]
        ["user-1000" "lz4" "1" "1" 31 40]
        ["system@old" "xz" "0" "0" 20 50]
    ]
    for f in $files {
        let export = $"($dir)/($f.name).export"
        0..<$f.n | each {|i| entry $f.name $i $f.start $f.n } | bytes collect | save --force --raw $export
        let file = $"($dir)/files/($f.name).journal"
        ^rm --force $file
        with-env {SYSTEMD_JOURNAL_COMPRESS: $f.compress, SYSTEMD_JOURNAL_COMPACT: $f.compact, SYSTEMD_JOURNAL_KEYED_HASH: $f.keyed} {
            ^$"($upstream)/lib/systemd/systemd-journal-remote" $"--output=($file)" $export
        }
    }
    let files = $"($dir)/files"
    ^cp $"($files)/system.journal" $"($files)/system@old.journal" $"($dir)/root/var/log/journal/($BOOTS.0)/"
    ^cp $"($files)/user-1000.journal" $"($dir)/root/var/log/journal/($BOOTS.0).space/system.journal"
    # Damaged in different ways.
    mkdir $"($dir)/bad"
    let good = (open --raw $"($files)/system.journal")
    $good | bytes at 0..1000000 | save --force --raw $"($dir)/bad/cut-off.journal"
    0x[] | save --force --raw $"($dir)/bad/empty.journal"
    "text\n" | save --force --raw $"($dir)/bad/text.journal"
    [($good | bytes at 0..<300000) (0..<20000 | each { 0x[a5] } | bytes collect) ($good | bytes at 320000..)] | bytes collect | save --force --raw $"($dir)/bad/overwritten.journal"

    ^cp --recursive --dereference $"($upstream)/lib/systemd/catalog" $"($dir)/root/usr/lib/systemd/"
    ^$"($upstream)/bin/journalctl" $"--root=($dir)/root" --update-catalog
}
