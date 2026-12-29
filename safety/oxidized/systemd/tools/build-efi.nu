#!/usr/bin/env nu
# build-efi.nu --sysroot DIR --out DIR [ARGS]: the boot loader and the stubs, crates/boot-efi. DIR is what ../package/uefi-sysroot.nix makes,
# or `rustc --print sysroot` if the compiler has the target. $LLD_LINK is the linker. ARGS go to cargo.
const ROOT = (path self | path dirname | path dirname)
const PROGRAMS = [
    [program       file];
    [systemd-boot  systemd-bootx64.efi]
    [linux-stub    linuxx64.efi.stub]
    [addon-stub    addonx64.efi.stub]
]

def --wrapped main [--sysroot: path, --out (-o): path, ...args: string] {
    let target = ($env.CARGO_TARGET_DIR? | default $"($ROOT)/target")
    with-env {
        CARGO_TARGET_X86_64_UNKNOWN_UEFI_LINKER: ($env.LLD_LINK? | default "lld-link")
        # ukify adds sections to the stub, whose headers go into what is left of the first page.
        CARGO_TARGET_X86_64_UNKNOWN_UEFI_RUSTFLAGS: $"--sysroot=($sysroot) -C linker-flavor=lld-link -C link-arg=/filealign:4096 -C link-arg=/entry:efi_main"
    } {
        ^cargo build --manifest-path $"($ROOT)/crates/boot-efi/Cargo.toml" --target x86_64-unknown-uefi --release ...$args
    }
    mkdir $out
    for p in $PROGRAMS { cp $"($target)/x86_64-unknown-uefi/release/($p.program).efi" $"($out)/($p.file)" }
    ls $out | select name size | print
}
