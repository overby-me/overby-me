#!/usr/bin/env nu
# build-efi.nu --sysroot DIR --out DIR [ARGS]: the boot loader and the stubs, crates/boot-efi. DIR is what ../package/uefi-sysroot.nix makes,
# or `rustc --print sysroot` if the compiler has the target. $LLD_LINK is the linker. ARGS go to cargo.
#
# The options of upstream's build are variables, see crates/boot/src/config.rs: $SYSTEMD_OPTION_SBAT_DISTRO, $SYSTEMD_OPTION_EFI_COLOR_NORMAL ...
const ROOT = (path self | path dirname | path dirname)
const PROGRAMS = [
    [program       file];
    [systemd-boot  systemd-bootx64.efi]
    [linux-stub    linuxx64.efi.stub]
    [addon-stub    addonx64.efi.stub]
]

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

def --wrapped main [--sysroot: path, --out (-o): path, ...args: string] {
    let target = ($env.CARGO_TARGET_DIR? | default $"($ROOT)/target")
    let version = open --raw $"($ROOT)/crates/boot/src/config.rs" | parse --regex 'GIT_VERSION: &str = "([0-9.]+)' | get 0.capture0
    let flags = [
        $"--sysroot=($sysroot)"
        # Messages have the names of source files in them.
        $"--remap-path-prefix=($ROOT)/crates/="
        -C linker-flavor=lld-link
        -C link-arg=/entry:efi_main
        # ukify adds sections to a stub, and their headers go between those that are there and the first section. In memory that is at a
        # multiple of the first number, and in the file of the second, which may not be larger. A page would be too little: there are images
        # with more than a hundred sections.
        -C link-arg=/align:8192
        -C link-arg=/filealign:8192
        # Only so that the linker does not warn of the alignment.
        -C link-arg=/driver
        # As in upstream's files. The stub only passes an initrd to a kernel with an image version of 1 or later.
        -C $"link-arg=/version:($version)"
        -C link-arg=/osversion:0.0
        -C "link-arg=/subsystem:efi_application,1.1"
        -C link-arg=/tsaware:no
        -C link-arg=/merge:.eh_frame=.rdata
    ]
    with-env (sbat-options | merge {
        CARGO_TARGET_X86_64_UNKNOWN_UEFI_LINKER: ($env.LLD_LINK? | default "lld-link")
        CARGO_TARGET_X86_64_UNKNOWN_UEFI_RUSTFLAGS: ($flags | str join " ")
    }) {
        ^cargo build --manifest-path $"($ROOT)/crates/boot-efi/Cargo.toml" --target x86_64-unknown-uefi --release ...$args
    }
    mkdir $out
    for p in $PROGRAMS { cp $"($target)/x86_64-unknown-uefi/release/($p.program).efi" $"($out)/($p.file)" }
    ls $out | select name size | print
}
