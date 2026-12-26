#!/usr/bin/env nu
# Boot the test image into one of upstream's TEST-*.service units and report its
# result. Interprets the arguments upstream registered the test with, as
# test/integration-tests/integration-test-wrapper.py and mkosi would.

# Split a string into words the way a shell does.
def shell-words [text: string] {
    ^bash -c $"set -f; printf '%s\\0' ($text)" | split row (char nul) | where {|w| $w != "" }
}

# Collect repeated and single options: "--x y" and "--x=y" both become {x, y}.
def parse-args [args: list<string>] {
    const flags = [--vm --rtc --tpm --slow --skip --suppress-sync --vm-images --]
    mut out = []
    mut i = 0
    while $i < ($args | length) {
        let arg = ($args | get $i)
        if $arg in $flags {
            $out ++= [{key: ($arg | str trim --left --char "-"), value: "yes"}]
        } else if ($arg | str contains "=") {
            let parts = ($arg | split row --number 2 "=")
            $out ++= [{key: ($parts.0 | str trim --left --char "-"), value: $parts.1}]
        } else {
            $i += 1
            $out ++= [{key: ($arg | str trim --left --char "-"), value: ($args | get --optional $i | default "")}]
        }
        $i += 1
    }
    $out
}

def last-value [parsed: table, key: string, fallback: string] {
    $parsed | where key == $key | get value | append $fallback | first
}

def main [
    registry: path      # integration-tests.json
    name: string        # the test, e.g. TEST-07-PID1
    out: path           # directory for console.txt and journal.txt
    --source: path      # upstream's source tree, for files the registry names
    --image: path
    --store: path
    --fixtures: path    # what mkosi leaves in its output directory
    --kernel: path
    --initrd: path      # with systemd in it, for tests that ask for one
    --mount-initrd: path  # that only mounts the root file system
    --patch: path       # a tree to copy over the root file system first
    --match-subtest: string = ""
    --match-testcase: string = ""
    --timeout: int = 0  # seconds, instead of upstream's
    --memory: string = "2048"
] {
    let test = (open $registry | where name == $name | first)
    let args = (parse-args $test.cmd)
    let timeout = (if $timeout > 0 { $timeout } else { $test.timeout })
    let unit = (last-value $args "unit" $"($name).service")

    let environment = [
        (if $match_subtest != "" { $"Environment=TEST_MATCH_SUBTEST=($match_subtest)" })
        (if $match_testcase != "" { $"Environment=TEST_MATCH_TESTCASE=($match_testcase)" })
    ] | compact
    let dropin = ([
        "[Unit]"
        "SuccessAction=exit"
        "SuccessActionExitStatus=123"
        "FailureAction=exit"
        ""
        "[Service]"
        "StandardOutput=journal+console"
        "ExecStopPost=-/usr/lib/systemd/test-report.sh"
    ] ++ $environment ++ [""] | str join "\n")

    # A credential is NAME=VALUE with a shell-quoted value, or a file whose
    # name is the credential's.
    let registered = ($args | where key == "credential" | get value | each {|c|
        if ($c | str starts-with "/") {
            let file = ($c | str replace --regex '^.*/build/\.\./' $"($source)/")
            {name: ($file | path basename), value: (open --raw $file | into binary)}
        } else {
            let parts = ($c | split row --number 2 "=")
            {name: $parts.0, value: (shell-words $parts.1 | str join " " | into binary)}
        }
    })
    # mkosi passes the contents of this directory along by itself.
    let common = (ls $"($source)/mkosi/mkosi.credentials" | get name | each {|file|
        {name: ($file | path basename), value: (open --raw $file | into binary)}
    })
    let credentials = ([
        [name value];
        ["vmm.notify_socket" ("vsock-stream:2:1234" | into binary)]
        # [Runtime] Credentials= of mkosi.conf
        ["tty.serial.hvc0.agetty.autologin" ("root" | into binary)]
        ["tty.serial.hvc0.login.noauth" ("yes" | into binary)]
        ["tty.console.agetty.autologin" ("root" | into binary)]
        ["tty.console.login.noauth" ("yes" | into binary)]
        ["tty.virtual.tty1.agetty.autologin" ("root" | into binary)]
        ["tty.virtual.tty1.login.noauth" ("yes" | into binary)]
        ["journal.storage" (last-value $args "storage" "volatile" | into binary)]
        [$"systemd.unit-dropin.($unit)" ($dropin | into binary)]
    ] ++ $common ++ $registered)
    let smbios = ($credentials | enumerate | each {|c|
        let file = $"credential.($c.index)"
        $"io.systemd.credential.binary:($c.item.name)=($c.item.value | encode base64)" | save --raw --force $file
        ["-smbios" $"type=11,path=($file)"]
    } | flatten)

    # Upstream boots straight from the disk where a test allows it.
    let with_initrd = (last-value $args "firmware" "auto") != "linux-noinitrd"
    let cmdline = ([
        # Kernel messages from before virtio_console is up.
        "earlyprintk=ttyS0" "console=ttyS0" "console=hvc0"
        "root=PARTUUID=5f1a6ea1-4ba8-4c1b-9b4d-0f5b6e0b0a11"
        "rw" "systemd.log_level=debug,console:info" "systemd.log_ratelimit_kmsg=0"
        "printk.devkmsg=on" "selinux=0" "systemd.early_core_pattern=/core"
        "systemd.firstboot=no" "raid=noautodetect" "oops=panic" "panic=-1"
        "softlockup_panic=1" "psi=1" "mitigations=off"
        "systemd.hostname=H"
        $"SYSTEMD_UNIT_PATH=/usr/lib/systemd/tests/testdata/($name).units:/usr/lib/systemd/tests/testdata/units:"
        $"systemd.unit=($unit)"
        "systemd.mask=systemd-networkd-wait-online.service"
        "systemd.mask=serial-getty@.service"
        "systemd.show_status=error" "systemd.crash_shell=0"
        "systemd.crash_action=poweroff" "loglevel=6"
    ] ++ ($args | where key == "kernel-command-line-extra" | get value) | str join " ")

    # mkosi's --drive=ID:SIZE[:DIRECTORY[:OPTIONS]]
    let drives = ($args | where key == "drive" | get value | each {|d|
        let f = ($d | split row ":")
        ^truncate --size $f.1 $"($f.0).raw"
        let options = ($f | get --optional 3 | default "")
        ["-drive" $"id=($f.0),if=none,format=raw,cache=unsafe,discard=on,file=($f.0).raw(if $options != '' { $',($options)' })"]
    } | flatten)
    let extra = ($args | where key == "qemu-args" | get value | each {|a|
        shell-words $a | each {|w|
            if ($w | str contains "keydev.raw") { ^install -m 0644 $"($fixtures)/share/keydev.raw" keydev.raw }
            $w | str replace --regex 'file=[^,]*/keydev.raw' 'file=keydev.raw'
        }
    } | flatten)

    let tpm = (if ($args | any {|a| $a.key == "tpm" }) {
        mkdir tpm
        ^swtpm_setup --tpm2 --tpmstate tpm --pcr-banks sha256 --config /dev/null out+err> /dev/null
        ^swtpm socket --tpm2 --daemon --tpmstate dir=tpm --ctrl type=unixio,path=tpm/sock --flags startup-clear
        ["-chardev" "socket,id=chrtpm,path=tpm/sock" "-tpmdev" "emulator,id=tpm0,chardev=chrtpm" "-device" "tpm-tis,tpmdev=tpm0"]
    } else { [] })

    ^qemu-img create -q -f qcow2 -b $image -F qcow2 disk.qcow2
    let runtime_size = (last-value $args "runtime-size" "")
    if $runtime_size != "" { ^qemu-img resize -q disk.qcow2 $runtime_size }

    # The guest reports its exit status over AF_VSOCK, as sd_notify() messages.
    # A connection to port 1234 of the host arrives at vsock_1234. The sender
    # waits for us to close it, but the device does not pass on that it has
    # finished writing, hence the inactivity timeout.
    let vsock = job spawn { ^vhost-device-vsock --vm "guest-cid=3,socket=vhost.sock,uds-path=vsock" out+err> vsock.log }
    let notify = job spawn { ^socat -u -T 0.02 UNIX-LISTEN:vsock_1234,fork OPEN:notify.txt,creat,append out+err> /dev/null }
    while not (["vhost.sock" "vsock_1234"] | all {|s| $s | path exists }) { sleep 50ms }

    let patch_drive = (if $patch != null {
        ^mkfs.erofs --quiet --all-root patch.erofs $patch
        ["-drive" "file=patch.erofs,if=none,id=patch,format=raw,readonly=on" "-device" "virtio-blk-pci,drive=patch,serial=patch"]
    } else { [] })

    let qemu = ([
        "-nodefaults" "-no-user-config" "-display" "none"
        "-machine" "q35,accel=kvm,smm=off,memory-backend=ram" "-cpu" "host" "-smp" "2" "-m" $memory
        "-object" $"memory-backend-memfd,id=ram,size=($memory)M,share=on"
        "-chardev" "socket,id=vsock,path=vhost.sock" "-device" "vhost-user-vsock-pci,chardev=vsock"
        "-object" "rng-random,filename=/dev/urandom,id=rng0" "-device" "virtio-rng-pci,rng=rng0"
        "-kernel" $kernel "-initrd" (if $with_initrd { $initrd } else { $mount_initrd }) "-append" $cmdline
        "-drive" "file=disk.qcow2,if=none,id=disk,cache=unsafe,discard=unmap" "-device" "virtio-blk-pci,drive=disk"
        "-drive" $"file=($store),if=none,id=store,format=raw,readonly=on" "-device" "virtio-blk-pci,drive=store,serial=store"
        "-serial" $"file:($out)/serial.txt"
        "-device" "virtio-serial"
        "-chardev" "stdio,id=console,signal=off" "-device" "virtconsole,chardev=console"
        "-chardev" $"file,id=journal,path=($out)/journal.txt" "-device" "virtconsole,chardev=journal"
    ] ++ $smbios ++ $patch_drive ++ $drives ++ $extra ++ $tpm)

    # The guest powers itself off once the unit finishes, so running into the
    # timeout means that it hung. A panicking kernel would reboot forever.
    let watch = r#'{ print; fflush() } /Kernel panic - not syncing/ { system("sleep 1; kill $(cat qemu.pid)") }'#
    try {
        "" | ^timeout --foreground $timeout qemu-kvm -pidfile qemu.pid ...$qemu o+e>| ^gawk $watch | ^tee $"($out)/console.txt"
    } catch { null }

    job kill $vsock
    job kill $notify

    # Upstream judges by the exit status alone. What the unit itself reported
    # only serves to tell a failed test from a failed shutdown.
    let status = (if ("notify.txt" | path exists) {
        # Messages follow each other without a separator.
        open --raw notify.txt | parse --regex 'EXIT_STATUS=(?<status>[0-9]+)' | get status | prepend "" | last
    } else { "" })
    let reported = (^gawk 'match($0, /TEST-RESULT: ([a-z-]+)/, m) { r = m[1] } END { print r ? r : "none" }' $"($out)/console.txt" | str trim)
    let expected = (last-value $args "exit-code" "123")
    let result = (if $status == $expected { "success" } else if $status == "77" { "skipped" } else { "failed" })
    print $"exit status '($status)', expected ($expected); the unit reported '($reported)'"
    print $"result of ($name): ($result)"
    if $result == "success" { return }

    print "=== end of the guest's journal ==="
    let journal = $"($out)/journal.txt"
    if ($journal | path exists) and (ls $journal | first | get size) > 0b {
        ^tail -n 400 $journal
    } else {
        ^tail -n 200 $"($out)/serial.txt"
    }
    exit (if $result == "skipped" { 77 } else { 1 })
}
