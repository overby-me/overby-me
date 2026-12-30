# What ./compare.nu does with systemd-boot. Every key and setting of systemd-boot(7) and loader.conf(5), and what can be wrong on a disk.
use image.nu *

# What a terminal sends
const UP = "\u{1b}[A"
const DOWN = "\u{1b}[B"
const RIGHT = "\u{1b}[C"
const LEFT = "\u{1b}[D"
const HOME = "\u{1b}h"
const END = "\u{1b}k"
const PAGE_UP = "\u{1b}?"
const PAGE_DOWN = "\u{1b}/"
const DELETE = "\u{1b}-"
const ENTER = "\r"
const ESCAPE = "\u{1b}"
# Ends systemd-boot. Then the program that has started it says what is left.
const QUIT = "Q"

const MENU = "Reboot Into|Boot in"
const SCHEMA = "io.systemd.boot."
# A computer that is no virtual machine: without the bit that the processor has for it, and that QEMU puts into SMBIOS.
const HARDWARE = {cpu: "host,-hypervisor", qemu: [-smbios "file={dir}/bios"]}

def text [...lines: string]: nothing -> string {
    $lines | str join "\n" | $in + "\n"
}

# Keys, the first of them when `start` is on the console.
def keys [--start: string = $MENU, ...keys: string]: nothing -> table {
    $keys | enumerate | each {|k| {wait: (if $k.index == 0 { $start } else { "" }), keys: $k.item} }
}

# Steps with something to wait for at each: [WAIT KEY]
def steps [...steps: list<string>]: nothing -> table {
    $steps | each {|s| {wait: $s.0, keys: $s.1} }
}

# Three entries that start the same kernel, and something more
def abc [t: record, more: record = {}]: nothing -> record {
    [a b c] | each {|n| [$"loader/entries/($n).conf" (text $"title ($n | str uppercase)" "linux /k.efi" $"options opt=($n)")] } | into record
    | merge {"k.efi": $t.kernel} | merge $more
}

# One entry
def one [t: record, entry: list<string>, more: record = {}]: nothing -> record {
    {"k.efi": $t.kernel, "loader/entries/a.conf": (text "title A" ...$entry)} | merge $more
}

def conf [...lines: string]: nothing -> record {
    {"loader/loader.conf": (text ...$lines)}
}

def os-release [fields: record]: nothing -> binary {
    $fields | items {|k, v| $"($k)=\"($v)\"\n" } | str join | encode utf-8
}

# A unified kernel image. The stub in it is never started: it is the kernel with more sections.
def uki [t: record, name: string = "Foo", more: list<any> = []]: nothing -> binary {
    $t.kernel | add-sections [
        [.osrel (os-release {ID: foo, PRETTY_NAME: $name, VERSION: "1"})]
        [.cmdline (" a=1\t b=2 \n" | encode ascii)]
        ...$more
    ]
}

def profile [fields: record]: nothing -> list<any> {
    [.profile (os-release $fields)]
}

def var [name: string, value: string]: nothing -> string {
    $"var=($name):7:($'($value)(char nul)' | utf16 | encode hex)"
}

def var-hex [name: string, data: binary]: nothing -> string {
    $"var=($name):7:($data | encode hex)"
}

# The files for Secure Boot that systemd-boot enrolls
def key-files [t: record, directory: string = "auto", more: record = {}]: nothing -> record {
    [PK KEK db] | each {|n| [$"loader/keys/($directory)/($n).auth" (open --raw $"($t.tools)/keys/($n).auth" | into binary)] } | into record | merge $more
}

# A device tree for which the root node has nothing
def small-dtb []: nothing -> binary {
    0x[d00dfeed 00000038 00000028 00000034 00000028 00000011 00000010 00000000 00000004 0000000c 00000001 00000000 00000002 00000000]
}

def case [name: string, files: closure, more: record = {}]: nothing -> record {
    {name: $"boot-($name)", files: $files} | merge $more
}

def menu []: nothing -> list<record> {
    let force = (conf "timeout menu-force")
    [
        (case empty {|t| {} } {steps: (keys $QUIT)})
        (case empty-without-firmware {|t| conf "auto-firmware no" })
        (case hidden {|t| abc $t })
        (case navigate {|t| abc $t $force } {steps: (keys $DOWN $DOWN $DOWN $DOWN $UP k j J K $HOME $END $PAGE_UP $PAGE_DOWN $ENTER)})
        (case digits {|t| abc $t $force } {steps: (keys "2" "9" "1" "3" $ENTER)})
        (case letters {|t| abc $t ($force | merge {"loader/entries/d.conf": (text "title D" "efi /k.efi")}) } {steps: (keys l l l l x h "?" v L $RIGHT)})
        (case f-keys {|t| abc $t $force } {steps: (keys "\u{1b}1" "\u{1b}2" x "\u{1b}0" "\u{1b}5" $DELETE q "\u{1b}3")})
        (case poweroff {|t| abc $t $force } {steps: (keys O)})
        (case reboot {|t| abc $t $force } {steps: (keys B)})
        (case firmware {|t| abc $t $force } {steps: (keys f $ENTER)})
        (case firmware-not {|t| abc $t $force } {steps: (keys f x F $DELETE " " $QUIT)})
        (case firmware-entry {|t| abc $t (conf "timeout menu-force" "default auto-reboot-to-firmware-setup") } {steps: (keys $ENTER)})
        (case many {|t|
            0..<60 | each {|i| [$"loader/entries/e($i | fill --alignment right --character '0' --width 3).conf" (text $"title Entry number ($i)('' | fill --character x --width ($i mod 7))" "linux /k.efi")] }
            | into record | merge $force | merge {"k.efi": $t.kernel}
        } {steps: (keys --start "Entry number" $DOWN ...(1..24 | each {|| $DOWN }) $PAGE_DOWN $PAGE_DOWN $PAGE_DOWN $UP $PAGE_UP $PAGE_UP $HOME $END d $HOME "7" $ENTER)})
        (case many-default {|t|
            0..<60 | each {|i| [$"loader/entries/e($i | fill --alignment right --character '0' --width 3).conf" (text $"title Entry number ($i)" "linux /k.efi")] }
            | into record | merge (conf "timeout menu-force" "default e030*") | merge {"k.efi": $t.kernel}
        } {steps: (keys --start "Entry number" $UP r $ENTER)})
        (case wide {|t| {
            "k.efi": $t.kernel
            "loader/entries/a.conf": (text $"title (1..10 | each {|| 'A very long title ' } | str join)" "linux /k.efi")
            "loader/entries/b.conf": (text "title Ünïcödé ─► 😺 title" "linux /k.efi")
        } | merge $force } {steps: (keys $DOWN $ENTER)})
        (case no-screen {|t| abc $t $force } {vga: none, steps: (keys $DOWN h $ENTER)})
        (case virtio-console {|t| abc $t } {qemu: [-device virtio-serial-pci]})
        (case old-processor {|t| abc $t $force } {cpu: qemu64, steps: (keys p q $ENTER)})
        (case console-max {|t| abc $t (conf "timeout menu-force" "console-mode max") } {steps: (keys p " " q r r r r R $QUIT)})
        (case console-keep {|t| abc $t $force } {steps: (keys r R r r $QUIT)})
        (case console-variable {|t| abc $t $force } {launch: [(var LoaderConfigConsoleMode "1")], steps: (keys p " " q R $QUIT)})
        (case console-variable-bad {|t| abc $t $force } {launch: [(var LoaderConfigConsoleMode "77")], steps: (keys p " " q $QUIT)})
        # Pressed before there is a menu
        ...([[space " "] [digit "2"] [letter l] [unknown x] [up $UP] [windows w] [enter $ENTER] [escape $ESCAPE] [f1 "\u{1b}1"]] | each {|k|
            let then = (if $k.0 in [digit letter windows] { [] } else { steps [$MENU $QUIT] })
            case $"held-($k.0)" {|t| abc $t {"EFI/Microsoft/Boot/bootmgfw.efi": $t.kernel} } {steps: [{wait: "BdsDxe: starting", keys: $k.1, settle: false} ...$then]}
        })
    ]
}

def editor []: nothing -> list<record> {
    let force = (conf "timeout menu-force")
    let ctrl = {|c| $c | encode ascii | into int | $in - 96 | char --integer $in }
    let some = {|options| {|t| one $t ["linux /k.efi" $"options ($options)"] $force } }
    # As many keys of all kinds
    let press = {|n| 0..<70 | each {|i|
        [$LEFT $LEFT $LEFT $RIGHT $RIGHT $UP $UP $DOWN $DOWN $HOME $END $DELETE "\u{8}" "\u{8}" "\u{8}" ...([a e b f f d d k w] | each {|c| do $ctrl $c }) a "b " z " "]
        | get (pick 28 $n $i)
    } }
    [
        (case edit {|t| abc $t $force } {steps: (keys e x y z $LEFT $DELETE "\u{8}" $HOME "1" (do $ctrl e) "2" (do $ctrl b) (do $ctrl d) (do $ctrl k) "0" $ENTER)})
        (case edit-not {|t| abc $t $force } {steps: (keys e x y z $ESCAPE E (do $ctrl c) $ENTER)})
        (case edit-words (do $some "one two  three") {steps: (keys e $DOWN X $DOWN Y $UP $UP Z (do $ctrl w) (do $ctrl e) (do $ctrl w) end $ENTER)})
        (case edit-long (do $some (0..<20 | each {|i| $"word($i)=value($i)" } | str join " ")) {
            steps: (keys e (do $ctrl e) a b c $UP $UP "\u{7f}" ...(1..12 | each {|| "\u{8}" }) (do $ctrl a) "-" (do $ctrl e) ...(1..5 | each {|| $LEFT }) "+" $ENTER)
        })
        (case edit-none {|t| {"k.efi": $t.kernel, "loader/entries/a.conf": (text "title A" "efi /k.efi")} | merge $force } {steps: (keys e n e w "=" "1" $ENTER)})
        (case edit-image {|t| {"EFI/Linux/a.efi": (uki $t)} | merge $force } {steps: (keys e " " z $ENTER)})
        (case edit-image-not {|t| {"EFI/Linux/a.efi": (uki $t)} | merge $force } {steps: (keys e $ESCAPE $ENTER)})
        ...(0..<12 | each {|n|
            let options = (0..<([2 5 40] | get ($n mod 3)) | each {|i| [a word "x=1" "" (1..12 | each {|| "long" } | str join)] | get (pick 5 words $n $i) } | str join " ")
            case $"edit-keys-($n)" (do $some $options) {steps: (keys e ...(do $press $n) $ENTER), vga: ([std none] | get ($n mod 2))}
        })
    ]
}

def settings []: nothing -> list<record> {
    let force = (conf "timeout menu-force")
    let config = {|...lines| {|t| abc $t (conf ...$lines) } }
    [
        (case timeouts (do $config "timeout 5") {steps: (keys t t T T T T T T T t t t "+" "-" $QUIT)})
        (case timeout-unset {|t| abc $t } {launch: [(var LoaderConfigTimeout "3")], steps: (keys T T T T T T $QUIT)})
        (case timeout-variable-force {|t| abc $t } {launch: [(var LoaderConfigTimeout menu-force)], steps: (keys T t t $QUIT)})
        (case timeout-variable-bad {|t| abc $t } {launch: [(var LoaderConfigTimeout bogus) (var-hex LoaderConfigTimeoutOneShot 0x[616263])]})
        (case timeout-once {|t| abc $t } {launch: [(var LoaderConfigTimeoutOneShot "2")]})
        (case timeout-once-0 {|t| abc $t } {launch: [(var LoaderConfigTimeoutOneShot "0")], steps: (keys $ENTER)})
        (case timeout-disabled (do $config "timeout menu-disabled"))
        (case timeout-huge (do $config "timeout 4294967293") {steps: (keys t T $QUIT)})
        (case timeout-smbios (do $config "timeout menu-disabled") {smbios: [$"($SCHEMA)timeout=2"]})
        (case timeout-smbios-bad {|t| abc $t } {smbios: [$"($SCHEMA)timeout=foo" $"($SCHEMA)loglevel=debug"]})
        (case default-d {|t| abc $t $force } {steps: (keys $DOWN d d d $UP D $QUIT)})
        (case default-both {|t| abc $t $force } {steps: (keys $DOWN D $DOWN d $ENTER)})
        (case default-setting (do $config "timeout menu-force" "default B*") {steps: (keys $ENTER)})
        (case default-preferred (do $config "timeout menu-force" "default b*" "preferred C.CONF") {steps: (keys p " " " " q $ENTER)})
        (case default-variable (do $config "timeout menu-force" "default b*") {launch: [(var LoaderEntryDefault c.conf)], steps: (keys p " " q $ENTER)})
        (case default-glob (do $config "timeout menu-force" "default [bx].con?") {steps: (keys $ENTER)})
        (case default-no-match (do $config "timeout menu-force" "default nothing*") {steps: (keys $ENTER)})
        (case default-bad (do $config "timeout menu-force" "default @foo" "preferred @SAVED") {launch: [(var LoaderEntryLastBooted b.conf)], steps: (keys p " " q $ENTER)})
        (case default-saved (do $config "timeout menu-force" "default @saved") {launch: [(var LoaderEntryLastBooted b.conf)], steps: (keys $DOWN $ENTER)})
        (case default-saved-same (do $config "default @saved") {launch: [(var LoaderEntryLastBooted b.conf)]})
        (case default-saved-variable (do $config "timeout 1" "default a.conf") {launch: [(var LoaderEntryDefault "@saved") (var LoaderEntryLastBooted c.conf)]})
        (case default-not-saved {|t| abc $t } {launch: [(var LoaderEntryLastBooted b.conf)]})
        (case once (do $config "default a.conf") {launch: [(var LoaderEntryOneShot B.conf) (var LoaderEntryDefault c.conf)]})
        (case once-saved (do $config "default @saved") {launch: [(var LoaderEntryOneShot b.conf) (var LoaderEntryLastBooted c.conf)]})
        (case after-failure {|t| abc $t } {launch: [(var LoaderEntrySysFail b.conf)]})
        (case all-settings (do $config "timeout menu-force" "editor no" "auto-entries off" "auto-firmware 0" "auto-poweroff yes" "auto-reboot 1" "beep n"
            "reboot-for-bitlocker true" "reboot-on-error no" "secure-boot-enroll manual" "secure-boot-enroll-action shutdown" "secure-boot-enroll-timeout-sec hidden"
            "console-mode auto" "log-level info"
        ) {steps: (keys --start "Power Off" p " " q h e $QUIT)})
        (case bad-settings (do $config "# comment" "timeout foo" "editor maybe" "auto-entries x" "auto-firmware x" "auto-poweroff x" "auto-reboot x" "beep x"
            "reboot-for-bitlocker x" "reboot-on-error x" "secure-boot-enroll x" "secure-boot-enroll-action x" "secure-boot-enroll-timeout-sec x" "console-mode x"
            "log-level x" "unknown y" 'timeout "4"'
        ) {steps: (keys p " " q $QUIT)})
        (case numbers (do $config "timeout 7" "timeout 99999999999999999999" "console-mode 0" "secure-boot-enroll-timeout-sec 4294967295" "reboot-on-error yes"
            "log-level warning"
        ) {steps: (keys p " " q $QUIT)})
        (case crlf {|t| abc $t {"loader/loader.conf": "timeout 1\r\ndefault b.conf\r\n", "loader/entries/b.conf": "title \"B quoted\"\r\nlinux /k.efi\r\noptions 'x y'\r\n"} })
        (case nul {|t| abc $t {"loader/loader.conf": $"timeout 1\n(char nul)default b.conf\n"} })
        (case utf-16 {|t| abc $t {"loader/loader.conf": (bytes build 0x[ff fe] ("timeout 1\n" | utf16))} })
        (case bad-utf-8 {|t|
            abc $t {"loader/entries/a.conf": (bytes build ("title " | encode ascii) 0x[ff fe 41 c3] ("\nlinux /k.efi\noptions " | encode ascii) 0x[e4 f6 3d f0 9f 98 ba] (" x\n" | encode ascii))}
        })
        (case debug (do $config "timeout 1" "log-level debug") {smbios: [$"($SCHEMA)loglevel=debug"]})
    ]
}

def entries []: nothing -> list<record> {
    let force = (conf "timeout menu-force")
    let entry = {|...lines| {|t| one $t $lines } }
    let returns = {|status| {|t| one $t ["linux /k.efi" $"options test.return=($status)"] } }
    [
        (case returns {|t| abc $t ($force | merge {"loader/entries/a.conf": (text "title A" "linux /k.efi" "options test.return=0")}) } {steps: (keys "3" $ENTER $UP $ENTER)})
        (case fails (do $returns "8000000000000007"))
        (case fails-reboot {|t| do (do $returns "8000000000000007") $t | merge (conf "reboot-on-error yes") })
        (case fails-counted {|t| {"k.efi": $t.kernel, "loader/entries/a+3.conf": (text "title A" "linux /k.efi" "options test.return=8000000000000007")} })
        # Upstream's crashes, see accepted.nuon.
        (case unsupported (do $returns "8000000000000003") {timeout: 20})
        (case no-program {|t| abc $t (conf "default x.conf" | merge {"loader/entries/x.conf": (text "title X" "linux /x.efi"), "x.efi": (bytes build ("MZ" | encode ascii) (noise 5000 x))}) })
        (case other-processor {|t| abc $t (conf "default x.conf" | merge {"loader/entries/x.conf": (text "title X" "linux /x.efi"), "x.efi": ($t.kernel | patch [machine 0xaa64])}) })
        (case other-processor-32 {|t| abc $t (conf "default x.conf" | merge {"loader/entries/x.conf": (text "title X" "linux /x.efi"), "x.efi": ($t.kernel | patch [machine 0x14c])}) })
        (case all-keys {|t| abc $t ($force | merge {
            "loader/entries/a.conf": ""
            "loader/entries/x.conf": (text "title  A title with blanks " "version 1.2" "machine-id 0123456789abcdef0123456789abcdef" "sort-key zz" "linux //k.efi" "initrd /i1"
                "initrd i2" "initrd /empty" "options a=1" "options  b=2" "architecture X64" "devicetree /nothing" "extra /foo.cred" "unknown bar" "profile 3")
            "i1": "abcde", "i2": "0123456789", "empty": ""
        }) } {steps: (keys p " " " " " " " " " " "3" $ENTER)})
        (case bad-entries {|t| abc $t ($force | merge {
            "loader/entries/1.conf": (text "title none")
            "loader/entries/2.conf": (text "title two kinds" "linux /k.efi" "efi /k.efi")
            "loader/entries/3.conf": (text "title other arch" "linux /k.efi" "architecture aa64")
            "loader/entries/4.conf": (text "title missing" "linux /nothing")
            "loader/entries/5.conf": (text "title ourselves" "efi /EFI/systemd/systemd-bootx64.efi")
            "loader/entries/auto-6.conf": (text "title auto" "linux /k.efi")
            "loader/entries/.7.conf": (text "title dot" "linux /k.efi")
            "loader/entries/8.txt": (text "title txt" "linux /k.efi")
            "loader/entries/9.conf": (text "title bad profile" "linux /k.efi" "profile x")
            "loader/entries/dir.conf": null
        }) } {steps: (keys p " " q $QUIT)})
        (case names {|t| abc $t (conf "timeout menu-force" "default ABC.conf" | merge {"loader/entries/AbC.conf": (text "title x" "linux /K.EFI")}) } {steps: (keys p " " " " " " " " " " q $ENTER)})
        (case initrd-missing (do $entry "linux /k.efi" "initrd /nothing"))
        (case initrd-directory {|t| one $t ["linux /k.efi" "initrd /d"] {"d": null} } {timeout: 20, expect: ["Error preparing initrd"]})
        (case initrd-empty {|t| one $t ["linux /k.efi" "options x" "initrd /e" "initrd /e"] {"e": ""} })
        (case initrd-last-empty {|t| one $t ["linux /k.efi" "options x" "initrd /i" "initrd /e"] {"i": "123", "e": ""} })
        (case extras {|t| {
            "u.efi": (uki $t)
            "loader/entries/a.conf": (text "title A" "uki /u.efi" "options x=1" ...([/x/foo.cred /x/bar.CRED /x/a.sysext.raw /x/b.confext.raw /x/unknown.txt /x/none.cred /x /x/empty.cred /x/ü.cred] | each {|x| $"extra ($x)" }))
            "x/foo.cred": "secret", "x/bar.CRED": "s", "x/a.sysext.raw": "raw!", "x/b.confext.raw": "conf", "x/unknown.txt": "t", "x/empty.cred": "", "x/ü.cred": "1"
        } })
        (case entry-profile {|t| {"u.efi": (uki $t), "loader/entries/a.conf": (text "title A" "uki /u.efi" "profile 2")} })
        (case entry-devicetree {|t| one $t ["linux /k.efi" "devicetree /d"] {"d": (small-dtb)} })
        (case entry-devicetree-short {|t| one $t ["linux /k.efi" "devicetree /d"] {"d": "short"} })
        (case smbios-entries {|t| abc $t $force } {
            smbios: [
                $"($SCHEMA)entries-extra:s.conf=(text 'title SMB' 'linux /k.efi' 'options s=1')", $"($SCHEMA)entries-extra:bad=(text 'title X' 'linux /k.efi')"
                $"($SCHEMA)entries-extra:t+3.conf=(text 'title T' 'linux /k.efi')", $"($SCHEMA)kernel-cmdline-extra=extra=1 extra=2"
            ]
            steps: (keys p " " " " " " " " " " " " " " $HOME l l l $ENTER)
        })
        (case smbios-options (do $entry "linux /k.efi") {smbios: [$"($SCHEMA)kernel-cmdline-extra=extra=1"]})
        (case sort {|t|
            {
                z1: ["title S" "sort-key a" "version 1"], z2: ["title S" "sort-key a" "version 1.10"], z3: ["title S" "sort-key a" "version 1.9"], z4: ["title S" "sort-key a"]
                m1: ["title S" "sort-key a" "version 1" $"machine-id ('' | fill --character 1 --width 32)"], m2: ["title S" "sort-key a" "version 1" $"machine-id ('' | fill --character 2 --width 32)"]
                o1: ["title S" "sort-key b"], "foo-5.10": ["title S"], "foo-5.9": ["title S"], "foo-5.10~rc1": ["title S"], bar: [], BAZ: [], p1: ["title S" "sort-key a" "version 1" "profile 1"]
            } | items {|n, lines| [$"loader/entries/($n).conf" (text "linux /k.efi" ...$lines)] } | into record | merge {"k.efi": $t.kernel} | merge $force
        } {steps: (keys $QUIT)})
        # Boot counting
        (case tries {|t| {"k.efi": $t.kernel, "loader/entries/a+3.conf": (text "title A" "linux /k.efi")} })
        (case tries-2 {|t| {"k.efi": $t.kernel, "loader/entries/foo+2-1.conf": (text "title A" "linux /k.efi")} | merge $force } {steps: (keys p " " " " q $ENTER)})
        (case tries-0 {|t| {
            "k.efi": $t.kernel, "loader/entries/a+0-3.conf": (text "title A" "linux /k.efi"), "loader/entries/b+0-1.conf": (text "title B" "linux /k.efi")
            "loader/entries/0.conf": (text "title Zero" "linux /k.efi")
        } | merge $force } {steps: (keys "2" $ENTER)})
        (case tries-names {|t|
            ["a+x" "b+1-" "c+1-2x" "d+1+2" "e+99999999999" "f+2147483647-2147483647" "g+3-" "h+" "+1" "i+1-2-3"]
            | each {|n| [$"loader/entries/($n).conf" (text $"title ($n)" "linux /k.efi")] } | into record | merge {"k.efi": $t.kernel} | merge $force
        } {steps: (keys p " " " " " " " " " " " " " " " " " " " " q "1" $ENTER)})
        (case tries-image {|t| {"EFI/Linux/u+2.efi": (uki $t)} })
        (case tries-read-only {|t| {"EFI/Linux/u+2.efi": (uki $t)} | merge (conf "log-level debug") } {read_only: ["EFI/Linux/u+2.efi"]})
        (case tries-efi {|t| {"k.efi": $t.kernel, "loader/entries/a+3.conf": (text "title A" "efi /k.efi")} })
        (case tries-frozen {|t| {"k.efi": $t.kernel, "loader/entries/a+3.conf": (text "title A" "linux /k.efi")} } {frozen: true})
        # Unified kernel images
        (case image {|t| {"EFI/Linux/Foo.efi": (uki $t)} })
        (case image-names {|t|
            {
                a: {ID: i, NAME: N, VERSION_ID: "2"}, b: {IMAGE_ID: img, IMAGE_VERSION: "7", ID: i}, c: {ID: only, BUILD_ID: b1}, d: {VERSION: "1"}, auto-x: {ID: x}, ".y": {ID: y}
            } | items {|n, fields| [$"EFI/Linux/($n).efi" ($t.kernel | add-sections [[.osrel (os-release $fields)]])] } | into record
            | merge {"EFI/Linux/e.efi": $t.kernel, "EFI/Linux/f.efi": "no", "EFI/Linux/dir.efi": null} | merge $force
        } {steps: (keys p " " " " " " " " " " " " q $QUIT)})
        (case image-profiles {|t| {"EFI/Linux/p+3.efi": (uki $t P [
            (profile {ID: main, TITLE: Main}) [.cmdline ("main=1" | encode ascii)] (profile {ID: Second}) [.cmdline ("second=1" | encode ascii)] (profile {TITLE: Third}) (profile {X: y})
            [.osrel (os-release {ID: q, NAME: Q})]
        ])} | merge $force } {steps: (keys p " " " " " " " " " " " " " " q "2" $ENTER)})
        (case image-profile-edit {|t| {"EFI/Linux/p.efi": (uki $t P [(profile {ID: main}) (profile {ID: Second})])} | merge (conf "timeout menu-force" "default p.efi@second") } {steps: (keys e x $ENTER)})
        (case image-ourselves {|t| {"EFI/Linux/sd.efi": $t.boot} | merge $force } {steps: (keys p " " " " q $QUIT)})
        # Automatic entries
        (case automatic {|t| {
            "EFI/Microsoft/Boot/bootmgfw.efi": $t.kernel, "EFI/Microsoft/Boot/BCD": "bad", "shellx64.efi": $t.kernel, "EFI/BOOT/BOOTX64.EFI": $t.kernel, "System/Library/CoreServices/boot.efi": $t.kernel
        } | merge $force } {steps: (keys a w s w $ENTER)})
        (case automatic-default {|t| {"EFI/BOOT/BOOTX64.EFI": $t.kernel} })
        (case automatic-ourselves {|t| {"EFI/BOOT/BOOTX64.EFI": $t.boot, "shellx64.efi": $t.kernel} | merge $force } {steps: (keys $QUIT)})
        (case automatic-grub {|t| {"EFI/BOOT/BOOTX64.EFI": $t.kernel, "EFI/BOOT/GRUBX64.EFI": $t.boot, "shellx64.efi": $t.kernel} | merge $force } {steps: (keys $QUIT)})
        (case automatic-none {|t| {"EFI/Microsoft/Boot/bootmgfw.efi": $t.kernel} | merge (conf "timeout menu-force" "auto-entries no" "auto-reboot yes" "auto-poweroff yes") } {steps: (keys $DOWN $DOWN $ENTER)})
        (case automatic-poweroff {|t| conf "timeout menu-force" "auto-firmware no" "auto-poweroff yes" } {steps: (keys --start "Power Off" $ENTER)})
        ...([corrupt description-bad-type description-empty description-missing description-too-small displayorder-bad-name displayorder-bad-size displayorder-bad-type empty win10] | each {|n|
            case $"windows-($n)" {|t| {"EFI/Microsoft/Boot/bootmgfw.efi": $t.kernel, "EFI/Microsoft/Boot/BCD": (open --raw $"($t.tools)/bcd/($n).bcd" | into binary)} | merge $force } {steps: (keys $QUIT)}
        })
    ]
}

def disks []: nothing -> list<record> {
    let force = (conf "timeout menu-force")
    let debug = {smbios: [$"($SCHEMA)loglevel=debug"]}
    let hybrid = [-append_partition "2" "0xef" fat -appended_part_as_gpt -e --interval:appended_partition_2:all:: -no-emul-boot]
    # The file system is both an El Torito image and a partition of the GPT, or only the former.
    let iso = {|arguments: list<string>| {
        size: 24, image: "{dir}/iso", prepare: {|d|
            open --raw $"($d)/disk" | into binary | bytes at (1024 * 1024)..<(25 * 1024 * 1024) | save --raw $"($d)/fat"
            mkdir $"($d)/files"
            "x" | save $"($d)/files/x"
            do { cd $d; ^xorriso -as mkisofs -o iso -V X ...$arguments files } | complete | if $in.exit_code != 0 { error make {msg: $in.stderr} }
        }
    } }
    # Writes over a part of the GPT, given as [OFFSET BYTES] pairs. A negative offset is one from the end.
    let damage = {|...changes: list<any>| {|d|
        let size = (ls --full-paths $"($d)/disk" | get 0.size | into int)
        for c in $changes { $c.1 | ^dd $"of=($d)/disk" bs=1 $"seek=(if $c.0 < 0 { $size + $c.0 } else { $c.0 })" conv=notrunc status=none }
    } }
    [
        (case second-partition {|t| abc $t $force } {
            xbootldr: {|t| {
                "EFI/Linux/x.efi": (uki $t X), "loader/entries/x1+2.conf": (text "title X1" "linux /kx.efi" "initrd /ix"), "kx.efi": $t.kernel, "ix": "xx"
                "loader/entries/a.conf": (text "title A" "linux /kx.efi")
            } }
            steps: (keys p " " " " " " " " " " " " " " " " q "1" $ENTER)
        })
        (case second-partition-tries {|t| {} } {xbootldr: {|t| {"loader/entries/x1+2.conf": (text "title X1" "linux /kx.efi" "initrd /ix"), "kx.efi": $t.kernel, "ix": "xx"} }})
        (case second-partition-debug {|t| abc $t (conf "timeout 1") } ({xbootldr: {|t| {"a": "b"} }} | merge $debug))
        (case sectors-of-4096 {|t| abc $t $force } ({sector: 4096, xbootldr: {|t| {"EFI/Linux/x+2.efi": (uki $t X)} }, steps: (keys p " " " " " " q "1" $ENTER)} | merge $debug))
        ...([
            [header [[572 0x[ff]]]]
            [entries [[1084 0x[ff]]]]
            [both [[572 0x[ff]] [1084 0x[ff]] [-452 0x[ff]]]]
            [size [[596 0x[40]]]]
        ] | each {|g|
            case $"bad-gpt-($g.0)" {|t| abc $t $force } ({xbootldr: {|t| {"EFI/Linux/x.efi": (uki $t X)} }, prepare: (do $damage ...$g.1), steps: (keys $QUIT)} | merge $debug)
        })
        (case cd {|t| abc $t } (do $iso $hybrid | merge {cd: true} | merge $debug))
        (case cd-on-a-stick {|t| abc $t } (do $iso $hybrid | merge $debug))
        (case cd-without-gpt {|t| abc $t } (do $iso [-graft-points fat=fat -e fat -no-emul-boot] | merge {cd: true} | merge $debug))
        (case frozen {|t| abc $t } {frozen: true})
        # Random seeds
        (case seed-read-only {|t| abc $t (conf "log-level debug" | merge {"loader/random-seed": (noise 32 seed)}) } {read_only: [loader/random-seed]})
        (case seed-long {|t| abc $t {"loader/random-seed": (noise 100 seed)} })
        (case seed-short {|t| abc $t {"loader/random-seed": "x"} })
        (case seed-large {|t| abc $t {"loader/random-seed": (noise 40000 seed)} })
        (case seed-token {|t| abc $t } {launch: [(var-hex LoaderSystemToken (noise 32 token))]})
        (case seed-without-generator {|t| abc $t } {rng: false, cpu: qemu64})
        # Without a generator all that goes into the seeds is the same for both, if they start in the same second. So the seeds have to be, too.
        ...([[values-long 64] [values-short 5] [values 32]] | each {|s|
            case $"seed-($s.0)" {|t| abc $t {"loader/random-seed": (noise $s.1 seed)} } {
                rng: false, cpu: qemu64, qemu: [-rtc "base=2026-01-01T00:00:00,clock=vm"], launch: [(var-hex LoaderSystemToken (noise 32 token))]
                check: {|said, read| [
                    $"check: the file is (do $read loader/random-seed | encode hex)"
                    $"check: the kernel has ($said | decode 'iso-8859-1' | parse --regex '@seed ([0-9a-f]{64})' | get --optional 0.capture0)"
                ] }
                expect: ["the file is [0-9A-F]{64}" "the kernel has [0-9a-f]{64}"]
            }
        })
        # Drivers that are none: no file system for UEFI is in nixpkgs.
        (case drivers {|t| abc $t {"EFI/systemd/drivers/foox64.efi": $t.kernel, "EFI/systemd/drivers/barx64.efi": "bad", "EFI/systemd/drivers/other.efi": $t.kernel} })
        # Started by QEMU, without a disk that it is on
        (case from-memory {|t| one $t ["linux /k.efi"] ($force | merge {"loader/entries/a+3.conf": (text "title A3" "linux /k.efi")}) } {from_memory: true, steps: (keys p q $ENTER)})
        (case from-memory-debug {|t| abc $t } ({from_memory: true} | merge $debug))
    ]
}

def network []: nothing -> list<record> {
    const HOST = "http://10.0.2.100"
    let force = (conf "timeout menu-force")
    let remote = {|url| {smbios: [$"($SCHEMA)entries-extra:a.conf=(text 'title Remote' $'uki-url ($url)' 'options r=1')" $"($SCHEMA)timeout=menu-force"], timeout: 90} }
    let image = {|t| {"loader/entries/i.conf": (text "title In the image" "linux /k.efi"), "k.efi": $t.kernel} }
    [
        (case http-entry {|t| {"loader/entries/a.conf": (text "title URL" "options x=1" $"uki-url ($HOST)/k/foo.efi")} } {www: {|t| {"k/foo.efi": $t.kernel} }, timeout: 90})
        (case http-entry-image {|t| {"loader/entries/a.conf": (text "title URL" $"uki-url ($HOST)/u.efi")} | merge $force } {www: {|t| {"u.efi": (uki $t)} }, timeout: 90, steps: (keys p q $ENTER)})
        (case http-missing {|t| {"loader/entries/a.conf": (text "title URL" $"uki-url ($HOST)/nothing.efi")} | merge $force } {www: {|t| {"x": ("x" | encode ascii)} }, timeout: 90, steps: (keys $ENTER)})
        (case http-without-network {|t| {
            "loader/entries/a.conf": (text "title URL" "uki-url http://example.invalid/foo.efi"), "loader/entries/b.conf": (text "title relative" "uki-url :foo.efi")
        } | merge (conf "timeout menu-force" "default a.conf") } {timeout: 90, steps: (keys p " " " " q $ENTER)})
        # systemd-boot itself, on the image of a disk
        (case http-disk {|t| {} } (do $remote $"($HOST)/d/foo.efi" | merge {
            url: $"($HOST)/d/sd.img", www: {|t| {"d/sd.img": (do $image $t | merge {"EFI/BOOT/BOOTX64.EFI": $t.boot}), "d/foo.efi": $t.kernel} }, steps: (keys p " " " " " " q $DOWN $ENTER)
        }))
        (case http-disk-entry {|t| {} } (do $remote "foo.efi" | merge {
            url: $"($HOST)/d/sd.img", www: {|t| {"d/sd.img": (do $image $t | merge {"EFI/BOOT/BOOTX64.EFI": $t.boot})} }, steps: (keys $UP $ENTER)
        }))
        (case http-disk-relative {|t| {} } (do $remote ":foo.efi" | merge {
            url: $"($HOST)/d/sd.img", www: {|t| {"d/sd.img": {"EFI/BOOT/BOOTX64.EFI": $t.boot}, "d/foo.efi": $t.kernel, "d/:foo.efi": $t.kernel} }, steps: (keys p " " " " q $ENTER)
        }))
        (case http-program {|t| {} } {url: $"($HOST)/sd.efi", www: {|t| {"sd.efi": $t.boot} }, timeout: 90, steps: (steps [$"ailed|($MENU)" $QUIT])})
    ]
}

def security []: nothing -> list<record> {
    let force = (conf "timeout menu-force")
    let enroll = {|...lines| conf "timeout menu-force" ...$lines }
    let keys_auto = {|...lines| {|t| abc $t (do $enroll ...$lines | merge (key-files $t)) } }
    let keys_mine = {|...lines| {|t| abc $t (do $enroll ...$lines | merge (key-files $t mine)) } }
    let signed = {|t, more| abc $t {"k.efi": (do $t.sign $t.kernel)} | merge $more }
    let hardware = ({prepare: {|d| bios-of-hardware | save --raw $"($d)/bios" }} | merge $HARDWARE)
    let fails = (keys $ENTER $QUIT)
    let windows = {|t| {"EFI/Microsoft/Boot/bootmgfw.efi": $t.kernel} | merge (conf "timeout menu-force" "reboot-for-bitlocker yes") }
    let bitlocker = {
        tpm: true, steps: (keys $ENTER)
        prepare: {|d| bytes build 0x[eb 58 90] ("-FVE-FS-" | encode ascii) (zeros 1048565) | save --raw $"($d)/bitlocker" }
        qemu: [-drive "if=none,id=bitlocker,format=raw,file={dir}/bitlocker" -device "virtio-blk-pci,drive=bitlocker"]
    }
    # An EFI_LOAD_OPTION with an empty path
    let windows_option = (bytes build (le 1) (le 4 2) ($"Windows Boot Manager(char nul)" | utf16) 0x[7f ff 04 00])
    let option = {|number, order| {launch: [$"var-global=Boot($number):7:($windows_option | encode hex)" $"var-global=BootOrder:7:($order | encode hex)"]} }
    [
        # Keys
        (case keys-off {|t| abc $t {"loader/loader.conf": "secure-boot-enroll off\n", "loader/keys/auto/db.auth": "x"} })
        ...([manual if-safe] | each {|m|
            case $"keys-bad-($m)" {|t| abc $t (do $enroll $"secure-boot-enroll ($m)" | merge {"loader/keys/auto/db.auth": "x", "loader/keys/other/PK.auth": "x"}) } {steps: (keys p " " " " " " " " " " " " " " q $END $ENTER " " $QUIT)}
        })
        (case keys-bad-force {|t| abc $t (do $enroll "secure-boot-enroll force" "secure-boot-enroll-timeout-sec 2" | merge {"loader/keys/auto/db.auth": "x", "loader/keys/other/PK.auth": "x"}) }
            ($hardware | merge {steps: (steps ["in 1s" " "] [$MENU $UP] ["" $UP] ["" $ENTER] ["in 13s" x] [$MENU $QUIT])}))
        (case enroll-manual (do $keys_mine "secure-boot-enroll manual") {keys: true, steps: (keys $END $ENTER)})
        (case enroll-manual-not (do $keys_mine "secure-boot-enroll manual") ($hardware | merge {keys: true, steps: (steps [$MENU $END] ["" $UP] ["" $UP] ["" $ENTER] ["in [0-9]+s" " "] [$MENU $QUIT])}))
        (case enroll-manual-count (do $keys_mine "secure-boot-enroll manual" "secure-boot-enroll-timeout-sec 2") ($hardware | merge {keys: true, steps: (keys $END $UP $UP $ENTER)}))
        (case enroll-if-safe (do $keys_auto "secure-boot-enroll if-safe") {keys: true})
        (case enroll-if-safe-hardware (do $keys_auto "secure-boot-enroll if-safe") ($hardware | merge {keys: true, steps: (keys p " " " " " " " " q $QUIT)}))
        (case enroll-force (do $keys_auto "secure-boot-enroll force" "secure-boot-enroll-timeout-sec 1") ($hardware | merge {keys: true}))
        (case enroll-force-hidden (do $keys_auto "secure-boot-enroll force" "secure-boot-enroll-timeout-sec hidden" "secure-boot-enroll-action shutdown") ($hardware | merge {keys: true}))
        (case enroll-unsigned {|t|
            let files = (key-files $t)
            abc $t (do $enroll "secure-boot-enroll force" | merge $files | merge {"loader/keys/auto/PK.auth": ($files."loader/keys/auto/PK.auth" | without-signature)})
        } {keys: true})
        (case enroll-dbx {|t|
            # A hash that nothing has, for db without a signature: there are no keys yet that would ask for one.
            let list = (bytes build 0x[26 16 c4 c1 4c 50 92 40 ac a9 41 f9 36 93 43 28] (le 76) (le 0) (le 48) (zeros 16) (noise 32 dbx))
            let db = (key-files $t | get "loader/keys/auto/db.auth" | without-signature | bytes at 0..<40)
            abc $t (do $enroll "secure-boot-enroll force" | merge (key-files $t auto {"loader/keys/auto/dbx.auth": (bytes build $db $list)}))
        } {keys: true})
        (case enroll-dbx-bad {|t| abc $t (do $enroll "secure-boot-enroll force" | merge (key-files $t auto {"loader/keys/auto/dbx.auth": "x"})) } {keys: true, steps: (keys $QUIT)})
        (case enroll-incomplete {|t| abc $t (do $enroll "secure-boot-enroll force" | merge (key-files $t | reject "loader/keys/auto/PK.auth")) } {keys: true, steps: (keys $QUIT)})
        (case enroll-off (do $keys_auto "secure-boot-enroll off") {keys: true, steps: (keys $QUIT)})
        # Then it goes on with what is signed.
        (case enroll-and-boot {|t| do $signed $t ({"loader/loader.conf": "secure-boot-enroll force\n"} | merge (key-files $t)) } {keys: true, reboot: true, signed: true})

        # With the keys enrolled
        (case secure {|t| do $signed $t {} } {secure_boot: true})
        (case secure-tpm {|t| do $signed $t {} } {secure_boot: true, tpm: true})
        (case secure-status {|t| do $signed $t $force } {secure_boot: true, steps: (keys p " " q $ENTER)})
        (case secure-refused {|t| abc $t $force } {secure_boot: true, steps: $fails})
        (case secure-edit {|t| do $signed $t $force } {secure_boot: true, steps: (keys e x $ENTER)})
        (case secure-image {|t| {"EFI/Linux/a.efi": (do $t.sign (uki $t))} | merge $force } {secure_boot: true, steps: (keys e x $ENTER)})
        (case secure-image-refused {|t| {"EFI/Linux/a.efi": (uki $t)} | merge $force } {secure_boot: true, steps: $fails})
        (case secure-options {|t| {"u.efi": (do $t.sign (uki $t)), "loader/entries/a.conf": (text "title A" "uki /u.efi" "options more=1")} } {secure_boot: true})
        (case secure-devicetree {|t| do $signed $t (conf "default a.conf" | merge {"loader/entries/a.conf": (text "title A" "linux /k.efi" "devicetree /d"), "d": (small-dtb)}) } {secure_boot: true})
        (case secure-smbios {|t| do $signed $t {} } {secure_boot: true, smbios: [$"($SCHEMA)kernel-cmdline-extra=extra=1" $"($SCHEMA)entries-extra:s.conf=(text 'title SMB' 'linux /k.efi' 'options s=1')"]})
        (case secure-enroll {|t| do $signed $t (do $enroll "secure-boot-enroll force" | merge (key-files $t)) } {secure_boot: true, keys: true, steps: (keys p " " " " " " " " q $QUIT)})
        (case secure-drivers {|t| do $signed $t {"EFI/systemd/drivers/foox64.efi": $t.kernel, "EFI/systemd/drivers/barx64.efi": (do $t.sign $t.kernel)} } {secure_boot: true})
        (case secure-ourselves {|t| do $signed $t ({"EFI/BOOT/BOOTX64.EFI": (do $t.sign $t.boot)} | merge $force) } {secure_boot: true, steps: (keys $QUIT)})
        (case shim {|t| abc $t $force } {secure_boot: true, launch: ["shim=old"], steps: (keys $ENTER)})
        (case shim-signed {|t| do $signed $t {} } {secure_boot: true, launch: ["shim=old"]})
        (case shim-drivers {|t| abc $t ($force | merge {"EFI/systemd/drivers/foox64.efi": $t.kernel}) } {secure_boot: true, launch: ["shim=old"], steps: (keys p q $ENTER)})
        (case shim-image {|t| {"u.efi": (uki $t), "loader/entries/a.conf": (text "title A" "uki /u.efi" "options more=1")} } {secure_boot: true, launch: ["shim=old"]})
        (case shim-refuses {|t| abc $t $force } {secure_boot: true, launch: ["shim=refuses"], steps: $fails})
        (case shim-refuses-signed {|t| do $signed $t {} } {secure_boot: true, launch: ["shim=refuses"]})
        (case shim-new {|t| abc $t $force } {secure_boot: true, launch: ["shim=new"], steps: $fails})
        (case shim-not-secure {|t| abc $t } {launch: ["shim=old"]})

        # TPM
        (case tpm {|t| one $t ["linux /k.efi" "options opt=a" "initrd /i"] (conf "timeout 1" | merge {"i": "initrd"}) } {tpm: true})
        (case tpm-smbios {|t| abc $t } {tpm: true, smbios: [$"($SCHEMA)loglevel=info" "x=y" $"($SCHEMA)kernel-cmdline-extra=more"]})
        (case tpm-extras {|t| {
            "u.efi": (uki $t), "loader/entries/a.conf": (text "title A" "uki /u.efi" "options x=1" "extra /x/foo.cred" "extra /x/a.sysext.raw" "extra /x/b.confext.raw")
            "x/foo.cred": "secret", "x/a.sysext.raw": "raw!", "x/b.confext.raw": "conf"
        } } {tpm: true})
        (case tpm-edit {|t| {"EFI/Linux/a.efi": (uki $t)} | merge $force } {tpm: true, steps: (keys p q e z $ENTER)})
        (case bitlocker {|t| do $windows $t } $bitlocker)
        (case bitlocker-restarts {|t| do $windows $t } ($bitlocker | merge (do $option "0042" 0x[42 00 01 00])))
        (case bitlocker-letter {|t| do $windows $t } ($bitlocker | merge (do $option "00AB" 0x[ab 00])))
        (case bitlocker-not {|t| do $windows $t } {tpm: true, steps: (keys $ENTER)})
        (case bitlocker-no-tpm {|t| do $windows $t } {steps: (keys $ENTER)})

        (case hardware {|t| abc $t (conf "timeout 2") } $hardware)
    ]
}

# SMBIOS type 0 without the bit for virtual machines, which QEMU always sets.
def bios-of-hardware []: nothing -> binary {
    bytes build 0x[00 18 00 00 01 02 00 e8 03 00 08 00 00 00 00 00 00 00 00 08 01 00 ff ff] ($"vendor(char nul)1.0(char nul)01/01/2026(char nul)(char nul)" | encode ascii)
}

def linux []: nothing -> list<record> {
    let entry = ["linux /linux" "initrd /linux-initrd" "initrd /i2" "options console=ttyS0 panic=1 loglevel=4 foo=bar"]
    let files = {|t, more| {"linux": $t.linux, "linux-initrd": $t.linux_initrd, "i2": (cpio [x2 ("second" | encode ascii)]), "loader/entries/a.conf": (text "title Linux" ...$entry)} | merge $more }
    let more = {linux: true, size: 128, timeout: 90}
    [
        (case linux {|t| do $files $t {} | rename --column {"loader/entries/a.conf": "loader/entries/a+3.conf"} } $more)
        (case linux-tpm {|t| do $files $t {} } ($more | merge {tpm: true}))
        (case linux-edit {|t| do $files $t (conf "timeout menu-force") } ($more | merge {steps: (keys e n e w "=" "1" " " $ENTER)}))
        (case linux-secure {|t| do $files $t {"linux": (do $t.sign $t.linux)} } ($more | merge {secure_boot: true}))
    ]
}

# Disks and variables at random: {name, files, ...} like above
def at-random [i: int, seed: int]: nothing -> record {
    let pick = {|what, ...from| let list = ($from | flatten); $list | get (pick ($list | length) $seed $i $what) }
    let chance = {|what, percent| (pick 100 $seed $i $what) < $percent }
    let words = [A b foo Foo "1.2" "1.10" "1.9~rc1" ä "x y" "  " "\t" '"q"' "'s'" ("" | fill --character a --width 90) "\u{1}" "%s" "+3" "@1" "auto-" .conf "-" '\' "/"]
    let words_of = {|what, n| 0..<(pick ($n + 1) $seed $i $what) | each {|k| $words | get (pick ($words | length) $seed $i $what $k) } | str join " " }
    let files = ["/k.efi" "/k.efi" "/k.efi" '\k.efi' "//k.efi" "k.efi" "/K.EFI" "/nothing" "/dir" "/u.efi" "/bad.efi" "/i" "" "/x/../k.efi"]
    let entry = {|what|
        let lines = (0..<(pick 13 $seed $i $what lines) | each {|l|
            let one_of = {|...list| $list | get (pick ($list | length) $seed $i $what $l key) }
            let key = (do $one_of title title linux linux linux efi uki options options initrd initrd version machine-id sort-key architecture devicetree extra profile uki-url other "#title" TITLE devicetree-overlay)
            let value_of = {|...list| $list | get (pick ($list | length) $seed $i $what $l value) }
            let value = (match $key {
                linux | efi | uki => { do $value_of ...$files }
                # There is a case for a directory.
                initrd => { do $value_of ...$files | str replace "/dir" "/nothing" }
                devicetree => { do $value_of /dt /nothing }
                extra => { do $value_of /x.cred /x.sysext.raw /nothing.cred /y }
                architecture => { do $value_of x64 X64 aa64 "" x86-64 }
                profile => { do $value_of "0" "1" "2" x "99999999999" }
                uki-url => { do $value_of http://h/x.efi ":x.efi" x }
                machine-id => { do $value_of ("" | fill --character 1 --width 32) ("" | fill --character f --width 32) short }
                _ => { do $words_of [$what $l words] 3 }
            })
            let separator = ([" " " " " " "\t" "  " "=" ""] | get (pick 7 $seed $i $what $l separator))
            let end = (["\n" "\n" "\n" "\r\n" " \n"] | get (pick 5 $seed $i $what $l end))
            $"(['' '' ' ' "\t"] | get (pick 4 $seed $i $what $l begin))($key)($separator)($value)($end)"
        })
        let text = ($lines | str join | encode utf-8)
        let n = ($text | bytes length)
        # A few bytes are something else.
        0..<([0 0 0 1 3] | get (pick 5 $seed $i $what damage)) | reduce --fold $text {|k, b|
            if $n == 0 { return $b }
            let at = (pick $n $seed $i $what $k at)
            bytes build (if $at == 0 { 0x[] } else { $b | bytes at 0..<$at }) (le (pick 256 $seed $i $what $k byte) 1) ($b | bytes at ($at + 1)..)
        }
    }
    let name = {|what| $"(do $pick [$what name] a b B foo-1.10 foo-1.9 foo auto-x 'z z' ä ('' | fill --character l --width 60))(do $pick [$what tries] '' '' '+3' '+0' '+2-1' '+0-3' '+x' '+1-' '+-1')" }
    let image = {|t, what|
        let fields = ([ID NAME PRETTY_NAME IMAGE_ID IMAGE_VERSION VERSION VERSION_ID BUILD_ID] | where {|f| do $chance [$what $f] 50 } | each {|f| [$f (do $pick [$what $f value] i "1" "Name x" "2.1")] } | into record)
        let profiles = (0..<([0 0 1 3] | get (pick 4 $seed $i $what profiles)) | each {|k|
            [(profile ([ID TITLE X] | where {|f| do $chance [$what $k $f] 50 } | each {|f| [$f (do $words_of [$what $k $f] 1)] } | into record)) ...(if (do $chance [$what $k cmdline] 50) { [[.cmdline ("p" | encode ascii)]] } else { [] })]
        } | flatten)
        let b = ($t.kernel | add-sections [[.osrel (os-release $fields)] [.cmdline (do $pick [$what cmdline] ("a b" | encode ascii) (" x\n" | encode ascii) 0x[ff] 0x[78 00 79])] ...$profiles])
        if (do $chance [$what damage] 30) {
            let at = 64 + (pick 1436 $seed $i $what at)
            bytes build ($b | bytes at 0..<$at) (le (pick 256 $seed $i $what byte) 1) ($b | bytes at ($at + 1)..)
        } else { $b }
    }
    let config = (0..<(pick 7 $seed $i config) | each {|l|
        let key = (do $pick [$l key] default default preferred editor auto-entries auto-firmware auto-poweroff auto-reboot console-mode log-level reboot-on-error secure-boot-enroll timeout junk)
        let value = (match $key {
            default => { do $pick [$l value] a* @saved foo-1.* * b.conf "[a-f]*" auto-* x }
            preferred => { do $pick [$l value] b* @saved foo* }
            console-mode => { do $pick [$l value] keep max auto "0" "1" "99" }
            log-level => { do $pick [$l value] debug err info x }
            _ => { do $pick [$l value] yes no "1" x "" }
        })
        $"($key) ($value)"
    })
    let make = {|t|
        let fixed = {
            "k.efi": $t.kernel, "u.efi": (uki $t (do $pick u U "" ("" | fill --character a --width 60)) [(profile {ID: p1, TITLE: (do $pick title One "")}) [.cmdline ("one=1" | encode ascii)]])
            "bad.efi": (bytes build ("MZ" | encode ascii) (noise 200 $seed $i)), "i": (do $pick i "" init ("" | fill --character x --width 5000)), "x.cred": c, "x.sysext.raw": r, "y": y
            "dt": (if (do $chance dt 50) { 0x[] } else { bytes build 0x[d0 0d fe ed] (zeros 60) }), "dir": null, "loader/loader.conf": (text ...$config "timeout menu-force")
        }
        let automatic = ([[EFI/Microsoft/Boot/bootmgfw.efi $t.kernel] [shellx64.efi $t.kernel] [EFI/BOOT/BOOTX64.EFI (if (do $chance bad-default 50) { $t.kernel } else { "bad" | encode ascii })]] | where {|f| do $chance $f.0 30 } | into record)
        let entries = (0..<(pick 8 $seed $i entries) | each {|e| [$"loader/entries/(do $name [entry $e])(do $pick [$e extension] .conf .conf .conf .conf .conf .conf .CONF .txt)" (do $entry $e)] })
        let images = (0..<(do $pick images 0 0 1 2) | each {|e| [$"EFI/Linux/(do $name [image $e])(do $pick [$e image-extension] .efi .efi .efi .efi .efi .EFI .x)" (do $image $t $e)] })
        # Names that are the same but for the case are one file.
        [...($fixed | transpose name data) ...($automatic | transpose name data) ...([...$entries ...$images] | each {|f| {name: $f.0, data: $f.1} })]
        | uniq-by --ignore-case name | each {|f| [$f.name $f.data] } | into record
    }
    let variables = ([LoaderEntryDefault LoaderEntryOneShot LoaderEntryLastBooted LoaderEntryPreferred] | where {|v| do $chance $v 30 } | each {|v| var $v (do $pick [$v value] a.conf b.conf "@saved" foo.conf "" A.CONF nothing) })
    let smbios = ([
        $"($SCHEMA)entries-extra:s.conf=(text 'title S' 'linux /k.efi')", $"($SCHEMA)kernel-cmdline-extra=ex", junk, $"($SCHEMA)loglevel=(do $pick loglevel info debug)"
    ] | enumerate | where {|s| do $chance [smbios $s.index] 30 } | get item)
    let moves = (0..<(pick 5 $seed $i moves) | each {|m| do $pick [move $m] $DOWN $UP d D t "3" a e $END j })
    {
        name: $"boot-random-($seed)-($i)", files: $make, xbootldr: {|t| {"k.efi": $t.kernel, $"loader/entries/(do $name other).conf": (do $entry other)} }
        launch: $variables, smbios: $smbios, steps: (keys --start "@" p ...(1..22 | each {|| " " }) q ...$moves $ENTER $ENTER $QUIT)
        tpm: (do $chance tpm 25), sector: (if (do $chance sector 15) { 4096 } else { 512 }), frozen: (do $chance frozen 10), vga: (if (do $chance vga 20) { "none" } else { "std" })
        # In some images a byte of the kernel is another one.
        may_hang: true
    }
}

# All cases, and so many at random. `t`, which `files` and its relatives get, is from ./compare.nu.
export def all [random: int, seed: int]: nothing -> list<record> {
    [...(menu) ...(editor) ...(settings) ...(entries) ...(disks) ...(network) ...(security) ...(linux) ...(0..<$random | each {|i| at-random $i $seed })]
}

# What is on the disks for a case: systemd-boot, and the program that starts it.
export def files [case: record, t: record]: nothing -> record {
    let sign = (if ($case.secure_boot? | default false) or ($case.signed? | default false) { $t.sign } else { {|b| $b } })
    let program = (if $case.url? == null { 'image=\EFI\systemd\systemd-bootx64.efi' } else { $"url=($case.url)" })
    {
        esp: ({"EFI/systemd/systemd-bootx64.efi": (do $sign $t.boot)} | merge (do $case.files $t))
        xbootldr: (if $case.xbootldr? == null { null } else { do $case.xbootldr $t })
        www: (if $case.www? == null { null } else { do $case.www $t })
        launch: (if ($case.from_memory? | default false) { null } else { {"EFI/BOOT/BOOTX64.EFI": (do $sign $t.launch), "launch.txt": (text ...($case.launch? | default []) $program)} })
        kernel: (if ($case.from_memory? | default false) { $t.boot } else { null })
    }
}
