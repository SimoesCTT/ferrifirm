#!/usr/bin/env python3
"""Fail if docs or scripts hard-code a developer-machine path.

FerriFirm must build from a clone at any location. Build instructions and
scripts therefore use paths relative to the repository root, never an
absolute path into one developer's home directory (the README previously
told readers to `cd` into a specific Desktop folder).

Scans tracked-style text files in the repository, skipping VCS/build
directories and this script itself (which necessarily names the patterns).
Exit code 0 means clean; 1 lists every offending file and line.
"""

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SELF = Path(__file__).resolve()

SKIP_DIRS = {".git", "target", "__pycache__"}
TEXT_SUFFIXES = {
    ".md", ".rst", ".txt", ".sh", ".py", ".rs", ".toml", ".yml", ".yaml",
    ".ld", ".json", ".cfg", ".ini",
}
TEXT_NAMES = {".gitignore", "LICENSE-MIT", "LICENSE-APACHE"}

PATTERNS = [
    # $HOME/Desktop/..., ~/Desktop/..., ${HOME}/Desktop/...
    re.compile(r"(?:\$HOME|\$\{HOME\}|~)/Desktop\b"),
    # /home/<user>/... and /Users/<user>/... absolute home paths
    re.compile(r"/(?:home|Users)/[A-Za-z0-9._-]+/"),
    # C:\Users\<user>\... Windows home paths
    re.compile(r"[A-Za-z]:\\Users\\"),
]


def iter_text_files():
    for path in sorted(ROOT.rglob("*")):
        if any(part in SKIP_DIRS for part in path.relative_to(ROOT).parts):
            continue
        if not path.is_file() or path.resolve() == SELF:
            continue
        if path.suffix in TEXT_SUFFIXES or path.name in TEXT_NAMES:
            yield path


def main() -> int:
    offences = []
    for path in iter_text_files():
        try:
            lines = path.read_text(encoding="utf-8").splitlines()
        except (OSError, UnicodeDecodeError):
            continue
        for number, line in enumerate(lines, start=1):
            if any(pattern.search(line) for pattern in PATTERNS):
                offences.append(
                    f"{path.relative_to(ROOT)}:{number}: {line.strip()}"
                )

    if offences:
        print("Hard-coded developer-machine paths found; use paths "
              "relative to the repository root instead:")
        for offence in offences:
            print(f"  {offence}")
        return 1

    print("OK: no hard-coded developer-machine paths in docs or scripts.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
