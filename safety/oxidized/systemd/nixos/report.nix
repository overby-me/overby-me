# Where systemd-report sends a report to besides a web server: services whose sockets are in /run/systemd/report.upload/. With another
# systemd in `package` it shows that the test is right about what upstream does.
{
  pkgs,
  package,
}:
pkgs.testers.nixosTest {
  name = "oxidized-systemd-report";

  nodes.machine = {
    lib,
    pkgs,
    ...
  }: let
    # Keeps what it is asked and answers with what its name stands for.
    uploader = pkgs.writers.writePython3 "uploader" {} ''
      import json
      import sys
      import time

      answer = {
          "good": {"parameters": {"stored": True}},
          "full": {"error": "org.example.Full", "parameters": {"free": 0}},
          "denied": {"error": "org.varlink.service.PermissionDenied"},
      }
      name = sys.argv[1]
      request = sys.stdin.buffer.read1(1 << 20)
      while not request.endswith(b"\0"):
          request += sys.stdin.buffer.read1(1 << 20)
      with open(f"/run/got-{name}", "wb") as f:
          f.write(request[:-1])
      if name == "slow":
          time.sleep(1000)
      sys.stdout.write(json.dumps(answer[name]) + "\0")
    '';
    names = ["good" "full" "denied" "slow"];
  in {
    systemd.package = lib.mkForce package;
    systemd.additionalUpstreamSystemUnits = [
      "systemd-report-basic.socket"
      "systemd-report-basic@.service"
      "systemd-report-sign-plain.socket"
      "systemd-report-sign-plain@.service"
    ];
    systemd.sockets = lib.genAttrs (map (name: "uploader-${name}") names) (unit: {
      listenStreams = ["/run/targets/${lib.removePrefix "uploader-" unit}"];
      wantedBy = ["sockets.target"];
      socketConfig.Accept = true;
    });
    systemd.services = lib.genAttrs (map (name: "uploader-${name}@") names) (unit: {
      serviceConfig = {
        ExecStart = "${uploader} ${lib.removeSuffix "@" (lib.removePrefix "uploader-" unit)}";
        StandardInput = "socket";
        StandardError = "journal";
      };
    });
  };

  testScript = ''
    import base64
    import hashlib
    import json

    machine.wait_for_unit("multi-user.target")
    machine.succeed("systemctl start systemd-report-basic.socket systemd-report-sign-plain.socket; mkdir -p /run/systemd/report.upload")


    def upload(names, options="", fails=False):
        machine.succeed("rm -f /run/systemd/report.upload/* /run/got-*")
        for name in names:
            machine.succeed(f"ln -s /run/targets/{name} /run/systemd/report.upload/")
        run = machine.fail if fails else machine.succeed
        return run(f"${package}/lib/systemd/systemd-report upload {options} io.systemd.Basic.Architecture 2>&1")


    def got(name):
        request = json.loads(machine.succeed(f"cat /run/got-{name}"))
        assert request["method"] == "io.systemd.Report.Uploader.Upload", request
        return request["parameters"]


    def check_report(report):
        assert report["mediaType"] == "application/vnd.io.systemd.report", report
        assert report["metrics"] == [{"name": "io.systemd.Basic.Architecture", "value": "x86-64"}], report


    TAKEN = ["Upload via Varlink was successful; reply: ", '{"stored":true}']
    FULL = ["Upload via Varlink failed: org.example.Full", '{"free":0}']
    DENIED = ["Upload via Varlink failed: org.varlink.service.PermissionDenied"]


    def check(out, *lines):
        assert set(sum(lines, [])) <= set(out.splitlines()), out


    with subtest("Nobody to send it to"):
        check(upload([], fails=True), ["No upload mechanism found via /run/systemd/report.upload."])
        machine.succeed("rmdir /run/systemd/report.upload")
        out = machine.fail("${package}/lib/systemd/systemd-report upload io.systemd.Basic.Architecture 2>&1")
        check(out, ["Failed to execute upload via /run/systemd/report.upload: No such file or directory"])
        machine.succeed("mkdir /run/systemd/report.upload")

    with subtest("One that takes it"):
        check(upload(["good"]), TAKEN)
        check_report(got("good")["report"])

    with subtest("With a signature"):
        check(upload(["good"], "--sign=require-one"), TAKEN)
        signed, signature = [part for part in base64.b64decode(got("good")["reportData"]).split(b"\x1e") if part]
        check_report(json.loads(signed))
        assert json.loads(signature)["sha256"] in [hashlib.sha256(data).hexdigest() for data in [signed, b"\x1e" + signed]], signature

    with subtest("Some that do not"):
        check(upload(["full"], fails=True), FULL)
        check(upload(["denied"], fails=True), DENIED)
        check(upload(["good", "full", "denied"], fails=True), TAKEN, FULL, DENIED)
        for name in ["good", "full", "denied"]:
            check_report(got(name)["report"])
        out = upload(["good", "slow"], "--network-timeout=3s", fails=True)
        assert "Upload via Varlink failed: io.systemd.TimedOut" in out and '{"stored":true}' in out, out
  '';
}
