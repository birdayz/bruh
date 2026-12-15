"""Render the user-facing Markdown as the GitHub Pages project site (nerden.de/bruh/)."""

import json
import posixpath
import re
import shutil
import tomllib
from html import escape
from pathlib import Path
from urllib.parse import urljoin

from jinja2 import Environment, FileSystemLoader, StrictUndefined
from markdown_it import MarkdownIt

SITE = Path(__file__).resolve().parent
ROOT = SITE.parent
OUT = ROOT / "target/site/bruh"
REPO = "https://github.com/birdayz/bruh"
BRANCH = "main"
VERSION = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))["workspace"]["package"]["version"]
PAGES = {
    "README.md": ("start.html", "Getting started"),
    "docs/guide.md": ("guide.html", "Guide"),
    "docs/web.md": ("web.html", "Web UI"),
    "docs/compute.md": ("compute.html", "Docker compute"),
}
# A centred README image, as GitHub renders it: <p align="center"> <img alt=… src=… …> </p>.
CENTRED_IMAGE = re.compile(r'^<p align="center">\s*<img alt="([^"]*)" src="([^"]*)"[^>]*>\s*</p>$', re.M)


def content(source, text):
    if source == "README.md":
        # Reuse install, quick start and script mode, without the GitHub masthead.
        text = "# Getting started\n\n" + text[text.index("## Install"):text.index("## Web UI")]
    # The site renders Markdown without raw HTML; keep the README's screenshots as images.
    return CENTRED_IMAGE.sub(r"![\1](\2)", text)


def link(source, href):
    if href.startswith(("#", "https://", "http://", "mailto:")):
        return href
    path, sep, fragment = urljoin(source, href).partition("#")
    if path in PAGES:
        return PAGES[path][0] + sep + fragment
    if path.startswith("docs/images/"):
        name = posixpath.basename(path)
        shutil.copyfile(ROOT / path, OUT / name)
        return name
    kind = "tree" if (ROOT / path).is_dir() else "blob"
    return f"{REPO}/{kind}/{BRANCH}/{path}{sep}{fragment}"


def highlight(code, language, _attrs):
    if language == "console":
        return re.sub(r"^\$ .+$", r"<b>\g<0></b>", escape(code), flags=re.M)
    return escape(code)


def render(source, text, index):
    md = MarkdownIt("commonmark", {"html": False, "highlight": highlight}).enable(["table", "strikethrough"])
    tokens = md.parse(content(source, text))
    filename, title = PAGES[source]
    ids = set()
    for i, token in enumerate(tokens):
        if token.type == "heading_open":
            heading = "".join(child.content for child in tokens[i + 1].children)
            slug = re.sub(r"[^a-z0-9 -]", "", heading.lower()).strip().replace(" ", "-")
            anchor = slug
            n = 0
            while anchor in ids:
                n += 1
                anchor = f"{slug}-{n}"
            ids.add(anchor)
            token.attrSet("id", anchor)
            index.append({"title": heading, "page": title, "url": f"{filename}#{anchor}", "text": ""})
        elif token.type in ("inline", "fence") and index:
            index[-1]["text"] += " " + token.content
        for child in token.children or []:
            if child.type in ("image", "link_open"):
                attr = "src" if child.type == "image" else "href"
                child.attrSet(attr, link(source, child.attrGet(attr)))
    return md.renderer.render(tokens, md.options, {})


def build():
    if OUT.exists():
        shutil.rmtree(OUT)
    OUT.mkdir(parents=True)
    brand = ROOT / "assets/brand"
    for path in [SITE / "site.css", SITE / "site.js", brand / "icon-32.png", brand / "icon-256.png",
                 brand / "mark-dark.svg", brand / "social-preview.png",
                 brand / "wordmark-on-light.svg", brand / "wordmark-on-dark.svg",
                 *sorted((SITE / "fonts").iterdir())]:
        shutil.copy(path, OUT)
    icons = SITE / "icons"
    shutil.copy(icons / "LICENSE", OUT / "lucide-license.txt")
    for name in ("tui-coding.gif", "web-script.png", "web-approval.png"):
        shutil.copy(ROOT / "docs/images" / name, OUT)

    env = Environment(loader=FileSystemLoader(SITE), autoescape=True, undefined=StrictUndefined)
    env.globals.update(repo=REPO, branch=BRANCH, version=VERSION,
                       icon=lambda name: (icons / f"{name}.svg").read_text(encoding="utf-8"))
    index = []
    for source, (filename, title) in PAGES.items():
        article = render(source, (ROOT / source).read_text(encoding="utf-8"), index)
        html = env.get_template("docs.html").render(title=title, source=source, filename=filename, article=article)
        (OUT / filename).write_text(html, encoding="utf-8")
    (OUT / "search.json").write_text(json.dumps(index, ensure_ascii=False), encoding="utf-8")
    readme = (ROOT / "README.md").read_text(encoding="utf-8")
    section = readme.split("## Install\n", 1)[1].split("\n## ", 1)[0]
    install = re.search(r"^```sh\n(.+)\n```$", section, re.M)[1]
    (OUT / "index.html").write_text(env.get_template("home.html").render(
        title="An agent harness for coding and personal automation", filename="index.html", install=install),
        encoding="utf-8")
    print(f"Built {len(PAGES) + 1} pages and indexed {len(index)} sections in {OUT}")


if __name__ == "__main__":
    build()
