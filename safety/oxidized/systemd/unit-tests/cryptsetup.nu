#!/usr/bin/env nu
# cryptsetup.nu EXPECTED TESTS PROGRAMS LIBRARY LOGS [NAME...]: runs cryptsetup's own tests, as they are, once with libcryptsetup and once with the
# library in the directory LIBRARY, in the virtual machine of ./cryptsetup.nix. PROGRAMS has cryptsetup, veritysetup and integritysetup.
#
# Our library does not have all functions. A program that needs another one starts again with libcryptsetup, and LOGS/NAME.ours.programs says
# so for each. For api-test and api-test-2 there is no such way, so each of their cases runs in a process of its own.
#
# Writes LOGS/results.tsv, and exits with 1 if something is not as in EXPECTED, which is ./cryptsetup.nuon.

const API = ["api-test" "api-test-2"]

def run-one [tests: path, programs: path, library: path, logs: path, side: string, name: string, case: string, timeout: duration] {
    let dir = "/var/tmp/cryptsetup-tests"
    ^cp --recursive --no-preserve=ownership $tests $dir
    ^chmod --recursive u+w $dir
    let log = $"($logs)/($name)(if $case != "" { $".($case)" }).($side)"
    let is_api = ($name in $API)
    let environment = (
        {}
        | merge (if $is_api { {CASE: $case} } else { {CRYPTSETUP_PATH: $programs} })
        | merge (if $side == "ours" { {LD_LIBRARY_PATH: $library} } else { {} })
        | merge (if $side == "ours" and not $is_api { {SD_LUKS_LOG: $"($log).programs"} } else { {} })
    )
    let start = (date now)
    let status = (with-env $environment {
        cd $dir
        try {
            ^timeout --kill-after=10 $"($timeout / 1sec)" $"./($name)" o+e> $"($log).log"
            0
        } catch {|e| $e.exit_code? | default 255 }
    })
    cleanup $dir
    let said = (open --raw $"($log).log" | decode latin1)
    # A case that was not compiled ends well, too, and so does one that wants an error from a function that is not there.
    let status = (if not $is_api or $status != 0 {
        $status
    } else {
        if not ($said | str contains $"($case): ") { 254 } else if ($said | str contains "not in sd-luks") { 253 } else { 0 }
    })
    let programs = (if ($"($log).programs" | path exists) { open --raw $"($log).programs" | lines | split column "\t" who missing arguments } else { [] })
    let by_library = ($programs | where who == "library" | length)
    {
        name: $name, case: $case, side: $side, status: $status, seconds: ((date now) - $start | $in / 1sec | math round)
        skipped: ($said | parse --regex '(?i)(?<it>skip|\[N/A)' | length)
        programs: ($programs | where who == "ours" | length), by_library: $by_library
        missing: ($programs | where who == "library" | get --optional missing | default [] | uniq --count | each {|m| $"($m.value) ($m.count)" } | str join ", ")
    }
}

# Whatever a test leaves behind must not disturb the next one.
def cleanup [dir: path] {
    do --ignore-errors { ^dmsetup remove_all --force --retry o+e>| ignore }
    do --ignore-errors { ^losetup --detach-all o+e>| ignore }
    do --ignore-errors { ^modprobe --remove scsi_debug o+e>| ignore }
    do --ignore-errors { ^umount --recursive $dir o+e>| ignore }
    do --ignore-errors { ^udevadm settle }
    ^rm --recursive --force $dir
}

def main [expected: path, tests: path, programs: path, library: path, logs: path, ...names: string] {
    mkdir $logs
    for m in [dm-crypt dm-verity dm-integrity dm-zero loop algif_skcipher] { ^modprobe $m }
    let expected = (open $expected | where {|t| ($names | is-empty) or $t.name in $names })
    let runs = ($expected | each {|t|
        let cases = (if $t.name in $API {
            open --raw $"($tests)/($t.name).c" | parse --regex '\n\s*RUN_\((?<c>\w+),' | get c
        } else { [""] })
        $cases | each {|c| ["library" "ours"] | each {|side| {name: $t.name, case: $c, side: $side, minutes: ($t.minutes? | default 10)} } }
    } | flatten | flatten)
    let results = ($runs | each {|r|
        let result = (run-one $tests $programs $library $logs $r.side $r.name $r.case ($r.minutes * 1min))
        print $"($result.name) ($result.case) ($result.side): status ($result.status) after ($result.seconds) s, ($result.skipped) skipped, ($result.programs) programs, ($result.by_library) by libcryptsetup: ($result.missing)"
        if $result.status != 0 {
            print (open --raw $"($logs)/($r.name)(if $r.case != "" { $".($r.case)" }).($r.side).log" | decode latin1 | lines | last 6 | str join "\n")
        }
        $result
    })
    $results | to tsv | save --force $"($logs)/results.tsv"
    # What is left out with the library as well has to do with the kernel, and not with ours.
    let left_out = ($results | where side == "ours" and status == 0 | where {|r|
        $results | any {|l| $l.side == "library" and $l.name == $r.name and $l.case == $r.case and $l.skipped < $r.skipped }
    })
    let bad = $left_out ++ ($results | where {|r|
        let e = ($expected | where name == $r.name | first)
        let known = $r.side == "ours" and ($e | get --optional not_ours | default [] | any {|n| $r.case in ($n.cases? | default [""]) })
        # As many of its programs ran with ours as docs/TEST-OVERRIDES.md says.
        let ours = $r.programs - $r.by_library
        ($r.status == 0) == $known or ($r.side == "ours" and $ours < ($e.ours? | default 0))
    })
    if ($bad | is-not-empty) {
        print "Not as in cryptsetup.nuon:"
        print ($bad | select name case side status skipped programs by_library | table --index false)
        exit 1
    }
}
