#!/usr/bin/env python3
"""End-to-end checks of the mdglass binary in a real pseudo-terminal.

Usage: tests/pty_smoke.py PATH_TO_MDGLASS     (run by `make check`)
"""
import atexit, fcntl, os, pty, re, select, shutil, struct, subprocess, sys, tempfile, termios, time

MDGLASS = sys.argv[1]
failures = []


def check(name, ok, detail=""):
    print(("ok   " if ok else "FAIL ") + name + ("" if ok else f"  ({detail})"))
    if not ok:
        failures.append(name)


def run_pty(args, keys, cols=60, rows=12, timeout=5.0):
    """Run mdglass in a pty, type `keys` one chunk at a time; return (output, exited)."""
    pid, fd = pty.fork()
    if pid == 0:
        os.environ["TERM"] = "xterm-256color"
        os.environ.pop("NO_COLOR", None)
        os.execv(MDGLASS, [MDGLASS] + args)
    try:
        fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
        out = b""

        def pump(seconds):
            nonlocal out
            end = time.time() + seconds
            while time.time() < end:
                r, _, _ = select.select([fd], [], [], 0.02)
                if r:
                    try:
                        out += os.read(fd, 65536)
                    except OSError:
                        return

        pump(0.3)
        for k in keys:
            os.write(fd, k)
            pump(0.15)
        deadline = time.time() + timeout
        exited = False
        while time.time() < deadline:
            if os.waitpid(pid, os.WNOHANG)[0] == pid:
                exited = True
                break
            pump(0.05)
        if not exited:
            os.kill(pid, 9)
            os.waitpid(pid, 0)
        return out, exited
    finally:
        os.close(fd)


def visible(b):
    return re.sub(rb"\x1b\[[0-9;?]*[A-Za-z]|\x1b\][^\x1b\x07]*(\x1b\\|\x07)", b"", b).decode(errors="replace")


tmp = tempfile.mkdtemp()
atexit.register(shutil.rmtree, tmp, True)


def doc(name, text):
    path = os.path.join(tmp, name)
    with open(path, "w") as f:
        f.write(text)
    return path


long_code = doc("code.md", "```rust\nlet s = \"" + "x" * 150 + "\";\n```\n")
words = doc("words.md", "alpha bravo charlie delta echo foxtrot golf hotel india juliet kilo lima\n")
targets = doc("targets.md", "\n\n".join(f"para {i}" + (" TARGET" if i in (20, 40) else "") for i in range(60)))

out, exited = run_pty([long_code], [b"q"])
check("q exits", exited)
check("enters and leaves the alternate screen", b"\x1b[?1049h" in out and out.rstrip().endswith(b"\x1b[?1049l"))
check("cursor shown again on exit", b"\x1b[?25h" in out)
check("no blink in wrapped colored code", b"\x1b[5m" not in out)

out, exited = run_pty([words], [b"q"], cols=30)
rows = [r.strip() for r in visible(out).split("\r\n")]
check("wraps at word boundaries", "foxtrot golf hotel india" in rows and "juliet kilo lima" in rows, rows[:4])

out, exited = run_pty([targets], [b"/target", b"\r", b"n", b"q"])
check("search: Enter submits and q still quits", exited)
check("search: second match reached with n", "para 40 TARGET" in visible(out))

out, exited = run_pty([targets], [b"\x1b"])
check("bare Esc quits", exited)

wide_table = "| a | b |\n|---|---|\n| " + "word " * 30 + " | " + "x" * 90 + " |\n"
piped = subprocess.run([MDGLASS, doc("h.md", "# hi\n\n[x](https://x.io)\n\n" + wide_table)], capture_output=True).stdout
check("piped output has no escape codes", b"\x1b" not in piped, piped[:60])
forced = subprocess.run([MDGLASS, "-n", "--color", os.path.join(tmp, "h.md")], capture_output=True).stdout
check("--color forces colors when piped", b"\x1b[" in forced)

latin1 = os.path.join(tmp, "latin1.md")
open(latin1, "wb").write(b"caf\xe9\n")
r = subprocess.run([MDGLASS, latin1], capture_output=True)
check("non-UTF-8 input is shown, not rejected", r.returncode == 0 and "caf\ufffd" in r.stdout.decode(), r.stderr)

# mermaid box art: default on in a pager, D falls back to source, flag off,
# and piped output stays grep-able markdown source
def frames_of(out):
    return [visible(f) for f in out.split(b"\x1b[H")]

mmd = doc("m.md", "```mermaid\ngraph LR\n  A[alpha] --> B[omega]\n```\n")
out, _ = run_pty([mmd], [b"q"])
vis = visible(out)
# the first frame honestly shows source (warm runs on idle ticks), so the
# replaces-source claim belongs to the last painted frame, split on raw
# bytes because visible() would strip the frame marker itself
frames = [visible(f) for f in out.split(b"\x1b[H")]
check("pager shows mermaid art by default", "►" in vis and "alpha" in vis, vis[:200])
final = frames[-1]
check("art replaces the source", "graph LR" not in final, final[:200])
out, _ = run_pty([mmd], [b"D", b"q"])
check("D toggles back to source", "graph" in visible(out) and "-->" in visible(out))
out, _ = run_pty(["--no-diagrams", mmd], [b"q"])
check("--no-diagrams starts on source", "graph" in visible(out) and "►" not in visible(out))
piped = subprocess.run([MDGLASS, os.path.join(tmp, "m.md")], capture_output=True).stdout
check("piped mermaid stays escape-free grep-able source", b"graph LR" in piped and b"\x1b" not in piped, piped[:60])
# a capped 40-node/60-edge diagram costs seconds of layout the pager must
# keep off its own thread: keys and quit stay instant while the worker grinds
big = ["graph TD"] + [f"  n{i}[node {i} padded label] --> n{(i + 1) % 40}" for i in range(40)]
big += [f"  n{i} -->|edge label {i}| n{(i + 13) % 40}" for i in range(20)]
bigdoc = doc("big.md", "```mermaid\n" + "\n".join(big) + "\n```\n")
_, exited = run_pty([bigdoc], [b"j", b"q"], timeout=1.2)
check("capped diagram never blocks keys or quit", exited)

out, _ = run_pty([mmd], [b"/alpha", b"\r", b"q"])
check("search highlights the node label inside the art", b"\x1b[7ma" in out)
# P3 kinds go through the same warm queue: a state diagram must draw its
# dots and a sequence its arrow, end to end in the real pager
st_mmd = doc("st.md", "```mermaid\nstateDiagram-v2\n  [*] --> Idle\n  Idle --> Running: start\n  Running --> Idle: stop\n```\n")
out, _ = run_pty([st_mmd], [b"q"])
check("state diagram draws box art", "●" in frames_of(out)[-1] and "Idle" in frames_of(out)[-1], frames_of(out)[-1][:200])
sq_mmd = doc("sq.md", "```mermaid\nsequenceDiagram\n  participant A as Web\n  participant B as API\n  A->>B: ping\n  B-->>A: pong\n```\n")
out, _ = run_pty([sq_mmd], [b"q"])
check("sequence diagram draws lifelines", "►" in frames_of(out)[-1] and "ping" in frames_of(out)[-1], frames_of(out)[-1][:200])
broken = doc("bad.md", "```mermaid\nnot a diagram\n```\n")
out, _ = run_pty([broken], [b"q"])
check("broken mermaid stays code in the pager", "not a diagram" in visible(out))

print(f"\n{len(failures)} failed" if failures else "\nall pty checks passed")
sys.exit(1 if failures else 0)
