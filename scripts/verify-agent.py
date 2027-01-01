"""Verify saved workspaces, task groups, MCP and worker join on disposable loopback TLS."""
import argparse
import asyncio
import os
from pathlib import Path
import sys
import tempfile

sys.dont_write_bytecode = True
from bench import agent_cli, agent_mcp
from bench.agent_common import command, fixture, require, result, until
from bench.fixtures import environment, prepare
from bench.processes import Pool


def verify_join(pool, tools):
    tag = "join-node"
    work = fixture(pool.root, "join-work")
    args = [pool.cli, "worker", "join", "--server", pool.client["ORCH_SERVER"],
            "--node", tag, "--data-dir", pool.root / tag, "--toolchain", "node",
            "--toolchain", tag, "--cpu", "1", "--memory-mb", "2048", "--concurrency", "1"]
    env = {**pool.base, "ORCH_TOOLCHAIN_ROOTS": tools, "ORCH_WORKER_TOKEN": pool.worker_key,
           "ORCH_CA_FILE": pool.client["ORCH_CA_FILE"]}
    if os.name == "nt":
        env["ORCH_WINDOWS_ALLOW_WIN32K"] = "1"
    with (pool.root / "join.log").open("wb") as log, pool.memory.spawn(
            "workers", args, pool.root, env, log) as worker:
        def registered():
            require(worker.poll() is None, "worker join exited before registration")
            return next((node for node in pool.call("nodes") if node["id"] == tag), None)

        node = until(registered, "joined worker not registered")
        require(node["sandbox"] and {"node", tag} <= set(node["toolchains"]),
                "joined worker missing native Node capability")
        job = pool.call("run", "--workspace", work, "--timeout", "45", "--toolchain", tag,
                        "--artifact", "observed.txt", "--", *command("joined"))
        result(pool, job, tag, "joined/first")
        require(worker.poll() is None, "worker join did not stay in the foreground")
    print("PASS explicit worker join, TLS registration and pinned Node execution")


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--bin-dir", type=Path, default=Path("target/debug"))
    checks = ("cli", "mcp", "join")
    parser.add_argument("--only", choices=checks, nargs="+", default=checks)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="orch-agent-") as tmp:
        root = Path(tmp).resolve()
        scratch = root / "scratch"
        scratch.mkdir()
        env = environment()
        env.update(TMPDIR=str(scratch), TEMP=str(scratch), TMP=str(scratch))
        tools, _ = prepare("node", root, env)
        pool = Pool(root, args.bin_dir.resolve(), "node", env, 90)
        with pool.cluster(2, tools, tls=True):
            if "cli" in args.only:
                agent_cli.verify(pool)
            if "mcp" in args.only:
                asyncio.run(agent_mcp.verify(pool))
            if "join" in args.only:
                verify_join(pool, tools)


if __name__ == "__main__":
    main()
