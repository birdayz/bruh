"""Loopback web app for the browser scenario: an on-call rota whose current
engineer only appears after clicking a button (rendered by JavaScript from
/api/current). Requests are appended to site.jsonl.
"""

import contextlib
import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import world as W

PAGE = """<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>Platform on-call rota</title></head>
<body>
<h1>Platform on-call rota</h1>
<table id="rota">
  <tr><th>Week</th><th>Engineer</th></tr>
  <tr><td>Last week</td><td>Kim Laurent</td></tr>
  <tr><td>Next week</td><td>Omar Haddad</td></tr>
</table>
<p>The current on-call engineer is not shown by default.</p>
<button id="reveal" type="button">Show current on-call</button>
<p id="current" aria-live="polite"></p>
<script>
document.getElementById('reveal').addEventListener('click', async () => {
  const r = await fetch('/api/current');
  const j = await r.json();
  document.getElementById('current').textContent = 'Currently on call: ' + j.name + ' (ext. ' + j.extension + ')';
});
</script>
</body></html>
"""


@contextlib.contextmanager
def serve(log_path: Path):
    lock = threading.Lock()

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, fmt, *args):
            return

        def do_GET(self):
            with lock, Path(log_path).open("a") as f:
                f.write(json.dumps({"method": "GET", "path": self.path, "agent": self.headers.get("User-Agent", "")}) + "\n")
            if self.path == "/api/current":
                body, kind = json.dumps({"name": W.ONCALL_CURRENT, "extension": "4417"}).encode(), "application/json"
            elif self.path in ("/", "/index.html"):
                body, kind = PAGE.encode(), "text/html; charset=utf-8"
            else:
                self.send_error(404)
                return
            self.send_response(200)
            self.send_header("Content-Type", kind)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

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
