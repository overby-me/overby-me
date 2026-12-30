#!/usr/bin/env nu
# stays.nu DIR...: the programs in there, linked against the C library of the system, that have to stay like that, as a list for tools/build-static.nu and
# ./install-static.nu. They load libraries in C, which a static program cannot, or modules of others.

const HERE = path self .

def main [...dirs: path] {
    let modules = (open $"($HERE)/c-library.nuon" | default false also
        | where {|p| $p.unless? == null or ($env | get --optional $p.unless.0) != $p.unless.1 }
        | each {|p| {name: $p.name, also: $p.also, loads: [$"modules for ($p.modules)"]} })
    let programs = ($dirs | each {|d| ^find $d -maxdepth 1 -type f -perm -u+x | lines } | flatten | sort)
    let libraries = ($programs | each {|f|
        # Which libraries depends on the options that the program was built with.
        let loads = (^readelf --string-dump=.note.dlopen $f o+e>| lines | parse --regex '"soname":\["(?<l>[^"]+)"' | get l | uniq)
        if ($loads | is-not-empty) { {name: ($f | path basename), also: false, loads: $loads} }
    } | compact)
    # One that needs both has no use for a static twin.
    let only_modules = ($modules | where name not-in $libraries.name)
    $libraries | each {|l| $l | update loads {|l| $l.loads ++ ($modules | where name == $l.name | get loads | flatten) } }
        | append $only_modules | sort-by name | to nuon --indent 4 | print
}
