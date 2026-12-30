# Makes lines out of what a machine has said, for ./compare.nu: the console, and what kernel.c, launch and the init of a real kernel print.
use image.nu [le number round-up zeros]

const EVENTS = {
    "3": NO_ACTION, "4": SEPARATOR, "5": ACTION, "6": EVENT_TAG, "13": IPL
    "2147483649": VARIABLE_DRIVER_CONFIG, "2147483650": VARIABLE_BOOT, "2147483651": BOOT_SERVICES_APPLICATION, "2147483654": GPT_EVENT
    "2147483655": EFI_ACTION, "2147483656": PLATFORM_FIRMWARE_BLOB, "2147483657": HANDOFF_TABLES, "2147483658": PLATFORM_FIRMWARE_BLOB2
    "2147483659": HANDOFF_TABLES2, "2147483660": VARIABLE_BOOT2, "2147483872": VARIABLE_AUTHORITY
}
const DIGESTS = {"4": 20, "11": 32, "12": 48, "13": 64}
const SHA256 = "11"

# Different at each start
const SECRETS = [LoaderBootSecret LoaderSystemToken]
const TIMES = [LoaderTimeInitUSec LoaderTimeMenuUSec LoaderTimeExecUSec]

# Hexadecimal, where {N} stands for N zeros.
def unhex []: string -> binary {
    split row --regex '(?=\{)|(?<=\})' | each {|p|
        if ($p | str starts-with "{") { zeros ($"0x($p | str substring 1..-2)" | into int) } else { $p | decode hex }
    } | bytes collect
}

# Text if it is some, or hexadecimal. A NUL at the end is ␀.
def readable []: binary -> string {
    let b = $in
    let n = ($b | bytes length)
    if $n >= 2 and $n mod 2 == 0 {
        let text = (bytes build 0x[ff fe] $b | decode utf-16)
        if $text =~ '^([\p{L}\p{N}\p{P}\p{S} ]|\x00)*$' { return $"\"($text | str replace --all (char nul) '␀')\"" }
    }
    $"($b | encode hex --lower)"
}

# Every record of all archives in an initrd, and what is between them.
def archives []: binary -> list<string> {
    const NAME = 0x[2e 65 78 74 72 61 2f 62 6f 6f 74 2d 73 65 63 72 65 74 00] # .extra/boot-secret
    let given = $in
    # The secret is another one each time, which would show in what is around it as well if an archive is cut off.
    let at = ($given | bytes index-of $NAME)
    let secret = (if $at < 0 { null } else { round-up ($at + ($NAME | bytes length)) 4 })
    let b = (if $secret == null { $given } else {
        let old = ($given | bytes at $secret..<($secret + 32))
        bytes build ($given | bytes at 0..<$secret) (if $old == (zeros 32) { $old } else { "a secret that is another each time" | encode ascii | bytes at 0..<32 }) ($given | bytes at ($secret + 32)..)
    })
    let size = ($b | bytes length)
    mut lines = []
    mut at = 0
    while $at < $size {
        # The magic number, and thirteen others. Behind an archive that is cut off there can be anything.
        let header = ($b | bytes at $at..<([($at + 110) $size] | math min) | decode "iso-8859-1")
        if $header !~ '^070701[0-9a-fA-F]{104}$' {
            let next = ($b | bytes at ($at + 1).. | bytes index-of 0x[30 37 30 37 30 31])
            let end = (if $next < 0 { $size } else { $at + 1 + $next })
            let between = ($b | bytes at $at..<$end)
            $lines ++= [$"($end - $at) bytes at ($at mod 4): (if $between == (zeros ($end - $at)) { 'zeros' } else { $between | hash sha256 })"]
            $at = $end
            continue
        }
        let from = $at + 6
        let fields = (0..<13 | each {|i| $b | bytes at ($from + 8 * $i)..<($from + 8 * $i + 8) | decode ascii | $"0x($in)" | into int })
        let name = ($b | bytes at ($at + 110)..<($at + 109 + $fields.11) | decode utf-8)
        let start = (round-up ($at + 110 + $fields.11) 4)
        let data = (if $fields.6 == 0 { 0x[] } else { $b | bytes at $start..<([($start + $fields.6) $size] | math min) })
        $lines ++= [$"($name) mode ($fields.1 | format number --no-prefix | get octal) inode ($fields.0) links ($fields.4) owner ($fields.2):($fields.3) time ($fields.5) size ($fields.6) crc ($fields.12) ($data | hash sha256 | str substring 0..15)"]
        $at = (round-up ($start + $fields.6) 4)
    }
    $lines
}

# The events of a TPM. Digests of images are left out if `unlike` matches their path: they have upstream's program in them, or ours.
def events [unlike: string]: binary -> list<string> {
    let b = $in
    # The first one is in an older format, and describes the others.
    mut at = 32 + ($b | number 28)
    mut lines = []
    let size = ($b | bytes length)
    while $at + 12 <= $size {
        let pcr = ($b | number $at)
        let kind = ($b | number ($at + 4))
        let n = ($b | number ($at + 8))
        $at += 12
        mut digest = ""
        for _ in 0..<$n {
            let algorithm = ($b | number $at 2 | into string)
            let length = ($DIGESTS | get $algorithm)
            if $algorithm == $SHA256 { $digest = ($b | bytes at ($at + 2)..<($at + 2 + $length) | encode hex --lower) }
            $at += 2 + $length
        }
        let length = ($b | number $at)
        let event = (if $length == 0 { 0x[] } else { $b | bytes at ($at + 4)..<($at + 4 + $length) })
        $at += 4 + $length
        let name = ($EVENTS | get --optional ($kind | into string) | default ($kind | into string))
        let text = (match $name {
            BOOT_SERVICES_APPLICATION => {
                # Where and how large it was, and its path, which begins with 1 3 if it is in memory.
                let path = ($event | bytes at 32..)
                if ($path | bytes starts-with 0x[01 03]) { $digest = "(in memory)"; "in memory" } else {
                    if ($path | encode hex --lower) =~ $unlike { $digest = "(the program)" }
                    $path | encode hex --lower
                }
            }
            IPL => { $event | readable }
            EVENT_TAG => { $"tag ($event | bytes at 0..<4 | encode hex --lower) ($event | bytes at 8.. | readable)" }
            _ => { if $length > 100 { $"($length) bytes ($event | hash sha256)" } else { $event | encode hex --lower } }
        })
        $lines ++= [$"PCR ($pcr) ($name) ($digest) ($text)"]
    }
    $lines
}

def variable [value: string]: nothing -> string {
    let fields = ($value | split row " ")
    let data = ($fields.2? | default "" | if $in =~ '^[0-9a-f{}]*$' { unhex } else { 0x[] })
    let shown = (if $fields.0 in $SECRETS { $"($data | bytes length) secret bytes" } else if $fields.0 in $TIMES { "a time" } else { $data | readable })
    $"var ($fields.0) ($fields.1) ($shown)"
}

# What a program in the machine has said.
export def said [unlike: string]: binary -> list<string> {
    let given = $in
    let lines = ($given | decode "iso-8859-1" | lines | parse --regex '^@(?<key>@?[A-Za-z0-9-]+) ?(?<value>.*)$')
    # The measurement of an initrd with a secret in it is another one, too.
    let secret = ($lines | any {|l| $l.key == initrd and ($l.value | str contains "2e65787472612f626f6f742d73656372657400") })
    let initrd = (if $secret { $lines | where key == initrd | get 0.value | unhex | hash sha256 } else { "none" })
    # Linux measures it as well, and calls it "Linux initrd".
    let secret_of_linux = ($lines | any {|l| $l.key == linux-file and ($l.value | str starts-with "./.extra/boot-secret ") })
    $lines | each {|l|
        match $l.key {
            options | linux-options => [$"($l.key) ($l.value | unhex | if $l.key == options { readable } else { decode utf-8 })"]
            initrd => ($l.value | unhex | archives | each {|a| $"initrd ($a)" })
            log => ($l.value | unhex | events $unlike | each {|e|
                let e = ($e | str replace $initrd "(the initrd)")
                if $secret_of_linux { $e | str replace --regex '^PCR 9 EVENT_TAG \w+ (.* 4c696e757820696e6974726400)$' 'PCR 9 EVENT_TAG (the initrd) $1' } else { $e }
            })
            var => [(variable $l.value)]
            seed => [$"seed ($l.value | unhex | bytes length) bytes"]
            # From the launcher, the kernel, or their end
            $k if ($k | str starts-with "@") => [$"--- ($k | str substring 1..)"]
            _ => [$"($l.key) ($l.value)"]
        }
    } | flatten
}

# What was drawn on the console, up to the last bit, but not where in the sources a message comes from.
export def console []: binary -> list<string> {
    decode utf-8
    # What the firmware and the program for the test say before
    | split row --regex 'BdsDxe: starting [^\n]*\n' | last
    | str replace --all --regex '(\.\./)?(src|boot)/[\w./-]*\.(c|rs):\d+@\w+: ' ''
    # The clock of a real kernel
    | str replace --all --regex '\[ *\d+\.\d{6}\] ' ''
    # The progress of a download
    | str replace --all --regex '\r +Downloading...\d+%' '' | str replace --regex 'File Size: \d+ Bytes' 'File Size: N'
    # `char` has a sign in C, DEVIATIONS.md: Boot loader
    | str replace --all --regex '[\x{80}-\x{ff}\x{ff80}-\x{ffff}](?=[^\r\n]*\r\n)' '?'
    | str replace --all (ansi escape) "^["
    | split row "\r\n"
}

# The keys for Secure Boot in the variables of the firmware
export def keys [vars: path]: nothing -> list<string> {
    ^virt-fw-vars --input $vars --output-json $"($vars).json" o+e>| ignore
    open $"($vars).json" | get variables | where name in [PK KEK db dbx SetupMode SecureBootEnable CustomMode]
    | each {|v| $"key ($v.name) ($v.attr) ($v.data)" }
}
