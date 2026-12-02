//! Terminal box-art rendering of Mermaid sequence diagrams.

use std::collections::{HashMap, HashSet};

use mermaid_rs_renderer::layout::{DiagramData, Layout};
use mermaid_rs_renderer::NodeShape;

use crate::ansi::visible_width;

use super::{
    check_survival, corners, emit, gate, printable, put_label_box, Fail, Grid, Rect, EDGE, FRAME,
    SX, SY, TEXT,
};

/// rounding px to grid rows is ours to resolve: claim the wanted row band,
/// sliding up or down by at most two rows, and only where every row in the
/// band is still unclaimed. Two events sharing one row would read as one
/// event; sliding is honest, silent merging is not.
/// A line's row: unclaimed, free of boxes, and positioned so it stays in
/// the same order as every already-claimed line - a slide that crossed
/// another event would retell the story out of turn (review #3, B1).
/// Slide order prefers DOWN (sequence flows top-down); an equal px means
/// the crate fused two events at one height, which no honest ASCII
/// reading can un-fuse, so no row is offered at all.
fn claim_row(
    want: i32,
    px: f32,
    used: &mut HashSet<i32>,
    rows: usize,
    boxes: &[Rect],
    lines_px: &[(f32, i32)],
) -> Option<i32> {
    for off in [0, 1, 2, -1, -2] {
        let r = want + off;
        if r < 0 || r >= rows as i32 {
            continue;
        }
        if used.contains(&r) || boxes.iter().any(|b| (b.y0..=b.y1).contains(&r)) {
            continue;
        }
        let ordered = lines_px
            .iter()
            .all(|&(p, rr)| (px < p && r <= rr) || (px > p && r >= rr));
        if ordered {
            used.insert(r);
            return Some(r);
        }
    }
    None
}

/// can a box occupy this whole rectangle? only empty or FRAME-level cells
/// (lifelines, frame walls) may be covered - an edge or a label underneath
/// would be erased, and an erased message is a lie. Boxes slide by up to
/// two rows to find such a band; that is rounding's cost, not the reader's
fn band_clear(g: &Grid, r: Rect) -> bool {
    (r.y0..=r.y1).all(|y| {
        (r.x0..=r.x1).all(|x| match g.get(x, y) {
            Some(c) => c.owner <= FRAME,
            None => false,
        })
    })
}

/// the crate's sequence parser answers with the first arrow token from a
/// fixed list that appears anywhere on a line, swaps the ends of `<-`
/// arrows, and silently drops statements and messages it cannot tokenise:
/// an open arrow (`->`) gains a filled head, `A->xB` mangles its target,
/// `A<->B` invents a participant named ">B". To refuse rather than draw
/// that, reread the source with the parser's own scan and keep only
/// filled, one-way messages; anything else either draws nothing here or
/// refuses whole (review #3, B4)
/// what the source says a sequence diagram holds: the messages (in
/// order), activation events (who, after how many messages, and whether
/// the arrow itself lies inside the span), the declared names, and how
/// many frames and else-branches were written. The layout is audited
/// against all of it (review #3b, 3/6/7): the crate drops frames without
/// messages, hangs activation bars on the wrong arrow, and deactivates
/// the receiver of a `-` arrow where mermaid deactivates the sender
struct SeqSrc<'a> {
    msgs: Vec<(&'a str, &'a str)>,
    /// declared participant ids, in the order the source declared them
    decls: Vec<&'a str>,
    /// participants in first-mention order over messages AND notes:
    /// mermaid gives a lane to a named note actor where it is written
    /// (review #3d, fuzz5), so the lane order follows this chain
    appear: Vec<&'a str>,
    events: Vec<SeqEvt<'a>>,
    frames: Vec<FrameSrc>,
    sections: usize,
    notes: usize,
    /// per note, every frame written around it (closing-order index) and
    /// the section of that frame it sits in (0 = above the first `else`)
    note_in: Vec<Vec<(usize, usize)>>,
}

/// one written alt/opt/loop: the message indexes (source order) and
/// notes it holds and its else-divider count; the raster must find a
/// layout frame holding exactly that, or the crate has moved the frame
/// over messages the source placed outside it (review #3c, 1)
struct FrameSrc {
    lo: usize,
    hi: usize,
    divs: usize,
    notes: usize,
}

/// the last VISIBLE statement a source line followed: activation bars
/// start and stop at that statement's drawn row, because mermaid anchors
/// them at the current position — after any note, frame top, divider or
/// floor the source wrote in between — never at the previous message
/// alone (review #3c, 4)
#[derive(Clone, Copy)]
enum Last {
    None,
    Msg(usize),
    Note(usize),
    /// a frame's top wall, by index in CLOSING order
    Top(usize),
    /// its k-th divider
    Div(usize, usize),
    /// its floor
    Floor(usize),
}

#[derive(Clone, Copy)]
enum SeqEvt<'a> {
    Start {
        p: &'a str,
        last: Last,
        incl: Option<usize>,
    },
    End {
        p: &'a str,
        last: Last,
        incl: Option<usize>,
    },
}

fn seq_source_messages(src: &str) -> Result<SeqSrc<'_>, Fail> {
    // the parser's exact token list, in its exact order
    const TOKENS: [&str; 16] = [
        "-->>+", "->>+", "-->+", "->+", "-->>-", "->>-", "-->-", "->-", "<--+", "<-+", "<--", "<-",
        "-->>", "->>", "-->", "->",
    ];
    // statements that leave nothing for the art to misstate: lanes,
    // frames and notes they create are checked by the gates in the
    // raster. Statements that draw nothing at all (title, link, rect,
    // autonumber) are deliberately not on this list: dropping written
    // words silently is the one thing the terminal pager may not do
    const STATEMENTS: [&str; 11] = [
        "sequencediagram",
        "participant",
        "actor",
        "end",
        "alt",
        "else",
        "opt",
        "loop",
        "note",
        "activate",
        "deactivate",
    ];
    let mut out = SeqSrc {
        msgs: Vec::new(),
        events: Vec::new(),
        decls: Vec::new(),
        appear: Vec::new(),
        frames: Vec::new(),
        sections: 0,
        notes: 0,
        note_in: Vec::new(),
    };
    // open frames as (open index, message mark, note mark, divs so far),
    // LIFO; Top/Div events carry the OPEN index and are rewritten to the
    // closing-order frame identity once the scan knows it
    let mut stack: Vec<(usize, usize, usize, usize)> = Vec::new();
    // the keyword that opened each stacked frame: only `alt` takes `else`
    let mut kinds: Vec<String> = Vec::new();
    let mut open2close: Vec<Option<usize>> = Vec::new();
    let mut last = Last::None;
    for raw in src.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with("%%") {
            continue;
        }
        // mermaid splits statements on `;` and reads `%%` as a comment
        // only at the line start; the crate does neither, so `A->>B: hi;
        // B->>A: yo` would draw one event where the source wrote two and
        // `hi %% x` would lose its tail (review #3c, 2/8)
        if line.contains(';') {
            return Err(gate(
                "a semicolon splits statements the parser merges",
                false,
            ));
        }
        if line.contains("%%") {
            return Err(gate(
                "a mid-line comment truncates the label upstream",
                false,
            ));
        }
        let head = line
            .split(|c: char| c == ':' || c.is_whitespace())
            .next()
            .unwrap_or(line)
            .to_ascii_lowercase();
        if STATEMENTS.contains(&head.as_str()) {
            match head.as_str() {
                "alt" | "opt" | "loop" => {
                    let oi = open2close.len();
                    open2close.push(None);
                    stack.push((oi, out.msgs.len(), out.notes, 0));
                    kinds.push(head.clone());
                    last = Last::Top(oi);
                }
                "else" => {
                    let Some(top) = stack.last_mut() else {
                        return Err(gate("an else outside any frame", false));
                    };
                    // `loop`/`opt` take no `else` in mermaid (a parse
                    // error); the crate splits the frame (review #3l, 1)
                    if kinds.last().map(String::as_str) != Some("alt") {
                        return Err(gate("an else in a frame that has no branches", false));
                    }
                    last = Last::Div(top.0, top.3);
                    top.3 += 1;
                    out.sections += 1;
                }
                "end" => {
                    // the crate auto-closes frames and swallows stray
                    // ends; mermaid rejects both, and a drawn closure the
                    // source never wrote is an invented fact
                    let Some((oi, lo, note_mark, divs)) = stack.pop() else {
                        return Err(gate("an end that closes no frame", false));
                    };
                    kinds.pop();
                    let close = out.frames.len();
                    open2close[oi] = Some(close);
                    last = Last::Floor(close);
                    out.frames.push(FrameSrc {
                        lo,
                        hi: out.msgs.len(),
                        divs,
                        notes: out.notes - note_mark,
                    });
                }
                "note" => {
                    last = Last::Note(out.notes);
                    out.notes += 1;
                    // open indexes for now, settled to closing order below
                    out.note_in.push(stack.iter().map(|t| (t.0, t.3)).collect());
                    // `Note over A,B:` / `Note left of A:` name lanes at
                    // this line in mermaid; collect plain ids only
                    let rest = line[head.len()..].split(':').next().unwrap_or("");
                    for tok in rest.split(',').flat_map(|t| t.split_whitespace()) {
                        if tok.starts_with('"') {
                            // mermaid gives a QUOTED name its own lane:
                            // `Note over "C"` next to a real C is TWO
                            // lanes there, one here — the crate merges
                            // them, so the honest answer is to refuse
                            // (review #3e, 3)
                            return Err(gate(
                                "a quoted note actor the layout merges into another lane",
                                false,
                            ));
                        }
                        let id = tok.trim_matches('"');
                        if !id.is_empty()
                            && !matches!(
                                id.to_ascii_lowercase().as_str(),
                                "over" | "left" | "right" | "of"
                            )
                            && id
                                .chars()
                                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
                        {
                            out.appear.push(id);
                        }
                    }
                }
                "participant" | "actor" => {
                    // the id is the FIRST word (`participant B as Bob`
                    // declares B); the lane order gate needs declarations
                    let id = line[head.len()..].split_whitespace().next().unwrap_or("");
                    if !id.is_empty() {
                        out.decls.push(id);
                    }
                }
                "sequencediagram" => {}
                "activate" | "deactivate" => {
                    // ids only: mermaid resolves activations by participant
                    // id and errors on a bare display name (review #3c, 3);
                    // whether the id owns a lane is settled at draw time
                    let who = line[head.len()..]
                        .trim()
                        .split(':')
                        .next()
                        .unwrap_or("")
                        .trim();
                    if who.is_empty() {
                        return Err(gate("an activation naming no participant", false));
                    }
                    out.events.push(if head == "activate" {
                        SeqEvt::Start {
                            p: who,
                            last,
                            incl: None,
                        }
                    } else {
                        SeqEvt::End {
                            p: who,
                            last,
                            incl: None,
                        }
                    });
                }
                _ => {}
            }
            continue;
        }
        // mirror the parser's scan: first token (in its order) with a
        // non-empty left and right wins, exactly as there
        let mut found: Option<(&str, usize)> = None;
        for t in TOKENS {
            if let Some(pos) = line.find(t) {
                if !line[..pos].trim().is_empty() && !line[pos + t.len()..].trim().is_empty() {
                    found = Some((t, pos));
                    break;
                }
            }
        }
        let Some((token, pos)) = found else {
            return Err(gate(
                "a statement this raster cannot draw refuses first",
                false,
            ));
        };
        if token.starts_with('<') {
            return Err(gate("an arrowhead at the source end is not drawn", false));
        }
        // only a filled head pointing away from the sender: the parser
        // marks every token it accepts as directed, open arrows included,
        // so `->` and `-->` would arrive here wearing a head the source
        // never wrote
        if !token.trim_end_matches(['+', '-']).ends_with(">>") {
            return Err(gate("an open or crossed arrowhead is not drawn", false));
        }
        let left = line[..pos].trim();
        let right = line[pos + token.len()..]
            .trim()
            .split(':')
            .next()
            .unwrap_or("")
            .trim();
        let plain_id = |p: &str| {
            !p.is_empty()
                && p.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        };
        if !plain_id(left) || !plain_id(right) {
            return Err(gate("a participant the message parse cannot name", false));
        }
        let i = out.msgs.len();
        out.msgs.push((left, right));
        out.appear.push(left);
        out.appear.push(right);
        last = Last::Msg(i);
        // `->>+` wakes the receiver from this arrow on; `->>-` retires
        // the SENDER after it (mermaid semantics; the crate applies `-`
        // to the receiver, which is not what the source said)
        if token.ends_with('+') {
            out.events.push(SeqEvt::Start {
                p: right,
                last,
                incl: Some(i),
            });
        } else if token.ends_with('-') {
            out.events.push(SeqEvt::End {
                p: left,
                last,
                incl: Some(i),
            });
        }
    }
    if !stack.is_empty() {
        return Err(gate("a frame that never closes", false));
    }
    // settle Top/Div onto the closing-order frame identity
    for ev in &mut out.events {
        let l = match ev {
            SeqEvt::Start { last, .. } | SeqEvt::End { last, .. } => last,
        };
        *l = match *l {
            Last::Top(oi) => Last::Top(open2close[oi].unwrap_or(usize::MAX)),
            Last::Div(oi, k) => Last::Div(open2close[oi].unwrap_or(usize::MAX), k),
            other => other,
        };
    }
    for chain in &mut out.note_in {
        for (f, _) in chain.iter_mut() {
            *f = open2close[*f].unwrap_or(usize::MAX);
        }
    }
    Ok(out)
}

/// sequence diagrams speak in lanes and rows, not routed boxes: lifeline x
/// maps to a column, message y to a row. Source order IS the topology, so
/// messages are never merged or reordered. A claim ledger keeps them apart:
/// full-width lines (walls, dividers, arrows) own entire rows, boxes and
/// notes own rectangles, and frame wall and divider cells are sacred, so no
/// label or box may break a section open like a door the source never
/// drew. Rounding crowds events into single rows at cell scale; slides are
/// bounded, and after drawing one final gate re-reads every line against
/// the px height it stands for and refuses unless the rows kept the events
/// in the order the source told them (review #3, B1)
pub(super) fn sequence_raster(
    src: &str,
    layout: &Layout,
    cols: usize,
    rows: usize,
    plain: bool,
) -> Result<Vec<String>, Fail> {
    let DiagramData::Sequence(seq) = &layout.diagram else {
        return Err(gate("sequence without sequence data", false));
    };
    let cx = |x: f32| (x / SX).round() as i32;
    let cy = |y: f32| (y / SY).round() as i32;
    // admission: unsupported syntax refuses whole, never partially
    if !seq.numbers.is_empty() || !seq.boxes.is_empty() {
        return Err(gate("autonumber or participant boxes are not drawn", false));
    }
    for f in &seq.frames {
        if !matches!(
            f.kind,
            mermaid_rs_renderer::ir::SequenceFrameKind::Alt
                | mermaid_rs_renderer::ir::SequenceFrameKind::Opt
                | mermaid_rs_renderer::ir::SequenceFrameKind::Loop
        ) {
            return Err(gate("only alt/opt/loop frames are drawn", false));
        }
    }
    for n in &seq.notes {
        if !matches!(
            n.position,
            mermaid_rs_renderer::ir::SequenceNotePosition::Over
        ) {
            return Err(gate("leftOf/rightOf notes are not drawn", false));
        }
    }
    if layout
        .nodes
        .values()
        .any(|n| !matches!(n.shape, NodeShape::ActorBox))
    {
        return Err(gate("stick-figure actors are not drawn", false));
    }
    if seq.lifelines.len() < 2 {
        return Err(gate("sequence needs at least two lanes", false));
    }
    // the drawn messages must be exactly the written ones: same count,
    // same order, same participants (review #3, B4)
    let aud = seq_source_messages(src)?;
    if aud.msgs.len() != layout.edges.len()
        || aud
            .msgs
            .iter()
            .zip(layout.edges.iter())
            .any(|((f, t), e)| *f != e.from || *t != e.to)
    {
        return Err(gate("drawn messages differ from the written ones", false));
    }
    // a frame without a single message is deleted by the renderer
    // (layout/sequence.rs start_idx >= end_idx) together with its label
    // and sections: notes inside it would then draw outside any block
    if aud.frames.len() != seq.frames.len()
        || seq.frames.iter().map(|f| f.dividers.len()).sum::<usize>() != aud.sections
        || aud.notes != seq.notes.len()
    {
        return Err(gate(
            "a frame the renderer drops would orphan its words",
            false,
        ));
    }
    // frame membership (review #3c, 1): the crate counts a note written
    // just before a frame as part of it and lifts the top wall over the
    // messages that came before, so messages the source placed OUTSIDE
    // the loop would draw inside it. Each frame's px band must hold
    // exactly the messages, notes and dividers the source wrote within
    // its lines; pairing the frames also anchors activation bars
    if cols < 4 || rows < 4 {
        return Err(gate("sequence canvas too small", true));
    }
    if layout.edges.iter().any(|e| e.points.len() < 2) {
        return Err(gate("sequence edge missing endpoints", false));
    }
    let head_y: Vec<f32> = layout.edges.iter().map(|e| e.points[0].1).collect();
    let note_mid: Vec<f32> = seq.notes.iter().map(|n| n.y + n.height / 2.0).collect();
    type FKey = (usize, usize, usize, usize);
    let mut cand: HashMap<FKey, Vec<usize>> = HashMap::new();
    for (fi, f) in seq.frames.iter().enumerate() {
        let inside: Vec<usize> = (0..head_y.len())
            .filter(|i| head_y[*i] > f.y && head_y[*i] < f.y + f.height)
            .collect();
        let notes = note_mid
            .iter()
            .filter(|y| **y > f.y && **y < f.y + f.height)
            .count();
        let (lo, hi) = match (inside.first(), inside.last()) {
            (Some(a), Some(b)) => (*a, b + 1),
            _ => (0, 0),
        };
        if inside.len() != hi - lo {
            return Err(gate("a frame holds a gapped set of messages", true));
        }
        cand.entry((lo, hi, notes, f.dividers.len()))
            .or_default()
            .push(fi);
    }
    // identical keys happen for nested frames holding the same rows:
    // the taller band is always the outer frame, which also closes later
    for v in cand.values_mut() {
        v.sort_by(|a, b| seq.frames[*b].height.total_cmp(&seq.frames[*a].height));
    }
    let src_fi: Vec<usize> = {
        let mut order: Vec<usize> = (0..aud.frames.len()).collect();
        order.sort_by_key(|si| {
            let f = &aud.frames[*si];
            (f.lo, f.hi, f.notes, f.divs, usize::MAX - si)
        });
        let mut back = vec![usize::MAX; aud.frames.len()];
        for si in order {
            let f = &aud.frames[si];
            let key = (f.lo, f.hi, f.notes, f.divs);
            let Some(fi) = cand.get_mut(&key).and_then(|v| v.pop()) else {
                return Err(gate(
                    "a frame would hold messages the source wrote outside it",
                    true,
                ));
            };
            back[si] = fi;
        }
        back
    };
    let mut g = Grid::new(cols, rows);
    let mut placed: Vec<(i32, i32, &str)> = Vec::new();
    let (tl, tr, bl, br, hb, vb) = corners(plain);

    let cross = if plain { '+' } else { '\u{253c}' };
    let t_r = if plain { '+' } else { '\u{251c}' };
    let t_l = if plain { '+' } else { '\u{2524}' };
    let head_r = if plain { '>' } else { '\u{25ba}' };
    let head_l = if plain { '<' } else { '\u{25c4}' };
    let bar = if plain { '!' } else { '\u{2551}' };
    let dash = |dotted: bool, plain: bool| -> char {
        if plain {
            '-'
        } else if dotted {
            '\u{254c}'
        } else {
            '\u{2500}'
        }
    };

    // lane column per participant: two lanes fused into one column are not
    // two participants any more; an activation bar lives right of its lane
    let mut lane: HashMap<&str, i32> = HashMap::new();
    for l in &seq.lifelines {
        let c = cx(l.x).clamp(1, cols as i32 - 2);
        if lane.values().any(|&o| o == c) {
            return Err(gate("two lanes fuse into one column", true));
        }
        lane.insert(l.id.as_str(), c);
    }

    // lane order must follow mermaid: declared participants, then first
    // appearance in the messages. An `activate` line names a participant
    // but creates no lane there — the crate registers one at its line
    // and slides that lane left of the speakers (review #3d, 2). Note
    // ghosts add lanes in both renderers, so only lanes that speak or
    // declare must line up in order
    let mut want: Vec<&str> = Vec::new();
    for d in aud.decls.iter().chain(aud.appear.iter()) {
        if !want.contains(d) {
            want.push(d);
        }
    }
    let lined_up: Vec<&str> = seq
        .lifelines
        .iter()
        .map(|l| l.id.as_str())
        .filter(|id| want.contains(id))
        .collect();
    if lined_up != want {
        return Err(gate("a line the renderer moved to another lane", true));
    }

    // the claim ledger: rows belong to full-width lines (walls, dividers,
    // arrows and labels); boxes and notes own rectangles and may share a
    // row with each other only where their columns do not touch; wall and
    // divider cells are sacred to the section structure (review #3, B3)
    let mut used: HashSet<i32> = HashSet::new();
    let mut boxes: Vec<Rect> = Vec::new();
    let mut sacred: HashSet<(i32, i32)> = HashSet::new();
    // every full-width line with the px it stands for, for the order gate
    let mut lines_px: Vec<(f32, i32)> = Vec::new();

    // lifelines first, under everything that speaks
    for l in &seq.lifelines {
        let c = lane[l.id.as_str()];
        let y_lo = (cy(l.y1) + 1).clamp(0, rows as i32);
        let y_hi = cy(l.y2).clamp(0, rows as i32);
        for y in y_lo..y_hi {
            g.put(c, y, vb, FRAME);
        }
    }

    // 1. frames: two blocks that overlap where neither strictly contains
    // the other have no honest reading at all: a message between their
    // walls would belong to two sections at once, and the crate produces
    // exactly that overlap for consecutive blocks on real fixtures
    // (review #3, B2). Nested frames must nest strictly, walls included
    let frects: Vec<Rect> = seq
        .frames
        .iter()
        .map(|f| Rect {
            x0: cx(f.x),
            y0: cy(f.y),
            x1: cx(f.x + f.width),
            y1: cy(f.y + f.height),
        })
        .collect();
    for i in 0..frects.len() {
        for j in i + 1..frects.len() {
            let (a, b) = (&frects[i], &frects[j]);
            if a.x0 <= b.x1 && b.x0 <= a.x1 && a.y0 <= b.y1 && b.y0 <= a.y1 {
                // frames spanning the same lanes nest at the SAME x —
                // mermaid draws an opt inside an alt across the full
                // width — so containment is relaxed on x but strict on
                // y: sharing a wall ROW stays the B2 merge artifact it
                // is, and a real cross-overlap stays refused
                let a_in_b = b.x0 <= a.x0 && a.x1 <= b.x1 && b.y0 < a.y0 && a.y1 < b.y1;
                let b_in_a = a.x0 <= b.x0 && b.x1 <= a.x1 && a.y0 < b.y0 && b.y1 < a.y1;
                if !(a_in_b || b_in_a) {
                    return Err(gate(
                        "two frames overlap where neither holds the other",
                        true,
                    ));
                }
            }
        }
    }

    // walls claim their rows, so arrows inside can never crowd a wall out;
    // every wall and divider cell is sacred from then on
    struct FrameRows {
        x0: i32,
        x1: i32,
        y0: i32,
        y1: i32,
        lines: Vec<i32>,
    }
    let mut frame_rows: Vec<(usize, FrameRows)> = Vec::new();
    // a nested frame's wall meeting an already-drawn wall must join it,
    // not punch a hole the source never drew: the outer wall keeps its
    // stroke and the joint reads as a T or a cross (review #3d, nested
    // art; frames arrive outer-first, so inner frames land on the join)
    let lane_cols: Vec<i32> = lane.values().copied().collect();
    let put_join = |g: &mut Grid, x: i32, y: i32, want: char| {
        let cur = g.get(x, y).map(|c| c.ch).unwrap_or(' ');
        // a `│`/`|` not standing on a lane column is an outer frame's wall
        let outer_wall = matches!(cur, '\u{2502}' | '\u{2551}' | '|') && !lane_cols.contains(&x);
        let ch = if outer_wall {
            match want {
                w if w == tl || w == bl => t_r,
                w if w == tr || w == br => t_l,
                w if w == hb => cross,
                _ => return, // side on side: the same stroke already stands
            }
        } else {
            want // empty air, or a lane the wall erases as it always has
        };
        g.put(x, y, ch, FRAME);
    };
    for (fi, f) in seq.frames.iter().enumerate() {
        let (x0, x1) = (cx(f.x), cx(f.x + f.width));
        if x1 - x0 < 3 {
            return Err(gate("a frame this narrow cannot hold its walls", true));
        }
        let want_h = cy(f.y + f.height) - cy(f.y);
        if want_h < 3 {
            return Err(gate("a frame this short cannot hold its sections", true));
        }
        let y0 = claim_row(cy(f.y), f.y, &mut used, rows, &boxes, &lines_px)
            .ok_or_else(|| gate("a frame wall fuses into a used row", true))?;
        lines_px.push((f.y, y0));
        let y1 = claim_row(
            cy(f.y + f.height),
            f.y + f.height,
            &mut used,
            rows,
            &boxes,
            &lines_px,
        )
        .ok_or_else(|| gate("a frame wall fuses into a used row", true))?;
        lines_px.push((f.y + f.height, y1));
        if y1 - y0 < 3 {
            return Err(gate("a frame this short cannot hold its sections", true));
        }
        for x in x0 + 1..x1 {
            put_join(&mut g, x, y0, hb);
            put_join(&mut g, x, y1, hb);
        }
        for y in y0 + 1..y1 {
            // side walls: a column an outer wall already holds is `│`
            // either way; only a cross on a drawn horizontal matters
            put_join(&mut g, x0, y, vb);
            put_join(&mut g, x1, y, vb);
        }
        put_join(&mut g, x0, y0, tl);
        put_join(&mut g, x1, y0, tr);
        put_join(&mut g, x0, y1, bl);
        put_join(&mut g, x1, y1, br);
        for x in x0..=x1 {
            sacred.insert((x, y0));
            sacred.insert((x, y1));
        }
        for y in y0..=y1 {
            sacred.insert((x0, y));
            sacred.insert((x1, y));
        }
        frame_rows.push((
            fi,
            FrameRows {
                x0,
                x1,
                y0,
                y1,
                lines: Vec::new(),
            },
        ));
    }
    // labels and dividers after the walls exist (labels ride walls; the
    // SVG label pentagon punches its own wall, TEXT over FRAME is the
    // same word, but never a corner and never another section's line)
    let mut last_label_end: HashMap<(usize, i32), i32> = HashMap::new();
    for (fi, fr) in &mut frame_rows {
        let f = &seq.frames[*fi];
        // dividers claim rows FIRST so labels can snap to where the line
        // actually ended up after any slide
        for d in &f.dividers {
            let dy = claim_row(cy(*d), *d, &mut used, rows, &boxes, &lines_px)
                .ok_or_else(|| gate("a frame divider fuses into a used row", true))?;
            lines_px.push((*d, dy));
            if dy <= fr.y0 || dy >= fr.y1 {
                return Err(gate("a frame divider escapes its frame", true));
            }
            for x in fr.x0 + 1..fr.x1 {
                g.put(x, dy, hb, FRAME);
            }
            g.put(fr.x0, dy, t_r, FRAME);
            g.put(fr.x1, dy, t_l, FRAME);
            for x in fr.x0..=fr.x1 {
                sacred.insert((x, dy));
            }
            fr.lines.push(dy);
        }
        let keyword = std::iter::once(&f.label).chain(f.section_labels.iter());
        for sl in keyword {
            if sl.text.lines.len() > 1 {
                return Err(gate("multi-line frame label is not drawn", false));
            }
            if let Some(line) = sl.text.lines.first().filter(|l| !l.trim().is_empty()) {
                if !printable(line) {
                    return Err(gate("frame label has control characters", false));
                }
                let w = visible_width(line) as i32;
                let x = cx(sl.x).max(fr.x0 + 1).min(cols as i32 - 2);
                // the text rides the top wall, the bottom wall or a divider;
                // SVG hangs it a few px off the line, so snap within one row
                let want = cy(sl.y);
                let wall = std::iter::once(fr.y0)
                    .chain(std::iter::once(fr.y1))
                    .chain(fr.lines.iter().copied())
                    .filter(|&r| (r - want).abs() <= 1)
                    .min_by_key(|&r| (r - want).abs());
                let Some(y) = wall else {
                    return Err(gate("frame label is not on a wall or divider", false));
                };
                // the keyword and its section label share one pentagon in
                // the SVG ("opt [debug]"): a later label on the same line
                // continues where the last one ended, never overwrites it
                let x = last_label_end
                    .get(&(*fi, y))
                    .map_or(x, |&end| x.max(end + 1));
                // the pentagon may punch its own wall, but running off the
                // wall end would erase the frame corner: a wider label
                // needs a wider frame, and clipping a section name is a
                // word dropped (review #3, B2)
                if x + w > fr.x1 {
                    return Err(gate("a frame label runs over its corner", true));
                }
                for xx in x..x + w {
                    let own_line = xx > fr.x0 && xx < fr.x1;
                    let clear = matches!(g.get(xx, y), Some(c) if c.owner <= FRAME)
                        && (!sacred.contains(&(xx, y)) || own_line);
                    if !clear {
                        return Err(gate("a frame label lands on drawn art", true));
                    }
                }
                g.text(x, y, line, TEXT);
                placed.push((x, y, line));
                last_label_end.insert((*fi, y), x + w);
            }
        }
    }

    // 2. actor boxes at head and foot (NODE level over frame walls): a
    // box needs cells of its own: no line row, no other box, nothing
    // drawn underneath, and no sacred wall cell inside it
    let mut head_bot = 0i32;
    let mut foot_top = rows as i32 - 1;
    let boxed = layout
        .nodes
        .values()
        .map(|n| (true, n))
        .chain(seq.footboxes.iter().map(|n| (false, n)));
    for (head, n) in boxed {
        let n_rows = (cy(n.y + n.height) - cy(n.y) + 1).max(2);
        let mut band = None;
        for off in [0, -1, 1, -2, 2] {
            let y0 = cy(n.y) + off;
            if y0 < 0 || y0 + n_rows > rows as i32 {
                continue;
            }
            let r = Rect {
                x0: cx(n.x),
                y0,
                x1: cx(n.x + n.width),
                y1: y0 + n_rows - 1,
            };
            let free = (r.y0..=r.y1).all(|y| !used.contains(&y))
                && !boxes
                    .iter()
                    .any(|b| b.x0 <= r.x1 && r.x0 <= b.x1 && b.y0 <= r.y1 && r.y0 <= b.y1)
                && !(r.y0..=r.y1).any(|y| (r.x0..=r.x1).any(|x| sacred.contains(&(x, y))))
                && band_clear(&g, r);
            if free {
                band = Some(r);
                break;
            }
        }
        let r = band.ok_or_else(|| gate("an actor box lands on drawn art", true))?;
        if r.x1 - r.x0 < 4 || r.y1 - r.y0 < 2 {
            return Err(gate("an actor box this thin cannot hold its name", true));
        }
        put_label_box(
            &mut g,
            r,
            &n.label.lines,
            (tl, tr, bl, br, hb, vb),
            &mut placed,
            false,
        )?;
        boxes.push(r);
        if head {
            head_bot = head_bot.max(r.y1);
        } else {
            foot_top = foot_top.min(r.y0);
        }
    }

    // 4. messages: one row each, in source order, never merged
    let mut msg_rows: Vec<i32> = Vec::new();
    for e in &layout.edges {
        let (Some(ca), Some(cb)) = (
            lane.get(e.from.as_str()).copied(),
            lane.get(e.to.as_str()).copied(),
        ) else {
            return Err(gate("message to an unknown participant", false));
        };
        if e.points.len() < 2 {
            return Err(gate("message without endpoints", false));
        }
        if e.arrow_start {
            return Err(gate("an arrowhead at the source end is not drawn", false));
        }
        let dotted = matches!(e.style, mermaid_rs_renderer::ir::EdgeStyle::Dotted)
            || e.override_style.dasharray.is_some();
        let has_label = e
            .label
            .as_ref()
            .and_then(|l| l.lines.first())
            .is_some_and(|l| !l.trim().is_empty());
        if let Some(lb) = &e.label {
            if lb.lines.iter().any(|l| !printable(l)) {
                return Err(gate("message label has control characters", false));
            }
            if lb.lines.len() > 1 {
                return Err(gate("multi-line message label is not drawn", false));
            }
        }
        // the arrow keeps (or slides to) one exact row; its label then
        // floats above it, SVG-style, choosing any clear row nearby
        let mr = claim_row(
            cy(e.points[0].1),
            e.points[0].1,
            &mut used,
            rows,
            &boxes,
            &lines_px,
        )
        .ok_or_else(|| gate("two messages fuse into one row", true))?;
        lines_px.push((e.points[0].1, mr));
        msg_rows.push(mr);
        if has_label {
            let line = e.label.as_ref().unwrap().lines.first().unwrap();
            let w = visible_width(line) as i32;
            let ax = e.label_anchor.map(|(x, _)| cx(x)).unwrap_or((ca + cb) / 2);
            let lx = (ax - w / 2).max(1).min((cols as i32 - 1 - w).max(1));
            // the SVG label field punches through lane lines - lanes may
            // sit under it, anything already spoken for may not; a label
            // may rise or sink one row (SVG hangs it loosely), the arrow
            // it names never moves, and no claimed line may lie between
            // the two: a label floating over a wall would file its
            // message into the section above or below (review #3, B1)
            let mut ly = None;
            // only above, never below (review #3b, 2): a label under its
            // arrow reads as the caption of the NEXT arrow, and an
            // unlabelled arrow makes that swap silent
            for r in [mr - 1, mr - 2] {
                if r <= 0 || r >= rows as i32 || used.contains(&r) {
                    continue;
                }
                if (mr.min(r) + 1..mr.max(r)).any(|q| used.contains(&q)) {
                    continue;
                }
                if (lx..lx + w).all(|x| match g.get(x, r) {
                    None => false,
                    Some(c) => c.owner <= FRAME && !sacred.contains(&(x, r)),
                }) {
                    ly = Some(r);
                    break;
                }
            }
            let ly = ly.ok_or_else(|| gate("a message label lands on drawn art", true))?;
            used.insert(ly);
            g.text(lx, ly, line, TEXT);
            placed.push((lx, ly, line));
        }
        if ca == cb {
            // self message: the 4-point stub loop right of the lane. The
            // route may cross a frame wall (a real crossing, the SVG
            // draws the same) but can never share a row with one: the
            // claim ledger made those rows unavailable above
            if e.points.len() < 4 {
                return Err(gate("self message route not understood", false));
            }
            let r1 = claim_row(
                cy(e.points[3].1),
                e.points[3].1,
                &mut used,
                rows,
                &boxes,
                &lines_px,
            )
            .ok_or_else(|| gate("self message return fuses into another row", true))?;
            if r1 <= mr {
                return Err(gate("self message return rides above its start", true));
            }
            lines_px.push((e.points[3].1, r1));
            let s = cx(e.points[1].0).max(ca + 2).min(cols as i32 - 2);
            if s <= ca + 1 {
                return Err(gate("no room beside the lane for a self loop", true));
            }
            // the stub's box must not contain a wall or divider: a loop
            // that starts under one section line and returns under the
            // next lived in two branches at once (review #3b, 4)
            for y in mr + 1..r1 {
                for x in ca + 1..=s {
                    if sacred.contains(&(x, y)) {
                        return Err(gate("a self loop straddles a section line", true));
                    }
                }
            }

            g.put(ca, mr, t_r, EDGE);
            for x in ca + 1..s {
                g.put(x, mr, dash(dotted, plain), EDGE);
                g.put(x, r1, dash(dotted, plain), EDGE);
            }
            g.put(s, mr, tr, EDGE);
            g.put(s, r1, br, EDGE);
            for y in mr + 1..r1 {
                g.put(s, y, vb, EDGE);
            }
            if e.arrow_end {
                g.put(ca, r1, head_l, TEXT);
            } else {
                g.put(ca, r1, t_l, EDGE);
            }
        } else {
            let dir = if cb > ca { 1 } else { -1 };
            g.put(ca, mr, if dir > 0 { t_r } else { t_l }, EDGE);
            let mut x = ca + dir;
            while x != cb {
                if lane.values().any(|&l| l == x) {
                    g.put(x, mr, cross, EDGE); // crossing a foreign lane: both lines survive
                } else {
                    g.put(x, mr, dash(dotted, plain), EDGE);
                }
                x += dir;
            }
            if e.arrow_end {
                g.put(cb, mr, if dir > 0 { head_r } else { head_l }, TEXT);
            } else {
                g.put(cb, mr, if dir > 0 { t_l } else { t_r }, EDGE);
            }
        }
    }

    let mut note_rects: Vec<Rect> = Vec::new();
    // 5. notes over: a boxed label across its participants, needing cells
    // as free as an actor box's (messages are drawn: band_clear would
    // refuse them, so a note slides or refuses, never overwrites)
    for nt in &seq.notes {
        let n_rows = (cy(nt.y + nt.height) - cy(nt.y) + 1).max(2);
        let mut band = None;
        for off in [0, -1, 1, -2, 2] {
            let y0 = cy(nt.y) + off;
            if y0 < 0 || y0 + n_rows > rows as i32 {
                continue;
            }
            let r = Rect {
                x0: cx(nt.x),
                y0,
                x1: cx(nt.x + nt.width),
                y1: y0 + n_rows - 1,
            };
            let free = (r.y0..=r.y1).all(|y| !used.contains(&y))
                && !boxes
                    .iter()
                    .any(|b| b.x0 <= r.x1 && r.x0 <= b.x1 && b.y0 <= r.y1 && r.y0 <= b.y1)
                && !(r.y0..=r.y1).any(|y| (r.x0..=r.x1).any(|x| sacred.contains(&(x, y))))
                && band_clear(&g, r);
            if free {
                band = Some(r);
                break;
            }
        }
        let r = band.ok_or_else(|| gate("a note lands on drawn art", true))?;
        if r.x1 - r.x0 < 4 || r.y1 - r.y0 < 2 {
            return Err(gate("a note this thin cannot hold its text", true));
        }
        put_label_box(
            &mut g,
            r,
            &nt.label.lines,
            (tl, tr, bl, br, hb, vb),
            &mut placed,
            false,
        )?;
        boxes.push(r);
        note_rects.push(r);
    }
    // each note must stand strictly inside every frame written around it,
    // in the very section it was written in, and clear of every other
    // frame: the crate drops a note that ends an `alt` branch below the
    // `else` divider, and leaves a frame narrower than a note's lane
    // (review #3k, 2)
    for (ni, r) in note_rects.iter().enumerate() {
        let chain = aud.note_in.get(ni).map(Vec::as_slice).unwrap_or(&[]);
        for (fi, fr) in &frame_rows {
            let want = chain
                .iter()
                .find(|(si, _)| src_fi.get(*si) == Some(fi))
                .map(|&(_, k)| k);
            let inside = fr.x0 < r.x0 && r.x1 < fr.x1 && fr.y0 < r.y0 && r.y1 < fr.y1;
            let apart = r.x1 < fr.x0 || fr.x1 < r.x0 || r.y1 < fr.y0 || fr.y1 < r.y0;
            match want {
                None if apart => {}
                Some(k) if inside => {
                    let top = if k == 0 {
                        Some(fr.y0)
                    } else {
                        fr.lines.get(k - 1).copied()
                    };
                    let bot = fr.lines.get(k).copied().unwrap_or(fr.y1);
                    if !top.is_some_and(|t| t < r.y0 && r.y1 < bot) {
                        return Err(gate("a note drawn in another branch", true));
                    }
                }
                _ => return Err(gate("a note drawn across a frame it is not in", true)),
            }
        }
    }

    // 5b. activation bars from the SOURCE and the ledger (review #3b
    // 6/7, #3c 3/4/5/6): the crate hangs every bar on the wrong arrow,
    // deactivates the receiver of a `-` arrow, and anchors bars to
    // messages alone, ignoring the notes and frame lines written in
    // between. Each event carries the last VISIBLE statement its line
    // followed; a start begins one row below that statement's drawn row,
    // an end closes on it; `+`/`-` suffixes ride their own arrow row; a
    // never-closed bar runs to the foot box; a bar no statement spans
    // takes one free row strictly BEFORE the next statement, or refuses;
    // and a column that would sit on a frame wall refuses rather than
    // vanish into it. Arrows, boxes and words out-rank the bar; a wall
    // row it crosses joins as a junction, both lines truly continuing
    let anchor = |last: Last| -> Option<i32> {
        match last {
            Last::None => None,
            Last::Msg(i) => Some(msg_rows[i]),
            Last::Note(n) => note_rects.get(n).map(|r| r.y1),
            other => {
                let (si, want) = match other {
                    Last::Top(si) => (si, 0usize),
                    Last::Div(si, k) => (si, k + 1),
                    Last::Floor(si) => (si, usize::MAX),
                    _ => return None,
                };
                if si == usize::MAX {
                    return None;
                }
                let fi = *src_fi.get(si)?;
                let f = &frame_rows.get(fi)?.1;
                match want {
                    0 => Some(f.y0),
                    usize::MAX => Some(f.y1),
                    k => f.lines.get(k - 1).copied(),
                }
            }
        }
    };
    let speaks = |p: &str| aud.msgs.iter().any(|(f, t)| *f == p || *t == p);
    let mut open: HashMap<&str, Vec<(i32, usize)>> = HashMap::new();
    let mut bars: Vec<(i32, i32, i32)> = Vec::new();
    for ev in &aud.events {
        let (p, is_start, last, incl) = match ev {
            SeqEvt::Start { p, last, incl } => (*p, true, *last, *incl),
            SeqEvt::End { p, last, incl } => (*p, false, *last, *incl),
        };
        let lane_c = *lane
            .get(p)
            .ok_or_else(|| gate("activation for an unknown participant", false))?;
        // a bar claims a participant lived through these rows: a name
        // that never speaks has no lane in mermaid (display names are
        // an upstream TypeError), so it has no bar here (review #3c, 3)
        if !speaks(p) {
            return Err(gate("an activation for a silent participant", false));
        }
        if is_start {
            let top = match incl {
                Some(i) => msg_rows[i],
                None => anchor(last).map(|r| r + 1).unwrap_or(head_bot + 1),
            };
            let stack = open.entry(p).or_default();
            let depth = stack.len();
            if depth > 2 {
                return Err(gate("activation stack too deep to keep apart", false));
            }
            stack.push((top, depth));
        } else {
            let bot = match incl {
                Some(i) => msg_rows[i],
                None => anchor(last).unwrap_or(head_bot),
            };
            let (top, depth) = open
                .get_mut(p)
                .and_then(|st| st.pop())
                .ok_or_else(|| gate("a deactivation with nothing active", false))?;
            bars.push((lane_c + 1 + depth as i32, top, bot));
        }
    }
    for (p, stack) in &open {
        let c = lane[*p];
        for (top, depth) in stack {
            // never deactivated: mermaid runs the bar down to the foot
            // box — and past any note written after the last message
            bars.push((c + 1 + *depth as i32, *top, foot_top - 1));
        }
    }
    // statement rows bound every gap: a momentary bar must fit strictly
    // before whatever the source wrote next, never after it (#3c, 5)
    let mut bounds: Vec<i32> = msg_rows.clone();
    bounds.extend(note_rects.iter().map(|r| r.y0));
    // walls, floors and dividers close a gap too: a bar opened before an
    // `else` belongs to the branch above it, never below the divider
    // (review #3d, 3)
    for (_, f) in &frame_rows {
        bounds.push(f.y0);
        bounds.push(f.y1);
        bounds.extend(f.lines.iter().copied());
    }
    bounds.push(foot_top);
    for (col, top, bot) in bars {
        if lane.values().any(|&l| l == col) || col >= cols as i32 - 1 {
            return Err(gate(
                "no column free beside the lane for an activation",
                true,
            ));
        }
        for (fi, f) in &frame_rows {
            let _ = fi;
            if (f.x0 == col || f.x1 == col) && f.y0 <= bot && top <= f.y1 {
                return Err(gate("an activation bar would sit on a frame wall", true));
            }
        }
        if top > bot {
            let a = top - 1;
            let bound = bounds
                .iter()
                .copied()
                .filter(|&r| r > a)
                .min()
                .unwrap_or(rows as i32);
            let mut placed = false;
            for y in top..bound {
                if !used.contains(&y)
                    && !sacred.contains(&(col, y))
                    && g.get(col, y).is_some_and(|c| c.owner <= FRAME)
                {
                    g.put(col, y, bar, FRAME);
                    placed = true;
                    break;
                }
            }
            if !placed {
                return Err(gate("no row free for a momentary activation", true));
            }
            continue;
        }
        let mut seen = 0;
        for y in top..=bot {
            if sacred.contains(&(col, y)) {
                let ch = g.get(col, y).map(|c| c.ch).unwrap_or(' ');
                // horizontal walls join with the bar; a vertical wall,
                // a corner or a title character already reads as it is
                if !matches!(
                    ch,
                    '\u{2502}'
                        | '\u{2551}'
                        | '|'
                        | '+'
                        | '!'
                        | ' '
                        | '\u{250c}'
                        | '\u{2510}'
                        | '\u{2514}'
                        | '\u{2518}'
                ) && !ch.is_alphanumeric()
                {
                    // the junction joins the wall honestly, but it is
                    // not a bar STROKE: only bar (`║`/`!`) cells count towards
                    // "a reader can see this activation" (review #3d)
                    g.put(col, y, cross, FRAME);
                } else if ch == bar {
                    seen += 1;
                }
            } else {
                g.put(col, y, bar, FRAME);
                if g.get(col, y).is_some_and(|c| c.ch == bar) {
                    seen += 1;
                }
            }
        }
        // a bar every note covered would draw an activation the reader
        // cannot see, while mermaid keeps a stub in view: refusing beats
        // a picture whose answer to "is B active?" is wrong (review #3d, 1)
        if seen == 0 {
            return Err(gate("an activation no reader could see", true));
        }
    }

    // 6. order honesty: every line stands at the height the source put
    // it. A slide that inverted two events, or split one px height into
    // two rows, draws a sequence nobody wrote (review #3, B1/B2). The
    // ledger spans MESSAGE lines: frame walls and dividers keep their
    // own monotone claim (claim_row refuses equal-px collisions there),
    // and activation bars only span already-claimed rows, so nothing
    // outside this list can slip past the gate
    lines_px.sort_by(|a, b| a.0.total_cmp(&b.0));
    for pair in lines_px.windows(2) {
        let ((pa, ra), (pb, rb)) = (pair[0], pair[1]);
        if pa == pb && ra != rb {
            return Err(gate("one event height split across two rows", true));
        }
        if pa < pb && ra >= rb {
            return Err(gate("a slide inverted the order of events", true));
        }
    }

    check_survival(&g, &placed)?;
    emit(g, plain)
}

