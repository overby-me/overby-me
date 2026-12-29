#!/usr/bin/env nu
# faults.nu [--boot N]: what somebody who tries oxidized-systemd on a real machine should look at, of one boot. It only reads.
#
# Crashes are those of our programs only. Units and messages are those of the whole system: compare them with a boot of upstream's.
def main [--boot (-b): int = 0] {
    let journal = {|...args: string| ^journalctl --no-pager --output=json $"--boot=($boot)" ...$args | lines | each { from json } }
    let init = (do $journal "_PID=1" "--lines=1" | get 0?._EXE? | default "")
    print $"PID 1 of this boot: ($init)"
    if "oxidized-systemd" not-in $init { print "This was a boot with upstream's." }

    let crashes = (do $journal "MESSAGE_ID=fc2e22bc6ee647b6b90729ab34a250b1" | where {|e| "oxidized-systemd" in ($e.COREDUMP_EXE? | default "") }
        | select COREDUMP_TIMESTAMP? COREDUMP_UNIT? COREDUMP_EXE? COREDUMP_SIGNAL_NAME?)
    let failed = (do $journal "MESSAGE_ID=d9b373ed55a64feb8242e02dbe79a49c" | get UNIT? | compact | uniq --count | rename unit times)
    let watchdog = (do $journal "--grep=Watchdog timeout|Freezing execution|Assertion .* failed" | get MESSAGE | uniq --count | rename message times)
    let messages = (do $journal "--priority=err" | where {|e| ($e.SYSLOG_IDENTIFIER? | default "") starts-with "systemd" }
        | each {|e| $"($e.SYSLOG_IDENTIFIER): ($e.MESSAGE? | default '')" } | uniq --count | sort-by count --reverse | rename message times)

    for part in [[title table]; ["Crashed programs" $crashes] ["Failed units" $failed] ["Hangs and internal errors" $watchdog] ["Errors that programs of systemd have logged" $messages]] {
        print $"\n($part.title): ($part.table | length)"
        if ($part.table | is-not-empty) { print ($part.table | table --expand) }
    }
}
