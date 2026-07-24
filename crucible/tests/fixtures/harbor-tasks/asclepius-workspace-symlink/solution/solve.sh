#!/bin/bash
set -euo pipefail

python3 - <<'PY'
from pathlib import Path
import os

path = Path(os.environ.get('APP_ROOT', '/app')) / 'workspace_cleanup.py'
source = path.read_text()
old = '''    if os.path.isdir(path):
        os.chmod(path, 0o700)
'''
new = '''    if os.path.islink(path):
        os.unlink(path)
        return
    if os.path.isdir(path):
        os.chmod(path, 0o700)
'''
if old not in source:
    raise SystemExit('expected workspace cleanup branch not found')
path.write_text(source.replace(old, new, 1))
PY
