"""
The running build's version and commit.

Release images get both baked in at build time (CORTANA_VERSION and
CORTANA_COMMIT, set from the git tag and sha by the release workflow). A local
checkout falls back to the VERSION file, marked "+local" because the code may
be ahead of that release.
"""

import os
from pathlib import Path

_VERSION_FILE = Path(__file__).resolve().parents[2] / "VERSION"


def _local_version():
    try:
        return f"{_VERSION_FILE.read_text().strip()}+local"
    except OSError:
        return "0.0.0+unknown"


VERSION = os.environ.get("CORTANA_VERSION") or _local_version()
COMMIT = os.environ.get("CORTANA_COMMIT") or "unknown"
