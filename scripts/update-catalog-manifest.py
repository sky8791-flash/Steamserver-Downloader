#!/usr/bin/env python3
"""Regenerate catalog/community-servers.json from curated + upstream lists.

Sources, in priority order:
  1. catalog/curated-servers.json (hand-maintained entries, kept first)
  2. WindowsGSM/SteamAppInfo apps.json (appid + name, Beta/Test servers dropped)
  3. LinuxGSM lgsm/config-default/config-lgsm/*/_default.cfg (appid + gamename)

App IDs already built into the app (src/catalog.rs SEEDS) are dropped: remote
sources only supplement the built-in list.
"""

from __future__ import annotations

import argparse
import io
import json
import re
import sys
import tarfile
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CATALOG_RS = ROOT / "src" / "catalog.rs"
CURATED_PATH = ROOT / "catalog" / "curated-servers.json"
OUTPUT_PATH = ROOT / "catalog" / "community-servers.json"

WINDOWSGSM_URL = (
    "https://raw.githubusercontent.com/WindowsGSM/SteamAppInfo/main/apps.json"
)
LINUXGSM_URL = (
    "https://codeload.github.com/GameServerManagers/LinuxGSM/tar.gz/refs/heads/master"
)

MAX_ENTRIES = 2000
MAX_BYTES = 1024 * 1024
SKIP_NAME = re.compile(r"\b(?:beta|test)\b", re.IGNORECASE)
LGSM_CONFIG = re.compile(
    r"lgsm/config-default/config-lgsm/[^/]+/_default\.cfg$"
)
LGSM_APPID = re.compile(r'(?m)^appid="?(\d+)"?')
LGSM_GAMENAME = re.compile(r'(?m)^gamename="?([^"\r\n]+)"?')
SEEDS_BLOCK = re.compile(
    r"const SEEDS: &\[\(u32, &str, &str, &str, Option<&str>\)\] = &\[(.*?)\];",
    re.DOTALL,
)


def fetch(url: str) -> bytes:
    request = urllib.request.Request(
        url, headers={"User-Agent": "Steamserver-Downloader-catalog"}
    )
    with urllib.request.urlopen(request, timeout=60) as response:
        return response.read()


def builtin_app_ids() -> set[int]:
    text = CATALOG_RS.read_text(encoding="utf-8")
    block = SEEDS_BLOCK.search(text)
    if block is None:
        raise SystemExit("cannot locate the builtin SEEDS table in src/catalog.rs")
    return {int(app_id) for app_id in re.findall(r"\(\s*(\d+),", block.group(1))}


def parse_windowsgsm(body: bytes) -> list[tuple[int, str]]:
    rows = json.loads(body)
    if not isinstance(rows, list):
        raise SystemExit("WindowsGSM apps.json is not a JSON array")
    entries: list[tuple[int, str]] = []
    for row in rows:
        if not isinstance(row, dict):
            continue
        app_id = row.get("appid")
        name = str(row.get("name", "")).strip()
        if not isinstance(app_id, int) or app_id <= 0 or not name:
            continue
        if SKIP_NAME.search(name):
            continue
        entries.append((app_id, name))
    return entries


def parse_linuxgsm(tarball: bytes) -> list[tuple[int, str]]:
    entries: dict[int, str] = {}
    with tarfile.open(fileobj=io.BytesIO(tarball), mode="r:gz") as archive:
        members = sorted(
            (m for m in archive.getmembers() if LGSM_CONFIG.search(m.name)),
            key=lambda member: member.name,
        )
        for member in members:
            handle = archive.extractfile(member)
            if handle is None:
                continue
            text = handle.read().decode("utf-8", errors="replace")
            app_id = LGSM_APPID.search(text)
            gamename = LGSM_GAMENAME.search(text)
            if app_id is None or gamename is None:
                continue
            entries.setdefault(int(app_id.group(1)), gamename.group(1).strip())
    return sorted(entries.items())


def build_manifest(
    curated: dict,
    builtin: set[int],
    windowsgsm: list[tuple[int, str]],
    linuxgsm: list[tuple[int, str]],
) -> tuple[dict, dict[str, int]]:
    seen = set(builtin)
    entries: list[dict] = []
    kept = {"curated": 0, "windowsgsm": 0, "linuxgsm": 0}
    for entry in curated.get("entries", []):
        app_id = entry.get("appId")
        if app_id in seen:
            continue
        seen.add(app_id)
        entries.append(entry)
        kept["curated"] += 1
    for source, rows in (("windowsgsm", windowsgsm), ("linuxgsm", linuxgsm)):
        for app_id, name in rows:
            if app_id in seen:
                continue
            seen.add(app_id)
            entries.append({"appId": app_id, "name": name})
            kept[source] += 1
    manifest = {
        "schemaVersion": 1,
        "name": curated.get("name") or "Steamserver 社区目录",
        "entries": entries,
    }
    return manifest, kept


def render(manifest: dict) -> str:
    return json.dumps(manifest, ensure_ascii=False, indent=2) + "\n"


def validate(manifest: dict, body: str) -> None:
    entries = manifest["entries"]
    if not entries:
        raise SystemExit("refusing to write an empty manifest")
    if len(entries) > MAX_ENTRIES:
        raise SystemExit(
            f"manifest lists {len(entries)} entries, more than {MAX_ENTRIES}"
        )
    seen: set[int] = set()
    for index, entry in enumerate(entries, 1):
        app_id = entry.get("appId")
        if (
            not isinstance(app_id, int)
            or isinstance(app_id, bool)
            or app_id <= 0
            or app_id in (65535, 65536)
        ):
            raise SystemExit(f"entry {index}: invalid App ID {app_id!r}")
        if app_id in seen:
            raise SystemExit(f"entry {index}: duplicate App ID {app_id}")
        seen.add(app_id)
        name = entry.get("name")
        if not isinstance(name, str) or not name.strip():
            raise SystemExit(f"entry {index}: name is missing")
    size = len(body.encode("utf-8"))
    if size > MAX_BYTES:
        raise SystemExit(f"manifest is {size} bytes, more than {MAX_BYTES}")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--windowsgsm-file", type=Path, help="local apps.json")
    parser.add_argument("--linuxgsm-file", type=Path, help="local LinuxGSM tarball")
    parser.add_argument("--output", type=Path, default=OUTPUT_PATH)
    parser.add_argument(
        "--check",
        action="store_true",
        help="do not write; exit 1 when the committed manifest differs",
    )
    args = parser.parse_args()

    curated = json.loads(CURATED_PATH.read_text(encoding="utf-8"))
    windowsgsm_body = (
        args.windowsgsm_file.read_bytes()
        if args.windowsgsm_file
        else fetch(WINDOWSGSM_URL)
    )
    linuxgsm_body = (
        args.linuxgsm_file.read_bytes()
        if args.linuxgsm_file
        else fetch(LINUXGSM_URL)
    )
    builtin = builtin_app_ids()
    windowsgsm = parse_windowsgsm(windowsgsm_body)
    linuxgsm = parse_linuxgsm(linuxgsm_body)
    manifest, kept = build_manifest(curated, builtin, windowsgsm, linuxgsm)
    body = render(manifest)
    validate(manifest, body)

    print(
        f"builtin={len(builtin)} curated={kept['curated']} "
        f"windowsgsm={kept['windowsgsm']}/{len(windowsgsm)} "
        f"linuxgsm={kept['linuxgsm']}/{len(linuxgsm)} "
        f"total={len(manifest['entries'])} bytes={len(body.encode('utf-8'))}"
    )
    if args.check:
        current = args.output.read_text(encoding="utf-8") if args.output.exists() else ""
        if current != body:
            print(f"{args.output} is out of date", file=sys.stderr)
            return 1
        print(f"{args.output} is up to date")
        return 0
    args.output.write_text(body, encoding="utf-8", newline="\n")
    print(f"wrote {args.output}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
