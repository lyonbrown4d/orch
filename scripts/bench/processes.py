"""Supervise only subprocesses launched for a benchmark, and sample their RSS."""
import contextlib
import json
import os
import secrets
import socket
import subprocess
import threading
import time

import psutil

from .fixtures import EXE


def log_tail(path):
    # Worker stderr (including preflight errors) is merged into its own stdout log.
    # Read it before the temporary directory and process handles are released.
    with path.open("rb") as log:
        log.seek(max(0, path.stat().st_size - 4096))
        text = log.read().decode("utf-8", errors="replace").strip()
    return f"{path.name} stdout/stderr:\n{text or '(empty)'}"


def tree(proc):
    try:
        return [proc, *proc.children(recursive=True)]
    except (psutil.NoSuchProcess, psutil.AccessDenied):
        return [proc]


def stop(proc):
    processes = tree(proc)
    for member in reversed(processes):
        with contextlib.suppress(psutil.NoSuchProcess):
            member.terminate()
    _, alive = psutil.wait_procs(processes, timeout=5)
    for member in alive:
        with contextlib.suppress(psutil.NoSuchProcess):
            member.kill()
    proc.wait(timeout=10)


class Memory:
    """Peak of the same-sample RSS sum per role. Includes child compiler processes."""
    def __init__(self):
        self.roles = {}
        self.lock = threading.Lock()
        self.done = threading.Event()
        self.peak = {}
        self.samples = 0
        self.inaccessible = 0
        self.failure = None

    def sample(self):
        with self.lock:
            members = list(self.roles.items())
        current = {}
        for proc, role in members:
            for child in tree(proc):
                try:
                    rss = child.memory_info().rss
                except psutil.NoSuchProcess:
                    continue
                except psutil.AccessDenied:
                    self.inaccessible += 1
                    continue
                current[role] = current.get(role, 0) + rss
        for role, total in current.items():
            self.peak[role] = max(self.peak.get(role, 0), total)
        self.samples += 1

    def monitor(self):
        try:
            while not self.done.wait(0.05):
                self.sample()
        except Exception as exc:
            self.failure = exc

    @contextlib.contextmanager
    def measuring(self):
        self.done.clear()
        self.peak = {}
        self.samples = self.inaccessible = 0
        monitor = threading.Thread(target=self.monitor)
        monitor.start()
        try:
            yield
        finally:
            self.done.set()
            monitor.join()
        if self.failure:
            raise RuntimeError("memory sampling failed") from self.failure

    @contextlib.contextmanager
    def spawn(self, role, args, cwd, env, output, stderr=subprocess.STDOUT):
        proc = psutil.Popen(args, cwd=cwd, env=env, stdin=subprocess.DEVNULL,
                            stdout=output, stderr=stderr)
        with self.lock:
            self.roles[proc] = role
        try:
            yield proc
        finally:
            if proc.poll() is None:
                stop(proc)
            with self.lock:
                self.roles.pop(proc, None)

    def run(self, role, args, cwd, env, timeout):
        stderr = subprocess.PIPE if role == "client" else subprocess.STDOUT
        with self.spawn(role, args, cwd, env, subprocess.PIPE, stderr) as proc:
            data, diagnostic = proc.communicate(timeout=timeout)
            # Keep CLI progress messages separate from its JSON output.
            if diagnostic and not data:
                data = diagnostic
            return proc.returncode, data.decode("utf-8", errors="replace")


class Client:
    """Only starts local test commands and the orch CLI."""
    def __init__(self, root, binaries, language, env, timeout):
        self.root = root
        self.cli = binaries / ("orch" + EXE)
        self.language = language
        self.timeout = timeout
        self.memory = Memory()
        self.base = env

    def invoke(self, args, env, expect, diagnostics=True):
        code, text = self.memory.run("client", [self.cli, "--json", *args], self.root,
                                     env, self.timeout + 45)
        if code != expect:
            detail = f": {text[-2000:]}" if diagnostics else ""
            raise RuntimeError(f"orch {args[0]} exited {code}, expected {expect}{detail}")
        return json.loads(text)


class Pool(Client):
    """A disposable loopback control plane with its own credentials."""
    def __init__(self, root, binaries, language, env, timeout):
        super().__init__(root, binaries, language, env, timeout)
        self.server = binaries / ("orch-server" + EXE)
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            self.address = f"127.0.0.1:{sock.getsockname()[1]}"
        self.client = {**env, "ORCH_SERVER": "http://" + self.address,
                       "ORCH_TOKEN": secrets.token_hex(32)}
        self.worker_key = secrets.token_hex(32)
        self.admin_key = secrets.token_hex(32)

    def call(self, *args, expect=0, admin=False):
        env = {**self.client, "ORCH_ADMIN_TOKEN": self.admin_key} if admin else self.client
        return self.invoke(args, env, expect)

    @staticmethod
    def lane(index):
        return f"lane-{index}"

    @contextlib.contextmanager
    def cluster(self, count, tools, *, tls=False, offline=None):
        with contextlib.ExitStack() as stack:
            children = {}
            server_config, worker_config = {}, {}
            if tls:
                from .tls import certificates
                certificates(self.root)
                self.client.update(ORCH_SERVER="https://" + self.address,
                                   ORCH_CA_FILE=str(self.root / "ca.pem"))
                server_config.update(ORCH_TLS_CERT=str(self.root / "server.pem"),
                                     ORCH_TLS_KEY=str(self.root / "server.key"))
                worker_config["ORCH_CA_FILE"] = self.client["ORCH_CA_FILE"]
            if offline:
                worker_config.update(ORCH_OFFLINE_CACHE=str(offline), ORCH_LOG_FORMAT="json")

            def launch(name, args, env, role):
                path = self.root / f"{name}.log"
                log = stack.enter_context(path.open("wb"))
                proc = stack.enter_context(self.memory.spawn(
                    role, [self.server, "--node", name, "--data-dir", self.root / name, *args],
                    self.root, env, log))
                children[name] = proc, path

            launch("control", ["--bind", self.address], {
                **self.base, **server_config, "ORCH_TOKEN": self.client["ORCH_TOKEN"],
                "ORCH_ADMIN_TOKEN": self.admin_key, "ORCH_WORKER_TOKEN": self.worker_key,
            }, "control")
            self.await_ready(children, 0)
            # Only this disposable cluster runs the bundled, trusted fixtures.
            windows = {"ORCH_WINDOWS_ALLOW_WIN32K": "1"} if os.name == "nt" else {}
            for lane in range(count):
                tag = f"lane-{lane}"
                launch(tag, ["--worker-only", "--controller", self.client["ORCH_SERVER"],
                             "--toolchain", self.language, "--toolchain", tag,
                             "--cpu", "1", "--memory-mb", "2048", "--concurrency", "1"],
                       {**self.base, **windows, **worker_config, "ORCH_TOOLCHAIN_ROOTS": str(tools),
                        "ORCH_WORKER_TOKEN": self.worker_key}, "workers")
            self.await_ready(children, count, tools)
            yield

    def await_ready(self, children, count, tools=None):
        deadline = time.monotonic() + self.timeout
        last = ""
        while time.monotonic() < deadline:
            for name, (child, path) in children.items():
                if child.poll() is not None:
                    raise RuntimeError(f"{name} exited: {log_tail(path)}")
            try:
                nodes = self.call("nodes")
            except RuntimeError as error:
                last = str(error)
            else:
                if len(nodes) == count:
                    for node in nodes:
                        if not node["sandbox"] or not {self.language, node["id"]} <= set(node["toolchains"]):
                            _, path = children[node["id"]]
                            raise RuntimeError(f"missing MXC/toolchain: {node}\n"
                                               f"ORCH_TOOLCHAIN_ROOTS={tools}\n{log_tail(path)}")
                    return
                last = f"expected {count} workers, found {len(nodes)}"
            time.sleep(0.2)
        logs = "\n".join(log_tail(path) for _, path in children.values())
        raise TimeoutError(f"{last}\n{logs}")
