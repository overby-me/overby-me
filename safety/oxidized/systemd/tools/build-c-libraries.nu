#!/usr/bin/env nu
# build-c-libraries.nu --out DIR [ARGS]: builds libsystemd.so.0 and puts it into DIR, with the links that programs and compilers look
# for. ARGS go to cargo.
#
# Cargo only makes an archive. rustc passes a version script of its own for shared libraries, and the linker accepts no second one, but
# each function has to have the version in which upstream added it.
const ROOT = (path self | path dirname | path dirname)
const LIBRARIES = [
    [crate          archive          name            version  flags];
    # Never unloaded, as upstream's: descriptors and variables of threads would stay behind.
    ["libsystemd"   "libsystemd_c.a" "libsystemd.so" "0.45.0" ["-Wl,-z,nodelete"]]
    ["libudev"      "libudev_c.a"    "libudev.so"    "1.7.15" []]
]

def --wrapped main [--out (-o): path, --profile: string = "release", ...args: string] {
    let out = ($out | default $"($ROOT)/target/c-libraries")
    let target = ($env.CARGO_TARGET_DIR? | default $"($ROOT)/target")
    let packages = ($LIBRARIES.crate | each {|c| ["-p" $c] } | flatten)
    ^cargo build --manifest-path $"($ROOT)/Cargo.toml" --profile $profile --lib ...$packages ...$args

    mkdir $out
    for l in $LIBRARIES {
        let soname = $"($l.name).($l.version | split row '.' | first)"
        let file = $"($l.name).($l.version)"
        let sym = $"($ROOT)/crates/($l.crate)/($l.crate).sym"
        # Whatever has no version is hidden, and what nothing in the interface needs is dropped. Like upstream'"'"'s they need nothing but libc.
        (^($env.CC? | default "cc") -shared -static-libgcc -o $"($out)/($file)"
            $"-Wl,-soname,($soname)"
            $"-Wl,--version-script=($sym)"
            -Wl,--whole-archive $"($target)/($profile)/($l.archive)" -Wl,--no-whole-archive
            -Wl,--gc-sections -Wl,-Bsymbolic -Wl,-z,defs ...$l.flags -Wl,-z,relro -Wl,-z,now
            -Wl,-z,pack-relative-relocs -Wl,--hash-style=gnu -lm)
        ^ln -sfn $file $"($out)/($soname)"
        ^ln -sfn $soname $"($out)/($l.name)"
        print $"($out)/($file): (ls -l $"($out)/($file)" | get 0.size)"
    }
}
