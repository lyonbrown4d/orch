"""Verify workspace revisions, parallel task groups, cancellation and capacity."""
import json

from .agent_common import command, fixture, require, result, until

NAME = "agent-check"
LANES = {"lane-0", "lane-1"}


def check_workspace(pool, work):
    def workspace(*args, **kwargs):
        return pool.call("workspace", *args, **kwargs)

    first = workspace("push", NAME, "--workspace", work)
    require(first["files"] == 2 and first["snapshot_cache_misses"] == 2, "expected two new files")
    (work / "input").write_bytes(b"second")
    head = workspace("push", NAME, "--workspace", work, "--base", first["revision"])
    revision = head["revision"]
    require(first["revision"] != revision and head["snapshot_cache_hits"] == 1
            and head["uploaded_bytes"] == 6, "revision update did not reuse the script")
    (work / "input").write_bytes(b"unsubmitted")
    stale = workspace("push", NAME, "--workspace", work, "--base", first["revision"], expect=125)
    require("409" in stale["error"], "stale update did not return a conflict")
    require(workspace("get", NAME)["revision"] == revision, "stale write changed workspace")
    require([(w["name"], w["revision"]) for w in workspace("list")] == [(NAME, revision)],
            "workspace listing disagrees with head")
    checkout = pool.root / "checkout"
    copied = workspace("checkout", NAME, "--revision", revision, "--output", checkout)
    require(copied["revision"] == revision and (checkout / "input").read_bytes() == b"second"
            and (checkout / "probe.cjs").read_bytes() == (work / "probe.cjs").read_bytes(),
            "checkout did not restore the saved files")
    receipt = workspace("run", NAME, "--revision", revision, "--toolchain", "lane-0",
                        "--artifact", "observed.txt", "--detach", "--", *command("pinned", 1500))
    # Advance the saved head while the detached job still holds its captured revision.
    current = workspace("push", NAME, "--workspace", work, "--base", revision)
    require(current["revision"] != revision, "workspace did not advance")
    completed = pool.call("wait", receipt["id"])
    require(completed["snapshot_id"] == revision, "detached job lost its revision")
    result(pool, completed, "lane-0", "pinned/second")
    return current["revision"]


def submit_group(pool, work, revision=None):
    tasks = []
    for i in range(2):
        lane = pool.lane(i)
        argv = command(lane, 2500, i * 23) if revision else command(lane, 60000)
        tasks.append({"name": lane, "argv": argv, "toolchains": ["node", lane],
                      "timeout_secs": 90, "artifacts": ["observed.txt"] if revision else []})
    path = pool.root / ("mixed.json" if revision else "cancel.json")
    path.write_text(json.dumps({"tasks": tasks}), encoding="utf-8")
    source = ["--saved", NAME, "--revision", revision] if revision else ["--workspace", work]
    return pool.call("group", "run", "-f", path, *source, "--detach")


def children(group):
    jobs = {item["name"]: item["job"] for item in group["tasks"]}
    require(set(jobs) == LANES and len({j["id"] for j in jobs.values()}) == 2,
            "group omitted a task or reused a job")
    return jobs


def check_mixed(pool, work, revision):
    group = submit_group(pool, work, revision)
    done = pool.call("group", "wait", group["id"], expect=23)
    require(done["id"] == group["id"] and done["snapshot_id"] == revision
            and done["status"] == "failed" and done["exit_code"] == 23,
            "group did not propagate the failing job")
    jobs = children(done)
    for lane, job in jobs.items():
        require(job["snapshot_id"] == revision, "group task lost its saved revision")
        result(pool, job, lane, f"{lane}/unsubmitted", 0 if lane == "lane-0" else 23)
    require(max(j["started_ms"] for j in jobs.values()) < min(j["finished_ms"] for j in jobs.values()),
            "worker leases did not overlap")
    require(pool.call("group", "get", group["id"])["status"] == "failed", "group state regressed")
    require(group["id"] in {g["id"] for g in pool.call("group", "list")}, "group not listed")


def check_capacity(pool, busy):
    def sample():
        view = pool.call("pool")
        totals = view["totals"]
        expected = 2 if busy else 0
        if view["queue"]["running"] != expected or totals["reserved"]["slots"] != expected:
            return None
        if not all(w["load"] is not None for w in view["workers"]):
            return None
        return view

    view = until(sample, "pool did not show expected load and running task count")
    totals = view["totals"]
    require(totals["ready"] == 2 and totals["total"] == {"cpu": 2, "memory_mb": 4096, "slots": 2},
            "wrong pool capacity")
    require({w["node"]["id"] for w in view["workers"]} == LANES, "unexpected pool members")
    for worker in view["workers"]:
        require(worker["state"] == "ready" and worker["free"]["slots"] == int(not busy),
                "worker slot accounting failed")
        load = worker["load"]
        require(0 <= load["cpu_percent"] <= 100 and 0 <= load["memory_used_mb"] <= load["memory_total_mb"]
                and load["memory_total_mb"] > 0, "invalid host telemetry")


def check_cancel(pool, work):
    group = submit_group(pool, work)
    jobs = children(group)
    for job in jobs.values():
        until(lambda: any("started " in s for s in pool.call("logs", job["id"])),
              "group task did not start")
    check_capacity(pool, True)
    pool.call("group", "cancel", group["id"])
    cancelled = pool.call("group", "wait", group["id"], expect=130)
    require(cancelled["status"] == "cancelled" and cancelled["exit_code"] == 130,
            "group cancellation did not propagate")
    for lane, job in children(cancelled).items():
        require(job["id"] == jobs[lane]["id"] and job["node"] == lane and job["status"] == "cancelled",
                "cancellation missed a running task")
    check_capacity(pool, False)


def verify(pool):
    work = fixture(pool.root, "cli-work")
    revision = check_workspace(pool, work)
    check_mixed(pool, work, revision)
    check_cancel(pool, work)
    pool.call("workspace", "delete", NAME, "--revision", revision)
    require(not pool.call("workspace", "list"), "deleted workspace is still listed")
    print("PASS saved revisions, checkout, pinned task, parallel mixed group, pool and cancellation")
