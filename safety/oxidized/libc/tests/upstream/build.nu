#!/usr/bin/env nu
# build.nu LIBRARY OUT --libc-test DIR ...: compiles the tests of others, each once with glibc and once with ours, of which LIBRARY is the directory.
# OUT gets the programs and cases.nuon, which says for those that were not built why.

# All of them are C programs of one file, unless `more` names others.
def cases [libc_test: path, open_posix: path, picolibc: path, wasi_libc: path] {
    let common = $"($libc_test)/src/common"
    # Without the default glibc's headers take __sysv_signal() for signal(), which nobody calls who does not ask for old standards.
    let xsi = [-std=c99 -D_POSIX_C_SOURCE=200809L -D_DEFAULT_SOURCE]
    # The flags that its own build takes.
    let musl = [...$xsi -fno-builtin -frounding-math -D_FILE_OFFSET_BITS=64 $"-I($common)"]
    [
        ...(glob $"($libc_test)/src/{functional,regression,math}/*.c" | sort | where $it !~ "_dso.c$" | each {|f|
            let name = $f | path relative-to $"($libc_test)/src" | str replace --regex '\.c$' ""
            let loads = $name =~ "dlopen|new-dtv"
            {
                suite: "libc-test", name: $name, file: $f, flags: $musl, helpers: true
                more: (if ($name | str ends-with "tls_align") { [($f | str replace ".c" "_dso.c")] } else { [] })
                ...(if $loads { {not: "loads a shared library"} } else { {} })
            }
        })
        ...(glob $"($open_posix)/{conformance/interfaces,conformance/behavior,functional}/**/*.c" | sort | where $it !~ "-buildonly.c$" | each {|f|
            # The others are included by these.
            if (open --raw $f) =~ '(?m)^\s*(static\s+)?(int|void)?\s*main\s*\(' {
                {
                    suite: "Open POSIX", name: ($f | path relative-to $open_posix | str replace "conformance/interfaces/" "" | str replace --regex '\.c$' ""), file: $f
                    flags: [...$xsi -D_XOPEN_SOURCE=700 $"-I($open_posix)/include" $"-I($f | path dirname)"]
                }
            }
        } | compact)
        ...(glob $"($picolibc)/test/{libc-testsuite,test-posix,test-string,test-stdio,test-stdlib,test-ctype,testsuite/newlib.*}/*.c" | sort | where $it !~ "newlib.math" | each {|f|
            {
                suite: "picolibc", name: ($f | path relative-to $"($picolibc)/test" | str replace --regex '\.c$' ""), file: $f
                flags: [-std=gnu17 -D_GNU_SOURCE -fno-builtin -DTESTS_ENABLE_POSIX_IO $"-I($picolibc)/test/testsuite/include" $"-I($f | path dirname)"]
            }
        })
        ...(glob $"($wasi_libc)/test/src/**/*.c" | sort | each {|f|
            let name = $f | path relative-to $"($wasi_libc)/test/src" | str replace --regex '\.c$' ""
            {
                suite: "wasi-libc", name: $name, file: $f, flags: [-std=gnu17 -D_GNU_SOURCE -fno-builtin $"-I($common)" $"-I($libc_test)"], helpers: true
                args: ({argv_two_args: [foo bar], opendir: ["."], open_relative_path: ["."]} | get --optional $name | default [])
                env: (if $name == external_env { {VAR1: "foo", VAR2: "bar"} } else { {} })
                ...(if $name =~ "sockets-(multiple-)?(server|client)" { {not: "is one half of a pair of programs"} } else { {} })
            }
        })
    ]
}

def main [
    library: path
    out: path
    --support: path # support.c
    --libc-test: path
    --open-posix: path
    --picolibc: path
    --wasi-libc: path
    --only: string = "" # a regular expression for SUITE/NAME
] {
    mkdir $out
    let gcc = (^cc -print-libgcc-file-name | str trim)
    let has = (^nm --defined-only $"($library)/libc.a" | complete | get stdout | parse --regex '(?m)^[0-9a-f]+ [TWVDB] (?<name>\S+)$' | get name | uniq)
    let base = [-w -O1 -g0 -fPIE -U_FORTIFY_SOURCE]
    let helpers = $"($out)/helpers"
    mkdir $helpers
    for f in (glob $"($libc_test)/src/common/*.c" | where $it !~ "runtest.c$") {
        ^cc ...$base -std=c99 -D_POSIX_C_SOURCE=200809L -fno-builtin -c -o $"($helpers)/($f | path parse | get stem).o" $f
    }
    ^ar rcs $"($helpers)/libtest.a" ...(glob $"($helpers)/*.o")
    ^cc ...$base -fno-builtin -ffunction-sections -c -o $"($helpers)/support.o" $support
    ^ar rcs $"($helpers)/support.a" $"($helpers)/support.o"
    let all = (cases $libc_test $open_posix $picolibc $wasi_libc | where $"($it.suite)/($it.name)" =~ $only)
    let results = ($all | par-each --keep-order {|case|
        let case = {more: [], args: [], env: {}, helpers: false, not: null} | merge $case
        let id = $"($case.suite)/($case.name)" | str replace --all --regex '[/ ]' "_"
        let function = $case.name | split row "/" | first
        let row = {suite: $case.suite, name: $case.name, args: $case.args, env: $case.env}
        if $case.not != null { return {...$row, program: null, why: $case.not, missing: []} }
        if $case.suite == "Open POSIX" and $case.name !~ '^(functional|conformance)/' and $function not-in $has {
            return {...$row, program: null, why: "is about a function that ours does not have", missing: [$function]}
        }
        let objects = ([$case.file ...$case.more] | enumerate | each {|f|
            let object = $"($out)/($id).($f.index).o"
            let r = (^cc ...$base ...$case.flags -c -o $object $f.item | complete)
            if $r.exit_code == 0 { $object }
        } | compact)
        if ($objects | length) != 1 + ($case.more | length) { return {...$row, program: null, why: "does not compile with glibc's headers", missing: []} }
        let linked = [...$objects ...(if $case.helpers { [$"($helpers)/libtest.a"] } else { [] })]
        let glibc = (^cc -pie -o $"($out)/($id).glibc" ...$linked -lm -lpthread -lrt | complete)
        let ours = (^cc -static-pie -nostartfiles -nostdlib -Wl,--gc-sections -o $"($out)/($id).ours" ...$linked $"($helpers)/support.a" $"($library)/libc.a" $gcc $"($library)/libc.a" | complete)
        rm ...$objects
        let missing = ($ours.stderr | parse --regex "undefined reference to `(?<name>[^']+)'" | get name | uniq | sort)
        {
            ...$row
            program: (if $glibc.exit_code == 0 and $ours.exit_code == 0 { $id })
            why: (if $glibc.exit_code != 0 { "calls what glibc does not have" } else if ($missing | is-not-empty) { "calls what ours does not have" } else if $ours.exit_code != 0 { $"does not link: ($ours.stderr | lines | last 1 | str join)" })
            missing: $missing
        }
    })
    rm --recursive $helpers
    $results | to nuon --indent 1 | save --force $"($out)/cases.nuon"
    for s in ($results | group-by --to-table suite) { print $"($s.suite): ($s.items | where program != null | length) of ($s.items | length) are programs now" }
}
