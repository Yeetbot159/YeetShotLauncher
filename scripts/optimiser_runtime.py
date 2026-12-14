#!/usr/bin/env python3
"""Zip a relocatable Python runtime for the launcher's embedded BFRES optimiser.

The launcher carries the optimiser scripts and embeds this zip; on first use it extracts `python/` and runs
`optimise_romfs.py` with it. Run by the release workflow on a runner whose Python has zstandard installed, e.g.

    python scripts/optimiser_runtime.py --python-home "C:/hostedtoolcache/Python/3.14.2/x64" --out runtime.zip

The source Python home may be the one actions/setup-python installs. `--python-home`'s own python must be able to
import zstandard; otherwise a runtime that cannot decode the game's `.zs` models would be shipped.
"""
import argparse
import os
from pathlib import Path
import subprocess
import sys
import zipfile

# (the parts of a CPython install the optimiser does not need: tests, GUI, packaging tools and bytecode caches)
SKIP_DIRS = {
    "__pycache__",
    "test",
    "tests",
    "idlelib",
    "tkinter",
    "turtledemo",
    "ensurepip",
    "lib2to3",
    "venv",
    "include",
    "share",
    "Doc",
    "tcl",
    "libs",
    "Scripts",
}
SKIP_SITE = {"pip", "setuptools", "wheel", "_distutils_hack", "pkg_resources"}


def skip(rel: Path) -> bool:
    parts = rel.parts
    if any(part in SKIP_DIRS for part in parts):
        return True
    # (site-packages' packaging tools are not needed to import zstandard; leave the packages themselves)
    for i, part in enumerate(parts):
        if part == "site-packages" and i + 1 < len(parts) and parts[i + 1] in SKIP_SITE:
            return True
    return False


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--python-home", required=True, type=Path)
    parser.add_argument("--out", required=True, type=Path)
    args = parser.parse_args()
    home = args.python_home.resolve()
    exes = []
    for name in ("python.exe", "python", "python3", "python3.14", "python3.13", "python3.12"):
        for directory in (home, home / "bin"):
            candidate = directory / name
            if candidate.is_file() and candidate not in exes:
                exes.append(candidate)
    if not exes:
        print(f"no Python executable under {home}", file=sys.stderr)
        return 2
    probe = subprocess.run(
        [str(exes[0]), "-c", "import zstandard, sys; print(sys.version.split()[0], zstandard.__version__)"],
        capture_output=True,
        text=True,
    )
    if probe.returncode:
        print(
            f"{exes[0]} cannot import zstandard (the model optimiser needs it): {probe.stderr.strip()}",
            file=sys.stderr,
        )
        return 2
    print(f"bundling {probe.stdout.strip()} from {home}")
    args.out.parent.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(args.out, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=9) as archive:
        for root, dirs, files in os.walk(home):
            root_path = Path(root)
            rel_root = root_path.relative_to(home)
            dirs[:] = [d for d in dirs if not skip(rel_root / d)]
            for name in sorted(files):
                file = root_path / name
                rel = file.relative_to(home)
                if skip(rel):
                    continue
                # (follow links to their files: the extracted runtime must contain the file, not a link to a
                # path on the build runner)
                if not file.is_file():
                    continue
                info = zipfile.ZipInfo.from_file(file, "python/" + rel.as_posix())
                info.compress_type = zipfile.ZIP_DEFLATED
                archive.writestr(info, file.read_bytes(), compresslevel=9)
    print(f"wrote {args.out} ({args.out.stat().st_size >> 20} MB)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
