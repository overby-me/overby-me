# Trees that systemd-import and importd unpack and pack again, as root, and for a user into the range of foreign UIDs. With another
# systemd in `package` it shows that the test is right about what upstream does.
{
  pkgs,
  package,
}:
pkgs.testers.nixosTest {
  name = "oxidized-systemd-images";

  nodes.machine = {
    lib,
    pkgs,
    ...
  }: {
    systemd.package = lib.mkForce package;
    systemd.additionalUpstreamSystemUnits = [
      "systemd-nsresourced.socket"
      "systemd-nsresourced.service"
      "systemd-mountfsd.socket"
      "systemd-mountfsd.service"
    ];
    environment.systemPackages = [pkgs.acl pkgs.attr pkgs.libcap pkgs.zstd];
    users.users.alice = {
      isNormalUser = true;
      linger = true;
    };
    virtualisation.memorySize = 1536;
  };

  testScript = ''
    import re

    machine.wait_for_unit("multi-user.target")
    machine.wait_for_unit("user@1000.service")
    machine.succeed("systemctl start systemd-nsresourced.socket systemd-mountfsd.socket")
    FOREIGN = 2147352576


    def tree(where, shift=0):
        """What is in a directory: type, mode, owner, time, size, links, extended attributes and data"""
        files = machine.succeed(f"cd {where}; find . -printf '%P|%y|%m|%U|%G|%Ts|%n|%l|' \\( -type f -printf %s -o -printf - \\) -printf '\\n' | sort").splitlines()
        lines = []
        for line in files:
            name, kind, mode, user, group, *rest = line.split("|")
            lines.append((name, kind, mode, int(user) - shift, int(group) - shift, *rest))
        more = machine.succeed(f"cd {where}; getfattr -Rhd -m '^(user|trusted|security.capability)' -e hex . | sort; getfacl -Rcnp . | sort; find . -type f -exec sha256sum {{}} + | sort -k2; find . -type b,c -exec stat -c '%n %t %T' {{}} + | sort")
        if shift:
            more = re.sub(r"^(user|group):(\d+):", lambda m: f"{m[1]}:{int(m[2]) - shift}:", more, flags=re.M)
            # The owner of the user namespace is in there as well.
            more = re.sub(f"=0x01000003(.*){shift.to_bytes(4, 'little').hex()}", r"=0x01000002\1", more)
        return lines, more


    with subtest("A tree"):
        machine.succeed("""
          mkdir -p /srv/tree/{usr/bin,etc,var/empty,dev}; cd /srv/tree
          echo ID=demo >etc/os-release; ln -s ../etc/os-release usr/os-release
          head -c 3000000 /dev/urandom >usr/bin/program; chmod 4755 usr/bin/program; ln usr/bin/program usr/bin/the-same
          cp usr/bin/program usr/bin/ping; setcap cap_net_raw+ep usr/bin/ping
          truncate -s 20M var/holes; echo end >>var/holes
          echo secret >etc/shadow; chown 0:42 etc/shadow; chmod 0640 etc/shadow
          echo mine >var/user; chown 1000:100 var/user; setfattr -n user.colour -v green var/user; setfacl -m u:1001:r var/user
          mkfifo var/pipe; touch "var/a name with ä and spaces"; touch "var/$(printf 'long%.0s' $(seq 60))"
          chmod 1777 var/empty
          find . -exec touch -hd '2020-02-02 02:02:02 UTC' {} +
        """)
        pack = "tar --xattrs --xattrs-include='*' --acls --numeric-owner"
        machine.succeed(f"{pack} -cf /srv/tree.tar -C /srv/tree .")
        plain = tree("/srv/tree")
        # No pipe gets into an archive.
        machine.succeed("cd /srv/tree; rm var/pipe; touch -d '2020-02-02 02:02:02 UTC' var")
        plain_packed = tree("/srv/tree")
        machine.succeed("cd /srv/tree; mknod dev/zero c 1 5; mknod dev/disk b 7 200; touch -d '2020-02-02 02:02:02 UTC' dev dev/*")
        whole_packed = tree("/srv/tree")
        machine.succeed("cd /srv/tree; mkfifo var/pipe; touch -d '2020-02-02 02:02:02 UTC' var var/pipe")
        whole = tree("/srv/tree")
        machine.succeed(f"cd /srv; {pack} -cf devices.tar -C tree .; gzip -k devices.tar; xz -kT1 -0 devices.tar; zstd -q devices.tar; bzip2 -k devices.tar")


    def same(a, b):
        lines = [(x, y) for x, y in zip(a[0] + a[1].splitlines(), b[0] + b[1].splitlines()) if x != y]
        assert a == b, (len(a[0]), len(b[0]), lines[:5])


    def same_when_unpacked(archive, wanted):
        machine.succeed(f"mkdir /srv/unpacked; tar --xattrs --xattrs-include='*' --acls --numeric-owner -xpf {archive} -C /srv/unpacked")
        same(tree("/srv/unpacked"), wanted)
        machine.succeed("rm -r /srv/unpacked")


    with subtest("Unpack as root"):
        for end in ["", ".gz", ".xz", ".zst", ".bz2"]:
            machine.succeed(f"${package}/lib/systemd/systemd-import tar /srv/devices.tar{end} direct")
            same(tree("/var/lib/machines/direct"), whole)
            machine.succeed("machinectl remove direct")
        machine.succeed("importctl import-tar --class=machine /srv/devices.tar.zst served")
        same(tree("/var/lib/machines/served"), whole)
        machine.succeed("importctl import-fs --class=machine /srv/tree copied; touch -d '2020-02-02 02:02:02 UTC' /var/lib/machines/copied")
        same(tree("/var/lib/machines/copied"), whole)

    with subtest("Pack as root"):
        machine.succeed("importctl export-tar --class=machine --format=zstd served /srv/again.tar.zst; ${package}/lib/systemd/systemd-export tar served /srv/direct.tar")
        same_when_unpacked("/srv/again.tar.zst", whole_packed)
        same_when_unpacked("/srv/direct.tar", whole_packed)

    with subtest("Unpack as a user"):
        as_alice = "systemd-run --user --machine=alice@ --collect --wait --pipe -E PATH=/run/current-system/sw/bin"
        images = "/home/alice/.local/state/machines"
        machine.succeed(f"{as_alice} ${package}/lib/systemd/systemd-import --user tar /srv/tree.tar direct")
        machine.succeed(f"{as_alice} importctl --user import-tar --class=machine /srv/tree.tar served")
        same(tree(f"{images}/direct", FOREIGN), plain)
        same(tree(f"{images}/served", FOREIGN), plain)
        said = machine.fail(f"{as_alice} importctl --user import-tar --class=machine /srv/devices.tar devices 2>&1")
        assert re.search("Failed to create special node 'dev/(disk|zero)': Operation not permitted", said), said
        assert machine.succeed(f"ls -A {images}").split() == ["direct", "served"]

    with subtest("Pack as a user"):
        machine.succeed(f"{as_alice} importctl --user export-tar --class=machine served /home/alice/again.tar")
        machine.succeed(f"{as_alice} ${package}/lib/systemd/systemd-export --user tar served /home/alice/direct.tar")
        same_when_unpacked("/home/alice/again.tar", plain_packed)
        same_when_unpacked("/home/alice/direct.tar", plain_packed)

    with subtest("Remove as a user"):
        shown = machine.succeed(f"{as_alice} machinectl --user --no-legend list-images")
        assert [line.split()[:3] for line in shown.splitlines()] == [["direct", "directory", "no"], ["served", "directory", "no"]], shown
        machine.succeed(f"{as_alice} machinectl --user remove served")
        assert machine.succeed(f"ls -A {images}").split() == ["direct"]
  '';
}
