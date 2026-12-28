#!/usr/bin/env nu
# run.nu [TEST...]: run the tests that nixpkgs has for its systemd with our package, all of them by default. One at a time, each
# evaluated in a process of its own: all in one take 15 GB. Prints a table, and exits with 1 if one of them did not pass.
#
# Takes about an hour and leaves some 60 GB of disk images in the store, for `nix store gc`.

def main [
    ...tests: string
    --flake: string = "."      # the flake with our package
    --upstream                 # the systemd of nixpkgs instead, for comparison
    --memory: string = "12G"   # for an evaluation. switchTest needs that much, the others up to 3 GB
    --logs: path = "nixos-test-logs"
] {
    let set = $"($flake)#oxidized-systemd.(if $upstream { 'upstream.' } else { '' })nixosTests"
    let known = (^nix eval --json $set --apply builtins.attrNames | from json)
    let unknown = ($tests | where $it not-in $known)
    if ($unknown | is-not-empty) {
        error make --unspanned {msg: $"no such test: ($unknown | str join ', ')"}
    }

    mkdir $logs
    let results = (
        if ($tests | is-empty) { $known } else { $tests }
        | each {|test|
            let start = (date now)
            let log = ($logs | path join $"($test).log")
            let passed = (
                try {
                    (
                        ^systemd-run --user --scope --quiet $"--property=MemoryMax=($memory)" --property=MemorySwapMax=0
                            nix build --no-link --print-build-logs --max-jobs 1 $"($set).($test)" o+e> $log
                    )
                    true
                } catch { false }
            )
            let result = {test: $test, passed: $passed, time: ((date now) - $start), log: $log}
            print $"($test): (if $passed { 'passed' } else { $'FAILED, see ($log)' })"
            $result
        }
    )
    print ($results | table --expand)
    let failed = ($results | where not passed | length)
    print $"($results | length) tests, ($failed) failed"
    if $failed > 0 { exit 1 }
}
