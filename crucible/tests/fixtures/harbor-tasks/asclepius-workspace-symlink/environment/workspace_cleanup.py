"""Filesystem cleanup for disposable workspaces."""

import os
import shutil


def cleanup_workspace(path: str) -> None:
    """Remove a workspace path after a job finishes."""
    if os.path.isdir(path):
        os.chmod(path, 0o700)
        shutil.rmtree(path)
    elif os.path.exists(path):
        os.unlink(path)
