"""Verify the shipped ELF files against the declared Android API floor."""
from pathlib import Path
import re
import subprocess
import sys

llvm, libs = map(Path, sys.argv[1:3])
target = sys.argv[3]
stubs = llvm.parent / "sysroot/usr/lib" / target / "28"
shipped = {p.name: p for p in libs.glob("*.so")}
symbols = set()
imports = set()
needed = set()


def inspect(tool, *args):
    return subprocess.check_output([llvm / tool, *args], text=True)


def collect(path, check):
    for line in inspect("llvm-nm", "-D", "-P", path).splitlines():
        name, kind, *_ = line.split()
        name = name.split("@")[0]
        if kind == "U":
            if check:
                imports.add(name)
        elif kind not in ("w", "v"):
            symbols.add(name)


for lib in shipped.values():
    elf = inspect("llvm-readelf", "-W", "-l", "-d", lib)
    alignment = [int(line.split()[-1], 0) for line in elf.splitlines() if line.strip().startswith("LOAD ")]
    if not alignment or min(alignment) < 16384:
        raise SystemExit(f"{lib.name} lacks 16 KiB page alignment")
    needed.update(re.findall(r"\(NEEDED\).*?\[(.*?)\]", elf))
    collect(lib, True)

if "libgstreamer_android.so" not in needed or "ANativeActivity_onCreate" not in symbols:
    raise SystemExit("Missing native media or Android entry point")
for name in sorted(needed - shipped.keys()):
    stub = stubs / name
    if not stub.is_file():
        raise SystemExit(f"{name} missing from package and API 28")
    collect(stub, False)
if missing := imports - symbols:
    raise SystemExit(f"Unresolved strong imports on API 28: {', '.join(sorted(missing))}")
print(f"Verified {len(shipped)} ELF files, {len(imports)} imports on API 28 and 16 KiB alignment")
