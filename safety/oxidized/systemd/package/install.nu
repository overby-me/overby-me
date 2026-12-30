#!/usr/bin/env nu
# install.nu PROGRAMS TREE: puts the programs that cargo has left in PROGRAMS into TREE, where upstream installs its own of the same
# name. TREE is the prefix of a copy of upstream's installation, whose links, units and so on stay as they are.
#
# Fails if a program of upstream is left over that ./upstream.nuon does not explain. --complete says that this is all of upstream:
# then each of our programs has to have a place, too, and each line of ./upstream.nuon to match something. --also names another
# list like that, for what only this TREE has.

const HERE = path self .

# Which program of upstream is ours, by the name that cargo gives it.
def destination [upstream: table<name: string, file: string>] {
    let name = $in
    let parts = ($name | parse --regex '^(?:libnss_(?<nss>.+)\.so|libpam_(?<pam>.+)\.so|cryptsetup-token-(?<token>.+)|kernel-install-(?<plugin>[0-9]{2}-.+))$')
    if $name == "libsystemd_shared.so" {
        # A library between our programs, which the version of upstream names. rustc cannot give it a name with a hyphen.
        return "lib/systemd/libsystemd-shared-262.so"
    }
    # The one that upstream has not, see package/default.nix.
    if $name == "systemd-driver-host" { return "lib/systemd/systemd-driver-host" }
    let name = (if ($parts | is-empty) {
        $name
    } else {
        let p = ($parts | first)
        if ($p.nss | is-not-empty) {
            $"libnss_($p.nss).so.2"
        } else if ($p.pam | is-not-empty) {
            $"pam_($p.pam).so"
        } else if ($p.token | is-not-empty) {
            $"libcryptsetup-token-($p.token).so"
        } else {
            $"($p.plugin).install"
        }
    })
    $upstream | where name == $name | get file | get 0?
}

def is-program [file: path] {
    let magic = (open --raw $file | into binary | bytes at 0..<4)
    $magic == 0x[7f454c46] or ($magic | bytes starts-with 0x[4d5a]) or (($magic | bytes starts-with 0x[2321]) and (ls --long $file | get 0.mode) =~ "x")
}

def main [programs: path, tree: path, --complete, --also: path] {
    let tree = ($tree | path expand)
    # Not through links: they stay, and lead to what replaces their target.
    let upstream = (^find $tree -type f | lines | where {|f| is-program $f }
        | each {|f| {name: ($f | path basename), file: ($f | path relative-to $tree)} } | sort-by file)
    # Nothing left over in the wrong place would look like success.
    if ($upstream | where name == "systemd" | is-empty) {
        print --stderr $"($tree) is no installation of systemd"
        exit 1
    }
    let known = (open $"($HERE)/upstream.nuon" | append (if $also != null { open $also } else { [] }))

    let ours = (ls $programs | where type == file | each {|p|
        let name = ($p.name | path basename)
        {from: $p.name, name: $name, to: ($name | destination $upstream)}
    })

    # Upstream's libraries for its own programs are only needed by its tests, for which ours of the same name is no substitute. So they
    # go before ours take their place: without them the tests skip themselves, and TEST-02-UNITTESTS passes.
    # libsystemd.so.0, libudev.so.1 and the modules for PAM and libc get into programs of others, some of them under licenses that do not go
    # together with the GPL. The symbols are still there.
    let gpl = (ls $programs | where type == file | get name
        | where {|f| ($f | path basename) =~ '^(libsystemd\.so|libudev\.so|libnss_|libpam_)' }
        | where {|f| (^nm $f | complete).stdout =~ 'sd_luks' })
    for f in $gpl { print --stderr $"($f): has code of sd-luks, which is under the GPL" }
    if ($gpl | is-not-empty) { exit 1 }

    let private = ($upstream | where file =~ '^lib/systemd/libsystemd-(shared|core)-')
    let tests = $"($tree)/lib/systemd/tests"
    for l in $private {
        if ($tests | path exists) { mkdir $"($tests)/lib"; mv $"($tree)/($l.file)" $"($tests)/lib/" } else { rm $"($tree)/($l.file)" }
    }

    for o in ($ours | where to != null) {
        let to = $"($tree)/($o.to)"
        rm --force $to
        cp $o.from $to
        # Nobody here executes what the firmware does.
        ^chmod (if $o.name =~ '\.efi(\.stub)?$' { "0644" } else { "0755" }) $to
    }

    # nixpkgs wraps some programs. Ours has replaced the wrapper, and upstream's program is still next to it.
    let wrapped = ($upstream | where {|u|
        let of = ($u.name | parse --regex '^\.(?<name>.+)-wrapped$' | get name.0?)
        $of != null and ($u.file | path dirname | path join $of) in $ours.to
    })
    for w in $wrapped { rm $"($tree)/($w.file)" }
    let upstream = ($upstream | where file not-in $wrapped.file)

    let kept = ($upstream | where file not-in $ours.to and file not-in $private.file)
    let explained = ($known | insert matches {|k| glob --no-dir $"($tree)/($k.files)" | each {|f| $f | path relative-to $tree } })
    let left = ($kept | where file not-in ($explained | get matches | flatten))
    for l in $left { print --stderr $"($l.file): neither ours nor explained in package/upstream.nuon" }
    mut failed = ($left | is-not-empty)
    if $complete {
        for o in ($ours | where to == null) { print --stderr $"($o.name): upstream installs nothing of this name"; $failed = true }
        for k in ($explained | where {|k| $k.matches | is-empty }) { print --stderr $"package/upstream.nuon: no program matches ($k.files)"; $failed = true }
    }
    if $failed { exit 1 }

    let placed = ($ours | where to != null | get to)
    $placed | each {|f| $"($tree)/($f)" } | save --force installed.txt
    # For verify.nu. `to` is null if the file is gone.
    let private = ($private | each {|l|
        {from: $"($tree)/($l.file)", to: (if ($tests | path exists) { $"($tests)/lib/($l.name)" })}
    })
    $private | append ($wrapped | each {|w| {from: $"($tree)/($w.file)", to: null} }) | save --force moved.nuon
    print $"($placed | length) programs and libraries of ours, ($kept | length) files of upstream's kept"
}
