"""Prepare controlled, offline projects. No user repository is captured."""
from dataclasses import dataclass
import os
from pathlib import Path
import shutil
import subprocess

ROOT = Path(__file__).resolve().parents[2] / "examples" / "benchmarks"
EXE = ".exe" if os.name == "nt" else ""


def checked(command, cwd, env):
    return subprocess.check_output(command, cwd=cwd, env=env, text=True, timeout=90).strip()


def environment():
    # Avoid loading operator credentials, server settings, telemetry or Git hooks.
    keep = {"PATH", "SYSTEMROOT", "WINDIR", "PATHEXT", "COMSPEC", "TEMP", "TMP", "TMPDIR",
            "HOME", "USERPROFILE", "LOCALAPPDATA", "APPDATA", "PROGRAMDATA", "PROGRAMFILES",
            "PROGRAMFILES(X86)", "PROGRAMW6432", "LANG", "LC_ALL", "RUSTUP_HOME",
            "RUSTUP_TOOLCHAIN", "CARGO_HOME", "INCLUDE", "LIB", "LIBPATH", "VCINSTALLDIR"}
    return {**{k: v for k, v in os.environ.items() if k.upper() in keep},
            "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": os.devnull,
            "NO_PROXY": "*", "CARGO_NET_OFFLINE": "true", "GOTOOLCHAIN": "local",
            "GOPROXY": "off", "GOSUMDB": "off", "GOENV": "off"}


@dataclass(frozen=True)
class Project:
    command: tuple
    source: str
    template: str
    failure: int


PROJECTS = {
    "node": Project(("node", "--test", "test.js"), "value.cjs", "module.exports = %d;\n", 1),
    "go": Project(("go", "test", "-count=1", "-v", "."), "value.go", "package decimal\n\nconst input = %d\n", 1),
    "rust": Project(("cargo", "test", "--locked", "--offline", "--lib"),
                    "src/value.rs", "pub const INPUT: u32 = %d;\n", 101),
}

INPUTS = {
    "node": ("value.cjs", "test.js"),
    "go": ("go.mod", "value.go", "decimal_test.go"),
    "rust": ("Cargo.toml", "Cargo.lock", "src/lib.rs", "src/value.rs"),
}


def prepare(language, root, env):
    """Discover a real toolchain, avoiding version-manager proxies inside MXC."""
    seed = root / "seed"
    for item in (*INPUTS[language], "expected.txt"):
        source = ROOT / language / item
        if not source.is_file() or source.resolve() != source:
            raise ValueError(f"expected a regular benchmark fixture: {source}")
        destination = seed / item
        destination.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(source, destination)
    program = PROJECTS[language].command[0]
    if language == "rust":
        tools = Path(checked(["rustc", "--print", "sysroot"], seed, env)).resolve()
    elif language == "go":
        tools = Path(checked(["go", "env", "GOROOT"], seed, env)).resolve()
    else:
        tools = Path(checked(["node", "-p", "process.execPath"], seed, env)).resolve().parent
    if tools in (Path(tools.anchor), Path.home()):
        raise RuntimeError(f"refusing broad toolchain grant: {tools}")
    bin_dir = tools / "bin" if language != "node" else tools
    binary = bin_dir / (program + EXE)
    if not binary.is_file():
        raise FileNotFoundError(binary)
    env["PATH"] = str(bin_dir) + os.pathsep + env["PATH"]
    version = checked([binary, "version" if language == "go" else "--version"], seed, env)
    roots = [tools]
    if language == "rust":
        # Vendor just the locked fixture dependency from the existing Cargo cache.
        # Cargo generates the directory-source checksums, including the package hash.
        config = checked([binary, "vendor", "--respect-source-config", "--offline",
                          "--locked", "vendor"], seed, env)
        if not (seed / "vendor" / "itoa" / "Cargo.toml").is_file():
            raise RuntimeError("cargo vendor did not materialize itoa")
        if os.name == "nt":
            from .msvc import configure
            target_config, libs = configure(tools, env)
            config += "\n" + target_config
            roots.extend(libs)
        (seed / ".cargo").mkdir(exist_ok=True)
        (seed / ".cargo" / "config.toml").write_text(config + "\n", encoding="utf-8")
    return os.pathsep.join(map(str, roots)), version


def remote_seed(root, worker_cache):
    """Build a portable Rust seed without the submitter's MSVC or registry paths."""
    seed = root / "seed"
    if worker_cache:
        # Leave only the fixture manifest, lock, sources and test input.
        clean = root / "seed-offline"
        for item in (*INPUTS["rust"], "expected.txt"):
            (clean / item).parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(seed / item, clean / item)
        return clean
    (seed / ".cargo" / "config.toml").write_text(
        '[source.crates-io]\nreplace-with = "orch-vendor"\n'
        '[source.orch-vendor]\ndirectory = "vendor"\n', encoding="utf-8")
    return seed


def workspace(seed, path, project, value, fail, env, mixed, probe=None):
    shutil.copytree(seed, path)
    # One staged baseline, one unstaged edit, and one untracked assertion.
    (path / "expected.txt").unlink()
    checked(["git", "init", "--quiet", "--template="], path, env)
    checked(["git", "add", "-f", "--", "."], path, env)
    (path / project.source).write_text(project.template % value, encoding="utf-8")
    (path / "expected.txt").write_text(str(value + int(fail)), encoding="utf-8")
    if mixed:
        # Keep even sub-second tests in flight across the worker polling interval.
        (path / "overlap.txt").write_text("mixed acceptance only", encoding="utf-8")
    if probe is not None:
        (path / "cache-probe.txt").write_bytes(probe)
    files = [p.read_bytes() for p in path.rglob("*")
             if p.is_file() and ".git" not in p.relative_to(path).parts]
    return sum(map(len, files)), len(set(files))


def local_env(base, home):
    home.mkdir()
    return {**base, "TMPDIR": str(home), "TEMP": str(home), "TMP": str(home),
            "HOME": str(home), "USERPROFILE": str(home), "CARGO_HOME": str(home / "cargo"),
            "GOCACHE": str(home / "go-build"), "GOPATH": str(home / "go")}
