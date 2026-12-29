#!/usr/bin/env nu
# daemon.nu ROOT PROGRAM CONFIGURATION PLACE: starts systemd-networkd or systemd-resolved with the files of a directory at PLACE below /run,
# for as long as it takes to read them, and prints what it says about them. For resolved also what it has made of them.
#
# Only for a virtual machine, as root: the files make the kernel load modules. It runs itself again in namespaces for the network and mounts.

const SELF = (path self)

def main [root: path, program: string, configuration: path, place: string, --inside] {
    if not $inside {
        # Otherwise all namespaces have the tunnel devices of the modules that networkd's files load, and upstream shows links in any order.
        ^sysctl --quiet --write net.core.fb_tunnels_only_for_init_net=2
        ^unshare --net --mount $nu.current-exe --no-config-file $SELF --inside $root $program $configuration $place
        return
    }
    # Neither the other daemons nor the bus. The programs of NixOS are in /run as well.
    for d in [/run/systemd /run/dbus] { ^mount -t tmpfs -o "mode=0755" tmpfs $d }
    mkdir $"/run/($place)"
    ^cp --recursive --no-preserve=ownership $"($configuration)/." $"/run/($place)/"
    ^chmod --recursive "u=rwX,go=rX" $"/run/($place)"
    let network = ($program == "systemd-networkd")
    let user = (if $network { "systemd-network" } else { "systemd-resolve" })
    let directory = (if $network { "/run/systemd/netif" } else { "/run/systemd/resolve" })
    mkdir $directory
    if $network { mkdir $"($directory)/links" $"($directory)/leases" $"($directory)/lldp" }
    ^chown --recursive $"($user):($user)" $directory
    # resolved refuses it if others may write there.
    ^chmod --recursive 0755 $directory
    ^ip link set lo up

    let log = "/run/systemd/log"
    let daemon = (job spawn {
        with-env {SYSTEMD_LOG_TARGET: "console", SYSTEMD_LOG_LEVEL: "info", SYSTEMD_LOG_COLOR: "0"} { ^$"($root)/usr/lib/systemd/($program)" o+e> $log }
    })
    let socket = (if $network { "/run/systemd/netif/io.systemd.Network" } else { "/run/systemd/resolve/io.systemd.Resolve" })
    for _ in 0..<100 { if ($socket | path exists) { break }; sleep 50ms }
    if not $network {
        let answer = (^/usr/bin/varlinkctl call $socket io.systemd.Resolve.DumpDNSConfiguration "{}" | complete)
        print $answer.stdout $answer.stderr
    } else { sleep 1sec }
    try { job kill $daemon } catch {
        print --stderr "The daemon has ended:" (open --raw $log)
        exit 1
    }
    open --raw $log | decode "iso-8859-1" | lines | where $it =~ $"/run/($place)" | each {|l| print $l } | ignore
}
