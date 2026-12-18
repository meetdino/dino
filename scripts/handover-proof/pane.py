# Runs `dino attach <id>` in a terminal of its own, as a pane of the app does, for <seconds>, and
# logs what it draws with times: pane.py <dino> <id> <log> <seconds>
import os, pty, select, sys, time, re, json
dino, sid, log, secs = sys.argv[1], sys.argv[2], open(sys.argv[3], "a"), float(sys.argv[4])
pid, fd = pty.fork()
if pid == 0:
    os.execv(dino, [dino, "attach", sid])
until = time.time() + secs
while time.time() < until:
    r, _, _ = select.select([fd], [], [], 0.2)
    if not r: continue
    try: b = os.read(fd, 65536)
    except OSError: b = b""
    if not b:
        print("%.3f the attach command ended" % time.time(), file=log, flush=True); break
    t = re.sub(r"\x1b\][^\x07\x1b]*(\x07|\x1b\\)", "", b.decode("utf-8", "replace")); t = re.sub(r"\x1b\[[0-9;?=>]*[A-Za-z~]", "", t)
    print("%.3f bytes=%d %s" % (time.time(), len(b), json.dumps(t[-120:])), file=log, flush=True)
alive = os.waitpid(pid, os.WNOHANG)[0] == 0
print("%.3f at the end the attach command is %s" % (time.time(), "still running" if alive else "gone"), file=log, flush=True)
if alive: os.kill(pid, 15)
