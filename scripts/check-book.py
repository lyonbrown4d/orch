"""Validate local mdBook pages, assets, and fragment links without network I/O."""
import sys
from html.parser import HTMLParser
from pathlib import Path
from urllib.parse import unquote, urlsplit


class Page(HTMLParser):
    def __init__(self, file):
        super().__init__()
        self.ids = set()
        self.links = []
        self.feed(file.read_text(encoding="utf-8"))
        self.close()

    def handle_starttag(self, tag, attrs):
        attrs = dict(attrs)
        if "id" in attrs:
            self.ids.add(attrs["id"])
        for key in ("src", "href"):
            if attrs.get(key):
                self.links.append((self.getpos()[0], attrs[key]))


def check(root):
    pages = {path.resolve(): Page(path) for path in root.rglob("*.html")}
    if root / "index.html" not in pages or len(pages) < 2:
        raise SystemExit("missing mdBook index or chapters")
    errors = []
    for path, page in pages.items():
        for line, href in page.links:
            url = urlsplit(href)
            if url.scheme or url.netloc:
                continue
            base = root if url.path.startswith("/") else path.parent
            dest = (base / unquote(url.path.lstrip("/"))).resolve() if url.path else path
            if dest.is_dir():
                dest = dest / "index.html"
            if not dest.is_relative_to(root) or not dest.is_file() or (
                dest in pages and url.fragment and unquote(url.fragment) not in pages[dest].ids
            ):
                errors.append(f"{path.relative_to(root)}:{line} -> {href}")
    if errors:
        raise SystemExit("\n".join(errors))
    print(f"Checked {len(pages)} HTML files and {sum(len(p.links) for p in pages.values())} links")


if __name__ == "__main__":
    check(Path(sys.argv[1]).resolve(strict=True))
