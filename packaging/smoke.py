"""Check the packaged CLI and server using only temporary storage and loopback."""
import argparse
import json
import os
import secrets
import socket
import subprocess
import tarfile
import tempfile
import time
import urllib.request
import zipfile
from pathlib import Path


BINARIES = ("orch", "orch-server", "orch-lsp", "orch-vpn")


def check(directory, release):
    suffix = ".exe" if os.name == "nt" else ""
    cli = directory / ("orch" + suffix)
    server = directory / ("orch-server" + suffix)
    for binary in BINARIES:
        path = directory / (binary + suffix)
        if not path.is_file() or not os.access(path, os.X_OK):
            raise RuntimeError(f"missing executable {path}")
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        host = "127.0.0.1:" + str(sock.getsockname()[1])
    url = "http://" + host
    env = {k: v for k, v in os.environ.items() if not k.upper().startswith(("ORCH_", "OTEL_"))}
    env.update(ORCH_TOKEN=secrets.token_hex(32), ORCH_ADMIN_TOKEN=secrets.token_hex(32),
               NO_PROXY="127.0.0.1", no_proxy="127.0.0.1")
    with tempfile.TemporaryDirectory(prefix="orch-package-") as root:
        if release:
            expected = {key: os.environ["ORCH_BUILD_" + key.upper()]
                        for key in ("version", "commit", "date")}
            if not all(expected.values()):
                raise RuntimeError("empty build metadata")
            for binary in BINARIES:
                version = subprocess.check_output(
                    [directory / (binary + suffix), "--version"], env=env, cwd=root,
                    stdin=subprocess.DEVNULL, text=True, timeout=10,
                ).strip()
                if version not in {name + " " + expected["version"] for name in (binary, binary + suffix)}:
                    raise RuntimeError(f"expected {binary} {expected['version']}, got {version!r}")
        proc = subprocess.Popen(
            [server, "--bind", host, "--data-dir", root], cwd=root, env=env,
            stdin=subprocess.DEVNULL,
        )
        try:
            client = urllib.request.build_opener(urllib.request.ProxyHandler({}))
            deadline = time.monotonic() + 35
            while time.monotonic() < deadline:
                if proc.poll() is not None:
                    raise RuntimeError(f"early exit {proc.returncode}")
                try:
                    with client.open(url + "/api/ready", timeout=2) as response:
                        if response.status == 200:
                            break
                except OSError:
                    time.sleep(0.25)
            else:
                raise TimeoutError("control plane did not become ready")
            output = subprocess.check_output(
                [cli, "--server", url, "--json", "diagnostics"],
                env=env, cwd=root, timeout=20,
            )
            report = json.loads(output)
            if not isinstance(report, dict):
                raise RuntimeError("diagnostics did not return a JSON object")
            if release:
                actual = {key: report.get(key) for key in expected}
                if actual != expected:
                    raise RuntimeError(f"build mismatch: expected {expected}, got {actual}")
        finally:
            proc.terminate()
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("directory", type=Path)
    parser.add_argument("--release", action="store_true", help="verify ORCH_BUILD_* values")
    parser.add_argument("--archive", action="store_true", help="extract the just-built archive")
    args = parser.parse_args()
    directory = args.directory.resolve(strict=True)
    if not args.archive:
        return check(directory, args.release)
    with tempfile.TemporaryDirectory(prefix="orch-unpack-") as root:
        if os.name == "nt":
            archive, = directory.glob("orch-*.zip")
            with zipfile.ZipFile(archive) as package:
                package.extractall(root)
        else:
            archive, = directory.glob("orch-*.tar.gz")
            with tarfile.open(archive) as package:
                package.extractall(root, filter="data")
        if args.release and not (Path(root) / "book/index.html").is_file():
            raise RuntimeError("missing rendered handbook")
        check(Path(root), args.release)


if __name__ == "__main__":
    main()
