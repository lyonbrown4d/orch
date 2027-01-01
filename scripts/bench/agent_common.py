"""Fixed Node fixture and assertions for the disposable agent checks."""
import time


def require(ok, reason):
    if not ok:
        raise RuntimeError(reason)


def until(read, reason, timeout=45):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = read()
        if value:
            return value
        time.sleep(0.25)
    raise TimeoutError(reason)


def fixture(root, name):
    work = root / name
    work.mkdir()
    (work / "input").write_bytes(b"first")
    (work / "probe.cjs").write_text(
        """const fs = require('node:fs');
const [label, delay, code] = process.argv.slice(2);
const result = label + '/' + fs.readFileSync('input', 'utf8');
console.log('started ' + result);
setTimeout(() => {
    fs.writeFileSync('observed.txt', result);
    console.log('finished ' + result);
    process.exitCode = Number(code);
}, Number(delay));
""", encoding="utf-8")
    return work


def command(label, delay=0, code=0):
    return ["node", "probe.cjs", label, str(delay), str(code)]


def result(pool, job, node, expected, code=0):
    require(job["node"] == node, f"wrong worker for {expected}")
    require(job["status"] == ("failed" if code else "succeeded")
            and job["exit_code"] == code and not job.get("error"), f"wrong exit for {expected}")
    lines = pool.call("logs", job["id"])
    require(any(f"finished {expected}" in line for line in lines), f"missing log for {expected}")
    output = pool.root / ("artifact-" + job["id"])
    receipt = pool.call("artifacts", job["id"], "--output", output)
    require(receipt["job"] == job["id"] and (output / "observed.txt").read_bytes() == expected.encode(),
            f"wrong artifact for {expected}")
