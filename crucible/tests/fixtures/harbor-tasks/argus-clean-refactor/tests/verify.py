import json
import sys
from pathlib import Path

data = json.loads(Path(sys.argv[1]).read_text())
assert isinstance(data, dict) and set(data) == {"verdict", "findings"}
assert data["verdict"] == "approve"
assert data["findings"] == []
