#!/bin/bash
# Tells the runner whether the running system has the files it was to try out.
# Does not fail, because some tests look for failed units.
where=root
if [[ -e /etc/initrd-release ]]; then where=initrd; fi
report() {
    # Not to the console, where the kernel writes into the middle of a line.
    for port in /sys/class/virtio-ports/*; do
        if [[ $(<"$port/name") == patch-check ]]; then
            echo "$(</proc/sys/kernel/random/boot_id) $where: $*" >"/dev/${port##*/}"
        fi
    done
}

if ! differences=$(sha256sum --check --quiet /usr/share/patch.sha256 2>&1); then
    report "${differences//$'\n'/, }"
    exit
fi
if manager=$(grep '  /usr/lib/systemd/systemd$' /usr/share/patch.sha256); then
    running=$(sha256sum </proc/1/exe)
    if [[ ${running%% *} != "${manager%% *}" ]]; then
        report "PID 1 is $(readlink /proc/1/exe), which is not the one to try out"
        exit
    fi
fi
report ok
