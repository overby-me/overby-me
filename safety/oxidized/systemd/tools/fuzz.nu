#!/usr/bin/env nu
# fuzz.nu --corpus UPSTREAM/test/fuzz [--seconds N] [--seed N] [--output DIR] [NAME...]: runs the targets of crates/fuzz-harness for that
# long each, all of them or those whose name has one of these in it. Prints what each one found, and exits with 1 if that was something.
#
# The compiler counts the branches that the input takes, as cargo-fuzz lets it do, but without nightly: `Target` keeps input that takes a
# new one, in OUTPUT/queue. Input that made a target fail is in OUTPUT. Try it again with $FUZZ_INPUT and the command that is printed.
#
# A crate with targets says in [package.metadata.fuzz] of its Cargo.toml in which of its programs they are, or "lib".

const FLAGS = [
    "-Cpasses=sancov-module"
    "-Cllvm-args=-sanitizer-coverage-level=3"
    "-Cllvm-args=-sanitizer-coverage-inline-8bit-counters"
]
# With --target the flags are not for build scripts and procedural macros, which could not be linked with them.
const TARGET = "x86_64-unknown-linux-gnu"

def main [
    --corpus: path # upstream's test/fuzz
    --seconds: int = 60 # for each target
    --seed: int = 1
    --output: path = "target/fuzz-output"
    ...names: string # parts of the names of targets
] {
    let workspace = (path self | path dirname | path dirname)
    mkdir $output $"($output)/queue"
    let manifest = $"($workspace)/Cargo.toml"
    let places = (
        ^cargo metadata --offline --no-deps --format-version 1 --manifest-path $manifest | from json | get packages
        | each {|p| $p.metadata?.fuzz?.targets? | default [] | each {|t| {package: $p.name, target: $t} } }
        | flatten
    )
    let environment = {
        RUSTFLAGS: ($FLAGS | str join " ")
        FUZZ_CORPUS: ($corpus | path expand)
        FUZZ_OUTPUT: ($output | path expand)
        FUZZ_QUEUE: ($"($output)/queue" | path expand)
        FUZZ_SECONDS: $seconds
        FUZZ_ROUNDS: 1000000000000
        FUZZ_SEED: $seed
    }
    let failed = ($places | each {|place|
        let what = (if $place.target == "lib" { ["--lib"] } else { ["--bin" $place.target] })
        let command = ["test" "--offline" "--manifest-path" $manifest "--profile" "fuzz" "--target" $TARGET "--package" $place.package ...$what "--"]
        let targets = (
            with-env $environment { ^cargo ...$command --ignored --list }
            | lines | parse --regex '^(?<name>.*\bfuzz_\w+): test$' | get name
            | where {|name| ($names | is-empty) or ($names | any {|n| $name | str contains $n }) }
        )
        $targets | where {|name|
            let result = (with-env $environment { ^cargo ...$command --ignored --nocapture "--test-threads=1" --exact $name | complete })
            let found = $"($result.stderr)\n($result.stdout)"
            print ($found | lines | where $it =~ '^test .* \.\.\. fuzz-|^fuzz-.* rounds in|Again with' | str replace --regex '^test \S+ \.\.\. ' '' | str join "\n")
            if $result.exit_code != 0 { print $"  FUZZ_CORPUS=($environment.FUZZ_CORPUS) cargo ($command | str join ' ') --ignored --exact ($name)" }
            $result.exit_code != 0
        }
    } | flatten)
    if ($failed | is-not-empty) { exit 1 }
}
