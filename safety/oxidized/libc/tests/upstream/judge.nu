#!/usr/bin/env nu
# judge.nu CASES RESULTS EXPECTED: prints a table of what build.nu and run.nu have left, and fails if a test passes with glibc and not with ours
# and EXPECTED has no reason for it. A reason without such a test is a mistake as well. A reason may have
#   lines: a regular expression. Each line that the test prints has to match it, or else there is something wrong beyond the reason
#   luck: the test sometimes passes
def main [cases: path, results: path, expected: path] {
    let cases = (open $cases)
    let results = (open $results | insert test {|r| $"($r.suite)/($r.name)" })
    let reasons = (open $expected)
    for s in ($cases | group-by --to-table suite) {
        let r = ($results | where suite == $s.suite)
        print $"($s.suite): ($s.items | length) tests"
        for why in ($s.items | where program == null | get why | uniq --count | sort-by count --reverse) { print $"  ($why.count) do not apply: ($why.value)" }
        let count = {|what: closure| $r | where $what | length }
        print $"  ($r | length) run"
        print $"    (do $count {|t| $t.ours == "passed" }) pass with ours, (do $count {|t| $t.glibc == "passed" }) with glibc"
        print $"    (do $count {|t| $t.ours != "passed" and $t.glibc == "passed" }) pass with glibc only, (do $count {|t| $t.ours == "passed" and $t.glibc != "passed" }) with ours only"
        print $"    (do $count {|t| $t.ours != "passed" and $t.glibc != "passed" }) pass with neither: ($r | where ours != "passed" and glibc != "passed" | get glibc | uniq --count | each {|u| $"($u.count) ($u.value)" } | str join ", ")"
    }
    let worse = ($results | where glibc == "passed" and ours != "passed")
    let named = ($reasons | each {|r| $r.tests | each {|t| {test: $t, lines: ($r.lines? | default ""), luck: ($r.luck? | default false)} } } | flatten)
    let new = ($worse | where {|t|
        let reason = ($named | where test == $t.test)
        ($reason | is-empty) or ($t.output | lines | any {|l| ($l | str trim) != "" and $l !~ $reason.0.lines })
    })
    let gone = ($named | where {|n| not $n.luck and $n.test not-in $worse.test and $n.test in $results.test } | get test)
    for r in $reasons { print $"($r.tests | where $it in $worse.test | length) fail, since ($r.why)" }
    for t in $new { print $"($t.test): ($t.ours), without a reason\n($t.output | str trim | lines | first 12 | each {|l| $"    ($l)" } | str join "\n")" }
    for t in $gone { print $"($t) passes, but there is a reason why it should not" }
    if ($new | is-not-empty) or ($gone | is-not-empty) { exit 1 }
}
