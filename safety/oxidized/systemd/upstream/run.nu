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

# Wait until a helper has made `file` and written `text` to it. A helper that
# fails to start must not keep us waiting forever.
def wait-for [file: path, text: string] {
    for _ in 1..1200 {
        if ($file | path exists) and ($text == "" or (open --raw $file | decode utf-8 | str contains $text)) { return }
        sleep 50ms
    }
    for log in ["vsock.log" "journal-remote.log"] { if ($log | path exists) { print (open --raw $log | decode utf-8) } }
    error make {msg: $"waited a minute for ($file)"}
}

# Options with which qemu-img takes the ESP, the first partition, of a disk for
# an image of its own.
def esp-of [disk: path] {
    $"driver=raw,offset=1048576,size=1073741824,file.driver=qcow2,file.file.driver=file,file.file.filename=($disk)"
}

# What is left to doubt about the guest running what --patch asks for, in each
# of `systems` (initrd, root) of every boot. ./patch/ is what reports from there,
# a line each time. Half a line counts for nothing.
def patch-doubts [reports: path, boots: list<string>, systems: list<string>] {
    let reports = (open --raw $reports | decode utf-8
        | parse --regex '(?m)^(?<boot>[0-9a-f-]{36}) (?<system>initrd|root): (?<outcome>[^\n]*)\n'
        | update boot {|r| $r.boot | str replace --all "-" "" })
    let differing = ($reports | where outcome != "ok" | each {|r| $"in the ($r.system), ($r.outcome)" })
    # Without a journal, one report will have to do.
    let silent = ($boots | default --empty [""] | enumerate | each {|boot|
        $systems | where {|system| $reports | where {|r| $r.system == $system and $boot.item in ["" $r.boot] } | is-empty }
            | each {|system| $"no report from the ($system) of boot ($boot.index + 1), either it is not patched or it did not get as far as basic.target" }
    } | flatten)
    $differing ++ $silent | uniq
}

# The files of --patch for the initrd: those that replace one of its own, as in an
# initrd built with them, and their libraries. The rest would only cost memory.
def initrd-part [patch: path, initrd: path] {
    let own = (^bash -c 'zstd -dcq "$1" | cpio --quiet -t' bash $initrd | lines)
    let files = (^find $patch -not -type d -printf '%P\n' | lines | sort)
    let programs = ($files | where {|f| $f in $own })
    if $programs == [] { return {files: [], left_out: $files} }
    let libraries = ($files | where {|f| $f not-in $own and ($f starts-with "usr/lib/oxidized/") })
    let needed = ($libraries | where {|library|
        let users = ($programs ++ $libraries | where $it != $library | each {|f| $"($patch)/($f)" })
        (do { ^grep --quiet --text --fixed-strings ($library | path basename) ...$users } | complete | get exit_code) == 0
    })
    {files: ($programs ++ $needed), left_out: ($files | where {|f| $f not-in $programs and $f not-in $needed })}
}

# Adds what makes the guest confirm the files in `tree`.
def seal-patch [tree: path, check: path] {
    # Both can come from the Nix store, where nothing may be written to.
    ^chmod --recursive u+w $tree
    ^cp --recursive $"($check)/." $tree
    ^chmod --recursive u+w $tree
    ^bash -c 'cd "$1"; mkdir -p usr/share; find . -type f -print0 | sort -z | xargs -0 sha256sum | sed "s,  \.,  ," >../patch.sha256; mv ../patch.sha256 usr/share/' bash $tree
}

def main [
    registry: path      # integration-tests.json
    name: string        # the test, e.g. TEST-07-PID1
    out: path           # directory for console.txt and journal.txt
    --systemd: path     # upstream's /usr, for the tools that read the journal
    --source: path      # upstream's source tree, for files the registry names
    --image: path
    --fixtures: path    # what mkosi leaves in its output directory
    --firmware: path    # one directory of OVMF files for each kind of UEFI
    --kernel: path
    --initrd: path
    --root: string      # the UUID of the root partition
    --need-initrd       # the kernel cannot mount the root file system by itself
    --patch-initrd: path  # that copies files into the root file system
    --patch-check: path  # files that make the guest confirm --patch
    --build-uki: path   # makes a unified kernel image of initrds
    --relay-journal: path  # passes its standard input on to shm/journal.sock
    --patch: path       # a tree to copy over the root file system and the initrd first
    --patch-root-only
    --patch-initrd-only
    --match-subtest: string = ""
    --match-testcase: string = ""
    --timeout: int = 0  # seconds, instead of upstream's
    --memory: string = "2048"
    --keep-journal      # even if the test passes
] {
    let test = (open $registry | where name == $name | first)
    let args = (parse-args $test.cmd)
    let timeout = (if $timeout > 0 { $timeout } else { $test.timeout })
    let unit = (last-value $args "unit" $"($name).service")

    let environment = [
        (if $match_subtest != "" { $"Environment=TEST_MATCH_SUBTEST=($match_subtest)" })
        (if $match_testcase != "" { $"Environment=TEST_MATCH_TESTCASE=($match_testcase)" })
        # Upstream fuzzes sanitizer builds only, unless told otherwise.
        "Environment=TEST_RUN_DFUZZER=1"
    ] | compact
    let dropin = ([
        "[Unit]"
        "SuccessAction=exit"
        "SuccessActionExitStatus=123"
        "FailureAction=exit"
        ""
        "[Service]"
        "StandardOutput=journal+console"
    ] ++ $environment ++ [""] | str join "\n")
    # Nobody is there to repair a system that ends up in emergency mode.
    let emergency_exit = ([
        "[Unit]"
        "DefaultDependencies=no"
        "Conflicts=shutdown.target rescue.service"
        "Before=shutdown.target rescue.service"
        "FailureAction=exit"
        ""
        "[Service]"
        "ExecStart=false"
        ""
    ] | str join "\n")

    # The guest reports its exit status over AF_VSOCK, as sd_notify() messages,
    # and forwards its journal there. Use the kernel's device for it as mkosi
    # does. In the sandbox of a Nix build there is none, so one in user space has
    # to do. All VMs of the host share port numbers and context IDs.
    let kernel_vsock = ("/dev/vhost-vsock" | path exists)
    let notify_port = (1024 + 2 * $nu.pid)
    let journal_port = ($notify_port + 1)
    # Below that are the well-known ones.
    let guest_cid = ($nu.pid + 3)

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
        ["vmm.notify_socket" ($"vsock-stream:2:($notify_port)" | into binary)]
        ["journal.forward_to_socket" ($"vsock-stream:2:($journal_port)" | into binary)]
        # [Runtime] Credentials= of mkosi.conf
        ["tty.serial.hvc0.agetty.autologin" ("root" | into binary)]
        ["tty.serial.hvc0.login.noauth" ("yes" | into binary)]
        ["tty.console.agetty.autologin" ("root" | into binary)]
        ["tty.console.login.noauth" ("yes" | into binary)]
        ["tty.virtual.tty1.agetty.autologin" ("root" | into binary)]
        ["tty.virtual.tty1.login.noauth" ("yes" | into binary)]
        # Upstream's defaults for them, see finalize_credentials() of mkosi.
        ["firstboot.locale" ("C.UTF-8" | into binary)]
        ["firstboot.timezone" ("UTC" | into binary)]
        ["journal.storage" (last-value $args "storage" "volatile" | into binary)]
        ["systemd.extra-unit.emergency-exit.service" ($emergency_exit | into binary)]
        ["systemd.unit-dropin.emergency.target" ("[Unit]\nWants=emergency-exit.service\n" | into binary)]
        [$"systemd.unit-dropin.($unit)" ($dropin | into binary)]
    ] ++ $common ++ $registered)
    let smbios = ($credentials | enumerate | each {|c|
        let file = $"credential.($c.index)"
        $"io.systemd.credential.binary:($c.item.name)=($c.item.value | encode base64)" | save --raw --force $file
        ["-smbios" $"type=11,path=($file)"]
    } | flatten)

    let cmdline = ([
        # Kernel messages from before virtio_console is up.
        "earlyprintk=ttyS0" "console=ttyS0" "console=hvc0"
        "systemd.wants=network.target" "SYSTEMD_SULOGIN_FORCE=1"
        "module_blacklist=vmw_vmci"
        "systemd.hostname=H"
        $"SYSTEMD_UNIT_PATH=/usr/lib/systemd/tests/testdata/($name).units:/usr/lib/systemd/tests/testdata/units:"
        $"systemd.unit=($unit)"
        "systemd.mask=systemd-networkd-wait-online.service"
        "systemd.mask=serial-getty@.service"
        "systemd.show_status=error" "systemd.crash_shell=0"
        "systemd.crash_action=poweroff" "loglevel=6"
    ] ++ ($args | where key == "kernel-command-line-extra" | get value) | str join " ")

    # finalize_firmware() of mkosi: UEFI with Secure Boot where a test leaves it
    # the choice. The "linux" kinds are booted directly.
    let firmware_kind = (match (last-value $args "firmware" "auto") {
        "auto" => "uefi-secure-boot"
        # Upstream's wrapper does this for all distributions but Fedora Rawhide and Arch Linux.
        "linux-noinitrd" if $need_initrd => "linux"
        $kind => $kind
    })
    let secure_boot = ($firmware_kind == "uefi-secure-boot")
    let uefi = ($firmware_kind | str starts-with "uefi")

    ^qemu-img create -q -f qcow2 -b $image -F qcow2 disk.qcow2
    let for_initrd = (if $patch == null or $patch_root_only or $firmware_kind == "linux-noinitrd" { null } else {
        initrd-part $patch $initrd
    })
    let patched = (if $patch == null { [] } else {
        ["initrd" "root"] | where {|system| match $system {
            "initrd" => ($for_initrd != null and $for_initrd.files != [])
            "root" => (not $patch_initrd_only)
        } }
    })
    if $patch != null and $patched == [] { error make {msg: $"($name) has no initrd, or none with a file of ($patch)"} }
    if "root" in $patched {
        ^cp --recursive --preserve=mode $patch tree
        seal-patch tree $patch_check
        # Not a file system, since kernels differ in which ones they have built in.
        # It leaves the mode of the root directory alone.
        ^bash -c 'cd tree; find . -mindepth 1 -maxdepth 1 -print0 | tar --create --owner=0 --group=0 --null --files-from - --file ../patch.tar'
        ^setpriv --pdeathsig TERM timeout 60 setpriv --pdeathsig TERM qemu-kvm -nodefaults -no-user-config -display none -machine q35,accel=kvm -cpu host -m 512 -no-reboot ...[
            "-kernel" $kernel "-initrd" $patch_initrd "-append" "console=ttyS0 quiet panic=-1" "-serial" "stdio"
            "-drive" "file=disk.qcow2,if=none,id=disk,cache=unsafe" "-device" "virtio-blk-pci,drive=disk"
            "-drive" "file=patch.tar,if=none,id=patch,format=raw,readonly=on" "-device" "virtio-blk-pci,drive=patch"
        ] | save --raw --force $"($out)/patch.txt"
        if not (open --raw $"($out)/patch.txt" | str contains "patched the image") {
            error make {msg: $"could not apply ($patch), see ($out)/patch.txt"}
        }
    }
    if "initrd" in $patched {
        mkdir tree-initrd
        $for_initrd.files | to text | ^bash -c 'cd "$1"; cpio --quiet -pdm "$2"' bash $patch $"($env.PWD)/tree-initrd"
        seal-patch tree-initrd $patch_check
        # The kernel unpacks one archive over the other. Our programs have much in
        # common, which takes a large window to see. Its limit is 27.
        ^bash -c '(cd tree-initrd; find . -mindepth 1 -print0 | sort -z | cpio --quiet -o -H newc -R +0:+0 --null) | zstd -q -9 --long=27 -T0 >patch.cpio.zst'
        if $uefi {
            ^qemu-img convert --image-opts (esp-of $image) -O raw esp.raw
            let uki = (^mdir -b -i esp.raw ::/EFI/Linux | lines | where {|file| $file ends-with ".efi" } | first)
            ^$build_uki uki.efi $initrd patch.cpio.zst out+err> $"($out)/uki.txt"
            ^mcopy -o -i esp.raw uki.efi $uki
            ^qemu-img convert -n -f raw esp.raw --target-image-opts (esp-of disk.qcow2)
        } else {
            ^bash -c 'cp "$1" initrd; chmod u+w initrd; truncate --size=%4 initrd; cat patch.cpio.zst >>initrd' bash $initrd
        }
    }

    let boot = (if $uefi {
        ^install -m 0644 $"($firmware)/($firmware_kind)/OVMF_VARS.fd" vars.fd
        $"io.systemd.stub.kernel-cmdline-extra=($cmdline)" | save --raw cmdline.stub
        $"io.systemd.boot.kernel-cmdline-extra=($cmdline)" | save --raw cmdline.boot
        [
            "-drive" $"if=pflash,format=raw,readonly=on,file=($firmware)/($firmware_kind)/OVMF_CODE.fd"
            "-drive" "if=pflash,format=raw,file=vars.fd"
            "-smbios" "type=11,path=cmdline.stub" "-smbios" "type=11,path=cmdline.boot"
        ] ++ (if $secure_boot {
            ["-global" "ICH9-LPC.disable_s3=1" "-global" "driver=cfi.pflash01,property=secure,value=on"]
        } else { [] })
    } else {
        let built_in = (open --raw $"($fixtures)/cmdline" | str trim)
        ["-kernel" $kernel "-append" $"root=PARTUUID=($root) ($built_in) ($cmdline)"] ++ (
            if $firmware_kind == "linux-noinitrd" { [] } else { ["-initrd" (if "initrd" in $patched { "initrd" } else { $initrd })] })
    })

    # mkosi's --drive=ID:SIZE[:DIRECTORY[:OPTIONS[:FILE-ID]]]. The paths of a
    # multipath device are drives with the same file.
    let drives = ($args | where key == "drive" | get value | each {|d|
        let f = ($d | split row ":")
        let file = $"drive-($f | get --optional 4 | default $f.0).raw"
        ^truncate --size $f.1 $file
        let options = ($f | get --optional 3 | default "")
        ["-drive" $"id=($f.0),if=none,format=raw,cache=unsafe,discard=on,file=($file),file.locking=off(if $options != '' { $',($options)' })"]
    } | flatten)
    let extra = ($args | where key == "qemu-args" | get value | each {|a|
        shell-words $a | each {|w|
            if ($w | str contains "keydev.raw") { ^install -m 0644 $"($fixtures)/keydev.raw" keydev.raw }
            $w | str replace --regex 'file=[^,]*/keydev.raw' 'file=keydev.raw'
        }
    } | flatten)

    let runtime_size = (last-value $args "runtime-size" "")
    if $runtime_size != "" { ^qemu-img resize -q disk.qcow2 $runtime_size }

    let vsock = (if $kernel_vsock {
        {
            device: ["-device" $"vhost-vsock-pci,guest-cid=($guest_cid)"]
            command: ["true"]
            # By default socat ends a connection some time before it closes it.
            # The guest always connects from the same port, and in between the
            # kernel refuses it. That can cost us the exit status.
            notify: [$"VSOCK-LISTEN:($notify_port),fork,end-close"]
            journal: $"VSOCK-LISTEN:($journal_port),fork,end-close"
            sockets: []
        }
    } else {
        # A connection to a port of the host arrives at vsock_PORT. The sender
        # of a message waits for us to close it, but the device does not pass on
        # that it has finished writing, hence the inactivity timeout. It also
        # drops packets that the guest spreads over several descriptors, as
        # Linux does from 32K on, so do not let it send any.
        {
            device: ["-chardev" "socket,id=vsock,path=vhost.sock" "-device" "vhost-user-vsock-pci,chardev=vsock"]
            command: ["vhost-device-vsock" "--vm" $"guest-cid=($guest_cid),socket=vhost.sock,uds-path=vsock,tx-buffer-size=28672"]
            notify: ["-T" "0.02" $"UNIX-LISTEN:vsock_($notify_port),fork"]
            journal: $"UNIX-LISTEN:vsock_($journal_port),fork"
            sockets: ["vhost.sock" $"vsock_($notify_port)" $"vsock_($journal_port)"]
        }
    })
    let journal = $"($out)/journal"
    rm --recursive --force $journal
    mkdir $journal
    # With setpriv, the kernel ends what we start when we get killed.
    job spawn { ^setpriv --pdeathsig TERM ...$vsock.command out+err> vsock.log } | ignore
    # The guest waits for us to take its messages, its journal and its console.
    # When the disk is busy, that would hold it up for seconds, so nothing may
    # stand between them and the memory: shm/ is a tmpfs, relay a buffer.
    job spawn { ^setpriv --pdeathsig TERM socat -u ...$vsock.notify - out> shm/notify.txt err> /dev/null } | ignore
    job spawn { ^setpriv --pdeathsig TERM socat -u $vsock.journal $"EXEC:($relay_journal)" out+err> /dev/null } | ignore
    job spawn {
        (^setpriv --pdeathsig TERM bash -c 'echo $$ >journal-remote.pid; exec "$@"' bash
            $"($systemd)/lib/systemd/systemd-journal-remote" --split-mode=none $"--output=($journal)/($name).journal"
            $"--listen-raw=("shm" | path expand)/journal.sock" out+err> journal-remote.log)
    } | ignore
    let tpm = (if ($args | any {|a| $a.key == "tpm" }) {
        mkdir tpm
        (^swtpm_setup --tpm2 --tpmstate tpm --pcr-banks sha256 --config /dev/null
            --profile-name=custom --profile-remove-disabled=check out+err> /dev/null)
        job spawn { ^setpriv --pdeathsig TERM swtpm socket --tpm2 --tpmstate dir=tpm --ctrl type=unixio,path=tpm/sock out+err> /dev/null } | ignore
        ["-chardev" "socket,id=chrtpm,path=tpm/sock" "-tpmdev" "emulator,id=tpm0,chardev=chrtpm" "-device" "tpm-tis,tpmdev=tpm0"]
    } else { [] })
    for socket in ($vsock.sockets ++ (if $tpm != [] { ["tpm/sock"] } else { [] })) {
        wait-for $socket ""
    }
    wait-for "journal-remote.log" "Listening on"

    let qemu = ([
        "-nodefaults" "-no-user-config" "-display" "none"
        "-machine" $"q35,accel=kvm,smm=(if $secure_boot { 'on' } else { 'off' }),hpet=off,memory-backend=ram"
        "-cpu" "host" "-smp" "2" "-m" $memory
        "-object" $"memory-backend-memfd,id=ram,size=($memory)M,share=on"
        "-object" "rng-random,filename=/dev/urandom,id=rng0" "-device" "virtio-rng-pci,rng=rng0"
        "-drive" "file=disk.qcow2,if=none,id=disk,cache=unsafe,discard=unmap" "-device" "virtio-blk-pci,drive=disk,bootindex=1"
        "-serial" "file:shm/serial.txt"
        "-device" "virtio-serial"
        "-chardev" "stdio,id=console,signal=off" "-device" "virtconsole,chardev=console"
    ] ++ (if $patched == [] { [] } else {
        ["-chardev" $"file,id=patch-check,path=shm/patch-check.txt" "-device" "virtserialport,chardev=patch-check,name=patch-check"]
    }) ++ $vsock.device ++ $boot ++ $smbios ++ $drives ++ $extra ++ $tpm)

    # The guest powers itself off once the unit finishes, so running into the
    # timeout means that it hung. A panicking kernel would reboot forever.
    let watch = r#'{ print; fflush() } /Kernel panic - not syncing/ { system("sleep 1; kill $(cat qemu.pid)") }'#
    try {
        "" | ^setpriv --pdeathsig TERM timeout --foreground $timeout setpriv --pdeathsig TERM qemu-kvm -pidfile qemu.pid ...$qemu o+e>| ^gawk $watch | ^relay 64 shm/held-up.console | ^tee $"($out)/console.txt"
    } catch { null }

    # What is still in flight, for up to ten minutes.
    sleep 200ms
    for _ in 1..12000 {
        if (glob shm/journal.[0-9]* | is-empty) { break }
        sleep 50ms
    }
    try { ^timeout 60 bash -c 'kill $(<journal-remote.pid); while kill -0 $(<journal-remote.pid); do sleep 0.05; done' out+err> /dev/null }
    # A job may end by itself before its turn comes.
    job list | get id | each {|id| try { job kill $id } }

    # Like upstream, judge by the exit status and by whether anything crashed.
    # The result of the unit only serves to tell a failed test from a failed
    # shutdown.
    let status = (if ("shm/notify.txt" | path exists) {
        # Messages follow each other without a separator.
        open --raw shm/notify.txt | parse --regex 'EXIT_STATUS=(?<status>[0-9]+)' | get status | prepend "" | last
    } else { "" })
    let reported = (^$"($systemd)/bin/journalctl" $"--directory=($journal)" --quiet --output=cat --output-fields=UNIT_RESULT _PID=1 $"UNIT=($unit)"
        | lines | where {|l| $l != "" } | each {|l| $"; the unit failed with result '($l)'" } | last 1 | str join)
    let expected = (last-value $args "exit-code" "123")
    let ignored = (last-value $args "coredump-exclude-regex" "")
    # Prints nothing and exits with an error if there are none.
    let coredumps = (do { ^$"($systemd)/bin/coredumpctl" $"--directory=($journal)" --json=short --quiet } | complete | get stdout)
    let crashes = (if ($coredumps | is-empty) { [] } else { $coredumps | from json }
        | where {|c| $ignored == "" or $c.exe !~ $ignored })
    let boots = (do { ^$"($systemd)/bin/journalctl" $"--directory=($journal)" --quiet --list-boots --output=json } | complete | get stdout)
    let doubts = (if ($patched | is-empty) { [] } else {
        patch-doubts shm/patch-check.txt (if ($boots | is-empty) { [] } else { $boots | from json | get boot_id }) $patched
    })
    # TEST-02-UNITTESTS takes a program that cannot be started for one that skips itself.
    let unstartable = (do { ^$"($systemd)/bin/journalctl" $"--directory=($journal)" --quiet --output=cat --unit=test-* "--grep=error while loading shared libraries" } | complete | get stdout | lines)
    let held_up = (glob shm/held-up.* | each {|f| open --raw $f | into int } | append 0 | math sum)
    let trouble = (if $held_up > 0 { [$"the guest had to wait ($held_up) ms for us to take its output"] } else { [] }) ++ (
        if (glob shm/journal.[0-9]* | append (glob shm/lost.*) | is-not-empty) { ["the end of the journal is missing"] } else { [] })
    let result = (if ($doubts | is-not-empty) { "patch-missing" } else if ($crashes ++ $unstartable | is-not-empty) { "failed" } else if $status == $expected { "success" } else if $status == "77" { "skipped" } else if $trouble != [] { "host-too-slow" } else { "failed" })

    if $result != "success" or $keep_journal {
        ^$"($systemd)/bin/journalctl" $"--directory=($journal)" --output=short-monotonic --no-hostname --quiet o> $"($out)/journal.txt"
    }
    let reason = (if $status != "77" { [] } else {
        ^$"($systemd)/bin/journalctl" $"--directory=($journal)" --quiet --output=cat --lines=5 $"_SYSTEMD_UNIT=($unit)" _TRANSPORT=stdout | lines
    })
    if not $keep_journal { rm --recursive --force $journal }

    print $"exit status '($status)', expected ($expected)($reported)"
    for line in $trouble { print $"host: ($line)" }
    for line in $reason { print $"skipped: ($line)" }
    for c in $crashes { print $"crashed: ($c.exe) with signal ($c.sig)" }
    for line in ($unstartable | first 5) { print $"not started: ($line)" }
    if $for_initrd != null and $for_initrd.left_out != [] {
        let consequence = (if $for_initrd.files == [] { "is not patched" } else { "is patched without them" })
        print $"patch: the initrd ($consequence), it has no ($for_initrd.left_out | first 5 | str join ', '), ($for_initrd.left_out | length) in all"
    }
    for doubt in $doubts { print $"patch: ($doubt)" }
    if $patch != null and ($doubts | is-empty) { print $"patch: confirmed by the ($patched | str join ' and the ')" }
    print $"result of ($name): ($result)"
    if $result == "success" { return }

    print "=== end of the guest's journal ==="
    if (ls $"($out)/journal.txt" | first | get size) > 0b {
        ^tail -n 400 $"($out)/journal.txt"
    } else {
        ^tail -n 200 shm/serial.txt
    }
    exit (if $result == "skipped" { 77 } else { 1 })
}
