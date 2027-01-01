#!/bin/sh
set -eu
if command -v systemctl >/dev/null 2>&1 && [ -d /run/systemd/system ]; then
  systemctl daemon-reload
  echo "Set ORCH_TOKEN in /etc/orch/env before enabling orch-server.service."
fi
