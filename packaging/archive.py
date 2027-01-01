"""Build a native release archive. The runtime has no dependency on Python."""
import argparse
import os
import platform
import re
import tarfile
import zipfile
from pathlib import Path


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("version")
    parser.add_argument("--debug", action="store_true", help="Package a local debug build")
    parser.add_argument("--book", type=Path, help="Include the rendered mdBook directory")
    args = parser.parse_args()
    version = args.version
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9.+-]*", version):
        raise SystemExit("invalid version")
    machine = platform.machine().lower()
    arch = {"x86_64": "amd64", "amd64": "amd64", "aarch64": "arm64", "arm64": "arm64"}[machine]
    system = platform.system().lower()
    os.makedirs("dist", exist_ok=True)
    base = f"dist/orch-{version}-{system}-{arch}"
    suffix = ".exe" if os.name == "nt" else ""
    release = Path(os.environ.get("CARGO_TARGET_DIR", "target")) / ("debug" if args.debug else "release")
    if args.debug:
        base += "-debug"
    files = [(release / (name + suffix), name + suffix)
             for name in ("orch", "orch-server", "orch-lsp", "orch-vpn")]
    files.extend([("packaging/MXC-LICENSE.md", "MXC-LICENSE.md"),
                  ("packaging/README.md", "INSTALL.md"), ("README.md", "README.md")])
    summary = Path("docs/SUMMARY.md").read_text(encoding="utf-8")
    chapters = re.findall(r"\]\(([a-z0-9-]+\.md)\)", summary)
    examples = Path("docs/examples.md").read_text(encoding="utf-8")
    inputs = re.findall(r"#include \.\./(examples/[a-z0-9.-]+)", examples)
    for item in ["book.toml", "docs/SUMMARY.md", "packaging/README.md", "ROADMAP.md",
                 "scripts/rust-smoke.ps1", "scripts/rust-smoke-http.ps1", "scripts/check-book.py",
                 *(f"crates/{name}/README.md" for name in ("consensus", "drivers", "discovery", "observability")),
                 *(f"docs/{name}" for name in chapters), *inputs]:
        files.append((item, item))
    if args.book:
        if not (args.book / "index.html").is_file():
            raise SystemExit("expected rendered mdBook index.html")
        for path in sorted(args.book.rglob("*")):
            if path.is_file() and not path.is_symlink():
                files.append((path, "book/" + path.relative_to(args.book).as_posix()))
    if suffix:
        with zipfile.ZipFile(base + ".zip", "w", zipfile.ZIP_DEFLATED) as out:
            for src, dest in files:
                out.write(src, dest)
    else:
        with tarfile.open(base + ".tar.gz", "w:gz") as out:
            for src, dest in files:
                out.add(src, arcname=dest)


if __name__ == "__main__":
    main()
