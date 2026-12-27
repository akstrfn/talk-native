"""Reject local build paths and missing license files before packaging."""
import os
from pathlib import Path
import sys

binary, licenses = map(Path, sys.argv[1:])
root = Path(__file__).resolve().parents[1]
required = ["THIRD-PARTY.txt", "LicenseRef-Slint-Royalty-free-2.0.md"]
if binary.suffix in (".exe", ".so"):
    # Keep the redistributable SDK and the corresponding source mirror in sync.
    sdk = licenses / "gstreamer"
    versions = set((sdk / "versions.txt").read_text(encoding="utf-8").splitlines())
    if not {"gstreamer-1.0 1.28.10", "ffmpeg 7.1"} <= versions:
        raise SystemExit("Media SDK differs from the release source bundle")
    required.extend(["gstreamer/gstreamer-1.0/LGPL-2.0-or-later.txt",
                     "gstreamer/ffmpeg/LGPL-2.1-or-later.txt"])
    (sdk / "SOURCES.txt").write_text(
        "This application uses GStreamer and FFmpeg under their respective LGPL terms.\n"
        "See cerbero-1.28.10.tar.xz for sources and cerbero-recipes-1.28.10.tar.gz for recipes and patches.\n"
        "https://gstreamer.freedesktop.org/data/pkg/src/1.28.10/cerbero-1.28.10.tar.xz\n"
        "https://gitlab.freedesktop.org/gstreamer/cerbero/-/archive/1.28.10/cerbero-1.28.10.tar.gz\n"
        "See docs/release.md in the application source for rebuild instructions.\n",
        encoding="utf-8",
    )
for name in required:
    if not (licenses / name).stat().st_size:
        raise SystemExit(f"Empty {name}")
data = binary.read_bytes()
for path in {root, Path.home(), Path(os.environ["CARGO_TARGET_DIR"]),
             Path(os.environ.get("CARGO_HOME", Path.home() / ".cargo"))}:
    if path == Path("/") or not path.is_absolute():
        continue
    for fmt in ("utf-8", "utf-16le"):
        if (str(path) + "/").encode(fmt) in data:
            raise SystemExit(f"Local build path in {binary.name}. Check compiler path remapping.")
print(f"{binary.name}: verified third-party notices and build paths")
