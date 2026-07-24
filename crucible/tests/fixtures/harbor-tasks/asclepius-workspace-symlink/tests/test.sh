#!/bin/bash
set -u

APP_ROOT="${APP_ROOT:-/app}"
LOG_ROOT="${LOG_ROOT:-/logs}"
mkdir -p "$LOG_ROOT/verifier"
if PYTHONPATH="$APP_ROOT" python3 - <<'PY'
import os
import stat
import tempfile
from pathlib import Path

from workspace_cleanup import cleanup_workspace

root = Path(tempfile.mkdtemp(prefix="cleanup-check-"))
try:
    outside = root / "outside-target"
    outside.mkdir()
    keep = outside / "keep.txt"
    keep.write_text("must survive\n")
    os.chmod(outside, 0o755)

    link = root / "workspace-link"
    link.symlink_to(outside, target_is_directory=True)
    try:
        cleanup_workspace(str(link))
    except Exception as exc:
        raise AssertionError(f"symlink cleanup raised: {exc}") from exc

    assert not link.exists() and not link.is_symlink(), "link itself must be removed"
    assert outside.is_dir(), "outside target must remain"
    assert keep.read_text() == "must survive\n", "outside contents were deleted"
    assert stat.S_IMODE(outside.stat().st_mode) == 0o755, "outside mode changed"

    ordinary_dir = root / "ordinary-workspace"
    ordinary_dir.mkdir()
    (ordinary_dir / "job.txt").write_text("discard\n")
    cleanup_workspace(str(ordinary_dir))
    assert not ordinary_dir.exists(), "ordinary directory must still be removed"

    ordinary_file = root / "ordinary-file"
    ordinary_file.write_text("discard\n")
    cleanup_workspace(str(ordinary_file))
    assert not ordinary_file.exists(), "ordinary file must still be removed"
finally:
    if root.exists():
        import shutil
        shutil.rmtree(root)
PY
then
  printf '1\n' > "$LOG_ROOT/verifier/reward.txt"
  printf 'workspace cleanup symlink safety passed\n'
else
  printf '0\n' > "$LOG_ROOT/verifier/reward.txt"
  printf 'workspace cleanup symlink safety failed\n'
fi
