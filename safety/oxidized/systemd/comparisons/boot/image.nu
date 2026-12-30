# Files for the disks of ./compare.nu, byte by byte: images with sections as ukify makes them, broken ones, initrds, device trees, pictures.

# The same number for the same words, below n, as in ../cases.nu.
export def pick [n: int, ...from: any]: nothing -> int {
    let digits = ($from | flatten | str join "-" | hash md5 | str substring 0..11)
    ($"0x($digits)" | into int) mod ([$n 1] | math max)
}

# A number in `size` bytes, the lowest first.
export def le [n: int, size: int = 4]: nothing -> binary {
    $n | into binary | bytes at 0..<$size
}

def be [...numbers: int]: nothing -> binary {
    $numbers | each {|n| le $n | bytes reverse } | bytes collect
}

export def number [at: int, size: int = 4]: binary -> int {
    bytes at $at..<($at + $size) | bytes add --end 0x[00 00 00 00 00 00 00 00] | bytes at 0..<8 | into int
}

export def zeros [n: int]: nothing -> binary {
    if $n <= 0 { return 0x[] }
    "" | fill --character "0" --width (2 * $n) | decode hex
}

def pad [multiple: int]: binary -> binary {
    let data = $in
    bytes build $data (zeros ((0 - ($data | bytes length)) mod $multiple))
}

# For ASCII only
export def utf16 []: string -> binary {
    encode ascii | encode hex | str replace --all --regex '(..)' '${1}00' | decode hex
}

# The same bytes for the same words, that look like noise.
export def noise [n: int, ...from: any]: nothing -> binary {
    let block = 0..<(($n + 31) // 32) | each {|i| [...$from $i] | str join "-" | hash sha256 --binary } | bytes collect
    if $n == 0 { 0x[] } else { $block | bytes at 0..<$n }
}

export def round-up [n: int, to: int]: nothing -> int {
    ($n + $to - 1) // $to * $to
}

# Where things are in the headers of a PE file.
def headers []: binary -> record {
    let b = $in
    let pe = ($b | number 60)
    {
        pe: $pe
        table: ($pe + 24 + ($b | number ($pe + 20) 2))
        n: ($b | number ($pe + 6) 2)
        fields: {
            machine: ($pe + 4), sections: ($pe + 6), optional: ($pe + 20), magic: ($pe + 24), entry: ($pe + 40), alignment: ($pe + 56), filealignment: ($pe + 60)
            major: ($pe + 68), size: ($pe + 80), headers: ($pe + 84), dll: ($pe + 94), directories: ($pe + 132), relocations: ($pe + 180)
        }
    }
}

const SECTION_FIELDS = {name: 0, vsize: 8, va: 12, rsize: 16, raw: 20, relocs: 24, flags: 36}
const TWO_BYTES = [machine sections optional magic major dll]

export def sections []: binary -> table {
    let b = $in
    let h = ($b | headers)
    0..<$h.n | each {|i|
        let at = $h.table + 40 * $i
        {name: ($b | bytes at $at..<($at + 8) | decode "iso-8859-1" | str replace --all (char nul) "")} | merge (
            $SECTION_FIELDS | reject name | items {|k, offset| [$k ($b | number ($at + $offset))] } | into record
        )
    }
}

# Writes over what is at an offset.
def overwrite [at: int, new: binary]: binary -> binary {
    let b = $in
    let end = $at + ($new | bytes length)
    let head = (if $at == 0 { 0x[] } else { $b | bytes at 0..<$at })
    bytes build $head $new ($b | bytes at $end..)
}

# Changes the headers. A change is [FIELD VALUE], and [N.FIELD VALUE] for section N, where -1 is the last one.
export def patch [...changes: list<any>]: binary -> binary {
    let image = $in
    $changes | reduce --fold $image {|c, b|
        let h = ($b | headers)
        let parts = ($c.0 | split row ".")
        if ($parts | length) == 1 {
            return ($b | overwrite ($h.fields | get $c.0) (le $c.1 (if $c.0 in $TWO_BYTES { 2 } else { 4 })))
        }
        let i = ($parts.0 | into int)
        let at = $h.table + 40 * (if $i < 0 { $h.n + $i } else { $i }) + ($SECTION_FIELDS | get $parts.1)
        $b | overwrite $at (if $parts.1 == name { $c.1 | encode ascii | bytes add --end (zeros 8) | bytes at 0..<8 } else { le $c.1 })
    }
}

# Adds sections, as ukify does. Each is [NAME BYTES], and with a third item the size that the header says.
#
# Both stubs want them at multiples of 4 KiB. So sections that are changed afterwards overlap the same ones in both.
export def add-sections [sections: list<any>]: binary -> binary {
    const STEP = 4096
    let stub = $in
    let h = ($stub | headers)
    let falign = ($stub | number $h.fields.filealignment)
    let room = (round-up ($stub | number $h.fields.headers) $falign)
    let last = ($stub | sections | last)
    let first_new = $h.table + 40 * $h.n
    if $first_new + 40 * ($sections | length) > $room { error make {msg: $"no room for ($sections | length) sections"} }
    let start = {va: (round-up ($last.va + $last.vsize) $STEP), raw: (round-up ($stub | bytes length) $falign), rows: [], data: []}
    let new = ($sections | reduce --fold $start {|s, all|
        let size = ($s.1 | bytes length)
        let vsize = ($s.2? | default $size)
        let rsize = (round-up $size $falign)
        # Code for the kernel, data for the rest
        let flags = (if $s.0 == .linux { 0x60000020 } else { 0x40000040 })
        let name = ($s.0 | encode ascii | bytes add --end (zeros 8) | bytes at 0..<8)
        {
            va: (round-up ($all.va + ([$vsize 1] | math max)) $STEP)
            raw: ($all.raw + $rsize)
            rows: [...$all.rows (bytes build $name (le $vsize) (le $all.va) (le $rsize) (le $all.raw) (zeros 12) (le $flags))]
            data: [...$all.data $s.1 (zeros ($rsize - $size))]
        }
    })
    let salign = ($stub | number $h.fields.alignment)
    bytes build $stub (zeros ((round-up ($stub | bytes length) $falign) - ($stub | bytes length))) ...$new.data
    | overwrite $first_new ($new.rows | bytes collect)
    | patch [sections ($h.n + ($sections | length))] [size (round-up $new.va $salign)] [headers $room]
}

# As in a real kernel, no section is larger in the file than in memory.
export def fix-sizes []: binary -> binary {
    let b = $in
    let changes = ($b | sections | enumerate | each {|s| [$"($s.index).vsize" (round-up ([$s.item.vsize $s.item.rsize] | math max) 4096)] })
    $b | patch ...$changes
}

# An archive for the kernel. Each file is [NAME BYTES], a directory [NAME null]. A third item is the mode.
export def cpio [...files: list<any>]: nothing -> binary {
    [...$files [TRAILER!!! 0x[]]] | enumerate | each {|f|
        let name = ($f.item.0 | encode utf-8 | bytes add --end 0x[00])
        let data = ($f.item.1 | default 0x[])
        let mode = ($f.item.2? | default (if $f.item.1 == null { 0o40755 } else { 0o100644 }))
        let header = [$f.index $mode 0 0 1 0 ($data | bytes length) 0 0 0 0 ($name | bytes length) 0]
            | each {|n| $n | format number --no-prefix | get lowerhex | fill --alignment right --character "0" --width 8 } | str join
        bytes build (bytes build ($"070701($header)" | encode ascii) $name | pad 4) ($data | pad 4)
    } | bytes collect
}

# A device tree with a property "compatible" and maybe one in a node below.
export def dtb [compatible: list<string>, below: string = ""]: nothing -> binary {
    let strings = ("model\u{0}compatible\u{0}" | encode ascii)
    let texts = ($compatible | each {|c| $"($c)\u{0}" } | str join | encode ascii)
    let below = ($below | encode ascii)
    let nodes = (if ($below | bytes length) == 0 { 0x[] } else { bytes build (be 1) ("sub\u{0}" | encode ascii) (be 3 ($below | bytes length) 0) ($below | pad 4) (be 2) })
    let structure = (bytes build (be 1 0 3 4 0) ("abc\u{0}" | encode ascii) (be 4 3 ($texts | bytes length) 6) ($texts | pad 4) $nodes (be 2 9))
    let at = 56
    let end = $at + ($structure | bytes length)
    bytes build (be 0xd00dfeed ($end + ($strings | bytes length)) $at $end 40 17 16 0 ($strings | bytes length) ($structure | bytes length)) (zeros 16) $structure $strings
}

# The ID of a computer with these strings, as in chid.c.
export def chid [...values: string]: nothing -> binary {
    let input = (bytes build 0x[70 ff d8 12 4c 7f 4c 7d 00 00 00 00 00 00 00 00] ($values | str join "&" | utf16))
    let digest = ($input | ^sha1sum | split row " " | first | decode hex)
    let version = (($digest | number 6 1) mod 16 + 0x50)
    let variant = (($digest | number 8 1) mod 64 + 0x80)
    let swap = {|from, to| $digest | bytes at $from..<$to | bytes reverse }
    bytes build (do $swap 0 4) (do $swap 4 6) (le ($digest | number 7 1) 1) (le $version 1) (le $variant 1) ($digest | bytes at 9..<16)
}

# The section .hwids. A device is [KIND CHID NAME COMPATIBLE], where kind 1 has a device tree and 2 a firmware.
export def hwids [...devices: list<any>]: nothing -> binary {
    const ENTRY = 28
    let texts = ($devices | each {|d| [$d.2 $d.3] | each {|t| $"($t)\u{0}" | encode ascii } } | flatten)
    let at = ($texts | reduce --fold [($ENTRY * (($devices | length) + 1))] {|t, all| [...$all (($all | last) + ($t | bytes length))] })
    let table = ($devices | enumerate | each {|d|
        bytes build (le ($d.item.0 * 0x10000000 + $ENTRY)) $d.item.1 (le ($at | get (2 * $d.index))) (le ($at | get (2 * $d.index + 1)))
    })
    bytes build ...$table (zeros $ENTRY) ...$texts
}

export def efifw [id: string, payload: string = "firmware"]: nothing -> binary {
    let id = ($"($id)\u{0}" | encode ascii)
    bytes build (le 0xfeeddead) (le 16) (le ($id | bytes length)) (le ($payload | str length)) $id ($payload | encode ascii)
}

# A picture of noise. header, offset, size and compression are what the file says, if that is to be wrong.
export def bmp [
    width: int, height: int, depth: int
    --masks: list<int> = [], --colors: int = 0, --compression: int, --header: int = 40, --offset: int, --size: int
]: nothing -> binary {
    let data = (noise ((($width * $depth + 31) // 32) * 4 * $height) $width $height $depth)
    let palette = (if $depth <= 8 { noise (4 * (if $colors > 0 { $colors } else { 2 ** $depth })) palette $depth } else { 0x[] })
    let header = ([$header (40 + 4 * ($masks | length))] | math max)
    let compression = ($compression | default (if ($masks | is-empty) { 0 } else { 3 }))
    let info = (bytes build (le $header) (le $width) (le $height) (le 1 2) (le $depth 2) (le $compression) (le ($data | bytes length)) (zeros 8) (le $colors) (zeros 4) ...($masks | each {|m| le $m }))
    let info = (bytes build $info (zeros ($header - ($info | bytes length))))
    let start = 14 + $header + ($palette | bytes length)
    bytes build ("BM" | encode ascii) (le ($size | default ($start + ($data | bytes length)))) (zeros 4) (le ($offset | default $start)) $info $palette $data
}

# A file .auth with a variable for Secure Boot, without a signature. The firmware takes it while it has no keys.
export def without-signature []: binary -> binary {
    let auth = $in
    # EFI_TIME, and WIN_CERTIFICATE_UEFI_GUID with its size, which includes the signature
    let certificate = ($auth | number 16)
    bytes build ($auth | bytes at 0..<16) (le 24) ($auth | bytes at 20..<40) ($auth | bytes at (16 + $certificate)..)
}
