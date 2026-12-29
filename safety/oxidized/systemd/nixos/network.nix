# What the network tests of upstream leave out: DNS over TLS with a real server (unbound), certificates that are good and bad, LLMNR
# over TCP between two systems, and in networkd the queue of teql, labels for LSMs, and a card with SR-IOV whose driver is a real one. With another systemd in `package` it shows that
# the test is right about what upstream does.
{
  pkgs,
  package,
}: let
  inherit (pkgs) lib;

  certificates = pkgs.runCommand "certificates" {nativeBuildInputs = [pkgs.minica];} ''
    mkdir $out; cd $out
    minica --ca-key ca.key --ca-cert ca.pem --domains dns.example --ip-addresses 127.0.0.2
    minica --ca-key stranger.key --ca-cert stranger.pem --domains stranger.example
  '';

  # A server that knows one zone, over TLS and as usual.
  server = address: port: directory:
    pkgs.writeText "unbound.conf" ''
      server:
        chroot: ""
        directory: "/tmp"
        username: ""
        pidfile: ""
        do-daemonize: no
        use-syslog: no
        extended-statistics: yes
        interface: ${address}@${port}
        interface: ${address}@53
        tls-port: ${port}
        tls-service-key: "${certificates}/${directory}/key.pem"
        tls-service-pem: "${certificates}/${directory}/cert.pem"
        local-zone: "example." static
        local-data: "www.example. A 192.0.2.80"
        local-data: "big.example. TXT ${lib.concatStrings (lib.genList (_: "x") 250)}"
        ${lib.concatMapStrings (n: ''
        local-data: "many.example. AAAA 2001:db8::${toString n}"
      '') (lib.range 1 200)}
      remote-control:
        control-enable: yes
        control-interface: /run/unbound-${directory}.sock
    '';

  # What the kernel has as labels, in one line for each address.
  labels = pkgs.writers.writePython3Bin "netlabels" {flakeIgnore = ["E501"];} ''
    import socket
    import struct


    def attributes(data):
        while len(data) >= 4:
            size, kind = struct.unpack("HH", data[:4])
            yield kind, data[4:size]
            data = data[(size + 3) & ~3:]


    def call(family, command, flags, *attrs):
        body = struct.pack("BBH", command, 3 if family != 16 else 2, 0)
        for kind, value in attrs:
            body += struct.pack("HH", len(value) + 4, kind) + value + bytes(-len(value) % 4)
        s.send(struct.pack("IHHII", len(body) + 16, family, 1 | flags, 1, 0) + body)
        while True:
            data = s.recv(65536)
            while data:
                size, kind = struct.unpack("IH", data[:6])
                if kind in (2, 3):
                    return
                yield dict(attributes(data[20:size]))
                if not flags:
                    return
                data = data[(size + 3) & ~3:]


    s = socket.socket(socket.AF_NETLINK, socket.SOCK_RAW, 16)
    s.bind((0, 0))
    # CTRL_CMD_GETFAMILY with CTRL_ATTR_FAMILY_NAME, then NLBL_UNLABEL_C_STATICLIST
    family = struct.unpack("H", next(call(16, 3, 0, (2, b"NLBL_UNLBL\0")))[1])[0]
    for a in call(family, 5, 0x300):
        address, mask = (4, 5) if 4 in a else (2, 3)
        version = socket.AF_INET if address == 4 else socket.AF_INET6
        print(a[6].rstrip(b"\0").decode(), socket.inet_ntop(version, a[address]), socket.inet_ntop(version, a[mask]), a[7].rstrip(b"\0").decode())
  '';
in
  pkgs.testers.nixosTest {
    name = "oxidized-systemd-network";

    nodes.machine = {pkgs, ...}: {
      systemd.package = lib.mkForce package;

      # For the labels: the names of profiles are what this LSM has.
      security.apparmor.enable = true;
      security.pki.certificateFiles = ["${certificates}/ca.pem"];
      environment.systemPackages = [labels pkgs.iproute2 pkgs.unbound pkgs.nftables];

      networking.useNetworkd = true;
      networking.firewall.enable = false;
      services.resolved.enable = true;
      systemd.services =
        lib.mapAttrs (_: config: {
          wantedBy = ["multi-user.target"];
          serviceConfig.ExecStart = "${pkgs.unbound}/bin/unbound -d -c ${config}";
        }) {
          unbound = server "127.0.0.2" "853" "dns.example";
          stranger = server "127.0.0.3" "853" "stranger.example";
        };

      containers.neighbour = {
        autoStart = true;
        privateNetwork = true;
        hostAddress = "192.168.60.1";
        localAddress = "192.168.60.2";
        config = {
          systemd.package = lib.mkForce package;
          system.stateVersion = lib.trivial.release;
          # Not the name of the container, which resolved gets from machined.
          networking.hostName = lib.mkForce "vicar";
          networking.firewall.enable = false;
          networking.useHostResolvConf = false;
          services.resolved.enable = true;
        };
      };

      # A card with SR-IOV.
      virtualisation.qemu.options = ["-device pcie-root-port,id=port9,chassis=9" "-netdev user,id=card" "-device igb,bus=port9,netdev=card,mac=52:54:00:99:00:01"];
      systemd.network = {
        links."10-card" = {
          matchConfig.PermanentMACAddress = "52:54:00:99:00:01";
          linkConfig = {
            Name = "card";
            "SR-IOVVirtualFunctions" = 3;
          };
          extraConfig = ''
            [SR-IOV]
            VirtualFunction=0
            MACAddress=52:54:00:99:00:10
            VLANId=5
            QualityOfService=2
            MACSpoofCheck=yes
          '';
        };
        networks."10-card" = {
          matchConfig.Name = "card";
          extraConfig = ''
            [SR-IOV]
            VirtualFunction=1
            MACAddress=52:54:00:99:00:11
            MACSpoofCheck=no
            Trust=yes
          '';
        };
        netdevs = lib.genAttrs ["dummy1" "dummy2"] (Name: {
          netdevConfig = {
            inherit Name;
            Kind = "dummy";
          };
        });
        networks."10-dummy1" = {
          matchConfig.Name = "dummy1";
          trivialLinkEqualizerConfig.Id = 0;
        };
        networks."10-dummy2" = {
          matchConfig.Name = "dummy2";
          addresses = [
            {
              Address = "10.77.0.1/24";
              NetLabel = "unconfined";
            }
            {
              Address = "2001:db8:77::1/64";
              NetLabel = "unconfined";
            }
          ];
        };
      };
    };

    testScript = ''
      def resolved(server, mode, *more):
          lines = ["[Resolve]", f"DNS={server}", f"DNSOverTLS={mode}", "Domains=~.", "DNSSEC=no", *more]
          machine.succeed("mkdir -p /run/systemd/resolved.conf.d; echo -e '" + "\\n".join(lines) + "' >/run/systemd/resolved.conf.d/test.conf; systemctl reset-failed systemd-resolved; systemctl restart systemd-resolved")


      def query(name, *options):
          return machine.succeed(f"resolvectl --cache=no {' '.join(options)} query {name}")


      def refused(name):
          """No answer, and the server has not even been asked."""
          before = count("total.num.queries")
          out = machine.fail(f"resolvectl --cache=no query {name} 2>&1")
          assert count("total.num.queries") == before
          return out


      def count(what, server="dns.example"):
          out = machine.succeed(f"unbound-control -s /run/unbound-{server}.sock -c /dev/null stats_noreset")
          return int(dict(line.split("=") for line in out.splitlines())[what])


      machine.wait_for_unit("multi-user.target")
      machine.wait_until_succeeds("systemctl -M neighbour is-active multi-user.target")
      machine.wait_until_succeeds("test -S /run/unbound-dns.example.sock -a -S /run/unbound-stranger.example.sock")

      with subtest("DNS over TLS, with the name of the server"):
          resolved("127.0.0.2#dns.example", "yes")
          assert "192.0.2.80" in query("www.example")
          assert count("num.query.tls") == count("total.num.queries") > 0
          assert "+DNSOverTLS" in machine.succeed("resolvectl status")

      with subtest("An answer in many records, and many questions at once"):
          assert query("many.example").count("2001:db8::") == 200
          assert "x" * 250 in query("big.example", "--type=TXT")
          machine.succeed("seq 100 | xargs -P 100 -I% resolvectl --cache=no --type=A query www.example >/dev/null")

      with subtest("The server ends the connection, and is started again"):
          machine.succeed("systemctl restart unbound")
          machine.wait_until_succeeds("test -S /run/unbound-dns.example.sock")
          query("www.example")
          query("www.example")

      with subtest("Without a name the address has to be in the certificate"):
          resolved("127.0.0.2", "yes")
          query("www.example")

      with subtest("The certificate of another name, and of another authority"):
          resolved("127.0.0.2#other.example", "yes")
          refused("www.example")
          resolved("127.0.0.3#stranger.example", "yes")
          machine.fail("resolvectl --cache=no query www.example")
          assert count("total.num.queries", "stranger.example") == 0
          # Good enough if TLS is only wished for.
          resolved("127.0.0.3", "opportunistic")
          query("www.example")
          assert count("num.query.tls", "stranger.example") > 0

      with subtest("No TLS"):
          machine.succeed("nft add table inet filter; nft 'add chain inet filter in { type filter hook input priority 0; }'; nft add rule inet filter in tcp dport 853 reject with tcp reset")
          resolved("127.0.0.2#dns.example", "yes")
          refused("www.example")
          resolved("127.0.0.2#dns.example", "opportunistic")
          tls = count("num.query.tls")
          query("www.example")
          assert count("num.query.tls") == tls

      with subtest("LLMNR over TCP"):
          machine.succeed("nft flush chain inet filter in; nft add rule inet filter in tcp sport 5355 counter")
          resolved("", "no", "LLMNR=yes", "ReadEtcHosts=no")
          machine.succeed("resolvectl llmnr ve-neighbour yes; systemd-run -M neighbour --pipe -q -E PATH resolvectl llmnr eth0 yes; resolvectl status ve-neighbour >&2")
          assert "192.168.60.2" in query("vicar", "-4", "--protocol=llmnr", "--interface=ve-neighbour")
          # Addresses are asked for with TCP right away.
          machine.succeed("nft list chain inet filter in | grep 'packets 0'")
          assert "vicar" in query("192.168.60.2", "--protocol=llmnr", "--interface=ve-neighbour")
          machine.fail("nft list chain inet filter in | grep 'packets 0'")

      with subtest("teql"):
          machine.succeed("networkctl status dummy1 | grep configuring; modprobe sch_teql")
          machine.wait_until_succeeds("tc qdisc show dev dummy1 | grep 'qdisc teql0 .* root'")
          machine.wait_until_succeeds("networkctl status dummy1 | grep configured")

      with subtest("NetLabel"):
          both = ["dummy2 10.77.0.0 255.255.255.0 unconfined", "dummy2 2001:db8:77:: ffff:ffff:ffff:ffff:: unconfined"]
          machine.wait_until_succeeds("netlabels | wc -l | grep -x 2")
          assert machine.succeed("netlabels").splitlines() == both
          machine.succeed("ip addr del 10.77.0.1/24 dev dummy2")
          machine.wait_until_succeeds("netlabels | wc -l | grep -x 1")
          machine.succeed("networkctl down dummy2")
          machine.wait_until_succeeds("netlabels | wc -l | grep -x 0")
          machine.succeed("networkctl reconfigure dummy2; networkctl up dummy2")
          machine.wait_until_succeeds("netlabels | wc -l | grep -x 2")

      with subtest("A network card in several parts"):
          machine.wait_until_succeeds("networkctl status card | grep 'State: .* (configured)'")
          parts = [line for line in machine.succeed("ip link show card").splitlines() if " vf " in line]
          assert len(parts) == 3, parts
          for needle in ["vf 0 ", "link/ether 52:54:00:99:00:10 ", "vlan 5, qos 2, spoof checking on,"]:
              assert needle in parts[0], parts[0]
          assert "spoof checking off, link-state auto, trust on" in parts[1], parts[1]
          machine.succeed("ip link show | grep 'altname enp1s0v2'")
    '';
  }
