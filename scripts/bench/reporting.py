"""Report only measurements from the submitter and the control plane."""
from datetime import datetime, timezone
import math
import platform

FIELDS = ("snapshot_cache_hits", "snapshot_cache_misses", "uploaded_bytes", "submit_body_bytes")


def new_report(args):
    remote = args.confirm_remote
    return {
        "schema": 2, "time": datetime.now(timezone.utc).isoformat(),
        "platform": platform.platform(), "topology": "remote" if remote else "loopback",
        "workers": {}, "rss_scope": "submitter_only" if remote else "submitter_and_local_cluster",
        "job_clock": "controller", "wall_clock": "submitter_monotonic",
        "status": "incomplete", "versions": {}, "runs": [], "languages": args.languages,
        "concurrency": args.concurrency, "rounds": args.rounds,
        "rust_input": ("worker_cache" if args.rust_worker_cache else "vendor")
                      if "rust" in args.languages else None,
    }


def transfer(submitted, unique):
    stats = {k: submitted[k] for k in FIELDS}
    if any(type(value) is not int or value < 0 for value in stats.values()):
        raise RuntimeError("invalid transfer counters")
    if stats["snapshot_cache_hits"] + stats["snapshot_cache_misses"] != unique:
        raise RuntimeError("snapshot counters do not account for distinct input contents")
    if stats["submit_body_bytes"] == 0:
        raise RuntimeError("missing submission body")
    return stats


def intervals(job, client_ms):
    # All three timestamps are generated at the controller. Do not subtract
    # client or worker wall clocks from them, even on a nominally synced LAN.
    queue = job["started_ms"] - job["created_ms"]
    duration = job["finished_ms"] - job["started_ms"]
    # Allow 50 ms for coarse system clock granularity and rounding.
    if min(queue, duration) < 0 or queue + duration > client_ms + 50:
        raise RuntimeError("inconsistent control-plane clock, cannot measure lease times")
    return {"queue_ms": queue, "lease_ms": duration}


def summarize(rows, require_overlap):
    count = len(rows)
    for key in ("snapshot", "job", "node"):
        if len({row[key] for row in rows}) != count:
            raise RuntimeError(f"parallel lanes share a {key}")
    queue = sorted(row["queue_ms"] for row in rows)
    peak = max(sum(r["started_ms"] <= t < r["finished_ms"] for r in rows)
               for t in (row["started_ms"] for row in rows))
    if require_overlap and peak != count:
        raise RuntimeError(f"only {peak}/{count} simultaneous leases")
    return {
        "queue_p95_ms": queue[math.ceil(0.95 * count) - 1],
        "peak_active_leases": peak,
        **{k: sum(r[k] for r in rows) for k in ("snapshot_bytes", *FIELDS)},
    }


def check_reuse(cold, warm, edit, probe_bytes):
    """Only the probe content is guaranteed cold on a shared cluster."""
    first, same, changed = [run["results"][0] for run in (cold, warm, edit)]
    if len({row["job"] for row in (first, same, changed)}) != 3:
        raise RuntimeError("expected three independent benchmark jobs")
    if first["snapshot"] != same["snapshot"] or changed["snapshot"] == same["snapshot"]:
        raise RuntimeError("expected an identical resubmission then a changed snapshot")
    if not cold["snapshot_cache_misses"] or cold["uploaded_bytes"] < probe_bytes:
        raise RuntimeError("new probe did not cause a cold upload")
    if (not warm["snapshot_cache_hits"] or warm["snapshot_cache_misses"]
            or warm["uploaded_bytes"] or warm["submit_body_bytes"] >= cold["submit_body_bytes"]):
        raise RuntimeError("identical snapshot did not reduce the request body and reuse every blob")
    if (not edit["snapshot_cache_hits"] or edit["snapshot_cache_misses"] != 1
            or edit["uploaded_bytes"] != probe_bytes):
        raise RuntimeError("single-file edit did not upload exactly the changed content")
