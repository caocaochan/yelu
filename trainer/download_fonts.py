#!/usr/bin/env python3
"""Download Plangothic (P1 + P2, SIL OFL 1.1) extended Unicode CJK fallback fonts
covering CJK Extensions B–J (including 𰻞 U+30EDE and 𱿗 U+31FD7) into `data/fonts/`.
"""

from __future__ import annotations

import json
import sys
import urllib.request
import zipfile
from io import BytesIO
from pathlib import Path

OUT_DIR = Path("data/fonts")
TARGET_FILES = ["PlangothicP1-Regular.ttf", "PlangothicP2-Regular.ttf"]
HEADERS = {"User-Agent": "LingType-FontFetcher/1.0"}

RAW_FALLBACK_URLS = [
    (
        "PlangothicP1-Regular.ttf",
        "https://raw.githubusercontent.com/Fitzgerald-Porthmouth-Koenigsegg/Plangothic_Project/main/PlangothicP1-Regular.ttf",
    ),
    (
        "PlangothicP2-Regular.ttf",
        "https://raw.githubusercontent.com/Fitzgerald-Porthmouth-Koenigsegg/Plangothic_Project/main/PlangothicP2-Regular.ttf",
    ),
]


def fetch_bytes(url: str) -> bytes:
    req = urllib.request.Request(url, headers=HEADERS)
    with urllib.request.urlopen(req, timeout=60) as resp:
        return resp.read()


def try_github_releases(repo: str) -> bool:
    api_url = f"https://api.github.com/repos/{repo}/releases/latest"
    print(f"Checking latest release on {repo}...")
    try:
        data = json.loads(fetch_bytes(api_url).decode("utf-8"))
    except Exception as exc:
        print(f"  [warn] release API failed for {repo}: {exc}", file=sys.stderr)
        return False

    assets = data.get("assets", [])
    # Prefer direct TTF assets if present, otherwise a Static .zip archive.
    found = {}
    zip_url = None
    for a in assets:
        name = a.get("name", "")
        url = a.get("browser_download_url", "")
        if name in TARGET_FILES:
            found[name] = url
        elif name.lower().endswith(".zip") and ("static" in name.lower() or "ttf" in name.lower() or zip_url is None):
            zip_url = url

    OUT_DIR.mkdir(parents=True, exist_ok=True)
    if len(found) == 2:
        for fname, url in found.items():
            print(f"  [fetch] {fname} <- {url}")
            (OUT_DIR / fname).write_bytes(fetch_bytes(url))
        return True

    if zip_url:
        print(f"  [fetch] archive <- {zip_url}")
        raw_zip = fetch_bytes(zip_url)
        extracted = 0
        with zipfile.ZipFile(BytesIO(raw_zip)) as zf:
            for member in zf.namelist():
                base = Path(member).name
                if base in TARGET_FILES or (base.startswith("PlangothicP") and base.endswith((".ttf", ".otf"))):
                    dest = OUT_DIR / base
                    dest.write_bytes(zf.read(member))
                    print(f"  [saved] {dest} ({dest.stat().st_size / 1e6:.2f} MB)")
                    extracted += 1
        return extracted >= 2

    return False


def main() -> None:
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    if all((OUT_DIR / f).exists() and (OUT_DIR / f).stat().st_size > 100_000 for f in TARGET_FILES):
        print("Plangothic P1 & P2 already present in data/fonts/.")
        return

    for repo in [
        "Fitzgerald-Porthmouth-Koenigsegg/Plangothic_Project",
        "Losketch/Plangothic-Project",
    ]:
        if try_github_releases(repo):
            print("Done! Plangothic fallback fonts ready in data/fonts/.")
            return

    # Direct raw fallback
    ok = 0
    for fname, url in RAW_FALLBACK_URLS:
        try:
            print(f"  [fetch] {url}")
            (OUT_DIR / fname).write_bytes(fetch_bytes(url))
            ok += 1
        except Exception as exc:
            print(f"  [warn] failed {url}: {exc}", file=sys.stderr)
    if ok == 0:
        sys.exit(1)


if __name__ == "__main__":
    main()
