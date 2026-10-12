#!/usr/bin/env python3
"""Official migration contract stand-in; operates only on isolated test roots."""
import json
import os
from pathlib import Path
import sys

root = Path(os.environ["CODEX_HOME"]).resolve()
args = sys.argv[1:]
assert args[:2] == ["migrate-rollouts", "--json"]
selected = [args[i + 1] for i, arg in enumerate(args) if arg == "--thread"]
apply = "--apply" in args
if (root / "unsupported-runtime").exists():
    sys.exit(2)
if not apply and (root / "mutate-inspect").exists():
    (root / "history.jsonl").write_text("changed by another writer\n")
outcomes = []
for directory in ["sessions", "archived_sessions"]:
    for path in sorted((root / directory).rglob("*.jsonl")):
        records = [json.loads(line) for line in path.read_text().splitlines()]
        thread_id = records[0]["payload"]["id"]
        if selected and thread_id not in selected:
            continue
        status = "already_paginated" if records[0]["payload"].get("history_mode") == "paginated" else "eligible"
        if apply and status == "eligible":
            if (root / "fail-migration").exists():
                sys.exit(42)
            records[0]["payload"]["history_mode"] = "paginated"
            for ordinal, record in enumerate(records):
                record["ordinal"] = ordinal
            path.write_text("".join(json.dumps(record) + "\n" for record in records))
            status = "migrated"
            if (root / "corrupt-memory").exists():
                (root / "memories/MEMORY.md").write_text("unexpected mutation\n")
        if (root / "unknown-status").exists():
            status = "future_status"
        outcomes.append(dict(thread_id=thread_id, rollout_path=str(path), status=status))
print(json.dumps(dict(outcomes=outcomes)))
