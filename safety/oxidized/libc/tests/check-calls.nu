#!/usr/bin/env nu
# check-calls.nu FILE...: fails if something in an archive or a program calls a function that may be missing, without looking first.
#
# A weak name that nobody has is no error for the linker: it becomes address 0, and whoever calls that ends there. Once a whole archive was made
# weak, and with it what it wanted from others. So an archive may only ask for weak names that the sources look at. In a program the names are gone.
# There every call goes to an address or by way of a slot in the table that the linker makes, and no slot may be empty. What was looked at first
# is called from a register.

# With a type that forces the look, or, as the first one, only compared.
const LOOKED_AT = '^(_DYNAMIC|_nss_systemd_\w+)$'

def archive [file: path]: nothing -> list<string> {
    let names = (^nm $file o+e>| lines)
    if ($names | where $it =~ '^[0-9a-f]+ [TW] ' | is-empty) { error make {msg: $"($file) has no functions"} }
    # `W` is weak and there, `w` is weak and not there.
    $names | parse --regex '^ +[wv] (?<name>\S+)$' | get name | uniq | where $it !~ $LOOKED_AT | each {|n| $"asks for ($n), but works on without it" }
}

def program [file: path]: nothing -> list<string> {
    let all = (^objdump -d --section=.text --no-show-raw-insn $file | ^grep -E '(call|jmp) +(\*0x[0-9a-f]+\(%rip\)|\*-0x[0-9a-f]+\(%rip\)|(0x)?0( |$))' | lines)
    let direct = ($all | where $it =~ '(call|jmp) +(0x)?0( |$)' | each {|l| $"goes to address 0 at ($l | str trim | split row ':' | first)" })
    let calls = ($all | parse --regex '^ *(?<at>[0-9a-f]+):.*# (?<slot>[0-9a-f]+)')
    if ($calls | is-empty) { error make {msg: $"($file) has no calls through slots, or objdump cannot read it"} }
    let sections = (^readelf --wide --section-headers $file | lines
        | parse --regex '\] \.got\S* +PROGBITS +(?<at>[0-9a-f]+) (?<offset>[0-9a-f]+) (?<size>[0-9a-f]+)' | update cells {|c| $c | into int --radix 16 })
    let bytes = (open --raw $file | into binary)
    let empty = ($calls | group-by --to-table slot | where {|s|
        let slot = ($s.slot | into int --radix 16)
        let section = ($sections | where {|x| $x.at <= $slot and $slot < $x.at + $x.size } | get --optional 0)
        # Anywhere else it is a variable, which somebody sets and looks at. The linker's table is .got.
        if $section == null { false } else {
            let at = $section.offset + $slot - $section.at
            ($bytes | bytes at $at..<($at + 8) | into int) == 0
        }
    })
    # The program fills some in when it starts.
    let slots = ($empty | get --optional slot | default [])
    let filled = (^readelf --wide --relocs $file | lines | parse --regex '^ *0*(?<slot>[0-9a-f]+) ' | get slot | where $it in $slots)
    let empty = ($empty | where slot not-in $filled)
    $direct ++ ($empty | each {|s| $"calls through the empty slot at ($s.slot), at ($s.items.at | first 3 | str join ', ')" })
}

def main [...files: path] {
    if ($files | is-empty) { error make {msg: "no files to look at"} }
    let bad = ($files | each {|f|
        (if (open --raw $f | into binary | bytes at 0..<7) == 0x[213c617263683e] { archive $f } else { program $f }) | each {|t| $"($f | path basename) ($t)" }
    } | flatten)
    for b in $bad { print $b }
    if ($bad | is-not-empty) { exit 1 }
    print $"No calls of nothing in ($files | each { path basename } | str join ', ')."
}
