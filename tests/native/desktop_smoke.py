"""One private StatusNotifierWatcher for the Rust production lifecycle."""
import os
from pathlib import Path
import subprocess
import sys
import time

import dbus
import dbus.service
from dbus.mainloop.glib import DBusGMainLoop
from gi.repository import GLib

WATCHER = "org.kde.StatusNotifierWatcher"
root = Path(os.environ["TALK_TEST_ROOT"])
assert root.parent == Path("/tmp") and root.name.startswith("talk-private-bus.")
assert os.environ["DBUS_SESSION_BUS_ADDRESS"].split(",")[0] == f"unix:path={root}/run/bus"
assert os.environ["XDG_RUNTIME_DIR"] == f"{root}/run" and os.environ["WAYLAND_DISPLAY"] == "talk-test"


class Watcher(dbus.service.Object):
    service = ""

    @dbus.service.method(WATCHER, in_signature="s", sender_keyword="sender")
    def RegisterStatusNotifierItem(self, name, sender):
        self.service = sender if name.startswith("/") else name
        self.StatusNotifierItemRegistered(self.service)

    @dbus.service.signal(WATCHER, signature="s")
    def StatusNotifierItemRegistered(self, name):
        pass

    @dbus.service.method("org.freedesktop.DBus.Properties", in_signature="ss", out_signature="v")
    def Get(self, interface, prop):
        assert interface == WATCHER
        if prop == "IsStatusNotifierHostRegistered":
            return dbus.Boolean(True)
        if prop == "RegisteredStatusNotifierItems":
            return dbus.Array([self.service] if self.service else [], signature="s")
        raise dbus.exceptions.DBusException("unknown property")


def clipboard_ready():
    # Wayland publishes the single copy independently of the tray update.
    paste = subprocess.run(["wl-paste", "-n"], capture_output=True, timeout=2)
    if paste.returncode == 1 and not paste.stdout and paste.stderr.strip() == b"Nothing is copied":
        return False
    paste.check_returncode()
    assert paste.stdout == "Talk synthetic ✓".encode()
    return True


DBusGMainLoop(set_as_default=True)
bus = dbus.SessionBus()
watcher = Watcher(bus, "/StatusNotifierWatcher")
assert bus.request_name(WATCHER) == 1
context = GLib.MainContext.default()
process = subprocess.Popen([sys.argv[1]])
deadline = time.monotonic() + 8
try:
    released = False
    while process.poll() is None:
        if time.monotonic() >= deadline:
            raise TimeoutError(f"desktop smoke: registered={bool(watcher.service)}, released={released}")
        context.iteration(False)
        if (root / "copy").exists() and not (root / "verified").exists():
            item = bus.get_object(watcher.service, "/StatusNotifierItem", introspect=False)
            props = dbus.Interface(item, "org.freedesktop.DBus.Properties")
            tooltip = props.Get("org.kde.StatusNotifierItem", "ToolTip", timeout=1)
            if "7 unread messages" in tooltip and clipboard_ready():
                (root / "verified").touch()
        elif (root / "hidden").exists() and not released:
            bus.release_name(WATCHER)
            released = True
        time.sleep(0.005)
    assert process.returncode == 0 and released and (root / "revealed").exists()
finally:
    if process.poll() is None:
        process.kill()
        process.wait()
print("native-smoke: private tray, clipboard, close and reveal passed")
