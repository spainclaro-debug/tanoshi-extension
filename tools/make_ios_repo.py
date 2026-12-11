#!/usr/bin/env python3
"""Generate an iOS extension catalog for the tanoshi-extension repository.

The upstream catalog (android/extensions/index.json) lists 449 sources backed by
49 shared plugin binaries. iOS needs its own arm64 dylibs, so this script:

  * maps every catalog entry to the dylib that implements it
    (`libmadara_multisrc.so` -> `madara_multisrc.dylib`, `libmangadex.so` ->
    `mangadex.dylib`),
  * hashes the dylibs that were built for iOS,
  * writes `ios/extensions/index.json` with an `ios` object per entry, and
  * copies the dylibs to `ios/extensions/plugins/`.

The result is meant to be committed at the root of the extension repository:

    ios/extensions/index.json
    ios/extensions/plugins/<plugin>.dylib

Usage:
    python3 tools/make_ios_repo.py --repo build/extrepo \
        --plugins build/ios-plugins --out build/extrepo/ios/extensions
"""
import argparse
import hashlib
import json
import os
import shutil

RAW_BASE = "https://raw.githubusercontent.com/spainclaro-debug/tanoshi-extension/main/ios/extensions/plugins"


def plugin_key(entry):
    """The dylib that implements a catalog entry."""
    url = entry.get("url") or ""
    name = os.path.basename(url)
    for suffix in (".so", ".SO"):
        if name.endswith(suffix):
            name = name[: -len(suffix)]
            break
    if name.startswith("lib"):
        name = name[3:]
    return name or entry.get("name", "")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--repo", default="build/extrepo", help="tanoshi-extension checkout")
    ap.add_argument("--plugins", default="build/ios-plugins", help="directory with built .dylib files")
    ap.add_argument("--out", default=None, help="output directory (default <repo>/ios/extensions)")
    args = ap.parse_args()

    catalog_path = os.path.join(args.repo, "android", "extensions", "index.json")
    with open(catalog_path) as fh:
        catalog = json.load(fh)

    out = args.out or os.path.join(args.repo, "ios", "extensions")
    plugins_out = os.path.join(out, "plugins")
    os.makedirs(plugins_out, exist_ok=True)

    available = {}
    for name in sorted(os.listdir(args.plugins)):
        if not name.endswith(".dylib"):
            continue
        key = name[: -len(".dylib")]
        with open(os.path.join(args.plugins, name), "rb") as fh:
            data = fh.read()
        available[key] = (data, hashlib.sha256(data).hexdigest())

    entries, missing = [], set()
    for entry in catalog.get("extensions", []):
        key = plugin_key(entry)
        if key not in available:
            missing.add(key)
            continue
        data, digest = available[key]
        entries.append({
            "name": entry["name"],
            "displayName": entry.get("displayName", entry["name"]),
            "description": entry.get("description", ""),
            "url": entry.get("url"),
            "sha256": entry.get("sha256"),
            "size": entry.get("size"),
            "ported": entry.get("ported", False),
            "ios": {
                "url": f"{RAW_BASE}/{key}.dylib",
                "sha256": digest,
                "size": len(data),
            },
        })

    for key, (data, _) in available.items():
        with open(os.path.join(plugins_out, f"{key}.dylib"), "wb") as fh:
            fh.write(data)

    document = {
        "version": 1,
        "updated": catalog.get("updated"),
        "note": "arm64 iOS (Mach-O dylib) builds for the Yakushi iOS server.",
        "extensions": entries,
    }
    with open(os.path.join(out, "index.json"), "w") as fh:
        json.dump(document, fh, indent=1)

    print(f"{len(entries)} iOS entries -> {out}/index.json")
    print(f"{len(available)} plugin dylibs -> {plugins_out}")
    if missing:
        print(f"no iOS build for {len(missing)} plugins: {', '.join(sorted(missing)[:12])}")


if __name__ == "__main__":
    main()
