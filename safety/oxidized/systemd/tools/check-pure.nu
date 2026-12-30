#!/usr/bin/env nu
# check-pure.nu PACKAGE [--analyze PROGRAM]: what in an installation of ours is not Rust. PACKAGE is the prefix, with bin/ and lib/. Exits with 1 as
# long as there is something, so it says how far it is to a systemd that is Rust alone.
#
# It looks at what is installed: libraries that are linked, those that a program says it loads (.note.dlopen), object files of a C compiler that are linked in,
# scripts, and crates that compile C or assembly, and interfaces to modules that others write in C, by a name that whoever loads one has to know. It does not see what a library of others
# loads by itself.
#
# If PACKAGE was built with $SYSTEMD_OPTION_CRYPTO or $SYSTEMD_OPTION_CRYPTSETUP, these have to be set here too: they decide which crates are
# compiled.
#
# It also exits with 1 if a library that programs of others load has code of crates/sd-luks, which is under the GPL.
const ROOT = (path self | path dirname | path dirname)
# Ours, and what belongs to the dynamic linker of the C library.
const OWN = '^(libsystemd-shared-|libsystemd\.so|libudev\.so)'
# For programs of others, which may be under any license.
const FOR_OTHERS = '(^|/)(libsystemd\.so|libudev\.so|libnss_[a-z]+\.so|pam_[a-z_]+\.so)'
# The path of its sources is in the messages for a panic.
const GPL = "crates/sd-luks/src/"
const C_LIBRARY = '^(libc|libm|libgcc_s|ld-linux-.*)\.so'
const MODULES = [
    [name what];
    ["C_GetFunctionList" "PKCS#11, for security tokens"]
    ["Tss2_Tcti_Info" "TCTI, for TPMs"]
    ["pam_sm_open_session" "PAM"]
]
# With $SYSTEMD_OPTION_DRIVERS=process only this one loads drivers of others.
const DRIVER_HOST = "lib/systemd/systemd-driver-host"

def main [package: path, --analyze: path] {
    # find(1) does not follow a link, and nothing would look like nothing left.
    let package = ($package | path expand)
    let analyze = ($analyze | default $"($package)/bin/systemd-analyze")
    let files = (^find $package -type f | lines | where {|f| $f !~ '/lib/systemd/tests/' }
        | par-each {|f|
            let head = (open --raw $f | into binary | bytes at 0..<20)
            {file: ($f | path relative-to $package), path: $f, kind: (
                if ($head | bytes starts-with 0x[7f454c46]) { "elf" } else if ($head | bytes starts-with 0x[2321]) { "script" } else { "data" })}
        } | where kind != "data" | sort-by file)

    let elf = ($files | where kind == "elf" | par-each --keep-order {|f|
        let needed = (^readelf --dynamic --wide $f.path | lines | parse --regex '\(NEEDED\).*\[(?<l>[^\]]+)\]' | get l)
        let loaded = (^$analyze dlopen-metadata --json=short $f.path | complete)
        let loaded = (if $loaded.exit_code != 0 { [] } else { $loaded.stdout | from json | get soname | each { str join " or " } })
        # Whoever compiles something leaves a note. In a program that is linked as usual these are the start files at least: crt1.o, crtbeginS.o.
        let compilers = (^readelf --string-dump=.comment $f.path | complete | get stdout)
        let parts = (if $compilers =~ 'GCC: |clang version' { ["object files of a C compiler"] } else { [] })
        {file: $f.file, needed: ($needed | where {|l| $l !~ $OWN }), loaded: $loaded, parts: $parts}
    })
    let linked = ($elf | get needed | flatten | uniq --count | rename library programs)
    let loads = ($elf | each {|e| $e.loaded | uniq | each {|l| {library: $l, file: $e.file} } } | flatten | group-by library --to-table
        | each {|g| {library: $g.library, programs: ($g.items | length)} } | sort-by programs --reverse)
    let scripts = ($files | where kind == "script" | each {|f| {file: $f.file, lines: (open --raw $f.path | lines | length)} })
    let cfgs = (if $env.SYSTEMD_OPTION_CRYPTO? == "rust" { ["--cfg crypto_in_rust"] } else { [] })
        ++ (if $env.SYSTEMD_OPTION_CRYPTSETUP? == "rust" { ["--cfg cryptsetup_in_rust"] } else { [] })
    if ($cfgs | is-not-empty) { $env.RUSTFLAGS = ($cfgs | str join " ") }
    # The metadata have those of the other builds and of the tests, too.
    let compiled = (^cargo tree --offline --workspace --edges normal,build --prefix none --format "{p}" --manifest-path $"($ROOT)/Cargo.toml"
        | lines | split column " " name version | get name | uniq)
    let crates = (^cargo metadata --offline --format-version 1 --manifest-path $"($ROOT)/Cargo.toml" | from json | get packages
        | where {|p| $p.source != null and (($p.links? != null and $p.name =~ '-sys$') or ($p.dependencies | any {|d| $d.kind == "build" and $d.name in [cc cmake bindgen nasm-rs] })) } | get name
        | where {|n| $n in $compiled })

    # Our own modules for PAM have these names too, as symbols.
    let loaders = ($MODULES | insert files {|m|
        $files | where kind == "elf" and file !~ '/security/' | where {|f| (^grep --quiet --fixed-strings --text $m.name $f.path | complete).exit_code == 0 } | get file
    })
    let modules = ($loaders | update files {|m| $m.files | where $it != $DRIVER_HOST | str join " " } | where files != "" | select what files)
    let drivers = ($loaders | where {|m| $DRIVER_HOST in $m.files } | select what)

    let has_gpl = {|f| (^grep --quiet --fixed-strings --text $GPL $f.path | complete).exit_code == 0 }
    let elf_files = ($files | where kind == "elf")
    # If it cannot be found where it has to be, it would not be found anywhere.
    if $env.SYSTEMD_OPTION_CRYPTSETUP? == "rust" and not ($elf_files | any $has_gpl) {
        error make --unspanned {msg: $"no file in ($package) has code of sd-luks, though the option is set"}
    }
    let gpl = ($elf_files | where file =~ $FOR_OTHERS | where $has_gpl | select file)
    if ($gpl | is-not-empty) {
        print $"Under the GPL, though programs of others load them: ($gpl | length)" ($gpl | table --index false)
    }

    let left = [
        [what list];
        ["C libraries that are loaded at run time" ($loads | where library !~ $C_LIBRARY)]
        ["C libraries that are linked, apart from the C library" ($linked | where library !~ $C_LIBRARY)]
        ["Parts of the C library and of GCC" ($linked | where library =~ $C_LIBRARY | append ($elf | get parts | flatten | uniq --count | rename library programs))]
        ["Interfaces to modules of others in C" $modules]
        [$"Drivers of others, in a process of their own \(($DRIVER_HOST | path basename)\)" $drivers]
        ["Scripts" $scripts]
        ["Crates that compile C or assembly" ($crates | wrap crate)]
    ]
    for l in $left { print $"($l.what): ($l.list | length)"; if ($l.list | is-not-empty) { print ($l.list | table --index false) } }
    let n = ($left | get list | each { length } | math sum)
    print $"($elf | length) programs and libraries. ($n) things are not Rust."
    if $n > 0 or ($gpl | is-not-empty) { exit 1 }
}
