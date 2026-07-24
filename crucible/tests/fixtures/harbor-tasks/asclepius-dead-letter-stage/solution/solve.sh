#!/bin/bash
set -euo pipefail

python3 - <<'PY'
from pathlib import Path
import os

path = Path(os.environ.get('APP_ROOT', '/app')) / 'dead_letter.py'
source = path.read_text()
old = '    return stage not in RETIRED_STAGES\n'
new = '    return stage in ACTIVE_RETRY_STAGES\n'
if old not in source:
    raise SystemExit('expected dead-letter policy line not found')
path.write_text(source.replace(old, new, 1))
PY
