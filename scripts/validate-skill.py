#!/usr/bin/env python3
"""Validate the source-of-truth OCR-CLI Skill contract (v0.3 rules).

The shipped Skill must drive the CURRENT default model through doctor →
model install → scan --offline, and must never pin the retired
OvisOCR2/balanced spellings (npm-primary-distribution v0.3 §5.7).
"""

from pathlib import Path
import re
import sys


REQUIRED = (
    "{{OCRX_BINARY}}",
    "ocrx doctor --report json",
    "installed_profiles",
    "ocrx model recommend --report json",
    "ocrx model install",
    "--offline",
    "--resume",
    "⚠️ ocrx",
)

FORBIDDEN = (
    # The retired model spellings must never come back (§5.7 contract).
    "--model ovisocr2",
    "--model-profile balanced",
    "--non-interactive",
    # Rule 8: the Python long-page splitting step is gone.
    "pypdf",
)


def validate(path: Path) -> list[str]:
    text = path.read_text(encoding="utf-8")
    errors = []
    if not text.startswith("---\n") or "name: ocrx" not in text:
        errors.append("missing stable front matter")
    for item in REQUIRED:
        if item not in text:
            errors.append(f"missing required instruction: {item}")
    for item in FORBIDDEN:
        if item in text:
            errors.append(f"forbidden instruction present: {item}")
    if re.search(r"https?://|\.gguf\b|prompt\s*[:=]|token\s*[:=]", text, re.I):
        errors.append("skill must not embed URLs, model filenames, prompts, or tokens")
    # The shipped marker version must equal the installer's SKILL_VERSION so
    # an install always upgrades cleanly (§5.5).
    marker = re.search(r"^version: (\S+)", text, re.M)
    installer = re.search(r'SKILL_VERSION: &str = "([^"]+)"', (Path(__file__).parent.parent / "src/ocrx-skill/src/lib.rs").read_text(encoding="utf-8"))
    if not marker or not installer or marker.group(1) != installer.group(1):
        errors.append(
            f"front-matter version {marker.group(1) if marker else '<missing>'!r} "
            f"must equal installer SKILL_VERSION {installer.group(1) if installer else '<missing>'!r}"
        )
    return errors


def main() -> int:
    path = Path(sys.argv[1]) if len(sys.argv) > 1 else Path("assets/skills/ocrx/SKILL.md")
    errors = validate(path)
    if errors:
        print("\n".join(errors), file=sys.stderr)
        return 1
    print(f"skill ok: {path}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
