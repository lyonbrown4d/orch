"""Compute-only access to explicitly selected, already running workers."""
import contextlib
import os
from pathlib import Path
import re
import threading
from urllib.parse import urlsplit

from .processes import Client


def add_options(parser):
    group = parser.add_argument_group("existing compute cluster (opt in)")
    group.add_argument("--remote-server", help="HTTPS control plane origin, with optional /api/v1")
    group.add_argument("--remote-workers", nargs="+", metavar="ID",
                       help="distinct worker IDs, each also its unique routing label")
    group.add_argument("--confirm-remote", action="store_true",
                       help="authorize uploads and jobs on the specified cluster using ORCH_TOKEN")
    group.add_argument("--rust-worker-cache", action="store_true",
                       help="require the existing workers' Rust offline seeds instead of vendor")


def validate(args, env):
    if not (args.confirm_remote or args.remote_server is not None
            or args.remote_workers or args.rust_worker_cache):
        return
    if not (args.confirm_remote and args.remote_server and args.remote_workers):
        raise ValueError("specify --remote-server, --remote-workers and --confirm-remote together")
    if args.rust_worker_cache and "rust" not in args.languages:
        raise ValueError("--rust-worker-cache requires --languages rust")
    try:
        url = urlsplit(args.remote_server)
        valid = (url.scheme == "https" and url.hostname and url.port != 0
                 and url.path in ("", "/", "/api/v1", "/api/v1/")
                 and not re.search(r"[\s\\?#@%\x00-\x1f\x7f]", args.remote_server))
    except ValueError:
        valid = False
    if not valid:
        raise ValueError("expected HTTPS origin without userinfo, query, or fragment")
    if not env.get("ORCH_TOKEN", "").strip():
        raise ValueError("set a compute credential in ORCH_TOKEN")
    workers = args.remote_workers
    if (len(workers) != max(2, max(args.concurrency)) or len(set(workers)) != len(workers)
            or not all(re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9_.-]{0,63}", w) for w in workers)):
        raise ValueError("provide one distinct worker ID per lane (at least two for mixed)")


def check_workers(nodes, workers, language):
    selected = []
    for tag in workers:
        matches = [node for node in nodes if tag in node["toolchains"]]
        if len(matches) != 1 or matches[0]["id"] != tag:
            raise RuntimeError(f"{tag} must be the unique routing label of the same worker ID")
        node = matches[0]
        if not node["sandbox"] or language not in node["toolchains"]:
            raise RuntimeError(f"missing MXC or {language} on {tag}")
        if node["cpu"] < 1 or node["memory_mb"] < 512:
            raise RuntimeError(f"insufficient capacity on {tag}")
        selected.append({"id": tag, "os": node["os"], "arch": node["arch"],
                         "versions": [s for s in node["toolchains"] if s.startswith(language + "@")]})
    return selected


class RemotePool(Client):
    """Never launches a control plane or workers. No administrative credentials."""
    def __init__(self, root, binaries, language, env, timeout, args):
        super().__init__(root, binaries, language, env, timeout)
        self.workers = args.remote_workers
        self.client = {**env, "ORCH_SERVER": args.remote_server, "ORCH_TOKEN": os.environ["ORCH_TOKEN"]}
        if ca := os.environ.get("ORCH_CA_FILE"):
            self.client["ORCH_CA_FILE"] = str(Path(ca).resolve(strict=True))
        self.pending = set()
        self.lock = threading.Lock()

    def lane(self, index):
        return self.workers[index]

    def call(self, *args, expect=0):
        command = args[0]
        if command not in {"run", "wait", "artifacts", "nodes"}:
            raise ValueError("unsupported remote operation")
        # Never include remote stderr, HTTP error bodies or job logs in a report.
        result = self.invoke(args, self.client, expect, diagnostics=False)
        with self.lock:
            if command == "run":
                if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_-]{0,127}", result["id"]):
                    raise RuntimeError("invalid job id returned on submission")
                self.pending.add(result["id"])
            elif command == "wait" and result["id"] == args[1]:
                self.pending.discard(args[1])
        return result

    @contextlib.contextmanager
    def cluster(self, count, tools):
        if count != len(self.workers):
            raise ValueError("lane count mismatch")
        selected = check_workers(self.call("nodes"), self.workers, self.language)
        try:
            yield selected
        finally:
            # All submitting threads have joined. Only cancel this invocation's
            # detached IDs for which no terminal result was received.
            failed = []
            for job in sorted(self.pending):
                try:
                    self.invoke(("cancel", job), self.client, 0, diagnostics=False)
                except Exception:
                    failed.append(job)
            if failed:
                raise RuntimeError(f"could not confirm cancellation of benchmark jobs {failed}")
