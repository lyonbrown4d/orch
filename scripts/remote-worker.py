"""Linux helper sent to a disposable worker by remote-validation.py over SSH."""
import hashlib
import json
import os
from pathlib import Path
import select
import signal
import subprocess
import sys
import tempfile
import time


def verify_listener(port):
    # Reject sshd GatewayPorts=yes and any wildcard/IPv6 exposure.
    addresses = []
    for table in ("tcp", "tcp6"):
        path = Path("/proc/net") / table
        if not path.exists():
            continue
        for line in path.read_text().splitlines()[1:]:
            fields = line.split()
            address, number = fields[1].split(":")
            if int(number, 16) == port and fields[3] == "0A":
                addresses.append(address)
    if addresses != ["0100007F"]:
        raise RuntimeError("expected exactly one IPv4 loopback forward")


def receive(root, config):
    # The worker only receives the exact server under test and its own token.
    exe = root / "orch-server"
    remaining = config["size"]
    with exe.open("xb") as output:
        while remaining:
            block = sys.stdin.buffer.read(min(remaining, 1024 * 1024))
            if not block:
                raise EOFError("incomplete transfer")
            output.write(block)
            remaining -= len(block)
    with exe.open("rb") as source:
        if hashlib.file_digest(source, "sha256").hexdigest() != config["sha256"]:
            raise ValueError("worker binary differs from control build")
    exe.chmod(0o700)
    return exe


def terminate(*_):
    raise SystemExit(2)


def run(root, port):
    verify_listener(port)
    print(Path("/proc/sys/kernel/random/boot_id").read_text().strip(), flush=True)
    config = json.loads(sys.stdin.buffer.readline(16384))
    exe = receive(root, config)
    ca = root / "ca.pem"
    ca.write_text(config["ca"], encoding="ascii")
    roots = []
    for language in config["languages"]:
        tools = (Path("/opt/orch-tools") / language).resolve(strict=True)
        if not tools.is_dir() or tools.parent != Path("/opt/orch-tools"):
            raise RuntimeError("expected a dedicated toolchain directory")
        roots.append(str(tools))
    env = {"PATH": "/usr/bin:/bin", "HOME": str(root), "TMPDIR": str(root),
           "ORCH_WORKER_TOKEN": config["token"], "ORCH_CA_FILE": str(ca),
           "ORCH_TOOLCHAIN_ROOTS": os.pathsep.join(roots)}
    lane = config["lane"]
    cmd = [exe, "--worker-only", "--data-dir", root / "worker",
           "--controller", f"https://127.0.0.1:{port}", "--node", lane,
           "--toolchain", ",".join([lane, *config["languages"]]),
           "--cpu", "1", "--memory-mb", "2048", "--concurrency", "1"]
    worker = subprocess.Popen(cmd, cwd=root, env=env, stdin=subprocess.DEVNULL,
                              stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                              start_new_session=True)
    try:
        print("started", flush=True)
        # The supervisor owns this SSH channel. EOF also covers disconnects.
        deadline = time.monotonic() + 1800
        while worker.poll() is None and time.monotonic() < deadline:
            if select.select([sys.stdin], [], [], 1)[0]:
                return
        raise RuntimeError("worker exited or expired")
    finally:
        if worker.poll() is None:
            os.killpg(worker.pid, signal.SIGTERM)
            try:
                worker.wait(timeout=8)
            except subprocess.TimeoutExpired:
                os.killpg(worker.pid, signal.SIGKILL)
                worker.wait(timeout=5)


if __name__ == "__main__":
    if sys.platform != "linux" or os.getuid() == 0 or len(sys.argv) != 2:
        raise SystemExit("expected a dedicated Linux worker account")
    os.umask(0o077)
    for sig in (signal.SIGHUP, signal.SIGTERM, signal.SIGALRM):
        signal.signal(sig, terminate)
    signal.alarm(2000)
    with tempfile.TemporaryDirectory(dir="/tmp", prefix="orch-remote-") as temp:
        run(Path(temp), int(sys.argv[1]))
