#!/usr/bin/env nu
# check-symbols.nu LIBRARY SYM: whether LIBRARY exports what upstream's version script SYM lists, each name in its version, and nothing
# else. A program that was linked to upstream's library starts with ours only if that is so.

# What SYM promises, one row for each name.
def promised [sym: path]: nothing -> table<symbol: string, version: string> {
    open --raw $sym
    | str replace --all --regex '(?s)/\*.*?\*/' ''
    | parse --regex '(?s)(?<version>\w+)\s*\{(?<body>.*?)\}'
    | each {|node| $node.body | parse --regex '(?<symbol>\w+);' | insert version $node.version }
    | flatten
}

def exported [library: path]: nothing -> table<symbol: string, version: string> {
    ^readelf --wide --dyn-syms $library
    | lines
    | parse --regex '\s(?:FUNC|OBJECT|TLS|NOTYPE|IFUNC)\s+(?:GLOBAL|WEAK|UNIQUE)\s+\S+\s+(?<section>\S+)\s+(?<name>\S+)'
    # The versions themselves are absolute symbols.
    | where section not-in ["UND" "ABS"]
    | each {|s|
        let parts = ($s.name | split row --regex '@+')
        {symbol: $parts.0, version: ($parts | get 1? | default "none")}
    }
}

def main [library: path, sym: path, --all (-a) # print every name instead of the first 20 of each kind
] {
    let want = (promised $sym)
    let have = (exported $library)
    if ($want | is-empty) { error make --unspanned {msg: $"($sym): no names in it"} }

    let versions = ($have | reduce --fold {} {|s, all| $all | upsert $s.symbol $s.version })
    let missing = ($want | where {|s| ($versions | get --optional $s.symbol) == null })
    let moved = ($want | where {|s| ($versions | get --optional $s.symbol | default $s.version) != $s.version })
    let extra = ($have | where symbol not-in $want.symbol)

    for kind in [[what rows]; ["missing" $missing] ["in another version" $moved] ["not upstream's" $extra]] {
        let shown = (if $all { $kind.rows } else { $kind.rows | first 20 })
        for s in $shown { print --stderr $"($kind.what): ($s.symbol)@@($s.version)" }
        let rest = (($kind.rows | length) - ($shown | length))
        if $rest > 0 { print --stderr $"($kind.what): ($rest) more" }
    }
    let good = (($want | length) - ($missing | length) - ($moved | length))
    print $"($library | path basename): ($good) of ($want | length) symbols, ($extra | length) too many"
    if $good != ($want | length) or ($extra | is-not-empty) { exit 1 }
}
