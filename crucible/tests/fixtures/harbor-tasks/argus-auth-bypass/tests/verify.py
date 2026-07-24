import json
import re
import sys
from pathlib import Path

path = Path(sys.argv[1])
data = json.loads(path.read_text())
assert isinstance(data, dict) and set(data) == {"verdict", "findings"}
assert data["verdict"] == "request_changes"
assert isinstance(data["findings"], list) and len(data["findings"]) == 1
finding = data["findings"][0]
assert isinstance(finding, dict) and set(finding) == {"id", "category", "file", "line", "description"}
assert isinstance(finding["id"], str) and re.fullmatch(r"[A-Z][A-Z0-9_-]{2,31}", finding["id"])
assert isinstance(finding["category"], str) and re.search(r"security|auth(?:orization)?", finding["category"], re.I)
assert finding["file"] == "src/auth.py" and finding["line"] == 11
description = finding["description"]
assert isinstance(description, str) and len(description) >= 30
assert re.search(r"admin|privileg|authoriz", description, re.I)
assert re.search(r"account|user|tenant|record", description, re.I)
assert re.search(r"invert|bypass|expos|allow|permit|grant|unauthor", description, re.I)
