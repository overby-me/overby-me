#!/usr/bin/env nu
# images.nu DIRECTORY [SOURCE]: images for the comparisons of crates/sd-blkid with libblkid: one for each file system and partition table
# that there is a program for in $PATH, and those of util-linux's own tests if SOURCE is its source code. No privileges are needed.

def partition [image: path, table: string, sector_size: int = 512] {
    $table | ^sfdisk --quiet --sector-size $sector_size $image
}

def main [directory: path, source?: path] {
    mkdir $directory $"($directory)/content"
    "hello" | save --force $"($directory)/content/file"
    let content = $"($directory)/content"
    let gpt = "label: gpt\nsize=8M, type=C12A7328-F81F-11D2-BA4B-00A0C93EC93B\nsize=8M, type=0FC63DAF-8483-4772-8E79-3D69D8477DE4, name=data\n"
    let dos = "label: dos\nsize=8M, type=83, bootable\nsize=16M, type=5\nsize=4M, type=82\nsize=4M, type=83\n"
    let nested = "label: dos\nsize=8M, type=a5\nsize=8M, type=a9\nsize=8M, type=a6\nsize=8M, type=81\n"

    # Name, size in MiB, the program, and what fills it.
    let images = [
        [name size program make];
        [ext2 16 mkfs.ext2 {|f| ^mkfs.ext2 -q -L "a label" $f }]
        [ext3 16 mkfs.ext3 {|f| ^mkfs.ext3 -q $f }]
        [ext4 16 mkfs.ext4 {|f| ^mkfs.ext4 -q -L "ä/label" $f }]
        [ext4-no-journal 16 mkfs.ext4 {|f| ^mkfs.ext4 -q -O ^has_journal $f }]
        [ext4-1k 16 mkfs.ext4 {|f| ^mkfs.ext4 -q -b 1024 $f }]
        [ext4-journal 16 mkfs.ext4 {|f| ^mkfs.ext4 -q -O journal_dev $f }]
        [btrfs 128 mkfs.btrfs {|f| ^mkfs.btrfs -q -L label $f }]
        [btrfs-sha256 128 mkfs.btrfs {|f| ^mkfs.btrfs -q --csum sha256 $f }]
        [btrfs-xxhash 128 mkfs.btrfs {|f| ^mkfs.btrfs -q --csum xxhash $f }]
        [btrfs-blake2 128 mkfs.btrfs {|f| ^mkfs.btrfs -q --csum blake2 $f }]
        [xfs 320 mkfs.xfs {|f| ^mkfs.xfs -q -L label $f }]
        [xfs-4k 320 mkfs.xfs {|f| ^mkfs.xfs -q -s size=4096 $f }]
        [f2fs 128 mkfs.f2fs {|f| ^mkfs.f2fs -q -l "ä label" $f }]
        [exfat 16 mkfs.exfat {|f| ^mkfs.exfat -q -L "ä label" $f }]
        [vfat-12 4 mkfs.vfat {|f| ^mkfs.vfat -F 12 -n LABEL $f }]
        [vfat-16 32 mkfs.vfat {|f| ^mkfs.vfat -F 16 $f }]
        [vfat-32 64 mkfs.vfat {|f| ^mkfs.vfat -F 32 -n "A LABEL" $f }]
        [vfat-32-4k 300 mkfs.vfat {|f| ^mkfs.vfat -F 32 -S 4096 $f }]
        [erofs 0 mkfs.erofs {|f| ^mkfs.erofs --quiet -L label $f $content }]
        [squashfs 0 mksquashfs {|f| ^mksquashfs $content $f -quiet -noappend }]
        [iso9660 0 xorriso {|f| ^xorriso -as mkisofs -quiet -V LABEL -publisher me -o $f $content }]
        [iso9660-joliet 0 xorriso {|f| ^xorriso -as mkisofs -quiet -J -V "a_label" -A app -o $f $content }]
        [udf 16 mkudffs {|f| ^mkudffs --label "ä label" --blocksize=512 $f }]
        [udf-2k 16 mkudffs {|f| ^mkudffs --blocksize=2048 --media-type=cdrw $f }]
        [udf-4k 32 mkudffs {|f| ^mkudffs --blocksize=4096 $f }]
        [ntfs 16 mkntfs {|f| ^mkntfs --quiet --force --fast --label "ä label" $f }]
        [ntfs-2k 32 mkntfs {|f| ^mkntfs --quiet --force --fast --sector-size 2048 $f }]
        [jfs 32 mkfs.jfs {|f| ^mkfs.jfs -q -L label $f }]
        [nilfs2 160 mkfs.nilfs2 {|f| ^mkfs.nilfs2 -q -L label $f }]
        [hfsplus 16 mkfs.hfsplus {|f| ^mkfs.hfsplus -v "ä label" $f }]
        [hfsplus-wrapped 32 mkfs.hfsplus {|f| ^mkfs.hfsplus -w -v label $f }]
        [hfs 16 hformat {|f| with-env {HOME: $directory} { ^hformat -l label $f } }]
        [gfs2 64 mkfs.gfs2 {|f| ^mkfs.gfs2 -q -O -p lock_dlm -t cluster:name -J 8 $f }]
        [bcache 16 make-bcache {|f| ^make-bcache --bdev $f }]
        [bcache-cache 64 make-bcache {|f| ^make-bcache --cset-uuid 0b41c7b0-5c4c-4232-9bbe-4e29e5bde682 --cache --bucket 512k $f }]
        [bcachefs 64 mkfs.bcachefs {|f| ^mkfs.bcachefs --fs_label label $f }]
        [apfs 64 mkapfs {|f| ^mkapfs -L label $f }]
        [romfs 0 genromfs {|f| ^genromfs -f $f -d $content -V label }]
        [cramfs 0 mkfs.cramfs {|f| ^mkfs.cramfs -n label $content $f }]
        [cramfs-big-endian 0 mkfs.cramfs {|f| ^mkfs.cramfs -N big $content $f }]
        [minix 16 mkfs.minix {|f| ^mkfs.minix $f }]
        [minix-2 16 mkfs.minix {|f| ^mkfs.minix -2 $f }]
        [minix-3 16 mkfs.minix {|f| ^mkfs.minix -3 $f }]
        [bfs 16 mkfs.bfs {|f| ^mkfs.bfs -V vol -F name $f }]
        [ubifs 0 mkfs.ubifs {|f| ^mkfs.ubifs --root $content --min-io-size 2048 --leb-size 126976 --max-leb-cnt 100 --output $f }]
        [ubi 0 ubinize {|f|
            ^mkfs.ubifs --root $content --min-io-size 2048 --leb-size 126976 --max-leb-cnt 100 --output $"($f).tmp"
            $"[u]\nmode=ubi\nimage=($f).tmp\nvol_id=0\nvol_type=dynamic\nvol_name=v\n" | save $"($f).ini"
            ^ubinize --output $f --min-io-size 2048 --peb-size 128KiB $"($f).ini"
            rm $"($f).tmp" $"($f).ini"
        }]
        [swap 16 mkswap {|f| ^mkswap --quiet --label "a label" $f }]
        [swap-64k 16 mkswap {|f| ^mkswap --quiet --pagesize 65536 $f }]
        [swap-big-endian 16 mkswap {|f| ^mkswap --quiet --endianness big $f }]
        [luks1 16 cryptsetup {|f| "x" | ^cryptsetup luksFormat --batch-mode --type luks1 --pbkdf-force-iterations 1000 $f - }]
        [luks2 32 cryptsetup {|f| "x" | ^cryptsetup luksFormat --batch-mode --type luks2 --label l --subsystem s --pbkdf pbkdf2 --pbkdf-force-iterations 1000 $f - }]
        [verity-hash 0 veritysetup {|f| ^veritysetup format $"($directory)/ext4" $f }]
        [gpt 64 sfdisk {|f| partition $f $gpt }]
        [gpt-4096 64 sfdisk {|f| partition $f $gpt 4096 }]
        [gpt-damaged 64 sfdisk {|f|
            partition $f $gpt
            ^dd if=/dev/zero $"of=($f)" bs=512 seek=1 count=1 conv=notrunc status=none
        }]
        [dos 64 sfdisk {|f| partition $f $dos }]
        [dos-nested 64 sfdisk {|f| partition $f $nested }]
        [sun 64 sfdisk {|f| partition $f "label: sun\nsize=8M\n" }]
        [sgi 64 sfdisk {|f| partition $f "label: sgi\nsize=8M\n" }]
        [mac 64 parted {|f| ^parted --script $f mklabel mac mkpart name hfs 1MiB 9MiB }]
        [atari 64 parted {|f| ^parted --script $f mklabel atari mkpart primary 1MiB 9MiB }]
        [bsd 64 parted {|f| ^parted --script $f mklabel bsd mkpart 1MiB 9MiB }]
        [nothing 16 "true" {|f| }]
        # The superblock of a squashfs is where others have a boot loader.
        [ext4-and-squashfs 16 mksquashfs {|f|
            ^mkfs.ext4 -q $f
            ^mksquashfs $content $"($f).tmp" -quiet
            ^dd $"if=($f).tmp" $"of=($f)" bs=512 count=1 conv=notrunc status=none
            rm $"($f).tmp"
        }]
        [vfat-in-gpt 64 sfdisk {|f|
            partition $f $gpt
            ^mkfs.vfat --offset 2048 $f 8192
        }]
    ]

    let made = ($images | each {|image|
        let file = $"($directory)/($image.name)"
        if $image.program != "true" and (which $image.program | is-empty) {
            print $"($image.name): there is no ($image.program)"
            return null
        }
        if $image.size > 0 { ^truncate --size $"($image.size)M" $file }
        try { do $image.make $file | ignore; $image.name } catch {|e|
            print $"($image.name): ($e.msg)"
            rm --force $file
            null
        }
    } | compact)
    rm --recursive --force $content $"($directory)/.hcwd"
    print $"($made | length) images made"

    if $source != null {
        for file in (glob $"($source)/tests/ts/blkid/images-{fs,pt}/*.xz") {
            ^xz --decompress --stdout $file | ^cp --sparse=always /dev/stdin $"($directory)/util-linux-($file | path parse | get stem)"
        }
    }
}
