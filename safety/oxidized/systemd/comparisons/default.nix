# Upstream's programs and ours with the same command lines and files, in a virtual machine: see ./compare.nu.
{
  pkgs,
  # Root directories with both, whose prefix is /usr.
  pristine,
  package,
  # More arguments for compare.nu, such as the groups to run.
  arguments ? [],
}: let
  scripts = pkgs.lib.fileset.toSource {
    root = ../.;
    fileset = pkgs.lib.fileset.unions [./. ../c-tests/journal-data.nu];
  };
in
  pkgs.testers.runNixOSTest {
    name = "oxidized-systemd-comparisons";

    nodes.machine = {
      # For the users that the daemons run as.
      networking.useNetworkd = true;
      services.resolved.enable = true;
      virtualisation = {
        cores = 4;
        memorySize = 3072;
        diskSize = 4096;
      };
      environment.systemPackages = with pkgs; [iproute2 nushell procps util-linux zstd];
    };

    # The programs find upstream's data in /usr, both of them the same.
    testScript = ''
      machine.wait_for_unit("multi-user.target")
      usr = [
          "mount -t tmpfs tmpfs /usr",
          "mkdir -p /usr/bin /usr/lib /usr/share/dbus-1 /usr/share/zoneinfo",
          "mount --bind ${pristine}/usr/bin /usr/bin",
          "mount --bind ${pristine}/usr/lib /usr/lib",
          "mount --bind ${pristine}/usr/share/dbus-1 /usr/share/dbus-1",
          "mount --bind ${pkgs.tzdata}/share/zoneinfo /usr/share/zoneinfo",
        # The units that these devices want are started or not, by the order in upstream's hash tables, when PID 1 is tested.
        "mount -t tmpfs tmpfs /run/udev/tags/systemd",
      ]
      compare = "nu --no-config-file ${scripts}/comparisons/compare.nu --reference ${pristine} --ours ${package} --corpus ${pristine.src}/test ${toString arguments}"
      status, output = machine.execute(f"unshare --mount sh -c '{' && '.join([*usr, compare])}' 2>&1", timeout=3600)
      print(output)
      assert status == 0, "there are differences that nobody has accepted, see above"
    '';
  }
