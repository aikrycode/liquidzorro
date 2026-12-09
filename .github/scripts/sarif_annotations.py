"""Prints CodeQL's findings as workflow annotations.

Code-scanning alerts can only be read with a login; a check run's
annotations are public. GitHub keeps at most 10 annotations of a kind per
step, so each step prints one slice: `sarif_annotations.py <dir> <slice>`
prints findings 10*slice to 10*slice+9.
"""

import json
import sys
from pathlib import Path

LEVEL = {"error": "error", "warning": "warning"}


def findings(folder: Path):
    for sarif in sorted(folder.glob("*.sarif")):
        for run in json.loads(sarif.read_text(encoding="utf-8")).get("runs", []):
            for r in run.get("results", []):
                loc = (r.get("locations") or [{}])[0].get("physicalLocation", {})
                yield (
                    LEVEL.get(r.get("level", "warning"), "notice"),
                    loc.get("artifactLocation", {}).get("uri", "?"),
                    loc.get("region", {}).get("startLine", 1),
                    r.get("ruleId", "?"),
                    r.get("message", {}).get("text", "").replace("\n", " ")[:300],
                )


def main() -> None:
    folder, part = Path(sys.argv[1]), int(sys.argv[2])
    found = list(findings(folder))
    if part == 0:
        print(f"{len(found)} CodeQL finding(s)")
    for level, path, line, rule, text in found[part * 10:(part + 1) * 10]:
        print(f"::{level} file={path},line={line}::{rule}: {text}")


if __name__ == "__main__":
    main()
