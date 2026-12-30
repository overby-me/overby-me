#!/usr/bin/env nu
# build-efi.nu --sysroot DIR --out DIR [ARGS]: the boot loader and the stubs, crates/boot-efi. DIR is what ../package/uefi-sysroot.nix makes,
# or `rustc --print sysroot` if the compiler has the target. $LLD_LINK is the linker. ARGS go to cargo.
#
# The options of upstream's build are variables, see crates/boot/src/config.rs: $SYSTEMD_OPTION_SBAT_DISTRO, $SYSTEMD_OPTION_EFI_COLOR_NORMAL ...
const ROOT = (path self | path dirname | path dirname)
# ukify adds sections, whose headers go between those that are there and the first section. There are images with more than a hundred.
const PROGRAMS = [
    [program       file                 headers];
    [systemd-boot  systemd-bootx64.efi  1024]
    [linux-stub    linuxx64.efi.stub    8192]
    [addon-stub    addonx64.efi.stub    1024]
]
# Where the linker puts the first section, in memory and in the file
const FIRST_SECTION = 8192

# -Dsbat-distro=auto, upstream's default: what this system says about itself. Options that are set stay.
def sbat-options []: nothing -> record {
    let given = {|name| $env | get --optional $"SYSTEMD_OPTION_($name)" | default "auto" }
    if (do $given SBAT_DISTRO) == "" { return {SYSTEMD_OPTION_SBAT_DISTRO: ""} }
    let files = [/etc/os-release /usr/lib/os-release] | where { path exists }
    let os_release = if ($files | is-empty) { [] } else { open --raw $files.0 | lines | parse "{key}={value}" }
    let options = [[option key]; [SBAT_DISTRO ID] [SBAT_DISTRO_SUMMARY NAME] [SBAT_DISTRO_URL BUG_REPORT_URL]] | each {|o|
        let value = do $given $o.option
        let found = $os_release | where key == $o.key | get value | append "" | first | str trim --char '"'
        {name: $"SYSTEMD_OPTION_($o.option)", value: (if $value in ["" auto] { $found } else { $value })}
    }
    if ($options | any { $in.value == "" }) {
        print --stderr "Neither the options nor os-release have all it takes for .sbat, so there is none. shim will not load these programs."
        return {SYSTEMD_OPTION_SBAT_DISTRO: ""}
    }
    $options | transpose --header-row --as-record
}

# Moves the sections together in the file, and leaves `size` bytes for the headers. In memory everything stays where it is.
#
# The linker only makes such room by a large alignment, and in the headers that must not stay: EDK2 frees the wrong memory if an image fails to
# load that wants more than a page, so a damaged addon would take the computer down instead of being ignored.
def pack [size: int]: binary -> binary {
    const PAGE = 4096
    const SECTOR = 512
    const HEADER = 40
    let image = $in
    let number = {|at, size| $image | bytes at $at..<($at + $size) | into int --endian little }
    let le = {|n| $n | into binary | bytes at 0..<4 }
    let pe = (do $number 60 4)
    let table = $pe + 24 + (do $number ($pe + 20) 2)
    let n = (do $number ($pe + 6) 2)
    if $table + $HEADER * $n > $size { error make {msg: $"($n) sections do not fit into ($size) bytes of headers"} }
    let sections = (0..<$n | reduce --fold {headers: [], data: [], next: $size} {|i, all|
        let at = $table + $HEADER * $i
        let length = ([(do $number ($at + 8) 4) (do $number ($at + 16) 4)] | math min)
        let length = ($length + $SECTOR - 1) // $SECTOR * $SECTOR
        let from = (do $number ($at + 20) 4)
        {
            # Name, size and place in memory, then size and place in the file, then the rest
            headers: [...$all.headers ($image | bytes at $at..<($at + 16)) (do $le $length) (do $le $all.next) ($image | bytes at ($at + 24)..<($at + $HEADER))]
            data: [...$all.data (if $length == 0 { 0x[] } else { $image | bytes at $from..<($from + $length) })]
            next: ($all.next + $length)
        }
    })
    (bytes build
        ($image | bytes at 0..<($pe + 56)) (do $le $PAGE) (do $le $SECTOR) ($image | bytes at ($pe + 64)..<($pe + 84)) (do $le $size)
        ($image | bytes at ($pe + 88)..<$table) ...$sections.headers ($image | bytes at ($table + $HEADER * $n)..<$size) ...$sections.data)
}

def --wrapped main [--sysroot: path, --out (-o): path, ...args: string] {
    let target = ($env.CARGO_TARGET_DIR? | default $"($ROOT)/target")
    let version = open --raw $"($ROOT)/crates/boot/src/config.rs" | parse --regex 'GIT_VERSION: &str = "([0-9.]+)' | get 0.capture0
    let flags = [
        $"--sysroot=($sysroot)"
        # Messages have the names of source files in them.
        $"--remap-path-prefix=($ROOT)/crates/="
        -C linker-flavor=lld-link
        -C link-arg=/entry:efi_main
        # Not the last word, see `pack`.
        -C $"link-arg=/align:($FIRST_SECTION)"
        -C $"link-arg=/filealign:($FIRST_SECTION)"
        # Only so that the linker does not warn of the alignment.
        -C link-arg=/driver
        # As in upstream's files. The stub only passes an initrd to a kernel with an image version of 1 or later.
        -C $"link-arg=/version:($version)"
        -C link-arg=/osversion:0.0
        -C "link-arg=/subsystem:efi_application,1.1"
        -C link-arg=/tsaware:no
        -C link-arg=/merge:.eh_frame=.rdata
        # It would be a name for symbols that nobody has, with an offset in the file that `pack` changes.
        -C link-arg=/debug:none
    ]
    with-env (sbat-options | merge {
        CARGO_TARGET_X86_64_UNKNOWN_UEFI_LINKER: ($env.LLD_LINK? | default "lld-link")
        CARGO_TARGET_X86_64_UNKNOWN_UEFI_RUSTFLAGS: ($flags | str join " ")
    }) {
        ^cargo build --manifest-path $"($ROOT)/crates/boot-efi/Cargo.toml" --target x86_64-unknown-uefi --release ...$args
    }
    mkdir $out
    for p in $PROGRAMS {
        open --raw $"($target)/x86_64-unknown-uefi/release/($p.program).efi" | into binary | pack $p.headers
        | save --raw --force $"($out)/($p.file)"
    }
    ls $out | select name size | print
}
