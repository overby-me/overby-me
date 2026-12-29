#!/usr/bin/env nu
# make-core-dumps.nu DIRECTORY: core dumps of programs that die in many ways, for $CORE_DUMPS of versus_elfutils. gdb writes them, so that the
# kernel has nothing to do with it. It takes the compilers that are in $PATH (gcc and g++, clang, rustc, go), and wants gdb and binutils.
# DIRECTORY must not exist. NAME.exe is a link to the program of NAME.core.

const HERE = path self .

const C = [plain deep signal altstack timer "null" wild stack abort assert qsort threads manythreads smash dlopen syscall]
const CXX = [virtual throw destructor sort thread]

const METADATA = '{"type":"rpm","name":"crash","version":"1.2-3","architecture":"x86_64","osCpe":"cpe:/o:example:1"}'

# What the compiler is told, and what is done with the program then.
const VARIANTS = {
    o0: [[-O0 -g] keep]
    o2: [[-O2 -g] keep]
    o2-dwarf4: [[-O2 -g -gdwarf-4] keep]
    o2-nog: [[-O2] keep]
    o2-stripped: [[-O2] strip]
    debugframe: [[-O2 -g -fno-asynchronous-unwind-tables -fno-unwind-tables] keep]
    frame-pointer: [[-O2 -fno-asynchronous-unwind-tables -fno-unwind-tables -fno-omit-frame-pointer] keep]
    nothing: [[-O2 -fno-asynchronous-unwind-tables -fno-unwind-tables -fomit-frame-pointer] keep]
    zlib: [[-O2 -g -gz=zlib] keep]
    split: [[-O2 -g -gsplit-dwarf] keep]
    nopie: [[-O2 -g -no-pie] keep]
    lto: [[-O2 -g -flto] keep]
    link: [[-O2 -g] link]
    mini: [[-O2 -g] mini]
    metadata: [[-O2 -g "-Wl,--build-id" -Xlinker $"--package-metadata=($METADATA)"] keep]
}

def finish [program: path, how: string] {
    match $how {
        keep => {}
        strip => { ^strip -s $program }
        # The debug information is in a file next to it.
        link => {
            ^objcopy --only-keep-debug $program $"($program).debug"
            ^strip -s $program
            cd ($program | path dirname)
            ^objcopy $"--add-gnu-debuglink=($program | path basename).debug" $program
        }
        # GDB, "MiniDebugInfo": only the symbols, compressed.
        mini => {
            ^objcopy --only-keep-debug $program $"($program).mini"
            ^objcopy -S --remove-section .comment $"--keep-symbols=(symbols $program)" $"($program).mini"
            ^strip -s $program
            ^xz -f $"($program).mini"
            ^objcopy --add-section $".gnu_debugdata=($program).mini.xz" $program
        }
    }
}

# A file with the names of all functions.
def symbols [program: path]: nothing -> path {
    let file = $"($program).symbols"
    ^nm $program --format=posix --defined-only
    | lines
    | parse --regex '^(?<name>\S+) [Tt] '
    | get name
    | save $file
    $file
}

def has [program: string]: nothing -> bool {
    (which $program | length) > 0
}

def main [directory: path] {
    let programs = $directory | path join programs
    mkdir $directory $programs
    let source = {|name| $HERE | path join programs $name }
    let library = $programs | path join library.so

    mut runs = []
    if (has gcc) {
        ^gcc -O2 -g -shared -fPIC "-Wl,-soname,libother.so.1" -Xlinker $"--package-metadata=($METADATA)" (do $source library.c) -o $library
    }
    for language in [[compiler source name ways]; [gcc crash.c c $C] [g++ crash.cc cc $CXX] [clang crash.c clang $C]] {
        if not (has $language.compiler) { continue }
        for variant in ($VARIANTS | transpose name value) {
            let program = $programs | path join $"($language.name)-($variant.name)"
            let r = do { ^$language.compiler ...$variant.value.0 (do $source $language.source) -o $program -lpthread } | complete
            # Some compiler or linker lacks something.
            if $r.exit_code != 0 { print $"no ($program | path basename)"; continue }
            finish $program $variant.value.1
            $runs ++= ($language.ways | each {|way| {program: $program, way: $way} })
        }
    }
    if (has rustc) {
        for flags in [[name flags ways]; [debug [-g] [plain thread map]] [release [-O -Cdebuginfo=1 -Cpanic=abort] [plain panic thread map]] [stripped [-O -Cstrip=symbols] [plain thread map]]] {
            let program = $programs | path join $"rust-($flags.name)"
            ^rustc --edition 2024 ...$flags.flags (do $source crash.rs) -o $program
            $runs ++= ($flags.ways | each {|way| {program: $program, way: $way} })
        }
    }
    if (has go) {
        let program = $programs | path join go
        with-env {CGO_ENABLED: "0", GOCACHE: ($programs | path join cache)} { ^go build -o $program (do $source crash.go) }
        $runs ++= ([nil panic goroutines abort] | each {|way| {program: $program, way: $way} })
    }

    for run in $runs {
        let core = $directory | path join $"($run.program | path basename)@($run.way)"
        # A signal that the program wants to have is not its end.
        let commands = [
            "set confirm off"
            "handle SIGUSR1 SIGALRM nostop noprint pass"
            "run"
            $"generate-core-file ($core).core"
            "kill"
        ]
        let arguments = $commands | each {|c| [-ex $c] } | flatten
        do { ^timeout 60 gdb -nx -batch ...$arguments --args $run.program $run.way $library } | complete | ignore
        if ($"($core).core" | path exists) { ^ln -s $run.program $"($core).exe" } else { print $"no core dump: ($core)" }
    }
}
