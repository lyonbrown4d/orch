"""Check the packaged CLI and server using only temporary storage and loopback."""
import json
import os
import secrets
import socket
import subprocess
import sys
import tempfile
import time
import urllib.request
from pathlib import Path


def main():
    directory = Path(sys.argv[1]).resolve(strict=True)
    suffix = ".exe" if os.name == "nt" else ""
    cli = directory / ("orch" + suffix)
    server = directory / ("orch-server" + suffix)
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        host = "127.0.0.1:" + str(sock.getsockname()[1])
    url = "http://" + host
    env = {k: v for k, v in os.environ.items() if not k.upper().startswith(("ORCH_", "OTEL_"))}
    env.update(ORCH_TOKEN=secrets.token_hex(32), NO_PROXY="127.0.0.1", no_proxy="127.0.0.1")
    with tempfile.TemporaryDirectory(prefix="orch-package-") as root:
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
            if not isinstance(json.loads(output), dict):
                raise RuntimeError("diagnostics did not return a JSON object")
        finally:
            proc.terminate()
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()


if __name__ == "__main__":
    main()
