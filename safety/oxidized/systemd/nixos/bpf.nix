# Units with SocketBindAllow=, SocketBindDeny=, RestrictNetworkInterfaces= and RestrictFileSystems=, and settings that
# change while they run. Two machines, one after the other: one has ours, one has upstream's systemd. What the processes
# of the units may do has to be the same in both, each time.
{
  pkgs,
  package,
}: let
  inherit (pkgs) lib;
  upstream = package.upstream or package;
  interfaces = 3;
  machine = systemd: {
    systemd.package = lib.mkForce systemd;
    boot.kernelPackages = pkgs.linuxPackages_latest;
    security.lsm = lib.mkForce ["landlock" "yama" "bpf"];
    environment.systemPackages = [pkgs.socat];
    networking.useDHCP = false;
    virtualisation.memorySize = 1536;
  };
in
  pkgs.testers.runNixOSTest {
    name = "oxidized-systemd-bpf";

    nodes = {
      ours = machine package;
      upstream = machine upstream;
    };

    testScript = ''
      import random

      PORTS = [1, 80, 1023, 1024, 6666, 6667, 40000, 65535]
      INTERFACES = ["lo", *(f"near{i}" for i in range(${toString interfaces})), "nothing"]
      FILE_SYSTEMS = ["proc", "sysfs", "tmpfs", "cgroup2", "devpts", "pipefs", "nsfs", "ext4", "@temporary", "@basic-api", "not-a-file-system"]
      FILES = ["/proc/version", "/proc/self/ns/net", "/sys/kernel/uevent_seqnum", "/run/utmp", "/dev/null", "/sys/fs/cgroup/cgroup.procs", "/dev/pts/ptmx", "/etc/hostname"]


      def binding(r):
          """A value of SocketBindAllow= or SocketBindDeny="""
          if r.randrange(5) == 0:
              return "any"
          first = r.choice(PORTS)
          port = r.choice(["", str(first), f"{first}-{r.randrange(first, 65536)}"])
          words = [r.choice(["", "ipv4", "ipv6"]), r.choice(["", "tcp", "udp"]), port]
          return ":".join(w for w in words if w) or "any"


      def settings(r):
          """Settings that can change while a unit runs. An empty one takes back what was there."""
          s = []
          if r.randrange(3) != 0:
              for name in ["SocketBindAllow", "SocketBindDeny"]:
                  s.append(f"{name}=")
                  s += [f"{name}={binding(r)}" for _ in range(r.randrange(4))]
          if r.randrange(3) != 0:
              s.append("RestrictNetworkInterfaces=")
              some = r.sample(INTERFACES, r.randrange(1, len(INTERFACES)))
              s.append(f"RestrictNetworkInterfaces={r.choice(['~', '''])}{' '.join(some)}")
          return s


      def file_systems(r):
          """Nothing that the program itself needs is ever forbidden."""
          some = r.sample(FILE_SYSTEMS, r.randrange(1, 5))
          if r.randrange(2) == 0:
              return "~" + " ".join(some)
          return " ".join([*some, "@network", "@common-block"])


      def probe(machine, unit):
          """What a process of the unit may do"""
          directory = machine.succeed(f"systemctl show -P ControlGroup {unit}").strip()
          sockets = [f"{p}{v}-LISTEN:{port},bind={a}" for port in PORTS for p in ["TCP", "UDP"] for v, a in [(4, "127.0.0.1"), (6, "[::1]")]]
          # The shell is in the unit's cgroup, and starts nothing where files are concerned, as it might not be allowed to.
          script = f"""
              set +e
              echo $$ >/sys/fs/cgroup{directory}/cgroup.procs
              for f in {' '.join(FILES)}; do {{ : <$f; }} 2>/dev/null && echo "$f yes" || echo "$f no"; done
              for s in '{"' '".join(sockets)}'; do
                (timeout 1 socat -u $s,reuseaddr OPEN:/dev/null 2>/dev/null; [ $? = 124 ] && echo "$s yes" || echo "$s no") &
              done
              for i in $(seq 0 ${toString (interfaces - 1)}); do
                (ping -q -c1 -W1 10.0.$i.2 >/dev/null 2>&1 && echo "near$i yes" || echo "near$i no") &
              done
              (ping -q -c1 -W1 127.0.0.1 >/dev/null 2>&1 && echo "lo yes" || echo "lo no") &
              wait
          """
          answers = sorted(machine.succeed(script).splitlines())
          assert len(answers) == len(FILES) + len(sockets) + ${toString (interfaces + 1)}
          return answers


      def change(machine, unit, s):
          quoted = " ".join(f"'{x}'" for x in s)
          status, _ = machine.execute(f"systemctl set-property --runtime {unit} {quoted} 2>&1")
          return [f"set-property: {status == 0}"]


      def decisions(machine):
          r = random.Random(1)
          out = []
          for n in range(12):
              unit, slice = f"test{n}.service", f"test{n}.slice"
              start = [f"-p '{x}'" for x in settings(r)]
              fs = file_systems(r) if r.randrange(2) == 0 else ""
              if fs:
                  start.append(f"-p 'RestrictFileSystems={fs}'")
              status, _ = machine.execute(f"systemd-run --unit={unit} --slice={slice} {' '.join(start)} sleep infinity 2>&1")
              steps = [("start", [f"started: {status == 0}"])]
              if machine.execute(f"systemctl is-active {unit}")[0] != 0:
                  out.append((unit, f"does not run, {start}", []))
                  continue
              steps[0][1].extend(probe(machine, unit))
              for i in range(3):
                  s = settings(r)
                  # Sometimes the slice around it, whose lists count as well
                  target = r.choice([unit, unit, slice])
                  if s:
                      steps.append((f"{target}: {s}", change(machine, target, s) + probe(machine, unit)))
              for command in ["daemon-reload", "daemon-reexec"]:
                  machine.succeed(f"systemctl {command}")
                  steps.append((command, probe(machine, unit)))
              machine.succeed(f"systemctl stop {unit} {slice}")
              out += [(unit, f"{what}, started with {start}", answers) for what, answers in steps]
          return out


      results = {}
      for name, machine, package in [("ours", ours, "${package}"), ("upstream", upstream, "${upstream}")]:
          machine.start()
          machine.wait_for_unit("multi-user.target")
          assert machine.succeed("readlink /proc/1/exe").startswith(package)
          machine.succeed("ip netns add far")
          for i in range(${toString interfaces}):
              machine.succeed(
                  f"ip link add near{i} type veth peer name far{i} netns far",
                  f"ip address add 10.0.{i}.1/24 dev near{i}; ip link set near{i} up",
                  f"ip -n far address add 10.0.{i}.2/24 dev far{i}; ip -n far link set far{i} up",
                  f"until ping -c1 -W1 10.0.{i}.2; do :; done",
              )
          results[name] = decisions(machine)
          machine.shutdown()

      mine, theirs = results["ours"], results["upstream"]
      assert len(mine) == len(theirs)
      n = {"yes": 0, "no": 0}
      differences = []
      for (unit, what, a), (_, _, b) in zip(mine, theirs):
          for line in b:
              answer = line.split()[-1]
              if answer in n:
                  n[answer] += 1
          if a != b:
              differences.append(f"{unit}, {what}: ours {sorted(set(a) - set(b))}, upstream {sorted(set(b) - set(a))}")
      print(f"bpf: {len(theirs)} settings, what is allowed: {n}, {len(differences)} differ")
      assert not differences, "\n".join(differences)
      assert min(n.values()) > 200
    '';
  }
