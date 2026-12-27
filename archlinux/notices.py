"""Write third-party notices from locked Cargo metadata."""
import json
from pathlib import Path
import re
import shutil
import subprocess
import sys

repo = Path(__file__).resolve().parents[1]
destination = Path(sys.argv[1])
destination.mkdir(parents=True, exist_ok=True)
packages = json.load(sys.stdin)["packages"]
supplement = Path(__file__).with_name("NOTICE").read_text(encoding="utf-8")
slint, = [pkg for pkg in packages if pkg["name"] == "slint"]
licenses = Path(slint["manifest_path"]).parent / "LICENSES"
royalty_free = "LicenseRef-Slint-Royalty-free-2.0"
for name in ("GPL-3.0-only.txt", royalty_free + ".md", "LicenseRef-Slint-Software-3.0.md"):
    shutil.copyfile(licenses / name, destination / name)

# rustup and Arch install the standard library's own notices in different places.
sysroot = Path(subprocess.check_output(["rustc", "--print", "sysroot"], text=True).strip())
for path in (sysroot / "share/doc/rust/COPYRIGHT-library.html",
             sysroot / "share/licenses/rust/COPYRIGHT-library.html.rustc"):
    if path.is_file():
        shutil.copyfile(path, destination / "RUST-STANDARD-LIBRARY.html")
        break

# Include build-time dependencies too. Group byte-identical notices without
# dropping the crate association. Review any new license before packaging.
reviewed = {
    "0BSD", "Apache-2.0", "BSD-2-Clause", "BSD-3-Clause", "BSL-1.0", "CC0-1.0",
    "ISC", "MIT", "Unicode-3.0", "Unlicense", "Zlib", "Apache-2.0 WITH LLVM-exception",
}
texts = {}
with (destination / "THIRD-PARTY.txt").open("w", encoding="utf-8") as out:
    print("Third-party components retain their own terms. "
          "Slint is used under the royalty-free "
          "desktop, mobile and web applications license 2.0.\n", file=out)
    print(supplement, file=out)
    for pkg in sorted(packages, key=lambda p: (p["name"], p["version"])):
        if not pkg["source"]:
            if Path(pkg["manifest_path"]).parent.parent != repo / "crates":
                raise SystemExit(f"Review local dependency {pkg['name']}")
            continue
        label = f"{pkg['name']} {pkg['version']}"
        license_id = pkg["license"] or ""
        root = Path(pkg["manifest_path"]).parent
        print(label, license_id, pkg["repository"] or "", file=out)
        if royalty_free in license_id and pkg["name"].startswith(("slint", "i-slint-")):
            continue
        # r-efi also offers LGPL. Choose its Apache option.
        if pkg["name"] == "r-efi":
            license_id = license_id.removesuffix(" OR LGPL-2.1-or-later")
        terms = set(re.split(r"\s*(?:/|\bOR\b|\bAND\b)\s*", license_id.replace("(", "").replace(")", "")))
        if not terms <= reviewed:
            raise SystemExit(f"Review license for {label}: {license_id!r}")
        files = [p for p in sorted(root.iterdir()) if p.is_file() and not p.is_symlink()
                 and p.name.lower().startswith(("license", "licence", "notice", "copying",
                                                "copyright", "unlicense"))]
        if pkg["name"] == "openssl-src":
            files.append(root / "openssl/LICENSE.txt")
        if not files:
            if "Apache-2.0" in terms and " AND " not in license_id:
                print("  Apache-2.0 applies. See the Apache license text below.", file=out)
            elif label not in supplement:
                raise SystemExit(f"Missing license notice for {label}")
        for path in files:
            texts.setdefault(path.read_bytes(), []).append(f"{label} ({path.relative_to(root)})")
    if not any(b"Apache License" in body and b"Version 2.0" in body for body in texts):
        raise SystemExit("Missing Apache 2.0 license text")
    for body, names in texts.items():
        print("\n" + ", ".join(names) + "\n", file=out)
        print(body.decode("utf-8"), file=out)
