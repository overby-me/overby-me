# The kernel the image boots. As on the distributions upstream tests on, it can
# mount the root file system without an initrd ("linux-noinitrd"), knows the time
# from the start, has 6rd support, and creates loop devices on demand only.
# Drivers for hardware that QEMU does not have are left out to keep the build and
# the image small.
{pkgs}: let
  inherit (pkgs) lib;
  force = value: names: lib.genAttrs names (_: lib.mkForce value);
in
  pkgs.linuxPackagesFor (pkgs.linux_latest.override {
    # nixpkgs' own options depend on some of the subsystems turned off here.
    ignoreConfigErrors = true;
    structuredExtraConfig =
      force lib.kernel.yes [
        "BLK_DEV_SD"
        "DMI_SYSFS"
        "EROFS_FS"
        "EXT4_FS"
        "IPV6_SIT_6RD"
        "RTC_DRV_CMOS"
        "SCSI"
        "SCSI_VIRTIO"
        "VIRTIO_BLK"
        "VIRTIO_CONSOLE"
        "VIRTIO_PCI"
      ]
      // {BLK_DEV_LOOP_MIN_COUNT = lib.mkForce (lib.kernel.freeform "0");}
      // force lib.kernel.no ([
          "AFS_FS"
          "AGP"
          "ATM"
          "BT"
          "CHROME_PLATFORMS"
          "COMEDI"
          "DRM"
          "DRM_ACCEL"
          "EDAC"
          "FIREWIRE"
          "FPGA"
          "FUSION"
          "GAMEPORT"
          "GFS2_FS"
          "GREYBUS"
          "HYPERV"
          "IEEE802154"
          "IIO"
          "INFINIBAND"
          "INPUT_JOYSTICK"
          "INPUT_TABLET"
          "INPUT_TOUCHSCREEN"
          "MEDIA_SUPPORT"
          "MTD"
          "NFC"
          "NTB"
          "OCFS2_FS"
          "PARPORT"
          "PCCARD"
          "PHONET"
          "RAPIDIO"
          "SOUND"
          "SOUNDWIRE"
          "STAGING"
          "SURFACE_PLATFORMS"
          "USB4"
          "USB_GADGET"
          "USB_SERIAL"
          "VDPA"
          "XEN"
        ]
        # mac80211_hwsim, the simulated radio, needs the rest of WLAN.
        ++ map (vendor: "WLAN_VENDOR_${vendor}") [
          "ADMTEK"
          "ATH"
          "ATMEL"
          "BROADCOM"
          "INTEL"
          "INTERSIL"
          "MARVELL"
          "MEDIATEK"
          "MICROCHIP"
          "MORSEMICRO"
          "NXP"
          "PURELIFI"
          "QUANTENNA"
          "RALINK"
          "REALTEK"
          "RSI"
          "SILABS"
          "ST"
          "TI"
          "ZYDAS"
        ]
        ++ map (vendor: "NET_VENDOR_${vendor}") [
          "BROADCOM"
          "CAVIUM"
          "CHELSIO"
          "EMULEX"
          "HUAWEI"
          "INTEL"
          "MARVELL"
          "MELLANOX"
          "MICROSOFT"
          "NETRONOME"
          "QLOGIC"
          "REALTEK"
          "SOLARFLARE"
          "STMICRO"
          "WANGXUN"
        ]);
  })
