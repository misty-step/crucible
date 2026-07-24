#!/bin/bash
set -euo pipefail

python3 - <<'PY'
from pathlib import Path
import os

path = Path(os.environ.get('APP_ROOT', '/app')) / 'repository.py'
source = path.read_text()
old = '    slug = f"{owner}/{name}"\n'
new = '    slug = f"{owner.lower()}/{name.lower()}"\n'
if old not in source:
    raise SystemExit('expected repository preparation line not found')
path.write_text(source.replace(old, new, 1))
PY
