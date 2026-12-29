#!/usr/bin/env nu
# upstream-changes.nu OLD NEW [--patch DIR]: what a new release of systemd means for this port. OLD and NEW are upstream's source trees. Prints
# each C file that differs with the Rust files that are a port of it, by the names in their comments and otherwise by their own name. With
# --patch the differences go into DIR, one file for each.
#
# A file without a counterpart is either new, or its port has another name and says nowhere what it is of: both need a look.
const ROOT = (path self | path dirname | path dirname)

def main [old: path, new: path, --patch: path] {
    let changed = (^diff --recursive --brief --new-file $"($old)/src" $"($new)/src" | complete | get stdout | lines
        | parse "Files {old} and {new} differ" | get new | path relative-to $new
        | where {|f| $f =~ '\.(c|h|in|gperf|policy|conf)$' and $f !~ '^src/(include/uapi|ukify)/' })

    let ours = (glob $"($ROOT)/crates/**/*.rs" --exclude ["**/target/**"] | each {|f| {
        file: ($f | path relative-to $"($ROOT)/crates")
        named: (open --raw $f | decode utf-8 | parse --regex '(?<c>src/[\w./-]+\.[ch])\b' | get c | uniq)
        stem: ($f | path parse | get stem | str replace --all "_" "-")
    } })
    let by_name = ($ours | each {|o| $o.named | each {|c| {c: $c, file: $o.file} } } | flatten | group-by c)
    let by_stem = ($ours | group-by stem)

    let table = ($changed | par-each --keep-order {|c|
        let diff = (^diff --unified --new-file $"($old)/($c)" $"($new)/($c)" | complete | get stdout)
        if $patch != null {
            mkdir $patch
            $diff | save --force $"($patch)/($c | str replace --all '/' '%').patch"
        }
        let source = ($c | str replace --regex '\.h$' '.c')
        let stem = ($c | path parse | get stem)
        {
            c: $c
            added: ($diff | lines | skip 2 | where {|l| $l starts-with "+" } | length)
            removed: ($diff | lines | skip 2 | where {|l| $l starts-with "-" } | length)
            rust: (($by_name | get --optional $source | default [] | get file?) | append ($by_stem | get --optional $stem | default [] | get file?) | uniq)
        }
    })
    print ($table | update rust {|r| $r.rust | str join " " } | sort-by added --reverse | table --width 200 --index false)
    print ($"($table | length) files differ, with ($table.added | math sum) lines added and ($table.removed | math sum) removed. "
        + $"($table | where {|r| $r.rust | is-empty } | length) have no counterpart that is known by name.")
}
