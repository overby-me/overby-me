# A computer for ./compare.nu: makes its disks, runs it in QEMU, presses keys, and collects what it says.
#
# Its firmware is OVMF with Secure Boot, which hangs now and then without `smm=on` and all that belongs to it, with a TPM above all.

const MIB = 1024 * 1024
const ESP = "C12A7328-F81F-11D2-BA4B-00A0C93EC93B"
const XBOOTLDR = "BC13C2FF-59E6-4262-A352-B275FD6F7172"

# A disk with a GPT and file systems whose IDs are always the same. A partition has a type, a size in MiB, a number for its UUID, and files:
# a record of names and contents, where null is a directory.
def make-disk [path: path, partitions: list<record>, sector: int = 512, read_only: list<string> = []] {
    let size = 2 + ($partitions.size | math sum)
    ^truncate --size $"($size)M" $path
    let starts = ($partitions.size | drop 1 | reduce --fold [1] {|size, all| [...$all (($all | last) + $size)] })
    let table = ($partitions | zip $starts | each {|p|
        $"start=($p.1 * $MIB // $sector), size=($p.0.size * $MIB // $sector), type=($p.0.type), uuid=AAAAAAAA-000($p.0.number)-0000-0000-00000000000($p.0.number)"
    })
    ["label: gpt" "label-id: 11111111-2222-3333-4444-555555555555" ...$table ""] | str join "\n"
    | ^sfdisk --quiet --no-reread --no-tell-kernel --sector-size $sector $path

    for p in ($partitions | zip $starts) {
        let image = $"($path)@@($p.1)M"
        let blocks = $p.0.size * $MIB // $sector
        # As many clusters as each kind of FAT is allowed to have
        let kind = (if $sector != 512 { [-M $sector -c 1] } else if $p.0.size > 33 { [-F] } else { [] })
        ^mformat -i $image ...$kind -v TEST -T $blocks -h 64 -s 32 -N 12345678 "::"
        let tree = $"($path).tree($p.0.number)"
        mkdir $tree
        $p.0.files | items {|name, content|
            let file = ($tree | path join $name)
            if $content == null { mkdir $file } else {
                mkdir ($file | path dirname)
                $content | save --raw --force $file
            }
        }
        let top = (ls --all $tree | get name)
        if ($top | is-not-empty) { ^mcopy -i $image -s -Q -m ...$top "::/" }
        for name in ($read_only | where {|n| $n in $p.0.files }) { ^mattrib +r -i $image $"::/($name)" }
        ^rm --recursive $tree
    }
}

def files-of [path: path, partition: int]: nothing -> list<string> {
    ^mdir -/ -b -a -i $"($path)@@($partition)M" "::" | complete | get stdout | lines | where $it != "" | sort
}

# The strings of OEMs, with systemd's settings. QEMU's own option cannot have a comma in them.
def smbios-strings [strings: list<string>]: nothing -> binary {
    # Type, size of the header, a handle that is free, and how many there are
    bytes build 0x[0b 05 00 0b] ($strings | length | into binary | bytes at 0..<1) ...($strings | each {|s| $"($s)\u{0}" | encode utf-8 }) 0x[00]
}

# What the console says from an offset on. Where something is put at a place, as in a menu, there is a @, and a | for colors and the like.
def console [directory: path, from: int = 0]: nothing -> string {
    open --raw $"($directory)/console" | into binary | bytes at $from.. | decode "iso-8859-1"
    | str replace --all --regex '\x1b\[(00[2-9]|0[1-9][0-9]);[0-9]+H' "@" | str replace --all --regex '\x1b\[[0-9;=?]*[A-Za-z]' "|"
}

def size-of [file: path]: nothing -> int {
    if ($file | path exists) { ls --full-paths $file | get 0.size | into int } else { 0 }
}

# Waits until nothing new is on the console, but not for long: a menu can count down.
def settle [directory: path] {
    mut size = -1
    mut same = 0
    for _ in 0..40 {
        let now = (size-of $"($directory)/console")
        $same = (if $now == $size { $same + 1 } else { 0 })
        if $same >= 4 { return }
        $size = $now
        sleep 40ms
    }
}

# Kills the job, but only after the machine had time to write its files.
def stop [job: int] {
    try { job kill $job }
}

# Runs a case with a program. `files` are those of its disks, made by the case. Gives what there is to look at. Another call with the same
# directory starts the same machine again, with the disks, variables and TPM as they are by then.
#
# tools: see ./default.nix. The case: see ./compare.nu.
export def boot [case: record, files: record, tools: path, directory: path]: nothing -> record {
    let d = $directory
    let has = {|name| $case | get --optional $name | default false }
    let limit = ($case.timeout? | default 60)

    let sector = ($case.sector? | default 512)
    let partitions = [
        {type: $ESP, size: ($case.size? | default 64), number: 1, files: $files.esp}
        ...(if $files.xbootldr? == null { [] } else { [{type: $XBOOTLDR, size: 64, number: 2, files: $files.xbootldr}] })
    ]
    let first = (not ($"($d)/disk" | path exists))
    let launch = ($files.launch? != null)
    if $first {
        make-disk $"($d)/disk" $partitions $sector ($case.read_only? | default [])
        if $case.prepare? != null { do $case.prepare $d }
        if $launch { make-disk $"($d)/launch" [{type: $ESP, size: 40, number: 3, files: $files.launch}] }
        if $files.kernel? != null { $files.kernel | save --raw $"($d)/kernel" }
    }

    let secure = (do $has secure_boot)
    if $first {
        ^install -m 0644 $"($tools)/OVMF_VARS(if $secure { '.keys' } else { '' }).fd" $"($d)/vars"
    }
    ^mkfifo $"($d)/serial.in" $"($d)/serial.out" $"($d)/monitor.in" $"($d)/monitor.out"

    let image = ($case.image? | default "{dir}/disk" | str replace "{dir}" $d)
    let tpm = (if (do $has tpm) {
        if $first { mkdir $"($d)/tpm" }
        if $first { ^cp --recursive --no-preserve=mode $"($tools)/tpm/($case.banks? | default 'sha256')/." $"($d)/tpm" }
        # It ends with QEMU.
        ^swtpm socket --tpm2 --tpmstate $"dir=($d)/tpm" --ctrl $"type=unixio,path=($d)/tpm/socket" --flags startup-clear --terminate --daemon o+e> $"($d)/swtpm.log"
        [
            -chardev $"socket,id=tpm,path=($d)/tpm/socket" -tpmdev "emulator,id=tpm0,chardev=tpm"
            -device "tpm-tis,tpmdev=tpm0"
        ]
    } else { [] })
    let smbios = (if ($case.smbios? | default [] | is-empty) { [] } else {
        smbios-strings $case.smbios | save --raw $"($d)/smbios"
        [-smbios $"file=($d)/smbios"]
    })
    let network = (if $files.www? == null { [-net none] } else {
        # Nothing but these files, and no way out.
        mkdir $"($d)/www"
        $files.www | items {|name, content|
            mkdir ($"($d)/www/($name)" | path dirname)
            if ($content | describe) == binary { $content | save --raw $"($d)/www/($name)" } else {
                make-disk $"($d)/www/($name)" [{type: $ESP, size: 40, number: 4, files: $content}]
            }
        }
        [
            -netdev $"user,id=net,restrict=on,guestfwd=tcp:10.0.2.100:80-cmd:($tools)/bin/busybox httpd -i -h ($d)/www"
            -device "virtio-net-pci,netdev=net,mac=52:54:00:12:34:56"
            # The firmware would wait for minutes.
            -fw_cfg "name=opt/org.tianocore/IPv6Support,string=no"
        ]
    })
    let options = [
        -machine "q35,accel=kvm,smm=on,hpet=off,kernel-irqchip=split" -global ICH9-LPC.disable_s3=1
        -global "driver=cfi.pflash01,property=secure,value=on" -smp 2 -cpu ($case.cpu? | default host) -m ($case.memory? | default 1024)
        -drive $"if=pflash,format=raw,readonly=on,file=($tools)/OVMF_CODE.fd" -drive $"if=pflash,format=raw,file=($d)/vars"
        ...(if $launch { [-drive $"if=none,id=launch,format=raw,file=($d)/launch" -device "virtio-blk-pci,drive=launch,bootindex=1"] } else { [] })
        -drive $"if=none,id=disk,format=raw,file=($image),readonly=(if (do $has frozen) { 'on' } else { 'off' })(if (do $has cd) { ',media=cdrom' } else { '' })"
        -device (if (do $has cd) { "ide-cd,drive=disk" } else {
            $"virtio-blk-pci,drive=disk(if $launch { '' } else { ',bootindex=1' })(if $sector == 512 { '' } else { $',logical_block_size=($sector),physical_block_size=($sector)' })"
        })
        -display none -vga ($case.vga? | default std)
        ...(if ($case.serial? | default true) { [-chardev $"pipe,id=serial,path=($d)/serial" -serial chardev:serial] } else { [-serial none] })
        -chardev $"pipe,id=monitor,path=($d)/monitor" -mon chardev=monitor
        -chardev $"file,id=said,path=($d)/said" -device "isa-debugcon,iobase=0x502,chardev=said"
        ...(if (do $has reboot) { [] } else { [-no-reboot] })
        ...(if ($case.rng? | default true) { [-device virtio-rng-pci] } else { [] })
        ...(if ($case.linux? | default false) { [-serial $"file:($d)/linux"] } else { [] })
        ...(if $files.kernel? == null { [] } else { [-kernel $"($d)/kernel" ...(if $case.append? == null { [] } else { [-append $case.append] })] })
        ...$tpm ...$smbios ...$network
        ...($case.qemu? | default [] | each {|o| $o | str replace --all "{dir}" $d | str replace --all "{tools}" $tools })
    ]

    "" | save --force $"($d)/console"
    let reader = (job spawn { ^cat $"($d)/serial.out" out>> $"($d)/console" })
    let machine = (job spawn {
        try { ^timeout --kill-after 5 ($limit + 20) qemu-system-x86_64 ...$options o+e> $"($d)/qemu.log" }
        "" | save --force $"($d)/ended"
    })

    let begin = (date now)
    let late = {|| (date now) - $begin > ($limit * 1sec) }
    let ended = {|| $"($d)/ended" | path exists }
    mut problems = []
    mut seen = 0
    for step in ($case.steps? | default []) {
        mut found = false
        while not $found {
            $found = ((console $d $seen) =~ $"\(?s\)($step.wait)")
            if $found or (do $ended) or (do $late) { break }
            sleep 30ms
        }
        if not $found { $problems ++= [$"no ($step.wait) on the console"]; break }
        if ($step.settle? | default true) { settle $d }
        $seen = (size-of $"($d)/console")
        if (do $ended) { break }
        $step.keys | save --append --raw $"($d)/serial.in"
    }
    let said = $"($d)/said"
    while not (do $ended) and not (do $late) {
        # A kernel that is told to hang has nothing to add.
        if (do $has picture) and ($said | path exists) and "@@END" in (open --raw $said | into binary | decode "iso-8859-1") { break }
        sleep 30ms
    }
    if (do $has picture) and not (do $ended) {
        $"screendump ($d)/screen\nquit\n" | save --append --raw $"($d)/monitor.in"
        while not (do $ended) and not (do $late) { sleep 30ms }
    }
    let in_time = (do $ended)
    if not $in_time { stop $machine }
    # The reader sees the end of the pipe when QEMU is gone.
    for _ in 0..50 { if (job list | where id == $reader | is-empty) { break }; sleep 20ms }
    stop $reader

    {
        ended: (if $in_time { "turned itself off" } else { "still running" })
        problems: $problems
        console: (open --raw $"($d)/console" | into binary)
        said: (if ($said | path exists) { open --raw $said | into binary } else { 0x[] })
        files: [
            ...(files-of $"($d)/disk" 1)
            ...(if $files.xbootldr? == null { [] } else { files-of $"($d)/disk" (1 + ($case.size? | default 64)) })
        ]
        screen: (if ($"($d)/screen" | path exists) { open --raw $"($d)/screen" | into binary | hash sha256 } else { "" })
    }
}
