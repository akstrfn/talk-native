"""Bundle the runtime dependencies of Talk's selected MinGW GStreamer plugins."""
from pathlib import Path
import re
import shutil
import subprocess
import sys

sdk, package = map(Path, sys.argv[1:])
bin_dir = package / "bin"
plugins = Path("lib/gstreamer-1.0")
(package / plugins).mkdir(parents=True, exist_ok=True)
names = {line.split()[0] for line in Path("crates/talk-desktop/media-elements.txt").read_text().splitlines()}
names -= {"pipewire", "alsa", "video4linux2"}
names.update({"mediafoundation", "wasapi2", "d3d11", "winscreencap"})

# Keep the plugin scanner alongside the application so its DLL search
# starts in the same private bin directory, even at Windows sign-in.
scanner = sdk / "libexec/gstreamer-1.0/gst-plugin-scanner.exe"
shutil.copy2(scanner, bin_dir)
for name in sorted(names):
    shutil.copy2(sdk / plugins / f"libgst{name}.dll", package / plugins)

# Fail on a new external runtime unless it ships with the SDK or is a
# Windows component. Media Foundation requires the Media Feature Pack on N.
system = set("""
advapi32 avrt bcrypt bcryptprimitives combase comctl32 comdlg32 crypt32
d2d1 d3d9 d3d11 dnsapi dwmapi dwrite dxgi gdi32 imm32 iphlpapi kernel32
mf mfplat mfreadwrite mmdevapi msvcrt ntdll ole32 oleaut32 opengl32 secur32
shell32 shlwapi ucrtbase uiautomationcore user32 uxtheme winmm ws2_32
""".split())
dlls = {file.name.lower(): file for file in (sdk / "bin").glob("*.dll")}
pending = list(bin_dir.glob("*.exe")) + list((package / plugins).glob("*.dll"))
copied = set()
while pending:
    binary = pending.pop()
    imports = subprocess.check_output(["x86_64-w64-mingw32-objdump", "-p", binary])
    for entry in re.findall(rb"DLL Name:\s*(\S+)", imports):
        name = entry.decode("ascii").lower()
        if name in copied:
            continue
        if name not in dlls:
            if name.removesuffix(".dll") in system or name.startswith("api-ms-win-"):
                continue
            raise SystemExit(f"Unresolved dependency {name} of {binary.name}")
        copied.add(name)
        pending.append(Path(shutil.copy2(dlls[name], bin_dir)))

if "libgstreamer-1.0-0.dll" not in copied:
    raise SystemExit("GStreamer runtime missing")
notices = package / "licenses/gstreamer"
shutil.copytree(sdk / "share/licenses", notices)
shutil.copy2(sdk / "share/versions.txt", notices)
print(f"Bundled {len(names)} plugins and {len(copied)} runtime DLLs")
