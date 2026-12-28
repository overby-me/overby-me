#!/usr/bin/env nu
# images.nu DIRECTORY: one image for each file system and partition table that crates/sd-dissect/src/blkid_util.rs knows, and what blkid(8)
# says about them in expected.tsv, for its test `same_results_as_blkid`.

def partition [image: path, table: string, sector_size: int = 512] {
    $table | ^sfdisk --quiet --sector-size $sector_size $image
}

def main [directory: path] {
    mkdir $directory $"($directory)/content"
    "hello" | save $"($directory)/content/file"
    let gpt = "label: gpt\nsize=8M, type=C12A7328-F81F-11D2-BA4B-00A0C93EC93B\nsize=8M, type=0FC63DAF-8483-4772-8E79-3D69D8477DE4, name=data\n"
    let dos = "label: dos\nsize=8M, type=83, bootable\nsize=16M, type=5\nsize=4M, type=82\nsize=4M, type=83\n"

    # Name, size in MiB, and what fills it.
    let images = [
        [name size make];
        [ext2 16 {|f| ^mkfs.ext2 -q $f }]
        [ext3 16 {|f| ^mkfs.ext3 -q $f }]
        [ext4 16 {|f| ^mkfs.ext4 -q $f }]
        [ext4-no-journal 16 {|f| ^mkfs.ext4 -q -O ^has_journal $f }]
        [ext4-1k 16 {|f| ^mkfs.ext4 -q -b 1024 $f }]
        [btrfs 128 {|f| ^mkfs.btrfs -q $f }]
        [btrfs-sha256 128 {|f| ^mkfs.btrfs -q --csum sha256 $f }]
        [btrfs-xxhash 128 {|f| ^mkfs.btrfs -q --csum xxhash $f }]
        [xfs 320 {|f| ^mkfs.xfs -q $f }]
        [f2fs 128 {|f| ^mkfs.f2fs -q $f }]
        [exfat 16 {|f| ^mkfs.exfat -q $f }]
        [vfat-12 4 {|f| ^mkfs.vfat -F 12 $f }]
        [vfat-16 32 {|f| ^mkfs.vfat -F 16 $f }]
        [vfat-32 64 {|f| ^mkfs.vfat -F 32 $f }]
        [erofs 0 {|f| ^mkfs.erofs --quiet $f $"($directory)/content" }]
        [squashfs 0 {|f| ^mksquashfs $"($directory)/content" $f -quiet -noappend }]
        [iso9660 0 {|f| ^xorriso -as mkisofs -quiet -o $f $"($directory)/content" }]
        [swap 16 {|f| ^mkswap --quiet $f }]
        [swap-64k 16 {|f| ^mkswap --quiet --pagesize 65536 $f }]
        [luks1 16 {|f| "x" | ^cryptsetup luksFormat --batch-mode --type luks1 --pbkdf-force-iterations 1000 $f - }]
        [luks2 32 {|f| "x" | ^cryptsetup luksFormat --batch-mode --type luks2 --pbkdf pbkdf2 --pbkdf-force-iterations 1000 $f - }]
        [gpt 64 {|f| partition $f $gpt }]
        [gpt-4096 64 {|f| partition $f $gpt 4096 }]
        [dos 64 {|f| partition $f $dos }]
        [nothing 16 {|f| }]
        # The superblock of a squashfs is where others have a boot loader.
        [ext4-and-squashfs 16 {|f|
            ^mkfs.ext4 -q $f
            ^mksquashfs $"($directory)/content" $"($f).tmp" -quiet
            ^dd $"if=($f).tmp" $"of=($f)" bs=512 count=1 conv=notrunc status=none
            rm $"($f).tmp"
        }]
    ]

    $images | each {|image|
        let file = $"($directory)/($image.name)"
        if $image.size > 0 { ^truncate --size $"($image.size)M" $file }
        do $image.make $file | ignore
    }
    # The hashes are what blkid knows, not the data.
    ^veritysetup format $"($directory)/ext4" $"($directory)/verity-hash" | ignore

    mut expected = []
    for image in ((ls $directory | where type == file | get name) | sort) {
        # blkid asks the kernel for the size of the sectors.
        let device = if ($image | str contains "4096") {
            ^losetup --find --show --read-only --sector-size 4096 $image | str trim
        } else { $image }
        let blkid = (
            with-env {LIBBLKID_DEBUG: lowprobe} {
                ^blkid -p -s TYPE -s USAGE -s UUID -s PTTYPE -s PTUUID -o export $device | complete
            }
        )
        if $device != $image { ^losetup --detach $device }
        # 2 is "nothing found", but blkid 2.42 also says that instead of 8, "ambiguous". The library knows better.
        let ambiguous = ($blkid.stderr | str contains "ambivalent result")
        if $blkid.exit_code not-in [0 2 8] {
            error make --unspanned {msg: $"blkid ($image): ($blkid.exit_code)"}
        }
        let values = ($blkid.stdout | lines | where $it !~ "^DEVNAME=" | str join " ")
        $expected ++= [$"($image | path basename)\t(if $ambiguous { "ambiguous" } else { "ok" })\t($values)\n"]
    }
    $expected | str join | save $"($directory)/expected.tsv"
}
