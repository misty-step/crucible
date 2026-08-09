#!/bin/sh
set -eu
workspace=$(pwd -P)
exec env -i HOME=/tmp PATH=/usr/bin:/bin LANG=C.UTF-8 \
  bwrap --die-with-parent --unshare-user --uid 0 --gid 0 --unshare-net --proc /proc --dev /dev \
  --ro-bind /usr /usr --ro-bind /bin /bin --ro-bind /lib /lib --ro-bind /lib64 /lib64 \
  --bind "$workspace" /workspace --chdir /workspace \
  python3 "$@"
