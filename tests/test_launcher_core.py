"""Run launcher tests and compare their builder contract with pinned Longshot."""
import argparse
import ast
import os
from pathlib import Path
import re
import struct
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]


def read(repo, path):
    return (repo / path).read_text(encoding="utf-8")


def check(label, actual, expected):
    if actual != expected:
        raise SystemExit(f"{label} differs from pinned Longshot:\nlauncher: {actual}\nLongshot: {expected}")


def assigned(source, name):
    return next(
        node.value for node in ast.parse(source).body
        if isinstance(node, ast.Assign) and len(node.targets) == 1
        and isinstance(node.targets[0], ast.Name) and node.targets[0].id == name
    )


def rust_array(source, name):
    body = re.search(rf"\b{name}: [^\n]+? = &?\[(.*?)\];", source, re.S)
    if body is None:
        raise SystemExit(f"Cannot find the Rust array {name}; update the contract check.")
    return body[1]


def compare_builder(longshot):
    ref = next(line for line in read(ROOT, "tests/longshot.ref").splitlines() if line and not line.startswith("#"))
    if not re.fullmatch(r"[0-9a-f]{40}", ref):
        raise SystemExit("tests/longshot.ref must contain a full commit ID.")
    commit = subprocess.check_output(["git", "-C", longshot, "rev-parse", "HEAD"], text=True).strip()
    check("Longshot checkout", commit, ref)

    options = read(longshot, "builder/crates/build-driver/src/options.rs")
    expected_languages = re.findall(r'\("([^"]+)", "[^"]+"\)', rust_array(options, "LANGUAGES"))
    languages = re.findall(r'"([^"]+)"', rust_array(read(ROOT, "src/game/mod.rs"), "LANGS"))
    check("Builder languages", languages, expected_languages)

    fetch = read(longshot, "scripts/fetch.py")
    licenses = read(ROOT, "src/game/licenses.rs")
    for sdk, vendor in (("DLSS", "nvidia"), ("FSR", "amd"), ("XESS", "intel")):
        pin = ast.literal_eval(assigned(fetch, f"{sdk}_COMMIT"))
        receipt = re.search(rf'receipt: Some\(\("{vendor}", "([0-9a-f]+)"\)\)', licenses)
        check(f"{sdk} license receipt", receipt[1] if receipt else None, pin)
        if not re.search(rf'/blob/{pin}/[^"]+', licenses):
            raise SystemExit(f"{sdk} license document must link to the same pinned SDK.")
    # NVIDIA Streamline: the receipt the launcher writes is the builder's pin (the release tag's commit), and its licence
    # links that release's page, the one scripts/sl_sdk.py takes the runtime from.
    runtimes = read(longshot, "builder/crates/build-driver/src/runtimes.rs")
    sl_repo = re.search(r'const SL_REPO: \(&str, &str\) = \("([^"]+)", "([0-9a-f]{40})"\);', runtimes)
    if sl_repo is None:
        raise SystemExit("Cannot find SL_REPO in runtimes.rs; update the contract check.")
    receipt = re.search(r'receipt: Some\(\("streamline", "([0-9a-f]+)"\)\)', licenses)
    check("Streamline license receipt", receipt[1] if receipt else None, sl_repo[2])
    sl_version = ast.literal_eval(assigned(read(longshot, "scripts/sl_sdk.py"), "VERSION"))
    source = re.search(r'source: Some\("(https://github\.com/[^"]*Streamline[^"]*)"\)', licenses)
    check("Streamline license source", source[1] if source else None,
          f"https://github.com/{sl_repo[1]}/releases/tag/v{sl_version}")

    # The FP16 DLSS 5 files Settings accepts are the ones the game runs, by size and SHA-256.
    model = read(longshot, "gpu/vk/dlss_nr_model.h")
    known = re.search(r"kFp16Known\[\]\s*=\s*\{(.*?)\n\};", model, re.S)
    if known is None:
        raise SystemExit("Cannot find kFp16Known in gpu/vk/dlss_nr_model.h; update the contract check.")
    expected_fp16 = sorted((int(size), sha) for size, sha in re.findall(r'\{\s*(\d+)ull\s*,\s*"([0-9a-f]{64})"\s*\}', known[1]))
    fp16 = sorted((int(size.replace("_", "")), sha) for size, sha in re.findall(
        r'size: ([0-9_]+),\s*sha256: "([0-9a-f]{64})"', rust_array(read(ROOT, "src/dlss5.rs"), "FP16_KNOWN")))
    check("FP16 DLSS 5 files", fp16, expected_fp16)

    applet = read(longshot, "host/nn_applet.c")
    uid = re.search(r"user_uid\[2\]\s*=\s*\{\s*0x([0-9a-fA-F]+)ULL,\s*0x([0-9a-fA-F]+)ULL\s*\}", applet)
    saves = read(ROOT, "src/players/saves.rs")
    actual_uid = re.search(r'const UID: &str = "([a-f0-9]+)"', saves)
    check("Save user", actual_uid[1], f"{int(uid[2], 16):016x}{int(uid[1], 16):016x}")

    # The renderer's cache files, as the builder's runtimes share them (dev_runtime.rs's SHARED, and the play files its
    # comment names).
    dev_runtime = read(longshot, "builder/crates/build-driver/src/dev_runtime.rs")
    shaders = read(ROOT, "src/storage/shaders.rs")
    expected_caches = re.findall(r'"([^"]+)"', rust_array(dev_runtime, "SHARED"))
    # The builder seeds this notes file to prepare shaders. Storage cleanup preserves it.
    expected_caches.remove("longshot_pipelines.bin")
    check("Removable shader cache names", sorted(re.findall(r'"([^"]+)"', rust_array(shaders, "GAME_FILES"))),
          sorted(expected_caches))
    # (the play files: `<prefix><n><suffix>`, a number between, as the builder names them and the launcher matches them)
    play = re.search(r"`(longshot_vk_pipelines_play_)<n>(\.bin)`", dev_runtime)
    if play is None:
        raise SystemExit("Cannot find the play pipeline files in dev_runtime.rs; update the contract check.")
    matcher = shaders[shaders.index("fn is_game_cache"):]
    matcher = matcher[:matcher.index("\n}\n")]
    prefix = re.search(r'\.strip_prefix\("([^"]+)"\)', matcher)
    suffix = re.search(r'\.strip_suffix\("(\.[a-z]+)"\)\)', matcher)
    numbered = "is_ascii_digit" in matcher
    check("Play pipeline cache name", (prefix and prefix[1], suffix and suffix[1], numbered), (play[1], play[2], True))

    # An upscaler a build left out (src/game/runtime_files.rs): the record's `left_out`, the vendor's archive the
    # launcher links (the builder's own repository and pin, its archive URL's form), and `runtimes import`'s command and
    # answer.
    folder = read(longshot, "builder/crates/build-driver/src/folder.rs")
    if not re.search(r"pub left_out: Vec<Upscaler>", folder):
        raise SystemExit("The build record has no left_out; update the contract check.")
    if 'format!("https://github.com/{repo}/archive/{commit}.zip")' not in runtimes:
        raise SystemExit("The builder's archive URL changed form; update runtime_files.rs and the contract check.")
    for name in ("DLSS_REPO", "FSR_REPO", "XESS_REPO"):
        repo = re.search(rf'const {name}: \(&str, &str\) = \("([^"]+)", "([0-9a-f]{{40}})"\);', runtimes)
        if repo is None:
            raise SystemExit(f"Cannot find {name} in runtimes.rs; update the contract check.")
        check(f"{name}'s archive", bool(re.search(rf'"https://github\.com/{re.escape(repo[1])}/blob/{repo[2]}/', licenses)), True)
    main_rs = read(longshot, "builder/crates/longshot-builder/src/main.rs")
    command = read(longshot, "builder/crates/longshot-builder/src/runtimes_cmd.rs")
    if 'Some("runtimes") =>' not in main_rs or 'Some("import")' not in command:
        raise SystemExit("The builder has no `runtimes import`; update the contract check.")
    for field in ('"files"', '"ready"'):
        if f"fields.insert({field}.into()" not in command:
            raise SystemExit(f"`runtimes import`'s answer has no {field}; update runtime_files.rs and the contract check.")

    events = read(longshot, "docs/dev/reference/build-events.md")
    codes = events.split("## Codes\n", 1)[1].split("\n## ", 1)[0]
    table = [line for line in codes.splitlines() if line.startswith("|")]
    check("Builder error codes", read(ROOT, "tests/fixtures/longshot-builder/codes.md").splitlines(), table)
    process = read(ROOT, "src/game/process.rs")
    for label, name in (("The game files", "GAME_FILE_CODES"), ("The builder's own failures", "BUILDER_FAILURE_CODES")):
        cell = next(row.split("|")[2].strip() for row in table if row.startswith(f"| {label} |"))
        expected = re.findall(r"(?:^|, )`([a-z_0-9]+)`", cell)
        check(label, sorted(re.findall(r'"([^"]+)"', rust_array(process, name))), sorted(expected))
    documented = {code for code in re.findall(r"`([a-z][a-z0-9_]+)`", codes)}
    # (codes only older builders say, which a version installed before can still be: the launcher keeps handling them)
    documented |= {
        "mod_tooling_missing",  # (a builder without the Mod API's crate, before Longshot #2822)
        "mod_needs_import",  # (a mod in an emulator's layout, said by builders before the pinned one)
    }
    for path in ("src/mods/builder.rs", "src/game/launch.rs"):
        source = read(ROOT, path)
        for code in re.findall(r'\["code"\] == "([a-z_]+)"', source):
            if code not in documented:
                raise SystemExit(f"{path} handles an undocumented builder code: {code}")
    play_status = read(ROOT, "src/game/launch.rs").split("match status.code()", 1)[1]
    for status in (120, 121, 123):
        if not re.search(rf"\b{status}\b", events) or f"Some({status}) =>" not in play_status:
            raise SystemExit(f"Review the builder play exit status {status}.")
    print(f"Verified languages, licenses, FP16 DLSS 5 files, save user, shader names and error codes against {ref[:10]}.", flush=True)


def check_desktop_names():
    for path in ("scripts/package.sh", "src/desktop.rs"):
        source = read(ROOT, path)
        if "Name=Longshot Launcher" not in source:
            raise SystemExit(f"{path} must keep the Longshot Launcher desktop entry name.")


def font_characters(path):
    """The code points a TrueType font's cmap maps (formats 4 and 12)."""
    data = path.read_bytes()
    tables = {data[12 + 16 * i:16 + 16 * i]: struct.unpack(">I", data[20 + 16 * i:24 + 16 * i])[0]
              for i in range(struct.unpack(">H", data[4:6])[0])}
    cmap = tables[b"cmap"]
    characters = set()
    for i in range(struct.unpack(">H", data[cmap + 2:cmap + 4])[0]):
        start = cmap + struct.unpack(">I", data[cmap + 8 + 8 * i:cmap + 12 + 8 * i])[0]
        kind = struct.unpack(">H", data[start:start + 2])[0]
        if kind == 4:
            segments = struct.unpack(">H", data[start + 6:start + 8])[0] // 2
            ends = struct.unpack(f">{segments}H", data[start + 14:start + 14 + 2 * segments])
            firsts = struct.unpack(f">{segments}H", data[start + 16 + 2 * segments:start + 16 + 4 * segments])
            for first, end in zip(firsts, ends):
                characters.update(range(first, end + 1))
        elif kind == 12:
            for group in range(struct.unpack(">I", data[start + 12:start + 16])[0]):
                first, end, _ = struct.unpack(">3I", data[start + 16 + 12 * group:start + 28 + 12 * group])
                characters.update(range(first, end + 1))
    return characters


def check_interface_glyphs():
    """Every character the interface's own strings draw is in the fonts it bundles.

    A character none of them has draws as a missing-glyph box, as the maximised title bar's restore button did.
    """
    fonts = re.findall(r'^import "([^"]+\.ttf)";', read(ROOT, "ui/main.slint"), re.M)
    if not fonts:
        raise SystemExit("ui/main.slint imports no fonts; update the glyph check.")
    covered = set().union(*(font_characters(ROOT / "ui" / font) for font in fonts))
    missing = []
    for path in sorted((ROOT / "ui").glob("*.slint")):
        for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
            if line.lstrip().startswith("//"):
                continue
            for literal in re.findall(r'"((?:[^"\\]|\\.)*)"', line):
                missing += [f"ui/{path.name}:{number}: U+{ord(c):04X} {c}"
                            for c in literal if ord(c) > 127 and ord(c) not in covered]
    if missing:
        raise SystemExit("The bundled fonts have no glyph for these characters; draw an icon from ui/icons instead:\n"
                         + "\n".join(missing))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--longshot", type=Path, default=os.getenv("LONGSHOT"))
    parser.add_argument("--contract-only", action="store_true")
    args = parser.parse_args()
    if args.longshot:
        compare_builder(args.longshot.resolve())
    elif args.contract_only:
        parser.error("--contract-only requires a checkout of the pinned Longshot revision")
    else:
        print("Builder source checks require --longshot or LONGSHOT.", flush=True)
    if not args.contract_only:
        check("Tooling public keyring", read(ROOT, "scripts/release_keys.json"), read(ROOT, "assets/keys/release_keys.json"))
        check_desktop_names()
        check_interface_glyphs()
        subprocess.run([sys.executable, "-I", "scripts/translations.py"], cwd=ROOT, check=True)
        subprocess.run([sys.executable, "-I", "scripts/build_tools.py", "check"], cwd=ROOT, check=True)
        subprocess.run(["cargo", "test", "--locked"], cwd=ROOT, check=True)


if __name__ == "__main__":
    main()
