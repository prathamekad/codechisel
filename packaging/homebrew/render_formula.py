"""Render the Homebrew formula from a release's SHA256SUMS.txt.

Replaces `{{version}}` and `{{sha256:<asset>}}` in the template. Fails if the version is
malformed, an asset has no checksum, or any placeholder is left over.
"""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path

TEMPLATE = Path(__file__).with_name("codechisel.rb.tmpl")
PLACEHOLDER = re.compile(r"\{\{(version|sha256:[^}]+)\}\}")
CHECKSUM_LINE = re.compile(r"^([0-9a-fA-F]{64}) [ *](.+)$")
VERSION = re.compile(r"\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?")


def parse_checksums(text: str) -> dict[str, str]:
    checksums = {}
    for line in text.splitlines():
        match = CHECKSUM_LINE.match(line.rstrip())
        if match:
            checksums[match.group(2)] = match.group(1).lower()
    return checksums


def render(template: str, version: str, checksums: dict[str, str]) -> str:
    if version.startswith("v"):
        version = version[1:]
    # fullmatch: `$` would also match before a trailing newline and split the formula.
    if not VERSION.fullmatch(version):
        raise ValueError(f"not a release version: {version!r}")

    def substitute(match: re.Match) -> str:
        key = match.group(1)
        if key == "version":
            return version
        asset = key.split(":", 1)[1]
        if asset not in checksums:
            raise ValueError(f"SHA256SUMS.txt has no entry for {asset}")
        return checksums[asset]

    formula = PLACEHOLDER.sub(substitute, template)
    if "{{" in formula:
        raise ValueError("template has an unrendered placeholder")
    return formula


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--version", required=True, help="release version or tag, e.g. v0.1.0")
    parser.add_argument("--checksums", required=True, type=Path, help="path to SHA256SUMS.txt")
    parser.add_argument("--template", type=Path, default=TEMPLATE)
    parser.add_argument("--output", type=Path, help="write here instead of stdout")
    args = parser.parse_args(argv)
    try:
        formula = render(
            args.template.read_text(encoding="utf-8"),
            args.version,
            parse_checksums(args.checksums.read_text(encoding="utf-8")),
        )
    except (OSError, ValueError) as err:
        print(f"render_formula: {err}", file=sys.stderr)
        return 1
    if args.output:
        args.output.write_text(formula, encoding="utf-8")
    else:
        sys.stdout.write(formula)
    return 0


if __name__ == "__main__":
    sys.exit(main())
