# A local stand-in for Anthropic's API, for the hand-over proof: every streamed /v1/messages gets
# a slow answer (one word every `gap` seconds, `words` of them), numbered by request, so a call cut
# mid-stream and the call that follows it can be told apart. Logs time, path, model, and how each
# stream ended; never headers or bodies.
import json, sys, time, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
PORT, LOG, WORDS, GAP = int(sys.argv[1]), open(sys.argv[2], "a"), int(sys.argv[3]), float(sys.argv[4])
count, lock = [0], threading.Lock()
def log(*a):
    print("%.3f" % time.time(), *a, file=LOG, flush=True)
class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *a): pass
    def _json(self, code, obj):
        b = json.dumps(obj).encode()
        self.send_response(code); self.send_header("content-type", "application/json"); self.send_header("content-length", str(len(b))); self.end_headers(); self.wfile.write(b)
    def do_GET(self):
        log("GET", self.path.split("?")[0]); self._json(404, {"type": "error", "error": {"type": "not_found_error", "message": "stand-in"}})
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("content-length") or 0))
        try: req = json.loads(body)
        except Exception: req = {}
        with lock:
            count[0] += 1; n = count[0]
        model, stream = req.get("model", "?"), bool(req.get("stream"))
        path = self.path.split("?")[0]
        if not path.startswith("/v1/messages") or "count_tokens" in path:
            log("POST", path, "#%d" % n); return self._json(200, {"input_tokens": 10})
        # Only the conversation's own calls are slow: the small ones Claude Code makes beside them
        # (titles, checks: no tools) answer at once.
        slow = stream and bool(req.get("tools"))
        log("POST", path, "#%d" % n, model, "stream" if stream else "whole", "slow" if slow else "fast")
        msg = {"id": "msg_standin_%d" % n, "type": "message", "role": "assistant", "model": model, "content": [], "stop_reason": None, "stop_sequence": None, "usage": {"input_tokens": 10, "output_tokens": 1}}
        words = ["answer%d-word%d" % (n, i) for i in range(1, (WORDS if slow else 3) + 1)]
        if not stream:
            msg["content"] = [{"type": "text", "text": " ".join(words)}]; msg["stop_reason"] = "end_turn"; return self._json(200, msg)
        self.send_response(200); self.send_header("content-type", "text/event-stream"); self.send_header("transfer-encoding", "chunked"); self.end_headers()
        def ev(e, d):
            b = ("event: %s\ndata: %s\n\n" % (e, json.dumps(d))).encode()
            self.wfile.write(b"%x\r\n" % len(b) + b + b"\r\n"); self.wfile.flush()
        sent = 0
        try:
            ev("message_start", {"type": "message_start", "message": msg})
            ev("content_block_start", {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}})
            for w in words:
                ev("content_block_delta", {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": w + " "}}); sent += 1
                if slow: time.sleep(GAP)
            ev("content_block_stop", {"type": "content_block_stop", "index": 0})
            ev("message_delta", {"type": "message_delta", "delta": {"stop_reason": "end_turn", "stop_sequence": None}, "usage": {"output_tokens": len(words)}})
            ev("message_stop", {"type": "message_stop"})
            self.wfile.write(b"0\r\n\r\n"); self.wfile.flush()
            log("  #%d sent whole (%d words)" % (n, sent))
        except (BrokenPipeError, ConnectionResetError) as e:
            log("  #%d CUT by the caller after %d of %d words (%s)" % (n, sent, len(words), type(e).__name__))
            self.close_connection = True
ThreadingHTTPServer(("127.0.0.1", PORT), H).serve_forever()
