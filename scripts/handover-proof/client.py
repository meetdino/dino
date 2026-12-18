# Talks to an isolated dinod over its socket ($DINO_HOME/dinod.sock), for the hand-over proof.
#   client.py ask '<json request>'            one request, its answer printed
#   client.py watch <id> <log> [seconds]      attach as a pane would and log what arrives, with times
#   client.py type <id> '<text>' [seconds]    attach, type text (\r for Return, \x03 for ^C), print what comes back
#   client.py screen <id>                     the replay a new attach gets, as text
#   client.py raw <id> <file>                 that replay's bytes, into a file
#   client.py probe <seconds> <log>           ask dinod which build it is every 50 ms; log when, how long, the answer
import json, os, re, socket, struct, sys, time
SOCK = os.path.join(os.environ["DINO_HOME"], "dinod.sock")
def conn():
    s = socket.socket(socket.AF_UNIX); s.connect(SOCK); return s
def send(s, kind, payload): s.sendall(bytes([kind]) + struct.pack(">I", len(payload)) + payload)
def recv(s):
    head = b""
    while len(head) < 5:
        b = s.recv(5 - len(head))
        if not b: return None
        head += b
    n = struct.unpack(">I", head[1:])[0]; body = b""
    while len(body) < n:
        b = s.recv(n - len(body))
        if not b: return None
        body += b
    return head[0], body
def ask(req):
    s = conn(); send(s, 0, json.dumps(req).encode()); r = recv(s); s.close()
    return json.loads(r[1]) if r else None
def attach(id):
    s = conn(); send(s, 0, json.dumps({"type": "attach", "id": id, "cols": 100, "rows": 30}).encode()); return s
def plain(b):
    t = b.decode("utf-8", "replace")
    t = re.sub(r"\x1b\][^\x07\x1b]*(\x07|\x1b\\)", "", t); t = re.sub(r"\x1b\[[0-9;?=>]*[A-Za-z~]", "", t); t = re.sub(r"\x1b[=>()][0-9A-Za-z]?", "", t)
    return t.replace("\r\n", "\n").replace("\r", "\n")
cmd = sys.argv[1]
if cmd == "ask":
    print(json.dumps(ask(json.loads(sys.argv[2])))[:int(os.environ.get("MAX", "4000"))])
elif cmd == "watch":
    s = attach(sys.argv[2]); log = open(sys.argv[3], "a"); until = time.time() + float(sys.argv[4]) if len(sys.argv) > 4 else None
    while until is None or time.time() < until:
        r = recv(s)
        if r is None:
            print("%.3f connection closed by dinod" % time.time(), file=log, flush=True); break
        kind, body = r
        print("%.3f kind=%d bytes=%d %s" % (time.time(), kind, len(body), json.dumps(plain(body)[-200:]) if kind == 1 else body[:200].decode("utf-8", "replace")), file=log, flush=True)
elif cmd == "type":
    s = attach(sys.argv[2]); s.settimeout(0.5); recv(s); recv(s)
    send(s, 1, sys.argv[3].encode().decode("unicode_escape").encode()); until = time.time() + (float(sys.argv[4]) if len(sys.argv) > 4 else 2); out = b""
    while time.time() < until:
        try: r = recv(s)
        except socket.timeout: continue
        if r is None: break
        if r[0] == 1: out += r[1]
    print(plain(out))
elif cmd == "screen":
    s = attach(sys.argv[2]); s.settimeout(3); out = b""
    for _ in range(2):
        r = recv(s)
        if r and r[0] == 1: out += r[1]; break
    print(plain(out))
elif cmd == "raw":
    s = attach(sys.argv[2]); s.settimeout(3)
    for _ in range(2):
        r = recv(s)
        if r and r[0] == 1:
            open(sys.argv[3], "wb").write(r[1]); break
elif cmd == "probe":
    until = time.time() + float(sys.argv[2]); log = open(sys.argv[3], "a")
    while time.time() < until:
        t = time.time()
        try:
            r = ask({"type": "version"}); what = r.get("build") if r else "no answer (connection closed)"
        except OSError as e:
            what = "refused: %s" % e
        print("%.3f %.3f %s" % (t, time.time() - t, what), file=log, flush=True)
        time.sleep(0.05)
