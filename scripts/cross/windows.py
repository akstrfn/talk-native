"""Package check on a private Xwayland display with synthetic audio."""
import contextlib
import http.client
import os
from pathlib import Path
import re
import secrets
import select
import shutil
import socket
import struct
import subprocess
import time

root = Path(os.environ["TALK_TEST_ROOT"])
work = Path(os.environ["TALK_SMOKE"])
run = root / "run"
assert re.fullmatch(r"/tmp/talk-offscreen\.\w{8}", str(root))
assert Path.home() == root / "home" and not os.getenv("DISPLAY") and not os.getenv("WAYLAND_DISPLAY")
assert (run / "bus").is_socket() and not Path("/dev/snd").exists() and not Path("/run/user").exists()
assert os.environ["DBUS_SESSION_BUS_ADDRESS"].startswith("unix:path=" + str(run / "bus"))
assert socket.if_nameindex() == [(1, "lo")]


def until(condition, message, seconds=6):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        value = condition()
        if value:
            return value
        time.sleep(.08)
    raise RuntimeError(message)


@contextlib.contextmanager
def process(*args, **kwargs):
    with (root / (args[0] + ".log")).open("wb") as log:
        proc = subprocess.Popen(args, stdin=subprocess.DEVNULL, stdout=log, stderr=log, **kwargs)
        try:
            yield proc
        finally:
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(2)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()


@contextlib.contextmanager
def audio():
    os.environ.update(PIPEWIRE_RUNTIME_DIR=str(run), PULSE_RUNTIME_PATH=str(run / "pulse"),
                      PULSE_SERVER=f"unix:{run}/pulse/native")

    def pulse(*args):
        return subprocess.check_output(["pactl", *args], timeout=4).decode()

    with process("pipewire") as pw:
        until(lambda: (run / "pipewire-0").is_socket(), "No private PipeWire server")
        with process("pipewire-pulse") as pp, process("wireplumber") as wp:
            until(lambda: (run / "pulse/native").is_socket(), "No private audio socket")
            pulse("load-module", "module-null-sink", "sink_name=talk", "format=s16le", "rate=48000")
            until(lambda: "talk.monitor" in pulse("list", "short", "sources"), "No virtual speaker")
            pulse("load-module", "module-remap-source", "source_name=simulated", "master=talk.monitor")
            until(lambda: "simulated" in pulse("list", "short", "sources"), "No virtual microphone")
            pulse("set-default-sink", "talk")
            pulse("set-default-source", "simulated")
            assert all(p.poll() is None for p in (pw, pp, wp))
            yield


def field(value):
    return struct.pack(">H", len(value)) + value


@contextlib.contextmanager
def desktop():
    wl = "talk-wine"
    with process("kwin_wayland", "--virtual", "--socket", wl, "--width", "1400", "--height", "960",
                 "--scale", "1", "--no-global-shortcuts", "--no-lockscreen") as wm:
        until(lambda: (run / wl).is_socket(), "No virtual compositor")
        auth = root / "auth"
        auth.write_bytes(struct.pack(">H", 65535) + field(b"") + field(b"")
                         + field(b"MIT-MAGIC-COOKIE-1") + field(secrets.token_bytes(16)))
        r, w = os.pipe()
        with process("Xwayland", "-displayfd", str(w), "-auth", str(auth), "-nolisten", "tcp",
                     "-geometry", "1290x835", "-noreset", env=dict(os.environ, WAYLAND_DISPLAY=wl),
                     pass_fds=(w,)) as xs:
            os.close(w)
            # Xwayland can send the digits and newline in separate writes.
            # Closing the pipe after the digits can terminate the server.
            deadline = time.monotonic() + 5
            line = b""
            with os.fdopen(r, "rb", buffering=0) as display:
                while not line.endswith(b"\n"):
                    assert len(line) < 16
                    remaining = max(0, deadline - time.monotonic())
                    assert select.select([display], [], [], remaining)[0]
                    chunk = display.read(16 - len(line))
                    assert chunk
                    line += chunk
            number = line[:-1]
            assert number.isdigit() and xs.poll() is None and wm.poll() is None
            name = "/tmp/.X11-unix/X" + number.decode()
            for address in (name, "\0" + name):
                with socket.socket(socket.AF_UNIX) as check:
                    check.connect(address)
                    pid, uid, _ = struct.unpack("3i", check.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
                    assert pid == xs.pid and uid == os.getuid()
            os.environ.update(XAUTHORITY=str(auth), DISPLAY=":" + number.decode(), XDG_SESSION_TYPE="x11")
            yield


def invoke(*args, check=True):
    return subprocess.run(args, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                          timeout=25, check=check).stdout.decode(errors="replace").strip()


def event(label, count=1):
    until(lambda: (work / "events").read_text().splitlines().count(label) >= count,
          f"Missing event {label}", 15)


def fixture(name):
    conn = http.client.HTTPConnection("127.0.0.1", 17891, timeout=4)
    conn.request("POST", "/fixture/" + name)
    assert conn.getresponse().status == 200
    conn.close()


def find_window(title):
    result = until(lambda: invoke("xdotool", "search", "--onlyvisible", "--name", title, check=False),
                   f"No {title} window", 12)
    return result.splitlines()[-1]


def smoke():
    exe = work / "Talk/bin/nextcloud-talk-native.exe"
    invoke("wine", str(exe), "--help")
    drive = root / "wine/drive_c"
    shutil.copyfile(work / "opener.exe", drive / "opener.exe")
    for scheme in ("http", "https"):
        invoke("wine", "reg", "add", f"HKCR\\{scheme}\\shell\\open\\command", "/ve", "/d",
               r'"C:\opener.exe" "%1"', "/f")
    launcher = "Z:" + str(work / "Talk/Talk.cmd").replace("/", "\\")

    def start():
        subprocess.Popen(["wine", "cmd", "/c", launcher], cwd=drive, stdin=subprocess.DEVNULL,
                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        window = find_window("Talk Native")
        time.sleep(1)
        return window

    def click(x, y):
        invoke("xdotool", "windowfocus", window, "mousemove", "--window", window, str(x), str(y), "click", "1")

    def sign_in(url):
        click(495, 162)
        invoke("xdotool", "key", "ctrl+a")
        invoke("xdotool", "type", "--delay", "45", url)
        invoke("xdotool", "key", "Return")

    window = start()
    sign_in("https://127.0.0.1:17892")
    event("tls-rejected")
    time.sleep(.8)
    invoke("import", "-window", window, str(work / "tls-error.png"))
    sign_in("http://127.0.0.1:17891")
    event("opener")
    event("history")
    time.sleep(1)
    click(600, 680)
    invoke("xdotool", "key", "--delay", "110", "a", "b", "c", "d", "31", "shift+h", "31",
           "shift+l", "o", "c", "a", "l", "Return")
    event("posted")
    event("echo")
    invoke("wine", "taskkill", "/IM", exe.name, "/F")
    time.sleep(.8)
    window = start()
    event("history", 2)
    time.sleep(.8)

    (drive / "test.txt").write_bytes(b"synthetic upload")
    click(354, 688)
    picker = find_window("Choose a file")
    time.sleep(.5)
    invoke("xdotool", "windowfocus", picker)
    invoke("xdotool", "type", "--delay", "45", r"C:\test.txt")
    invoke("xdotool", "key", "Return")
    time.sleep(1)
    click(446, 390)
    event("file")
    event("share")
    time.sleep(1)
    click(1069, 686)
    time.sleep(3)
    click(417, 680)
    time.sleep(.8)
    click(1059, 680)
    event("voice-wave")
    event("share", 2)
    time.sleep(1)
    click(993, 36)
    time.sleep(3)
    # The private desktop has a virtual mic and no camera. No manual
    # camera toggle should be necessary to enable joining.
    click(370, 405)
    time.sleep(1.7)
    click(750, 454)
    event("join-3")
    time.sleep(2)

    # Switch from the system defaults to explicit WASAPI endpoints.
    # In the isolated prefix the third microphone entry is PulseAudio
    # input. Including render-loopback devices used to put a speaker here.
    click(586, 686)
    time.sleep(.6)
    click(778, 137)
    time.sleep(.6)
    invoke("import", "-window", window, str(work / "microphones.png"))
    click(603, 220)
    time.sleep(1)
    click(778, 185)
    time.sleep(.6)
    click(603, 306)
    time.sleep(1)
    click(762, 92)
    time.sleep(.6)

    def sharing():
        # The status strip sits above the call view only during a live share.
        shot = str(root / "call.png")
        invoke("import", "-window", window, shot)
        color = invoke("magick", shot, "-format", "%[hex:p{77,70}]", "info:").upper()
        assert re.fullmatch(r"[A-F0-9]{6,8}", color)
        return color.startswith("D8EDFF")

    def confirm(key):
        click(536, 685)
        confirm = find_window("Share screen")
        invoke("xdotool", "windowfocus", confirm, "key", *key)
        time.sleep(1)

    assert not sharing()
    confirm(["Return"])  # Cancel must be the default.
    assert not sharing()
    confirm(["Left", "Return"])
    until(sharing, "No live screen share")
    click(536, 685)
    until(lambda: not sharing(), "Share did not stop")
    click(664, 685)
    event("leave")
    event("deactivate")
    time.sleep(.8)
    fixture("ring")
    event("invited")
    incoming = until(lambda: next((w for w in invoke("xdotool", "search", "--onlyvisible",
                     "--name", "^Talk Native$", check=False).splitlines() if w != window), None),
                     "Missing invitation window")
    time.sleep(.5)
    invoke("xdotool", "windowfocus", incoming, "mousemove", "--window", incoming, "100", "235", "click", "1")
    event("decline")
    time.sleep(.7)

    # Exercise Shared items separately from inline previews. A video
    # should open the player here even if no thumbnail was requested.
    fixture("video")
    time.sleep(2)
    click(1045, 36)
    time.sleep(.5)
    click(1036, 94)
    time.sleep(.8)
    click(920, 289)  # First recent attachment below the category tabs.
    event("verify-video")
    event("video")

    def playing():
        # The synthetic testsrc2 clip has adjacent magenta and cyan bands.
        shot = str(work / "playing.png")
        invoke("import", "-window", window, shot)
        colors = invoke("magick", shot, "-format", "%[hex:p{647,311}] %[hex:p{740,311}]", "info:").upper()
        return all(re.fullmatch(r"[A-F0-9]{6,8}", rgb) and
                   all(abs(int(rgb[i:i+2], 16) - want) < 30 for i, want in zip((0, 2, 4), expected))
                   for rgb, expected in zip(colors.split(), ((255, 0, 255), (0, 255, 255)), strict=True))

    until(playing, "No video frame from Shared items")
    click(1040, 31)
    time.sleep(.4)
    click(1052, 42)
    time.sleep(.4)
    click(289, 687)
    time.sleep(.5)

    def scroll(direction):
        invoke("xdotool", "mousemove", "--window", window, "680", "460", "click", "--repeat",
               "10", "--delay", "100", str(direction))
        time.sleep(.5)

    def startup():
        return invoke("wine", "reg", "query", r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                      "/v", "NextcloudTalkNative", check=False)

    scroll(5)
    click(289, 370)
    until(lambda: 'nextcloud-talk-native.exe" --autostart' in startup(), "Startup was not registered")
    click(289, 398)  # Launch in background at login.
    time.sleep(1)
    invoke("wine", "taskkill", "/IM", exe.name, "/F")
    time.sleep(.8)
    subprocess.Popen(["wine", str(exe), "--autostart"], cwd=drive, stdin=subprocess.DEVNULL,
                     stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    event("history", 3)
    time.sleep(2.5)
    assert not invoke("xdotool", "search", "--onlyvisible", "--name", "Talk Native", check=False)
    # With no desktop tray manager, Wine displays a private icon at
    # the top left of our virtual display. It must restore the hidden app.
    invoke("xdotool", "mousemove", "12", "39", "click", "1")
    window = find_window("Talk Native")
    time.sleep(.7)
    click(289, 687)
    time.sleep(.5)
    scroll(5)
    click(289, 370)
    until(lambda: "NextcloudTalkNative" not in startup(), "Startup was not removed")
    scroll(4)
    click(761, 138)
    time.sleep(.5)
    click(763, 182)
    time.sleep(2)
    profile, = drive.glob("users/*/AppData/Local/NextcloudTalkNative/profile.conf")
    assert b"alice" not in profile.read_bytes()
    invoke("wine", "taskkill", "/IM", exe.name, "/F")
    time.sleep(.8)
    window = start()
    time.sleep(2)
    assert (work / "events").read_text().splitlines().count("authenticated") == 3


with audio(), desktop():
    os.environ.update(WINEPREFIX=str(root / "wine"), WINEDEBUG="-all",
                      WINEDLLOVERRIDES="mscoree,mshtml,winealsa.drv=", WINE_DISABLE_VULKAN_OPWR="1")
    try:
        smoke()
    except Exception:
        invoke("import", "-window", "root", str(work / "failure.png"), check=False)
        raise
    finally:
        invoke("wineserver", "-k", check=False)
