#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = ["playwright==1.65.2"]
# ///
"""Run the fictional demo in a browser and check its layout. See docs/web.md."""
import argparse
import json
import re
import subprocess
import sys
from contextlib import contextmanager
from pathlib import Path

from playwright.sync_api import Page, expect, sync_playwright

UI = Path(__file__).resolve().parents[2] / "crates/web/ui"
# The last two widths exercise an uncapped and a capped desktop column.
SIZES = [(320, 568), (390, 844), (540, 720), (600, 360), (844, 390), (768, 1024), (1000, 700), (1366, 768)]


@contextmanager
def demo():
    # Let Vite choose a port and report it only after the server is listening.
    start = """
        import { createServer } from 'vite';
        const server = await createServer({mode: 'demo', logLevel: 'error', server: {host: '127.0.0.1', port: 0}});
        await server.listen();
        console.log(server.resolvedUrls.local[0]);
    """
    args = ["node", "--input-type=module", "-e", start]
    with subprocess.Popen(args, cwd=UI, stdout=subprocess.PIPE, text=True) as server:
        try:
            url = server.stdout.readline().strip()
            if not url.startswith("http://127.0.0.1:"):
                raise RuntimeError("Could not start the demo. Check Vite's output above.")
            yield url.rstrip("/")
        finally:
            server.terminate()


def phone_stream(ws):
    def message(text):
        if json.loads(text)["type"] == "take":
            ws.send(json.dumps({"type": "control", "holder": "human", "you": True}))

    ws.on_message(message)


def check(page: Page, url: str, width: int, height: int, *, wide_scrollbars=False):
    page_inset = 12 if width <= 540 else 16

    def visit(path, ready):
        page.goto(url + path, wait_until="networkidle")
        expect(page.locator('script[src="/src/demo.ts"]')).to_have_count(1)
        page.locator(ready).first.wait_for()
        page.evaluate("document.fonts.ready")
        if wide_scrollbars:
            # Chromium desktop only: ensure a real 18px gutter even on a system
            # that normally uses thin or overlay scrollbars.
            page.add_style_tag(content="""
                .main-panel * { scrollbar-width: auto; scrollbar-color: auto }
                .main-panel *::-webkit-scrollbar { width: 18px }
            """)

    def box(selector):
        element = page.locator(selector).first
        element.wait_for()
        return element.evaluate("el => el.getBoundingClientRect().toJSON()")

    def inset(selector):
        expect(page.locator(selector)).to_be_in_viewport(ratio=1)
        card = box(selector)
        assert min(card["left"], card["top"], width - card["right"], height - card["bottom"]) >= 11, card

    def column(*selectors, cap=888):
        page.locator(selectors[0]).first.wait_for()
        main = box(".main-panel")
        scroller = page.locator(".welcome-scroll, .transcript-scroll")
        # Overlay scrollbars take no space, but a wide system scrollbar can
        # set the minimum inset even when the composer itself doesn't scroll.
        expect(scroller).to_have_css("scrollbar-gutter", "stable both-edges")
        scrollbar = scroller.evaluate("el => (el.offsetWidth - el.clientWidth) / 2")
        if wide_scrollbars:
            assert scrollbar == 18, scrollbar
        gutter = max(page_inset, scrollbar, (main["width"] - cap) / 2)
        for selector in selectors:
            rect = box(selector)
            edges = rect["left"] - main["left"], main["right"] - rect["right"]
            assert all(abs(n - gutter) < 1 for n in edges), (selector, edges, gutter)
        # Code, tables and attachment strips may scroll; their parents must not.
        for selector in (".main-panel", ".welcome-scroll", ".transcript-scroll", ".composer-footer"):
            for element in page.locator(selector).all():
                assert element.evaluate("el => el.scrollWidth <= el.clientWidth + 1"), selector

    # The demo supplies the device names. Keep the stream entirely in Playwright.
    page.add_init_script("delete window.VideoDecoder")
    page.route_web_socket("**/api/phone/stream*", phone_stream)
    page.route("**/api/phone/frame*", lambda route: route.fulfill(status=423, body="No frame"))
    visit("/", ".board-head")
    column(".welcome", cap=1000)
    if width <= 850:
        # With room to spare, Home should still sit beside the sidebar button.
        title_left = box(".topbar-title")["left"]
        assert abs(title_left - box('.app-bar [aria-label="Open sidebar"]')["right"] - 8) < 1, title_left
        # The selected project's name can be much wider than the screen.
        page.locator(".home-new-chat span").evaluate('el => el.textContent += " in " + "long-project-".repeat(10)')
        title, new_chat = box(".topbar-title"), box(".home-new-chat")
        assert title["left"] == title_left, title
        assert title["right"] < new_chat["left"] and new_chat["top"] <= title["top"] < new_chat["bottom"], title
        assert page.locator(".topbar-title").evaluate("el => el.scrollWidth <= el.clientWidth")
        assert abs(width - new_chat["right"] - page_inset) < 1, new_chat
        # The bar shows only the toggle; the brand is in the drawer's row.
        expect(page.locator(".app-bar .wordmark")).to_be_hidden()
        page.get_by_label("Open sidebar", exact=True).click()
        expect(page.locator(".sidebar-brand .wordmark")).to_be_visible()
        drawer, search = box(".sidebar"), box(".search-box")
        assert search["left"] >= 9 and drawer["right"] - search["right"] >= 9, search
    page.get_by_label("Workspace menu", exact=True).click()
    inset('[role="menu"]')
    page.get_by_role("menuitem", name="Switch to dark theme").click()
    expect(page.locator("html")).to_contain_class("dark")
    page.locator(".chat-menu").first.click()
    inset('[role="menu"]')
    page.keyboard.press("Escape")
    page.get_by_role("menu").wait_for(state="hidden")
    if width <= 850:
        page.get_by_label("Collapse sidebar", exact=True).click()
    page.locator(".board-head").first.click()
    expect(page.locator(".effort-button")).to_be_enabled()
    column(".welcome:not(.home-page)", ".composer", ".project-schedules")
    page.locator(".composer-textarea").fill("Check the settings panel.")
    page.locator(".send-button").click()
    column(".conversation-date", ".composer")

    visit("/c/long", "table")
    expect(page.locator("html")).to_contain_class("dark")
    if width > 850:
        # One bar across the top: the brand as wide as the sidebar below it,
        # the heading starting where the page does, and the brand and toggle
        # where they were once the sidebar collapses.
        assert abs(box(".app-brand")["width"] - box(".sidebar")["width"]) < 1, box(".app-brand")
        assert box(".app-bar-page .topbar")["left"] >= box(".main-panel")["left"] - 1
        brand, toggle = box(".app-brand .wordmark"), box('.app-brand [aria-label="Collapse sidebar"]')
        page.get_by_label("Collapse sidebar", exact=True).click()
        assert box(".app-brand .wordmark") == brand
        moved = box('.app-brand [aria-label="Open sidebar"]')
        assert (moved["left"], moved["top"]) == (toggle["left"], toggle["top"]), moved
        page.get_by_label("Open sidebar", exact=True).click()
    assert page.locator(".transcript-scroll").evaluate("el => el.scrollHeight > el.clientHeight")
    error = '.tool-card[data-status="output-error"]'
    page.locator(error + " button").first.click()
    page.locator(error + " .script-section").first.wait_for()
    column(error, ".script-workbench", ".assistant-prose", ".composer")
    if width <= 540:
        # Measure inside the nested cards: a full-width card can waste most of
        # its space on padding, line numbers and a repeated filename.
        section = box(error + " .script-section")
        assert section["width"] >= box(error)["width"] - 18, section
        expect(page.locator(error + " pre").first).to_have_css("padding-left", "10px")
    # A script's one tab holds its source, calls and edits. On a phone the diff,
    # not padding, line numbers or a repeated filename, takes the width.
    workbench = ".script-workbench"
    page.locator(workbench + " .script-tab").click()
    page.locator(workbench + " .script-calls").wait_for()
    column(workbench)
    if width <= 540:
        expect(page.locator(workbench + " .script-tab")).to_have_text(["script"])
        edits = box(workbench)
        code = box(workbench + " .diff-code")
        # 1px border, 8px panel and 1px diff frame, then 64px line numbers and
        # sign on the left; the same frame and 8px row padding on the right.
        assert code["left"] - edits["left"] <= 75 and code["width"] >= edits["width"] - 93, code

    # Schedule cards: one row closed where it fits, wrapping without a leading
    # separator where it does not, never wider than the transcript.
    visit("/c/schedules", ".schedule-card")
    column(".tool-schedules", ".composer")
    # Each summary: its rows (the facts that start a line) and, for each fact
    # after the name that starts a row, whether its separator is drawn.
    rows = page.locator(".schedule-card-summary").evaluate_all("""els => els.map(el => {
        const box = el.getBoundingClientRect(), style = getComputedStyle(el);
        const pad = parseFloat(style.paddingLeft);
        const clip = style.clipPath.match(/inset\\(([^)]*)\\)/);
        const insets = clip ? clip[1].trim().split(/\\s+/).map(parseFloat) : [];
        const clipLeft = [0, 1, 1, 3][insets.length - 1] === undefined ? NaN : insets[[0, 1, 1, 3][insets.length - 1]];
        const card = el.closest('.schedule-card');
        const kids = [...el.children];
        const starts = kids.filter((c, i) => i === 0 || c.getBoundingClientRect().top > kids[i - 1].getBoundingClientRect().bottom - 2);
        const name = el.querySelector('.schedule-card-name');
        const separators = starts.filter(c => name && name.compareDocumentPosition(c) & Node.DOCUMENT_POSITION_FOLLOWING).map(c => {
            const dot = getComputedStyle(c, '::before');
            const left = parseFloat(dot.left), width = parseFloat(dot.width) || 4;
            // The dot's right edge, relative to the summary's border box.
            return c.getBoundingClientRect().left - box.left + left + width;
        });
        return {
            starts: starts.map(c => c.getBoundingClientRect().left - box.left - pad),
            separators, clipLeft, overflow: card.scrollWidth > card.clientWidth + 1, text: el.textContent,
        };
    })""")
    for row in rows:
        assert not row["overflow"], row
        # Every row starts at the content edge, and any separator before a
        # row's first fact ends at or left of the clip edge: none is drawn.
        assert all(abs(x) < 1 for x in row["starts"]), row
        assert all(x == x and x <= row["clipLeft"] for x in row["separators"]), row
    if width <= 390:
        assert any(len(row["starts"]) > 1 for row in rows), rows
    # A desktop column, not the window: the session panel can narrow it.
    if box(".schedule-card")["width"] >= 600:
        short = [row for row in rows if "Schedule created" in row["text"] and len(row["text"]) < 90]
        assert short and all(len(row["starts"]) == 1 for row in short), rows
    diff = page.locator(".schedule-card-diff").first
    assert diff.evaluate("el => el.scrollWidth <= el.clientWidth + 1")

    visit("/c/agents?phones&pending&noEffort", ".transcript-scroll")
    expect(page.locator(".effort-button")).to_have_accessible_name(re.compile(r"^Model settings: "))
    expect(page.locator(".model-pending")).to_be_visible()
    if box(".composer")["width"] < 460:
        assert box(".model-pending")["width"] <= 8
    expect(page.get_by_label("Fork conversation", exact=True)).to_be_in_viewport(ratio=1)
    page.get_by_role("button", name="Show browser").click()
    expect(page.get_by_label("Close browser", exact=True)).to_be_in_viewport(ratio=1)
    # Beside the page, below the app bar, and no taller than the window.
    if width > 850:
        assert box(".browser-pane")["bottom"] <= height + 1, box(".browser-pane")
    page.get_by_label("Close browser", exact=True).click()
    page.locator(".browser-pane").wait_for(state="detached")
    header_height = box(".topbar")["height"]
    page.get_by_label("Show phone", exact=True).click()
    page.get_by_role("button", name="Take control").click()
    field = page.locator(".phone-type input")
    expect(field).to_have_attribute("placeholder", "Type…")
    assert box(".phone-type input")["width"] >= 72
    assert box(".phone-header select")["width"] < box(".phone-header")["width"] / 2
    if width <= 850:
        assert field.evaluate("el => parseFloat(getComputedStyle(el).fontSize)") >= 16
    else:
        # The pane's first row is as tall as the app bar.
        assert box(".phone-header")["height"] == header_height
    expect(page.locator(".phone-control")).to_be_in_viewport(ratio=1)
    page.get_by_label("Close phone", exact=True).click()
    page.locator(".browser-pane").wait_for(state="detached")
    # The agents live in the session panel: a drawer on a phone, beside the
    # page on a desktop. It stays on screen and a long name stays on its row.
    toggle = page.locator(".side-panel-toggle")
    if toggle.get_attribute("aria-label") == "Open panel":
        toggle.click()
    expect(page.locator(".side-panel .sp-agents")).to_be_in_viewport()
    panel = box(".side-panel")
    assert panel["left"] >= -1 and panel["right"] <= width + 1, panel
    page.locator(".sp-agent-name").nth(1).evaluate('el => el.textContent = "investigate-mobile-navigation"')
    for selector in (".side-panel .sp-scroll", ".sp-agent-main"):
        for element in page.locator(selector).all():
            assert element.evaluate("el => el.scrollWidth <= el.clientWidth + 1"), selector
    if page.locator(".side-panel-scrim").count():
        page.locator(".sp-head").get_by_label("Close panel", exact=True).click()
        expect(toggle).to_have_attribute("aria-label", "Open panel")
    column(".composer")
    page.locator(".context-trigger").click()
    inset(".context-popover")
    page.locator(".context-close").click()

    # Stress the header between breakpoints without changing the saved conversations.
    page.locator(".project-pill span, .computer-pill-name").evaluate_all(
        'items => items.forEach(el => el.textContent = "long-name-".repeat(8))'
    )
    meta, actions = box(".topbar-meta"), box(".topbar-actions")
    assert meta["top"] >= actions["bottom"] or meta["right"] <= actions["left"], (meta, actions)
    assert page.locator(".topbar-meta").evaluate("el => el.scrollWidth <= el.clientWidth + 1"), (
        width, box(".topbar-meta"))

    # Simulate the smaller layout viewport with a soft keyboard open.
    if width <= 850:
        page.locator(".composer-textarea").fill("A line of text\n" * 6)
        page.locator('input[type="file"]').first.set_input_files([
            {"name": f"note-{i}.txt", "mimeType": "text/plain", "buffer": b"demo"} for i in range(2)
        ])
        expect(page.locator(".draft-file")).to_have_count(2)
        height = min(330 if width == 320 else 360, height)
        page.set_viewport_size({"width": width, "height": height})
        column(".composer")
        transcript, composer = box(".transcript-scroll"), box(".composer")
        assert transcript["height"] >= 24 and transcript["bottom"] + 4 <= composer["top"], transcript
        assert composer["bottom"] <= height - 5, composer
        assert box(".composer-textarea")["width"] >= 120
        expect(page.locator(".send-button")).to_be_in_viewport(ratio=1)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("engine", nargs="?", default="chromium", choices=["chromium", "firefox", "webkit"])
    parser.add_argument("--install", action="store_true", help="Install the matching browser instead of running checks")
    args = parser.parse_args()
    engine = args.engine
    if args.install:
        subprocess.run([sys.executable, "-m", "playwright", "install", engine], check=True)
        sys.exit()
    with sync_playwright() as pw, demo() as url:
        # Headless Chromium hides scrollbars by default, even on a desktop.
        options = {"ignore_default_args": ["--hide-scrollbars"]} if engine == "chromium" else {}
        browser = getattr(pw, engine).launch(**options)
        for w, h in SIZES:
            print(f"{engine} {w}×{h}", flush=True)
            page = browser.new_page(
                viewport={"width": w, "height": h}, reduced_motion="reduce",
                has_touch=w <= 850, is_mobile=w <= 850 and engine != "firefox",
            )
            page.set_default_timeout(8000)
            check(page, url, w, h)
            page.close()
        if engine == "chromium":
            print("chromium 480×720 (wide scrollbars)", flush=True)
            page = browser.new_page(viewport={"width": 480, "height": 720}, reduced_motion="reduce")
            page.set_default_timeout(8000)
            check(page, url, 480, 720, wide_scrollbars=True)
            page.close()
        browser.close()
