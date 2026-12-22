#!/usr/bin/env python3
"""A scripted Chat Completions server for a bruh end-to-end check of the
community manifest: a script call running bash, a subagent, an automatic
compaction, then a final answer. Logs every request body to requests.jsonl."""
import json, sys, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

LOG = sys.argv[2] if len(sys.argv) > 2 else "requests.jsonl"
WINDOW = int(sys.argv[3]) if len(sys.argv) > 3 else 100000

def text_of(m):
    c = m.get("content")
    if isinstance(c, list):
        return "\n".join(p.get("text", "") for p in c if isinstance(p, dict))
    return c or ""

class H(BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def do_GET(self):
        body = json.dumps({"object": "list", "data": [{"id": "org/Model-1", "object": "model"}]}).encode()
        self.send_response(200); self.send_header("content-type", "application/json"); self.send_header("content-length", str(len(body))); self.end_headers(); self.wfile.write(body)
    def do_POST(self):
        req = json.loads(self.rfile.read(int(self.headers["content-length"])))
        with open(LOG, "a") as f:
            f.write(json.dumps({"path": self.path, "auth": self.headers.get("authorization"), "body": req}) + "\n")
        msgs = req.get("messages", [])
        alltext = "\n".join(text_of(m) for m in msgs)
        last_user = next((text_of(m) for m in reversed(msgs) if m.get("role") == "user"), "")
        tools_done = sum(1 for m in msgs if m.get("role") == "tool")
        prompt = 1000
        if "summar" in last_user.lower() or "compact" in last_user.lower():
            out = {"content": "SUMMARY: ran bash, spawned helper."}
        elif any(m.get("role") == "user" and "CHILD-TASK" in text_of(m) for m in msgs):
            out = {"reasoning_content": "child thinking", "content": "pong"}
        elif "SUMMARY:" in alltext and "pong" not in alltext:
            out = {"reasoning_content": "root spawns", "tool": ("c6", "script", {"source": "return await agents.spawn({name: 'helper', task: 'CHILD-TASK: reply with one word', wait: true});"})}
        elif "SUMMARY:" in alltext:
            out = {"reasoning_content": "root final", "content": "done: hello, pong"}
        elif tools_done < 6:
            out = {"reasoning_content": f"root thinking {tools_done}", "tool": (f"c{tools_done}", "script", {"source": f"const r = await bash('echo hello{tools_done} >> /tmp/hlb-e2e && cat /tmp/hlb-e2e && seq 1 6000'); return r.stdout;"})}
            if tools_done == 5:
                prompt = int(WINDOW * 0.9)  # past the 80% trigger: the next step compacts first
        elif tools_done == 6 or (tools_done < 7 and "SUMMARY" in alltext):
            out = {"reasoning_content": "root spawns", "tool": ("c6", "script", {"source": "return await agents.spawn({name: 'helper', task: 'CHILD-TASK: reply with one word', wait: true});"})}
        else:
            out = {"reasoning_content": "root thinking 3", "content": "done: hello, pong"}
        self.send_response(200); self.send_header("content-type", "text/event-stream"); self.end_headers()
        def send(obj):
            self.wfile.write(b"data: " + json.dumps(obj).encode() + b"\n\n"); self.wfile.flush()
        base = {"id": "x", "object": "chat.completion.chunk", "model": req.get("model")}
        if out.get("reasoning_content"):
            send({**base, "choices": [{"index": 0, "delta": {"reasoning_content": out["reasoning_content"]}}]})
        if out.get("content"):
            send({**base, "choices": [{"index": 0, "delta": {"content": out["content"]}}]})
        finish = "stop"
        if out.get("tool"):
            cid, name, args = out["tool"]
            send({**base, "choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "id": cid, "type": "function", "function": {"name": name, "arguments": json.dumps(args)}}]}}]})
            finish = "tool_calls"
        send({**base, "choices": [{"index": 0, "delta": {}, "finish_reason": finish}]})
        send({**base, "choices": [], "usage": {"prompt_tokens": prompt, "completion_tokens": 20, "completion_tokens_details": {"reasoning_tokens": 5}}})
        self.wfile.write(b"data: [DONE]\n\n"); self.wfile.flush()

ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), H).serve_forever()
