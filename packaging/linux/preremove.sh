#!/bin/sh
set -eu
# Leave a running service alone during upgrades.
case "${1:-}" in
  upgrade|1|[2-9]) exit 0 ;;
esac
if command -v systemctl >/dev/null 2>&1 && [ -d /run/systemd/system ]; then
  systemctl disable --now orch-server.service || :
fi
