#!/usr/bin/env bash
# Privileged nested daemons are confined to the disposable GitHub-hosted
# release runner. Each voter gets a private Unix socket, no TCP listener.
set -euo pipefail
[[ ${GITHUB_ACTIONS:-} == true && ${ORCH_CI_ENVIRONMENT:-} == github-hosted ]]
[[ ${RUNNER_OS:-} == Linux && -x "$1/orch-server" && -x "$1/orch" ]]
[[ -z ${DOCKER_HOST:-} && -z ${DOCKER_CONTEXT:-} ]]
[[ "$(docker context inspect --format '{{.Endpoints.docker.Host}}')" == unix://* ]]
image=alpine:3.21
docker image inspect "$image" >/dev/null
docker pull docker:28-dind
sockets=$(mktemp -d /tmp/orch-dind.XXXXXXXX)
engines=()
cleanup() {
  for engine in "${engines[@]}"; do
    docker rm -fv "$engine" >/dev/null || true
  done
  # Only remove the three paths created above. Daemon data lives in anonymous
  # Docker volumes, which are removed with their respective containers.
  for dir in "$sockets"/node-{1,2,3}; do
    [[ -d "$dir" ]] || continue
    rm -f -- "$dir/docker.sock"
    rmdir -- "$dir"
  done
  rmdir -- "$sockets"
}
trap cleanup EXIT
for i in 1 2 3; do
  dir="$sockets/node-$i"
  mkdir -m 700 "$dir"
  id=$(docker run -d --privileged --network none \
    --mount "type=bind,src=$dir,dst=/engine" --entrypoint dockerd docker:28-dind \
    --host=unix:///engine/docker.sock --storage-driver=vfs --iptables=false --ip6tables=false)
  engines+=("$id")
  engine=(docker --host "unix://$dir/docker.sock")
  for attempt in {1..60}; do
    if docker exec "$id" test -S /engine/docker.sock; then
      docker exec "$id" chown "$(id -u):$(id -g)" /engine/docker.sock
      if "${engine[@]}" info >/dev/null 2>&1; then break; fi
    fi
    sleep 1
  done
  "${engine[@]}" info >/dev/null || { docker logs "$id"; exit 1; }
  # The inner engine has no outbound network. Exercise cached-image fallback.
  docker image save "$image" | "${engine[@]}" image load
done
pwsh -NoProfile -File scripts/rust-smoke.ps1 -BinDir "$1" \
  -Cluster -DindRoot "$sockets" -Image "$image" -TimeoutSeconds 180
