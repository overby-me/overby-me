# PAMName=: what the modules of a stack do to a service, what they log, and what happens to a service whose stack says no.
# With another systemd in `package` it shows that the test is right about what upstream does. /tmp/report has what both should have in common.
{
  pkgs,
  package,
}: let
  inherit (pkgs) lib;
  modules = "${pkgs.linux-pam}/lib/security";
  # Everything that a session can have. The first lines are for the credentials, which are set as well.
  full = extra: {
    text = ''
      auth required ${modules}/pam_env.so conffile=/etc/pam-env.conf readenv=0
      auth required pam_permit.so
      account required ${modules}/pam_unix.so
      account required ${modules}/pam_nologin.so file=/run/closed
      session required ${modules}/pam_env.so conffile=/etc/pam-env.conf envfile=/etc/pam-environment
      session include common
      session required ${modules}/pam_limits.so conf=/etc/pam-limits.conf debug
      session substack optional
      session required ${modules}/pam_loginuid.so
      session required ${modules}/pam_keyinit.so force revoke
      session required ${modules}/pam_mkhomedir.so skel=/etc/pam-skel umask=0027
      session required ${modules}/pam_exec.so /etc/pam-script
      ${extra}
    '';
  };
  script = pkgs.writeShellScript "show" ''
    echo "I am $(id)"
    echo "umask $(umask), login UID $(cat /proc/self/loginuid), limits:"
    ulimit -a
    env | grep -vE '^(INVOCATION_ID|JOURNAL_STREAM|SYSTEMD_EXEC_PID|XDG_SESSION_ID|MEMORY_PRESSURE|PATH|_)=' | sort
    echo "session ''${XDG_SESSION_ID:+set}"
    cat /proc/self/cgroup | sed -E 's/session-[0-9]+/session-N/'
    keyctl show @s | sed -E 's/^ *[0-9]+/ID/'
    grep -E 'Cap|NoNew' /proc/self/status
    ls -lan "$HOME" | awk 'NR > 1 {print $1, $3, $4, $9}'
  '';
in
  pkgs.testers.nixosTest {
    name = "oxidized-systemd-pam";

    nodes.machine = {
      systemd.package = lib.mkForce package;
      services.journald.audit = true;
      environment.systemPackages = [pkgs.keyutils pkgs.jq];
      users.users = {
        alice = {
          isNormalUser = true;
          createHome = false;
          password = "x";
        };
        bob = {
          isNormalUser = true;
          password = "x";
        };
        carol = {
          isNormalUser = true;
          password = "x";
        };
      };
      environment.etc = {
        "pam-env.conf".text = ''
          FROM_CONF DEFAULT=''${HOME} OVERRIDE=@{PAM_USER}
          HOME_OF_PAM DEFAULT=@{HOME}
          TERMINAL DEFAULT="none" OVERRIDE=@{PAM_TTY}
        '';
        "pam-environment".text = ''
          export FROM_FILE="a b"
        '';
        "pam-limits.conf".text = ''
          * soft nofile 1234
          alice hard nproc 4321
          @users - core 5
          alice - priority 3
          bob -
        '';
        "pam-skel/file".text = "from the skeleton\n";
        "pam-script" = {
          mode = "0755";
          text = ''
            #!${pkgs.runtimeShell}
            echo "script: $PAM_TYPE $PAM_SERVICE $PAM_USER ''${PAM_TTY:-no terminal}" | ${pkgs.util-linux}/bin/logger -t pam-script
          '';
        };
      };
      security.pam.services = {
        common.text = "session required ${modules}/pam_umask.so umask=027\n";
        # `done` ends only the substack.
        optional.text = ''
          session sufficient pam_permit.so
          session required pam_deny.so
        '';
        full = full "session required ${modules}/pam_unix.so";
        logind = full ''
          session required ${modules}/pam_unix.so
          session required ${package}/lib/security/pam_systemd.so debug
        '';
        # A module that calls dlopen("libpam.so.0"), from upstream's sources in C.
        upstream = full "session required ${pkgs.systemd}/lib/security/pam_systemd.so debug";
        warn.text = ''
          account required ${modules}/pam_warn.so
          account required ${modules}/pam_permit.so
          session required ${modules}/pam_warn.so
          session [default=1] ${modules}/pam_debug.so open_session=ignore close_session=success
          session required ${modules}/pam_deny.so
          session required ${modules}/pam_permit.so
        '';
        denied.text = "account required ${modules}/pam_deny.so\nsession required ${modules}/pam_permit.so\n";
        denied-session.text = "account required ${modules}/pam_permit.so\nsession required ${modules}/pam_deny.so\n";
        missing.text = "account required ${modules}/pam_permit.so\nsession required ${modules}/pam_missing.so\n";
        missing-optional.text = "account required ${modules}/pam_permit.so\n-session optional ${modules}/pam_missing.so\nsession required ${modules}/pam_permit.so\n";
        nonsense.text = "account required ${modules}/pam_permit.so\nsession sometimes ${modules}/pam_permit.so\n";
        unfinished.text = "account required ${modules}/pam_permit.so\nsession required ${modules}/pam_permit.so \\";
        jump.text = "account required ${modules}/pam_permit.so\nsession [success=5] ${modules}/pam_permit.so\n";
      };
      systemd.services = let
        service = user: pam: {
          path = with pkgs; [gawk gnugrep keyutils];
          serviceConfig = {
            User = user;
            PAMName = pam;
            ExecStart = script;
            RemainAfterExit = true;
            # The scope of a session has the output otherwise.
            SyslogIdentifier = "show";
            Type = "oneshot";
          };
        };
      in
        lib.genAttrs ["full" "logind" "upstream" "warn" "denied" "denied-session" "missing" "missing-optional" "nonsense" "unfinished" "jump" "none"] (service "alice")
        // {
          root = service "root" "full";
          expired = service "bob" "full";
          aged = service "carol" "full";
          terminal =
            lib.recursiveUpdate (service "alice" "logind")
            {
              serviceConfig = {
                TTYPath = "/dev/tty7";
                StandardInput = "tty";
                StandardOutput = "journal";
              };
            };
        };
    };

    testScript = ''
      import json
      import re

      report = []

      def say(text):
          report.append(text)
          machine.log(text)

      def show(unit, *properties):
          return [machine.succeed(f"systemctl show -P {p} {unit}").strip() for p in properties]

      def plain(text):
          "Without what is different each time."
          text = re.sub(r"/nix/store/[a-z0-9]{32}-(systemd|oxidized-systemd)-[0-9.]+/", "SYSTEMD/", text)
          text = re.sub(r"\b(pid|ses|session|audit)=\S+", r"\1=N", text)
          text = re.sub(r"\b(session |session-)c?\d+\b", r"\1N", text)
          text = re.sub(r"\(system-bus-pam-systemd-\d+\)", "(system-bus-pam-systemd-N)", text)
          return re.sub(r"ID=\d+", "ID=N", text)

      def journal(unit, since):
          "What the unit has written, what was logged about it for authpriv, and to audit."
          machine.succeed("journalctl --sync")
          cursor = f"--after-cursor='{since}'"
          lines = []
          for entry in machine.succeed(f"journalctl -b {cursor} -o json --no-pager").splitlines():
              e = json.loads(entry)
              message = str(e.get("MESSAGE"))
              if e.get("_TRANSPORT") == "audit" and "op=PAM:" in message:
                  lines.append(("audit", message))
              elif e.get("SYSLOG_FACILITY") == "10":
                  name = str(e.get("SYSLOG_IDENTIFIER"))
                  lines.append((f"auth {e['PRIORITY']}", ("" if "executor" in name or "sd-pam" in name or name.endswith("-show)") else name + ": ") + message))
              elif e.get("SYSLOG_IDENTIFIER") == "pam-script":
                  lines.append(("script", message))
              elif e.get("SYSLOG_IDENTIFIER") == "show":
                  lines.append(("out", message))
          return [f"  {kind}: {plain(text)}" for kind, text in lines]

      def run(unit, good=True):
          cursor = json.loads(machine.succeed("journalctl -b -n 1 -o json"))["__CURSOR"]
          status, _ = machine.execute(f"systemctl start {unit}")
          say(f"== {unit}: {show(unit, 'Result', 'ExecMainStatus')}")
          assert (status == 0) == good, "\n".join(journal(unit, cursor))
          machine.execute(f"systemctl stop {unit}")
          machine.execute(f"systemctl reset-failed {unit}")
          machine.sleep(1)
          lines = journal(unit, cursor)
          for line in lines:
              say(line)
          return "\n".join(lines)

      machine.wait_for_unit("multi-user.target")
      machine.wait_for_unit("systemd-logind.service")
      machine.succeed("rm -rf /home/alice")
      # Account expired, and a password that is older than allowed.
      machine.succeed("chage -E 1 bob", "chage -d 1 -M 10 -I -1 carol")

      with subtest("A whole session"):
          out = run("full")
          for text in ["umask 0027", "FROM_CONF=alice", "FROM_FILE=a b", "HOME_OF_PAM=/home/alice", "TERMINAL=none", "login UID 1000"]:
              assert text in out, text
          for text in ["pam_unix(full:session): session opened for user alice(uid=1000)", "pam_unix(full:session): session closed for user alice"]:
              assert text in out, text
          for text in ["open_session full alice", "close_session full alice"]:
              assert text in out, text
          assert machine.succeed("cat /home/alice/file") == "from the skeleton\n"
          run("root")

      with subtest("With logind"):
          out = run("logind")
          assert "session set" in out and "XDG_RUNTIME_DIR=/run/user/1000" in out, out
          run("terminal")
          assert "session set" in run("upstream")

      with subtest("Stacks that say no"):
          for unit in ["denied", "denied-session", "missing", "nonsense", "unfinished", "jump"]:
              run(unit, good=False)
              # EXIT_PAM
              machine.execute(f"systemctl start {unit}")
              assert show(unit, "Result", "ExecMainStatus") == ["exit-code", "224"], show(unit, "Result", "ExecMainStatus")
          run("missing-optional")
          run("warn")

      with subtest("Accounts"):
          assert "has expired" in run("expired", good=False)
          run("aged", good=False)
          machine.succeed("echo Closed. >/run/closed")
          run("full", good=False)
          run("root")
          machine.succeed("rm /run/closed")

      with subtest("A service that has no file gets the one for others"):
          run("none", good=False)

      with subtest("The manager of a user"):
          cursor = json.loads(machine.succeed("journalctl -b -n 1 -o json"))["__CURSOR"]
          machine.succeed("systemctl start user@1000")
          machine.succeed("systemctl is-active user@1000")
          say(f"processes: {machine.succeed('ps --no-headers -o comm,user -u alice | sort | uniq')}")
          machine.succeed("systemctl stop user@1000")
          for line in journal("user@1000", cursor):
              say(line)

      machine.succeed("true")
      with open(machine.out_dir / "report.txt", "w") as f:
          f.write("\n".join(report) + "\n")
    '';
  }
