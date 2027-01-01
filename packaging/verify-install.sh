#!/usr/bin/env bash
# Run only on a clean Linux release builder. Install inside a disposable
# container without systemd, a host socket or a writable checkout.
set -euo pipefail
shopt -s nullglob
case "${1:-}" in
  deb) image=ubuntu:24.04 ;;
  rpm) image=fedora:43 ;;
  apk) image=alpine:latest ;;
  *) echo "Usage: $0 deb|rpm|apk" >&2; exit 2 ;;
esac
artifacts=(dist/orch*."$1")
[[ ${#artifacts[@]} == 1 && -s "${artifacts[0]}" ]]
docker run --rm -i \
  --mount "type=bind,src=$PWD/${artifacts[0]},dst=/tmp/orch.$1,readonly" \
  --mount "type=bind,src=$PWD/packaging/smoke.py,dst=/tmp/smoke.py,readonly" \
  -e ORCH_BUILD_VERSION -e ORCH_BUILD_COMMIT -e ORCH_BUILD_DATE \
  "$image" sh -es -- "$1" <<'INSTALL'
case "$1" in
  deb)
    apt-get update
    DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends python3 /tmp/orch.deb
    ;;
  rpm) dnf -y install python3 /tmp/orch.rpm ;;
  apk)
    apk add --no-cache python3
    apk add --no-cache --allow-untrusted /tmp/orch.apk
    ;;
esac
test -f /usr/lib/systemd/system/orch-server.service
test "$(stat -c %a /etc/orch/env)" = 600
python3 /tmp/smoke.py /usr/bin --release
case "$1" in
  deb) apt-get purge -y orch ;;
  rpm) dnf -y remove orch ;;
  apk) apk del orch ;;
esac
test ! -e /usr/bin/orch-server
INSTALL
