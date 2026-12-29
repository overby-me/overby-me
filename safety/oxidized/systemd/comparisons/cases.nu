# What compare.nu runs. A case has:
#   group, program (below usr/), args    where {dir} is a directory of its own
#   stdin, env                           optional
#   setup                                a closure that fills the directory, optional
#   files                                whether what is in the directory afterwards belongs to the result
#   user                                 whether it runs as nobody instead of root
#   execute                              a closure that gets the root of the program and the directory, in place of the command line
#   reduce                               a closure that gets the result and the directory, and leaves out what is not to be compared
#   label                                what to print about the case in addition to its command

const HERE = (path self | path dirname)

def lines-of [file: path] {
    open --raw $file | decode utf-8 | lines
}

# The same number for the same words, below n.
def pick [n: int, ...from: any] {
    let digits = ($from | str join "-" | hash md5 | str substring 0..11)
    ($"0x($digits)" | into int) mod ([$n 1] | math max)
}

# Makes $n lines more: the begin of one with the end of another, and a part of a third in between or in place of something.
def more [lines: list<string>, n: int, seed: int] {
    let parts = ($lines | each {|l| $l | split row --regex '(?<=[^\w])|(?=[^\w])' })
    0..<$n | each {|i|
        let line = {|k| $parts | get (pick ($parts | length) $seed $i $k) }
        let a = (do $line 1)
        let b = (do $line 2)
        let c = (do $line 3)
        let cut = {|l, k| pick (($l | length) + 1) $seed $i $k }
        let from = (do $cut $c 4)
        let middle = (if (pick 3 $seed $i 5) == 0 { [] } else { $c | skip $from | first ([(pick 4 $seed $i 6) (($c | length) - $from)] | math min) })
        [...($a | first (do $cut $a 7)) ...$middle ...($b | skip (do $cut $b 8))] | str join
    } | uniq
}

def calendar [data: path, random: int, seed: int] {
    let zones = ["UTC" "Europe/Berlin" "America/Sao_Paulo" "Asia/Kolkata" "Australia/Lord_Howe"]
    let lines = (lines-of $"($data)/calendar.txt")
    $lines | append (more $lines $random $seed) | enumerate | each {|l|
        # The night in which most of Europe changes its clocks
        {
            group: "calendar"
            program: "bin/systemd-analyze"
            args: ["calendar" "--iterations=4" "--base-time=2026-03-28 22:30:00 UTC" "--" $l.item]
            env: {TZ: ($zones | get ($l.index mod ($zones | length)))}
        }
    }
}

def time [data: path, random: int, seed: int] {
    let spans = (lines-of $"($data)/timespan.txt")
    let stamps = (lines-of $"($data)/timestamp.txt")
    [
        ($spans | append (more $spans $random $seed) | each {|l| {group: "timespan", program: "bin/systemd-analyze", args: ["timespan" "--" $l]} })
        ($stamps | append (more $stamps $random $seed) | where $it !~ 'now|ago|left|^\s*[+-]' | each {|l| {group: "timestamp", program: "bin/systemd-analyze", args: ["timestamp" "--" $l], env: {TZ: "Europe/Berlin"}} })
    ] | flatten
}

# One program with many command lines.
def commands [group: string, program: string, lines: list<any>] {
    $lines | each {|args| {group: $group, program: $program, args: ($args | into string)} }
}

def condition [] {
    let arguments = [
        "" "|" "!" "|!" "/" "!/" "/no/such" "/etc/passwd" "!|/etc/passwd" "relative" "/u*" "/no*" "yes" "no" "true" "maybe" "x86-64" "arm64" "native"
        "kvm" "private-users" "container" "vm" "root" "0" "nobody" "@system" "@nosuch" "nosuchuser" "0::1" "selinux" "apparmor" "tpm2" "uefi-secureboot"
        "audit" "ima" "CAP_SYS_ADMIN" "cap_nosuch" ">=1" "<1" ">= 1" "=5" "!=5" ">5.10" "~1" "3.*" ">3 <99" "quiet" "root=" "1G" ">=1G" "cpu" "cpu memory"
        "nosuchcontroller" "v2" "ID=foo" "ID=" "ID>1" "VERSION_ID>=1" "\"ID=foo\" \"VERSION_ID!=2\"" "fscrypt" "/dev" "/sys/kernel" "10%/1min" "10%" "20"
        "systemd>=1" "glibc>=2.30" "vmlinux" "%m" "%%" "$FOO" "a b c" "\"a b\"" "'" "mem:/" "some:10%/1min" "AMD" "smt" "sse4_2"
    ]
    [
        ACPower Architecture Capability CgroupPressure CPUFeature CPUPressure CPUs Credential ControlGroupController DirectoryNotEmpty Environment
        FileIsExecutable FileNotEmpty Firmware FirstBoot FstabContains Group Host IOPressure KernelCommandLine KernelModuleLoaded KernelVersion MachineTag
        Memory MemoryPressure NeedsUpdate OSRelease PathExists PathExistsGlob PathIsDirectory PathIsEncrypted PathIsMountPoint PathIsReadWrite PathIsSocket
        PathIsSymbolicLink Security User Version Virtualization Nosuch
    ]
    | each {|name| $arguments | each {|a| {group: "condition", program: "bin/systemd-analyze", args: ["condition" "--" $"Condition($name)=($a)"]} } }
    | flatten
    | append (commands "condition" "bin/systemd-analyze" [
        [condition] [condition ""] [condition "ConditionPathExists"] [condition "AssertPathExists=/" "ConditionPathExists=/no"]
        [condition "AssertPathExists=/no"] [condition "ConditionPathExists=|/no" "ConditionPathExists=|/"] [condition " ConditionPathExists = / "]
        [condition "--unit=/no/such.service"] [condition "[Unit]"]
    ])
}

def escape [random: int, seed: int] {
    let texts = [
        "" "/" "//" "/." "/.." "." ".." "a" "/a" "a/" "/a//b/./c/" "a/../b" "foo bar" "foo-bar" "-" "--" "\\" "\\x20" "\\x2" "\\xzz" "\\x00" ".a" "a.b" "ä" "€/ü" "a@b"
        "foo.service" "foo@.service" "foo@bar.service" "foo@bar-baz.service" "foo@bar\\x2dbaz.service" "foo.mount" "-.mount" "home-foo.mount" "a.nosuch" "@.service" "a@b@c.service"
        "/dev/disk/by-label/A B" "\t" "a\nb" "%i" "'\"$" "~" "tmp-waldi\\x2dfoo.device" "a:b" "*?[]"
    ]
    let texts = ($texts | append (more $texts $random $seed) | uniq)
    let flags = [
        [] [--path] [--suffix=service] [--path --suffix=mount] [--template=foo@.service] [--template=foo@.mount --path] [--template=foo.service] [--template=foo@x.service]
        [--unescape] [--unescape --path] [--mangle] [--instance] [--unescape --instance] [--unescape --template=foo@.service] [--unescape --instance --path]
        [--suffix=nosuch] [--mangle --suffix=mount] [--template=foo@.service --suffix=service] [--unescape --suffix=service]
    ]
    $flags | each {|f| $texts | each {|t| [...$f "--" $t] } } | flatten
    | append [[] [--nosuch] [a b c] [--path /a /b] [--mangle a "b c" d.mount] [--version extra]]
    | commands "escape" "bin/systemd-escape" $in
}

def id128 [] {
    let ids = [
        "" "0" "0123456789abcdef0123456789abcdef" "01234567-89ab-cdef-0123-456789abcdef" "0123456789ABCDEF0123456789ABCDEF" "00000000000000000000000000000000"
        "ffffffffffffffffffffffffffffffff" "0123456789abcdef0123456789abcde" "0123456789abcdef0123456789abcdef0" "01234567-89abcdef-0123-456789abcdef"
        "g123456789abcdef0123456789abcdef" "root-x86-64" "root" "esp" "xbootldr" "swap" "home" "srv" "var" "tmp" "usr" "linux-generic" "user-home" "usr-arm64-verity-sig" "nosuch"
        "4f68bce3-e8cd-4db1-96e7-fbcaf984b709" "SD_MESSAGE_COREDUMP" "SYSTEMD_MACHINE_ID" "a5f7e1ee-0000-4000-8000-000000000000"
    ]
    let flags = [[] [--pretty] [--uuid] [--value] [--json=short] [--json=pretty] [-P] [-u -P] [--app-specific=0123456789abcdef0123456789abcdef] [--app-specific=0] [--app-specific=]]
    $flags | each {|f| $ids | each {|i| [show ...$f "--" $i] } } | flatten
    | append [
        [show] [show --no-legend] [show --json=short] [show root home] [show root nosuch home] [help] [nosuch] [] [machine-id] [machine-id --app-specific=0123456789abcdef0123456789abcdef]
        [invocation-id] [var-partition-uuid] [var-partition-uuid --pretty] [show --app-specific=root home] [new --app-specific=0123456789abcdef0123456789abcdef] [new extra]
    ]
    | commands "id128" "bin/systemd-id128" $in
}

# What takes no input from outside but large tables, and small parsers.
def analyze [] {
    let versions = ["" "1" "1.2" "1.02" "1~rc1" "1-2" "1^2" "a" "B" "1a" "123.a-1" "123" "9223372036854775808" "1..2" "1_2" "ä" "249~rc1-1.fc34"]
    let policies = [
        "" "*" "-" "~" "^" "root=verity" "root=signed+encrypted:usr=absent" "root" "=open" "root=" "nosuch=open" "root=nosuch" "root=open:root=absent" "root=read-only-on"
        "root=growfs-off+unprotected+unused" "*=verity" "swap=absent:=ignore" "root=ext4" "esp=open:=" "root=signed::usr=signed" "home=encryptedwithintegrity"
    ]
    [
        ($versions | each {|a| $versions | each {|b| [[compare-versions "--" $a $b]] } | flatten } | flatten)
        ($versions | each {|a| ["lt" "<" "le" "==" "eq" "!=" "ge" "gt" "nosuch" ""] | each {|op| [compare-versions "--" $a $op "1.2"] } } | flatten)
        ($policies | each {|p| [image-policy "--" $p] })
        [
            [syscall-filter] [syscall-filter @system-service] [syscall-filter @nosuch] [syscall-filter read] [filesystems] [filesystems @basic-api] [filesystems @nosuch]
            [capability] [capability 0] [capability cap_sys_admin CAP_KILL 63] [capability 99] [capability nosuch] [capability --mask "0xff"] [capability --mask zz]
            [exit-status] [exit-status 0 1 EXEC 203 255] [exit-status 256] [exit-status nosuch] [architectures] [architectures native] [architectures x86-64 nosuch] [smbios11]
            [unit-paths] [unit-paths --user] [unit-paths --global] [cat-config systemd/system.conf] [cat-config nosuch.conf] [cat-config /etc/passwd]
            [timespan] [calendar] [timestamp] [nosuch] [compare-versions 1] [image-policy] [calendar --iterations=x daily] [calendar --base-time=nosuch daily] [chid] [fdstore]
        ]
    ] | flatten | commands "analyze" "bin/systemd-analyze" $in
}

# Without these lines a unit of the type does not load, and nothing would be seen of its other settings.
const UNIT_TYPES = {
    service: "[Service]\nExecStart=/bin/true\n"
    mount: "[Mount]\nWhat=tmpfs\nWhere=/a\n"
    swap: "[Swap]\nWhat=/a\n"
    socket: "[Socket]\nListenStream=/run/a\n"
    target: ""
    device: ""
    automount: "[Automount]\nWhere=/a\n"
    timer: "[Timer]\nOnActiveSec=1h\n"
    path: "[Path]\nPathExists=/no/such\n"
    slice: ""
    scope: ""
}

# Name and contents of unit files: those that upstream has for its tests and its fuzzer.
def unit-files [corpus: path] {
    let fuzzer = (ls $"($corpus)/fuzz/fuzz-unit-file" | get name | sort | each {|f|
        let text = (open --raw $f | into binary | decode "iso-8859-1")
        let type = ($text | lines | first | str trim)
        if $type in ($UNIT_TYPES | columns) { {name: $"a.($type)", text: ($text | str replace --regex '^[^\n]*\n?' ''), from: ($f | path basename)} }
    } | compact)
    let others = ([test-execute units test-engine test-path test-sched-prio] | each {|d| glob --no-dir $"($corpus)/($d)/*" } | flatten | sort
        | where {|f| ($f | path parse | get extension) in ($UNIT_TYPES | columns) }
        | each {|f| {name: ($f | path basename), text: (open --raw $f | into binary | decode "iso-8859-1"), from: ($f | path basename)} })
    $fuzzer | append $others
}

# Each setting that PID 1 knows, with values that are right for some and wrong for most.
def setting-files [reference: path, random: int, seed: int] {
    let values = [
        "" "yes" "no" "auto" "nosuch" "0" "1" "-1" "7" "4294967296" "18446744073709551616" "1.5" "0x10" "0755" "infinity" "5s" "1h 30min" "-5s" "100%" "150%" "1G" "1Q"
        "/" "/foo" "/foo/../bar" "-/foo" "+/foo" "foo" "foo bar" "\"foo bar\" baz" "\"foo" "foo:bar" "/foo:/bar" "/foo:/bar:ro" "a:b:c:d" "%n" "%%" "%Z" "%i" "$FOO" "\\x41" "\\q"
        "a.service" "b.target c.socket" "a@.service" "nosuch.type" "SIGTERM" "SIGNOSUCH" "root" "0:0" "65534" "@system-service" "~@mount" "~foo" "CAP_SYS_ADMIN ~CAP_KILL" "~"
        "127.0.0.1" "::1/64" "10.0.0.0/8 any" "eth0" "tcp:80" "ipv4:tcp:1-5" "/dev/null rw" "char-pts" "/dev/sda 10" "/dev/sda 1M" "FOO=bar" "FOO=\"a b\" BAR=" "=x" "daily" "*-*-1"
        "rr" "3" "0-3,7" "idle" "tmpfs" "strict" "full" "tty" "file:/foo" "fd:x" "append:foo" "kmsg+console" "journal" "u+rwx,go=" "077" "888" "main" "/bin/true" "/bin/true ; /bin/false"
        "@/bin/true x y" "-+!/bin/true" "/bin/sh -c 'echo $$'" "nosuchprogram" "on-failure" "always 5" "1 SIGKILL" "Ã¤" "y z"
    ]
    # The names, by sections: what a section does not take is worth a look only in one more.
    let settings = (
        ^$"($reference)/usr/lib/systemd/systemd" --dump-configuration-items | lines
        | generate {|line, section = ""|
            if ($line | str starts-with "[") { {out: null, next: ($line | str trim --char "[" | str trim --char "]")} } else {
                {out: (if $line == "" { null } else { {section: $section, name: ($line | split row "=" | first)} }), next: $section}
            }
        } | compact
    )
    let file = {|s, value|
        let type = (if ($s.section | str lowercase) in ($UNIT_TYPES | columns) { $s.section | str lowercase } else { "service" })
        let lines = ($value | each {|v| $"($s.name)=($v)" } | str join "\n")
        {name: $"a.($type)", text: $"[($s.section)]\n($lines)\n($UNIT_TYPES | get $type)", from: $"($s.section).($s.name)"}
    }
    let one_by_one = (0..<$random | each {|i|
        let s = ($settings | get (pick ($settings | length) $seed $i 1))
        let value = ($values | get (pick ($values | length) $seed $i 2))
        do $file $s [$value] | update from {|f| $"($f.from)=($value)" }
    })
    let all = ($settings | each {|s| do $file $s $values })
    let odd = (["ä" "x\\" "x\\\n# y\nz"] | each {|v| do $file {section: "Unit", name: "Description"} [$v] })
    $all | append ($all | par-each --threads 4 --keep-order {|f| loadable $reference $f } | compact) | append $odd | append $one_by_one
}

# The file without the lines at which upstream gives up on all of it, and nothing if that is not enough. What it makes of the values is
# to be seen only if it loads the unit.
def loadable [reference: path, file: record] {
    let directory = (mktemp --directory --tmpdir)
    ^chmod 0755 $directory
    let user = (if (is-admin) { [setpriv --reuid=nobody --clear-groups] } else { [] })
    let environment = [PATH=/usr/bin HOME=/root LANG=C.UTF-8 $"SYSTEMD_UNIT_PATH=($directory)" $"XDG_RUNTIME_DIR=($directory)"]
    let found = (generate {|text|
        do (write-units $file.name $text) $directory
        let result = (^env -i ...$environment ...$user $"($reference)/usr/lib/systemd/systemd" --test --system --no-pager $"--unit=($file.name)" | complete)
        if $result.exit_code == 0 { return {out: $text} }
        # It reads no further than the line that it said something about last.
        let last = ($"($result.stderr)\n($result.stdout)" | parse --regex $"/($file.name | str replace '.' '\\.'):\(?<line>\\d+\):" | get line | into int | append 0 | last)
        if $last == 0 { return {} }
        {next: ($text | lines | drop nth ($last - 1) | append "" | str join "\n")}
    } $file.text | first 1)
    ^rm --recursive $directory
    if ($found | is-not-empty) and $found.0 != $file.text { $file | merge {text: $found.0, from: $"($file.from), without what is refused"} }
}

# A unit, and what sockets, timers and the like start.
def write-units [name: string, text: string] {
    {|directory|
        for type in [service mount] { $UNIT_TYPES | get $type | save --force $"($directory)/a.($type)" }
        $text | encode "iso-8859-1" | save --force --raw $"($directory)/($name)"
    }
}

# Of several units that are missing upstream names the one that is first in a hash table.
def any-missing-unit [] {
    str replace --regex '((/start|default target): Unit )\S+( not found)' '${1}...${3}'
}

# What PID 1 makes of a unit file. In its test mode, which root may not use, it prints all units. Of them only this one, and what was
# logged about it. Dependencies come out of a hash table.
def load-unit [name: string] {
    {|result, directory|
        let rest = ($result.output | skip until {|l| $l ends-with $"Unit ($name):" } | skip 1)
        let unit = ($rest | take until {|l| $l =~ '^\t\S+ Unit |^-> ' } | where $it !~ 'Timestamp:' | sort
            # These come out of others.
            | each {|l| if $l =~ "(SystemCallFilter|LogFilterPatterns): " { $l | str replace "~" "~ " | split row " " | sort | str join " " } else { $l } })
        $result | merge {output: $unit, errors: ([...$result.errors ...$result.output] | any-missing-unit | where {|l| ($l | str contains $directory) and $l !~ '^\s+(Fragment|DropIn) Path:' })}
    }
}

def units [corpus: path, reference: path, random: int, seed: int] {
    let files = (unit-files $corpus | append (setting-files $reference $random $seed))
    let write = {|f| write-units $f.name $f.text }
    let environment = {SYSTEMD_UNIT_PATH: "{dir}", XDG_RUNTIME_DIR: "{dir}"}
    [
        ($files | each {|f| {
            group: "verify", program: "bin/systemd-analyze", args: [verify "--man=no" "--generators=no" $"{dir}/($f.name)"]
            setup: (do $write $f), env: $environment, label: $f.from, reduce: {|result, _| $result | update errors { any-missing-unit } }
        } })
        ($files | where name ends-with ".service" | each {|f| {
            group: "security", program: "bin/systemd-analyze", args: [security "--offline=yes" $"{dir}/($f.name)"]
            setup: (do $write $f), env: $environment, label: $f.from
        } })
        ($files | each {|f| {
            group: "load", program: "lib/systemd/systemd", args: ["--test" "--system" "--no-pager" $"--unit=($f.name)"], user: true
            setup: (do $write $f), env: $environment, label: $f.from, reduce: (load-unit $f.name)
        } })
    ] | flatten
}

# A small system: two users, a home directory, old and new files, links that lead somewhere else.
def small-root [directory: path] {
    let root = $"($directory)/root"
    mkdir $"($root)/etc" $"($root)/usr/share/factory/etc" $"($root)/run" $"($root)/var/tmp/sub/deep" $"($root)/srv"
    "root:x:0:0:root:/root:/bin/sh\nfoo:x:1:1:Foo:/home/foo:/bin/sh\n" | save $"($root)/etc/passwd"
    "root:x:0:\nfoo:x:1:\nbar:x:2:foo\n" | save $"($root)/etc/group"
    "0123456789abcdef0123456789abcdef\n" | save $"($root)/etc/machine-id"
    "ID=foo\nVERSION_ID=7\nBUILD_ID=8\n" | save $"($root)/etc/os-release"
    "small\n" | save $"($root)/etc/hostname"
    "factory\n" | save $"($root)/usr/share/factory/etc/conf"
    for f in [old new sub/old sub/new sub/deep/old] { $f | save $"($root)/var/tmp/($f)" }
    ^touch --date "2001-01-01" $"($root)/var/tmp/old" $"($root)/var/tmp/sub/old" $"($root)/var/tmp/sub/deep/old"
    ^ln -s old $"($root)/var/tmp/link"
    ^ln -s /etc $"($root)/var/tmp/absolute"
    ^ln -s ../.. $"($root)/var/tmp/up"
    ^mkfifo $"($root)/srv/fifo"
}

def tmpfiles [corpus: path, random: int, seed: int] {
    let types = [
        f "f+" "f=" "f~" "f^" "f$" "F" w "w+" d D e v q Q p "p+" L "L+" "L?" "L=" c b "c+" C "C+" x X r R z Z t T h H a "a+" A "A+" "d!" "d-" "d=" "" "ff" "1" "f!+" "f+!" "-" "!" "ä" "fä"
    ]
    let paths = [
        "/etc/new" "/etc/conf" "/etc/hostname" "/var/tmp/old" "/var/tmp/link" "/var/tmp/absolute" "/var/tmp/absolute/x" "/var/tmp/up/x" "/var/tmp" "/var/tmp/*" "/var/tmp/sub"
        "/var/tmp/s*/*" "/no/such/x" "/srv/fifo" "/srv" "/etc/%m" "/etc/%o%w%B" "/etc/%%" "/etc/%Z" "relative" "/etc/../x" "/etc/a\\x20b" "\"/etc/a b\"" "'/etc/q" "/" "" "/%i" "/run/%b" "/etc//x/"
    ]
    let modes = ["-" "0644" "755" "~0700" ":0600" "~:0640" "9" "77777" "0" "" "+x" "u+x"]
    let owners = ["-" "root" "foo" "0" "1" ":foo" "nosuch" "65534" ":0" "4294967295" ""]
    let ages = ["-" "0" "10d" "1y" "~1d" "aAbBcCmM:1d" "m:1d" "x:1d" "-1" "infinity" "10" "~" "" "a:"]
    let arguments = [
        "" "-" "text" "two words" "\"quoted\" 'x'" "a\\nb\\x41" "\\q" "%m %H" "%Z" "/etc/hostname" "../x" "8:0" "1:3" "foo" "user::rwx" "user:foo:r,group:bar:w" "nosuch::x" "user.a=b"
        "security.x=y" "+i" "-A" "=" "zz" "VGV4dAo=" "!" "/usr/share/factory/etc" "conf" "~"
    ]
    let from = {|l, i, k| $l | get (pick ($l | length) $seed $i $k) }
    let line = {|type, path, i| [$type $path (do $from $modes $i 1) (do $from $owners $i 2) (do $from $owners $i 3) (do $from $ages $i 4) (do $from $arguments $i 5)] | str join " " }
    let plain = ($types | each {|t| $paths | each {|p| $"($t) ($p) - - - -" } } | flatten)
    let full = ($types | enumerate | each {|t| $paths | enumerate | each {|p| do $line $t.item $p.item ($t.index * 100 + $p.index) } } | flatten)
    let made = (0..<$random | each {|i| do $line (do $from $types $i 6) (do $from $paths $i 7) $i })
    let more = [
        "" "#" "   # x" "f" "f /etc/new" "f /etc/new 0644" "f /etc/new\nf /etc/new - - - - x" "d /etc/x\nf /etc/x/y - - - - y\nr /etc/x/y" "f /etc/new - - - - x\nw+ /etc/new - - - - y"
        "d /var/tmp 0700 foo foo 10d\nx /var/tmp/old" "d /var/tmp - - - 10d\nX /var/tmp/sub" "D /var/tmp" "R /var/tmp" "L /etc/l - - - - ../x\nL+ /etc/hostname" "\u{feff}f /etc/new" "f /etc/new\\\n - - - - x"
    ]
    let actions = [[--create] [--create --remove] [--clean] [--create --clean --remove] [--purge] [--create --dry-run] [--create --boot]]
    let upstream = (glob $"($corpus)/../tmpfiles.d/*.conf" | sort | each {|f| open --raw $f | decode utf-8 })
    [
        ($plain | each {|l| [$l [--create]] })
        ($full | append $made | enumerate | each {|l| [$l.item (do $from $actions $l.index 8)] })
        ($more | append $upstream | each {|l| $actions | each {|a| [$l $a] } } | flatten)
    ] | flatten | each {|c| {
        group: "tmpfiles", program: "bin/systemd-tmpfiles", args: ["--root={dir}/root" ...$c.1 "-"], stdin: $"($c.0)\n", setup: {|dir| small-root $dir }, files: true
        label: ($c.0 | lines | get --optional 0)
    } }
}

def sysusers [corpus: path, random: int, seed: int] {
    let types = [u "u!" g m r "" "U" "u!!" "m!" "uu" "#u"]
    let names = ["foo" "new" "a-b" "9x" "_x" "ä" "root" "nobody" "%H" "%Z" "" "x.y" "\"new\"" "averyveryveryveryveryverylongname" "-" "new2"]
    let ids = ["-" "0" "1" "300" "300:301" "300:bar" "300:-" "-:bar" ":300" "/etc/hostname" "/no/such" "bar" "nosuch" "65535" "4294967295" "100-200" "200-100" "-1" "" "300:nosuch"]
    let texts = ["-" "\"A text\"" "\"with:colon\"" "\"new\\nline\"" "/home/x" "relative" "/bin/sh" "/usr/sbin/nologin" "%m" "%Z" "" "ä" "\"\""]
    let from = {|l, i, k| $l | get (pick ($l | length) $seed $i $k) }
    let line = {|i| [(do $from $types $i 1) (do $from $names $i 2) (do $from $ids $i 3) (do $from $texts $i 4) (do $from $texts $i 5) (do $from $texts $i 6)] | str join " " }
    let made = (0..<(600 + $random) | each {|i| 0..(pick 3 $seed $i 7) | each {|k| do $line ($i * 10 + $k) } | str join "\n" })
    let simple = ($types | each {|t| $names | each {|n| $ids | each {|id| $"($t) ($n) ($id)" } } } | flatten | flatten)
    let own = ($simple | append $made | each {|text| {
        text: $text, label: ($text | str replace --all "\n" " | "), setup: {|dir| small-root $dir }
    } })
    # With the files that the users are added to
    let upstream = (glob $"($corpus)/test-sysusers/*.input" | sort | each {|f| {
        text: (open --raw $f | decode utf-8), label: ($f | path basename), setup: {|dir|
            mkdir $"($dir)/root/etc"
            for part in [passwd group shadow gshadow] {
                let initial = ($f | str replace ".input" $".initial-($part)")
                if ($initial | path exists) { open --raw $initial | save --raw $"($dir)/root/etc/($part)" }
            }
        }
    } })
    $upstream | append $own | each {|c| {
        group: "sysusers", program: "bin/systemd-sysusers", args: ["--root={dir}/root" "-"], stdin: $"($c.text)\n", setup: $c.setup, files: true, label: $c.label
    } }
    | append (["u new -" "u root 0" "g foo 5" "nonsense"] | each {|l| [[--dry-run] [--inline] [--replace=/usr/lib/sysusers.d/x.conf] [--cat-config]] | each {|a| {
        group: "sysusers", program: "bin/systemd-sysusers", args: ["--root={dir}/root" ...$a (if $a.0 == "--inline" { $l } else { "-" })], stdin: $"($l)\n"
        setup: {|dir| small-root $dir }, files: true, label: $l
    } } } | flatten)
}

# Units with everything that [Install] can have, in all the places they can be.
def unit-root [directory: path] {
    let root = $"($directory)/root"
    let units = {
        "etc/systemd/system/plain.service": ""
        "etc/systemd/system/wanted.service": "WantedBy=multi-user.target\n"
        "etc/systemd/system/many.service": "WantedBy=a.target b.target\nRequiredBy=c.target\nUpheldBy=d.target\nAlias=other.service many2.service\nAlso=wanted.service many.socket nosuch.service\n"
        "etc/systemd/system/many.socket": "WantedBy=sockets.target\n"
        "etc/systemd/system/tpl@.service": "WantedBy=multi-user.target\nDefaultInstance=def\nAlias=tplalias@.service\n"
        "etc/systemd/system/nodefault@.service": "WantedBy=multi-user.target\n"
        "etc/systemd/system/bad.service": "Alias=bad.socket /x ../y bad@.service\nWantedBy=nosuch %Z.target \"a b.target\"\nFoo=bar\n"
        "usr/lib/systemd/system/vendor.service": "WantedBy=multi-user.target\nAlias=dbus-vendor.service\n"
        "usr/lib/systemd/system/both.service": "WantedBy=vendor.target\n"
        "etc/systemd/system/both.service": "WantedBy=local.target\n"
        "usr/lib/systemd/system/specifiers@.service": "WantedBy=%p-%i.target\nAlias=%N-%j.service\n"
        "usr/lib/systemd/system/graphical.target": ""
        "usr/lib/systemd/system/multi-user.target": "Alias=default.target\n"
        "run/systemd/system/runtime.service": "WantedBy=multi-user.target\n"
        "srv/linked.service": "WantedBy=multi-user.target\n"
    }
    for u in ($units | transpose path install) {
        mkdir ($"($root)/($u.path)" | path dirname)
        $"[Unit]\nDescription=($u.path)\n[Service]\nExecStart=/bin/true\n[Install]\n($u.install)" | save $"($root)/($u.path)"
    }
    mkdir $"($root)/usr/lib/systemd/system-preset" $"($root)/etc/systemd/system/wanted.service.d" $"($root)/etc/systemd/system/multi-user.target.wants"
    "enable wanted.service\nenable tpl@.service one two\ndisable many*\nignore runtime.service\nenable vendor.service\ndisable *\n" | save $"($root)/usr/lib/systemd/system-preset/90.preset"
    "enable many.service\nnonsense\n" | save $"($root)/usr/lib/systemd/system-preset/10.preset"
    "[Install]\nWantedBy=dropin.target\n" | save $"($root)/etc/systemd/system/wanted.service.d/10.conf"
    ^ln -s /dev/null $"($root)/etc/systemd/system/masked.service"
    ^ln -s /usr/lib/systemd/system/vendor.service $"($root)/etc/systemd/system/multi-user.target.wants/vendor.service"
    ^ln -s nowhere.service $"($root)/etc/systemd/system/dangling.service"
    ^ln -s wanted.service $"($root)/etc/systemd/system/alias.service"
    "0123456789abcdef0123456789abcdef\n" | save $"($root)/etc/machine-id"
}

def systemctl [reference: path] {
    let units = [
        plain.service wanted.service wanted many.service many.socket tpl@.service tpl@x.service "tpl@a\\x20b.service" nodefault@.service nodefault@y.service bad.service vendor.service both.service
        specifiers@.service specifiers@z.service runtime.service masked.service dangling.service alias.service nosuch.service graphical.target multi-user.target /srv/linked.service
        "{dir}/root/srv/linked.service" /no/such.service "*.service" "" "a b.service" other.service "many.service wanted.service nosuch.service"
    ]
    let verbs = [
        [enable] [disable] [reenable] [preset] [mask] [unmask] [link] [revert] [is-enabled] [add-wants x.target] [add-requires multi-user.target] [set-default] [list-unit-files] [cat] [enable --runtime]
        [enable --force] [enable --quiet] [disable --runtime] [mask --runtime] [mask --force] [unmask --runtime] [is-enabled --full] [is-enabled --quiet] [preset --preset-mode=enable-only]
        [preset --preset-mode=disable-only] [link --runtime] [enable --now] [enable --user] [enable --global] [disable --no-warn] [list-unit-files --output=json]
    ]
    let commands = [
        [get-default] [preset-all] [preset-all --preset-mode=enable-only] [preset-all --preset-mode=disable-only] [preset-all --runtime] [list-unit-files] [list-unit-files --state=enabled]
        [list-unit-files --type=target --no-legend] [list-unit-files --state=nosuch] [enable] [set-default a b] [add-wants x.target] [list-unit-files --output=json-pretty] [status] [list-units] [start plain.service]
        [set-default graphical.target] [set-default --force multi-user.target] [is-enabled] [daemon-reload] [show plain.service] [nosuch] [mask --global x.service] [edit plain.service] [is-active x]
    ]
    $verbs | each {|v| $units | each {|u| [...$v "--" ...($u | split row " " | if $u == "" or $u == "a b.service" { [$u] } else { $in })] } } | flatten
    | append $commands
    # Everything a second time, after some of it was enabled and masked already
    | each {|args| [false true] | each {|before| {
        group: "systemctl", program: "bin/systemctl", args: ["--root={dir}/root" ...$args], files: true, label: (if $before { "later" } else { "at first" })
        setup: {|dir|
            unit-root $dir
            if $before {
                for args in [[enable many.service tpl@x.service] [mask plain.service] [add-wants x.target both.service] [set-default graphical.target] [enable --runtime wanted.service]] {
                    ^$"($reference)/usr/bin/systemctl" $"--root=($dir)/root" --quiet ...$args | complete | ignore
                }
            }
        }
    } } } | flatten
}

# JSON with the keys in order. If each has a line to itself, the lines of all entries in order have to do.
def sort-fields []: list<string> -> list<string> {
    let lines = $in
    if ($lines | any {|l| $l =~ '^\s+"' }) { return ($lines | str trim --right --char "," | sort) }
    $lines | each {|l|
        let start = ($l | str index-of "{")
        if $start < 0 or $l !~ '}$' { return $l }
        try { $"($l | str substring 0..<$start)($l | str substring $start.. | from json | sort | to json --raw)" } catch { $l }
    }
}

# Reads journals that ../c-tests/journal-data.nu makes with upstream's programs, and those that upstream has for its tests.
def journalctl [corpus: path, reference: path, work: path, random: int, seed: int] {
    let data = $"($work)/journal"
    ^$nu.current-exe --no-config-file $"($HERE)/../c-tests/journal-data.nu" --upstream $"($reference)/usr" $data
    mkdir $"($data)/old"
    for f in (glob $"($corpus)/test-journals/*/*.zst") {
        ^zstd --quiet --decompress --force $f -o $"($data)/old/($f | path basename | str replace '.zst' '' | str replace --all --regex '[^\w.@~-]' '_')"
    }

    let modes = [
        short short-full short-iso short-iso-precise short-precise short-monotonic short-delta short-unix verbose export json json-pretty json-sse json-seq cat with-unit nosuch help
    ]
    let filters = [
        [] [--reverse] [--lines=3] [--lines=+3] [--lines=0] [--lines=all] [--lines=x] [-n 5 --reverse] [--boot] [--boot=0] [--boot=-1] [--boot=1] [--boot=5] [--boot=0123456789abcdef0123456789abcdef]
        [--boot=0123456789abcdef0123456789abcdef-1] [--boot=all] [--list-boots] [--list-boots --json=short] [--list-boots -n 1] [--since=@1700000020] [--until=@1700000020]
        ["--since=2023-11-14 22:13:30" "--until=2023-11-14 22:14"] [--since=nosuch] [--since=@1700000060 --until=@1700000020] [PRIORITY=3] [PRIORITY=3 FILE=system] [PRIORITY=3 PRIORITY=4]
        [PRIORITY=3 "+" FILE=user-1000] ["+"] [nonsense] [=x] [/usr/bin/true] [--priority=err] [--priority=2..4] [--priority=4..2] [--priority=nosuch] [--facility=help] [--facility=daemon,9]
        [--unit=a.service] [--unit=a*] [--user-unit=a.service] [--identifier=x] [--exclude-identifier=x] [--grep=says] ["--grep=SAYS 1" ] [--grep=says --case-sensitive=yes] [--grep=S..S]
        ["--grep=(" ] ["--grep=[13]$" --reverse] [--field=PRIORITY] [--field=NOSUCH] [--field=LARGE] [--fields] [--fields=x] [--output-fields=MESSAGE,PRIORITY] [--output=export --output-fields=,MESSAGE,,PRIORITY] [--output=export --output-fields=] [--output=verbose --output-fields=,]
        [--no-hostname] [--utc] [--catalog] [--no-full] [--full] [--all] [--quiet] [--no-tail] [--truncate-newline] [--show-cursor -n 1] [--cursor=nonsense] [--after-cursor=s=0]
        ["--cursor=s=0;i=1;b=0;m=1;t=1;x=1"] [--header] [--verify] [--disk-usage] [--dmesg] [--transport=x] [--merge] [--machine=nosuch] [--invocation=0] [--list-invocations] [--list-invocations --unit=a.service]
        [--list-namespaces] [--catalog --lines=12 ] [--follow --lines=1 --no-tail --until=now] [--nosuch] [--interval=1] [--setup-keys] [--rotate] [--sync] [--flush]
    ]
    let sources = [
        $"--file=($data)/files/system.journal" $"--file=($data)/files/*.journal" $"--directory=($data)/files" $"--root=($data)/root" $"--file=($data)/bad/cut-off.journal" $"--file=($data)/bad/overwritten.journal"
        $"--file=($data)/bad/empty.journal" $"--file=($data)/bad/text.journal" $"--file=($data)/no/such" $"--directory=($data)/old" $"--directory=($data)/bad" "--file=" "--directory=/no/such"
    ]
    let files = (glob $"($data)/old/*" | sort | each {|f| $"--file=($f)" })
    let combined = (0..<$random | each {|i|
        let some = {|l, k| $l | get (pick ($l | length) $seed $i $k) }
        [(do $some ([...$sources ...$files]) 1) $"--output=(do $some $modes 2)" ...(do $some $filters 3) ...(do $some $filters 4)]
    })
    [
        ($sources | each {|s| $filters | each {|f| [$s ...$f] } } | flatten)
        ($sources | first 6 | each {|s| $modes | each {|m| [[$s $"--output=($m)"] [$s $"--output=($m)" --all --boot=-1]] } } | flatten | flatten)
        ($files | each {|s| [short short-iso-precise short-monotonic export json with-unit] | each {|m| [$s $"--output=($m)"] } } | flatten)
        ($files | each {|s| [[--list-boots] [--header] [--verify] [--fields] [--field=_SYSTEMD_UNIT] [-p 3] [--unit=init.scope] [--catalog -n 50]] | each {|f| [$s ...$f] } } | flatten)
        $combined
        [[--list-catalog] [--dump-catalog] [--list-catalog fc2e22bc6ee647b6b90729ab34a250b1] [--dump-catalog nosuch] [--version extra] [--root= --file=x] [--file=x --directory=y]]
    ] | flatten | commands "journalctl" "bin/journalctl" $in
    # The fields of an entry come out of a hash table.
    | each {|c| if ($c.args | any {|a| $a =~ '^--(output|json)=(json|short$|pretty$)' }) { $c | merge {reduce: {|result, _| $result | update output { sort-fields } }} } else { $c } }
}

# The settings of a gperf table of upstream's, as section and name.
def gperf [file: path] {
    open --raw $file | lines | parse --regex '^(?<section>\w+)\.(?<name>\w+),'
}

# What networkd and resolved say about their configuration, and what resolved makes of it. Needs a virtual machine, see daemon.nu.
def daemons [corpus: path] {
    let sources = $"($corpus)/../src"
    let values = [
        "" "yes" "no" "auto" "nosuch" "0" "1" "-1" "15" "4095" "65536" "4294967296" "18446744073709551616" "1.5" "0x10" "infinity" "5s" "100%" "1G" "10M" "/foo" "foo" "foo bar" "%m" "%Z"
        "192.0.2.1" "192.0.2.1/24" "192.0.2.0/33" "0.0.0.0/0" "2001:db8::1" "2001:db8::/64" "::" "fe80::1%eth0" "::ffff:192.0.2.1" "192.0.2.1:53" "[2001:db8::1]:53#example.com" "192.0.2.1%lo#a"
        "192.0.2.1-192.0.2.9" "example.com" "~example.com" "~." "~" "-example.com" "ex ample.com xn--a.b" "a.b.c." "00:11:22:33:44:55" "00:11:22:33:44" "ff:ff:ff:ff:ff:ff" "eth0" "!eth* wlan0"
        "ipv4" "ipv6" "both" "link-local" "routable" "enslaved" "unspec" "main" "254" "tcp:80" "udp:127.0.0.1:53" "1:text" "224:uint8:7" "6:string:\"x\"" "a=b" "1-5 7" "1-0" "50:10" "sit" "vlan"
        "0123456789abcdef0123456789abcdef" "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=" "@/no/such" "cap" "inherit" "blackhole" "multicast" "high" "medium" "stable" "prefixstable:::1" "eui64" "ä" "x\\"
    ]
    let all_values = {|settings| $settings | each {|s| $"[($s.section)]\n($values | each {|v| $"($s.name)=($v)" } | str join "\n")\n" } }
    let network = {|extension, table|
        gperf $"($sources)/($table)" | group-by section --to-table | each {|g| {
            label: $"($extension) [($g.section)]"
            files: (do $all_values $g.items | enumerate | each {|f| {name: $"($f.index).($extension)", text: $f.item} })
        } }
    }
    let read = {|directory, extension| ls $directory | where type == file | get name | sort | each {|f| {
        name: (if ($f | str ends-with $extension) { $f | path basename } else { $"($f | path basename).($extension)" }), text: (open --raw $f | into binary)
    } } }
    let networkd = [
        {label: "upstream's tests", files: ([network netdev link] | each {|e| do $read $"($corpus)/test-network/conf" $e | where name ends-with $".($e)" } | flatten | uniq-by name)}
        {label: "upstream's networks for the fuzzer", files: (do $read $"($corpus)/fuzz/fuzz-network-parser" "network")}
        {label: "upstream's devices for the fuzzer", files: (do $read $"($corpus)/fuzz/fuzz-netdev-parser" "netdev")}
        ...(do $network "network" "network/networkd-network-gperf.gperf")
        ...(do $network "netdev" "network/netdev/netdev-gperf.gperf")
    ]
    let resolved = [
        ...(do $all_values (gperf $"($sources)/resolve/resolved-gperf.gperf") | each {|t| {label: ($t | lines | get 1), files: [{name: "resolved.conf.d/x.conf", text: $t}]} })
        ...(do $all_values (gperf $"($sources)/resolve/resolved-dns-delegate-gperf.gperf") | each {|t| {label: ($t | lines | get 1), files: [{name: "dns-delegate.d/x.dns-delegate", text: $"[Delegate]\nDNS=192.0.2.1\nDomains=a.b\n($t)"}]} })
        ...(do $all_values (gperf $"($sources)/resolve/resolved-dnssd-gperf.gperf") | each {|t| {label: ($t | lines | get 1), files: [{name: "dnssd/x.dnssd", text: $"[Service]\nName=x\nType=_x._tcp\n($t)"}]} })
        ...([
            "DNS=192.0.2.1 2001:db8::1#a.b\nFallbackDNS=192.0.2.9\nDomains=a.b ~c.d ~." "DNS=192.0.2.1\nDNS=\nDNS=192.0.2.2" "DNSSEC=yes\nDNSOverTLS=opportunistic\nLLMNR=resolve\nMulticastDNS=no"
            "DNSStubListener=no" "DNSStubListenerExtra=udp:127.0.0.1:9953\nCache=no-negative" "ReadEtcHosts=no\nResolveUnicastSingleLabel=yes" "[Nosuch]\nDNS=192.0.2.1"
        ] | each {|t| {label: ($t | lines | first), files: [{name: "resolved.conf.d/x.conf", text: $"[Resolve]\n($t)\n"}]} })
    ]
    [
        ...($networkd | each {|c| $c | merge {program: "systemd-networkd", place: "systemd/network"} })
        ...($resolved | each {|c| $c | merge {program: "systemd-resolved", place: "systemd"} })
    ] | each {|c| {
        group: ($c.program | str replace "systemd-" ""), program: $"lib/systemd/($c.program)", args: [], label: $c.label
        setup: {|dir| for f in $c.files {
            mkdir ($"($dir)/($f.name)" | path dirname)
            $f.text | save --raw $"($dir)/($f.name)"
        } }
        # Some of it is about sections that are in a hash table.
        reduce: {|result, dir| $result | update output { sort } }
        execute: {|root, dir| ^$nu.current-exe --no-config-file $"($HERE)/daemon.nu" $root $c.program $dir $c.place | complete }
    } }
}

# Without names all of them.
export def all [--data: path, --corpus: path, --reference: path, --work: path, --random: int, --seed: int, names: list<string>] {
    [
        [groups make];
        [[calendar] {|| calendar $data $random $seed }]
        [[timespan timestamp] {|| time $data $random $seed }]
        [[condition] {|| condition }]
        [[escape] {|| escape $random $seed }]
        [[id128] {|| id128 }]
        [[analyze] {|| analyze }]
        [[verify security load] {|| units $corpus $reference $random $seed }]
        [[tmpfiles] {|| tmpfiles $corpus $random $seed }]
        [[sysusers] {|| sysusers $corpus $random $seed }]
        [[systemctl] {|| systemctl $reference }]
        [[journalctl] {|| journalctl $corpus $reference $work $random $seed }]
        [[networkd resolved] {|| daemons $corpus }]
    ]
    | where {|g| ($names | is-empty) or ($g.groups | any {|name| $name in $names }) }
    | each {|g| do $g.make } | flatten
    | where {|c| ($names | is-empty) or $c.group in $names }
}
