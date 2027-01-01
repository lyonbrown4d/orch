"""Opt-in, fresh Linux control plane and two or four ephemeral private SSH workers."""
import argparse
from contextlib import ExitStack, contextmanager
import hashlib
import ipaddress
import json
import os
from pathlib import Path
import re
import secrets
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import uuid

import psutil

sys.dont_write_bytecode = True
from bench.fixtures import environment
from bench.tls import certificates

HERE = Path(__file__).resolve().parent
LOCAL = "127.0.0.1"

PRIVATE = [ipaddress.ip_network(c) for c in ("10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16")]


def inventory(path):
    if not path.is_absolute() or not re.fullmatch(r"[/a-zA-Z0-9_.-]+", str(path)):
        raise ValueError("inventory path")
    for item in (path, path / "workers", path / "known_hosts", path / "id_ed25519"):
        st = item.stat()
        if (item.resolve() != item or st.st_uid not in (0, os.getuid())
                or st.st_mode & 0o022 or (item != path and not item.is_file())):
            raise ValueError("inventory ownership or permissions")
    if (path / "id_ed25519").stat().st_mode & 0o077:
        raise ValueError("private key permissions")
    return validate_hosts((path / "workers").read_text(), (path / "known_hosts").read_text())


def validate_hosts(workers, known_hosts):
    hosts = workers.split()
    if len(hosts) not in (2, 4) or len(set(hosts)) != len(hosts):
        raise ValueError("worker count")
    for host in hosts:
        if not any(ipaddress.IPv4Address(host) in net for net in PRIVATE):
            raise ValueError("only RFC1918 IPv4 workers are allowed")
    pins = [line.split() for line in known_hosts.splitlines()]
    if (len(pins) != len(hosts) or any(len(p) != 3 or p[1] != "ssh-ed25519" for p in pins)
            or {p[0] for p in pins} != set(hosts) or len({p[2] for p in pins}) != len(hosts)):
        raise ValueError("expected one distinct pinned Ed25519 host key per worker")
    return hosts


@contextmanager
def child(command, root, env, tunnel=False):
    pipe = subprocess.PIPE if tunnel else subprocess.DEVNULL
    proc = subprocess.Popen(command, cwd=root, env=env, stdin=pipe, stdout=pipe,
                            stderr=subprocess.DEVNULL, start_new_session=True)
    try:
        yield proc
    finally:
        if tunnel:
            # EOF tells the remote supervisor to discard its temporary worker.
            try:
                proc.stdin.close()
            except BrokenPipeError:
                pass
        elif proc.poll() is None:
            # Each supervisor owns a fresh session, including benchmark subprocesses.
            os.killpg(proc.pid, signal.SIGTERM)
        try:
            proc.wait(timeout=15)
        except subprocess.TimeoutExpired:
            os.killpg(proc.pid, signal.SIGKILL)
            proc.wait(timeout=5)
            raise
        finally:
            if tunnel:
                proc.stdout.close()
        if tunnel and proc.returncode:
            raise RuntimeError("SSH supervisor failed")


def attach(stack, root, args, host, port, lane, seen, binary, payload):
    helper = (HERE / "remote-worker.py").read_text()
    remote = shlex.join(["/usr/bin/python3", "-I", "-u", "-c", helper, str(args.forward_port)])
    ssh = ["/usr/bin/ssh", "-T", "-F", "/dev/null", "-i", args.inventory / "id_ed25519",
           "-o", f"UserKnownHostsFile={args.inventory}/known_hosts",
           "-o", "GlobalKnownHostsFile=/dev/null", "-o", "StrictHostKeyChecking=yes",
           "-o", "HostKeyAlgorithms=ssh-ed25519", "-o", "UpdateHostKeys=no",
           "-o", "BatchMode=yes", "-o", "IdentitiesOnly=yes", "-o", "IdentityAgent=none",
           "-o", "ForwardAgent=no", "-o", "ForwardX11=no", "-o", "ConnectTimeout=10",
           "-o", "ExitOnForwardFailure=yes", "-o", "ServerAliveInterval=10",
           "-o", "ServerAliveCountMax=3", "-R", f"{LOCAL}:{args.forward_port}:{LOCAL}:{port}",
           f"orch-bench@{host}", remote]
    proc = stack.enter_context(child(ssh, root, {"PATH": "/usr/bin:/bin"}, True))
    boot = uuid.UUID(proc.stdout.readline(64).decode().strip())
    if boot in seen:
        raise RuntimeError("workers and client must use distinct Linux kernels")
    seen.add(boot)
    proc.stdin.write((json.dumps({**payload, "lane": lane}) + "\n").encode())
    with binary.open("rb") as source:
        shutil.copyfileobj(source, proc.stdin)
    proc.stdin.flush()
    if proc.stdout.readline(32) != b"started\n":
        raise RuntimeError("worker startup failed")
    return proc


def bound_port(controller):
    # Discover the kernel-assigned port from our own PID. Never probe unrelated
    # listeners, even if another process starts at the same time.
    process = psutil.Process(controller.pid)
    connections = getattr(process, "net_connections", None) or process.connections
    deadline = time.monotonic() + 20
    while controller.poll() is None and time.monotonic() < deadline:
        listeners = [c.laddr for c in connections(kind="tcp") if c.status == psutil.CONN_LISTEN]
        if listeners:
            if len(listeners) != 1 or listeners[0].ip != LOCAL:
                raise RuntimeError("unexpected control-plane listeners")
            return listeners[0].port
        time.sleep(0.2)
    raise TimeoutError("no control-plane listener")


def wait_nodes(client, env, root, processes, lanes):
    deadline = time.monotonic() + 90
    while time.monotonic() < deadline:
        if any(p.poll() is not None for p in processes):
            raise RuntimeError("control plane or tunnel exited")
        result = subprocess.run([client, "--json", "nodes"], cwd=root, env=env,
                                stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=10)
        if not result.returncode:
            nodes = json.loads(result.stdout)
            if {n["id"] for n in nodes} == set(lanes) and all(n["sandbox"] for n in nodes):
                return
        time.sleep(1)
    raise TimeoutError("worker registration")


def benchmark(args, root, client_env, lanes):
    report = root / "raw.json"
    concurrency = ["1", "2"] + (["4"] if len(lanes) == 4 else [])
    cmd = [sys.executable, "-B", HERE / "benchmark.py", "--bin-dir", args.bin_dir,
           "--languages", *args.languages, "--concurrency", *concurrency,
           "--rounds", str(args.rounds), "--output", report,
           "--remote-server", client_env["ORCH_SERVER"], "--remote-workers", *lanes,
           "--confirm-remote"]
    with child(cmd, root, client_env) as proc:
        if proc.wait(timeout=1350) != 0:
            raise RuntimeError("benchmark failed")
    raw = json.loads(report.read_text())
    if raw["status"] != "passed" or not raw["runs"]:
        raise RuntimeError("no successful results")
    # Never publish raw CLI output, host identity, job IDs, environment or errors.
    keep = ("language", "mode", "round", "concurrency", "wall_ms", "queue_p95_ms",
            "peak_active_leases", "submit_host_rss_bytes", "snapshot_bytes", "submit_body_bytes",
            "snapshot_cache_hits", "snapshot_cache_misses", "uploaded_bytes")
    return {"status": "passed", "workers": len(lanes), "transport": "https-over-ssh",
            "runs": [{k: row[k] for k in keep if k in row} for row in raw["runs"]]}


def run(args, root, hosts):
    print("Preparing fresh loopback TLS controller", flush=True)
    certificates(root)
    env = environment()
    worker_token = secrets.token_hex(32)
    client_env = {**env, "ORCH_TOKEN": secrets.token_hex(32), "ORCH_CA_FILE": str(root / "ca.pem")}
    controller_env = {**env, "ORCH_TOKEN": client_env["ORCH_TOKEN"],
                      "ORCH_ADMIN_TOKEN": secrets.token_hex(32), "ORCH_WORKER_TOKEN": worker_token,
                      "ORCH_TLS_CERT": str(root / "server.pem"), "ORCH_TLS_KEY": str(root / "server.key")}
    binary = args.bin_dir / "orch-server"
    with binary.open("rb") as source:
        digest = hashlib.file_digest(source, "sha256").hexdigest()
    payload = {"size": binary.stat().st_size, "sha256": digest, "token": worker_token,
               "ca": (root / "ca.pem").read_text(), "languages": args.languages}
    with ExitStack() as stack:
        ctrl = [binary, "--bind", f"{LOCAL}:0", "--data-dir", root / "control"]
        processes = [stack.enter_context(child(ctrl, root, controller_env))]
        port = bound_port(processes[0])
        client_env["ORCH_SERVER"] = f"https://{LOCAL}:{port}"
        wait_nodes(args.bin_dir / "orch", client_env, root, processes, [])
        lanes = [f"lane-{n}" for n in range(len(hosts))]
        seen = {uuid.UUID(Path("/proc/sys/kernel/random/boot_id").read_text().strip())}
        for host, lane in zip(hosts, lanes):
            print(f"Starting private tunnel and native worker {lane}", flush=True)
            processes.append(attach(stack, root, args, host, port, lane, seen, binary, payload))
        print("Checking worker registration and MXC", flush=True)
        wait_nodes(args.bin_dir / "orch", client_env, root, processes, lanes)
        print("Running local and distributed benchmark samples", flush=True)
        return benchmark(args, root, client_env, lanes)


def interrupt(*_):
    raise InterruptedError("validation deadline or cancellation")


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--confirm-remote", required=True, action="store_true")
    parser.add_argument("--inventory", required=True, type=Path)
    parser.add_argument("--bin-dir", type=Path, default=Path("target/release"))
    parser.add_argument("--forward-port", type=int, default=27443)
    parser.add_argument("--languages", nargs="+", choices=["node", "rust", "go"], default=["node"])
    parser.add_argument("--rounds", type=int, choices=(1, 2), default=2)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    if sys.platform != "linux" or os.getuid() == 0 or not 1024 <= args.forward_port <= 65535:
        parser.error("use unprivileged Linux and a high SSH forwarding port")
    if args.output.exists() or args.output.is_symlink() or not args.output.parent.is_dir():
        parser.error("select a new output file in an existing directory")
    os.umask(0o077)
    args.bin_dir = args.bin_dir.resolve(strict=True)
    hosts = inventory(args.inventory)
    signal.signal(signal.SIGTERM, interrupt)
    signal.signal(signal.SIGALRM, interrupt)
    signal.alarm(1650)
    with tempfile.TemporaryDirectory(prefix="orch-network-") as temp:
        summary = run(args, Path(temp).resolve(), hosts)
    with args.output.open("x", encoding="utf-8") as output:
        json.dump(summary, output, indent=2)
    print("PASS private multi-host validation")


if __name__ == "__main__":
    try:
        main()
    except Exception as exc:
        # Suppress exception contents, which can contain subprocess parameters.
        sys.exit(f"Validation failed ({type(exc).__name__}). Check the last phase and prerequisites.")
