"""Exercise the actual newline-delimited MCP transport without a network listener."""
import asyncio
import contextlib
import json

from .agent_common import command, fixture, require, result

TOOLS = {"orch_jobs", "orch_job", "orch_logs", "orch_pool", "orch_run", "orch_cancel",
         "orch_group_run", "orch_group", "orch_group_cancel", "orch_groups",
         "orch_workspaces", "orch_workspace", "orch_workspace_run"}


class Session:
    def __init__(self, process, token):
        self.process = process
        self.token = token
        self.counter = 0

    async def request(self, method, params, *, notify=False):
        request = {"jsonrpc": "2.0", "method": method, "params": params}
        if not notify:
            self.counter += 1
            request["id"] = self.counter
        self.process.stdin.write((json.dumps(request) + "\n").encode())
        await self.process.stdin.drain()
        if notify:
            return
        line = await asyncio.wait_for(self.process.stdout.readline(), timeout=30)
        require(line and self.token.encode() not in line, "missing MCP reply or leaked credential")
        reply = json.loads(line)
        require(reply["jsonrpc"] == "2.0" and reply.get("id") == self.counter, "unmatched MCP reply")
        return reply

    async def tool(self, name, arguments, reject=False):
        reply = await self.request("tools/call", {"name": name, "arguments": arguments})
        failed = "error" in reply or reply["result"].get("isError", False)
        if reject:
            require(failed, f"MCP unexpectedly allowed {name}")
            return
        require(not failed, f"MCP {name} failed")
        payload = reply["result"]
        require(json.loads(payload["content"][0]["text"]) == payload["structuredContent"],
                f"inconsistent MCP text for {name}")
        return payload["structuredContent"]


async def check_queue(pool, session, work):
    # Keep these checks queued so cancellation is deterministic, even on fast workers.
    blocked = {"argv": command("queued"), "toolchains": ["no-such-lane"]}
    name = "mcp-queue"
    saved = pool.call("workspace", "push", name, "--workspace", work)
    head = await session.tool("orch_workspace", {"name": name})
    listed = await session.tool("orch_workspaces", {})
    require(head["revision"] == saved["revision"] and head in listed["items"],
            "MCP workspace metadata disagrees with CLI")
    pin = {"name": name, "revision": head["revision"]}
    job = await session.tool("orch_workspace_run", {**blocked, **pin})
    require(job["snapshot_id"] == pin["revision"], "MCP saved job lost its revision")
    page = await session.tool("orch_jobs", {"limit": 1})
    require(page["items"][0]["id"] == job["id"] and "argv" not in page["items"][0],
            "unexpected MCP job list")
    stopped = await session.tool("orch_cancel", {"id": job["id"]})
    require(stopped["status"] == "cancelled", "queued job was not cancelled")
    pool.call("workspace", "delete", name, "--revision", pin["revision"])

    tasks = [{**blocked, "name": label} for label in ("test", "lint")]
    group = await session.tool("orch_group_run", {"tasks": tasks})
    key = {"id": group["id"]}
    summary = await session.tool("orch_groups", {"limit": 1})
    item = summary["items"][0]
    require(item["id"] == key["id"] and item["task_count"] == 2, "MCP group summary mismatch")
    detail = await session.tool("orch_group", key)
    require(detail["tasks"] == group["tasks"] and group["snapshot_id"] == pin["revision"],
            "MCP group did not use the configured root")
    cancelled = await session.tool("orch_group_cancel", key)
    require(cancelled["status"] == "cancelled" and all(
        t["job"]["status"] == "cancelled" for t in cancelled["tasks"]), "MCP group cancellation failed")


async def exercise(pool, session, work):
    init = await session.request("initialize", {
        "protocolVersion": "2025-06-18", "capabilities": {},
        "clientInfo": {"name": "verify-agent", "version": "1.0"},
    })
    require("tools" in init["result"]["capabilities"], "MCP did not advertise tool support")
    await session.request("notifications/initialized", {}, notify=True)
    listed = await session.request("tools/list", {})
    tools = listed["result"]["tools"]
    names = {item["name"] for item in tools}
    require(names == TOOLS and len(names) == len(tools), "unexpected MCP tool set")
    require(all(item["inputSchema"]["type"] == "object" for item in tools), "invalid tool schema")
    info = await session.tool("orch_pool", {})
    require(info["totals"]["ready"] == 2, "MCP is not connected to both workers")

    before = pool.call("jobs")
    task = {"argv": command("mcp"), "toolchains": ["node", "lane-1"],
            "timeout_secs": 45, "artifacts": ["observed.txt"]}
    await session.tool("orch_delete", {"name": "not-a-service"}, reject=True)
    other = fixture(pool.root, "outside-mcp-root")
    (other / "input").write_bytes(b"outside")
    await session.tool("orch_run", {**task, "workspace": str(other)}, reject=True)
    require(pool.call("jobs") == before, "MCP submitted a task outside its workspace")

    receipt = await session.tool("orch_run", task)
    job = pool.call("wait", receipt["id"])
    require(job["snapshot_id"] == receipt["snapshot_id"], "MCP job snapshot changed")
    result(pool, job, "lane-1", "mcp/first")
    status = await session.tool("orch_job", {"id": job["id"]})
    require(status["status"] == "succeeded" and status["exit_code"] == 0, "MCP job disagrees with CLI")
    logs = await session.tool("orch_logs", {"id": job["id"]})
    require(any("finished mcp/first" in s for s in logs["lines"]), "MCP did not return job output")
    await check_queue(pool, session, work)


async def verify(pool):
    work = fixture(pool.root, "mcp-work")
    with (pool.root / "mcp-stderr.log").open("wb") as diagnostics:
        process = await asyncio.create_subprocess_exec(
            pool.cli, "mcp", "--workspace", work, cwd=pool.root, env=pool.client,
            stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE, stderr=diagnostics,
            limit=2 ** 20,
        )
        try:
            await exercise(pool, Session(process, pool.client["ORCH_TOKEN"]), work)
            process.stdin.close()
            code = await asyncio.wait_for(process.wait(), timeout=10)
            require(code == 0, "MCP did not exit cleanly on EOF")
        finally:
            if process.returncode is None:
                with contextlib.suppress(ProcessLookupError):
                    process.kill()
                await process.wait()
    print("PASS MCP handshake, all 13 tools, workspace boundary, live submission and cancellation")
