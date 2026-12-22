#!/usr/bin/env python3
"""Adds a line to /data/imports.csv after every import.

Orchard starts this program once for each event and gives it the event as JSON on
standard input. The first line that it prints is shown in Orchard. It sees its own
folder as /addon, a place that stays as /data, and the import folder as /archive.
"""

import csv
import json
import os
import sys
from datetime import datetime, timezone

event = json.load(sys.stdin)
if event["kind"] == "test":
    print("The import log works.")
    sys.exit()

size = 0
for folder, _, names in os.walk("/archive"):
    for name in names:
        size += os.lstat(os.path.join(folder, name)).st_size

table = "/data/imports.csv"
is_new = not os.path.exists(table)
with open(table, "a", newline="") as file:
    lines = csv.writer(file)
    if is_new:
        lines.writerow(["finished", "files", "failed", "folder_bytes"])
    finished = datetime.fromtimestamp(event["at"] / 1000, timezone.utc)
    lines.writerow(
        [finished.isoformat(timespec="seconds"), event["files"], event["failed"], size]
    )
print(f"{event['files']} files noted.")
