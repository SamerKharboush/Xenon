#!/usr/bin/env python3
"""Licence gate for the `amphion-rt` runtime pack.

Scans every installed distribution's `.dist-info/METADATA` and fails the
build on GPL / AGPL (any version). LGPL is accepted only when an explicit
allow-list file names that distribution. Unknown / unparsable licences are
reported and fail too, so nothing ships unreviewed — unless a reviewed
override map (`licence-overrides.txt`, dist -> SPDX verified from the
wheel's own LICENSE file) names that distribution. Overrides apply only to
"unknown" metadata; they can never whitewash a GPL/LGPL licence.

Usage:
  python3 scripts/amphion-runtime/licence-gate.py <site-packages-dir> \
      [--allow scripts/amphion-runtime/licence-allow.txt] \
      [--overrides scripts/amphion-runtime/licence-overrides.txt] \
      [--out amphion-licences.md]

Exit code 0 = gate passed (a table is printed either way).
"""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path

# Known permissive licenses (normalized, lowercase). Anything else is either
# copyleft (gated) or unknown (gated).
PERMISSIVE = {
    "0bsd",
    "afl-3.0",
    "apache-1.1",
    "apache-2",
    "apache-2.0",
    "apache license 2.0",
    "artistic-2.0",
    "bsd",
    "bsd license",
    "bsd-2-clause",
    "bsd-3-clause",
    "bsd-3-clause-clear",
    "bsd-4-clause",
    "bsd-like",
    "bsl-1.0",
    "cc0-1.0",
    "cnri-python",
    "curl",
    "isc",
    "iscl",
    "mit",
    "mit-0",
    "mpl-1.1",
    "mpl-2",
    "mpl-2.0",
    "mozilla public license 2.0 (mpl 2.0)",
    "openssl",
    "psf-2.0",
    "python software foundation license",
    "unlicense",
    "zlib",
    "zlib/libpng",
}

# `Classifier: License :: OSI Approved :: <name>` → normalized expression.
CLASSIFIERS = {
    "BSD License": "bsd-3-clause",
    "MIT License": "mit",
    "MIT No Attribution License (MIT-0)": "mit-0",
    "Apache Software License": "apache-2.0",
    "ISC License (ISCL)": "isc",
    "Mozilla Public License 2.0 (MPL 2.0)": "mpl-2.0",
    "Python Software Foundation License": "psf-2.0",
    "Zope Public License": "zpl",
    "zlib/libpng License": "zlib",
    "The Unlicense (Unlicense)": "unlicense",
    "GNU General Public License (GPL)": "gpl",
    "GNU General Public License v2 (GPLv2)": "gpl-2.0",
    "GNU General Public License v2 or later (GPLv2+)": "gpl-2.0+",
    "GNU General Public License v3 (GPLv3)": "gpl-3.0",
    "GNU General Public License v3 or later (GPLv3+)": "gpl-3.0+",
    "GNU Lesser General Public License v2 (LGPLv2)": "lgpl-2.0",
    "GNU Lesser General Public License v2 or later (LGPLv2+)": "lgpl-2.0+",
    "GNU Lesser General Public License v3 (LGPLv3)": "lgpl-3.0",
    "GNU Lesser General Public License v3 or later (LGPLv3+)": "lgpl-3.0+",
    "GNU Affero General Public License v3": "agpl-3.0",
    "GNU Affero General Public License v3 or later (AGPLv3+)": "agpl-3.0+",
}


def normalize(text: str) -> str:
    return " ".join(text.strip().lower().replace("_", "-").split())


def canonical_name(name: str) -> str:
    return re.sub(r"[-_.]+", "-", name.strip().lower())


def family(expression: str) -> str:
    text = normalize(expression)
    if "lesser" in text or "lgpl" in text:
        return "lgpl"
    if "affero" in text or "agpl" in text:
        return "agpl"
    if "gpl" in text or "gnu general public" in text:
        return "gpl"
    if text in PERMISSIVE:
        return "permissive"
    if text in {"", "unknown", "n/a", "none"}:
        return "unknown"
    # Strip a version suffix (`bsd-3-clause`, `mit-0`, `mpl-2.0`) and retry.
    base = text.split(" ")[0].rstrip("+")
    if base in PERMISSIVE:
        return "permissive"
    # Common full names.
    for token in ("bsd", "mit", "isc", "apache", "mozilla", "zlib", "public domain", "unlicense"):
        if token in text:
            return "permissive"
    return "unknown"


def metadata_fields(path: Path) -> tuple[str, list[str]]:
    license_keys = ("license-expression", "license")
    classifiers: list[str] = []
    expression = ""
    for line in path.read_text(encoding="utf-8", errors="replace").splitlines():
        if line.startswith("Classifier:"):
            classifiers.append(line.split(":", 1)[1].strip())
        elif ":" in line and line.split(":", 1)[0].strip().lower() in license_keys:
            value = line.split(":", 1)[1].strip()
            # A multi-line `License:` body folds continuation lines; the
            # expression line is the first non-empty one.
            if not expression and value:
                expression = value
    return expression, classifiers


def resolve_expression(expression: str, classifiers: list[str]) -> str:
    if expression:
        return expression
    for classifier in classifiers:
        if classifier.startswith("License ::"):
            tail = classifier.split("::")[-1].strip()
            if tail in CLASSIFIERS:
                return CLASSIFIERS[tail]
            if family(tail) != "unknown":
                return tail
    return ""


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("site_packages", type=Path)
    parser.add_argument(
        "--allow",
        type=Path,
        default=Path(__file__).with_name("licence-allow.txt"),
        help="explicit LGPL allow-list (one distribution name per line)",
    )
    parser.add_argument(
        "--overrides",
        type=Path,
        default=Path(__file__).with_name("licence-overrides.txt"),
        help="reviewed dist -> SPDX overrides for unknown metadata licences",
    )
    parser.add_argument("--out", type=Path, default=None)
    args = parser.parse_args()

    site = args.site_packages
    if not site.is_dir():
        print(f"error: site-packages directory not found: {site}", file=sys.stderr)
        return 2

    allow_entries: set[str] = set()
    if args.allow.is_file():
        for raw in args.allow.read_text(encoding="utf-8").splitlines():
            line = raw.split("#", 1)[0].strip()
            if line:
                allow_entries.add(normalize(line))

    overrides: dict[str, str] = {}
    if args.overrides.is_file():
        for raw in args.overrides.read_text(encoding="utf-8").splitlines():
            line = raw.split("#", 1)[0].strip()
            if not line:
                continue
            parts = line.split()
            if len(parts) >= 2:
                overrides[canonical_name(parts[0])] = parts[1]

    rows: list[tuple[str, str, str]] = []
    for dist in sorted(site.glob("*.dist-info")):
        name = dist.name.split("-")[0]
        metadata = dist / "METADATA"
        if not metadata.is_file():
            rows.append((name, "missing METADATA", "unknown"))
            continue
        expression, classifiers = metadata_fields(metadata)
        resolved = resolve_expression(expression, classifiers)
        kind = family(resolved)
        if kind == "unknown" and canonical_name(name) in overrides:
            resolved = overrides[canonical_name(name)]
            kind = family(resolved)
            rows.append((name, f"{resolved} (override)", kind))
            continue
        rows.append((name, resolved or "unknown", kind))

    blocked = [row for row in rows if row[2] in {"gpl", "agpl"}]
    lgpl = [row for row in rows if row[2] == "lgpl"]
    unknown = [row for row in rows if row[2] == "unknown"]

    lgpl_denied = [row for row in lgpl if normalize(row[0]) not in allow_entries]

    report = ["| distribution | license | verdict |", "| --- | --- | --- |"]
    for name, expression, kind in rows:
        if kind in {"gpl", "agpl"}:
            verdict = f"FAIL {kind.upper()}"
        elif kind == "lgpl":
            verdict = "ALLOW-LISTED" if normalize(name) in allow_entries else "FAIL LGPL"
        elif kind == "unknown":
            verdict = "FAIL unknown"
        else:
            verdict = "OK"
        report.append(f"| {name} | {expression} | {verdict} |")
    report_text = "\n".join(report) + "\n"

    print(report_text, end="")
    for kind, names in (("GPL/AGPL", blocked), ("LGPL not allow-listed", lgpl_denied)):
        for name, expression, _ in names:
            print(f"error: {kind}: {name} ({expression})", file=sys.stderr)
    for name, expression, _ in unknown:
        print(f"error: unknown license: {name} ({expression})", file=sys.stderr)
    if lgpl:
        print(
            "note: LGPL distributions must be listed explicitly in "
            f"{args.allow}",
            file=sys.stderr,
        )

    if args.out:
        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_text(report_text, encoding="utf-8")

    return 1 if blocked or lgpl_denied or unknown else 0


if __name__ == "__main__":
    raise SystemExit(main())