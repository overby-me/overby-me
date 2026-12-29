# Disks of all kinds that QEMU has, with the names that they get: ATA, SCSI with several units, SAS, NVMe with several namespaces, USB
# and memory cards. An optical drive whose disc is taken out, raw flash, a volume of BitLocker, and what systemd-pcrlock and the
# firmware measure of a disk. With another systemd in `package` it shows that the test is right about what upstream does.
{
  pkgs,
  package,
}: let
  # A disk with two partitions, the second one a file system.
  disk =
    pkgs.runCommand "disk.img" {
      nativeBuildInputs = with pkgs; [util-linux e2fsprogs];
    } ''
      truncate -s 32M $out
      sfdisk $out <<EOF
      label: gpt
      label-id: 0fc63daf-8483-4772-8e79-3d69d8477de4
      start=2048, size=2048, uuid=11111111-8483-4772-8e79-3d69d8477de4, name="First part"
      start=4096, size=40960, uuid=22222222-8483-4772-8e79-3d69d8477de4, name="Second/part"
      EOF
      mkfs.ext4 -q -U 33333333-8483-4772-8e79-3d69d8477de4 -L "White space" -E offset=2097152 $out 20M
    '';
  disc = name:
    pkgs.runCommand "disc.iso" {nativeBuildInputs = [pkgs.libisoburn];} ''
      mkdir files
      echo ${name} >files/label.txt
      export SOURCE_DATE_EPOCH=1600000000
      xorriso -as mkisofs -quiet -V ${name} -J -r -o $out files
    '';
  # From cryptsetup's own tests, with NTFS in them.
  bitlocker = pkgs.runCommand "bitlocker" {} ''
    mkdir $out
    tar xOf ${pkgs.cryptsetup.src} --wildcards '*/tests/bitlk-images.tar.xz' >images.tar.xz
    for name in bitlk-aes-xts-128.img bitlk-aes-cbc-elephant-128.img bitlk-aes-xts-128-startup-key.img 4381F759-C4F8-4DE0-BB61-FC33A831BDA5.BEK; do
      tar xf images.tar.xz -C $out --strip-components=1 bitlk-images/$name
    done
  '';
  drive = id: file: "-drive if=none,id=${id},format=raw,snapshot=on,file=${file}";
in
  pkgs.testers.nixosTest {
    name = "oxidized-systemd-disks";

    nodes.machine = {
      config,
      lib,
      pkgs,
      ...
    }: let
      # What the firmware boots: a unified kernel image in an EFI system partition.
      boot =
        pkgs.runCommand "boot.img" {
          nativeBuildInputs = with pkgs; [util-linux mtools dosfstools];
        } ''
          truncate -s 200M esp $out; truncate -s 210M $out
          mkfs.vfat -F 32 esp
          mmd -i esp ::EFI ::EFI/BOOT
          mcopy -i esp ${config.system.build.uki}/*.efi ::EFI/BOOT/BOOTX64.EFI
          sfdisk $out <<EOF
          label: gpt
          label-id: 0fc63daf-8483-4772-8e79-3d69d8477de5
          start=2048, size=409600, type=uefi, uuid=55555555-8483-4772-8e79-3d69d8477de4
          EOF
          dd if=esp of=$out bs=1M seek=1 conv=notrunc
        '';
    in {
      systemd.package = lib.mkForce package;

      virtualisation = {
        useEFIBoot = true;
        directBoot.enable = false;
        tpm.enable = true;
        emptyDiskImages = [256];
        qemu.options =
          map (id: drive id disk) ["ata" "lun0" "lun3" "sas" "nvme1" "nvme2" "stick" "uas" "card"]
          ++ [
            (drive "boot" boot)
            "-device virtio-blk-pci,drive=boot,serial=boot,bootindex=0"
            (drive "windows" "${bitlocker}/bitlk-aes-xts-128.img")
            "-device virtio-blk-pci,drive=windows,serial=windows"
            "-device ide-hd,bus=ide.0,drive=ata,serial=WD-WX11A,ver=1.0,wwn=0x50014ee20a1b2c3d,'model=WDC WD10 Fake'"
            "-drive if=none,id=disc,media=cdrom,format=raw,file=${disc "HOLIDAYS"}"
            "-device ide-cd,bus=ide.3,drive=disc,serial=CD1,'model=Super Drive'"
            "-device virtio-scsi-pci,id=virt,addr=0x15"
            "-device scsi-hd,bus=virt.0,scsi-id=1,lun=0,drive=lun0,serial=LUN-A,vendor=FAKE,product=ARRAY,wwn=0x5000c50015ea71aa"
            "-device scsi-hd,bus=virt.0,scsi-id=1,lun=3,drive=lun3,serial=LUN-D,vendor=FAKE,product=ARRAY"
            "-device mptsas1068,id=sas,addr=0x16"
            "-device scsi-hd,bus=sas.0,scsi-id=2,drive=sas,serial=SAS-1,wwn=0x5000c50015ea71ab,port_wwn=0x5000c50015ea71ac,port_index=1"
            "-device nvme,id=nvme0,serial=NVME-1,addr=0x17"
            "-device nvme-ns,bus=nvme0,drive=nvme1,nsid=1,uuid=44444444-8483-4772-8e79-3d69d8477de4"
            "-device nvme-ns,bus=nvme0,drive=nvme2,nsid=2,eui64=0x1122334455667788"
            "-device qemu-xhci,id=xhci,addr=0x18"
            "-device usb-storage,bus=xhci.0,port=1,drive=stick,serial=STICK-1,removable=on"
            "-device usb-uas,id=uas,bus=xhci.0,port=2,serial=UAS-1"
            "-device scsi-hd,bus=uas.0,scsi-id=0,lun=0,drive=uas"
            "-device sdhci-pci,addr=0x19"
            "-device sd-card,drive=card"
          ];
      };
      boot.supportedFilesystems = ["btrfs" "ntfs3"];
      boot.kernelModules = ["mptsas" "uas" "sdhci-pci" "mmc_block" "loop"];
      # The disk is the one of the test driver, which a boot loader would have to be told as well.
      boot.kernelParams = ["root=fstab"];
      systemd.additionalUpstreamSystemUnits = ["systemd-pcrfs-root.service"];
      environment.systemPackages = with pkgs; [mtdutils btrfs-progs cryptsetup];

      environment.etc.crypttab.text = ''
        windows /dev/disk/by-id/virtio-windows /etc/windows.key bitlk,read-only,noauto
        vista ${bitlocker}/bitlk-aes-cbc-elephant-128.img /etc/windows.key bitlk,read-only,noauto
        startup ${bitlocker}/bitlk-aes-xts-128-startup-key.img ${bitlocker}/4381F759-C4F8-4DE0-BB61-FC33A831BDA5.BEK bitlk,read-only,noauto
      '';
      environment.etc."windows.key".text = "anaconda";
    };

    testScript = ''
      import re


      def check(text, *needles):
          for needle in needles:
              assert needle in text, f"{text}\nhas no '{needle}'"


      machine.wait_for_unit("multi-user.target")

      with subtest("The names of disks"):
          nvme = "nvme-nvme.1b36-4e564d452d31-51454d55204e564d65204374726c-0000000"
          usb = "pci-0000:00:18.0-usb"
          for names in [
              ["by-id/ata-WDC_WD10_Fake_WD-WX11A", "by-id/wwn-0x50014ee20a1b2c3d", "by-path/pci-0000:00:1f.2-ata-1", "by-path/pci-0000:00:1f.2-ata-1.0"],
              ["by-id/scsi-35000c50015ea71aa", "by-id/wwn-0x5000c50015ea71aa", "by-path/pci-0000:00:15.0-scsi-0:0:1:0"],
              ["by-id/scsi-0FAKE_ARRAY_LUN-D", "by-path/pci-0000:00:15.0-scsi-0:0:1:3"],
              ["by-id/scsi-35000c50015ea71ab", "by-id/wwn-0x5000c50015ea71ab", "by-path/pci-0000:00:16.0-sas-phy2-lun-0"],
              ["by-id/usb-QEMU_QEMU_HARDDISK_STICK-1-0:0", f"by-path/{usb}-0:1:1.0-scsi-0:0:0:0", f"by-path/{usb}v3-0:1:1.0-scsi-0:0:0:0"],
              ["by-id/usb-QEMU_QEMU_HARDDISK_UAS-1-0:0", f"by-path/{usb}-0:2:1.0-scsi-0:0:0:0", f"by-path/{usb}v3-0:2:1.0-scsi-0:0:0:0"],
              ["by-id/mmc-QEMU__0xdeadbeef"],
              ["by-id/nvme-QEMU_NVMe_Ctrl_NVME-1", "by-id/nvme-QEMU_NVMe_Ctrl_NVME-1_1", f"by-id/{nvme}1", "by-path/pci-0000:00:17.0-nvme-1"],
              ["by-id/nvme-QEMU_NVMe_Ctrl_NVME-1_2", f"by-id/{nvme}2", "by-path/pci-0000:00:17.0-nvme-2"],
          ]:
              for part in ["", "-part1", "-part2"]:
                  found = machine.succeed(f"udevadm info -q symlink /dev/disk/{names[0]}{part}").split()
                  found = sorted(link.removeprefix("disk/") for link in found if re.match(r"disk/by-(id|path)/[^/]*$", link))
                  assert found == sorted(name + part for name in names), f"{names[0]}{part}: {found}"
          for name in ["by-label/White\\x20space", "by-partlabel/Second\\x2fpart", "by-uuid/33333333-8483-4772-8e79-3d69d8477de4", "by-partuuid/22222222-8483-4772-8e79-3d69d8477de4"]:
              machine.succeed(f"test -b '/dev/disk/{name}'")

      with subtest("A disc, until it is taken out"):
          check(
              machine.succeed("udevadm info /dev/sr0"),
              "S: cdrom", "S: disk/by-label/HOLIDAYS", "S: disk/by-id/ata-Super_Drive_CD1", "ID_CDROM_DVD=1", "ID_CDROM_MEDIA_CD=1", "ID_CDROM_MEDIA_TRACK_COUNT_DATA=1",
          )
          machine.succeed("systemd-mount --automount=no /dev/sr0; grep HOLIDAYS /run/media/system/HOLIDAYS/label.txt")
          # A request, as from the button. udevd has locked the tray, and opens it.
          machine.send_monitor_command("eject disc")
          machine.wait_until_fails("mountpoint /run/media/system/HOLIDAYS")
          machine.wait_until_succeeds("udevadm info /dev/sr0 | grep SYSTEMD_READY=0")
          machine.fail("ls /dev/disk/by-label/HOLIDAYS")
          machine.send_monitor_command("change disc ${disc "WORK"}")
          machine.wait_until_succeeds("ls /dev/disk/by-label/WORK")

      with subtest("Raw flash"):
          machine.succeed("modprobe mtdram; modprobe nandsim first_id_byte=0x20 second_id_byte=0x33; udevadm settle")
          nor, nand = [machine.succeed(f"grep '{name}' /proc/mtd | cut -d: -f1").strip() for name in ["mtdram test device", "NAND simulator"]]
          machine.succeed(f"udevadm info /dev/{nor}ro | grep SUBSYSTEM=mtd")
          machine.fail(f"udevadm info /dev/{nor}ro /dev/{nand}ro | grep MTD_FTL")
          # The signature of a SmartMedia card.
          machine.succeed(f"printf '\\x01\\x03\\xd9\\x01\\xff\\x18\\x02\\xdf\\x01\\x20' >/run/cis; nandwrite -p /dev/{nand} /run/cis; udevadm trigger --action=add --settle /dev/{nand}ro")
          machine.succeed(f"udevadm info /dev/{nand}ro | grep MTD_FTL=smartmedia")

      with subtest("BitLocker"):
          machine.succeed("udevadm info /dev/disk/by-id/virtio-windows | grep ID_FS_TYPE=BitLocker")
          for name, uuid, content in [
              ("windows", "68844E71844E41B4", "674e3a976927fd62f3fc26df2c695cac75b8d364e3b45393717efa971f16db0f"),
              ("vista", "3ECCF65ACCF60BC1", "b18e4f956295bc0f327e551322261fb9c74ac0d3ce58bf3b806e98474e1619ea"),
              ("startup", "27F7B5DB3754A2A9", "bbb68369d8f7badb2c2330349d9d0cf12e68f54eece25e718d2bb13feba23f7a"),
          ]:
              machine.succeed(f"systemctl start systemd-cryptsetup@{name}")
              machine.wait_until_succeeds(f"test -e /dev/disk/by-uuid/{uuid}")
              machine.succeed(f"udevadm info /dev/mapper/{name} | grep DM_UUID=CRYPT-BITLK-{name}")
              assert machine.succeed(f"sha256sum </dev/mapper/{name}").split()[0] == content
              machine.succeed(f"systemctl stop systemd-cryptsetup@{name}")

      with subtest("btrfs behind /dev/root"):
          # The kernel gives the root file system this name if there is no initrd. udevd has told it another one already.
          machine.succeed("mkfs.btrfs -q /dev/vdb; udevadm settle; btrfs device scan --forget; cp -a /dev/vdb /dev/root; mkdir -p /mnt; mount /dev/root /mnt")
          assert "File system behind /mnt is reported by btrfs to be backed by pseudo-device /dev/root, which is not a valid userspace accessible device node." in machine.fail("${package}/lib/systemd/systemd-growfs /mnt 2>&1")
          machine.succeed("systemd-run --wait -p 'IOReadBandwidthMax=/mnt 1M' true")
          machine.succeed("journalctl -b _PID=1 | grep \"Failed to determine block device backing btrfs file system '/mnt': Structure needs cleaning\"")
          assert "Failed to determine root block device: Structure needs cleaning" in machine.fail("${package}/lib/systemd/systemd-pcrlock lock-gpt /mnt 2>&1")

      with subtest("The partition table and the root file system, as they were measured"):
          machine.succeed("systemctl start systemd-pcrfs-root; ${package}/lib/systemd/systemd-pcrlock lock-gpt /dev/disk/by-id/virtio-boot; ${package}/lib/systemd/systemd-pcrlock lock-file-system /")
          # A mark says that there is a component whose hash is that of the event log.
          events = machine.succeed("${package}/lib/systemd/systemd-pcrlock --no-pager log")
          for line in ["efi-gpt-event +✓ .* 600-gpt +GPT: disk 0fc63daf-8483-4772-8e79-3d69d8477de5", "filesystem +✓ .* 830-root-file-system +file-system:/:ext4:"]:
              assert re.search(line, events), events
    '';
  }
