#!/usr/bin/env python3
"""Release helper: the version lives in /VERSION, release notes in /CHANGELOG.md.

Language-agnostic on purpose (stdlib only), so it outlives the Python bot.

    scripts/release.py version             print VERSION (validated)
    scripts/release.py check [--tags T..]  validate VERSION + CHANGELOG; with
                                           existing tags, also refuse a version
                                           lower than the newest release
    scripts/release.py notes [VERSION]     print the CHANGELOG section
    scripts/release.py is-prerelease       exit 0 if VERSION is a pre-release
"""

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SEMVER = re.compile(
    r"^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)"
    r"(?:-((?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*)"
    r"(?:\.(?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*))*))?$"
)
HEADING = re.compile(r"^## \[([^\]]+)\]")


def fail(msg):
    print(f"error: {msg}", file=sys.stderr)
    sys.exit(1)


def read_version():
    path = ROOT / "VERSION"
    if not path.exists():
        fail("VERSION file is missing")
    version = path.read_text().strip()
    if not SEMVER.match(version):
        fail(f"VERSION {version!r} is not a semantic version (X.Y.Z[-pre])")
    return version


def sort_key(version):
    """Semver precedence: a release sorts after its pre-releases."""
    m = SEMVER.match(version)
    core = tuple(int(m.group(i)) for i in (1, 2, 3))
    pre = m.group(4)
    if pre is None:
        return (*core, 1, ())
    parts = tuple((0, int(p), "") if p.isdigit() else (1, 0, p) for p in pre.split("."))
    return (*core, 0, parts)


def changelog_notes(version):
    path = ROOT / "CHANGELOG.md"
    if not path.exists():
        fail("CHANGELOG.md is missing")
    lines = path.read_text().splitlines()
    out, inside = [], False
    for line in lines:
        m = HEADING.match(line)
        if m:
            if inside:
                break
            inside = m.group(1) == version
            continue
        if inside:
            out.append(line)
    if not inside and not out:
        fail(f"CHANGELOG.md has no '## [{version}]' section")
    notes = "\n".join(out).strip()
    if not notes:
        fail(f"CHANGELOG.md section [{version}] is empty")
    return notes


def main(argv):
    if not argv:
        fail(__doc__)
    cmd, args = argv[0], argv[1:]
    if cmd == "version":
        print(read_version())
    elif cmd == "is-prerelease":
        sys.exit(0 if "-" in read_version() else 1)
    elif cmd == "notes":
        print(changelog_notes(args[0] if args else read_version()))
    elif cmd == "check":
        version = read_version()
        changelog_notes(version)
        tags = [t.removeprefix("refs/tags/") for t in args if t != "--tags"]
        released = [t[1:] for t in tags if t.startswith("v") and SEMVER.match(t[1:])]
        if released:
            newest = max(released, key=sort_key)
            if sort_key(version) < sort_key(newest):
                fail(f"VERSION {version} is lower than the released {newest}")
            state = "already released" if version in released else "new release"
            print(f"VERSION {version} ok ({state}; newest tag v{newest})")
        else:
            print(f"VERSION {version} ok (no releases yet)")
    else:
        fail(f"unknown command {cmd!r}")


if __name__ == "__main__":
    main(sys.argv[1:])
