#!/usr/bin/env bash
# Run only in a Linux release checkout. APK uses a separate, native musl build.
set -euo pipefail
arch=$(uname -m)
case "$arch" in
  x86_64) arch=amd64 ;;
  aarch64) arch=arm64 ;;
  *) echo "Unsupported arch: $arch" >&2; exit 1 ;;
esac
version=${1#v}
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+([-+][0-9a-zA-Z.+-]+)?$ ]] || exit 2
mkdir -p dist
stage=$(mktemp -d "$PWD/dist/stage-XXXXXXXX")
trap 'rm -rf "$stage"' EXIT
cp -R packaging/linux packaging/nfpm.yaml packaging/README.md packaging/MXC-LICENSE.md "$stage/"
mkdir "$stage/out"
package() {
  docker run --rm -u "$(id -u):$(id -g)" -v "$stage:/work" -w /work \
    -e ARCH="$arch" -e VERSION="$version" \
    ghcr.io/goreleaser/nfpm:v2.49.2 package -f nfpm.yaml -p "$1" -t /work/out/
  mv "$stage/out/"*."$1" dist/
}
if [[ "${2:-gnu}" == "apk" ]]; then
  docker build -f packaging/alpine.Dockerfile --output "type=local,dest=$stage" \
    --build-arg ORCH_BUILD_VERSION --build-arg ORCH_BUILD_COMMIT --build-arg ORCH_BUILD_DATE .
  docker run --rm -v "$stage:/work:ro" -w /work alpine:latest \
    sh -ec 'apk add --no-cache libgcc libssl3 libcrypto3 && ./orch-server --help >/dev/null && ./orch --help >/dev/null'
  package apk
else
  cp target/release/{orch,orch-server,orch-lsp,orch-vpn} "$stage/"
  package deb
  package rpm
fi
