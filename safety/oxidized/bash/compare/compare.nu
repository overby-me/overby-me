#!/usr/bin/env nu
# Runs small scripts with bash and with ours, and compares output and exit status. What bash does is what is right.
#
#   nu compare.nu BASH OURS                       # cases.txt
#   nu compare.nu BASH OURS --random 2000         # and what both make of random tokens, with -n: accept or refuse
#
# Each run has 2 GB and 10 seconds. A shell that needs more, or crashes, never counts as the same as the other.

# What a random script is made of. All of it is only parsed.
const TOKENS = [if then elif else fi for in do done while until case esac select function time "!" "{" "}" "(" ")" "((" "))" "[[" "]]" "&&" "||" "|" "|&" "&" ";" ";;" ";&" "\n" "\n" ";" a b "a=1" "$x" "'q'" '"d $x"' "$(" "`" "f()" "> f" "2>&1" "< f" "<<< a" "1" "-n" "=~"]

def try-shell [shell: path, arguments: list<string>] {
    # The numbers of printf and time have a comma in some languages.
    let run = (with-env {LC_ALL: "C.UTF-8"} { do { ^bash -c 'ulimit -c 0 -v 2000000; exec timeout 10 "$@"' - $shell ...$arguments } | complete })
    {output: $run.stdout, status: $run.exit_code, ended: ($run.exit_code in [124 134 137 139])}
}

def main [
    reference: path
    ours: path
    --cases: path # one per line, in which " ;; " stands for a line break
    --random: int = 0
    --seed: int = 1
] {
    if (^$reference --version | str contains "oxidized") { error make {msg: $"($reference) is ours, not the original"} }
    let cases = (open --raw ($cases | default ($env.FILE_PWD | path join "cases.txt")) | lines | where {|line| $line != "" and not ($line starts-with "#")})
    let results = ($cases | each {|case|
        let script = ($case | str replace --all " ;; " "\n")
        {what: $case, bash: (try-shell $reference ["-c" $script "t"]), ours: (try-shell $ours ["-c" $script "t"])}
    })
    # A small generator of its own, so that a seed means the same everywhere.
    let drawn = (generate {|state| let next = (($state * 1103515245 + 12345) mod 2147483648); {out: ($next // 65536), next: $next} } $seed | first ($random * 14 + 1))
    let parsed = (0..<$random | each {|number|
        let numbers = ($drawn | skip ($number * 14) | first 14)
        let script = ($numbers | skip 1 | first (3 + ($numbers.0 mod 11)) | each {|n| $TOKENS | get ($n mod ($TOKENS | length))} | str join " ")
        let both = ([$reference $ours] | each {|shell| let run = (try-shell $shell ["-n" "-c" $" ($script)"]); {accepts: ($run.status == 0), ended: $run.ended} })
        {what: $"-n ($script | to json)", bash: $both.0, ours: $both.1}
    })
    let different = ($results | append $parsed | where {|r| $r.bash != $r.ours or $r.ours.ended})
    for r in $different { print $"DIFFERENT ($r.what)\n    bash ($r.bash | to nuon)\n    ours ($r.ours | to nuon)" }
    print $"($results | length) cases and ($random) random ones: ($different | length) different"
    if ($different | is-not-empty) { exit 1 }
}
