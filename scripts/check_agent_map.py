#!/usr/bin/env python3
"""Validate the single-file agent map in AGENTS.md.

Checks:
  1. fenced YAML map between AGENT_MAP_START/END markers parses;
  2. every mapped file exists;
  3. every mapped symbol appears in at least one mapped file;
  4. every requirement ID exists in prd.md;
  5. runbook anchors exist as <a id="..."> in AGENTS.md;
  6. every first-party source/template/protocol/deploy file is mapped (no drift);
  7. required AGENTS.md sections exist.

Run: python3 scripts/check_agent_map.py
"""
from __future__ import annotations

import pathlib
import re
import sys

try:
    import yaml
except ImportError:  # pragma: no cover
    print("PyYAML is required: pip install pyyaml", file=sys.stderr)
    sys.exit(2)

ROOT = pathlib.Path(__file__).resolve().parent.parent
AGENTS = ROOT / "AGENTS.md"
PRD = ROOT / "prd.md"


def slug(text: str) -> str:
    text = text.strip().lower()
    text = re.sub(r"[`*_.:/()]", "", text)
    text = re.sub(r"[^a-z0-9\s-]", "", text)
    text = re.sub(r"\s+", "-", text)
    return text


def first_party_files() -> set[str]:
    patterns = [
        "crates/*/src/**/*.rs",
        "crates/*/examples/*.rs",
        "crates/*/Cargo.toml",
        "crates/powerd/askama.toml",
        "firmware/gateway-uplink/src/*.cpp",
        "firmware/gateway-radio/src/*.cpp",
        "firmware/node-panel/src/*.cpp",
        "firmware/node-alert/src/*.cpp",
        "firmware/shared/include/*.hpp",
        "firmware/test/*.cpp",
        "firmware/platformio.ini",
        "firmware/partitions_ota.csv",
        "firmware/README.md",
        "web/templates/*.html",
        "web/static/style.css",
        "web/static/app.js",
        "deploy/**/*",
        "protocol/*.md",
        "scripts/*",
        ".github/workflows/*",
        "migrations/*.sql",
        "compose.yaml",
        "Dockerfile",
        "Makefile",
        "README.md",
        "prd.md",
        ".env.example",
        "Cargo.toml",
    ]
    files: set[str] = set()
    for pat in patterns:
        for p in ROOT.glob(pat):
            if p.is_file():
                files.add(str(p.relative_to(ROOT)))
    return files


def main() -> int:
    text = AGENTS.read_text(encoding="utf-8")
    errors: list[str] = []
    warnings: list[str] = []

    required_sections = ["Start Here", "Commands", "Task Router", "Capability Map", "Runbooks"]
    for sec in required_sections:
        if not re.search(rf"^##\s+.*{re.escape(sec)}", text, re.M | re.I):
            errors.append(f"AGENTS.md missing required section: {sec}")

    m = re.search(r"<!-- AGENT_MAP_START -->\s*```yaml\n(.*?)\n```\s*<!-- AGENT_MAP_END -->", text, re.S)
    if not m:
        print("ERROR: YAML map block markers not found in AGENTS.md", file=sys.stderr)
        return 1
    try:
        data = yaml.safe_load(m.group(1))
    except yaml.YAMLError as e:
        print(f"ERROR: YAML map does not parse: {e}", file=sys.stderr)
        return 1

    caps = data.get("capabilities", []) if isinstance(data, dict) else []
    if not caps:
        errors.append("capability map is empty")

    prd_text = PRD.read_text(encoding="utf-8") if PRD.exists() else ""
    anchors = set(re.findall(r'<a\s+id="([^"]+)"', text))
    mapped_files: set[str] = set()
    seen_ids: set[str] = set()

    for cap in caps:
        cid = cap.get("id", "<no-id>")
        if cid in seen_ids:
            errors.append(f"{cid}: duplicate capability id")
        seen_ids.add(cid)
        if not cap.get("title"):
            errors.append(f"{cid}: missing title")
        if not cap.get("summary"):
            errors.append(f"{cid}: missing summary")
        files = cap.get("files") or []
        if not files:
            errors.append(f"{cid}: no files mapped")
        contents: list[str] = []
        for f in files:
            mapped_files.add(f)
            path = ROOT / f
            if not path.exists():
                errors.append(f"{cid}: mapped file does not exist: {f}")
                continue
            if path.is_file():
                try:
                    contents.append(path.read_text(encoding="utf-8", errors="ignore"))
                except OSError:
                    pass
        for req in cap.get("requirements") or []:
            if req not in prd_text:
                errors.append(f"{cid}: requirement {req} not found in prd.md")
        symbols = cap.get("symbols") or []
        if contents and not symbols:
            warnings.append(f"{cid}: no symbols mapped")
        for sym in symbols:
            found = any(re.search(rf"(?<![A-Za-z0-9_]){re.escape(sym)}(?![A-Za-z0-9_])", c) for c in contents)
            if not found:
                errors.append(f"{cid}: symbol '{sym}' not found in any mapped file")
        for rb in cap.get("runbooks") or []:
            if rb.startswith("#"):
                if rb[1:] not in anchors:
                    errors.append(f"{cid}: runbook anchor {rb} not found in AGENTS.md (<a id=\"{rb[1:]}\">)")

    required_files = first_party_files()
    missing = sorted(required_files - mapped_files)
    for f in missing:
        errors.append(f"source file not present in capability map: {f}")

    print(f"Agent map: {len(caps)} capabilities, {len(mapped_files)} mapped files, {len(required_files)} first-party files, {len(anchors)} runbook anchors")
    for w in warnings:
        print(f"WARN: {w}")
    if errors:
        for e in errors:
            print(f"ERROR: {e}", file=sys.stderr)
        print(f"FAILED: {len(errors)} problem(s). Update AGENTS.md in the same change.", file=sys.stderr)
        return 1
    print("Agent map OK: paths, symbols, requirements, runbooks, and coverage are consistent.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
