#!/usr/bin/env nu
# make-archives.nu DIRECTORY: archives of one tree from every program that writes tar or cpio and is in $PATH (GNU tar and cpio, bsdtar and
# bsdcpio, busybox, Python, Go), in all their formats, for $ARCHIVE_CORPUS of versus_libarchive. DIRECTORY must not exist.

const PYTHON = '
import sys, tarfile
out, tree = sys.argv[1:]
for name in "USTAR", "GNU", "PAX":
    with tarfile.open(f"{out}/python-{name}.tar", "w", format=getattr(tarfile, name + "_FORMAT")) as t:
        def change(i):
            i.uid, i.uname = 5000000, "jörg"
            if name == "USTAR":
                if len(i.name) > 100 or len(i.linkname) > 100:
                    return None
                i.uid = i.mtime = 5
            if name == "PAX":
                i.pax_headers = {"comment": "日本", "SCHILY.xattr.user.x": "y"}
                i.mtime = 1.25
            return i
        t.add(tree, "tree", filter=change)
'

const GO = '
package main

import (
	"archive/tar"
	"io"
	"os"
	"path/filepath"
)

func main() {
	out, tree := os.Args[1], os.Args[2]
	for name, format := range map[string]tar.Format{"unknown": tar.FormatUnknown, "ustar": tar.FormatUSTAR, "pax": tar.FormatPAX, "gnu": tar.FormatGNU} {
		f, _ := os.Create(out + "/go-" + name + ".tar")
		w := tar.NewWriter(f)
		filepath.Walk(tree, func(p string, i os.FileInfo, err error) error {
			if err != nil {
				return nil
			}
			link := ""
			if i.Mode()&os.ModeSymlink != 0 {
				link, _ = os.Readlink(p)
			}
			h, err := tar.FileInfoHeader(i, link)
			if err != nil {
				return nil
			}
			h.Name, _ = filepath.Rel(tree, p)
			if i.IsDir() {
				h.Name += "/"
			}
			h.Format = format
			if format == tar.FormatPAX {
				h.PAXRecords = map[string]string{"SCHILY.xattr.user.go": "a=b\n"}
			}
			if w.WriteHeader(h) != nil {
				w = tar.NewWriter(f)
				return nil
			}
			if i.Mode().IsRegular() {
				if g, err := os.Open(p); err == nil {
					io.Copy(w, g)
					g.Close()
				}
			}
			return nil
		})
		w.Close()
		f.Close()
	}
}
'

def make-tree [tree: path] {
    let deep = (1..14 | each { "a-directory" } | str join "/")
    mkdir $tree $"($tree)/($deep)" $"($tree)/empty"
    "hello\n" | save $"($tree)/file"
    ^ln $"($tree)/file" $"($tree)/hardlink"
    ^ln $"($tree)/file" $"($tree)/($deep)/hardlink"
    ^ln -s file $"($tree)/symlink"
    ^ln -s $"('x' | fill --character 'x' --width 150)" $"($tree)/long-symlink"
    ^ln $"($tree)/symlink" $"($tree)/hardlink-of-symlink"
    ^mkfifo $"($tree)/fifo"
    "x" | save $"($tree)/('n' | fill --character 'n' --width 200)"
    "x" | save $"($tree)/($deep)/file at the end of a name of more than a hundred and fifty five bytes"
    "x" | save $"($tree)/jörg 日本"
    "x" | save $"($tree)/e(char --unicode '301')"
    "x" | save $"($tree)/new\nline"
    random binary 100000 | save $"($tree)/binary"
    "" | save $"($tree)/nothing"
    "#!/bin/sh\n" | save $"($tree)/suid"
    ^chmod 4755 $"($tree)/suid"
    ^touch --date=1960-01-01T00:00:00Z $"($tree)/file"
    ^touch --date=2200-01-01T00:00:00.123456789Z $"($tree)/binary"
    # Holes at the start, in the middle and at the end, many of them, and nothing else.
    for hole in [[name parts size]; [start [1000000] 1000010] [middle [0 500000 900000] 900010] [end [0] 700000] [many (0..60 | each {|i| $i * 131072}) 9000000] [all [] 300000]] {
        let file = $"($tree)/hole-($hole.name)"
        "" | save $file
        for offset in $hole.parts {
            "data" | ^dd $"of=($file)" bs=1 $"seek=($offset)" conv=notrunc status=none
        }
        ^truncate --size $hole.size $file
    }
    if (which setfattr | is-not-empty) {
        try { ^setfattr --name user.test --value "a value" $"($tree)/file" }
        try { ^setfattr --name user.binary --value 0x00ff3d0a $"($tree)/empty" }
    }
    if (which setfacl | is-not-empty) {
        try { ^setfacl --modify user:1:rwx,group:5:r,mask::rx $"($tree)/binary" }
        try { ^setfacl --modify default:user:1:rwx,user:70000:x $"($tree)/empty" }
    }
}

def main [directory: path] {
    mkdir $directory
    let tree = $"($directory)/../(($directory | path basename) + '.tree')"
    make-tree $tree
    let tree = ($tree | path expand)
    let out = ($directory | path expand)
    cd $tree
    # A program that cannot do something may still have written a part.
    let run = {|name, program, arguments| if (which $program | is-not-empty) { ^$program ...$arguments | complete | ignore } }

    for format in [v7 oldgnu gnu ustar posix] {
        do $run null tar [--create $"--format=($format)" --file $"($out)/gnu-($format).tar" .]
        do $run null tar [--create --sparse --acls --xattrs "--xattrs-include=*" $"--format=($format)" --owner=nobody:3000000 --file $"($out)/gnu-($format)-sparse.tar" .]
    }
    for version in ["0.0" "0.1" "1.0"] {
        do $run null tar [--create --sparse $"--sparse-version=($version)" --format=posix --file $"($out)/gnu-sparse-($version).tar" .]
    }
    do $run null tar [--create --format=gnu $"--listed-incremental=($out).snar" --label=label --file $"($out)/gnu-incremental.tar" .]
    do $run null tar [--create --format=posix --pax-option=globexthdr.name=x,comment=text --file $"($out)/gnu-global.tar" .]
    do $run null tar [--create --format=posix --pax-option=mtime=5 --file $"($out)/gnu-global-mtime.tar" .]

    for format in [ustar pax paxr gnutar v7tar cpio newc odc bin] {
        # The binary formats have no named pipes.
        do $run null bsdtar [--create --format $format --exclude fifo --file $"($out)/bsdtar-($format)" .]
    }
    do $run null bsdtar [--create --format pax --options hdrcharset=BINARY --file $"($out)/bsdtar-pax-binary" .]

    let names = (glob "**" | each {|p| $p | path relative-to $tree } | where {|p| $p != "" } | str join (char --integer 0))
    for format in [bin odc newc crc tar ustar hpbin hpodc] {
        if (which cpio | is-not-empty) {
            $names | ^cpio --create --null --quiet $"--format=($format)" $"--file=($out)/gnu-cpio-($format)" | complete | ignore
        }
    }
    if (which busybox | is-not-empty) {
        do $run null busybox [tar -c -f $"($out)/busybox.tar" .]
        $names | str replace --all (char --integer 0) "\n" | ^busybox cpio -o -H newc -F $"($out)/busybox.cpio" | complete | ignore
    }
    if (which python3 | is-not-empty) { ^python3 -I -c $PYTHON $out $tree }
    if (which go | is-not-empty) {
        let source = (mktemp --directory --tmpdir)
        $GO | save $"($source)/main.go"
        with-env {GOCACHE: $"($source)/cache", GOFLAGS: "-mod=mod", GO111MODULE: "off", HOME: $source} { ^go run $"($source)/main.go" $out $tree }
        ^chmod --recursive u+w $source
        rm --recursive $source
    }
    # Some leave an empty file if they do not know a format.
    ls $out | where size == 0B | each {|f| rm $f.name } | ignore
    print $"(ls $out | length) archives in ($out)"
}
