#!/bin/sh
set -eu
workspace=$(pwd -P)
unset PRIME_AGENT_KERNEL_PYTHON PRIME_TASK_WORKSPACE
unset OPENROUTER_API_KEY OPENAI_API_KEY ANTHROPIC_API_KEY GEMINI_API_KEY GOOGLE_API_KEY XAI_API_KEY ZAI_API_KEY
exec bwrap --die-with-parent --unshare-net --proc /proc --dev /dev \
  --ro-bind /usr /usr --ro-bind /bin /bin --ro-bind /lib /lib --ro-bind /lib64 /lib64 \
  --bind "$workspace" /workspace --chdir /workspace \
  python3 "$@"
