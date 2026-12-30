# Upstream's own test image: Fedora, built by mkosi from upstream's mkosi/ directory, which is not changed. For the tests that want
# a distribution, where ../image.nix is none: TEST-06-SELINUX wants its policy, TEST-88-UPGRADE its packages.
#
# mkosi wants to be root, and to download packages. So it runs in a VM, with a mirror of what ./packages.json pins.
{
  pkgs,
  # Upstream systemd, from ../systemd.nix, for its sources and its version.
  pristine,
  # Of ../image.nix: keys and the like, and the firmware that has them enrolled.
  fixtures,
  firmwareVariables,
}: let
  inherit (pkgs) lib vmTools;
  pins = lib.importJSON ./packages.json;

  # The day of upstream's release. It becomes part of the version of the packages.
  epoch = "1793885120";

  # Signed by Fedora, which mkosi checks.
  mirror =
    pkgs.runCommand "fedora-${pins.release}-mirror" {
      nativeBuildInputs = [pkgs.createrepo_c];
      __structuredAttrs = true;
      packages =
        lib.mapAttrsToList (path: sha256:
          pkgs.fetchurl {
            inherit sha256;
            url = "mirror://fedora/${path}";
          })
        pins.packages
        ++ lib.mapAttrsToList (url: sha256: pkgs.fetchurl {inherit url sha256;}) pins.systemd;
    } ''
      mkdir $out
      # Not links: mkosi only sees this directory.
      for p in "''${packages[@]}"; do cp --reflink=auto $p $out/$(basename $p | cut -d - -f 2-); done
      createrepo_c --quiet --workers $NIX_BUILD_CORES $out
    '';

  # The commit that upstream's mkosi.conf asks for. It makes sure of that with git.
  mkosi = pkgs.fetchgit {
    url = "https://github.com/systemd/mkosi.git";
    rev = "71d7b67e01dc47ab5c51f24866c3e2195b9701d2";
    leaveDotGit = true;
    hash = "sha256-kPHNClt+9YCxODhZ/kVQf40VvN/nHG1Qc5ORJFUxHhk=";
  };

  # Fedora's systemd.spec, in the revision that upstream's tools/packaging.json names.
  spec = pkgs.fetchgit {
    url = "https://src.fedoraproject.org/rpms/systemd.git";
    rev = "57cbcf979ce2dd872a871c59e87d2c65dfa996e6";
    hash = "sha256-nIdItDN//j9IqkmUojyd64dzK/XygBP8PZPyVfwMCgM=";
  };

  # A Fedora with the programs that mkosi calls, the root file system of the VMs below.
  tools = vmTools.runInLinuxVM (pkgs.stdenv.mkDerivation {
    name = "fedora-${pins.release}-mkosi-tools";
    nativeBuildInputs = with pkgs; [dnf5 e2fsprogs util-linux];
    memSize = 2048;
    preVM = vmTools.createEmptyImage {
      size = 100 * 1024;
      fullName = "Fedora ${pins.release} with mkosi's tools";
    };
    buildCommand = ''
      mkfs.ext4 -q /dev/vda
      mkdir -p /mnt /etc/dnf/vars /etc/yum.repos.d
      mount /dev/vda /mnt
      mkdir -p /mnt/{dev,proc,sys}
      for dir in dev proc sys; do mount --rbind /$dir /mnt/$dir; done
      printf '[mirror]\nname=mirror\nbaseurl=file://${mirror}\n' >/etc/yum.repos.d/mirror.repo
      # For the scriptlets, which run in there.
      export PATH=$PATH:/usr/bin
      dnf5 --use-host-config --installroot=/mnt --releasever=${pins.release} --setopt=install_weak_deps=0 --setopt=keepcache=0 \
        --no-gpgchecks --assumeyes install ${toString pins.tools}
      umount --recursive /mnt/{dev,proc,sys}
      umount /mnt
    '';
  });

  # Runs mkosi in upstream's source tree, as somebody would who has checked it out.
  runMkosi = {
    name,
    outputs ? ["out"],
    before ? "",
    arguments,
    after,
  }:
    vmTools.runInLinuxImage (pkgs.stdenv.mkDerivation {
      inherit name outputs;
      diskImage = tools;
      memSize = 5120;
      enableParallelBuilding = true;
      buildCommand = ''
        export HOME=/root SOURCE_DATE_EPOCH=${epoch} NO_SYNC=1
        cp -r ${pristine.src} /systemd
        cp -r ${mkosi} /mkosi
        chmod -R u+w /systemd /mkosi
        install -m 0600 ${fixtures}/share/mkosi.{key,crt} /systemd/mkosi/
        [ $(jq -r .fedora.commit /systemd/tools/packaging.json) = ${spec.rev} ]
        mkdir -p /systemd/pkg
        cp -r ${spec} /systemd/pkg/fedora
        ${before}
        # It wants to know the name of a terminal, which the console of the VM has not.
        set -o pipefail
        /mkosi/bin/mkosi --directory=/systemd --distribution=fedora --release=${pins.release} --tools-tree= \
          --local-mirror=file://${mirror} --repository-key-fetch=no --incremental=no \
          ${arguments} build 2>&1 | cat
        ${after}
      '';
    });

  # Fedora's packages of upstream's sources, made as upstream does it for its tests.
  packages = runMkosi {
    name = "fedora-${pins.release}-systemd-packages";
    # What upstream's build installs, before systemd.spec has done anything about it, and config.h.
    outputs = ["out" "installed"];
    before = ''
      # One more script for the image that upstream builds in. It runs after upstream's.
      dir=/systemd/mkosi/mkosi.images/build/mkosi.conf.d/installed
      mkdir $dir
      printf '[Match]\nDistribution=fedora\n' >$dir/mkosi.conf
      printf '#!/bin/sh\nset -e\nDESTDIR=$BUILDDIR/installed meson install -C $BUILDDIR --no-rebuild --quiet\n' >$dir/mkosi.build.chroot
      chmod +x $dir/mkosi.build.chroot
    '';
    arguments = "--format=none";
    after = ''
      cd /systemd/build/mkosi.builddir/*/
      mkdir $out
      cp *.rpm $out/
      cp -r --no-preserve=ownership installed $installed
      cp config.h $installed/
    '';
  };

  # The same installation with our programs in it. `options` is what systemd.spec has as options of meson, as far as programs have it
  # compiled in: compare with config.h of `packages.installed`.
  ours = pkgs.callPackage ../../package {
    upstream =
      packages.installed
      // {
        inherit (pristine) version;
        outputs = ["out"];
        out = packages.installed;
      };
    prefixInOutput = "/usr";
    interpreter = "/lib64/ld-linux-x86-64.so.2";
    kept = ./upstream.nuon;
    timeEpoch = 1744207869;
    # What meson finds out about the distribution, in the section .sbat of upstream's EFI programs.
    bootOptions = {
      SBAT_DISTRO = "fedora";
      SBAT_DISTRO_SUMMARY = "Fedora Linux";
      SBAT_DISTRO_URL = "https://bugzilla.redhat.com/";
    };
    options = {
      COMPAT_MUTABLE_UID_BOUNDARIES = "true";
      DEFAULT_DNSSEC = "no";
      DEFAULT_KILL_USER_PROCESSES = "false";
      DEFAULT_LLMNR = "resolve";
      DEFAULT_MDNS = "no";
      DEFAULT_TIMEOUT_SEC = "45";
      DEFAULT_USER_TIMEOUT_SEC = "45";
      DNS_SERVERS = "";
      FIRST_BOOT_FULL_PRESET = "true";
      KEXEC_PATH = "/usr/sbin/kexec";
      NOLOGIN_PATH = "/usr/sbin/nologin";
      NTP_SERVERS = "0.fedora.pool.ntp.org 1.fedora.pool.ntp.org 2.fedora.pool.ntp.org 3.fedora.pool.ntp.org";
      PAM_MODULE_DIR = "/usr/lib64/security";
      QUOTACHECK_PATH = "/usr/sbin/quotacheck";
      SELINUX = "true";
      SPLIT_BIN = "true";
      STATUS_UNIT_FORMAT_DEFAULT = "combined";
      SULOGIN_PATH = "/usr/sbin/sulogin";
      SWAPOFF_PATH = "/usr/sbin/swapoff";
      SWAPON_PATH = "/usr/sbin/swapon";
    };
  };

  # Packages of that, again by upstream's script and Fedora's systemd.spec. Only what they take is not what meson has built.
  ourPackages = runMkosi {
    name = "fedora-${pins.release}-oxidized-systemd-packages";
    before = ''
      mkdir /systemd/ours
      cp -r ${ours}/{etc,usr,var} /systemd/ours/
      # The Nix store has only kept what is executable.
      chmod -R u+w /systemd/ours
      chmod 0700 /systemd/ours/etc/credstore{,.encrypted}
      script=/systemd/mkosi/mkosi.images/build/mkosi.conf.d/centos-fedora/mkosi.build.chroot
      # systemd.spec includes the scriptlets, so meson still makes them.
      sed -i -E \
        -e 's|^( *--define "meson_build ).*|\1%{__meson} compile -C %{_vpath_builddir} triggers.systemd.sh" \\|' \
        -e 's|^( *--define "meson_install ).*|\1cp -r --preserve=mode,links ours/. %{buildroot}/" \\|' $script
      [ $(grep -c 'triggers.systemd.sh\|ours/' $script) = 2 ]
      # Upstream's ukify is a script, which can be used anywhere. Ours is a program.
      sed -i '/^%package ukify/,/^%description ukify/{/^BuildArch: *noarch/d}' /systemd/pkg/fedora/systemd.spec
      [ $(grep -c '^BuildArch: *noarch' /systemd/pkg/fedora/systemd.spec) = $(($(grep -c '^BuildArch: *noarch' ${spec}/systemd.spec) - 1)) ]
    '';
    arguments = "--format=none";
    after = ''
      mkdir $out
      cp /systemd/build/mkosi.builddir/*/*.rpm $out/
      # The same files with the same modes in the same packages, except for our library.
      files() {
        for package in $1/*.rpm; do
          rpm -qp --qf '[%{=NAME} %{FILEMODES:octal} %{FILEUSERNAME}:%{FILEGROUPNAME} %{FILEFLAGS:fflags} %{FILENAMES} %{FILELINKTOS}\n]' $package
        done | sort
      }
      differences=$(diff <(files ${packages}) <(files $out) | grep '^[<>]' || true)
      if [[ ! $differences =~ ^'> systemd-shared '[^$'\n']*/libsystemd-shared-262.so' '$ ]]; then
        echo "Our packages differ from upstream's in more than our library:"
        echo "$differences"
        exit 1
      fi
    '';
  };

  # The system with these packages of systemd, its initrd and what mkosi builds alongside.
  image = systemd:
    runMkosi {
      name = "fedora-${pins.release}-test-image";
      # The seed is for the UUIDs of partitions and file systems.
      arguments = "--environment=NO_BUILD=1 --package-directory=${systemd} --seed=8c5a9f0e-1d0c-4c0e-9f43-6b6f2b1f6a06";
      after = ''
        mkdir $out
        cp /systemd/build/mkosi.output/{image.efi,image.vmlinuz,image.initrd,keydev.raw} $out/
        # In capital letters, which nobody recognizes on the kernel command line.
        sfdisk --part-uuid /systemd/build/mkosi.output/image.raw 3 | tr A-Z a-z >$out/root
        ${pkgs.qemu-utils}/bin/qemu-img convert -f raw -O qcow2 /systemd/build/mkosi.output/image.raw $out/image.qcow2
      '';
    };

  # What ../run.nix wants to know about an image.
  runnable = image: let
    # The unified kernel image that mkosi has made of all this.
    parts = pkgs.runCommand "fedora-test-fixtures" {nativeBuildInputs = [pkgs.binutils-unwrapped];} ''
      mkdir $out
      cp ${fixtures}/cmdline ${image}/keydev.raw $out/
      objcopy -O binary --only-section=.osrel ${image}/image.efi $out/os-release
      objcopy -O binary --only-section=.uname ${image}/image.efi $out/uname
    '';
    kernel = "${image}/image.vmlinuz";
  in {
    outPath = "${image}/image.qcow2";
    initrd = "${image}/image.initrd";
    root = "$(<${image}/root)";
    needsInitrd = true;
    fixtures = parts;
    # mkosi has signed with the same key as ../esp.nix.
    inherit kernel firmwareVariables;
    inherit
      (import ../uki.nix {
        inherit pkgs pristine fixtures;
        linux = kernel;
        osRelease = "${parts}/os-release";
        uname = "$(<${parts}/uname)";
      })
      buildUki
      ;
  };
in {
  inherit mirror tools mkosi spec packages ours ourPackages image runnable;
}
