"""Use only ephemeral loopback HTTPS, including the remote client and real MXC workers."""
import argparse
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tempfile

sys.dont_write_bytecode = True
from bench.fixtures import environment, prepare
from bench.processes import Pool


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def fixture(root):
    work = root / "work"
    work.mkdir()
    lock = b'{"lockfileVersion":3}'
    (work / "package-lock.json").write_bytes(lock)
    seed = root / "offline" / "node" / hashlib.sha256(lock).hexdigest() / "_cacache"
    seed.mkdir(parents=True)
    source = seed / "data"
    source.write_bytes(b"immutable")
    (work / "check.cjs").write_text(
        """const fs = require('node:fs'), path = require('node:path');
const file = path.join(process.env.npm_config_cache, '_cacache', 'data');
if (fs.readFileSync(file, 'utf8') !== 'immutable') process.exit(31);
fs.writeFileSync(file, 'private');
if (fs.readFileSync('input', 'utf8') !== process.argv[2]) process.exit(32);
""", encoding="utf-8")
    return work, source


def check_cache(pool, work, source):
    def run(value, *options):
        (work / "input").write_text(value, encoding="ascii")
        receipt = pool.call("run", "--detach", "--workspace", work, "--timeout", "45",
                            "--toolchain", "lane-0", *options, "--", "node", "check.cjs", value)
        result = pool.call("wait", receipt["id"])
        require(result["status"] == "succeeded" and result["node"] == "lane-0",
                "task did not run on designated worker")
        require(source.read_bytes() == b"immutable", "job wrote to the shared dependency seed")
        return receipt

    cold = run("a")
    warm = run("a")
    edit = run("b")
    full = run("b", "--no-cache")
    require(cold["snapshot_cache_misses"] == 3 and cold["uploaded_bytes"] == cold["snapshot_bytes"],
            "expected a cold upload")
    require(warm["uploaded_bytes"] == 0 and warm["snapshot_cache_hits"] == 3,
            "unchanged input uploaded again")
    require(edit["uploaded_bytes"] == 1 and edit["snapshot_cache_misses"] == 1,
            "single byte file was not transferred independently")
    require(edit["snapshot_id"] == full["snapshot_id"] and full["uploaded_bytes"] == full["snapshot_bytes"],
            "cache bypass did not send the full matching snapshot")


def check_log(path):
    rows = [json.loads(line)["fields"] for line in path.read_text(encoding="utf-8").splitlines()
            if "offline dependency preparation" in line]
    require(len(rows) == 4 and rows[0]["cache_misses"] == 1 and rows[0]["source_bytes_read"] == 9,
            "cold dependency preparation was not recorded")
    require(all(r["cache_hits"] == 1 and r["source_bytes_read"] == 0 for r in rows[1:]),
            "offline cache did not eliminate repeated source reads")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, default=Path("target/debug"))
    args = parser.parse_args()
    binaries = args.bin_dir.resolve()
    with tempfile.TemporaryDirectory(prefix="orch-incremental-") as tmp:
        root = Path(tmp).resolve()
        env = environment()
        tools, _ = prepare("node", root, env)
        work, source = fixture(root)
        pool = Pool(root, binaries, "node", env, 90)
        with pool.cluster(2, tools, tls=True, offline=root / "offline"):
            check_cache(pool, work, source)
            report = root / "network.json"
            # Inherit the Python module search path for psutil only in the harness.
            client = pool.client.copy()
            client["PYTHONPATH"] = str(Path(sys.modules["psutil"].__file__).resolve().parents[1])
            subprocess.run([sys.executable, "-B", Path(__file__).with_name("benchmark.py").resolve(),
                            "--bin-dir", binaries, "--output", report, "--languages", "node",
                            "--concurrency", "2", "--rounds", "1", "--confirm-remote",
                            "--remote-server", client["ORCH_SERVER"], "--remote-workers", "lane-0", "lane-1"],
                           env=client, cwd=root, timeout=300, check=True)
            data = json.loads(report.read_text(encoding="utf-8"))
            require(data["status"] == "passed" and data["rss_scope"] == "submitter_only",
                    "remote client verification failed")
        check_log(root / "lane-0.log")
        print("PASS HTTPS loopback, two MXC workers, delta and full uploads, offline cache and write isolation")


if __name__ == "__main__":
    main()
