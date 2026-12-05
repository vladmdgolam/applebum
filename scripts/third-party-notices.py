#!/usr/bin/env python3
"""Write the licence notices for everything compiled into the macOS app.

    scripts/third-party-notices.py <output.txt>

Every Rust crate the app links (normal dependencies for Apple silicon, not
build or test ones) is listed with its licence expression and the licence
and notice files it ships. The C and C++ code vendored or built from source
(the AirPlay sender, projectM) and the bundled fonts and icons follow.
"""

import json
import pathlib
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
TARGET = "aarch64-apple-darwin"
LICENCE_PREFIXES = ("license", "licence", "copying", "notice", "copyright", "unlicense")


def run(*command):
    return subprocess.run(command, cwd=ROOT, check=True, capture_output=True, text=True).stdout


def linked_crates():
    """(name, version) of every crate in the shipped binary's graph."""
    tree = run(
        "cargo", "tree", "-e", "normal", "--target", TARGET,
        "--prefix", "none", "--format", "{p}", "--no-dedupe",
    )
    crates = set()
    for line in tree.splitlines():
        parts = line.split()
        if len(parts) >= 2 and parts[1].startswith("v"):
            crates.add((parts[0], parts[1][1:]))
    return crates


def licence_files(directory):
    found = []
    for path in sorted(directory.iterdir()):
        if path.is_file() and path.name.lower().startswith(LICENCE_PREFIXES):
            found.append(path)
    for sub in ("LICENSES", "licenses"):
        if (directory / sub).is_dir():
            found.extend(sorted(p for p in (directory / sub).iterdir() if p.is_file()))
    return found


def section(title, body):
    rule = "=" * 78
    return f"{rule}\n{title}\n{rule}\n\n{body.strip()}\n\n"


def main():
    output = pathlib.Path(sys.argv[1])
    metadata = json.loads(run("cargo", "metadata", "--format-version", "1", "--filter-platform", TARGET))
    linked = linked_crates()
    own = {package["name"] for package in metadata["packages"] if package["source"] is None}
    parts = [
        "Applebum includes the software below. Each part keeps its own licence;\n"
        "the texts follow. Applebum's own source, under the MIT licence, is at\n"
        "https://github.com/vladmdgolam/applebum.\n\n"
    ]

    parts.append(section(
        "projectM (MilkDrop visualizer), LGPL-2.1-or-later",
        "Built from source and linked into the app through projectm-sys.\n"
        "Source: https://github.com/crmne/projectm (the spotifast branch), from\n"
        "https://github.com/projectM-visualizer/projectm. Applebum's whole source\n"
        "is public, so the app can be rebuilt against a changed projectM.\n"
        "The licence text is under projectm-sys below.",
    ))
    airplay = ROOT / "third_party" / "airplay2-sender-cpp"
    for path in [airplay / "LICENSE", airplay / "NOTICE", *licence_files(airplay / "licenses"),
                 *licence_files(airplay / "third_party" / "ed25519")]:
        if path.exists():
            parts.append(section(f"airplay2-sender-cpp: {path.relative_to(airplay)}", path.read_text(errors="replace")))
    for path in [ROOT / "assets/fonts/Inter-LICENSE.txt", ROOT / "assets/fonts/NotoEmoji-LICENSE.txt",
                 ROOT / "assets/icons/LICENSE.txt"]:
        parts.append(section(f"Bundled asset: {path.relative_to(ROOT)}", path.read_text(errors="replace")))

    seen = set()
    for package in sorted(metadata["packages"], key=lambda p: (p["name"], p["version"])):
        key = (package["name"], package["version"])
        if key not in linked or package["name"] in own or key in seen:
            continue
        seen.add(key)
        directory = pathlib.Path(package["manifest_path"]).parent
        files = licence_files(directory)
        header = f"{package['name']} {package['version']}, {package.get('license') or 'see below'}"
        source = package.get("repository") or package.get("homepage") or ""
        body = f"Source: {source}\n\n" if source else ""
        if files:
            body += "\n\n".join(f"--- {f.name} ---\n{f.read_text(errors='replace').strip()}" for f in files)
        else:
            body += f"Licensed under {package.get('license')}; the crate ships no licence file."
        parts.append(section(header, body))

    # Crates that name a licence without shipping its text get the standard
    # text here, taken from a crate that ships it.
    standard = {}
    for package in metadata["packages"]:
        for path in licence_files(pathlib.Path(package["manifest_path"]).parent):
            name = path.name.upper()
            if "APACHE" in name and "apache" not in standard:
                standard["apache"] = path.read_text(errors="replace")
            elif name.startswith("LICENSE-MIT") and "mit" not in standard:
                standard["mit"] = path.read_text(errors="replace")
    parts.append(section(
        "Apache License 2.0, for the crates above that name it without its text",
        standard.get("apache", ""),
    ))
    parts.append(section(
        "MIT licence, for the crates above that name it without its text",
        "Each such crate's copyright holders are its authors, as published on\n"
        "crates.io.\n\n" + standard.get("mit", ""),
    ))
    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_text("".join(parts))
    print(f"{output}: {len(seen)} crates", file=sys.stderr)


if __name__ == "__main__":
    main()
