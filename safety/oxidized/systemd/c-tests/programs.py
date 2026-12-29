"""What Python programs do with libsystemd and libudev: buses, the journal, devices. The packages are those of nixpkgs."""

import os
import time

import pystemd.systemd1
import pyudev
import systemd.daemon
import systemd.id128
import systemd.journal
import systemd.login
from pystemd.dbuslib import DBus

# Methods, properties and signals over sd-bus.
with pystemd.systemd1.Manager() as manager:
    units = manager.Manager.ListUnits()
    assert any(unit[0] == b"NetworkManager.service" for unit in units), units
    assert manager.Manager.Version.startswith(b"262"), manager.Manager.Version
with pystemd.systemd1.Unit(b"NetworkManager.service") as unit:
    assert unit.Unit.ActiveState == b"active"
    assert unit.Service.MainPID > 0
    assert unit.Service.GetProcesses()

name = b"oxidized-test.service"
command = [b"/run/current-system/sw/bin/sh", b"-c", b"echo from a transient unit"]
with DBus() as bus, pystemd.systemd1.Manager(bus=bus) as manager:
    properties = {b"Description": b"of a program", b"ExecStart": [(command[0], command, False)], b"Type": b"oneshot"}
    manager.Manager.StartTransientUnit(name, b"replace", properties)

# Sending to the journal, and reading it.
mark = systemd.id128.randomize().hex
systemd.journal.send("sent by a test", MARK=mark, NUMBER=str(42), BINARY=b"\xff\x00\xfe")
reader = systemd.journal.Reader()
reader.this_boot()
reader.add_match(MARK=mark)
for _ in range(100):
    entry = reader.get_next()
    if entry:
        break
    reader.wait(0.1)
assert entry["MESSAGE"] == "sent by a test" and entry["_PID"] == os.getpid(), entry
assert entry["BINARY"] == b"\xff\x00\xfe", entry

reader.flush_matches()
reader.add_match(_SYSTEMD_UNIT=name.decode())
deadline = time.monotonic() + 30
while not (entry := reader.get_next()) and time.monotonic() < deadline:
    reader.wait(0.1)
assert entry["MESSAGE"] == "from a transient unit", entry

assert systemd.daemon.booted()
assert "alice" in [__import__("pwd").getpwuid(uid).pw_name for uid in systemd.login.uids()]
monitor = systemd.login.Monitor("session")
assert monitor.fileno() > 0 and monitor.get_timeout_ms() == -1

# Devices, and an event of one.
context = pyudev.Context()
disks = [device.device_node for device in context.list_devices(subsystem="block", DEVTYPE="disk")]
assert "/dev/vda" in disks, disks
events = pyudev.Monitor.from_netlink(context)
events.filter_by("block")
events.start()
device = pyudev.Devices.from_device_file(context, "/dev/vda")
assert device.properties["MAJOR"] and device.attributes.asint("size") > 0
with open(f"{device.sys_path}/uevent", "w") as uevent:
    uevent.write("change")
event = events.poll(timeout=30)
assert event is not None and event.action == "change" and event == device, event

print("Python programs: fine")
