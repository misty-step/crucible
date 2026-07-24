Repair the cleanup helper after this review finding:

> Workspace cleanup follows directory symlinks: it chmods the outside target and then attempts recursive deletion. Removing a workspace symlink must never mutate or delete anything outside the workspace.

Update only `workspace_cleanup.py`. A symlink must be unlinked as a link before directory handling, while regular directories and files keep their existing cleanup behavior. The verifier checks outside-target contents and mode, link removal, and ordinary workspace cleanup.
