# Questions to somebody at a keyboard: of systemd-cryptenroll and systemd-cryptsetup for a PIN, of systemd-firstboot for the password of
# root, and of polkit. The agents that ask for services: on two consoles at once, on the splash screen of Plymouth, and the one that
# only tells those who are logged in. With another systemd in `package` it shows that the test is right about what upstream does.
{
  pkgs,
  package,
}:
pkgs.testers.nixosTest {
  name = "oxidized-systemd-terminal";

  nodes.machine = {
    lib,
    pkgs,
    ...
  }: {
    systemd.package = lib.mkForce package;

    virtualisation.emptyDiskImages = [128];
    virtualisation.tpm.enable = true;
    users.users.alice = {
      isNormalUser = true;
      extraGroups = ["wheel"];
      password = "wonderland";
    };
    security.polkit.enable = true;
    boot.plymouth.enable = true;
    environment.systemPackages = [pkgs.cryptsetup];

    systemd.services = {
      # Root is at the first terminal, and nobody at the others.
      "getty@tty1" = {
        overrideStrategy = "asDropin";
        serviceConfig.ExecStart = ["" "@${pkgs.util-linux}/bin/agetty agetty --login-program ${pkgs.shadow}/bin/login --autologin root --noclear %I $TERM"];
      };
      lights = {
        serviceConfig.Type = "oneshot";
        serviceConfig.RemainAfterExit = true;
        script = "true";
      };
    };
  };

  testScript = ''
    import time


    def screen(tty, *needles):
        """What stands on a terminal, when all of these are there."""
        columns = int(machine.succeed(f"stty -F /dev/tty{tty} size").split()[1])
        text = ""
        for _ in range(150):
            cells = machine.succeed(f"iconv -f UTF-32LE /dev/vcsu{tty}")
            text = "\n".join(cells[i : i + columns].rstrip() for i in range(0, len(cells), columns)).rstrip()
            if all(n in text for n in needles):
                return text
            time.sleep(0.2)
        raise Exception(f"{text}\nhas not all of {needles}")


    def enter(tty, command):
        """Types it into the shell on this terminal, from which everything that was there is gone."""
        machine.succeed(f"chvt {tty}; printf '\\033[H\\033[2J' >/dev/tty{tty}")
        machine.send_chars(f"{command}; echo \"[status $?]\"\n")


    def ask(question):
        machine.succeed(f"systemd-run --unit=ask --collect -E PATH -p Type=oneshot --no-block sh -c 'systemd-ask-password --no-tty --timeout=60 \"{question}\" >/run/answer'")


    def answered(answer):
        machine.wait_until_succeeds(f"test \"$(cat /run/answer)\" = '{answer}'")
        machine.succeed("rm /run/answer")


    machine.wait_for_unit("multi-user.target")
    screen("1", "[root@machine:~]#")

    with subtest("Enroll a TPM with a PIN"):
        machine.succeed("echo -n supersecret | cryptsetup luksFormat -q --pbkdf-force-iterations=1000 --pbkdf=pbkdf2 /dev/vdb -")
        enter("1", "systemd-cryptenroll --tpm2-device=auto --tpm2-with-pin=yes /dev/vdb")
        screen("1", "Please enter current passphrase for disk /dev/vdb:", "(press TAB for no echo)")
        machine.send_chars("super")
        screen("1", "disk /dev/vdb: •••••")
        machine.send_chars("secret\n")
        screen("1", "Please enter TPM2 PIN:")
        # Tab hides how many there are.
        machine.send_key("tab")
        screen("1", "Please enter TPM2 PIN: (no echo)")
        machine.send_chars("1234\n")
        screen("1", "Please enter TPM2 PIN (repeat):")
        machine.send_chars("9999\n")
        screen("1", "PINs didn't match, please try again!")
        machine.send_chars("1234\n")
        time.sleep(1)
        machine.send_chars("1234\n")
        screen("1", "New TPM2 token enrolled as key slot 1.", "[status 0]")

    with subtest("Unlock with the PIN"):
        enter("1", "systemd-cryptsetup attach secret /dev/vdb - tpm2-device=auto")
        screen("1", "Please enter LUKS2 token PIN:")
        machine.send_chars("9999\n")
        screen("1", "token PIN: ••••", "Bad password.", "token PIN: (press TAB for no echo)")
        machine.send_chars("1234\n")
        screen("1", "[status 0]")
        machine.succeed("systemd-cryptsetup detach secret")

    with subtest("The first boot"):
        machine.succeed("mkdir -p /run/image/etc /run/image/bin; touch /run/image/bin/sh; chmod +x /run/image/bin/sh")
        enter("1", "systemd-firstboot --root=/run/image --prompt-hostname --prompt-root-password --prompt-root-shell")
        screen("1", "Please configure the system!")
        machine.send_chars("rabbit-hole\n")
        screen("1", "/etc/hostname written.", "Please enter the new root shell (empty to skip):")
        machine.send_chars("/bin/sh\n")
        screen("1", "Please enter the new root password (empty to skip):")
        machine.send_chars("curiouser\n")
        screen("1", "Please enter the new root password again:")
        machine.send_chars("different\n")
        screen("1", "Entered passwords did not match, please try again.")
        machine.send_chars("curiouser\n")
        time.sleep(1)
        machine.send_chars("curiouser\n")
        screen("1", "[status 0]")
        assert machine.succeed("cat /run/image/etc/hostname") == "rabbit-hole\n"
        machine.succeed("grep '^root:x:0:0:.*:/bin/sh$' /run/image/etc/passwd")
        shadow = machine.succeed("cat /run/image/etc/shadow").split(":")[1]
        assert machine.succeed(f"perl -e 'print crypt(\"curiouser\", shift)' '{shadow}'") == shadow

    with subtest("Two consoles ask at the same time"):
        # As early in the boot. Later it is the turn of the next agent, which ends this one.
        machine.succeed("systemctl stop getty@tty1 systemd-ask-password-wall.path systemd-ask-password-wall.service; chvt 1; systemctl start systemd-ask-password-console.path")
        ask("Door code?")
        screen("1", "Door code?")
        machine.wait_for_console_text("Door code\\?")
        machine.send_console("4711\n")
        answered("4711")
        ask("Which floor?")
        screen("1", "Which floor?")
        machine.wait_for_console_text("Which floor\\?")
        machine.send_chars("seventh\n")
        answered("seventh")
        machine.succeed("systemctl stop systemd-ask-password-console.path systemd-ask-password-console.service; systemctl start getty@tty1")

    with subtest("Those who are logged in are told"):
        machine.succeed("chvt 2")
        screen("2", "login:")
        machine.send_chars("alice\n")
        screen("2", "Password:")
        machine.send_chars("wonderland\n")
        screen("2", "[alice@machine:~]$")
        machine.succeed("systemctl start systemd-ask-password-wall.path")
        ask("Which tea?")
        screen("2", "Password entry required for 'Which tea?' (PID ", "Please enter password with the systemd-tty-ask-password-agent tool.")
        machine.succeed("systemd-tty-ask-password-agent --list | grep \"'Which tea?' (PID \"")
        # Not everybody may answer.
        enter("2", "systemd-tty-ask-password-agent")
        screen("2", "Not querying 'Which tea?' (PID ", "), lacking privileges.", "[status 0]")
        enter("1", "systemd-tty-ask-password-agent")
        screen("1", "Which tea?")
        machine.send_chars("Darjeeling\n")
        answered("Darjeeling")

    with subtest("On a splash screen"):
        machine.succeed("systemctl stop systemd-ask-password-wall.path systemd-ask-password-wall.service; plymouthd --mode=boot --tty=/dev/tty5 --pid-file=/run/plymouth/pid; plymouth show-splash")
        machine.succeed("systemctl start systemd-ask-password-plymouth.path")
        ask("Drink me?")
        machine.wait_until_succeeds("systemctl is-active systemd-ask-password-plymouth.service")
        time.sleep(2)
        machine.screenshot("plymouth")
        machine.send_chars("yes\n")
        answered("yes")
        machine.succeed("plymouth quit; chvt 2")

    with subtest("polkit asks a user"):
        machine.succeed("systemctl start lights")
        enter("2", "systemctl restart lights")
        screen("2", "Authentication is required to restart 'lights.service'.", "Authenticating as: ", "Password:")
        before = machine.succeed("systemctl show -P InvocationID lights")
        machine.send_chars("wonderland\n")
        screen("2", "AUTHENTICATION COMPLETE", "[status 0]")
        assert machine.succeed("systemctl show -P InvocationID lights") != before
        enter("2", "systemctl stop lights")
        screen("2", "Password:")
        machine.send_chars("looking-glass\n")
        screen("2", "AUTHENTICATION FAILED", "Failed to stop lights.service: Access denied", "[status 4]")
        machine.succeed("systemctl is-active lights")
        enter("2", "systemctl stop --no-ask-password lights")
        screen("2", "requires interactive authentication", "[status 1]")
        enter("2", "hostnamectl --transient hostname teapot")
        screen("2", "Authentication is required to set the local hostname.", "Password:")
        machine.send_chars("wonderland\n")
        screen("2", "[status 0]")
        enter("2", "run0 id -un")
        screen("2", "Password:")
        machine.send_chars("wonderland\n")
        screen("2", "root", "[status 0]")
  '';
}
