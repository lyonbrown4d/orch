"""Unit checks with no cluster, toolchain or network access."""
import contextlib
import io
import json
import os
import runpy
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

from benchmark import options
from bench.fixtures import environment, remote_seed
from bench.remote import RemotePool, check_workers
from bench.reporting import check_reuse, intervals, new_report, summarize, transfer


class NetworkKit(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        scripts = Path(__file__).resolve().parents[1]
        cls.control = runpy.run_path(str(scripts / "remote-validation.py"))
        cls.worker = runpy.run_path(str(scripts / "remote-worker.py"))

    def test_reject_unpinned_duplicate_and_public_workers(self):
        check = self.control["validate_hosts"]
        workers = "10.0.0.1 10.0.0.2"
        pins = "10.0.0.1 ssh-ed25519 aaa\n10.0.0.2 ssh-ed25519 bbb"
        self.assertEqual(check(workers, pins), workers.split())
        for nodes, keys in [
            (workers, pins.splitlines()[0]),
            (workers, pins.replace("bbb", "aaa")),
            (workers, pins.replace("ssh-ed25519", "other")),
            ("10.0.0.1 10.0.0.1", pins),
            ("10.0.0.1 192.0.2.1", pins.replace("10.0.0.2", "192.0.2.1")),
        ]:
            with self.assertRaises(ValueError):
                check(nodes, keys)

    def test_loopback_tunnel_must_have_one_private_listener(self):
        check = self.worker["verify_listener"]
        def table(ip):
            return f" 0: {ip}:6B33 00000000:0000 0A"
        local = table("0100007F")
        with patch.object(Path, "exists", return_value=True):
            for entries in [[local], [], [table("00000000")], [local, local]]:
                tcp = "\n".join(["header", *entries])
                with patch.object(Path, "read_text", side_effect=[tcp, "header"]):
                    if entries == [local]:
                        check(0x6B33)
                    else:
                        with self.assertRaises(RuntimeError):
                            check(0x6B33)

    def test_incomplete_worker_transfer_never_becomes_executable(self):
        with TemporaryDirectory() as root, patch("sys.stdin") as channel:
            channel.buffer = io.BytesIO(b"short")
            with self.assertRaises(EOFError):
                self.worker["receive"](Path(root), {"size": 30})


FLAGS = ["--languages", "node", "--concurrency", "1", "2", "--remote-workers", "one", "two",
         "--remote-server", "https://127.0.0.1:12345/api/v1", "--confirm-remote"]


def worker(tag):
    return {"id": tag, "toolchains": [tag, "node", "node@22.0"], "os": "linux",
            "arch": "amd64", "cpu": 1, "memory_mb": 512, "sandbox": True}


@patch.dict(os.environ, {"ORCH_TOKEN": "compute-secret", "ORCH_ADMIN_TOKEN": "admin-secret",
                         "ORCH_WORKER_TOKEN": "worker-secret", "ORCH_CA_FILE": ""})
class RemoteTests(unittest.TestCase):
    def test_metadata_and_credentials(self):
        default = new_report(options([]))
        self.assertEqual(default["topology"], "loopback")
        config = options(FLAGS)
        remote = new_report(config)
        self.assertEqual(remote["topology"], "remote")
        self.assertEqual(remote["rss_scope"], "submitter_only")
        self.assertEqual(remote["job_clock"], "controller")
        self.assertNotIn("secret", json.dumps(remote))
        self.assertNotIn(config.remote_server, json.dumps(remote))
        pool = RemotePool(Path(), Path(), "node", environment(), 10, config)
        self.assertNotIn("ORCH_TOKEN", pool.base)
        self.assertEqual(pool.client["ORCH_TOKEN"], "compute-secret")
        self.assertNotIn("ORCH_ADMIN_TOKEN", pool.client)
        self.assertNotIn("ORCH_WORKER_TOKEN", pool.client)
        self.assertFalse(hasattr(pool, "server"))
        with self.assertRaises(ValueError):
            pool.call("delete", "anything")

    def rejected(self, flags):
        with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
            options(flags)

    def test_explicit_consent_and_https(self):
        self.rejected(FLAGS[:-1])
        self.rejected(["--confirm-remote"])
        self.rejected(FLAGS + ["--rust-worker-cache"])
        self.rejected(FLAGS + ["--remote-workers", "one", "one"])
        self.rejected(FLAGS + ["--remote-workers", "one"])
        for url in ("http://127.0.0.1", "https://user@host", "https://host?secret", "https://host#x",
                    "https://bad:65536", "https://host/path", "https://host\\path", "https://"):
            self.rejected(FLAGS + ["--remote-server", url])
        with patch.dict(os.environ, {"ORCH_TOKEN": ""}):
            self.rejected(FLAGS)

    def test_worker_pinning(self):
        workers = ["one", "two"]
        nodes = [worker(tag) for tag in workers]
        selected = check_workers([*nodes, worker("extra")], workers, "node")
        self.assertEqual([item["id"] for item in selected], workers)
        for bad in ({"sandbox": False}, {"cpu": 0}, {"toolchains": ["one"]},
                    {"id": "different"}, {"toolchains": ["one", "two", "node"]}):
            with self.assertRaises(RuntimeError):
                check_workers([{**nodes[0], **bad}, nodes[1]], workers, "node")

    def test_cleanup_only_pending_own_ids(self):
        config = options(FLAGS)
        pool = RemotePool(Path(), Path(), "node", environment(), 10, config)
        replies = [[worker("one"), worker("two")], {"id": "finished"}, {"id": "finished"},
                   {"id": "pending"}, {}]
        with patch.object(pool, "invoke", side_effect=replies) as invoke:
            with pool.cluster(2, None):
                pool.call("run")
                pool.call("wait", "finished")
                pool.call("run")
            self.assertEqual(invoke.call_args.args[0], ("cancel", "pending"))
            self.assertEqual(invoke.call_count, 5)

    def test_remote_errors_omit_cli_output(self):
        pool = RemotePool(Path(), Path(), "node", environment(), 10, options(FLAGS))
        with patch.object(pool.memory, "run", return_value=(1, "unexpected compute-secret")):
            with self.assertRaises(RuntimeError) as caught:
                pool.call("nodes")
            self.assertNotIn("secret", str(caught.exception))


class MeasurementTests(unittest.TestCase):
    def test_clocks_and_overlap(self):
        job = {"created_ms": 9, "started_ms": 12, "finished_ms": 20}
        self.assertEqual(intervals(job, 13), {"queue_ms": 3, "lease_ms": 8})
        for end in (10, 300):
            with self.assertRaises(RuntimeError):
                intervals({**job, "finished_ms": end}, 13)
        row = {**job, "queue_ms": 3, "snapshot_bytes": 512, "snapshot_cache_hits": 4,
               "snapshot_cache_misses": 1, "uploaded_bytes": 128, "submit_body_bytes": 1024}
        rows = [{**row, "node": i, "job": i, "snapshot": i} for i in (1, 2)]
        total = summarize(rows, True)
        self.assertEqual(total["peak_active_leases"], 2)
        self.assertEqual(total["uploaded_bytes"], 256)
        self.assertEqual(total["snapshot_cache_hits"], 8)
        rows[1]["started_ms"] = 20
        rows[1]["finished_ms"] = 30
        with self.assertRaises(RuntimeError):
            summarize(rows, True)
        self.assertEqual(summarize(rows, False)["peak_active_leases"], 1)

    def test_incremental_counters(self):
        def receipt(job, snapshot, misses):
            return {"results": [{"job": job, "snapshot": snapshot}], "snapshot_cache_hits": 4 - misses,
                    "snapshot_cache_misses": misses, "uploaded_bytes": 128 * misses,
                    "submit_body_bytes": 1024 + 256 * misses}

        cold, warm, edit = receipt(1, "a", 2), receipt(2, "a", 0), receipt(3, "b", 1)
        self.assertEqual(transfer(cold, 4)["uploaded_bytes"], 256)
        with self.assertRaises(RuntimeError):
            transfer(cold, 5)
        check_reuse(cold, warm, edit, 128)
        for bad in ({"uploaded_bytes": 128}, {"submit_body_bytes": 2000}, {"snapshot_cache_misses": 1}):
            with self.assertRaises(RuntimeError):
                check_reuse(cold, {**warm, **bad}, edit, 128)
        with self.assertRaises(RuntimeError):
            check_reuse(cold, warm, {**edit, "uploaded_bytes": 256}, 128)

    def test_remote_seed_drops_host_configuration(self):
        with TemporaryDirectory() as temp:
            root = Path(temp)
            seed = root / "seed"
            for name in (".cargo/config.toml", "vendor/itoa/lib.rs", "Cargo.toml", "Cargo.lock",
                         "src/lib.rs", "src/value.rs", "expected.txt"):
                target = seed / name
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_text("local-linker")
            vendored = remote_seed(root, False)
            self.assertNotIn("local-linker", (vendored / ".cargo/config.toml").read_text())
            clean = remote_seed(root, True)
            self.assertTrue((clean / "Cargo.lock").is_file())
            self.assertFalse((clean / "vendor").exists())
            self.assertFalse((clean / ".cargo").exists())
