"""Check the built site: every local link and fragment resolves, and the install command matches the README."""

import re
from html import escape
from html.parser import HTMLParser
from pathlib import Path
from urllib.parse import unquote, urlsplit

from build import OUT, ROOT, build


class Page(HTMLParser):
    def __init__(self):
        super().__init__()
        self.ids, self.refs = set(), []

    def handle_starttag(self, tag, attrs):
        attrs = dict(attrs)
        if "id" in attrs:
            self.ids.add(attrs["id"])
        for name in ("href", "src", "srcset"):
            if attrs.get(name):
                self.refs.append(attrs[name])


def main():
    build()
    pages = {}
    for path in OUT.glob("*.html"):
        page = Page()
        page.feed(path.read_text(encoding="utf-8"))
        pages[path.name] = page
    errors = []
    for name, page in pages.items():
        for ref in page.refs:
            url = urlsplit(ref)
            if url.scheme or ref.startswith("//"):
                continue
            target = unquote(url.path) or name
            if not (OUT / target).is_file():
                errors.append(f"{name}: missing {ref}")
            elif url.fragment and target in pages and url.fragment not in pages[target].ids:
                errors.append(f"{name}: no #{url.fragment} in {target}")
    readme = (ROOT / "README.md").read_text(encoding="utf-8")
    install = re.search(r"^```sh\n(.+)\n```$", readme.split("## Install\n", 1)[1], re.M)[1]
    if escape(install) not in (OUT / "index.html").read_text(encoding="utf-8"):
        errors.append("index.html: install command differs from the README")
    assert not errors, "\n".join(errors)
    print(f"Checked {len(pages)} pages")


if __name__ == "__main__":
    main()
