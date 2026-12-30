# What ./compare.nu does with systemd-stub: everything in systemd-stub(7), images and kernels that are broken, and random ones.
use image.nu *

const OSREL = "ID=testos\nNAME=\"Test OS\"\nVERSION_ID=1\nPRETTY_NAME=\"Test OS 1\"\n"
const DEBUG = "io.systemd.boot.loglevel=debug"
const EXTRA = "io.systemd.stub.kernel-cmdline-extra="
# The computer that .hwids describes. QEMU has options for these two tables.
const COMPUTER = [
    -smbios "type=1,manufacturer=Test Vendor,product=Product 1,version=1,serial=1,sku=SKU1,family=Family1"
    -smbios "type=2,manufacturer=Board Vendor,product=Board1,version=1,serial=1"
]
const NAME = "EFI/Linux/uki.efi"

def text []: string -> binary {
    encode utf-8
}

def initrd [name: string = "base", content: string = "base initrd"]: nothing -> binary {
    cpio [$name ($content | text)] [x ("1" | text)]
}

# The sections that most images have
def base [t: record]: nothing -> list<any> {
    [[.osrel ($OSREL | text)] [.uname ("6.1.0-test" | text)] [.initrd (initrd)] [.linux $t.kernel]]
}

def basic [t: record, ...more: list<any>]: nothing -> binary {
    $t.stub | add-sections [...(base $t) [.cmdline ("foo bar" | text)] ...$more]
}

def without-options [t: record]: nothing -> binary {
    $t.stub | add-sections (base $t)
}

# With only these sections
def with [t: record, ...sections: list<any>]: nothing -> binary {
    $t.stub | add-sections $sections
}

def addon [t: record, ...sections: list<any>]: nothing -> binary {
    $t.addon | add-sections $sections
}

def cmdline [options: string]: nothing -> list<any> {
    [.cmdline ($options | text)]
}

# The first profile is that of the image, then there are n more. The second of these and those behind it have a command line.
def profiles [t: record, n: int]: nothing -> binary {
    basic $t [.profile ("ID=main\n" | text)] ...(0..<$n | each {|i|
        [[.profile ($"ID=p($i)\nTITLE=Profile ($i)\n" | text)] ...(if $i > 0 { [(cmdline $"cmdline of ($i)")] } else { [] })]
    } | flatten)
}

# Addons of all kinds in a directory
def addons [t: record, directory: string]: nothing -> record {
    let n = ($directory | str length)
    {
        b: (addon $t (cmdline $"b-($n)"))
        a: (addon $t (cmdline $"  a-($n)\t x \n") [.uname ("6.1.0-test" | text)])
        other: (addon $t (cmdline "wrong-uname") [.uname ("6.1.0-other" | text)])
        prefix: (addon $t (cmdline "prefix-uname") [.uname ("6.1" | text)])
        longer: (addon $t (cmdline "longer-uname") [.uname ("6.1.0-test1" | text)])
        nothing: (addon $t [.foo ("x" | text)])
        image: (basic $t)
        garbage: ("garbage" | text)
        empty: 0x[]
        ".hidden": (addon $t (cmdline hidden))
        "umläut": (addon $t (cmdline umlaut))
        blank: (addon $t (cmdline " \n "))
        i1: (addon $t [.initrd (initrd $"i1-($n)" one)])
        i0: (addon $t [.initrd (initrd $"i0-($n)" zero)] [.ucode (initrd $"u0-($n)" "ucode zero")])
        u1: (addon $t [.ucode (initrd $"u1-($n)" "ucode one")])
    }
    | items {|name, image| [$"($directory)/($name).addon.efi" $image] } | into record
    | merge {
        $"($directory)/C.ADDON.EFI": (addon $t (cmdline $"C-($n)"))
        $"($directory)/not-an-addon.efi": (addon $t (cmdline not-an-addon))
        $"($directory)/dir.addon.efi/x": "x"
    }
}

# Credentials and extensions for an image, and for all
def extras [name: string = "uki.efi"]: nothing -> record {
    let d = $"EFI/Linux/($name).extra.d"
    {
        "b.cred": "credential b", "a.cred": "credential a", "Z.CRED": "", "x.sysext.raw": ("" | fill --character s --width 5000), "old.raw": raw
        "c.confext.raw": confext, "A.CONFEXT.RAW": CONFEXT, "readme.txt": ignored, ".hidden.cred": h, "dir.cred/x": "", "umläut.cred": u
        # More than one buffer, and another one each time
        "big.raw": (0..<35 | each {|i| bytes build (zeros 65532) (le $i) } | append ("end" | text) | bytes collect)
    } | insert $"('' | fill --character n --width 200).cred" "long name"
    | items {|file, content| [$"($d)/($file)" $content] } | into record
    | merge {
        "loader/credentials/g.cred": "global credential", "loader/credentials/f.cred": ("" | fill --character x --width 4097), "loader/credentials/f.raw": no
        "loader/extensions/g.sysext.raw": "global sysext", "loader/extensions/g.confext.raw": "global confext", "loader/extensions/g.cred": no
    }
}

def case [name: string, uki: any, more: record = {}]: nothing -> record {
    {name: $"stub-($name)", uki: $uki} | merge $more
}

def options-hex [options: string]: nothing -> string {
    $"options-hex=($'($options)(char nul)' | utf16 | encode hex)"
}

def command-lines []: nothing -> list<record> {
    let debug = {smbios: [$DEBUG]}
    let basic = {|t| basic $t }
    let bare = {|t| without-options $t }
    let profiled = {|t| profiles $t 3 }
    let refused = (options-hex "\u{1} init=/evil")
    [
        (case basic $basic ({expect: ['^options "foo bar']} | merge $debug))
        (case no-tpm $basic ({tpm: false} | merge $debug))
        (case banks $basic {banks: "sha1-sha256-sha384"})
        (case no-generator $basic ({rng: false, cpu: qemu64} | merge $debug))
        (case smbios $basic {smbios: [foo $"($EXTRA)  from smbios\u{1} x " $"($EXTRA)second"], qemu: $COMPUTER, expect: ["from smbios  x"]})
        (case smbios-empty $basic {smbios: [$"($EXTRA)  "]})
        (case log-level $basic {smbios: ["io.systemd.boot.loglevel=nonsense"]})
        (case options $basic ({launch: ["options=otherä options€"], expect: ["other"]} | merge $debug))
        (case options-blank $basic {launch: ["options=   "], expect: ["foo bar"]})
        (case options-control $basic {launch: [(options-hex "a\u{1}b")], expect: ["foo bar"]})
        (case options-without-nul $basic {launch: ["options-hex=61006200630064"]})
        (case options-one-byte $basic {launch: ["options-hex=41"]})
        (case options-none $basic {launch: []})
        (case no-options $bare {launch: ["options=given"]})
        (case no-options-at-all $bare {launch: []})
        (case no-console $bare {launch: ["options=console=ttyS0 x"]})
        (case refused $bare {launch: [$refused], serial: false, expect: ["options-null"], tags: [refused]})
        (case refused-section $basic {launch: [$refused], serial: false})
        (case nothing {|t| with $t [.linux $t.kernel] } {launch: [], serial: false})
        (case control {|t|
            $t.stub | add-sections [...(base $t) [.cmdline (bytes build ("\n  a\tb\n\nc \u{7f} dä" | text) 0x[ff] ("😀e  \n\u{0}f" | text))]]
        } {expect: ["a b  c   d"]})
        (case long {|t| $t.stub | add-sections [...(base $t) (cmdline $"x=('' | fill --character y --width 5000)")] })

        (case profile-0 $profiled {launch: ["options=@0"]})
        (case profile-2 $profiled ({launch: ["options=@2"], expect: ["cmdline of 1" 'var StubProfile 6 "2']} | merge $debug))
        (case profile-3 $profiled {launch: ["options=@3  with options"], expect: ["with options"]})
        (case profile-missing $profiled {launch: ["options=@4"], expect: [launch-status]})
        (case profile-largest $profiled {launch: ["options=@4294967295 max"], expect: [StubProfile]})
        (case profile-too-large $profiled {launch: ["options=@4294967296"]})
        (case profile-text $profiled {launch: ["options=@1x"]})
        (case profile-default $profiled)
        (case profile-none $basic {launch: ["options=@1"], expect: [launch-status]})
        (case profile-none-0 $basic {launch: ["options=@0 zero"]})
        (case profile-many {|t| profiles $t 40 } {launch: ["options=@40"], expect: ["cmdline of 39"]})
    ]
}

def companions []: nothing -> list<record> {
    let debug = {smbios: [$DEBUG]}
    let basic = {|t| basic $t }
    let kernel = {|t| with $t [.linux $t.kernel] }
    let extra = {|t| extras }
    [
        (case addons $basic {files: {|t| addons $t loader/addons | merge (addons $t $"($NAME).extra.d") }, launch: [], smbios: [$DEBUG $"($EXTRA)smbios"], expect: ["a-13.*b-13.*smbios"]})
        (case addons-options $basic {files: {|t| addons $t loader/addons }, launch: ["options=given"]})
        (case addons-no-uname {|t| with $t [.linux $t.kernel] (cmdline "foo bar") } {files: {|t| addons $t loader/addons }, launch: []})
        (case addons-files $basic ({files: {|t| {"loader/addons": "no directory", $"($NAME).extra.d": x} }, launch: []} | merge $debug))
        (case addon-initrd $kernel {files: {|t| {"loader/addons/i.addon.efi": (addon $t [.initrd (initrd)])} }, launch: []})
        (case addon-microcode $kernel {files: {|t| {"loader/addons/i.addon.efi": (addon $t [.ucode (initrd)])} }, launch: ["no-device=1"]})
        # One with a section of 4 GiB is not among them: EDK2 crashes when it is asked to load that, whoever asks.
        (case addons-broken $basic ({files: {|t|
            let good = {|n| addon $t (cmdline $n) [.initrd (initrd)] }
            {
                "initrd-outside": (do $good a | patch ["-1.va" 0x7000000]), machine: (do $good b | patch [machine 0xaa64])
                sections: (do $good c | patch [sections 60000]), cut: (do $good d | bytes at 0..<-300)
            } | items {|n, image| [$"loader/addons/($n).addon.efi" $image] } | into record
        }, launch: [], expect: ["cut.addon.efi.*Unsupported" "initrd-outside.addon.efi.*Load error" "machine.addon.efi.*Unsupported" "--- KERNEL"]} | merge $debug))

        (case extras $basic ({files: $extra, launch: [], expect: [".extra/confext/c.confext.raw" StubPcrInitRDConfExts StubPcrKernelParameters]} | merge $debug))
        (case extras-counter $basic {name: "stub-extras-counter", file: "uki+3-1.efi", files: $extra, launch: [], expect: [".extra/confext/c.confext.raw"]})
        (case extras-counter-2 $basic {file: "uki+3.efi", files: {|t| extras | merge {"EFI/Linux/uki+3.efi.extra.d/x.cred": wrong} }, launch: []})
        (case extras-no-counter $basic {file: "uki+3x.efi", files: {|t| {"EFI/Linux/uki+3x.efi.extra.d/x.cred": right} }, launch: [], expect: ["/x.cred"]})
        (case extras-options $basic {files: $extra, launch: ["options=given"], expect: [StubPcrKernelParameters]})
        (case extras-few $basic {files: {|t| {$"($NAME).extra.d/x.cred": x, "loader/extensions/x.raw": y} }, launch: ["options=given"]})
        (case extras-no-tpm $basic {files: $extra, launch: ["options=given"], tpm: false})
        (case no-path $basic ({files: $extra, launch: ["no-path=1"]} | merge $debug))
        (case no-device $basic ({files: $extra, launch: ["no-device=1"]} | merge $debug))
        (case much-memory $basic {files: $extra, launch: [], memory: 6144})
    ]
}

def device-trees []: nothing -> list<record> {
    let debug = {smbios: [$DEBUG]}
    let computer = ({qemu: $COMPUTER} | merge $debug)
    let one = {|t| basic $t [.dtb (dtb ["test,one"])] }
    let vendor = {|| chid "Test Vendor" }
    let of_vendor = {|| hwids [1 (do $vendor) any "test,any"] }
    let several = {|t|
        with $t [.linux $t.kernel] [.dtb (dtb ["test,plain"])] [.dtbauto (dtb ["test,other"])] [.dtbauto ("bad" | text)] [.dtbauto (dtb ["test,this"])] [.dtbauto (dtb ["test,this"] $"second(char nul)")]
    }
    let of_firmware = {|t| {"fw.dtb": (dtb ["test,this" "test,other"] $"the one of the firmware(char nul)")} }
    let addon_too = {files: {|t| {"loader/addons/d.addon.efi": (addon $t [.dtb (dtb ["test,addon"])])} }}
    let given = {|...lines| {beside: $of_firmware, launch: ['fwdtb=\fw.dtb' ...$lines]} | merge $debug }
    [
        (case dtb {|t| basic $t [.dtb (dtb ["test,one" "test,two"])] } ({expect: ["dtb d00dfeed"]} | merge $debug))
        (case dtb-bad {|t| basic $t [.dtb ("x" | text)] } $debug)
        (case dtb-returns $one {launch: ["options=test.return=8000000000000003"]})
        (case dtb-addon {|t| basic $t [.dtb (dtb ["test,base"])] } {launch: [], files: {|t| {
            "loader/addons/d.addon.efi": (addon $t [.dtb (dtb ["test,addon"])]), "loader/addons/c.addon.efi": (addon $t [.dtb (dtb ["test,first"])])
        } }})
        (case dtbauto {|t|
            let ids = (hwids [1 (do $vendor) any "test,any"] [1 (chid "Test Vendor" Family1 "Product 1" SKU1 "Board Vendor" Board1) this "test,this"] [2 (do $vendor) fw fw1])
            (with $t [.linux $t.kernel] [.hwids $ids] [.dtb (dtb ["test,plain"])] [.dtbauto (dtb ["test,other"])] [.dtbauto ("bad" | text)] [.dtbauto (dtb ["test,this" "test,x"])]
                [.dtbauto (dtb ["test,any"])] [.efifw (efifw fw0)] [.efifw ("bad" | text)] [.efifw (efifw fw1)] [.efifw (efifw fw1 second)])
        } ({expect: ["746573742c74686973"]} | merge $computer))
        (case dtbauto-none {|t| with $t [.linux $t.kernel] [.hwids (hwids [1 (chid "Another Vendor") any "test,any"])] [.dtb (dtb ["test,plain"])] [.dtbauto (dtb ["test,any"])] } $computer)
        (case dtbauto-no-hwids {|t| with $t [.linux $t.kernel] [.dtb (dtb ["test,plain"])] [.dtbauto (dtb ["test,any"])] } $computer)
        (case dtbauto-bad-hwids {|t|
            with $t [.linux $t.kernel] [.hwids (1..20 | each {|| le 0x7000001c } | bytes collect)] [.dtbauto (dtb ["test,any"])] [.efifw (efifw fw1)]
        } $computer)
        (case dtbauto-profile {|t|
            (with $t [.linux $t.kernel] [.dtb (dtb ["test,plain"])] [.profile ("ID=0\n" | text)] [.hwids (do $of_vendor)] [.dtbauto (dtb ["test,any"])] [.profile ("ID=1\n" | text)]
                [.dtbauto (dtb ["test,any"])])
        } $computer)
        (case dtbauto-addon {|t| basic $t } ({launch: [], files: {|t| {
            "loader/addons/d.addon.efi": (addon $t [.hwids (do $of_vendor)] [.dtb (dtb ["test,plain"])] [.dtbauto (dtb ["test,other"])] [.dtbauto (dtb ["test,any"])])
            "loader/addons/e.addon.efi": (addon $t [.dtbauto (dtb ["test,any"])] (cmdline e))
        } }} | merge $computer))
        (case dtb-of-firmware $several (do $given | merge {expect: ["746573742c74686973"]}))
        (case dtb-of-firmware-bad $several (do $given | merge {beside: {|t| {"fw.dtb": (noise 200 dtb)} }}))
        (case dtb-of-firmware-again $several (do $given "options=test.return=8000000000000001" | merge $addon_too | merge {expect: ["^dtb d00dfeed000000c1"], tags: [dtb-again]}))
        ...(1..4 | each {|i| case $"dtb-fixup-($i)" $one (do $given $"fixup=($i)" | merge $addon_too | merge {expect: ["fixup 1 size"]}) })
        (case dtb-fixup-again $several (do $given fixup=2 "options=test.return=8000000000000001" | merge $addon_too | merge {expect: ["^dtb d00dfeed000000c1"], tags: [dtb-again]}))
    ]
}

def initrds []: nothing -> list<record> {
    let debug = {smbios: [$DEBUG]}
    let basic = {|t| basic $t }
    let kernel = {|t| with $t [.linux $t.kernel] }
    let previous = {beside: {|t| {"previous": (bytes build (initrd previous p) ("abc" | text))} }}
    let secret = {check: {|said, read| check-secret $said $read }}
    let osrel = {|text| {|t| with $t [.linux $t.kernel] [.osrel ($text | encode utf-8)] } }
    [
        (case previous {|t| basic $t [.ucode (initrd ucode ucode)] } ({launch: ['initrd=\previous'], expect: ["previous mode"]} | merge $previous | merge $debug))
        (case previous-only $kernel ({launch: ['initrd=\previous' "no-device=1"]} | merge $previous | merge $debug))
        (case previous-again $basic ({launch: ['initrd=\previous' "options=test.return=8000000000000001 test.quiet"], expect: ["^launch-initrd Not found"]} | merge $previous | merge $debug))
        (case no-initrd $kernel ({launch: ["no-device=1"], expect: ["initrd-none 800000000000000e"]} | merge $debug))
        (case no-initrd-again $kernel {launch: ["no-device=1" "options=test.return=0"]})
        (case microcode {|t| basic $t [.ucode (initrd ucode ucode)] [.ucode (initrd ucode2 ucode2)] [.initrd (initrd second "second initrd")] })
        (case odd-sizes {|t| with $t [.linux $t.kernel] [.initrd (bytes build (initrd) ("x" | text))] [.ucode ("abcde" | text)] })
        # Whether the signature is a good one is nothing that the stub looks at.
        (case signature {|t| basic $t [.pcrsig ('{"sha256": []}' | text)] [.pcrpkey ("a key" | text)] } {expect: [tpm2-pcr-signature.json tpm2-pcr-public-key.pem]})
        (case large {|t| with $t [.linux $t.kernel] [.initrd (cpio [large (noise 4096 large | each {|b| 1..12288 | each {|_| $b } } | bytes collect)])] } {launch: ["options=test.quiet"], size: 200})

        (case secret $basic ({boots: 3, expect: ["check: a secret for testos" "check: the same secret"]} | merge $secret | merge $debug))
        (case secret-without-id (do $osrel "NAME=x\n") ({expect: ["check: a secret for linux"]} | merge $secret))
        (case secret-image-id (do $osrel "ID=x\nIMAGE_ID=\"img\"\nIMAGE_ID=y\n") ({expect: ["check: a secret for img"]} | merge $secret))
        (case secret-mixin $basic ({files: {|t| {"loader/boot-secret-mixin": (noise 40 mixin)} }, expect: ["check: a secret for testos" "check: loader/boot-secret-mixin has 40"]} | merge $secret))
        (case secret-mixin-short $basic ({files: {|t| {"loader/boot-secret-mixin": (noise 31 mixin)} }, expect: ["check: no secret"]} | merge $secret | merge $debug))
        (case secret-mixin-empty $basic ({files: {|t| {"loader/boot-secret-mixin": ""} }} | merge $secret | merge $debug))
        (case secret-variable $basic ({launch: [$"var=LoaderBootSecret:3:(noise 32 variable | encode hex)"], expect: ["check: a secret for testos"]} | merge $secret))
        (case secret-variable-short $basic ({launch: [$"var=LoaderBootSecret:3:(noise 31 variable | encode hex)"], expect: ["check: no secret"]} | merge $secret | merge $debug))
        # One that the system could read is none.
        (case secret-variable-public $basic ({launch: [$"var=LoaderBootSecret:7:(noise 32 variable | encode hex)"], expect: ["check: no secret"]} | merge $secret | merge $debug))
        # What systemd-boot says that it can do, among that the random seed
        (case seed-by-loader $basic ({launch: ["var=LoaderFeatures:6:4000000000000000"], expect: ["check: no secret"]} | merge $secret | merge $debug))
        (case seed-not-by-loader $basic ({launch: ["var=LoaderFeatures:6:2000000000000000"]} | merge $secret))
        (case seed-file $basic ({files: {|t| {"loader/random-seed": (noise 512 seed)} }} | merge $secret | merge $debug))
        (case frozen $basic ({frozen: true, files: {|t| {"loader/random-seed": (noise 512 seed), "loader/boot-secret-mixin": (noise 32 mixin)} }} | merge $secret | merge $debug))
        (case frozen-empty $basic ({frozen: true} | merge $secret | merge $debug))
        (case variables $basic {
            launch: ([LoaderDevicePartUUID LoaderImageIdentifier LoaderPcrSMBIOS StubInfo LoaderFirmwareInfo StubPcrKernelImage] | each {|v| $"var=($v):6:($'1(char nul)' | utf16 | encode hex)" })
        })
    ]
}

# Is the secret in the initrd the one that comes from the variable, the file and the name of the system? Also what the files are.
def check-secret [said: binary, read: closure]: nothing -> list<string> {
    let mixin = (do $read loader/boot-secret-mixin)
    let sizes = ([loader/boot-secret-mixin loader/random-seed] | each {|f| do $read $f | if $in == null { $"check: no ($f)" } else { $"check: ($f) has ($in | bytes length)" } })
    let found = {|pattern| $said | decode "iso-8859-1" | parse --regex $pattern | get --optional 0.capture0 }
    # Behind ".extra/boot-secret" and three NULs, up to a multiple of four
    let secret = (do $found '@initrd [0-9a-f{}]*2e65787472612f626f6f742d73656372657400000000([0-9a-f]{64})')
    let variable = (do $found '@var LoaderBootSecret [0-9a-f]+ ([0-9a-f]{64})')
    if $secret == null or $variable == null or $mixin == null { return [...$sizes "check: no secret"] }
    let of = ([testos linux img] | where {|name|
        let input = (bytes build ("systemd-stub derive secret label v1" | text) ($variable | decode hex) ($mixin | bytes at 0..<32) (le ($name | str length) 8) ($name | text))
        ($input | hash sha256) == $secret
    })
    [...$sizes (if ($of | is-empty) { "check: a WRONG secret" } else { $"check: a secret for ($of.0)" }) $"secret: ($secret)"]
}

def security []: nothing -> list<record> {
    let secure = {secure_boot: true}
    let debug = {smbios: [$DEBUG]}
    let signed = {|t| do $t.sign (basic $t) }
    let bad_addon = {files: {|t| {"loader/addons/bad.addon.efi": (addon $t (cmdline unsigned))} }}
    [
        (case secure $signed ({expect: ['^options "foo bar']} | merge $secure | merge $debug))
        (case secure-options $signed ({launch: ["options=ignored"], expect: ['^options "foo bar']} | merge $secure))
        (case secure-options-profile {|t| do $t.sign (profiles $t 3) } ({launch: ["options=@3 ignored"], expect: ["cmdline of 2"]} | merge $secure))
        (case secure-no-options {|t| do $t.sign (without-options $t) } ({launch: ["options=taken"], expect: [taken]} | merge $secure))
        (case secure-unsigned {|t| basic $t } ({launch: []} | merge $secure))
        (case secure-addons $signed ({launch: [], files: {|t|
            extras | merge {"loader/addons/good.addon.efi": (do $t.sign (addon $t (cmdline signed))), "loader/addons/bad.addon.efi": (addon $t (cmdline unsigned))}
        }, expect: ["foo bar signed"]} | merge $secure | merge $debug))
        (case shim $signed ({launch: ["shim=old"], expect: [shim-trusts unsigned]} | merge $bad_addon | merge $secure | merge $debug))
        (case shim-returns {|t| do $t.sign (without-options $t) } ({launch: ["shim=old" "options=test.return=800000000000000a"], expect: ["Error starting kernel image with shim"]} | merge $secure | merge $debug))
        (case shim-bad-kernel {|t| do $t.sign (with $t [.linux ($t.kernel | bytes at 0..<3000)]) } ({launch: ["shim=old"]} | merge $secure | merge $debug))
        (case shim-extras $signed ({launch: ["shim=old"], files: {|t| extras }} | merge $secure))
        (case shim-new {|t| do $t.sign (with $t [.linux (do $t.sign $t.kernel)] (cmdline "foo bar")) } ({launch: ["shim=new"], expect: ['^options "foo bar']} | merge $secure | merge $debug))
        (case shim-new-unsigned-kernel $signed ({launch: ["shim=new"], expect: ["Error loading inner kernel with shim"]} | merge $secure | merge $debug))
    ]
}

# How it is started, and what the kernel does then
def starts []: nothing -> list<record> {
    let debug = {smbios: [$DEBUG]}
    let basic = {|t| basic $t }
    let profiled = {|t| profiles $t 3 }
    let returns = {|status| {launch: [$"options=test.return=($status)"]} | merge $debug }
    let shell = {|line| {files: {|t| {"EFI/BOOT/BOOTX64.EFI": $t.shell, "startup.nsh": $"@echo -off\r\nfs0:\r\nEFI\\Linux\\uki.efi($line)\r\n"} }, by: other} }
    let loader = {|...entry| {|t| {
        "EFI/BOOT/BOOTX64.EFI": $t.boot, "loader/loader.conf": "timeout 0\ndefault x.conf\n"
    } | merge (if ($entry | is-empty) { {} } else { {"loader/entries/x.conf": ($entry | str join "\n" | $in + "\n")} }) } }
    [
        (case returns $basic (do $returns "800000000000000e" | merge {expect: ["launch-status Not found"]}))
        (case returns-ok $basic (do $returns "0" | merge {expect: ["launch-status Success"]}))
        (case returns-unsupported $basic (do $returns "8000000000000003"))
        (case shell $profiled (do $shell ' @2 foo  "a  b" c' | merge {expect: ['options "foo a  b c' 'StubProfile 6 "2']} | merge $debug))
        (case shell-profile $profiled (do $shell " @2" | merge {expect: ['options "cmdline of 1']}))
        (case shell-nothing $profiled (do $shell "" | merge {expect: ['options "foo bar']}))
        (case shell-text $basic (do $shell " foo @1" | merge {expect: ['options "foo @1']}))
        (case from-memory $basic ({by: qemu, append: "given by qemu", expect: ["given by qemu"]} | merge $debug))
        (case from-memory-profile $profiled ({by: qemu, append: "@2", expect: ["cmdline of 1"]} | merge $debug))
        (case loader $basic ({by: other, files: (do $loader), expect: ['options "foo bar' LoaderEntrySelected]} | merge $debug))
        (case loader-options $profiled {by: other, files: (do $loader "title X" "efi /EFI/Linux/uki.efi" "options @2 from entry"), expect: ['options "from entry']})
        (case loader-extras $profiled ({by: other, files: {|t|
            do (do $loader "title X" "sort-key a" "uki /EFI/Linux/uki.efi" "profile 2" "extra /extra/a.cred" "extra /extra/b.confext.raw /extra/c.sysext.raw") $t
            | merge {"extra/a.cred": a, "extra/b.confext.raw": b, "extra/c.sysext.raw": c} | merge (extras) | merge (addons $t loader/addons)
        }, expect: ["a.cred" "cmdline of 1"]} | merge $debug))
        (case loader-counter $basic {by: other, file: "uki+3.efi", boots: 2, files: {|t| do (do $loader) $t | merge (extras) }, expect: [LoaderBootCountPath "b.cred"]})
        (case loader-secure {|t| do $t.sign (basic $t) } {by: other, secure_boot: true, files: {|t| do (do $loader) $t | update "EFI/BOOT/BOOTX64.EFI" (do $t.sign $t.boot) }, expect: ['options "foo bar']})
        (case http $basic ({url: "http://10.0.2.100/EFI/Linux/uki.efi", files: {|t| extras }, expect: [StubDeviceURL], timeout: 90} | merge $debug))
        (case objcopy {|t|
            # As dracut and others do it
            let d = (mktemp --directory --tmpdir)
            $t.stub | save --raw $"($d)/stub"
            let last = ($t.stub | sections | last)
            let base = ($t.stub | number (($t.stub | number 60) + 48) 8)
            let parts = ([[.osrel ($OSREL | text)] (cmdline "by objcopy") [.linux $t.kernel] [.initrd (initrd)]] | reduce --fold {at: ($base + (round-up ($last.va + $last.vsize) 4096)), arguments: []} {|s, all|
                $s.1 | save --raw $"($d)/($s.0)"
                {at: ($all.at + (round-up ($s.1 | bytes length) 4096)), arguments: [...$all.arguments --add-section $"($s.0)=($d)/($s.0)" --change-section-vma $"($s.0)=($all.at)"]}
            })
            ^objcopy ...$parts.arguments $"($d)/stub" $"($d)/image"
            let image = (open --raw $"($d)/image" | into binary)
            ^rm --recursive $d
            $image
        } ({expect: ['options "by objcopy']} | merge $debug))
    ]
}

# Kernels and images whose headers lie. Not about a section of 4 GiB, see above.
def broken []: nothing -> list<record> {
    let kernels = [
        [empty {|k| 0x[00] }] [garbage {|k| noise 5000 garbage }] [text {|k| bytes build ("MZ" | text) (noise 100 text) }] [short {|k| $k | bytes at 0..<200 }]
        [headers-only {|k| $k | bytes at 0..<1024 }] [cut {|k| $k | bytes at 0..<4000 }]
        [relocations {|k| $k | patch [relocations 8] }] [section-relocations {|k| $k | patch ["1.relocs" 8] }]
        [raw-larger {|k| $k | patch ["0.vsize" 16] }] [raw-overflow {|k| $k | patch ["0.rsize" 0xfffffff0] }] [raw-outside {|k| $k | patch ["0.raw" 0x2300] }]
        [raw-pointer {|k| $k | patch ["0.raw" 0xfffff000] }] [va-outside {|k| $k | patch ["0.va" 0x11000] }] [va-overflow {|k| $k | patch ["0.va" 0xfffff000] }]
        [vsize-outside {|k| $k | patch ["0.vsize" 0x12000] }] [vsize-overflow {|k| $k | patch ["0.vsize" 0xfffffff0] }]
        [entry-outside {|k| $k | patch [entry 0x12000] }] [entry-far {|k| $k | patch [entry 0xffffffff] }] [size-small {|k| $k | patch [size 0x1000] }] [size-zero {|k| $k | patch [size 0] }]
        [alignment-odd {|k| $k | patch [alignment 3000] }] [alignment-large {|k| $k | patch [alignment 0x10000] }] [alignment-zero {|k| $k | patch [alignment 0] }]
        [no-nx {|k| $k | patch [dll 0] }] [old {|k| $k | patch [major 0] }] [machine-32 {|k| $k | patch [machine 0x14c] }] [machine-arm {|k| $k | patch [machine 0xaa64] }]
        [pe32 {|k| $k | patch [magic 0x10b] }] [no-sections {|k| $k | patch [sections 0] }] [many-sections {|k| $k | patch [sections 0xffff] }] [few-directories {|k| $k | patch [directories 2] }]
        [optional-small {|k| $k | patch [optional 100] }] [optional-large {|k| $k | patch [optional 0xffff] }]
        # Not all of a page, so it cannot be read-only by itself
        [nx-not-pages {|k| $k | patch ["0.vsize" 0x2100] ["0.rsize" 0x1e00] }]
    ]
    let images = [
        [no-linux {|t| with $t (cmdline foo) }] [linux-empty {|t| with $t [.linux (noise 512 x) 0] (cmdline foo) }]
        [twice {|t| with $t [.linux $t.kernel] (cmdline first) (cmdline second) }] [twice-first-bad {|t| with $t [.linux $t.kernel] (cmdline first) (cmdline second) | patch ["-2.va" 0x7000000] }]
        [long-name {|t| with $t [.linux $t.kernel] (cmdline x) [.initrdx (initrd)] }] [profile-first {|t| with $t [.profile ("ID=0\n" | text)] [.linux $t.kernel] (cmdline x) }]
        [profile-empty {|t| with $t [.linux $t.kernel] [.profile ("x" | text) 0] (cmdline x) }]
        ...([
            [initrd-outside ["-1.va" 0x7000000]] [initrd-longer ["-1.vsize" 0x1000]] [initrd-shorter ["-1.vsize" 5]]
            [initrd-raw ["-1.raw" 0xffffff00]] [cmdline-zero ["-2.vsize" 0]] [cmdline-longer ["-2.vsize" 0x100]]
        ] | each {|c| [$c.0 {|t| with $t [.linux $t.kernel] (cmdline "foo bar") [.initrd (initrd)] | patch $c.1 }] })
    ]
    [
        ...($kernels | each {|k| case $"kernel-($k.0)" {|t| with $t [.linux (do $k.1 $t.kernel)] (cmdline foo) } {launch: [], tpm: false} })
        ...($images | each {|i| case $"image-($i.0)" $i.1 {launch: []} })
    ]
}

def pictures []: nothing -> list<record> {
    [
        ...(all-pictures | each {|p|
            case $"splash-($p.0)" {|t| with $t [.linux $t.kernel] [.splash (do $p.1)] (cmdline "test.hang test.quiet") } {picture: true, tpm: false}
        })
    ]
}

def all-pictures []: nothing -> list<any> {
    [
        ["1" {|| bmp 33 17 1 }] ["4" {|| bmp 35 20 4 }] ["8" {|| bmp 101 50 8 }] ["16" {|| bmp 77 31 16 }] ["24" {|| bmp 99 40 24 }] ["32" {|| bmp 64 64 32 }]
        [masks-565 {|| bmp 77 31 16 --masks [0xf800 0x7e0 0x1f] }] [masks {|| bmp 64 64 32 --masks [0xff0000 0xff00 0xff] }] [masks-alpha {|| bmp 64 64 32 --masks [0xff0000 0xff00 0xff 0xff000000] }]
        [masks-odd {|| bmp 64 64 32 --masks [0x3ff 0xffc00 0xf000f00] }] [mask-full {|| bmp 64 64 32 --masks [0xffffffff 1 1] }] [mask-zero {|| bmp 64 64 32 --masks [0 1 1] }]
        [few-colors {|| bmp 10 10 8 --colors 16 }] [wide {|| bmp 3000 100 8 }] [full {|| bmp 1280 800 8 }] [size {|| bmp 10 10 24 --size 20 }] [offset {|| bmp 10 10 24 --offset 30 }]
        [v5 {|| bmp 60 60 24 --header 124 }] [garbage {|| bytes build ("BM" | text) (noise 200 bmp) }] [short {|| "BM" | text }] [compressed {|| bmp 60 60 8 --compression 1 }]
    ]
}

def linux []: nothing -> list<record> {
    let options = "console=ttyS0 retain_initrd panic=-1 quiet"
    # As ukify does it: the kernel is the last, with as much memory as it wants. Upstream's stub starts those before 5.8 where they are, and
    # would let them write over what is behind.
    let last = {|kernel| [.linux $kernel ($kernel | number (($kernel | number 60) + 80))] }
    let image = {|t, kernel, ...more| $t.stub | add-sections [[.osrel ($OSREL | text)] [.uname ("6.1.0-test" | text)] [.initrd $t.linux_initrd] (cmdline $options) ...$more (do $last $kernel)] }
    let plain = {|t| do $image $t $t.linux }
    # Before 5.8 a kernel could not ask for its initrd.
    let old = {|t| do $image $t ($t.linux | patch [major 0]) }
    let full = {|t| extras | merge {
        "loader/addons/a.addon.efi": (addon $t (cmdline "from.addon=1")), "loader/addons/i.addon.efi": (addon $t [.initrd (initrd from-addon x)])
        "loader/addons/u.addon.efi": (addon $t [.ucode (cpio [kernel/x86/microcode/none ("x" | text)])]), $"($NAME).extra.d/b.addon.efi": (addon $t (cmdline "from.local=1"))
    } }
    let more = {linux: true, timeout: 90, size: 200}
    let started = {expect: ["linux-options console=ttyS0"]}
    [
        (case linux $plain ($more | merge {expect: ["linux-options console=ttyS0" "var StubInfo" "PCR 11 " "linux-file ./.extra/boot-secret 400"]}))
        (case linux-full {|t| do $image $t $t.linux [.pcrsig ("{}" | text)] [.pcrpkey ("a key" | text)] } ($more | merge {
            files: $full, launch: [], smbios: [$"($EXTRA)from.smbios=1"], expect: ["from.addon=1 from.local=1 from.smbios=1" "linux-file ./.extra/credentials/b.cred 400"]
        }))
        (case linux-secure {|t| do $t.sign (do $plain $t) } ($more | merge $started | merge {secure_boot: true, launch: ["options=ignored"]}))
        (case linux-shim {|t| do $t.sign (do $plain $t) } ($more | merge {
            secure_boot: true, launch: ["shim=old"], files: {|t| {"loader/addons/bad.addon.efi": (addon $t (cmdline unsigned))} }, expect: ["linux-options console=ttyS0.*unsigned"]
        }))
        (case linux-shim-new {|t| do $t.sign (do $image $t (do $t.sign $t.linux)) } ($more | merge $started | merge {secure_boot: true, launch: ["shim=new"]}))
        (case linux-old $old ($more | merge {files: $full, launch: [$"options=($options) given ä€ x"], expect: ["linux-options .*given"]}))
        (case linux-old-no-options {|t| with $t [.initrd $t.linux_initrd] (do $last ($t.linux | patch [major 0])) } ($more | merge {launch: [], serial: false}))
        (case linux-old-much-memory $old ($more | merge $started | merge {memory: 6144, tags: [handover-memory]}))
        (case linux-much-memory $plain ($more | merge $started | merge {memory: 6144}))
        (case linux-no-secret $plain ($more | merge {launch: ["var=LoaderFeatures:6:4000000000000000"], files: $full, expect: ["linux-options console=ttyS0"]}))
    ]
}

# What the kernel for tests is after its sections were copied to their places. Null if its headers are so wrong that nobody copies them.
def loaded [kernel: binary]: nothing -> any {
    let size = 0x12000
    $kernel | sections | where rsize > 0 | reduce --fold (zeros $size) {|s, memory|
        if $memory == null or $s.va + $s.vsize > $size or $s.rsize > $s.vsize or $s.raw + $s.rsize > ($kernel | bytes length) { return null }
        let end = $s.va + $s.vsize
        (bytes build (if $s.va == 0 { 0x[] } else { $memory | bytes at 0..<$s.va }) ($kernel | bytes at $s.raw..<($s.raw + $s.rsize))
            (zeros ($s.vsize - $s.rsize)) (if $end == $size { 0x[] } else { $memory | bytes at $end.. }))
    }
}

# Whether a section is copied over one with code, or over a page that has some of it.
def overlaps [kernel: binary]: nothing -> bool {
    let sections = ($kernel | sections | where rsize > 0)
    $sections | enumerate | any {|s|
        $sections | first $s.index | any {|code|
            let is_code = ($code.flags | bits and 0x20000020) != 0
            $is_code and $s.item.va < (round-up ($code.va + $code.vsize) 4096) and $s.item.va + $s.item.vsize > $code.va
        }
    }
}

# An image with everything in it, and a few random changes in its headers, or in those of the kernel or the addons.
def at-random [i: int, seed: int]: nothing -> record {
    const NAMES = [.linux .osrel .cmdline .initrd .ucode .splash .dtb .uname .pcrsig .pcrpkey .hwids .dtbauto .efifw .profile .cmdline .initrd .profile .cmdline .linux]
    let n = {|n, ...what| pick $n $seed $i ...$what }
    let one = {|list, ...what| $list | get (pick ($list | length) $seed $i ...$what) }
    let content = {|t, name, where_|
        match $name {
            .linux => $t.kernel
            .osrel => { $OSREL | text }
            .initrd => { initrd }
            .ucode => { initrd u u }
            .splash => { do (do $one (all-pictures) splash | get 1) }
            .dtb => { dtb ["test,plain"] }
            .dtbauto => { dtb ["test,any"] }
            .hwids => { hwids [1 (chid "Test Vendor") any "test,any"] }
            .efifw => { efifw fw }
            .uname => { "6.1" | text }
            .cmdline => { $"cmd(do $n 9 cmdline $where_)" | text }
            .profile => { $"ID=p(do $n 9 profile $where_)\n" | text }
            _ => { "data" | text }
        }
    }
    let number = {|...what| do $one [0 1 5 40 511 512 4095 4096 0x2000 0x3000 0x10000 0x7fffffff 0x80000000 0xffffffff 0xfffff000 (do $n 0x100000000 ...$what a) (do $n 0x20000 ...$what b) (do $n 0x1000 ...$what c)] ...$what }

    # A few fields of a PE file. Behind `first` everything is relative to what is there: the sections of the stub are not the same in both.
    let change = {|image, count, first, ...what|
        let sections = ($image | sections)
        let total = ($sections | length)
        let changes = (0..<$count | each {|c|
            let s = $first + (do $n ($total - $first) ...$what $c section)
            let other = ($sections | get ($first + (do $n ($total - $first) ...$what $c other)))
            let own = ($sections | get $s)
            let field = (do $one [vsize vsize va va rsize raw name relocs flags] ...$what $c field)
            let huge = (do $one [0x7fffffff 0x80000000 0xffffffff 0xfffff000 (0xf0000000 + (do $n 0x10000000 ...$what $c huge))] ...$what $c)
            let value = (if $field == name { do $one $NAMES ...$what $c name } else if $first == 0 { do $number ...$what $c } else {
                match $field {
                    vsize => { do $one [0 1 5 ($own.vsize + 100) ($own.vsize // 2) $huge] ...$what $c value }
                    va => { do $one [$other.va ($own.va + (do $n ($own.vsize + 1) ...$what $c va)) $huge] ...$what $c value }
                    rsize => { do $one [0 $huge] ...$what $c value }
                    # Only what is as large in both files
                    raw => { if $own.vsize <= 512 and (do $n 2 ...$what $c value) == 0 { $other.raw } else { $huge } }
                    _ => $huge
                }
            })
            [$"($s).($field)" $value]
        })
        let more = (if (do $n 100 ...$what more) >= 30 { [] } else if $first == 0 {
            let field = (do $one [size entry alignment headers dll major directories filealignment relocations] ...$what more)
            [[$field (do $number ...$what more value | if $field in [dll major] { $in mod 0x10000 } else { $in })]]
        } else { [[sections ($total - (do $n 6 ...$what more))]] })
        $image | patch ...$changes ...$more
    }
    let kind = (do $one [image image kernel addons] kind)
    let sections = ($NAMES | first (8 + (do $n 11 sections)))
    let kernel_of = {|t| do $change $t.kernel (1 + (do $n 2 changes)) 0 kernel }
    let uki = {|t|
        let kernel = (if $kind == kernel { do $kernel_of $t } else { $t.kernel })
        let image = (with $t ...($sections | enumerate | each {|s| [$s.item (if $s.index == 0 { $kernel } else { do $content $t $s.item $s.index })] }))
        if $kind == image { do $change $image (1 + (do $n 3 changes)) ($t.stub | sections | length) image } else { $image }
    }
    let files = {|t| if $kind != addons { {} } else {
        0..<4 | each {|a|
            let addon = (addon $t ...([.cmdline .initrd .ucode .dtb .uname] | each {|s| [$s (do $content $t $s $a)] }))
            [$"loader/addons/($a).addon.efi" (do $change $addon (1 + (do $n 2 changes $a)) ($t.addon | sections | length) addon $a)]
        } | into record
    } }
    {
        name: $"stub-random-($seed)-($i)", uki: $uki, files: $files, launch: [$"options=(do $one ['' '' '@0' '@1' '@2 x' given] options)"]
        # Not always, since the stub waits for ten seconds after so many messages.
        smbios: (if (do $n 4 debug) == 0 { [$DEBUG] } else { [] }), qemu: $COMPUTER, tpm: ((do $n 2 tpm) == 0), timeout: 25
        may_crash: true
        # Known when there is a kernel, see `look-at` below
        look: (if $kind == kernel { $kernel_of } else { null })
    }
}

# What the changes have done to the kernel. If it is not the same in memory anymore it does whatever it does.
def look-at [case: record, t: record]: nothing -> record {
    if $case.look? == null { return $case }
    let kernel = (do $case.look $t)
    let entry = {|k| $k | number (($k | number 60) + 40) }
    let same = (loaded $kernel) == (loaded $t.kernel) and (do $entry $kernel) == (do $entry $t.kernel)
    $case | merge {broken: (not $same), tags: (if (overlaps $kernel) { [overlap] } else { [] })}
}

# All cases, and so many at random
export def all [random: int, seed: int]: nothing -> list<record> {
    [
        ...(command-lines) ...(companions) ...(device-trees) ...(initrds) ...(security) ...(starts) ...(broken) ...(pictures) ...(linux)
        ...(0..<$random | each {|i| at-random $i $seed })
    ] | each {|c| {tpm: true} | merge $c }
}

# The case with what is only known with the kernel
export def prepare [case: record, t: record]: nothing -> record {
    look-at $case $t
}

# What is on the disks for a case. The image is started by our program if there are lines for that, by something else, or by the firmware.
export def files [case: record, t: record]: nothing -> record {
    let image = (do $case.uki $t)
    let more = (if $case.files? == null { {} } else { do $case.files $t })
    let file = $"EFI/Linux/($case.file? | default 'uki.efi')"
    let ours = $case.launch? != null or $case.url? != null
    let program = (if $case.url? != null { $"url=($case.url)" } else { $"image=\\($file | str replace --all '/' '\')" })
    let sign = (if ($case.secure_boot? | default false) { $t.sign } else { {|b| $b } })
    {
        esp: (match $case.by? {
            qemu => { {$file: $image} | merge $more }
            other => { {$file: $image} | merge $more }
            _ if $case.url? != null => { {"nothing": ""} }
            _ if $ours => { {$file: $image} | merge $more }
            _ => { {"EFI/BOOT/BOOTX64.EFI": $image} | merge $more }
        })
        www: (if $case.url? == null { null } else { {$file: $image} | merge ($more | items {|k, v| [$k (if ($v | describe) == binary { $v } else { $v | text })] } | into record) })
        launch: (if $ours {
            {"EFI/BOOT/BOOTX64.EFI": (do $sign $t.launch), "launch.txt": ([...($case.launch? | default []) $program ""] | str join "\n")}
            | merge (if $case.beside? == null { {} } else { do $case.beside $t })
        } else { null })
        kernel: (if $case.by? == qemu { $image } else { null })
    }
}
