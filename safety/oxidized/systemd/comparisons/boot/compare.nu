#!/usr/bin/env nu
# compare.nu --tools DIR --reference DIR --ours DIR [--random N] [--seed N] [--jobs N] [NAME...]: starts upstream's systemd-boot and systemd-stub,
# and then ours, in the same virtual machine: same disks, variables, TPM and keys. Then it compares what they drew on the console, the variables,
# what the kernel was given, the event log of the TPM, and the files on the disks.
#
# --tools is what `tools` of ./default.nix builds, and the others are root directories with usr/lib/systemd/boot/efi. It wants /dev/kvm, and
# half a gigabyte in $TMPDIR for each job. A machine has 1 GiB of memory unless the case says otherwise, and uses about 200 MB of it. A NAME is a regular expression: all cases have to match one completely.
#
# Fails on a difference that is not in accepted.nuon, on an entry there that nothing needs any more, if ours does not show what a case expects, and
# if both do not come to an end.
use image.nu *
use loader.nu
use machine.nu
use observe.nu
use stub.nu

const HERE = (path self | path dirname)
const TRIES = 3
# What the firmware says about a crash, with addresses in it. That there is one remains.
const REGISTERS = '^(\^\[\[[0-9;]*m)*(ExceptionData|[A-Z][A-Z0-9_]* +- |!!!! (Find|Can.t find) )'

# What is in a case, all but the first two optional:
#   name
#   files, xbootldr, www     closures that get what `context` makes, and give the files of the ESP, of a second partition, and of a server
#                            at 10.0.2.100: a record of names and contents
#   launch, url, from_memory how it is started: lines for launch/src/main.rs, a URL, or by QEMU without a disk
#   steps                    keys, each when a pattern is on the console, or as soon as nothing happens there: {wait, keys, settle}
#   secure_boot, signed      with the keys enrolled, or only signed for them
#   tpm, banks, smbios, vga, serial, rng, cpu, memory, qemu, timeout, reboot
#                            the machine. `smbios` are strings of OEMs, `reboot` is whether it goes on after a restart
#   sector, size, read_only, frozen, prepare, image, cd
#                            the disk: size of a sector, MiB, files that are read-only, the same for the disk, and what is done with it
#   boots, linux, picture    how often it is started, whether a real kernel is, and whether it is about the screen
#   keys                     whether the keys for Secure Boot belong to the result
#   check                    a closure that gets what was said, and one that reads a file of the ESP, and gives more lines
#   expect                   patterns that have to match a line of ours
#   broken                   that the kernel is, so that nothing after its start says anything
#   may_hang                 that neither may come to an end, since the firmware or a broken kernel crashes, or the keys do not lead out
#   tags                     for accepted.nuon
# Those of the stub have more of their own: `uki` makes the image, `file` is its name, `by` is `qemu` or `other` if neither the firmware nor
# launch/src/main.rs starts it, `append` its options from QEMU, and `beside` gives the files that launch.txt names.

# The programs of one side, and what else the cases want.
def context [variant: string, root: path, tools: path, work: path]: nothing -> record {
    let read = {|p| open --raw $p | into binary }
    let programs = $"($root)/usr/lib/systemd/boot/efi"
    {
        variant: $variant
        boot: (do $read $"($programs)/systemd-bootx64.efi")
        stub: (do $read $"($programs)/linuxx64.efi.stub")
        addon: (do $read $"($programs)/addonx64.efi.stub")
        launch: (do $read $"($tools)/launch.efi")
        kernel: (do $read $"($tools)/kernel.efi" | fix-sizes)
        linux: (do $read $"($tools)/linux")
        linux_initrd: (do $read $"($tools)/linux-initrd")
        shell: (do $read $"($tools)/shell.efi")
        tools: $tools
        # The time is in a signature. So each image is signed only once, and both sides get the same if it is one that they share.
        sign: {|image: binary|
            let name = $"($work)/($image | hash sha256)"
            if not ($"($name).signed" | path exists) {
                $image | save --raw --force $name
                let result = (^sbsign --key $"($tools)/key" --cert $"($tools)/certificate" --output $"($name).new" $name | complete)
                if $result.exit_code != 0 { error make {msg: $result.stderr} }
                ^mv $"($name).new" $"($name).signed"
            }
            open --raw $"($name).signed" | into binary
        }
    }
}

# What there is to see of a case, as lines.
def execute [case: record, t: record, directory: path]: nothing -> list<string> {
    ^rm --recursive --force $directory
    mkdir $directory
    let of_stub = ($case.name starts-with "stub-")
    let files = (if $of_stub { stub files $case $t } else { loader files $case $t })
    # Images with a program of upstream or of ours in them, by their path in the event log
    let unlike = (if $of_stub { "." } else { [systemd-bootx64 BOOTX64] | each {|n| $n | utf16 | encode hex --lower } | str join "|" })

    let lines = (1..($case.boots? | default 1) | each {|_|
        let result = (machine boot $case $files $t.tools $directory)
        let console = ($result.console | observe console)
        let said = ($result.said | observe said $unlike)
        # What a broken kernel does depends on what is left in the registers.
        let console = (if ($case.broken? | default false) { $console | take while {|l| $l !~ '!!!! ' } } else { $console | where $it !~ $REGISTERS })
        let said = (if ($case.broken? | default false) { [] } else { $said })
        let linux = (if ($"($directory)/linux" | path exists) { open --raw $"($directory)/linux" | into binary | observe said $unlike } else { [] })
        let read = {|file|
            let r = (^mtype -i $"($directory)/disk@@1M" $"::/($file)" | complete)
            if $r.exit_code == 0 { $r.stdout | into binary } else { null }
        }
        let checked = (if $case.check? == null { [] } else { do $case.check $result.said $read })
        # An earlier secret of the same machine
        let kept = $"($directory)/secret"
        let secret = ($checked | where $it starts-with "secret: ")
        let again = (if ($secret | is-empty) or not ($kept | path exists) { [] } else { [$"check: (if (open --raw $kept) == $secret.0 { 'the same' } else { 'another' }) secret"] })
        if ($secret | is-not-empty) { $secret.0 | save --force $kept }
        ^rm --recursive --force ...(glob $"($directory)/{serial,monitor}.{in,out}") $"($directory)/said" $"($directory)/linux" $"($directory)/ended" $"($directory)/smbios" $"($directory)/www"
        [
            (if ($case.broken? | default false) { "ended" } else { $result.ended }) ...$result.problems
            ...($console | each {|l| $"console: ($l)" }) ...$said ...$linux ...($result.files | each {|f| $"file: ($f)" })
            ...($checked | where $it !~ "^secret: ") ...$again
            $"screen: ($result.screen)"
            ...(if ($case.keys? | default false) { observe keys $"($directory)/vars" } else { [] })
        ]
    } | flatten)
    $lines
}

# The lines that differ, as [C OURS], where either can be missing.
def different [c: list<string>, ours: list<string>]: nothing -> list<any> {
    if $c == $ours { return [] }
    let same_start = ($c | zip $ours | take while {|l| $l.0 == $l.1 } | length)
    let same_end = ($c | skip $same_start | reverse | zip ($ours | skip $same_start | reverse) | take while {|l| $l.0 == $l.1 } | length)
    let c = ($c | skip $same_start | drop $same_end)
    let ours = ($ours | skip $same_start | drop $same_end)
    let only_c = ($c | where $it not-in $ours)
    let only_ours = ($ours | where $it not-in $c)
    # The same lines in another order
    if ($only_c | is-empty) and ($only_ours | is-empty) { return [[$"order: ($c | first)" $"order: ($ours | first)"]] }
    0..<([($only_c | length) ($only_ours | length)] | math max) | each {|i| [($only_c | get --optional $i) ($only_ours | get --optional $i)] }
}

# Of long lines only the place where they begin to differ, as in ../compare.nu.
def excerpt [line: string, from: int = 0]: nothing -> string {
    let n = ($line | str length --grapheme-clusters)
    if $n < 220 { return $line }
    let from = ([($from - 60) 0] | math max)
    $"(if $from > 0 { '...' } else { '' })($line | str substring --grapheme-clusters $from..($from + 180))... \(($n) characters\)"
}

def show [pair: list<any>]: nothing -> list<string> {
    let same = (if null in $pair { 0 } else { $pair.0 | split chars | zip ($pair.1 | split chars) | take while {|c| $c.0 == $c.1 } | length })
    [C ours] | zip $pair | where {|l| $l.1 != null } | each {|l| $"    ($l.0 + ':' | fill --width 6)(excerpt $l.1 $same)" }
}

def compare [case: record, sides: list<record>, work: path, accepted: table]: nothing -> record {
    let directory = $"($work)/($case.name)"
    let case = (if ($case.name starts-with "stub-") { stub prepare $case $sides.0 } else { $case })
    let accept = {|pair: list<any>|
        $accepted | where {|a|
            let applies = (($a.tag? == null or $a.tag in ($case.tags? | default [])) and $case.name =~ $a.name)
            $applies and ($pair | where $it != null | all {|line| $line =~ $a.line })
        } | get --optional 0.reason | default ""
    }
    mut c = []
    mut ours = []
    mut found = []
    mut reasons = []
    mut stuck = false
    for _ in 1..$TRIES {
        # Always in the same place
        $c = (execute $case $sides.0 $directory)
        $ours = (execute $case $sides.1 $directory)
        $found = (different $c $ours)
        $reasons = ($found | each $accept)
        # If not even upstream's comes to an end the case is wrong, or the computer has too much to do.
        $stuck = (($found | is-empty) and $c.0 == "still running" and not ($case.may_hang? | default false))
        if "" not-in $reasons and not $stuck { break }
    }
    ^rm --recursive --force $directory
    let lines = $ours
    {
        name: $case.name
        same: ($found | is-empty)
        accepted: (($found | is-not-empty) and "" not-in $reasons)
        reasons: ($reasons | where $it != "" | uniq)
        missing: ($case.expect? | default [] | where {|e| not ($lines | any {|l| $l =~ $e }) })
        stuck: $stuck
        lines: $found
        c: $c
        ours: $ours
    }
}

def verdict [r: record]: nothing -> string {
    if $r.stuck { "STUCK" } else if $r.missing != [] { "MISSING" } else if $r.same { "same" } else if $r.accepted { "accepted" } else { "DIFFERENT" }
}

def main [
    --tools (-t): path
    --reference (-r): path # upstream's
    --ours (-o): path
    --random: int = 0 # so many more cases at random, for the boot loader and for the stub each
    --seed: int = 1
    --jobs (-j): int = 1 # virtual machines at a time
    --smallest: int = 0 # leaves out cases whose machine has less memory, in MiB
    --largest: int = 1_000_000 # and those where it has more
    --verbose (-v) # all that ours has shown
    --list (-l) # only the names
    ...names: string
] {
    let cases = (
        [...(loader all $random $seed) ...(stub all $random $seed)]
        | where {|c| ($c.memory? | default 1024) >= $smallest and ($c.memory? | default 1024) <= $largest }
        | where {|c| ($names | is-empty) or ($names | any {|n| $c.name =~ $"^\(?:($n))$" }) }
    )
    if $list { return $cases.name }
    let accepted = (open $"($HERE)/accepted.nuon")
    $env.PATH = [$"($tools | path expand)/bin"]
    # For names that are not ASCII, and disks that are the same each time
    load-env {LC_ALL: C.UTF-8, TZ: UTC, SOURCE_DATE_EPOCH: "1700000000", MTOOLS_SKIP_CHECK: "1"}
    let work = (mktemp --directory --tmpdir)
    let sides = ([[c $reference] [ours $ours]] | each {|s| context $s.0 ($s.1 | path expand) ($tools | path expand) $work })

    let results = ($cases | par-each --threads $jobs --keep-order {|c|
        let r = (compare $c $sides $work $accepted)
        print ([
            $"(verdict $r) ($r.name)"
            ...($r.missing | each {|m| $"    ours lacks ($m)" })
            ...($r.reasons | each {|a| $"    ($a)" })
            ...(if $r.same or $r.accepted { [] } else { $r.lines | first ([40 ($r.lines | length)] | math min) | each {|l| show $l } | flatten })
            ...(if $verbose { $r.ours | each {|l| $"    | (excerpt $l)" } } else { [] })
        ] | str join "\n")
        $r | reject c ours lines
    })
    ^rm --recursive $work

    let used = ($results.reasons | flatten | uniq)
    let stale = (if ($names | is-empty) and $smallest <= 1024 and $largest == 1_000_000 { $accepted | where {|a| ($a.always? | default true) and $a.reason not-in $used } } else { [] })
    for s in $stale { print $"no longer needed: ($s.reason)" }
    print ($results | group-by --to-table {|r| $"($r.name | split row '-' | first)(if ($r.name | str contains '-random-') { ', at random' } else { '' })" } | each {|g|
        {
            what: ($g | values | get 0), cases: ($g.items | length), same: ($g.items | where same | length), accepted: ($g.items | where accepted | length)
            different: ($g.items | where {|r| not $r.same and not $r.accepted } | length), "stuck, or lack something": ($g.items | where {|r| $r.stuck or $r.missing != [] } | length)
        }
    } | table)
    if ($stale | is-not-empty) or ($results | any {|r| (verdict $r) in [DIFFERENT MISSING STUCK] }) { exit 1 }
}
