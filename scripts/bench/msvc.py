"""Resolve only the read-only libraries used by the Windows MSVC Rust fixture."""
import json
from pathlib import Path
import re
import subprocess


def latest_lib(base, parts):
    versions = [p for p in base.iterdir()
                if re.fullmatch(r"\d+(\.\d+)+", p.name) and p.is_dir()]
    for candidate in sorted(versions, key=lambda p: tuple(map(int, p.name.split("."))), reverse=True):
        dirs = [(candidate / suffix).resolve(strict=True) for suffix in parts
                if (candidate / suffix).is_dir()]
        if len(dirs) == len(parts):
            return dirs
    raise RuntimeError(f"no matching library set for {parts} under {base}")


def configure(tools, env):
    import winreg

    host = subprocess.check_output([tools / "bin" / "rustc.exe", "-vV"], env=env,
                                   cwd=tools, text=True, timeout=15)
    target = next(line.removeprefix("host: ") for line in host.splitlines() if line.startswith("host: "))
    if not target.endswith("-windows-msvc"):
        return "", []
    machine = {"x86_64": "x64", "i686": "x86", "aarch64": "arm64"}[target.split("-")[0]]
    finder = Path(env["PROGRAMFILES(X86)"]) / "Microsoft Visual Studio" / "Installer" / "vswhere.exe"
    component = "ARM64" if machine == "arm64" else "x86.x64"
    installation = subprocess.check_output(
        [finder, "-latest", "-products", "*", "-requires", f"Microsoft.VisualStudio.Component.VC.Tools.{component}",
         "-property", "installationPath", "-utf8"], env=env, cwd=tools, timeout=15,
        encoding="utf-8-sig").strip()
    if not installation:
        raise RuntimeError("install MSVC C++ tools to run Windows Rust tests")
    visual_cpp = Path(installation) / "VC" / "Tools" / "MSVC"
    with winreg.OpenKey(winreg.HKEY_LOCAL_MACHINE, r"SOFTWARE\Microsoft\Windows Kits\Installed Roots") as key:
        sdk = Path(winreg.QueryValueEx(key, "KitsRoot10")[0]) / "Lib"
    library, linker_dir = latest_lib(visual_cpp, [f"lib/{machine}", f"bin/Host{machine}/{machine}"])
    linker = linker_dir / "link.exe"
    if not linker.is_file():
        raise FileNotFoundError(linker)
    libs = [library]
    libs.extend(latest_lib(sdk, [f"um/{machine}", f"ucrt/{machine}"]))
    # Configure rustc via argv rather than inheriting the caller's entire LIB or PATH.
    flags = ["-Cdebuginfo=0", "-Clink-arg=/INCREMENTAL:NO", *(f"-Lnative={path.as_posix()}" for path in libs)]
    config = (f"\n[target.{target}]\nlinker = {json.dumps(linker.as_posix())}\n"
              f"rustflags = {json.dumps(flags)}\n")
    return config, [*libs, linker_dir]
