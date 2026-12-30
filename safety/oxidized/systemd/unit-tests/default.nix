# All unit tests as root in a virtual machine, with everything they ask for. Plain `cargo test` leaves out those that need a TPM, change
# the kernel or compare with upstream's programs, and others skip themselves there. See ../docs/TESTING.md.
{
  pkgs,
  package,
}: let
  inherit (pkgs) lib;
  # Upstream's build for its test image, with its unit tests, and its sources.
  pristine = import ../upstream/systemd.nix {inherit pkgs;};
  upstreamSource = pristine.src;
  # For the token.
  fixtures = import ../upstream/fixtures.nix {inherit pkgs pristine;};

  # The tests have the path of their sources compiled in: this one, in the sandbox of Nix.
  source = "/build/source";

  programs = pkgs.stdenv.mkDerivation {
    pname = "oxidized-systemd-unit-tests";
    inherit (package) version src cargoDeps buildInputs;
    nativeBuildInputs = with pkgs; [
      cargo
      jq
      rustPlatform.cargoSetupHook
      rustc
    ];

    # Nobody debugs these, and with the information for it they take tens of gigabytes.
    env.CARGO_PROFILE_DEV_DEBUG = "false";
    env.SYSTEMD_OPTION_DRIVERS = package.SYSTEMD_OPTION_DRIVERS or "library";

    buildPhase = ''
      runHook preBuild
      [ "$PWD" = ${source} ]
      export CARGO_TARGET_DIR=$PWD/target
      cargo test --workspace --frozen --no-run --message-format=json -j $NIX_BUILD_CORES >messages.json
      # The line above only builds programs of crates that have a directory with tests. One of sd-tpm2 runs this one.
      cargo build -p systemd-cryptenroll --frozen --message-format=json -j $NIX_BUILD_CORES >>messages.json
      runHook postBuild
    '';

    # Everything stays where cargo has put it, since tests look for programs there.
    installPhase = ''
      runHook preInstall
      jq -r 'select(.reason == "compiler-artifact" and .executable != null)
        | [if .profile.test then "test" else "program" end, .manifest_path, .target.name, .executable] | @tsv' messages.json >all.tsv
      mkdir $out
      grep ^test all.tsv | cut -f2- >$out/tests.tsv
      # Modules are no programs, but tests load them.
      jq -r 'select(.reason == "compiler-artifact" and (.target.kind | index("example"))) | .filenames[] | select(endswith(".so"))' messages.json >modules.txt
      cut -f4 all.tsv | cat - modules.txt | while read -r file; do
        install -D "$file" "$out/target/''${file#$CARGO_TARGET_DIR/}"
      done
      runHook postInstall
    '';
    stripAllList = ["target"];
  };

  # Upstream's boot loader as a library, for crates/boot. meson writes the header for the firmware, so here is one for this.
  bootLoader = pkgs.runCommandCC "systemd-boot-for-linux" {} ''
    cat >efi-config.h <<EOF
    #define COLOR_EDIT EFI_TEXT_ATTR(EFI_BLACK, EFI_LIGHTGRAY)
    #define COLOR_ENTRY EFI_TEXT_ATTR(EFI_LIGHTGRAY, EFI_BLACK)
    #define COLOR_HIGHLIGHT EFI_TEXT_ATTR(EFI_BLACK, EFI_LIGHTGRAY)
    #define COLOR_NORMAL EFI_TEXT_ATTR(EFI_LIGHTGRAY, EFI_BLACK)
    #define ENABLE_TPM 1
    #define GIT_VERSION "${pristine.version}"
    #define RELATIVE_SOURCE_PATH ".."
    EOF
    touch version.h
    boot=${upstreamSource}/src/boot
    fundamental=${upstreamSource}/src/fundamental
    mkdir -p $out/lib
    # boot-loader.c includes three files itself. The stubs, the sanitizer and the tests are left out.
    ls $boot/*.c \
      | grep -v -E '/(boot|util|smbios|linux|linux_x86|stub|addon|splash|boot-secret|ubsan|test-.*|fuzz-.*)\.c$' \
      | xargs $CC -shared -fPIC -o $out/lib/boot-loader.so ${./boot-loader.c} $fundamental/*.c \
        -I. -I$boot -I$fundamental -std=gnu17 -O1 -w -DSD_BOOT=1 -include efi-config.h '-DEFI_MACHINE_TYPE_NAME="x64"' \
        -ffreestanding -fshort-wchar -fwide-exec-charset=UCS2 -fno-strict-aliasing -fno-stack-protector \
        -fvisibility=hidden -Wl,-Bsymbolic,--no-undefined
  '';

  # That of the Fedora image, with one more copy whose labels are compiled.
  selinuxPolicy = let
    inherit (lib.importJSON ../upstream/fedora/packages.json) packages;
    path = lib.findFirst (lib.hasInfix "/selinux-policy-targeted-") null (lib.attrNames packages);
  in
    pkgs.runCommand "selinux-policy" {nativeBuildInputs = with pkgs; [libarchive (lib.getBin libselinux)];} ''
      mkdir $out
      bsdtar -xf ${pkgs.fetchurl {
        url = "mirror://fedora/${path}";
        sha256 = packages.${path};
      }} -C $out --strip-components=3 ./etc/selinux/targeted
      cp -r $out/targeted $out/compiled
      for f in file_contexts file_contexts.homedirs; do sefcontext_compile $out/compiled/contexts/files/$f; done
    '';

  # Disks as BitLocker and TrueCrypt make them, and with LUKS, some of them damaged, from cryptsetup's tests, for sd-crypt and sd-luks.
  cryptsetupImages = pkgs.runCommand "cryptsetup-images" {} ''
    mkdir -p $out/luks-images
    tar -xf ${pkgs.cryptsetup.src} --wildcards '*/tests/*.xz'
    cd */tests
    for i in bitlk tcrypt; do tar -xf $i-images.tar.xz -C $out; done
    # These are of other types, or file systems.
    rm {bitlk,fvault2,tcrypt}-images.tar.xz *_fs_* xfs_*
    for i in *.tar.xz; do tar -xf $i -C $out/luks-images; rm $i; done
    for i in *.xz; do xz -dc $i >$out/luks-images/''${i%.xz}; done
  '';

  # What token plugins in C do, for sd-luks
  tokenPlugins = pkgs.runCommandCC "cryptsetup-token-plugins" {} ''
    mkdir $out
    for name in mock mocka; do
      $CC -shared -fPIC -Wl,--version-script=${../crates/sd-cryptsetup/cryptsetup-token.sym} \
        -o $out/libcryptsetup-token-$name.so ${../crates/sd-luks/tests/compare/token-plugin.c}
    done
  '';

  # The known answers in the sources of libxcrypt, for sd-crypt-hash.
  libxcryptTests = pkgs.runCommand "libxcrypt-tests" {} ''
    mkdir $out
    tar -xf ${pkgs.libxcrypt-legacy.src} -C $out --strip-components=2 --wildcards '*/test/ka-table.inc'
  '';

  # Programs that crashed in many ways, for sd-shared.
  coreDumps =
    pkgs.runCommandCC "core-dumps" {
      nativeBuildInputs = with pkgs; [clang gdb go nushell rustc xz];
      hardeningDisable = ["all"];
    } ''
      export HOME=$PWD
      nu --no-config-file ${../crates/sd-elf/tests}/make-core-dumps.nu $out
    '';

  # The test of Unicode, which nixpkgs only has in there.
  idnaTest = pkgs.runCommand "IdnaTestV2.txt" {} ''
    tar -xOf ${pkgs.icu.src} --wildcards '*/IdnaTestV2.txt' >$out
  '';

  # Broken file systems, from the tests of the programs that check them.
  damagedImages = with pkgs; [
    (srcOnly e2fsprogs)
    (srcOnly btrfs-progs)
    (srcOnly exfatprogs)
    "${testsOfLibraries.util-linux}/src/tests/ts/fuzzers/test_blkid_fuzz_files"
  ];

  testsOfLibraries = import ./tests-of-libraries.nix {inherit pkgs;};

  # These are the outputs for compiling.
  libraries = lib.concatMapStringsSep ":" (p: "${p.lib or p.out or p}/lib") package.buildInputs;
in
  pkgs.testers.runNixOSTest {
    name = "oxidized-systemd-unit-tests";
    # An hour is not enough if the computer has other work.
    globalTimeout = 7500;

    nodes.machine = {
      systemd.package = package;
      # Tests of BPF programs need the hooks of the kernel.
      security.lsm = lib.mkForce ["landlock" "yama" "bpf"];
      boot.kernelPackages = pkgs.linuxPackages_latest;
      boot.supportedFilesystems = ["btrfs"];
      # The NFC reader of sd-fido2's tests.
      boot.kernelModules = ["virtual_ncidev"];
      # A test of sd-dissect gives the kernel a key.
      boot.kernelParams = ["dm_verity.keyring_unsealed=1"];
      # One of curl's tests wants that name.
      networking.hosts."::1" = ["ip6-localhost"];
      # The virtual smart card reader of sd-fido2's tests.
      services.pcscd = {
        enable = true;
        # It is no USB device, for which `plugins` would do. This is what the package has in etc/reader.conf.d/vpcd: to read it here, the evaluation
        # would have to build it.
        readerConfigs = [
          ''
            FRIENDLYNAME "Virtual PCD"
            DEVICENAME   /dev/null:0x8C7B
            LIBPATH      ${pkgs.vsmartcard-vpcd}/var/lib/pcsc/drivers/serial/libifdvpcd.so
            CHANNELID    0x8C7B
          ''
        ];
      };
      services.resolved.enable = true;
      services.homed.enable = true;
      services.userdbd.enable = true;
      systemd.additionalUpstreamSystemUnits = [
        "systemd-mountfsd.service"
        "systemd-mountfsd.socket"
        "systemd-nsresourced.service"
        "systemd-nsresourced.socket"
      ];
      systemd.sockets.systemd-mountfsd.wantedBy = ["sockets.target"];
      systemd.sockets.systemd-nsresourced.wantedBy = ["sockets.target"];
      users.users.alice = {
        isNormalUser = true;
        linger = true;
      };
      systemd.tmpfiles.rules = [
        "d /run/user/0 0700 root root"
        # For a test of kernel-install
        "d /lib/modules"
        # Where the kernel's tests of BPF mount a cgroup2.
        "d /mnt 0755 root root"
        # Where the tests look, since they are built without the options of NixOS.
        "L /usr/share/zoneinfo - - - - ${pkgs.tzdata}/share/zoneinfo"
        # For scripts in upstream's test of kernel-install
        "L /bin/bash - - - - ${pkgs.bash}/bin/bash"
        # For ukify, ours and upstream's
        "L /usr/lib/systemd/boot/efi - - - - ${pristine}/usr/lib/systemd/boot/efi"
        "L /usr/lib/systemd/systemd-keyutil - - - - ${pristine}/usr/lib/systemd/systemd-keyutil"
        "L /usr/lib/systemd/systemd-measure - - - - ${pristine}/usr/lib/systemd/systemd-measure"
        "L /usr/lib/systemd/systemd-sbsign - - - - ${pristine}/usr/lib/systemd/systemd-sbsign"
        "L /boot/vmlinuz-test - - - - ${pkgs.linuxPackages_latest.kernel}/bzImage"
      ];

      virtualisation = {
        cores = 4;
        memorySize = 4096;
        diskSize = 4096;
        emptyDiskImages = [8192];
        fileSystems."/var/tmp" = {
          device = "/dev/vdb";
          fsType = "btrfs";
          autoFormat = true;
        };
      };

      environment.systemPackages = with pkgs; [
        (python3.withPackages (ps: with ps; [cryptography lz4 pefile pillow pytest]))
        # Upstream's tests of ukify only look for it in $PATH.
        (runCommand "systemd-measure" {} "mkdir -p $out/bin; ln -s ${pristine}/usr/lib/systemd/systemd-measure $out/bin/")
        acl
        apfsprogs
        bcache-tools
        bcachefs-tools
        binutils
        btrfs-progs
        cramfsprogs
        cryptsetup
        dbus
        dosfstools
        e2fsprogs
        erofs-utils
        exfatprogs
        f2fs-tools
        genromfs
        gfs2-utils
        hfsprogs
        hfsutils
        iproute2
        jfsutils
        jq
        keyutils
        lvm2
        lz4
        mdadm
        mtdutils
        nilfs-utils
        nghttp2
        nss.tools
        ntfs3g
        nushell
        openssl
        parted
        perl
        pesign
        sbsigntool
        squashfsTools
        stunnel
        swtpm
        udftools
        util-linux
        xfsprogs
        xorriso
        xz
      ];

      environment.variables = {
        UNIT_TEST_PROGRAMS = "${programs}";
        UNIT_TEST_SOURCE = "${package.src}";
        UNIT_TEST_LIBRARIES = libraries;

        BOOT_LOADER = "${bootLoader}/lib/boot-loader.so";
        EFI_ADDON = "${pristine}/usr/lib/systemd/boot/efi/addonx64.efi.stub";
        CAVP_CCM = "${pkgs.python3Packages.cryptography.vectors}/${pkgs.python3.sitePackages}/cryptography_vectors/ciphers/AES/CCM";
        CAVP_XTS = "${pkgs.python3Packages.cryptography.vectors}/${pkgs.python3.sitePackages}/cryptography_vectors/ciphers/AES/XTS";
        CRYPTSETUP_IMAGES = cryptsetupImages;
        SYSTEMD_CRYPTSETUP_TEST_VM = "1";
        CRYPTSETUP_TOKEN_PLUGINS = tokenPlugins;
        COMPRESSION_LIBRARIES = lib.makeLibraryPath (with pkgs; [bzip2 lz4 xz zlib zstd]);
        COMPRESSION_TESTS = pkgs.linkFarm "compression-tests" (
          lib.genAttrs ["bzip2" "lz4" "xz" "zlib" "zstd"] (name: pkgs.srcOnly pkgs.${name})
        );
        FUZZ_CORPUS = "${upstreamSource}/test/fuzz";
        KERNEL_INSTALL_PLUGINS_REFERENCE = "${pristine}/usr/lib/kernel/install.d";
        KERNEL_INSTALL_TEST = "${upstreamSource}/src/kernel-install/test-kernel-install.sh";
        # For comparisons with upstream's programs, libraries and BPF programs
        PRISTINE = pristine;
        LIBSYSTEMD_SHARED = "${pristine}/usr/lib/systemd/libsystemd-shared-262.so";
        LIBBPF = "${lib.getLib pkgs.libbpf}/lib/libbpf.so.1";
        LIBACL_TESTS = testsOfLibraries.acl;
        NSS_WRAPPER = "${pkgs.nss_wrapper}/lib/libnss_wrapper.so";
        LIBAPPARMOR = "${lib.getLib pkgs.libapparmor}/lib/libapparmor.so.1";
        LIBBLKID = "${lib.getLib pkgs.util-linux}/lib/libblkid.so.1";
        BORINGSSL_TESTS = testsOfLibraries.boringssl;
        CURL_TESTS = testsOfLibraries.curl;
        LIBCURL = "${lib.getLib pkgs.curl}/lib/libcurl.so.4";
        LIBFDISK = "${lib.getLib pkgs.util-linux}/lib/libfdisk.so.1";
        LIBARCHIVE = "${lib.getLib pkgs.libarchive}/lib/libarchive.so.13";
        LIBARCHIVE_TESTS = "${pkgs.libarchive.src}/libarchive/test";
        LIBARCHIVE_WRITER_TESTS = import ./libarchive.nix {inherit pkgs;};
        ARCHIVE_READERS = lib.makeBinPath (with pkgs; [_7zz libarchive xorriso]);
        LIBCRYPT = "${pkgs.libxcrypt-legacy}/lib/libcrypt.so.1";
        LIBXCRYPT_TESTS = libxcryptTests;
        LIBARCHIVE_PROGRAMS = testsOfLibraries.libarchive;
        LIBXCRYPT_PROGRAMS = testsOfLibraries.libxcrypt;
        LIBXKBCOMMON_TESTS = testsOfLibraries.libxkbcommon;
        LIBIDN2_TESTS = testsOfLibraries.libidn2;
        CRACKLIB_TESTS = testsOfLibraries.cracklib;
        ELFUTILS_TESTS = testsOfLibraries.elfutils;
        LIBCRYPTO = "${lib.getLib pkgs.openssl}/lib/libcrypto.so.3";
        LIBFIDO2_TESTS = pkgs.srcOnly pkgs.libfido2;
        LIBGNUTLS = "${lib.getLib pkgs.gnutls}/lib/libgnutls.so.30";
        TLSFUZZER = testsOfLibraries.tlsfuzzer;
        OPENSSL_TESTS = testsOfLibraries.openssl;
        LIMBO = "${testsOfLibraries.limbo}/limbo.json";
        LIBCRACK = "${lib.getLib pkgs.cracklib}/lib/libcrack.so.2";
        CRACKLIB_DICT = "${lib.getLib pkgs.cracklib}/share/cracklib/pw_dict";
        UTIL_LINUX_TESTS = testsOfLibraries.util-linux;
        DAMAGED_IMAGES = lib.concatStringsSep ":" damagedImages;
        LIBMOUNT = "${lib.getLib pkgs.util-linux}/lib/libmount.so.1";
        ELFUTILS = "${lib.getLib pkgs.elfutils}/lib";
        CORE_DUMPS = coreDumps;
        LIBIDN2 = "${lib.getLib pkgs.libidn2}/lib/libidn2.so.0";
        UNICODE_DATA = "${pkgs.unicode-character-database}/share/unicode";
        UNICODE_IDNA = "${pkgs.unicode-idna}/share/unicode/idna";
        IDNA_TEST = idnaTest;
        LIBPCRE2 = "${lib.getLib pkgs.pcre2}/lib/libpcre2-8.so.0";
        LIBBPF_TESTS = testsOfLibraries.libbpf;
        PCRE2_TESTS = "${pkgs.srcOnly pkgs.pcre2}/testdata";
        P11KIT_LIBRARY = "${lib.getLib pkgs.p11-kit}/lib/libp11-kit.so.0";
        P11KIT_PROGRAM = "${lib.getBin pkgs.p11-kit}/bin/p11-kit";
        P11KIT_TESTS = testsOfLibraries.p11-kit;
        SYSTEMD_DRIVER_HOST_PATH = "${programs}/target/debug/systemd-driver-host";
        LINUX_PAM_TESTS = testsOfLibraries.linux-pam;
        LIBPAM = "${lib.getLib pkgs.linux-pam}/lib/libpam.so.0";
        LIBSECCOMP_TESTS = testsOfLibraries.libseccomp;
        KMOD_TESTSUITE = "${pkgs.kmod.src}/testsuite";
        LIBSELINUX = "${lib.getLib pkgs.libselinux}/lib/libselinux.so.1";
        LIBSEPOL = "${lib.getLib pkgs.libsepol}/lib/libsepol.so.2";
        SEFCONTEXT_COMPILE = "${lib.getBin pkgs.libselinux}/bin/sefcontext_compile";
        SELINUX_POLICIES = "${selinuxPolicy}/targeted:${selinuxPolicy}/compiled";
        SELINUX_POLICY_FILES = "${selinuxPolicy}/targeted/policy/policy.35:${testsOfLibraries.libsepol}/policy.hi";
        PAM_SYSTEMD = "${package.upstream}/lib/security/pam_systemd.so";
        SOFTHSM_MODULE = "${pkgs.softhsm}/lib/softhsm/libsofthsm2.so";
        SOFTHSM_TOKENS = "${fixtures}/tokens";
        LIBPWQUALITY = "${lib.getLib pkgs.libpwquality}/lib/libpwquality.so.1";
        LIBXKBCOMMON = "${lib.getLib pkgs.libxkbcommon}/lib/libxkbcommon.so.0";
        XKB_CONFIG_ROOT = "${pkgs.xkeyboard_config}/share/X11/xkb";
        # A look at each target, always with the same input. `just fuzz` is for more.
        FUZZ_ROUNDS = "1000";
        FUZZ_SECONDS = "20";
        CERTIFICATES = "${pkgs.boringssl.src}:${testsOfLibraries.openssl}/certs:/etc/ssl/certs";
        WYCHEPROOF = "${pkgs.boringssl.src}/third_party/wycheproof_testvectors";
        NETDEV_DIR = "${upstreamSource}/test/test-network/conf";
        NETWORK_GPERF_DIR = "${upstreamSource}/src/network";
        UNIT_TESTS = "${pristine}/usr/lib/systemd/tests/unit-tests";
        SWTPM = lib.getExe pkgs.swtpm;
        # All of them take twenty minutes.
        FORGED_ANSWERS_EVERY = "20";
        TPM2TSS_TESTS = testsOfLibraries.tpm2-tss;
        TEST_VARLINK_IDL = "${pristine}/usr/lib/systemd/tests/unit-tests/test-varlink-idl";
        TEST_VARLINKCTL = "${pristine}/usr/bin/varlinkctl";
        NSS_MODULE_DIR = "${package}/lib";
        NSS_REFERENCE_DIR = "${package.upstream}/lib";
        SYSTEMD_ANALYZE = "${pristine}/usr/bin/systemd-analyze";
        SYSTEMD_CREDS = "${pristine}/usr/bin/systemd-creds";
        SYSTEMD_ESCAPE = "${pristine}/usr/bin/systemd-escape";
        SYSTEMD_FSTAB_GENERATOR = "${pristine}/usr/lib/systemd/system-generators/systemd-fstab-generator";
        SYSTEMD_ID128 = "${pristine}/usr/bin/systemd-id128";
        SYSTEMD_SYSCTL = "${pristine}/usr/lib/systemd/systemd-sysctl";
        SYSTEMD_SYSTEMCTL = "${pristine}/usr/bin/systemctl";
        SYSTEMD_SYSUSERS = "${pristine}/usr/bin/systemd-sysusers";
        SYSTEMD_TMPFILES = "${pristine}/usr/bin/systemd-tmpfiles";
        UPDATE_HELPER_REFERENCE = "${pristine}/usr/lib/systemd/systemd-update-helper";
        UKIFY_REFERENCE = "python3 ${pristine}/usr/bin/ukify";
        UKIFY_TESTS = "${upstreamSource}/src/ukify/test";
      };
    };

    testScript = ''
      machine.wait_for_unit("multi-user.target")
      machine.wait_for_unit("user@1000.service")
      machine.succeed("nu --no-config-file ${./images.nu} /var/lib/test-images ${pkgs.srcOnly pkgs.util-linux} >&2")
      status, _ = machine.execute("nu --no-config-file ${./run.nu} ${source} /tmp/logs /var/lib/test-images >&2", timeout=7200)
      machine.copy_from_machine("/tmp/logs")
      assert status == 0, "unit tests failed, see logs/"
    '';

    passthru = {inherit bootLoader programs;};
  }
