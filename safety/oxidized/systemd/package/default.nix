# systemd with our programs: the tree that upstream's build installs, in which ours take the place of upstream's. Units, rules,
# configuration, completions and manual pages are data, and stay as they are.
{
  lib,
  callPackage,
  rustPlatform,
  stdenv,
  autoPatchelfHook,
  nushell,
  # Upstream's build of the version we follow.
  upstream,
  # Where its prefix is in the output: "" if the output itself is, "/usr" if the output is a root directory.
  prefixInOutput ? "",
  # What upstream has as options of meson, by the names in crates/sd-basic/src/config.rs.
  options ? {},
  # The same for the boot loader. The options about SBAT are in upstream's flags.
  bootOptions ? let
    flags = map (lib.match "-D(sbat-[a-z-]+)=(.*)") (upstream.mesonFlags or []);
    name = lib.replaceStrings ["-"] ["_"];
  in
    lib.listToAttrs (map (m: lib.nameValuePair (lib.toUpper (name (lib.elemAt m 0))) (lib.elemAt m 1)) (lib.filter (m: m != null) flags)),
  # The clock is never set to an earlier time than this, in seconds since 1970.
  timeEpoch ? 315532800,
  # All of upstream is here, so nothing of ours may be left over.
  complete ? false,
  # A list like ./upstream.nuon of what else stays upstream's.
  kept ? null,
  # A directory with a C library in Rust, `lib/libc.a`, for all programs that need no other: see docs/ARCHITECTURE.md. An experiment.
  cLibrary ? null,
  # The dynamic linker of the distribution that this is for, if it is another one than Nix. It knows where the libraries are.
  interpreter ? null,
}: let
  outputs = lib.remove "debug" (upstream.outputs or ["out"]);
  foreign = interpreter != null;

  # For our programs, first of all because of our libsystemd-shared.
  runpath =
    if foreign
    then "${prefixInOutput}/lib/systemd"
    else "$out${prefixInOutput}/lib/systemd:${lib.concatMapStringsSep ":" (p: "${p.lib or p.out or p}/lib") upstream.buildInputs}";

  # Only these, or else a change to ./nixos.nix would compile everything again.
  scripts = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.unions [./c-library.nuon ./install.nu ./install-static.nu ./stays.nu ./upstream.nuon ./verify.nu];
  };

  boot = callPackage ./boot.nix {options = bootOptions;};

  # By these cargo chooses the crates, see sd_basic::config.
  cfgs =
    lib.optional (options.CRYPTO or "library" == "rust") "--cfg crypto_in_rust"
    ++ lib.optional (options.CRYPTSETUP or "library" == "rust") "--cfg cryptsetup_in_rust";
  # sd-luks is under the GPL, so whatever gets into programs of others is built without it. install.nu looks whether that is so.
  forOthers = "SYSTEMD_OPTION_CRYPTSETUP=library RUSTFLAGS='${toString (lib.remove "--cfg cryptsetup_in_rust" cfgs)}'";

  # For PAM and libc, and for libcryptsetup. install.nu fails if one is missing here.
  modules = [
    "nss-myhostname"
    "nss-mymachines"
    "nss-resolve"
    "nss-systemd"
    "pam-systemd"
    "pam-systemd-home"
    "pam-systemd-loadkey"
  ];
  plugins = [
    "cryptsetup-token-fido2"
    "cryptsetup-token-pkcs11"
    "cryptsetup-token-tpm2"
  ];
  # A program without the C library cannot load drivers in C.
  allOptions = options // lib.optionalAttrs (cLibrary != null) {DRIVERS = "process";};
  # Only with the option for it, since upstream has nothing like it, and initrds that list files would lack it.
  unused = lib.optional (allOptions.DRIVERS or "library" != "process") "systemd-driver-host";
in
  rustPlatform.buildRustPackage {
    pname = "oxidized-systemd";
    inherit (upstream) version;
    inherit outputs;

    src = lib.fileset.toSource {
      root = ../.;
      fileset = lib.fileset.unions [
        ../Cargo.toml
        ../Cargo.lock
        ../crates
        ../tools/build-c-libraries.nu
        ../tools/build-shared.nu
        ../tools/build-static.nu
        ../tools/multicall.rs
        ../tools/program-as-library.nu
      ];
    };
    cargoLock.lockFile = ../Cargo.lock;
    auditable = false;

    nativeBuildInputs = [
      autoPatchelfHook
      nushell
    ];
    # They are loaded at run time only.
    buildInputs = lib.optionals (!foreign) upstream.buildInputs;

    env =
      lib.mapAttrs' (name: lib.nameValuePair "SYSTEMD_OPTION_${name}") allOptions
      // lib.optionalAttrs (cfgs != []) {RUSTFLAGS = toString cfgs;};

    buildPhase = ''
      runHook preBuild
      export SOURCE_DATE_EPOCH=${toString timeEpoch}
      export CARGO_TARGET_DIR=$PWD/target
      # Everything in one call, since the programs only work with the libsystemd-shared that was built with them. Its RUNPATH is as long
      # as it can become: patchelf would copy megabytes of symbol names to the end of the file to make room for a longer one.
      nu --no-config-file tools/build-shared.nu --rpath ${runpath} \
        --release --frozen --workspace ${lib.concatMapStringsSep " " (p: "--exclude ${p}") (modules ++ plugins ++ unused)} --bins -j $NIX_BUILD_CORES
      # These are loaded into programs of others, and bring everything along.
      ${forOthers} cargo build --profile modules --frozen ${lib.concatMapStringsSep " " (p: "-p ${p}") modules} --lib -j $NIX_BUILD_CORES
      cargo build --profile modules --frozen ${lib.concatMapStringsSep " " (p: "-p ${p}") plugins} --bins -j $NIX_BUILD_CORES
      # For the programs of others.
      ${forOthers} nu --no-config-file tools/build-c-libraries.nu --out c-libraries --frozen -j $NIX_BUILD_CORES
      ${lib.optionalString (cLibrary != null) ''
        patchShebangs --build tools/program-as-library.nu
        nu --no-config-file ${scripts}/stays.nu target/release >stays.nuon
        CARGO_TARGET_DIR=$PWD/target/static nu --no-config-file tools/build-static.nu --libc ${cLibrary}/lib --stay $PWD/stays.nuon --release --frozen -j $NIX_BUILD_CORES
      ''}      runHook postBuild
    '';

    # A disk limit, not a problem with the tests: a CI runner fills up building test binaries on top of a release build this size.
    doCheck = false;

    installPhase = ''
      runHook preInstall
      ${lib.concatMapStrings (o: ''
          cp -r --no-preserve=ownership ${upstream.${o}} ''$${o}
          chmod -R u+w ''$${o}
        '')
        outputs}

      mkdir programs
      find target/release target/modules -maxdepth 1 -type f \( -perm -u+x -o -name '*.so' \) -exec cp -t programs {} +
      # The links to them are upstream's.
      find c-libraries -type f -exec cp -t programs {} +
      cp ${boot}/* programs/
      nu --no-config-file ${scripts}/install.nu programs $out${prefixInOutput} ${lib.optionalString complete "--complete"} ${lib.optionalString (kept != null) "--also ${kept}"}

      # Our programs know their path, the files of upstream have to be told.
      for output in ${toString outputs}; do
        ${lib.concatMapStrings (o: ''
          { grep -rlIF ${upstream.${o}} ''${!output} || true; } | while read -r file; do
            substituteInPlace "$file" --replace-fail ${upstream.${o}} ''$${o}
          done
          find ''${!output} -type l -lname '${upstream.${o}}/*' | while read -r link; do
            ln -sfn "$(readlink "$link" | sed "s,^${upstream.${o}},''$${o},")" "$link"
          done
        '')
        outputs}
      done
      # Upstream's tests, and their libraries: install.nu has put those where ours do not get into the way.
      { grep -srlF ${upstream} $out${prefixInOutput}/lib/systemd/tests || true; } | while read -r file; do
        rpath=$(patchelf --print-rpath "$file" | sed "s,${upstream},$out,g")
        patchelf --set-rpath "$out${prefixInOutput}/lib/systemd/tests/lib:$rpath" "$file"
      done
      ${lib.optionalString (!foreign) ''
        # One that does not find its library counts as skipped, not as failed.
        for test in $out${prefixInOutput}/lib/systemd/tests/unit-tests/test-*; do
          if [ -e "$test" ] && ldd "$test" | grep -E 'not found|libsystemd-(shared|core).*=> [^ ]*/lib/systemd/libsystemd-'; then
            echo "$test does not get upstream's libraries"
            exit 1
          fi
        done
      ''}
      runHook postInstall
    '';

    # Interpreters are for whoever uses the scripts.
    dontPatchShebangs = true;
    # Symlinks such as environment.d/99-environment.conf lead into /etc.
    dontCheckForBrokenSymlinks = true;

    # What autoPatchelf leaves out. $SYSTEMD_TPM2_DEVICE names a transport, whose library no note of a program can mention. libm is found without a
    # path, but not by what puts together the files for an initrd and for shutdown: without it PID 1 cannot start systemd-shutdown there.
    appendRunpaths = lib.optionals (!foreign) (
      map (p: "${p.lib or p.out or p}/lib") ([stdenv.cc.libc] ++ lib.filter (p: lib.getName p == "tpm2-tss") upstream.buildInputs)
    );

    # Only for ours: upstream's files have been through this, and must not go through it again. Its tests read the debug information in
    # some of them, and strip and patchelf write files anew that they have nothing to do for.
    dontStrip = true;
    dontPatchELF = true;
    dontAutoPatchelf = true;
    postFixup = ''
      # Without the EFI programs, which none of these tools is for.
      mapfile -t installed < <(grep -v /boot/efi/ installed.txt)
      # In .rustc is what the compiler wants to know about a library, for programs that are built later.
      strip --strip-all --remove-section=.rustc "''${installed[@]}"
      ${
        if foreign
        then ''
          patchelf --set-rpath ${runpath} "''${installed[@]}"
          for file in "''${installed[@]}"; do
            ! patchelf --print-interpreter "$file" >/dev/null 2>&1 || patchelf --set-interpreter ${interpreter} "$file"
          done
        ''
        else ''
          addAutoPatchelfSearchPath --no-recurse $out${prefixInOutput}/lib/systemd
          autoPatchelf -- "''${installed[@]}"
        ''
      }
      ${lib.optionalString (cLibrary != null) ''
        strip --strip-all target/static/*/release/systemd{,-executor,-programs}
        nu --no-config-file ${scripts}/install-static.nu target/static/*/release $out${prefixInOutput} stays.nuon
      ''}
      nu --no-config-file ${scripts}/verify.nu ${lib.concatMapStringsSep " " (o: "${upstream.${o}} \$${o}") outputs}
    '';

    disallowedReferences = map (o: upstream.${o}) outputs;
  }
