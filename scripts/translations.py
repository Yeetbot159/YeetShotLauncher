"""Validate launcher catalogs, or list untranslated literal Slint messages for a language."""
import argparse
import json
import re
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
CATALOGS = ROOT / "assets" / "lang"
MESSAGE = re.compile(r'Locale\.t\(\s*("(?:[^"\\]|\\.)*")\s*\)')
PLACEHOLDER = re.compile(r"\{(\d+)(?:[,:][^}]*)?\}")


def load_catalog(path):
    def distinct(pairs):
        result = {}
        for key, value in pairs:
            if key in result:
                raise ValueError(f"{path.name}: duplicate key {key!r}")
            result[key] = value
        return result

    return json.loads(path.read_text(encoding="utf-8"), object_pairs_hook=distinct)


def source_keys():
    keys = set()
    for path in (ROOT / "ui").glob("*.slint"):
        source = path.read_text(encoding="utf-8")
        keys.update(json.loads(m) for m in MESSAGE.findall(source))
        for conditional in re.findall(r'Locale\.t\(([^()]*\?[^()]*)\)', source):
            keys.update(json.loads(m) for m in re.findall(r'(?:\?|:)\s*("(?:[^"\\]|\\.)*")', conditional))
    for path in (ROOT / "src").rglob("*.rs"):
        source = path.read_text(encoding="utf-8").split("#[cfg(test)]\nmod tests", 1)[0]
        keys.update(json.loads(m) for m in re.findall(
            r'(?:i18n::lookup\([^,]*,|i18n::key\(|i18n::now\(|\btr\()\s*("(?:[^"\\]|\\.)*")', source))
    # Status labels in VersionRow and Channel are translated by the row component.
    keys.update({"Update available", "Needs an update", "Add Longshot Launcher to Steam", "Up to date", "Installed", "Stable", "Nightly", "Main", "Pull request", "Offline"})
    return keys


# A Slint property or dialog Rust sets to a bare literal is drawn as it is: English in every language. Each such literal
# goes through i18n::now() (or i18n::key() for a property Slint itself passes to Locale.t); these setters take a word
# that is not shown to the player.
NOT_SHOWN = {"file_name", "launch_phase", "value", "comment"}
BARE = re.compile(r'\.set_([a-z_]+)\(\s*(?:SharedString::from\()?"((?:[^"\\]|\\.)*[A-Za-z]{2}(?:[^"\\]|\\.)*)"')


def bare_literals():
    found = []
    for path in sorted((ROOT / "src").rglob("*.rs")):
        source = path.read_text(encoding="utf-8").split("#[cfg(test)]", 1)[0]
        for m in BARE.finditer(source):
            if m.group(1) not in NOT_SHOWN and m.group(2) != "Longshot Launcher":
                line = source.count("\n", 0, m.start()) + 1
                found.append(f"{path.relative_to(ROOT)}:{line}: set_{m.group(1)}({m.group(2)!r})")
    return found


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--missing", metavar="LANG")
    args = parser.parse_args()
    catalogs = {p.stem: load_catalog(p) for p in sorted(CATALOGS.glob("*.json"))}
    parents = {"fr-CA": "fr", "es-419": "es"}
    keys = source_keys()
    def missing(lang):
        if lang == "en-GB":
            return set()  # English source is the base catalog.
        return keys - catalogs[lang].keys() - catalogs.get(parents.get(lang), {}).keys()

    if args.missing:
        if args.missing not in catalogs:
            parser.error("choose a catalog from " + ", ".join(catalogs))
        print(json.dumps({k: "" for k in sorted(missing(args.missing))}, indent=2, ensure_ascii=False))
        return

    if bare := bare_literals():
        raise ValueError("bare English shown to the player (wrap it in i18n::now or i18n::key):\n" + "\n".join(bare))
    for lang, catalog in catalogs.items():
        if absent := missing(lang):
            raise ValueError(f"{lang}: missing {len(absent)} messages, including {min(absent)!r}")
        for key, value in catalog.items():
            if key.startswith("@"):
                continue
            if isinstance(value, dict):
                if "other" not in value or not all(isinstance(t, str) and t for t in value.values()):
                    raise ValueError(f"{lang}: invalid plural forms for {key!r}")
            elif (not isinstance(value, str) or not value
                  or set(PLACEHOLDER.findall(key)) != set(PLACEHOLDER.findall(value))):
                raise ValueError(f"{lang}: invalid translation or placeholders for {key!r}")
    print(f"Validated {len(catalogs)} launcher catalogs.")


if __name__ == "__main__":
    main()
