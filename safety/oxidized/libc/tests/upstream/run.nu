#!/usr/bin/env nu
# run.nu PROGRAMS RESULTS: runs what build.nu has made, first with glibc and then with ours. Only for a virtual machine: it has to be root, and
# kills all that belongs to the users tester0 to tester7. judge.nu says what the results mean.

const WORKERS = 8
const SECONDS = 60

def outcome [suite: string, code: int]: nothing -> string {
    match [$suite $code] {
        [_ 0] => "passed"
        ["Open POSIX" 2] => "unresolved"
        ["Open POSIX" 4] => "unsupported"
        ["Open POSIX" 5] => "untested"
        ["picolibc" 77] => "unsupported"
        [_ 124] | [_ 137] => "timeout"
        [_ $n] if $n < 0 or ($n > 128 and $n < 193) => $"signal (($n | math abs) mod 128)"
        _ => $"failed ($code)"
    }
}

def run_one [programs: path, library: string, worker: int, case: record, try: int]: nothing -> record {
    let user = $"tester($worker)"
    let dir = $"/tmp/upstream/($library)($try)/($case.program)"
    mkdir $dir
    ^chown $user $dir
    let log = $"($dir).log"
    let env_vars = ($case.env | items {|k, v| $"($k)=($v)" })
    # A test may leave processes behind that hold the output open, so that goes to a file.
    let code = (try {
        ^setpriv --reuid $user --regid users --clear-groups --no-new-privs env --ignore-environment --chdir $dir "PATH=/run/current-system/sw/bin" $"HOME=($dir)" $"TMPDIR=($dir)" "TZDIR=/etc/zoneinfo" ...$env_vars prlimit --core=0 --as=4294967296 --nproc=2000 --fsize=1073741824 setsid --wait timeout --kill-after=5 $SECONDS $"($programs)/($case.program).($library)" ...$case.args o+e> $log
        0
    } catch {|e| $e.exit_code? | default 255 })
    try { ^pkill -KILL -u $user }
    {suite: $case.suite, name: $case.name, result: (outcome $case.suite $code), output: (open --raw $log | decode latin1 | str substring 0..200000)}
}

def run_all [programs: path, library: string, cases: list]: nothing -> list {
    let first = (
        $cases | enumerate | group-by --to-table {|c| $c.index mod $WORKERS } | enumerate | par-each --threads $WORKERS {|w|
            $w.item.items | each {|c| run_one $programs $library $w.index $c.item 1 }
        } | flatten
    )
    # Many measure time, or use the same name as another one: what did not pass gets the machine for itself.
    let again = ($first | where result != "passed" and result not-in ["unsupported" "untested"] | each {|r|
        run_one $programs $library 0 ($cases | where suite == $r.suite and name == $r.name | first) 2
    })
    $first | each {|r|
        let second = ($again | where suite == $r.suite and name == $r.name)
        if ($second | is-empty) { $r } else { $second | first }
    } | sort-by suite name
}

def main [programs: path, out: path] {
    let linked = (open $"($programs)/cases.nuon" | where program != null)
    let glibc = (run_all $programs glibc $linked)
    let ours = (run_all $programs ours $linked)
    $glibc | rename --column {result: glibc, output: glibc_output} | merge ($ours | select result output | rename ours output) | to nuon --indent 1 | save --force $out
}
