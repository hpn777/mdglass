#!/usr/bin/env python3
"""End-to-end checks of `mdglass --gui` in a real GTK4/libadwaita window, without
a monitor: the window runs on a private Broadway display and is driven by the
MDGLASS_GUI_SCRIPT test hook (actions, find, Escape, screenshots via GTK's own
renderer). Fails on any GTK warning/critical, crash, or wrong find count.
Also decodes the screenshots (tests/pngread.py, stdlib-only) and asserts the
numeric grid/diagram/quote/prose invariants of docs/rendering-quality-plan.md.
usage: gui_smoke.py path/to/mdglass   (skips with exit 0 if gtk4-broadwayd is absent)"""
import os, shutil, socket, subprocess, sys, tempfile, threading, time
from collections import Counter

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import pngread

MDGLASS = os.path.abspath(sys.argv[1])
if not shutil.which("gtk4-broadwayd"):
    print("skip gui checks: gtk4-broadwayd not installed")
    sys.exit(0)

work = tempfile.mkdtemp(prefix="mdglass-gui-")
runtime = os.path.join(work, "runtime")
os.makedirs(runtime, mode=0o700, exist_ok=True)
with socket.socket() as sock:
    sock.bind(("127.0.0.1", 0))
    port = sock.getsockname()[1]
DISPLAY = f":{port}"
broadway_env = dict(os.environ, XDG_RUNTIME_DIR=runtime)
broadway = subprocess.Popen(
    ["gtk4-broadwayd", "--address=127.0.0.1", f"--port={port}", DISPLAY],
    env=broadway_env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
)
deadline = time.monotonic() + 5.0
while time.monotonic() < deadline:
    if broadway.poll() is not None:
        raise RuntimeError(f"gtk4-broadwayd exited early with {broadway.returncode}")
    sock_path = os.path.join(runtime, f"broadway{port + 1}.socket")
    if os.path.exists(sock_path):
        break
    try:
        with socket.create_connection(("127.0.0.1", port), timeout=0.1):
            break
    except OSError:
        time.sleep(0.05)
failures = 0

def run(args, script, stdin=None, timeout=40, scheme=None, env_extra=None):
    env = dict(os.environ, GDK_BACKEND="broadway", BROADWAY_DISPLAY=DISPLAY,
               XDG_RUNTIME_DIR=runtime,
               MDGLASS_GUI_SCRIPT=script,
               # portals and host gvfsd of the host session are not needed and may be slow
               ADW_DISABLE_PORTAL="1", GDK_DEBUG="no-portals", GIO_USE_VFS="local")
    if scheme:  # pin light/dark so pixel checks do not depend on the host theme
        env["ADW_DEBUG_COLOR_SCHEME"] = scheme
    if env_extra:
        env.update(env_extra)
    p = subprocess.run([MDGLASS, "--gui", *args], env=env, input=stdin, capture_output=True,
                       timeout=timeout, cwd=work)
    return p.returncode, p.stderr.decode(errors="replace")

def check(name, ok, detail=""):
    global failures
    print(("ok   " if ok else "FAIL ") + name + ("" if ok else f"\n     {detail}"))
    failures += 0 if ok else 1

def gtk_noise(err):
    return [l for l in err.splitlines() if "-WARNING" in l or "-CRITICAL" in l or "-ERROR" in l]

def shot_ok(path):
    return os.path.exists(path) and os.path.getsize(path) > 2000

# ------------------------------------------- screenshot pixel measurements ---
# A pixel is "lit" when it differs from the text view's own background (corner
# pixel, which also decides the light/dark label reported) by more than 60 in
# summed |dR|+|dG|+|dB|. That background is global per shot: code-block
# paragraph backgrounds (alpha 0.18 grey) differ by only ~35 and stay "dark",
# while faint table frames (~215) and box-drawing (~650) are clearly "lit" in
# either Adwaita theme.

def lit_xs(img, y, x0, x1):
    """x positions of pixels lit against the shot's view background"""
    row = img.row(y)
    r0, g0, b0 = img.rgb(6, img.h - 8)
    return [x for x in range(x0, x1)
            if abs(row[x][0] - r0) + abs(row[x][1] - g0) + abs(row[x][2] - b0) > 60]

def longest_run(xs):
    """(length, end x) of the longest consecutive run, starting at xs[0] if any"""
    best_len, best_end, cur = 1, xs[0], 1
    for a, b in zip(xs, xs[1:]):
        cur = cur + 1 if b == a + 1 else 1
        if cur > best_len:
            best_len, best_end = cur, b
    return best_len, best_end

def border_rows(img, min_run, y0=56):
    """rows holding a horizontal lit run longer than min_run, grouped into
    consecutive-y segments: [(first_y, last_y, run_start, run_end), ...]"""
    rows, out = [], []
    for y in range(y0, img.h):
        xs = lit_xs(img, y, 4, img.w - 4)
        n, end = (longest_run(xs) if xs else (0, 0))
        if n > min_run:
            rows.append((y, xs[0], end))
    for y, start, end in rows:
        if out and y == out[-1][1] + 1:
            out[-1][1] = y
            out[-1][2] = min(out[-1][2], start)
            out[-1][3] = max(out[-1][3], end)
        else:
            out.append([y, y, start, end])
    return out

def theme(img):
    return "dark" if img.gray(6, img.h - 8) < 128 else "light"

def cjk_check(path):
    """Table border rows frame the body; every text scanline between the header
    separator and the bottom border must end within ±1 px of the separator's
    right edge (before Phase 3 a CJK cell drifted ~20 px by font fallback)."""
    img = pngread.open(path)
    segs = border_rows(img, 380)
    if len(segs) != 3:
        return False, f"expected 3 table border row segments, found {len(segs)}: {segs}"
    (t0, t1, tl, tr), (s0, s1, _, sr), (b0, b1, _, br) = segs
    sep_right = max(max(lit_xs(img, y, tl - 6, max(sr, tr) + 12)) for y in (s0, s1))
    offs, rows = [], 0
    for y in range(s1 + 1, b0):
        xs = lit_xs(img, y, tl - 6, sep_right + 12)
        if xs:
            rows += 1
            offs.append(max(xs) - sep_right)
    if not offs:
        return False, "no text scanlines between header separator and bottom border"
    return all(abs(o) <= 1 for o in offs), (
        f"theme={theme(img)} separator right edge x={sep_right} (y{s0}-{s1}), {rows} lit text scanlines "
        f"y{s1 + 1}..{b0 - 1}, right-edge offsets min {min(offs)} max {max(offs)} px (need all within ±1)")

def boxes_check(wide_path, narrow_path):
    """The 150-col box's top border must run unbroken to the viewport edge
    (pre-wrap never wraps art; before Phase 2 GTK wrapped it at ~x=991 and it
    continued on extra lines). The 60-col box must keep its left border column
    lit on every scanline between top+4 and bottom-4."""
    img = pngread.open(wide_path)
    segs = border_rows(img, 380)
    if not segs:
        return False, "wide box: no border row (run > 380 px) found at all"
    t0, t1, _, _ = segs[0]
    # the longest lit run on the border row, not the run from the segment's
    # leftmost x: the text caret (offset 0, x=28) sits left of the corner
    n, end = longest_run(lit_xs(img, t1, 4, img.w))
    tl = end - n + 1
    wide_ok = end >= img.w - 3
    img2 = pngread.open(narrow_path)
    segs2 = border_rows(img2, 380)
    if len(segs2) != 2:
        return False, f"narrow box: expected 2 border row segments, found {len(segs2)}: {segs2}"
    (n0, n1, nl, nr), (b0, _, _, _) = segs2
    gaps = [y for y in range(n0 + 4, b0 - 3) if not lit_xs(img2, y, max(4, nl - 2), nl + 8)]
    return wide_ok and not gaps, (
        f"wide box: top border unbroken x={tl}..{end} (must reach >= {img.w - 3}, window {img.w} wide) => "
        f"{'no wrap' if wide_ok else 'WRAPPED'}; narrow box: left border x={nl}, rows {n0 + 4}..{b0 - 4}, "
        f"{len(gaps)} gap rows {gaps[:6]}")

def quote_check(path):
    """The blue quote bar must cover every line from the quote's first to its
    last row with no gap > 4 px. Chosen formulation (simpler and reliable vs.
    per-band edge tests): every inner block type carries the bar and the bar
    glyphs of adjacent lines nearly touch, so a bar missing on any inner block
    type (code lines, blank '> ' lines, table rows: the pre-Phase-1 defects)
    leaves a gap of a line's glyph height (>= 14 px), far above the tolerance.
    The bar column is derived from the shot, which also excludes the blinking
    text caret at x=28..29 (lit on far fewer rows than the bar)."""
    img = pngread.open(path)
    counts = Counter()
    for y in range(56, img.h):
        for x in lit_xs(img, y, 26, 45):
            counts[x] += 1
    if not counts:
        return False, "no quote bar pixels found in x 26..44"
    peak = max(counts.values())
    bar_xs = sorted(x for x, c in counts.items() if c >= max(20, peak // 4))
    bx0, bx1 = bar_xs[0], bar_xs[-1]
    bar_rows = {y for y in range(56, img.h) if lit_xs(img, y, bx0, bx1 + 1)}
    q0, q1 = min(bar_rows), max(bar_rows)
    span, gap, maxgap = q1 - q0 + 1, 0, 0
    for y in range(q0, q1 + 1):
        gap = gap + 1 if y not in bar_rows else 0
        maxgap = max(maxgap, gap)
    bands, cur = 0, False
    for y in range(q0, q1 + 1):
        lit = bool(lit_xs(img, y, 44, img.w - 40))
        bands, cur = bands + (1 if lit and not cur else 0), lit
    ok = maxgap <= 4 and span >= 60 and bands >= 5
    return ok, (
        f"bar x {bx0}..{bx1} lit on {len(bar_rows)}/{span} rows y{q0}..{q1}, max gap {maxgap} px (need <= 4), "
        f"{bands} text bands beside the bar (need >= 5)")

def prose_check(path):
    """Pre-wrapped prose stops at the column budget: view_cols leaves the 2x28
    px margins plus 16 px, and wrap_px one more column, so no text pixel can
    pass about w - 53 (x=971 at 1024 px). The old GTK wrap reached 979..991,
    and the pre-fix nested lists / zoom / bold headings 1007..1022, so the
    zone from w - 50 to the v-scrollbar (x >= w - 16) must stay empty."""
    img = pngread.open(path)
    z0, z1 = img.w - 50, img.w - 16
    hits, right = [], 0
    for y in range(56, img.h):
        xs = lit_xs(img, y, 4, img.w - 16)
        if xs:
            right = max(right, max(xs))
            zz = [x for x in xs if z0 <= x < z1]
            if zz:
                hits.append((y, zz[0]))
    ok = not hits and right < z0
    return ok, (
        f"rightmost text pixel x={right} (limit {z0 - 1}), lit pixels in overflow zone x {z0}..{z1 - 1}: "
        f"{len(hits)} rows {hits[:5]}")

def text_lines(img, x0=26, x1=None):
    """visual text lines as consecutive lit row bands: [(y0, y1, xs), ...] where
    xs is the sorted union of lit x over the band"""
    x1 = x1 or img.w - 16
    out, cur = [], None
    for y in range(56, img.h):
        xs = lit_xs(img, y, x0, x1)
        if xs:
            if cur is None:
                cur = [y, y, set(xs)]
            else:
                cur[1] = y
                cur[2].update(xs)
        elif cur is not None:
            out.append((cur[0], cur[1], sorted(cur[2])))
            cur = None
    # drop the text caret: a run at most 2 px wide with >= 6 px of space on
    # both sides (glyph strokes that thin always have a neighbour closer)
    clean = []
    for y0, y1, xs in out:
        runs, start = [], xs[0]
        for a, b in zip(xs, xs[1:] + [None]):
            if b is None or b != a + 1:
                runs.append((start, a))
                start = b
        keep = [r for i, r in enumerate(runs)
                if r[1] - r[0] > 1
                or (i > 0 and r[0] - runs[i - 1][1] < 6)
                or (i + 1 < len(runs) and runs[i + 1][0] - r[1] < 6)]
        xs = [x for r0, r1 in keep for x in range(r0, r1 + 1)]
        if xs:
            clean.append((y0, y1, xs))
    return clean

def is_bullet(img, y0, y1, x):
    """orange role-bullet glyph around (x, y0..y1): red well above blue"""
    return any(img.rgb(xx, y)[0] - img.rgb(xx, y)[2] > 50  # thin ◦ peaks near 78
               for y in range(y0, y1 + 1) for xx in range(x, x + 6))

def list_check(path):
    """Wrapped list items: every continuation line must start at its item's
    text column (first glyph after the bullet), within 2 px. Each pre-wrapped
    line is its own paragraph, so before the fix continuations started under
    the bullet (the tag's hanging indent never applied)."""
    img = pngread.open(path)
    items, bad = [], []
    for y0, y1, xs in text_lines(img):
        left = xs[0]
        if is_bullet(img, y0, y1, left):
            gap_after = [b for a, b in zip(xs, xs[1:]) if b - a > 4 and a < left + 20]
            items.append([left, gap_after[0] if gap_after else left, 0])
        elif items:
            items[-1][2] += 1
            if abs(left - items[-1][1]) > 2:
                bad.append((y0, left, items[-1][1]))
    ok = len(items) >= 3 and all(n >= 2 for _, _, n in items) and not bad
    return ok, (f"{len(items)} items (bullet x, text x, continuation lines): "
                f"{[tuple(i) for i in items]}; misaligned continuations (y, x, want x): {bad[:4]}")

def shade_bands(img, x0=60, x1=900):
    """row bands tinted like a code block: most sampled pixels differ from the
    background by a little (paragraph shading), not like text"""
    r0, g0, b0 = img.rgb(6, img.h - 8)
    rows = []
    for y in range(56, img.h - 10):
        n = sum(1 for x in range(x0, x1, 4)
                if 8 < sum(abs(c - c0) for c, c0 in zip(img.rgb(x, y), (r0, g0, b0))) < 90)
        if n > (x1 - x0) // 8:
            rows.append(y)
    bands = []
    for y in rows:
        if bands and y == bands[-1][1] + 1:
            bands[-1][1] = y
        else:
            bands.append([y, y])
    return [tuple(b) for b in bands]

def quote_blocks_check(path):
    """Inside a quote the code block keeps its shaded background (paragraph
    styling comes from a line's first char, which is now the bar) and the
    rule is drawn (before: an empty shaded line, which GTK never painted)."""
    img = pngread.open(path)
    tall = [b for b in shade_bands(img) if b[1] - b[0] >= 24]
    rules = [s for s in border_rows(img, 380)]
    return bool(tall) and bool(rules), (
        f"theme={theme(img)} code shading bands >= 25 px tall: {tall}; rule lines (run > 380 px): "
        f"{[(r[0], r[2], r[3]) for r in rules]}")

def hit_check(path):
    """After a find and a zoom (full re-render) the match is still highlighted
    and on screen: the yellow find-hit background is visible."""
    img = pngread.open(path)
    n = sum(1 for y in range(56, img.h - 60) for x in range(28, img.w - 20, 2)
            if (lambda r, g, b: r - b > 60 and g - b > 30 and r > 110)(*img.rgb(x, y)))
    return n >= 40, f"theme={theme(img)} find-hit highlight pixels on screen: {n} (need >= 40)"

try:
    doc = os.path.join(work, "doc.md")
    other = os.path.join(work, "other.md")
    open(doc, "w").write("""# Title

Some *text* with `code`, a [link](https://example.com) and an item.

> quoted item that is long enough to wrap around inside the window at the default size,
> so the continuation has to line up after the bar.

- item one
  - nested item
1. [x] done

| a | b |
|---|--:|
| 1 | 22 |

```rust
fn main() {}
```
""")
    open(other, "w").write("# Other file\n\nsecond document\n")

    p = lambda n: os.path.join(work, n)
    rc, err = run([doc, other], ";".join([
        f"shot:{p('start.png')}", "action:find", "find:item", "next", "next",
        f"shot:{p('find.png')}", "esc", "action:zoom-in", "action:zoom-in",
        f"shot:{p('zoom.png')}", "action:zoom-reset", "action:next-file",
        f"shot:{p('other.png')}", "action:prev-file", "action:reload", "quit"]))
    check("scripted session exits cleanly", rc == 0, f"exit {rc}\n{err[-600:]}")
    check("no GTK warnings or criticals", not gtk_noise(err), "\n     ".join(gtk_noise(err)[:5]))
    check("find counts matches", 'hits label = "1 of 4"' in err, err[-400:])
    for n in ["start", "find", "zoom", "other"]:
        check(f"screenshot {n}.png rendered", shot_ok(p(n + ".png")))

    rc, err = run([], f"shot:{p('empty.png')};action:open;quit", stdin=b"")
    check("no file: empty state + open dialog", rc == 0 and shot_ok(p("empty.png")) and not gtk_noise(
        "\n".join(l for l in err.splitlines() if "Failed to measure available space" not in l)), err[-400:])

    rc, err = run([], f"shot:{p('stdin.png')};quit", stdin=b"# piped\n\ntext\n")
    check("document from stdin", rc == 0 and shot_ok(p("stdin.png")), err[-400:])

    # ---- rendering-quality fixtures (docs/rendering-quality-plan.md) --------
    box = lambda w: ("```\n" + "╭" + "─" * (w - 2) + "╮\n│" + " " * (w - 2) + "│\n"
                     "│" + " " * (w - 2) + "│\n╰" + "─" * (w - 2) + "╯\n```\n")
    open(p("q_cjk.md"), "w").write("""# Grid

| column a | column b | column c | column d |
|---|---|---|---|
| alpha | beta | 表格与图表 | delta |
| echo | foxtrot | golf | hotel |
| india | juliett | kilo | lima |
""")
    open(p("q_wide.md"), "w").write(box(150))
    open(p("q_narrow.md"), "w").write(box(60))
    open(p("q_quote.md"), "w").write("""> Quoted paragraph that is long enough to wrap into a second visual line at
> the default window size, to check the bar on continuations.
> 
> ```
> one
> two
> three
> ```
> 
> ---
> 
> | x | y |
> |---|---|
> | 1 | 22 |
""")
    open(p("q_prose.md"), "w").write("word " * 300 + """

| a | b |
|---|---|
| 1 | 2 |
""")
    qnames = ["q_cjk", "q_wide", "q_narrow", "q_quote", "q_prose"]
    for scheme in ("prefer-dark", "prefer-light"):
        steps = []
        for i, n in enumerate(qnames):
            if i:
                steps.append("action:next-file")
            steps.append(f"shot:{p(n + '-' + scheme + '.png')}")
        steps.append("quit")
        rc, err = run([p(n + ".md") for n in qnames], ";".join(steps), scheme=scheme)
        check(f"quality session ({scheme}) exits cleanly", rc == 0, f"exit {rc}\n{err[-600:]}")
        check(f"quality session ({scheme}) has no GTK warnings", not gtk_noise(err), "\n     ".join(gtk_noise(err)[:5]))

    # layouts that wrap: lists, bold headings, zoom, quotes, find + re-render
    words = "word " * 90
    open(p("r_list.md"), "w").write(f"- top level item {words}\n  - nested item {words}\n"
                                    f"    - deeper item {words}\n")
    open(p("r_head.md"), "w").write("# " + "Heading words go here " * 14 + "\n\n" + "**boldword** " * 90 + "\n")
    open(p("r_zoom.md"), "w").write(("Lorem ipsum dolor sit amet consectetur adipiscing elit " * 8 + "\n\n") * 4)
    open(p("r_quote.md"), "w").write("> para\n>\n> ```\n> code one\n> code two\n> ```\n>\n> ---\n>\n> after\n")
    open(p("r_find.md"), "w").write("".join(f"Paragraph {i:03d} marker{i:03d} " + "filler text that wraps " * 12
                                            + "\n\n" for i in range(1, 301)))
    rnames = ["r_list", "r_head", "r_zoom", "r_quote", "r_find"]
    steps = [f"shot:{p('r_list.png')}", "action:next-file", f"shot:{p('r_head.png')}",
             "action:next-file", "action:zoom-in", f"shot:{p('r_zoom.png')}", "action:zoom-reset",
             "action:next-file", f"shot:{p('r_quote.png')}", "action:next-file",
             "action:find", "find:marker200", "action:zoom-in", f"shot:{p('r_find.png')}", "quit"]
    rc, err = run([p(n + ".md") for n in rnames], ";".join(steps), scheme="prefer-dark")
    check("wrap session exits cleanly", rc == 0, f"exit {rc}\n{err[-600:]}")
    check("wrap session has no GTK warnings", not gtk_noise(err), "\n     ".join(gtk_noise(err)[:5]))

    def quality(name, fn, *paths):
        try:
            ok, detail = fn(*paths)
        except Exception as e:  # undecodable shot must read as a normal failure
            ok, detail = False, f"{type(e).__name__}: {e}"
        check(name, ok, detail)
        if ok:  # these checks exist for their numbers: print them when green too
            print("     " + detail)

    for scheme in ("prefer-dark", "prefer-light"):
        q = lambda n: p(f"{n}-{scheme}.png")
        quality(f"[{scheme}] CJK table rows end at the header separator edge", cjk_check, q("q_cjk"))
        quality(f"[{scheme}] wide box unwrapped, narrow box border unbroken", boxes_check, q("q_wide"), q("q_narrow"))
        quality(f"[{scheme}] quote bar covers every inner block line", quote_check, q("q_quote"))
        quality(f"[{scheme}] prose never enters the overflow zone", prose_check, q("q_prose"))
    quality("wrapped list lines start at their item's text column", list_check, p("r_list.png"))
    quality("nested list lines stay out of the overflow zone", prose_check, p("r_list.png"))
    quality("bold heading and bold prose stay out of the overflow zone", prose_check, p("r_head.png"))
    quality("prose re-wrapped right after a zoom stays inside", prose_check, p("r_zoom.png"))
    quality("code shading and rule inside a quote", quote_blocks_check, p("r_quote.png"))
    quality("find match still highlighted on screen after a zoom", hit_check, p("r_find.png"))

    # diagrams: box art and mermaid rendered as vector pictures inside the
    # text view (child anchors), then re-emitted: the anchor lifetime bug
    # (gtktextchild assertion on the second render) died on exactly this
    open(p("dgr.md"), "w").write(
        "# Diagrams\n\n"
        "```\n+--------+      +--------+\n| Client |----->| Server |\n"
        "+--------+      +--------+\n```\n\n"
        "```text\n╭───────╮   ╭───────╮\n│ Cache │<==│  DB   │\n╰───────╯   ╰───────╯\n```\n\n"
        "```mermaid\nflowchart LR\n  A[Read config] --> B{valid?}\n"
        "  B -->|yes| C[(Database)]\n  B -->|no| E[Exit 1]\n```\n\n"
        "```rust\nfn main() {\n    let x = a --> b; // typed blocks stay text\n}\n```\n\n"
        "```\n+================+     +----------+\n|   Long name    |---->| Pipeline |\n"
        "+================+     +----------+\n```\n")
    rc, err = run([p("dgr.md")], ";".join([f"shot:{p('dgr1.png')}", "action:reload",
                   f"shot:{p('dgr2.png')}", "action:zoom-in", f"shot:{p('dgr3.png')}", "quit"]),
                   scheme="prefer-dark", timeout=60)
    check("diagram session exits cleanly", rc == 0, f"exit {rc}\n{err[-600:]}")
    check("diagram session has no GTK warnings", not gtk_noise(err),
          "\n     ".join(gtk_noise(err)[:5]))

    def runs_of(img, pred, min_run=24):
        # pixels inside horizontal same-color runs >= min_run: filled
        # rectangles (a picture's canvas) qualify, text antialiasing does not
        n = 0
        for y in range(56, img.h, 2):
            run = 0
            for x in range(20, img.w - 16):
                if pred(img.rgb(x, y)[:3]):
                    run += 1
                else:
                    if run >= min_run:
                        n += run
                    run = 0
            if run >= min_run:
                n += run
        return n

    def longest_rule(img):
        best = 0
        for y in range(56, img.h):
            xs = lit_xs(img, y, 20, img.w - 16)
            if xs:
                best = max(best, longest_run(xs)[0])
        return best

    DARK_CANVAS = lambda c: all(abs(v - 0x33) <= 8 for v in c)   # Theme::dark() field
    LIGHT_CANVAS = lambda c: all(v > 235 for v in c)             # light field

    # ink only the mermaid light palette paints: line_color #64748B (edges)
    # and primary_border_color #94A3B8 (node borders). Neither appears in the
    # Adwaita light UI nor in the aasvg box-art palette (#5e5c64/#222222), so
    # these pixels can only come from a light mermaid picture.
    MERMAID_INK = lambda c: (abs(c[0] - 0x64) <= 6 and abs(c[1] - 0x74) <= 6 and abs(c[2] - 0x8B) <= 6) or \
                            (abs(c[0] - 0x94) <= 6 and abs(c[1] - 0xA3) <= 6 and abs(c[2] - 0xB8) <= 6)

    def mermaid_ink(path, xlo=20):
        img = pngread.open(path)
        return sum(1 for y in range(56, img.h, 2) for x in range(xlo, img.w - 16, 2)
                   if MERMAID_INK(img.rgb(x, y)[:3]))

    def dgr_check(path, dark=True):
        img = pngread.open(path)
        # the mermaid canvas follows the style: #333333 on a dark page,
        # #FFFFFF on a light one. The OTHER color on screen means a stale
        # palette; a text-only build shows neither
        want = runs_of(img, DARK_CANVAS if dark else LIGHT_CANVAS)
        stale = runs_of(img, LIGHT_CANVAS if dark else DARK_CANVAS)
        best = longest_rule(img)
        ok = best >= 400 and want >= 8000 and stale < 2000
        return ok, f"longest vector rule {best}px, themed canvas {want}px, stale-palette canvas {stale}px"

    quality("code blocks became vector pictures (solid rules, mermaid canvas)", dgr_check, p("dgr1.png"))
    quality("pictures survive a full re-render of the document", dgr_check, p("dgr2.png"))
    quality("pictures stay vector after zooming", dgr_check, p("dgr3.png"))

    # the palette must follow a LIVE style switch, not ride along from before.
    # The gset: script step flips org.gnome.desktop.interface color-scheme in
    # a GSETTINGS keyfile inside this suite's own workdir (never the user's
    # settings), which is exactly how Adwaita learns its style on a real
    # desktop. One process forces dark, shoots, forces light, shoots: the
    # dark picture must carry the #333333 field and the light one must gain
    # mermaid's light-palette ink (a fresh mermaid render, not just box art).
    cfg = os.path.join(work, "cfg")
    os.makedirs(cfg, exist_ok=True)
    flip_env = {"GSETTINGS_BACKEND": "keyfile", "XDG_CONFIG_HOME": cfg}
    rc, err = run([p("dgr.md")], ";".join([
        "gset:prefer-dark", f"shot:{p('dgr_flip_dark.png')}",
        "gset:prefer-light", f"shot:{p('dgr_flip_light.png')}", "quit"]),
        env_extra=flip_env, timeout=60)
    check("live-switch diagram session exits cleanly", rc == 0, f"exit {rc}\n{err[-400:]}")
    check("live-switch diagram session has no GTK warnings", not gtk_noise(err),
          "\n     ".join(gtk_noise(err)[:5]))

    def dgr_dark_path(path):
        img = pngread.open(path)
        want = runs_of(img, DARK_CANVAS)
        stale = runs_of(img, LIGHT_CANVAS)
        best = longest_rule(img)
        ok = best >= 400 and want >= 8000 and stale < 2000
        return ok, f"longest rule {best}px, dark canvas {want}px, stale light {stale}px"

    def dgr_light_path(path):
        img = pngread.open(path)
        dark_field = runs_of(img, DARK_CANVAS)
        best = longest_rule(img)
        ink = mermaid_ink(path)
        # measured: light mermaid flowchart at zoom 1 = 71 ink px, text-only
        # and dark-mode pages = 0, so >= 30 separates them with margin
        ok = dark_field < 1000 and best >= 120 and ink >= 30
        return ok, (f"dark canvas {dark_field}px (must be ~none), rule {best}px, "
                    f"mermaid light ink {ink}px (proves a light mermaid re-render)")

    quality("forced dark paints the dark mermaid palette", dgr_dark_path, p("dgr_flip_dark.png"))
    quality("forcing light live repaints mermaid light, no dark field left", dgr_light_path, p("dgr_flip_light.png"))

    # the same, in a process that starts light and flips to dark: the light
    # picture carries mermaid ink and no dark field; after the flip the dark
    # field is back.
    rc, err = run([p("dgr.md")], ";".join([
        "gset:prefer-light", f"shot:{p('dgr_light.png')}",
        "gset:prefer-dark", f"shot:{p('dgr_after_dark.png')}", "quit"]),
        env_extra=flip_env, timeout=60)
    check("light-start diagram session exits cleanly", rc == 0, f"exit {rc}\n{err[-400:]}")

    quality("light style gets a light mermaid palette, still vector", dgr_light_path, p("dgr_light.png"))
    quality("forcing dark live repaints the dark field", dgr_dark_path, p("dgr_after_dark.png"))

    # the near-misses must stay text: HTML, progress bars and grid tables
    # would lose their searchable, copyable content to a picture
    open(p("notart.md"), "w").write(
        "# Stays text\n\n```\n<ul>\n  <li>one</li>\n  <!-- more -->\n</ul>\n```\n\n"
        "```\n[=====>     ] 50%\n[==========>] 100%\n```\n\n"
        "```\n+----+-------+\n| id | name  |\n+----+-------+\n| 1  | alice |\n"
        "| 2  | bob   |\n+----+-------+\n```\n\n```mermaid\nthis is not mermaid at all\n```\n")
    rc, err = run([p("notart.md")], f"shot:{p('notart.png')};quit", scheme="prefer-dark")
    check("near-miss blocks session exits cleanly", rc == 0, f"exit {rc}\n{err[-400:]}")

    def text_check(path):
        img = pngread.open(path)
        best = longest_rule(img)
        # a vectorized block in either palette would show the >=400px rule
        # and >=8000px canvas dgr_check demands; the gate must have refused
        # all of them, in the theme it renders (dark field here, no stale
        # white card either)
        fields = runs_of(img, DARK_CANVAS) + runs_of(img, LIGHT_CANVAS)
        ok = best < 400 and fields < 2000
        return ok, f"longest run {best}px, canvas-field pixels {fields} (both must stay below the picture gates)"

    quality("html/bars/grid-tables stay searchable text, not pictures", text_check, p("notart.png"))

    live = p("live.md")
    open(live, "w").write("# one\n")
    def edit():
        time.sleep(2.5)
        if os.path.isdir(work):
            open(live, "w").write("# two\n\nchanged\n")
    editor = threading.Thread(target=edit)
    editor.start()
    noop = ";".join(["action:zoom-reset"] * 7)
    rc, err = run([live], f"{noop};quit")
    editor.join(timeout=5)
    check("live reload survives an edit on disk", rc == 0 and not gtk_noise(err), err[-400:])

    # Verify case-insensitive search (SEARCH_FLAGS must include CASE_INSENSITIVE = 4).
    ci_doc = p("ci.md")
    open(ci_doc, "w").write("Alpha beta alpha ALPHA\n")
    rc, err = run([ci_doc], "action:find;find:ALPHA;quit")
    check("find is case-insensitive", rc == 0 and '"1 of 3"' in err and not gtk_noise(err), err[-400:])
finally:
    broadway.terminate()
    try:
        broadway.wait(timeout=5)
    except subprocess.TimeoutExpired:
        broadway.kill()
        broadway.wait()
    shutil.rmtree(work, ignore_errors=True)

print("\nall gui checks passed" if not failures else f"\n{failures} gui check(s) failed")
sys.exit(1 if failures else 0)
