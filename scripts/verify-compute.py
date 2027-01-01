"""Verify cancellation, lost artifacts and service isolation on disposable workers."""
import argparse
import json
import os
from pathlib import Path
import sys
import tempfile
import time

sys.dont_write_bytecode = True
from bench.fixtures import EXE, environment, prepare
from bench.processes import Pool


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def until(predicate, label):
    deadline = time.monotonic() + 45
    while time.monotonic() < deadline:
        if predicate():
            return
        time.sleep(0.2)
    raise TimeoutError(label)


def verify(pool, tools):
    # Keep the deployed process and its working files outside the submitted tree.
    root = pool.root
    app = "service-during-validation"
    service = root / "service.cjs"
    service.write_text(
        "const fs = require('node:fs');\n"
        "setInterval(() => fs.appendFileSync('alive', process.pid + '\\n'), 250);\n",
        encoding="utf-8",
    )
    executable = Path(tools) / ("node" + EXE)
    spec = {"runtime": "process", "cwd": str(root), "command": [str(executable), str(service)]}
    manifest = root / "service.json"
    manifest.write_text(json.dumps({"name": app, "workloads": [{"name": "sentinel", "spec": spec}]}))
    alive = root / "alive"
    work = root / "submitted"
    work.mkdir()
    (work / "sleep.cjs").write_text(
        "console.log('started'); setTimeout(() => console.log('finished'), Number(process.argv[2]));",
        encoding="utf-8",
    )
    (work / "failure.cjs").write_text("process.exit(42);", encoding="utf-8")

    def submit(lane, *command):
        return pool.call("run", "--workspace", work, "--toolchain", f"lane-{lane}",
                         "--timeout", "60", "--detach", "--", "node", *command)["id"]

    try:
        state = pool.call("apply", "-f", manifest, admin=True)
        require(state["state"] == "running", state)
        until(lambda: alive.exists() and alive.stat().st_size, "service did not start")
        pid = alive.read_text().splitlines()[0]
        slow = submit(0, "sleep.cjs", "45000")
        until(lambda: bool(pool.call("logs", slow)), "first command did not start")
        other = submit(1, "sleep.cjs", "8000")
        until(lambda: bool(pool.call("logs", other)), "second command did not start")
        require(pool.call("get", "job", slow)["status"] == "running", "first job ended early")
        pool.call("cancel", slow)
        cancelled = pool.call("wait", slow, expect=130)
        require(cancelled["status"] == "cancelled" and cancelled["node"] == "lane-0", cancelled)
        complete = pool.call("wait", other)
        require(complete["status"] == "succeeded" and complete["node"] == "lane-1", complete)
        require(any("finished" in line for line in pool.call("logs", other)), "peer lost output")
        failed = pool.call("run", "--workspace", work, "--artifact", "missing.xml",
                           "--toolchain", "lane-0", "--timeout", "15", "--",
                           "node", "failure.cjs", expect=42)
        require(failed["exit_code"] == 42 and "missing.xml" in failed["error"], failed)
        length = alive.stat().st_size
        until(lambda: alive.stat().st_size > length, "running service no longer making progress")
        require(set(alive.read_text().splitlines()) == {pid}, "service was restarted")
        print("PASS cancellation isolated from live job and service, restored capacity, exit 42")
    finally:
        pool.call("delete", app, admin=True)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin-dir", type=Path, default=Path("target/debug"))
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="orch-isolation-") as tmp:
        root = Path(tmp).resolve()
        env = environment()
        tools, _ = prepare("node", root, env)
        require(os.pathsep not in tools, "expected exactly one Node tool directory")
        pool = Pool(root, args.bin_dir.resolve(), "node", env, 75)
        with pool.cluster(2, tools):
            verify(pool, tools)


if __name__ == "__main__":
    main()
