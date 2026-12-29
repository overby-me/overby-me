#!/usr/bin/env nu
# compare.nu --reference DIR --ours DIR [--corpus UPSTREAM/test] [--random N] [--seed N] [GROUP...]: gives the same command lines and
# files to upstream's programs and to ours, and compares output, exit status and the files they leave behind.
#
# DIR has usr/bin and usr/lib/systemd, both built with the prefix /usr. The programs also look into the real /usr, /etc and /run: run it as
# root of a sandbox or a virtual machine whose /usr is upstream's, see default.nix. What to run is in cases.nu.
#
# Fails on a difference that is not in accepted.nuon, and on an entry there that nothing needs any more. An entry has the groups, a pattern
# for the command, one for the lines that differ, and the reason. With `always: false` it is fine if nothing needs it.
use cases.nu

const HERE = (path self | path dirname)
const TRIES = 3

# Everything below a directory, with owner and mode, and what is in the files.
def tree [directory: path] {
    ^find $directory -mindepth 1 -printf '%P\t%y %m %U:%G %l\n'
    | decode "iso-8859-1" | lines | sort
    | each {|line|
        # A name can have a newline in it, or be no UTF-8.
        let file = ($line | split row "\t")
        let path = ($directory | path join $file.0)
        if ($file.1? | default "" | str starts-with "f ") and ($path | path exists) {
            let text = (open --raw $path | into binary | decode "iso-8859-1")
            [$line ...($text | lines | each {|l| $"($file.0): ($l)" })]
        } else { [$line] }
    }
    | flatten
}

def text []: any -> list<string> {
    into binary | decode "iso-8859-1" | lines
}

# Always in the same directory, since the programs print it.
def execute [root: path, case: record, directory: path] {
    mkdir $directory
    if $case.setup? != null { do $case.setup $directory }
    let place = {|s| $s | str replace --all "{dir}" $directory }
    let environment = (
        {PATH: "/usr/bin", HOME: "/root", LANG: "C.UTF-8", TZ: "UTC", SYSTEMD_PAGER: "", SYSTEMD_COLORS: "0"}
        | merge ($case.env? | default {}) | items {|k, v| $"($k)=(do $place $v)" }
    )
    let command = [...$environment $"($root)/usr/($case.program)" ...($case.args | each $place)]
    let user = (if ($case.user? | default false) and (is-admin) {
        ^chown --recursive nobody $directory
        [setpriv --reuid=nobody --clear-groups]
    } else { [] })
    let command = [...$user env -i --chdir $directory ...$command]
    let result = (if $case.execute? != null { do $case.execute $root $directory } else {
        $case.stdin? | default "" | ^timeout 60 ...$command | complete
    })
    let files = (if ($case.files? | default false) { tree $directory } else { [] })
    ^rm --recursive --force $directory
    let result = {status: $result.exit_code, output: ($result.stdout | text), errors: ($result.stderr | text), files: $files}
    if $case.reduce? == null { $result } else { do $case.reduce $result $directory }
}

# The lines of one that are not in the other, in order. Nothing if they are the same.
def different [c: record, ours: record] {
    ["status" "output" "errors" "files"] | each {|part|
        let a = ($c | get $part)
        let b = ($ours | get $part)
        if $a == $b { return [] }
        if $part == "status" { return [{part: $part, c: $"($a)", ours: $"($b)"}] }
        # One line that is missing does not make all others different.
        let same_start = ($a | zip $b | take while {|l| $l.0 == $l.1 } | length)
        let same_end = ($a | skip $same_start | reverse | zip ($b | skip $same_start | reverse) | take while {|l| $l.0 == $l.1 } | length)
        let a = ($a | skip $same_start | drop $same_end)
        let b = ($b | skip $same_start | drop $same_end)
        0..<([($a | length) ($b | length)] | math max) | each {|i|
            {part: $part, c: ($a | get --optional $i | default ""), ours: ($b | get --optional $i | default "")}
        } | where c != $it.ours
    } | flatten
}

# Of long lines only the place where they begin to differ.
def excerpt [a: string, b: string] {
    let around = 100
    let same = ($a | split chars | zip ($b | split chars) | take while {|c| $c.0 == $c.1 } | length)
    [$a $b] | each {|l|
        if ($l | str length) < 2 * $around { return $l }
        let from = ([($same - $around // 2) 0] | math max)
        $"(if $from > 0 { '...' } else { '' })($l | split chars | skip $from | first ([$around (($l | split chars | length) - $from)] | math min) | str join)..."
    }
}

def compare [case: record, reference: path, ours: path, directory: path, accepted: table] {
    # What depends on the time of day can differ once.
    mut found = []
    mut c = {}
    for _ in 1..$TRIES {
        $c = (execute $reference $case $directory)
        $found = (different $c (execute $ours $case $directory))
        if ($found | is-empty) { break }
    }
    let command = $"($case.program | path basename) ($case.args | str join ' ')(if $case.label? == null { '' } else { $' [($case.label)]' })"
    let reasons = ($found | each {|line|
        $accepted | where {|a|
            $case.group in $a.groups and $command =~ $a.command and ($line.c == "" or $line.c =~ $a.line) and ($line.ours == "" or $line.ours =~ $a.line)
        } | get --optional 0.reason
    })
    {
        group: $case.group
        command: $command
        succeeded: ($c.status == 0)
        said: $"status ($c.status), ($c.errors | append $c.output | get --optional 0 | default 'nothing')"
        different: ($found | is-not-empty)
        accepted: (($found | is-not-empty) and ($reasons | length) == ($found | length))
        reasons: ($reasons | uniq)
        lines: $found
    }
}

def main [
    --reference (-r): path # upstream's
    --ours (-o): path
    --corpus: path # upstream's test directory, for the groups that take their files from there
    --random: int = 0 # so many more cases in each group that knows how to make them
    --seed: int = 1
    --verbose (-v) # all differences of a case instead of the first ones
    ...groups: string # all if none is given
] {
    let accepted = (open $"($HERE)/accepted.nuon")
    let work = (mktemp --directory --tmpdir)
    # Also for those that run as nobody
    ^chmod 0755 $work
    let chosen = (cases all --data $"($HERE)/data" --corpus $corpus --reference $reference --work $work --random $random --seed $seed $groups)
    let results = (
        $chosen | enumerate
        | par-each --threads 4 --keep-order {|c| compare $c.item $reference $ours $"($work)/($c.index)" $accepted }
    )
    ^rm --recursive $work

    let bad = ($results | where {|r| $r.different and not $r.accepted })
    let shown = (if ($bad | is-empty) { [] } else { $bad | group-by group --to-table | each {|g| $g.items | first ([15 ($g.items | length)] | math min) } | flatten })
    for r in $shown {
        print $"($r.group): ($r.command)"
        for l in ($r.lines | first (if $verbose { $r.lines | length } else { [4 ($r.lines | length)] | math min })) {
            let shown = (excerpt $l.c $l.ours)
            print $"    ($l.part), C:    ($shown.0)\n    ($l.part), ours: ($shown.1)"
        }
    }
    let used = ($results.reasons | flatten | uniq)
    let run = ($chosen.group | uniq)
    let stale = ($accepted | where {|a| ($a.always? | default true) and ($a.groups | all {|g| $g in $run }) and $a.reason not-in $used })
    for s in $stale { print $"no longer needed: ($s.reason)" }
    print ($results | group-by group --to-table | each {|g|
        {
            group: $g.group
            cases: ($g.items | length)
            "succeed with C": ($g.items | where {|r| $r.succeeded } | length)
            same: ($g.items | where {|r| not $r.different } | length)
            accepted: ($g.items | where {|r| $r.accepted } | length)
            different: ($g.items | where {|r| $r.different and not $r.accepted } | length)
        }
    } | table --width 100)
    # If the case itself is wrong, both programs fail and say the same.
    let vain = ($results | group-by group --to-table | where {|g| not ($g.items | any {|r| $r.succeeded }) })
    for g in $vain { print $"nothing succeeds with C: ($g.group), ($g.items.0.command): ($g.items.0.said)" }
    if ($bad | is-not-empty) or ($stale | is-not-empty) or ($vain | is-not-empty) { exit 1 }
}
