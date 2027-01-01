"""Compare local tests with disposable loopback or explicitly selected remote MXC workers."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import secrets
import sys
from tempfile import TemporaryDirectory
import threading
import time

sys.dont_write_bytecode = True
from bench.fixtures import PROJECTS, environment, local_env, prepare, remote_seed, workspace
from bench.processes import Pool
from bench.remote import RemotePool, add_options, validate
from bench.reporting import check_reuse, intervals, new_report, summarize, transfer


def elapsed(start):
    return round((time.monotonic() - start) * 1000, 2)


def remote(pool, project, work, lane, expected_code, input_bytes, unique):
    start = time.monotonic()
    tag = pool.lane(lane)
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
        if isinstance(pool, RemotePool):
            raise RuntimeError(f"{error} on {tag}, benchmark job {job_id}") from None
        lines = pool.call("logs", job_id)
        raise RuntimeError(f"{error}; log tail: {lines[-8:]}") from error
    if (job["id"] != job_id or job["snapshot_id"] != submitted["snapshot_id"]
            or job["node"] != tag or job["exit_code"] != expected_code or job.get("error")
            or job["status"] != ("failed" if expected_code else "succeeded")
            or job["snapshot_bytes"] != input_bytes):
        raise RuntimeError(f"wrong snapshot, assignment or result for {tag}, job {job_id}")
    timing = intervals(job, elapsed(start))
    out = work.parent / f"out-{lane}"
    receipt = pool.call("artifacts", job_id, "--output", out)
    if receipt["job"] != job_id:
        raise RuntimeError("unexpected artifact job")
    return out, {
        "job": job_id, "snapshot": job["snapshot_id"], "node": tag,
        "created_ms": job["created_ms"], "started_ms": job["started_ms"],
        "finished_ms": job["finished_ms"], **timing,
        "submit_ms": submit_ms, "snapshot_bytes": job["snapshot_bytes"],
        "unique_blobs": unique, **transfer(submitted, unique),
        "artifact_snapshot": receipt["snapshot"],
    }


def batch(pool, mode, count, name, fail=False, probe=None):
    project = PROJECTS[pool.language]
    directory = pool.root / f"{mode}-{name}-{count}"
    directory.mkdir()
    inputs = []
    for lane in range(count):
        work = directory / f"agent-{lane}"
        should_fail = fail and lane == count - 1
        value = 1000 + lane
        size, unique = workspace(pool.seed, work, project, value, should_fail, pool.base, fail, probe)
        inputs.append((lane, work, value, size, unique, project.failure if should_fail else 0))

    gate = threading.Barrier(count + 1, timeout=30)

    def verify(case):
        lane, work, value, size, unique, expected_code = case
        gate.wait()
        start = time.monotonic()
        if mode == "local":
            env = local_env(pool.base, directory / f"home-{lane}")
            code, log = pool.memory.run("local", project.command, work, env, pool.timeout)
            if code != expected_code:
                raise RuntimeError(f"{project.command} returned {code}: {log[-1600:]}")
            out, row = work, {}
        else:
            out, row = remote(pool, project, work, lane, expected_code, size, unique)
        observed = (out / "observed.txt").read_text(encoding="utf-8")
        if observed != str(value):
            raise RuntimeError(f"mixed inputs on lane {lane}, expected {value}")
        return {**row, "lane": lane, "input_bytes": size, "observed": observed,
                "exit_code": expected_code, "elapsed_ms": elapsed(start)}

    with ThreadPoolExecutor(max_workers=count) as workers:
        futures = [workers.submit(verify, case) for case in inputs]
        with pool.memory.measuring():
            start = time.monotonic()
            gate.wait()
            rows = [f.result() for f in futures]
            wall_ms = elapsed(start)

    metrics = summarize(rows, fail) if mode == "distributed" else {}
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
            if args.confirm_remote:
                pool = RemotePool(root, args.bin_dir.resolve(), language, env, args.timeout, args)
            else:
                pool = Pool(root, args.bin_dir.resolve(), language, env, args.timeout)
            pool.seed = root / "seed"
            for count in args.concurrency:
                for i in range(args.rounds):
                    report["runs"].append(batch(pool, "local", count, f"pass-{i + 1}"))
            parallel = max(2, max(args.concurrency))
            report["runs"].append(batch(pool, "local", parallel, "mixed", fail=True))
            if args.confirm_remote and language == "rust":
                pool.seed = remote_seed(root, args.rust_worker_cache)
            with pool.cluster(parallel, tools) as selected:
                if selected:
                    report["workers"][language] = selected
                for count in args.concurrency:
                    for i in range(args.rounds):
                        report["runs"].append(batch(pool, "distributed", count, f"pass-{i + 1}"))
                report["runs"].append(batch(pool, "distributed", parallel, "mixed", fail=True))
                # A distinct controlled content miss even on a pre-warmed shared cluster.
                probe = secrets.token_hex(64).encode("ascii")
                changed = b"!" + probe[1:]
                for name, data in (("cold", probe), ("warm", probe), ("edit", changed)):
                    report["runs"].append(batch(pool, "distributed", 1, name, probe=data))
                check_reuse(*report["runs"][-3:], len(probe))


def options(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--bin-dir", type=Path, default=Path("target/debug"))
    parser.add_argument("--output", type=Path, default=Path("target/benchmark.json"))
    parser.add_argument("--languages", nargs="+", choices=PROJECTS, default=list(PROJECTS))
    parser.add_argument("--concurrency", nargs="+", type=int, choices=(1, 2, 4), default=[1, 2, 4])
    parser.add_argument("--rounds", type=int, default=2)
    parser.add_argument("--timeout", type=int, default=180)
    add_options(parser)
    args = parser.parse_args(argv)
    if args.rounds < 1 or not 1 <= args.timeout <= 86400:
        parser.error("use positive rounds and 1..86400 seconds")
    args.concurrency = list(dict.fromkeys(args.concurrency))
    args.languages = list(dict.fromkeys(args.languages))
    try:
        validate(args, os.environ)
    except ValueError as error:
        parser.error(str(error))
    return args


def main():
    args = options()
    args.output.parent.mkdir(parents=True, exist_ok=True)
    report = new_report(args)
    try:
        run(args, report)
        report["status"] = "passed"
    except Exception as exc:
        if args.confirm_remote:
            message = str(exc).replace(os.environ["ORCH_TOKEN"], "[redacted]")
            report["error"] = message
            raise SystemExit(message) from None
        report["error"] = str(exc)
        raise
    finally:
        args.output.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
