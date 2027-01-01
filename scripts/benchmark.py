"""Compare concurrent test commands against disposable, loopback MXC workers."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timezone
import json
import math
from pathlib import Path
import platform
import sys
from tempfile import TemporaryDirectory
import threading
import time

sys.dont_write_bytecode = True
from bench.fixtures import PROJECTS, environment, local_env, prepare, workspace
from bench.processes import Pool


def elapsed(start):
    return round((time.monotonic() - start) * 1000, 2)


def remote(pool, project, work, lane, expected_code, input_bytes):
    start = time.monotonic()
    tag = f"lane-{lane}"
    submitted = pool.call("run", "--workspace", work, "--timeout", str(pool.timeout),
                          "--toolchain", pool.language, "--toolchain", tag,
                          "--artifact", "observed.txt", "--detach", "--", *project.command)
    submit_ms = elapsed(start)
    job_id = submitted["id"]
    # Save a conflicting edit after the controller has captured this exact revision.
    (work / project.source).write_text(project.template % 999999, encoding="utf-8")
    (work / "expected.txt").write_text("changed after submission", encoding="utf-8")
    try:
        job = pool.call("wait", job_id, expect=expected_code)
    except RuntimeError as error:
        lines = pool.call("logs", job_id)
        raise RuntimeError(f"{error}; log tail: {lines[-8:]}") from error
    if (job["id"] != job_id or job["snapshot_id"] != submitted["snapshot_id"]
            or job["node"] != tag or job["exit_code"] != expected_code or job.get("error")
            or job["status"] != ("failed" if expected_code else "succeeded")
            or job["snapshot_bytes"] != input_bytes):
        raise RuntimeError(f"wrong snapshot, assignment or result for {tag}: {job}")
    out = work.parent / f"out-{lane}"
    receipt = pool.call("artifacts", job_id, "--output", out)
    queue = job["started_ms"] - job["created_ms"]
    duration = job["finished_ms"] - job["started_ms"]
    if min(queue, duration) < 0:
        raise RuntimeError("control-plane clock moved backwards")
    return out, {
        "job": job_id, "snapshot": job["snapshot_id"], "node": tag,
        "created_ms": job["created_ms"], "started_ms": job["started_ms"],
        "finished_ms": job["finished_ms"], "queue_ms": queue, "lease_ms": duration,
        "submit_ms": submit_ms, "snapshot_bytes": job["snapshot_bytes"],
        "submit_body_bytes": submitted["submit_body_bytes"],
        "cache_hits": submitted.get("cache_hits"), "cache_misses": submitted.get("cache_misses"),
        "artifact_snapshot": receipt["snapshot"],
    }


def batch(pool, mode, count, name, fail=False):
    project = PROJECTS[pool.language]
    directory = pool.root / f"{mode}-{name}-{count}"
    directory.mkdir()
    inputs = []
    for lane in range(count):
        work = directory / f"agent-{lane}"
        should_fail = fail and lane == count - 1
        value = 1000 + lane
        size = workspace(pool.root / "seed", work, project, value, should_fail, pool.base, fail)
        inputs.append((lane, work, value, size, project.failure if should_fail else 0))

    gate = threading.Barrier(count + 1, timeout=30)

    def verify(case):
        lane, work, value, size, expected_code = case
        gate.wait()
        start = time.monotonic()
        if mode == "local":
            env = local_env(pool.base, directory / f"home-{lane}")
            code, log = pool.memory.run("local", project.command, work, env, pool.timeout)
            if code != expected_code:
                raise RuntimeError(f"{project.command} returned {code}: {log[-1600:]}")
            out, row = work, {}
        else:
            out, row = remote(pool, project, work, lane, expected_code, size)
        observed = (out / "observed.txt").read_text(encoding="utf-8")
        if observed != str(value):
            raise RuntimeError(f"mixed inputs on lane {lane}: {observed!r} vs {value}")
        return {**row, "lane": lane, "input_bytes": size, "observed": observed,
                "exit_code": expected_code, "elapsed_ms": elapsed(start)}

    with ThreadPoolExecutor(max_workers=count) as workers:
        futures = [workers.submit(verify, case) for case in inputs]
        with pool.memory.measuring():
            start = time.monotonic()
            gate.wait()
            rows = [f.result() for f in futures]
            wall_ms = elapsed(start)

    metrics = {}
    if mode == "distributed":
        if len({row["snapshot"] for row in rows}) != count:
            raise RuntimeError("different edits share a snapshot")
        queue = sorted(row["queue_ms"] for row in rows)
        occupancy = [sum(r["started_ms"] <= t < r["finished_ms"] for r in rows)
                     for t in (row["started_ms"] for row in rows)]
        metrics = {
            "queue_p95_ms": queue[math.ceil(0.95 * count) - 1],
            "peak_active_leases": max(occupancy),
            "snapshot_bytes": sum(row["snapshot_bytes"] for row in rows),
        }
        metrics["submit_body_bytes"] = sum(r["submit_body_bytes"] for r in rows)
        if fail and metrics["peak_active_leases"] != count:
            raise RuntimeError(f"only {max(occupancy)}/{count} simultaneous leases: {rows}")
    peaks = dict(pool.memory.peak)
    role = "client" if mode == "distributed" else "local"
    print(f"{pool.language} {mode} {name} x{count} {wall_ms} ms, RSS {peaks}", flush=True)
    return {"language": pool.language, "mode": mode, "concurrency": count, "round": name,
            "wall_ms": wall_ms, "submit_host_rss_bytes": peaks.get(role),
            "rss_bytes_by_role": peaks, "samples": pool.memory.samples,
            "access_denied": pool.memory.inaccessible, "results": rows, **metrics}


def run(args, report):
    for language in args.languages:
        with TemporaryDirectory(prefix="orch-benchmark-") as temp:
            root = Path(temp).resolve()
            env = environment()
            tools, version = prepare(language, root, env)
            report["versions"][language] = version
            pool = Pool(root, args.bin_dir.resolve(), language, env, args.timeout)
            for count in args.concurrency:
                for i in range(args.rounds):
                    report["runs"].append(batch(pool, "local", count, f"pass-{i + 1}"))
            parallel = max(2, max(args.concurrency))
            report["runs"].append(batch(pool, "local", parallel, "mixed", fail=True))
            with pool.cluster(parallel, tools):
                for count in args.concurrency:
                    for i in range(args.rounds):
                        report["runs"].append(batch(pool, "distributed", count, f"pass-{i + 1}"))
                report["runs"].append(batch(pool, "distributed", parallel, "mixed", fail=True))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, default=Path("target/debug"))
    parser.add_argument("--output", type=Path, default=Path("target/benchmark.json"))
    parser.add_argument("--languages", nargs="+", choices=PROJECTS, default=list(PROJECTS))
    parser.add_argument("--concurrency", nargs="+", type=int, choices=(1, 2, 4), default=[1, 2, 4])
    parser.add_argument("--rounds", type=int, default=2)
    parser.add_argument("--timeout", type=int, default=180)
    args = parser.parse_args()
    if args.rounds < 1 or not 1 <= args.timeout <= 86400:
        parser.error("use positive rounds and 1..86400 seconds")
    args.concurrency = list(dict.fromkeys(args.concurrency))
    args.languages = list(dict.fromkeys(args.languages))
    args.output.parent.mkdir(parents=True, exist_ok=True)
    report = {"schema": 1, "time": datetime.now(timezone.utc).isoformat(),
              "platform": platform.platform(), "topology": "loopback", "status": "incomplete",
              "versions": {}, "runs": [], "languages": args.languages,
              "concurrency": args.concurrency, "rounds": args.rounds}
    try:
        run(args, report)
        report["status"] = "passed"
    except Exception as exc:
        report["error"] = str(exc)
        raise
    finally:
        args.output.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
