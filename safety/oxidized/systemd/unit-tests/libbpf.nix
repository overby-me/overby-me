# Tests of the kernel's tools/testing/selftests/bpf for crates/sd-bpf/tests/upstream.rs: those of ring buffers and of links to a cgroup. The kernel's
# build system makes one program of all tests, which needs a kernel and a module of its own. These three only need clang, bpftool and libbpf.
{pkgs}: let
  inherit (pkgs) lib;
  inherit (pkgs.linuxPackages_latest) kernel;
in
  pkgs.stdenv.mkDerivation {
    pname = "libbpf-tests";
    inherit (kernel) version;
    dontUnpack = true;
    nativeBuildInputs = [pkgs.bpftools pkgs.llvmPackages.clang-unwrapped];
    buildInputs = [pkgs.libbpf pkgs.elfutils pkgs.zlib];
    # Ours are loaded before libbpf.
    hardeningDisable = ["bindnow" "relro"];

    buildPhase = ''
      runHook preBuild
      tar -xf ${kernel.src} --strip-components=1 --wildcards \
        '*/tools/testing/selftests/bpf' '*/tools/testing/selftests/*.h' '*/tools/include' '*/tools/arch/x86/include' \
        '*/kernel/bpf/disasm.*'
      tests=$PWD/tools/testing/selftests/bpf
      mkdir -p skeletons/bpf
      # What bpftool writes needs the header of its own version, which may be another one than that of libbpf.
      tar -xOf ${pkgs.bpftools.src} --wildcards '*/tools/lib/bpf/skel_internal.h' >skeletons/bpf/skel_internal.h
      headers="-I$tests -I$PWD/tools/include/uapi -idirafter ${lib.getDev pkgs.libbpf}/include -idirafter ${lib.getDev pkgs.glibc}/include"
      for program in test_ringbuf test_ringbuf_n test_ringbuf_map_key test_ringbuf_write test_ringbuf_overwrite test_ringbuf_multi test_cgroup_link; do
        clang -g -O2 --target=bpf -mcpu=v3 -D__TARGET_ARCH_x86 $headers -c $tests/progs/$program.c -o $program.o
        bpftool gen skeleton $program.o name $program >skeletons/$program.skel.h
        bpftool gen skeleton -L $program.o name ''${program}_lskel >skeletons/$program.lskel.h
      done

      mkdir -p $out/bin
      compile() {
        $CC -g -O2 -w -D_GNU_SOURCE -DTEST=$2 -o $out/bin/$1 ${./libbpf.c} $tests/prog_tests/$1.c "''${@:3}" -Iskeletons -I$tests \
          -Itools/include -Itools/include/uapi -Itools/arch/x86/include -I${lib.getDev pkgs.libbpf}/include/bpf -lbpf -lelf -lz -lpthread
      }
      compile ringbuf test_ringbuf
      compile ringbuf_multi test_ringbuf_multi
      compile cgroup_link serial_test_cgroup_link $tests/{cgroup_helpers,testing_helpers,disasm}.c
      runHook postBuild
    '';
    installPhase = "true";
    # libbpf stays the library that is there at run time.
    dontStrip = true;
  }
