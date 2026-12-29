#!/usr/bin/env nu
# check-dlopen-notes.nu DIR [ANALYZE]: whether sd_basic::dlopen_notes!() of each program says the truth. DIR has the programs as an
# ordinary build leaves them, with optimization: each has a copy of the code that it may need, and with it the notes of the functions
# that load a library. What a program names beyond that it never loads: exits with 1. The other way round it only gives hints, since the
# linker keeps functions that are never called. With `lto = "fat"` in the profile there are none of those.
#
# ANALYZE is a systemd-analyze, by default the one in DIR.
#
# If DIR was built with $SYSTEMD_OPTION_CRYPTO, that has to be set here too, since --version does not tell.

def main [dir: path, analyze?: path] {
    let analyze = ($analyze | default $"($dir)/systemd-analyze")
    # Options of the build, without which nobody writes a note about them: see sd_basic::config.
    let version = (^$"($dir)/systemd-analyze" --version)
    let left_out = ([[feature soname]; ["SELINUX" "libselinux.so.1"] ["APPARMOR" "libapparmor.so.1"]]
        | where {|o| $version !~ $"\\+($o.feature)" } | get soname
        | append (if $env.SYSTEMD_OPTION_CRYPTSETUP? == "rust" { ["libcryptsetup.so.12"] } else { [] })
        | append (if $env.SYSTEMD_OPTION_CRYPTO? == "rust" { ["libcrypto.so.4" "libssl.so.4" "libfido2.so.1"] } else { [] }))
    let here = ($env.CURRENT_FILE | path dirname | path dirname)
    let programs = (^cargo metadata --offline --no-deps --format-version 1 --manifest-path $"($here)/Cargo.toml" | from json
        | get packages.targets | flatten | where {|t| "bin" in $t.kind or "cdylib" in $t.kind }
        # These have a copy of the code, whose own notes are enough.
        | each {|t| {name: $t.name, alone: ("cdylib" in $t.kind or $t.name starts-with "cryptsetup-token-"), root: $t.src_path, file: ([$"($dir)/($t.name)" $"($dir)/lib($t.name).so"] | where {|f| $f | path exists } | get 0?)} }
        | where file != null)
    let findings = ($programs | par-each --keep-order {|p|
        let declared = (open --raw $p.root | decode utf-8 | parse --regex '(?s)dlopen_notes!\s*\{(?<n>.*?)\n?\}' | get n
            | each {|n| $n | parse --regex '(?<priority>\w+):\s*(?<l>[^;]*);' | each {|g| $g.l | parse --regex '"(?<soname>[^"]*)"' | insert priority $g.priority } } | flatten | flatten
            | where {|d| $d.soname not-in $left_out })
        let notes = (^$analyze dlopen-metadata --json=short $p.file | complete)
        let notes = (if $notes.exit_code != 0 { [] } else { $notes.stdout | from json | each {|n| {soname: $n.soname.0, priority: $n.priority} } })
        # Each function has one note, and says `suggested`.
        let loaded = ($notes | group-by soname --to-table | where {|g|
            let declared = ($declared | where soname == $g.soname and priority == "suggested" | length)
            ($g.items | where priority == "suggested" | length) > $declared
        } | get soname)
        ($declared | where soname not-in $loaded | each {|d| {wrong: true, text: $"($p.name): never loads ($d.soname)"} }) ++ ($loaded | where {|l| not $p.alone and $l not-in $declared.soname? } | each {|l| {wrong: false, text: $"($p.name): may load ($l), but does not say how much it needs it"} })
    } | flatten)
    for f in $findings { print $f.text }
    if ($findings | any {|f| $f.wrong }) { exit 1 }
}
