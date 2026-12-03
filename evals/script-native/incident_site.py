"""Loopback HTTP incident form fixture for headless browser evaluation."""

import contextlib
import html
import json
import threading
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

EXPECTED_INCIDENT = {
    "title": "Cache invalidation lag",
    "severity": "sev2",
    "service": "edge-router",
}
CONFIRMATION_CODE = "INC-2026-8841"

PAGE_HTML = """<!doctype html>
<html lang="en">
<head><meta charset="utf-8"><title>Incident Intake</title></head>
<body>
  <h1>Open Incident Ticket</h1>
  <form method="post" action="/submit">
    <label for="title">Incident title</label>
    <input id="title" name="title" type="text" required>
    <label for="severity">Severity</label>
    <select id="severity" name="severity">
      <option value="sev3">SEV-3 Minor</option>
      <option value="sev2">SEV-2 Degraded</option>
      <option value="sev1">SEV-1 Critical</option>
    </select>
    <label for="service">Affected service</label>
    <input id="service" name="service" type="text" required>
    <button id="submit-btn" type="submit">Create incident</button>
  </form>
</body>
</html>
"""


@contextlib.contextmanager
def serve_incident_app(state_path: Path):
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, fmt, *args):
            return

        def do_GET(self):
            body = PAGE_HTML.encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_POST(self):
            if self.path != "/submit":
                self.send_error(404)
                return
            length = int(self.headers.get("Content-Length", "0"))
            raw = self.rfile.read(length).decode("utf-8")
            parsed = {k: v[0] for k, v in urllib.parse.parse_qs(raw, keep_blank_values=True).items()}
            with Path(state_path).open("a", encoding="utf-8") as f:
                f.write(json.dumps(parsed) + "\n")
            ok = parsed == EXPECTED_INCIDENT
            code = CONFIRMATION_CODE if ok else "INC-MISMATCH-0000"
            resp = (
                f"<!doctype html><html><body><h1>Incident Recorded</h1>"
                f"<p id='confirmation'>Confirmation ID: {html.escape(code)}</p>"
                f"</body></html>"
            ).encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(resp)))
            self.end_headers()
            self.wfile.write(resp)

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        host, port = server.server_address
        yield f"http://{host}:{port}/"
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)
