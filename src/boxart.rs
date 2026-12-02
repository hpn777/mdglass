//! Terminal box-art rendering of Mermaid diagrams (flowcharts, state machines,
//! ER models, sequence diagrams, and pie charts; docs/terminal-mermaid-plan.md).
//!
//! The layout engine behind the SVG path is reused: `parse_mermaid_strict` +
//! `compute_layout` give real dagre geometry (ranks, lanes, subgraph frames),
//! and this module splats that geometry into a character grid. Output stays
//! text: find still finds node names, selection still copies them.
//!
//! Failure is always `None` (keep the plain code block), never a panic and
//! never mangled art: gates reject any layout whose edges ride box borders or
//! frame lines, whose routes stack or kink into each other, whose arrowheads
//! would be dropped, or whose labels would not survive the finished grid.
//! Gates that spacing might fix trigger exactly one roomier re-layout;
//! everything else refuses outright. Geometry boxes are never moved: where
//! cell rounding fuses what px kept apart, the honest answer is source.
//!
//! The engine runs under `catch_unwind` behind a once-installed filtering
//! panic hook: a panic message printed into the alternate screen would
//! corrupt the display even when caught. Known lossy trade: edge styles
//! (thick/dotted) all draw solid; direction and connectivity stay truthful.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::panic;
use std::rc::Rc;
use std::sync::Once;

use mermaid_rs_renderer::layout::{compute_layout, DiagramData, Layout};
use mermaid_rs_renderer::{
    parse_mermaid_strict, DiagramKind, EdgeDecoration, LayoutConfig, NodeShape, Theme,
};

use crate::ansi::{char_width, visible_width};

/// px per character cell; ~1:2 cell aspect. With `fast_text_metrics` a label
/// of n ASCII chars measures >= 0.56*font_size*n px, and at font_size 16 a
/// char is 8.96 px >= SX, so a label that fits in px always fits in cells.
const SX: f32 = 8.0;
const SY: f32 = 16.0;

/// Below this even the compact layout stops being readable; smaller
/// terminals keep the source.
const MIN_COLS: usize = 48;
/// A 600-row diagram is a scroll wall, not a picture.
const MAX_ROWS: usize = 600;
/// Beyond these the engine measurement hit ~0.8 s per variant and the art
/// stops being legible anyway; refuse before paying for layout.
const MAX_NODES: usize = 40;
const MAX_EDGES: usize = 60;
/// Two different edges may share a few cells (parallel routes visually merge,
/// which is honest); beyond that the drawing is spaghetti and the reader
/// deserves the source.
const MAX_SHARED_CELLS: usize = 6;
/// Layouts (and refusals) memoized per source text; see `cached_layout`.
const CACHE_MAX: usize = 512;

/// layout configs tried: default, then at most one retry per axis
const V_DEFAULT: usize = 0;
const V_COMPACT: usize = 1; // too wide for the window
const V_ROOMY: usize = 2; // geometry too tight to draw honestly at cell scale
const V_COUNT: usize = 3;

/// the pager hands layouts to a worker thread and back; if upstream ever
/// puts interior mutability in these types that must break here, not there
const _: fn() = || {
    fn require_send<T: Send>() {}
    require_send::<Layout>();
};

/// one engine call per (source, variant) slot; a render consults at most
/// two slots (default, plus compact or roomy; a fit check is free, the
/// engine is not)
struct Entry {
    tried: [bool; V_COUNT],
    got: [Option<Rc<Layout>>; V_COUNT],
    /// generation of the last use; overflow evicts stale entries only, so
    /// a full cache can never cycle: dropping an entry the current view
    /// still draws would re-arm its fence and evict the replacement in turn
    gen: u64,
}

impl Default for Entry {
    fn default() -> Self {
        Entry {
            tried: [false; V_COUNT],
            got: [None, None, None],
            gen: 0,
        }
    }
}

thread_local! {
    /// source -> layouts. Layout is width-independent, so resize
    /// re-rasterizes without re-running the engine (measured up to ~0.8 s for
    /// a 40-edge graph), and the 15 ms resize poll would otherwise re-pay it.
    /// Refusals are memoized in the slot too, so unparseable blocks cost
    /// nothing per frame.
    static LAYOUTS: RefCell<HashMap<String, Entry>> = RefCell::new(HashMap::new());
    /// set while the engine runs: the global panic hook keeps quiet
    static QUIET: Cell<bool> = const { Cell::new(false) };
    /// bumped by the pager on every rerender; see Entry.gen
    static GEN: Cell<u64> = const { Cell::new(1) };
}

/// ASCII/Unicode box art for a mermaid flowchart, or `None` to keep the code
/// block. `plain` forces pure ASCII (+---, >) for `--color`-less output.
pub fn terminal_ascii(text: &str, max_cols: usize, plain: bool) -> Option<Vec<String>> {
    match decide(text, max_cols, plain, &mut |v| Some(cached_layout(text, v))) {
        Outcome::Art(art) => Some(art),
        _ => None,
    }
}

/// What `terminal_ascii` would return, without ever running the engine:
/// the pager draws from `Art`/`Source` immediately and re-arms `Unknown`
/// fences into an idle-time warm queue (the engine cannot be aborted
/// mid-run, so it must never start inside a frame the user is waiting on).
#[derive(Debug, PartialEq)]
pub(crate) enum Outcome {
    Art(Vec<String>),
    Source,
    Unknown,
}

pub(crate) fn probe(text: &str, max_cols: usize, plain: bool) -> Outcome {
    decide(text, max_cols, plain, &mut |v| peek_layout(text, v))
}

/// the variant a `terminal_ascii` run would have to compute next for this
/// fence (None when the cache already decides it): the probe ladder records
/// the first variant its getter could not answer, so dispatch follows the
/// exact same path the real run takes - never a re-derived copy of it
pub(crate) fn next_warm(text: &str, max_cols: usize, plain: bool) -> Option<usize> {
    let mut need: Option<usize> = None;
    let outcome = decide(text, max_cols, plain, &mut |v| {
        let hit = peek_layout(text, v);
        if hit.is_none() {
            need.get_or_insert(v);
        }
        hit
    });
    match outcome {
        Outcome::Unknown => {
            debug_assert!(need.is_some(), "Unknown must name a variant");
            need
        }
        _ => None,
    }
}

/// The spacing ladder shared by the full path and the probe, so the probe's
/// answer can never drift from what a real run would decide. `layout_of`
/// answers per variant: Some(layout) decided (None = memoized refusal), or
/// None = never tried, which only the full path may resolve.
fn decide(
    text: &str,
    max_cols: usize,
    plain: bool,
    layout_of: &mut dyn FnMut(usize) -> Option<Option<Rc<Layout>>>,
) -> Outcome {
    if !crate::vector::fits(text) || max_cols < MIN_COLS {
        return Outcome::Source;
    }
    // uniform scale only (never squish either axis alone: that cuts through
    // labels); the spacing config is the only knob, turned at most once
    let mut pick = |variant: usize| -> Pick {
        match layout_of(variant) {
            None => Pick::Unknown,
            Some(None) => Pick::Refused,
            Some(Some(l)) if fits_window(&l, max_cols) => Pick::Draw(l),
            Some(Some(_)) => Pick::TooWide, // decided; just too wide for this window
        }
    };
    // roomy is strictly wider than default, so it never follows a width
    // failure — only a raster retry; a Refused diagram (parse error, over cap,
    // unsupported kind) refuses immediately without retrying V_COMPACT.
    let (layout, tried_default) = match pick(V_DEFAULT) {
        Pick::Draw(l) => (l, true),
        Pick::Refused => return Outcome::Source,
        Pick::TooWide => match pick(V_COMPACT) {
            Pick::Draw(l) => (l, false),
            Pick::Refused | Pick::TooWide => return Outcome::Source,
            Pick::Unknown => return Outcome::Unknown,
        },
        Pick::Unknown => return Outcome::Unknown,
    };
    let run_raster = |l: &Layout| {
        with_quiet_panic(panic::AssertUnwindSafe(|| {
            raster(text, l, width_cols(l), height_rows(l), plain, max_cols)
        }))
        .unwrap_or(Err(Fail::Fatal))
    };
    match run_raster(&layout) {
        Ok(art) => Outcome::Art(art),
        // boxes/routes collided at cell scale: give dagre more room once
        Err(Fail::Retry) if tried_default => match pick(V_ROOMY) {
            Pick::Draw(l) => match run_raster(&l) {
                Ok(art) => Outcome::Art(art),
                Err(_) => Outcome::Source,
            },
            Pick::Refused | Pick::TooWide => Outcome::Source,
            Pick::Unknown => Outcome::Unknown,
        },
        Err(_) => Outcome::Source,
    }
}

enum Pick {
    Draw(Rc<Layout>),
    TooWide,
    Refused,
    Unknown,
}

/// cache-only layout lookup: None = this variant was never tried
fn peek_layout(text: &str, variant: usize) -> Option<Option<Rc<Layout>>> {
    let gen = GEN.with(|g| g.get());
    LAYOUTS.with(|c| {
        let mut c = c.borrow_mut();
        let e = c.get_mut(text)?;
        if !e.tried[variant] {
            return None;
        }
        e.gen = gen; // probing is using it
        Some(e.got[variant].clone())
    })
}

#[cfg(test)]
pub(crate) fn clear_cache() {
    LAYOUTS.with(|c| c.borrow_mut().clear());
}

fn fits_window(layout: &Layout, max_cols: usize) -> bool {
    if layout.kind == DiagramKind::Pie {
        // a legend list never uses the pie's 510 px canvas: its rows are
        // gated by label width at draw time
        return height_rows(layout) <= MAX_ROWS;
    }
    // ER appends a blank line + "Relationships:" header + one line per edge
    let extra = if layout.kind == DiagramKind::Er {
        layout.edges.len() + 2
    } else {
        0
    };
    width_cols(layout) <= max_cols && height_rows(layout) + extra <= MAX_ROWS
}

fn width_cols(layout: &Layout) -> usize {
    (layout.width / SX).ceil() as usize + 2 // one cell of air each side
}

fn height_rows(layout: &Layout) -> usize {
    (layout.height / SY).ceil() as usize + 2
}

fn cached_layout(text: &str, variant: usize) -> Option<Rc<Layout>> {
    // Option<Option<..>>: a memoized refusal must not look like a miss, or
    // an over-cap or insane graph re-runs the engine on every frame
    if let Some(decided) = peek_layout(text, variant) {
        return decided;
    }
    let built = engine(text, variant);
    if built.is_none() {
        gate("the upstream parser or layout refused first", false);
    }
    insert_layout(text, variant, built);
    LAYOUTS.with(|c| c.borrow().get(text).and_then(|e| e.got[variant].clone()))
}

/// record a decided layout (worker results arrive here on the UI thread);
/// the layout is Send plain data, wrapped in Rc only after the move
pub(crate) fn insert_layout(text: &str, variant: usize, built: Option<Layout>) {
    let gen = GEN.with(|g| g.get());
    LAYOUTS.with(|c| {
        let mut c = c.borrow_mut();
        if c.len() > CACHE_MAX {
            c.retain(|_, e| e.gen == gen);
        }
        let e = c.entry(text.to_string()).or_default();
        e.tried[variant] = true;
        e.got[variant] = built.map(Rc::new);
        e.gen = gen;
    });
}

/// the fence set changed: everything used from now on stamps this generation
pub(crate) fn new_generation() {
    GEN.with(|g| g.set(g.get() + 1));
}

/// keep an entry the current view still draws alive through eviction
pub(crate) fn keep(text: &str) {
    LAYOUTS.with(|c| {
        if let Some(e) = c.borrow_mut().get_mut(text) {
            e.gen = GEN.with(|g| g.get());
        }
    });
}

/// parse + layout under the panic discipline for all supported terminal kinds
/// (flowchart, state, ER, sequence, pie). `pub(crate)` for the pager's worker
/// thread; it touches no cache, so the two threads cannot race it.
pub(crate) fn engine(text: &str, variant: usize) -> Option<Layout> {
    with_quiet_panic(|| {
        let parsed = parse_mermaid_strict(text).ok()?; // preflight validator inside
                                                       // P3: state and ER are graph data like the flowchart, sequence
                                                       // carries head boxes + messages through the same channels, pie is
                                                       // a legend list; every other kind has its own data shape and stays
                                                       // source
        if !matches!(
            parsed.graph.kind,
            DiagramKind::Flowchart
                | DiagramKind::State
                | DiagramKind::Er
                | DiagramKind::Sequence
                | DiagramKind::Pie
        ) {
            return None;
        }
        // refuse before paying for layout: big graphs are slow AND illegible
        if parsed.graph.nodes.len() > MAX_NODES
            || parsed.graph.edges.len() > MAX_EDGES
            || parsed.graph.subgraphs.len() > 24
        {
            return None;
        }
        let mut theme = Theme::modern();
        theme.font_size = 16.0;
        let cfg = LayoutConfig {
            fast_text_metrics: true, // no fontdb scan, no ~/.cache writes
            node_padding_x: match variant {
                V_COMPACT => 12.0,
                V_ROOMY => 36.0,
                _ => 30.0,
            },
            node_spacing: match variant {
                V_COMPACT => 24.0,
                V_ROOMY => 80.0,
                _ => 50.0,
            },
            rank_spacing: match variant {
                V_COMPACT => 30.0,
                V_ROOMY => 80.0,
                _ => 50.0,
            },
            ..LayoutConfig::default()
        };
        let layout = compute_layout(&parsed.graph, &theme, &cfg);
        let sane = match &layout.diagram {
            DiagramData::Graph { .. } | DiagramData::Sequence(_) | DiagramData::Pie(_) => {
                sane_geometry(&layout)
            }
            _ => false,
        };
        if sane {
            Some(layout)
        } else {
            None
        }
    })
    .flatten()
}

/// the catch_unwind is cheap insurance, but the default hook's print would
/// scribble over the alternate screen; one filtering hook for the process
/// avoids racing other threads over the global (a per-call swap could leave
/// the silent hook installed if another thread panics inside the window)
fn with_quiet_panic<T, F: FnOnce() -> T + panic::UnwindSafe>(f: F) -> Option<T> {
    static HOOK: Once = Once::new();
    HOOK.call_once(|| {
        let default_hook = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            if QUIET.with(|q| q.get()) {
                return; // engine panic: catch_unwind will turn it into text
            }
            default_hook(info);
        }));
    });
    QUIET.with(|q| q.set(true));
    let r = panic::catch_unwind(f);
    QUIET.with(|q| q.set(false));
    r.ok()
}

/// hostile/absurd geometry must not reach any raster (a NaN width becomes a
/// huge `as usize`, and one 1e9 px point makes loops allocate/spin forever)
fn sane_geometry(l: &Layout) -> bool {
    let ok = |v: f32| v.is_finite() && (0.0..=100_000.0).contains(&v);
    let coord = |v: f32| v.is_finite() && v.abs() <= 100_000.0;
    let base_ok = ok(l.width)
        && ok(l.height)
        && l.nodes
            .values()
            .all(|n| ok(n.x) && ok(n.y) && ok(n.width) && ok(n.height))
        && l.subgraphs
            .iter()
            .all(|sg| coord(sg.x) && coord(sg.y) && ok(sg.width) && ok(sg.height))
        && l.edges.iter().all(|e| {
            e.points.iter().all(|p| coord(p.0) && coord(p.1))
                && e.label_anchor
                    .is_none_or(|(ax, ay)| coord(ax) && coord(ay))
        });
    if !base_ok {
        return false;
    }
    match &l.diagram {
        DiagramData::Sequence(seq) => {
            seq.frames.len() <= 32
                && seq.notes.len() <= 32
                && seq
                    .lifelines
                    .iter()
                    .all(|ll| coord(ll.x) && coord(ll.y1) && coord(ll.y2))
                && seq
                    .frames
                    .iter()
                    .all(|f| coord(f.x) && coord(f.y) && ok(f.width) && ok(f.height))
                && seq
                    .notes
                    .iter()
                    .all(|n| coord(n.x) && coord(n.y) && ok(n.width) && ok(n.height))
                && seq
                    .footboxes
                    .iter()
                    .all(|b| coord(b.x) && coord(b.y) && ok(b.width) && ok(b.height))
        }
        DiagramData::Pie(pie) => {
            pie.slices.len() <= 32 && pie.slices.iter().all(|s| s.value.is_finite())
        }
        _ => true,
    }
}

/// labels must survive the grid intact: control characters and zero-width
/// codepoints shift every border after them off the column grid
fn printable(s: &str) -> bool {
    s.chars().all(|c| !c.is_control() && char_width(c) > 0)
}

// ---------------------------------------------------------------- failure ---

/// why the raster gave up: Retry means a roomier layout might fix it
#[derive(PartialEq)]
enum Fail {
    Retry,
    Fatal,
}

/// uniform refusal path; MDGLASS_BOXART_DEBUG=1 names the gate that fired
/// (tuning the gates without gdb requires exactly this)
fn gate(reason: &'static str, retry: bool) -> Fail {
    if std::env::var_os("MDGLASS_BOXART_DEBUG").is_some() {
        eprintln!("boxart: refuse ({reason})");
    }
    if retry {
        Fail::Retry
    } else {
        Fail::Fatal
    }
}

// --------------------------------------------------------------------- grid ---

const EMPTY: u8 = 0;
const FRAME: u8 = 1; // subgraph border
const EDGE: u8 = 2; // edge line cell
const NODE: u8 = 3; // box border or erased interior
const TEXT: u8 = 4; // any glyph that is content: node/edge label, arrowhead

const M_N: u8 = 1;
const M_E: u8 = 2;
const M_S: u8 = 4;
const M_W: u8 = 8;
// combo constants: in pattern position `|` is or-pattern syntax, so bit-or
// masks must be named before they can be matched
const M_NS: u8 = M_N | M_S;
const M_EW: u8 = M_E | M_W;
const M_NE: u8 = M_N | M_E;
const M_NW: u8 = M_N | M_W;
const M_SE: u8 = M_S | M_E;
const M_SW: u8 = M_S | M_W;
const M_NES: u8 = M_N | M_E | M_S;
const M_NSW: u8 = M_N | M_S | M_W;
const M_NEW: u8 = M_N | M_E | M_W;
const M_ESW: u8 = M_E | M_S | M_W;
const M_ALL: u8 = M_N | M_E | M_S | M_W;

/// continuation cell of a double-width glyph: renders as nothing
const SKIP: char = '\u{0}';

#[derive(Clone, Copy)]
struct CellG {
    ch: char,
    mask: u8,
    owner: u8,
    /// which edge drew this line cell (-1: nobody), so an edge label may only
    /// blank its own line, never someone else's
    edge: i16,
}

impl Default for CellG {
    fn default() -> Self {
        CellG {
            ch: ' ',
            mask: 0,
            owner: EMPTY,
            edge: -1,
        }
    }
}

struct Grid {
    w: usize,
    h: usize,
    cells: Vec<CellG>,
}

impl Grid {
    fn new(w: usize, h: usize) -> Grid {
        Grid {
            w,
            h,
            cells: vec![CellG::default(); w * h],
        }
    }
    #[inline]
    fn inside(&self, x: i32, y: i32) -> bool {
        x >= 0 && y >= 0 && (x as usize) < self.w && (y as usize) < self.h
    }
    fn get(&self, x: i32, y: i32) -> Option<CellG> {
        if self.inside(x, y) {
            Some(self.cells[y as usize * self.w + x as usize])
        } else {
            None
        }
    }
    /// higher owner wins: edges erase frames, nodes erase edges, text wins all
    fn put(&mut self, x: i32, y: i32, ch: char, owner: u8) {
        if !self.inside(x, y) {
            return;
        }
        let c = &mut self.cells[y as usize * self.w + x as usize];
        if owner >= c.owner {
            *c = CellG {
                ch,
                mask: 0,
                owner,
                edge: -1,
            };
        }
    }
    /// draw/merge a line cell: two edges meeting here keep both directions
    /// (a legitimate crossroads); the edge id records the later owner
    fn put_edge(&mut self, x: i32, y: i32, mask: u8, id: i16) {
        if !self.inside(x, y) {
            return;
        }
        let c = &mut self.cells[y as usize * self.w + x as usize];
        if c.owner < EDGE {
            *c = CellG {
                ch: ' ',
                mask,
                owner: EDGE,
                edge: id,
            };
        } else if c.owner == EDGE {
            c.mask |= mask;
            // a cell two routes share belongs to neither label
            if c.edge != id {
                c.edge = -2;
            }
        }
    }
    /// draw a string, consuming an extra placeholder cell after wide glyphs
    fn text(&mut self, x: i32, y: i32, s: &str, owner: u8) {
        let mut x = x;
        for ch in s.chars() {
            self.put(x, y, ch, owner);
            x += 1;
            if char_width(ch) == 2 {
                self.put(x, y, SKIP, owner);
                x += 1;
            }
        }
    }
}

// ------------------------------------------------------------------- raster ---

/// node rect in cell coordinates, inclusive on all four sides
#[derive(Clone, Copy, Debug)]
struct Rect {
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
}

impl Rect {
    fn has(&self, x: i32, y: i32) -> bool {
        x >= self.x0 && x <= self.x1 && y >= self.y0 && y <= self.y1
    }
}

/// subgraph frames round INWARD (ceil/floor): outward rounding can put the
/// frame line on the same row a member box or a corridor edge occupies,
/// fusing frame and box into one line and faking membership
fn frame_rect(sg: &mermaid_rs_renderer::layout::SubgraphLayout) -> Option<Rect> {
    let r = Rect {
        x0: (sg.x / SX).ceil() as i32,
        y0: (sg.y / SY).ceil() as i32,
        x1: ((sg.x + sg.width) / SX).floor() as i32,
        y1: ((sg.y + sg.height) / SY).floor() as i32,
    };
    (r.x1 - r.x0 >= 4 && r.y1 - r.y0 >= 2).then_some(r)
}

/// longest contiguous run of steps along one grid line (horizontal line at
/// `fixed` y over x in [lo,hi], or vertical at `fixed` x over y in [lo,hi]).
/// >2 means the route RODE the line; a staircase crossing has runs of 1
fn run_along(cells: &[(i32, i32)], fixed: i32, lo: i32, hi: i32, horiz: bool) -> usize {
    let on = |c: &(i32, i32)| {
        if horiz {
            c.1 == fixed && c.0 >= lo && c.0 <= hi
        } else {
            c.0 == fixed && c.1 >= lo && c.1 <= hi
        }
    };
    let mut best = 0;
    let mut cur = 0;
    for w in cells.windows(2) {
        let parallel = if horiz {
            w[0].0 != w[1].0
        } else {
            w[0].1 != w[1].1
        };
        if parallel && on(&w[0]) && on(&w[1]) {
            cur += 1;
            best = best.max(cur);
        } else {
            cur = 0;
        }
    }
    best
}

/// total riding over all four frame lines (each line allows a 2-step
/// perpendicular approach to graze it)
fn frame_riders(cells: &[(i32, i32)], frames: &[Rect]) -> usize {
    frames
        .iter()
        .map(|f| {
            run_along(cells, f.y0, f.x0, f.x1, true).saturating_sub(2)
                + run_along(cells, f.y1, f.x0, f.x1, true).saturating_sub(2)
                + run_along(cells, f.x0, f.y0, f.y1, false).saturating_sub(2)
                + run_along(cells, f.x1, f.y0, f.y1, false).saturating_sub(2)
        })
        .sum()
}

/// what later edges must know about an already-drawn one
struct EdgeRec {
    cells: HashSet<(i32, i32)>,
    dirs: HashMap<(i32, i32), u8>, // this route's own direction bits at each cell
    /// arrowhead cells with the head's role (bit 1 = start, 2 = end):
    /// erasing one hides an endpoint
    heads: HashMap<(i32, i32), u8>,
    from: usize,
    to: usize,
}

fn raster(
    src: &str,
    layout: &Layout,
    cols: usize,
    rows: usize,
    plain: bool,
    win: usize,
) -> Result<Vec<String>, Fail> {
    // every kind enters through this one door: probe, next_warm and
    // terminal_ascii walk the same ladder for all of them, so no kind can
    // lie to the pager's cache probe about what a real run would draw
    match layout.kind {
        DiagramKind::Flowchart | DiagramKind::State | DiagramKind::Er => {
            graph_raster(src, layout, cols, rows, plain, win)
        }
        DiagramKind::Sequence => sequence::sequence_raster(src, layout, cols, rows, plain),
        DiagramKind::Pie => pie::pie_list(src, layout, cols.min(win)),
        _ => Err(gate("kind has no terminal art", false)),
    }
}

/// the node id at the head of an arrow-statement segment: an optional
/// `|link text|` first, then the bare word before any label bracket
fn graph_seg_id(seg: &str) -> Option<&str> {
    let mut t = seg.trim_start();
    if let Some(r) = t.strip_prefix('|') {
        t = r.split_once('|').map(|(_, r)| r).unwrap_or("");
    }
    let t = t.trim_start();
    let end = t
        .find([' ', '\t', '[', '(', '{', '"', '`', ':'])
        .unwrap_or(t.len());
    let id = t[..end].trim();
    (!id.is_empty()).then_some(id)
}

/// Every flowchart link form mermaid knows, longest match first at each
/// offset (review #3e, 1); the `x`/`o` ends live on flow_stmt's refuse
/// list because flat art cannot show the cross or circle marker.
const FLOW_LINKS: [&str; 20] = [
    "-.->", "<==>", "<-->", "==>", "-->", "---", "-..-", "-.-", "~~~", "===", "<--", "<-.", ".->",
    "o--", "x--", "--x", "--o", "==", "--", "-.",
];

fn flow_link_at(s: &str) -> Option<(&'static str, &str)> {
    FLOW_LINKS
        .iter()
        .find_map(|l| s.strip_prefix(l).map(|r| (*l, r)))
}

fn flow_link_ahead(s: &str) -> Option<(&'static str, &str)> {
    (0..s.len())
        .filter(|i| s.is_char_boundary(*i))
        .find_map(|i| flow_link_at(&s[i..]))
}

/// the id at a statement position: a bare word or a `"quoted name"`
fn flow_id(s: &str) -> Option<(&str, &str)> {
    let s = s.trim_start();
    if let Some(r) = s.strip_prefix('"') {
        let e = r.find('"')?;
        return Some((&r[..e], &r[e + 1..]));
    }
    let e = s
        .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '.'))
        .unwrap_or(s.len());
    if e == 0 {
        return None;
    }
    Some((&s[..e], &s[e..]))
}

fn flow_group_end(s: &str, close: char) -> Option<&str> {
    let mut quoted = false;
    for (idx, c) in s.char_indices() {
        match c {
            '"' => quoted = !quoted,
            c if c == close && !quoted => return Some(&s[idx..]),
            _ => {}
        }
    }
    None
}

/// shape and class suffixes after an id: `[x] ((x)) {x} >x] @{..} :::cls`
fn flow_shape_tail(s: &str) -> Option<(&str, Option<&str>)> {
    let mut s = s;
    let mut label = None;
    loop {
        s = s.trim_start();
        if let Some(r) = s.strip_prefix(":::") {
            let e = r
                .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '-'))
                .unwrap_or(r.len());
            s = &r[e..];
        } else if s.starts_with('@') {
            // node metadata `@{ label: .. shape: .. }`: the crate prints it
            // as a separate box or ignores it, never as the label/shape
            // mermaid gives the node (review #3f, 2)
            return None;
        } else {
            let (open_c, close_c) = match s.chars().next() {
                Some('[') => ('[', ']'),
                Some('(') => ('(', ')'),
                Some('{') => ('{', '}'),
                Some('>') => ('>', ']'),
                _ => return Some((s.trim_start(), label)),
            };
            let r = &s[open_c.len_utf8()..];
            let dbl = open_c != '>' && r.starts_with(open_c);
            let r = if dbl { &r[open_c.len_utf8()..] } else { r };
            let closed = flow_group_end(r, close_c)?;
            label = Some(&r[..r.len() - closed.len()]);
            if dbl && open_c == '(' && !r[..r.len() - closed.len()].trim().is_empty() {
                // a `((label))` circle rasterizes to a bare dot: the
                // label's written words would vanish from the picture
                return None;
            }
            let closed = closed.strip_prefix(close_c)?;
            s = if dbl {
                closed.strip_prefix(close_c).unwrap_or(closed)
            } else {
                closed
            };
        }
        s = s.trim_start();
    }
}

/// words of a keyword line, keeping `"quoted strings"` and `(call args)`
/// whole; None on an unterminated quote or paren
fn flow_words(s: &str) -> Option<Vec<&str>> {
    let mut out = Vec::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        let start = i;
        let (mut quoted, mut depth) = (false, 0i32);
        while i < b.len() && (quoted || depth > 0 || !b[i].is_ascii_whitespace()) {
            match b[i] {
                b'"' => quoted = !quoted,
                b'(' if !quoted => depth += 1,
                b')' if !quoted => depth -= 1,
                _ => {}
            }
            i += 1;
        }
        if quoted || depth != 0 {
            return None;
        }
        out.push(&s[start..i]);
    }
    Some(out)
}

/// a keyword line mermaid would accept with nothing left over (review
/// #3i, 3): the crate SKIPS these lines whole, so any word mermaid would
/// reject — `click A --> X`, `class A foo X` — vanishes from the art
fn flow_keyword_line_ok(head: &str, line: &str) -> bool {
    let mut unquoted: String = line.split('"').step_by(2).collect();
    if head == "subgraph" {
        // a `[title]` is free text: `subgraph S [Has --> arrow]` is valid
        if let (Some(a), Some(b)) = (unquoted.find('['), unquoted.rfind(']')) {
            if a < b {
                unquoted.replace_range(a..=b, "");
            }
        }
    }
    let linky = ["--", "==", "-.", "~~~"]
        .iter()
        .any(|t| unquoted.contains(t));
    let Some(w) = flow_words(line) else {
        return false;
    };
    let target = |t: &str| matches!(t, "_self" | "_blank" | "_parent" | "_top");
    let quoted = |t: &str| t.len() >= 2 && t.starts_with('"') && t.ends_with('"');
    match head {
        "flowchart" | "graph" => true,
        "end" => w.len() == 1,
        "direction" => w.len() == 2 && matches!(w[1], "TB" | "TD" | "BT" | "RL" | "LR"),
        // `class A&B foo` is valid, but a shape, quote or `:::` in it is
        // a parse error whose words the art would drop (review #3j, 2)
        "class" => {
            !linky
                && w.len() == 3
                && !line.contains(":::")
                && !line.contains(['[', ']', '(', ')', '{', '}', '<', '>', '|', '"', '@'])
        }
        "click" => {
            if linky || w.len() < 3 {
                return false;
            }
            // click ID (href URL | URL | call f(..) | callback) ["tip"] [target]
            let rest = &w[2..];
            let (rest, url_like) = match rest {
                ["href", url, r @ ..] if quoted(url) => (r, true),
                ["call", f, r @ ..] if f.contains('(') => (r, false),
                [url, r @ ..] if quoted(url) => (r, true),
                [cb, r @ ..] if !cb.starts_with('"') => (r, false),
                _ => return false,
            };
            match rest {
                [] => true,
                [tip] => quoted(tip) || (url_like && target(tip)),
                [tip, t] => quoted(tip) && url_like && target(t),
                _ => false,
            }
        }
        // a style tail takes only `key:value,..` tokens (`#`, `%`, units,
        // spaces): a shape, quote, `&`, `@`, `:::` or `-` word is a parse
        // error, and the crate would drop `C[Box]` silently (review #3j, 2)
        "classDef" | "style" | "linkStyle" => {
            !linky
                && !line.contains(":::")
                && !line.contains(['[', ']', '(', ')', '{', '}', '<', '>', '|', '&', '"', '@'])
                && !w.iter().any(|t| t.starts_with('-'))
        }
        // a subgraph line's `[title]` and quoted id carry free text
        _ => !linky,
    }
}

/// state diagrams draw only from an ALLOWLIST of exact line forms
/// (review #3n): the crate skips or reinterprets everything else — note
/// blocks become states, `Moving:::cls` an edge label `::cls`, a bare
/// `Foo` or `end` line a state it then drops, `A : goes --> nowhere` two
/// boxes and an edge. Anything outside these forms refuses:
///   `stateDiagram[-v2]`, `direction XX`, `hide empty description`,
///   `ID --> ID[ : label]` (no arrow-like text in the label), `state ID
///   {` (never empty), `state "Desc" as ID[ {]` (once per ID), a bare
///   `state ID`, `}`, `classDef`/`class` lines within the flowchart
///   keyword grammar; no line holds a `\`.
/// An ID is `[*]` or word characters, never a keyword; an aliased or bare
/// `state` ID must also take part in a transition, and an aliased box
/// must read exactly as written. `ID : description` refuses: mermaid
/// shows the description WITHOUT the id the crate prints above it.
fn state_grammar(src: &str, layout: &Layout) -> Result<(), Fail> {
    const KEYWORDS: [&str; 10] = [
        "state",
        "end",
        "direction",
        "hide",
        "note",
        "class",
        "classDef",
        "click",
        "style",
        "as",
    ];
    let id_ok = |t: &str| {
        t == "[*]"
            || (!t.is_empty()
                && t.chars().all(|c| c.is_alphanumeric() || c == '_')
                // `__start_root__` is the crate's OWN start marker name: a
                // state written so drew as ● (review #3p, 2)
                && !t.starts_with("__")
                && !KEYWORDS.iter().any(|k| k.eq_ignore_ascii_case(t))
                && !t.to_ascii_lowercase().starts_with("statediagram"))
    };
    let refuse = || gate("a state line outside the drawable grammar", false);
    let ls: Vec<&str> = src.lines().collect();
    // a closed frontmatter fence holds YAML (the title gate read it)
    let fm_end = if ls.first().is_some_and(|l| l.trim() == "---") {
        ls[1..]
            .iter()
            .position(|l| matches!(l.trim(), "---" | "..."))
            .map(|e| e + 1)
    } else {
        None
    };
    let mut in_transition: Vec<&str> = Vec::new();
    // per open `state X {` block: has it any statement yet? an empty one
    // is a mermaid render error the art would silently drop (#3o, 5)
    let mut filled: Vec<bool> = Vec::new();
    // every `state ID {` written, which must reach the layout as a frame
    let mut blocks: Vec<&str> = Vec::new();
    let mut aliased: Vec<(&str, &str)> = Vec::new();
    let mut declared: Vec<&str> = Vec::new();
    for (no, raw) in ls.iter().enumerate() {
        if fm_end.is_some_and(|e| no <= e) {
            continue;
        }
        let line = raw.trim();
        if line.is_empty() || line.starts_with("%%") {
            continue;
        }
        if line == "}" {
            // only a member fills a block — a transition, a `state` line,
            // a nested block that is itself filled — never `direction` or
            // `class` (review #3p, 1)
            if filled.pop() != Some(true) {
                return Err(refuse());
            }
            if let Some(f) = filled.last_mut() {
                *f = true;
            }
            continue;
        }
        if matches!(
            line,
            "stateDiagram" | "stateDiagram-v2" | "hide empty description"
        ) {
            continue;
        }
        // the crate turns a literal `\n` into a line break mermaid never
        // draws (review #3o, 2)
        if line.contains('\\') {
            return Err(refuse());
        }
        let w: Vec<&str> = line.split_whitespace().collect();
        match w[0] {
            "direction" => {
                if !(w.len() == 2 && matches!(w[1], "TB" | "TD" | "BT" | "LR" | "RL")) {
                    return Err(refuse());
                }
                continue;
            }
            "classDef" | "class" => {
                if line.contains(":::") || !flow_keyword_line_ok(w[0], line) {
                    return Err(refuse());
                }
                continue;
            }
            "state" => {
                let rest = line["state".len()..].trim();
                let (body, block) = match rest.strip_suffix('{') {
                    Some(b) => (b.trim(), true),
                    None => (rest, false),
                };
                if let Some(q) = body.strip_prefix('"') {
                    // state "Desc" as ID
                    let Some((desc, tail)) = q.split_once('"') else {
                        return Err(refuse());
                    };
                    let t: Vec<&str> = tail.split_whitespace().collect();
                    if desc.trim().is_empty() || t.len() != 2 || t[0] != "as" || !id_ok(t[1]) {
                        return Err(refuse());
                    }
                    if aliased.iter().any(|(i, _)| *i == t[1]) {
                        return Err(refuse());
                    }
                    aliased.push((t[1], desc));
                } else if !(id_ok(body) && body != "[*]") {
                    return Err(refuse());
                } else if !block {
                    // a bare `state Foo` draws nothing in mermaid unless a
                    // transition names Foo too (review #3n, 9)
                    declared.push(body);
                }
                let id = body.rsplit(char::is_whitespace).next().unwrap_or(body);
                if block {
                    blocks.push(id);
                    filled.push(false);
                } else if let Some(f) = filled.last_mut() {
                    *f = true;
                }
                continue;
            }
            _ => {}
        }
        if line.contains(":::") {
            return Err(refuse());
        }
        if let Some((l, r)) = line.split_once("-->") {
            let (to, label) = match r.split_once(':') {
                Some((t, lab)) => (t.trim(), Some(lab.trim())),
                None => (r.trim(), None),
            };
            let (from, to) = (l.trim(), to);
            // the crate tries its arrow tokens in LIST order, not by
            // position: `A --> B : done <-- ok` split at `<--` into two
            // invented boxes (review #3o, 1). No arrow-like text in labels
            let arrowish = |l: &str| {
                ["--", "<-", "->", "==", "~~", "-."]
                    .iter()
                    .any(|t| l.contains(t))
            };
            if !id_ok(from) || !id_ok(to) || label.is_some_and(|l| l.is_empty() || arrowish(l)) {
                return Err(refuse());
            }
            in_transition.push(from);
            in_transition.push(to);
            if let Some(f) = filled.last_mut() {
                *f = true;
            }
            continue;
        }
        // `ID : description` refuses: mermaid shows the description
        // ALONE where the crate titles it with the id, and on a composite
        // the crate drops it (review #3o, 3/4)
        return Err(refuse());
    }
    if !filled.is_empty() {
        return Err(refuse());
    }
    for id in aliased.iter().map(|(i, _)| i).chain(declared.iter()) {
        if !in_transition.contains(id) {
            return Err(refuse());
        }
    }
    // each written block must BE a frame with members: the crate gives a
    // state to the first block naming it, emptying a later one it then
    // drops (review #3p, 1)
    for id in &blocks {
        let title = aliased
            .iter()
            .find(|(i, _)| i == id)
            .map_or(*id, |(_, d)| *d);
        let framed = layout
            .subgraphs
            .iter()
            .any(|sg| sg.label.trim() == title.trim() && !sg.nodes.is_empty());
        if !framed {
            return Err(gate("a composite state the drawing lost", true));
        }
    }
    // an aliased box shows the alias exactly as written
    for (id, name) in &aliased {
        let want = [name.trim()];
        let drawn: Option<Vec<&str>> = layout
            .nodes
            .get(*id)
            .map(|n| n.label.lines.iter().map(|l| l.trim()).collect());
        if drawn.as_deref() != Some(&want[..]) {
            return Err(gate("a state label the source never wrote", true));
        }
    }
    Ok(())
}

/// the id a `subgraph` line declares: `subgraph s1 [Title]` -> `s1`, and
/// `subgraph "s 2"` -> `s 2` (mermaid unquotes it, so a bare `s2` line
/// names it, review #3h, 1)
fn flow_subgraph_id(line: &str) -> &str {
    let t = line["subgraph".len()..].trim_start();
    if let Some(r) = t.strip_prefix('"') {
        return r.split('"').next().unwrap_or("");
    }
    t.split(|c: char| c.is_whitespace() || c == '[')
        .next()
        .unwrap_or("")
}

/// ids named by a statement, the links it writes as endpoint pairs, and
/// the label text written inside each id's shape
type FlowStmt<'a> = (
    Vec<&'a str>,
    Vec<(&'a str, &'a str)>,
    Vec<(&'a str, &'a str)>,
);

/// the title a `subgraph` line shows: `[Title]` after the id, the quoted
/// id itself, the bare id, or (`subgraph a b`) the whole text
fn flow_subgraph_title(line: &str) -> &str {
    let t = line["subgraph".len()..].trim();
    if t.starts_with('"') {
        return t;
    }
    let id = flow_subgraph_id(line);
    let rest = t[id.len()..].trim();
    match rest.strip_prefix('[') {
        Some(r) => r.strip_suffix(']').unwrap_or(r),
        None if rest.is_empty() => id,
        None => t,
    }
}

/// One flowchart statement, fully tokenized (review #3e, 1/4): id members
/// (shapes, `@{}`, `:::` classes) separated by link tokens, `&` fans and
/// the text forms `-- t -->`, `-. t .->`, `== t ==>`. Any word the
/// tokenizer cannot place — `A --> B C --> D`, `A[a] B[b]`, `A x--> "b c"`
/// — or an `x`/`o` arrow end returns None, and the diagram refuses: a
/// statement mermaid rejects may not draw as confident art that drops
/// written words.
fn flow_stmt(line: &str) -> Option<FlowStmt<'_>> {
    let mut ids: Vec<&str> = Vec::new();
    let mut labels: Vec<(&str, &str)> = Vec::new();
    // ids between links form groups; every adjacent group pair is linked
    // crosswise, which is exactly what `A & B --> C & D` means
    let mut groups: Vec<Vec<&str>> = vec![Vec::new()];
    // groups whose incoming link is invisible
    let mut hidden: Vec<usize> = Vec::new();
    let mut rest = line;
    let mut need_id = true;
    loop {
        let t = rest.trim_start();
        if need_id {
            let (id, r) = flow_id(t)?;
            ids.push(id);
            groups.last_mut().unwrap().push(id);
            let (r, label) = flow_shape_tail(r)?;
            if let Some(l) = label {
                labels.push((id, l));
            }
            rest = r;
            need_id = false;
            continue;
        }
        if t.is_empty() {
            let mut pairs: Vec<(&str, &str)> = Vec::new();
            for (k, w) in groups.windows(2).enumerate() {
                if hidden.contains(&(k + 1)) {
                    continue;
                }
                for a in &w[0] {
                    for b in &w[1] {
                        pairs.push((*a, *b));
                    }
                }
            }
            return Some((ids, pairs, labels));
        }
        if let Some(r) = t.strip_prefix('&') {
            rest = r;
            need_id = true;
            continue;
        }
        // an edge id may stand before the arrow: `A e1@--> B` (#3e note,
        // mermaid 11 syntax); it labels nothing, so nothing is demanded
        let t2 = match t.find('@') {
            Some(at)
                if at > 0
                    && t[..at]
                        .chars()
                        .all(|c| c.is_alphanumeric() || c == '_' || c == '.') =>
            {
                &t[at + 1..]
            }
            _ => t,
        };
        let (tok, r) = flow_link_at(t2)?;
        if matches!(tok, "o--" | "x--" | "--x" | "--o") {
            return None; // an arrow end the flat art would flatten away
        }
        // an invisible `~~~` link draws nothing in mermaid either: its
        // ends must still be nodes, but it demands no edge (#3f minor)
        if tok == "~~~" {
            hidden.push(groups.len());
        }
        groups.push(Vec::new()); // the next ids open the link's target group
                                 // `---->` is one arrow written with extra dashes
        let mut r = r.trim_start_matches(['-', '>', '.', '=']).trim_start();
        if matches!(tok, "--" | "-." | "==") {
            // a further link token turns this open form into the left
            // half of one TEXT link: `-- hi -->` is a single edge
            if let Some((term, after)) = flow_link_ahead(r) {
                let ok = matches!(
                    (tok, term),
                    ("--", "-->" | "---")
                        | ("-.", "-.->" | ".->" | "-.-" | "-..-")
                        | ("==", "==>" | "===")
                );
                if !ok {
                    return None;
                }
                // the group opened by the base IS this link's target
                // group; the terminator merely extends the same link
                r = after.trim_start_matches(['-', '>', '.', '=']).trim_start();
                if r.starts_with('|') {
                    // `A -- t -->|u| B`: mermaid rejects it, the crate keeps
                    // `u` and drops `t` (review #3f, 4)
                    return None;
                }
            }
        }
        if let Some(rr) = r.strip_prefix('|') {
            // the label may quote pipes: -->|"a|b"|
            let mut quoted = false;
            let mut done = None;
            for (idx, c) in rr.char_indices() {
                match c {
                    '"' => quoted = !quoted,
                    '|' if !quoted => {
                        done = Some(idx);
                        break;
                    }
                    _ => {}
                }
            }
            r = &rr[done? + 1..];
        }
        rest = r;
        need_id = true;
    }
}

/// decode YAML-style `\xHH` / `\uHHHH` escapes the way a frontmatter
/// parser resolves them before matching a key (review #3e, 2)
fn decode_escapes(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut it = line.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let n = match it.peek() {
            Some('x') => 2,
            Some('u') => 4,
            Some('U') => 8,
            _ => {
                out.push(c);
                continue;
            }
        };
        it.next();
        let hex: String = it.by_ref().take(n).collect();
        match u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
            Some(d) => out.push(d),
            None => {
                out.push('\\');
                out.push_str(&hex);
            }
        }
    }
    out
}

/// the line's first word after escape decoding and after any leading
/// quote, brace, question mark or other punctuation — frontmatter can
/// spell a title `"title":`, `{title:`, `? title` or `"ti\\x74le":`
fn head_word(line: &str) -> String {
    let d = decode_escapes(line);
    let t = d.trim_start();
    let rest = t.trim_start_matches(|c: char| !c.is_alphanumeric() && c != '_');
    let e = rest
        .find(|c: char| !c.is_alphanumeric() && c != '_')
        .unwrap_or(rest.len());
    rest[..e].to_ascii_lowercase()
}

fn graph_raster(
    src: &str,
    layout: &Layout,
    cols: usize,
    rows: usize,
    plain: bool,
    win: usize,
) -> Result<Vec<String>, Fail> {
    let kind = layout.kind;
    // statement honesty for the graph kinds (review #3d, 4/6): mermaid
    // splits on `;` and comments from any mid-line `%%`, the crate does
    // neither, so `A[hi %% x]` truncates and `A -->|a;b| B` splits a
    // label into two nodes; and a frontmatter `title:` names a caption
    // the graph art has no room to draw, so it must not silently vanish
    for raw in src.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with("%%") {
            continue;
        }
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
        if matches!(head_word(line).as_str(), "title" | "acctitle" | "accdescr") {
            return Err(gate("a title the art has no room for", false));
        }
    }
    // a leading frontmatter fence can hide a title in quoting styles,
    // braces, a YAML complex key or escapes (`"ti\x74le":` decodes to
    // `title` before a YAML parser matches the key); every caption word
    // inside a CLOSED block refuses, the art has no room to draw one
    // (review #3e, 2)
    {
        let ls: Vec<&str> = src.lines().collect();
        if ls.first().is_some_and(|l| l.trim() == "---") {
            if let Some(end) = ls[1..]
                .iter()
                .position(|l| matches!(l.trim(), "---" | "..."))
            {
                // escapes (`\x74`, `\U00000074`) decode before YAML
                // matches a key, so words are read decoded; and since a
                // `\`-escaped line break folds a quoted key across lines
                // (`? "ti\` / `tle"`), a fence holding ANY backslash is
                // read as ONE run of letters instead — an over-refusal,
                // never a hidden caption (review #3f, 5). Without one, a
                // config key like `titleTopMargin` is no caption.
                let text: String = ls[1..=end]
                    .iter()
                    .map(|l| decode_escapes(l) + "\n")
                    .collect::<String>()
                    .to_lowercase();
                let hit = if ls[1..=end].iter().any(|l| l.contains('\\')) {
                    let run: String = text.chars().filter(|c| c.is_alphanumeric()).collect();
                    run.contains("title") || run.contains("accdescr")
                } else {
                    text.split(|c: char| !c.is_alphanumeric() && c != '_')
                        .any(|w| matches!(w, "title" | "acctitle" | "accdescr"))
                };
                if hit {
                    return Err(gate("a title the art has no room for", false));
                }
            }
        }
    }
    // lost-piece audit for flowchart (review #3d, 5; #3e, 1/4): every
    // statement must tokenize under the FULL link grammar — open `---`,
    // dotted `-.-`, thick `===`, text forms `-- t -->`, `&` fans — and
    // any word the tokenizer cannot place refuses rather than trusting
    // a parser that swallows statement tails; every named id must then
    // survive in the layout and the edge count must cover every arrow
    if kind == DiagramKind::Flowchart {
        // mermaid's keywords match in THIS spelling only: `Click --> C`
        // is a node named Click (review #3h, 2)
        const SKIP: [&str; 10] = [
            "flowchart",
            "graph",
            "subgraph",
            "end",
            "direction",
            "class",
            "classDef",
            "style",
            "click",
            "linkStyle",
        ];
        let mut ids: Vec<&str> = Vec::new();
        let mut pairs: Vec<(&str, &str)> = Vec::new();
        let mut labels: Vec<(&str, &str)> = Vec::new();
        let mut open: Vec<&str> = Vec::new();
        let mut nested: Vec<&str> = Vec::new();
        let mut styled: Vec<&str> = Vec::new();
        // a closed frontmatter block holds YAML keys, not statements —
        // `config: { theme: dark }` must keep drawing (#3e honest set)
        let ls: Vec<&str> = src.lines().collect();
        let fm_end = if ls.first().is_some_and(|l| l.trim() == "---") {
            ls[1..]
                .iter()
                .position(|l| matches!(l.trim(), "---" | "..."))
                .map(|e| e + 1)
        } else {
            None
        };
        // statement lines only: frontmatter and comments declare nothing
        let stmt = |no: usize, raw: &str| {
            let line = raw.trim();
            !(fm_end.is_some_and(|e| no <= e)
                || line.is_empty()
                || line.starts_with("%%")
                || line.starts_with("---"))
        };
        let declared: Vec<&str> = ls
            .iter()
            .enumerate()
            .filter(|(no, raw)| stmt(*no, raw))
            .map(|(_, raw)| raw.trim())
            .filter(|l| l.split_whitespace().next() == Some("subgraph"))
            .map(flow_subgraph_id)
            .collect();
        // mermaid MERGES two `subgraph s1` blocks into one cluster (first
        // title wins); the crate draws two frames (review #3i, 1)
        if declared
            .iter()
            .enumerate()
            .any(|(i, d)| declared[..i].contains(d))
        {
            return Err(gate("a subgraph declared twice", false));
        }
        // per open subgraph: has it any member yet? mermaid draws an EMPTY
        // subgraph as a box, the crate drops it (review #3i, 2)
        let mut filled: Vec<bool> = Vec::new();
        // each node's subgraph (by declaration number): mermaid gives a node
        // named in two subgraphs to the one that CLOSES first, which can
        // empty the other into a titled box the crate drops (review #3j, 1)
        let mut member_of: Vec<(&str, usize)> = Vec::new();
        let mut open_no: Vec<usize> = Vec::new();
        let mut opened = 0usize;
        // per subgraph (declaration number): its title and its parent's
        let mut sg_info: Vec<(&str, Option<usize>)> = Vec::new();
        for (no, raw) in ls.iter().enumerate() {
            if !stmt(no, raw) {
                continue;
            }
            let line = raw.trim();
            let head = line.split_whitespace().next().unwrap_or("");
            // a keyword in the wrong case is an ID to mermaid but a
            // keyword to the crate, which then drops it: refuse
            if !SKIP.contains(&head)
                && SKIP.iter().any(|k| {
                    k.eq_ignore_ascii_case(
                        head.split(['[', '(', '{', '@', ':']).next().unwrap_or(""),
                    )
                })
            {
                return Err(gate("a keyword spelled as an id", false));
            }
            if SKIP.contains(&head) && !flow_keyword_line_ok(head, line) {
                return Err(gate("a keyword line with words mermaid rejects", false));
            }
            // subgraph nesting: an edge landing on a subgraph INSIDE another
            // subgraph routes to strokes no element owns (review #3f, 6)
            if head == "subgraph" {
                let id = flow_subgraph_id(line);
                if !open.is_empty() {
                    nested.push(id);
                }
                if let Some(f) = filled.last_mut() {
                    *f = true;
                }
                open.push(id);
                filled.push(false);
                sg_info.push((flow_subgraph_title(line), open_no.last().copied()));
                open_no.push(opened);
                opened += 1;
                continue;
            }
            if head == "end" {
                open.pop();
                open_no.pop();
                if filled.pop() == Some(false) {
                    return Err(gate("an empty subgraph mermaid draws as a box", false));
                }
                continue;
            }
            if head == "style" {
                // mermaid draws a box for a `style` target nobody wrote
                // (and one literally named `A,B` for a list); the crate
                // draws neither (review #3g, 2)
                let target = line.split_whitespace().nth(1).unwrap_or("");
                if target.contains(',') {
                    return Err(gate("a style line mermaid draws as a box", false));
                }
                styled.push(target);
                continue;
            }
            if SKIP.contains(&head) {
                continue;
            }
            let Some((mut line_ids, line_pairs, line_labels)) = flow_stmt(line) else {
                return Err(gate("a flowchart statement the parser may misread", false));
            };
            // a subgraph id named inside another subgraph NESTS it there
            // in mermaid; the crate draws it beside its parent instead
            // (review #3g, 1)
            if !open.is_empty() && line_ids.iter().any(|i| declared.contains(i)) {
                return Err(gate("a subgraph nested by membership", true));
            }
            if let Some(f) = filled.last_mut() {
                *f = true;
            }
            if let Some(&k) = open_no.last() {
                for &i in &line_ids {
                    match member_of.iter().find(|(m, _)| *m == i) {
                        Some(&(_, j)) if j != k => {
                            return Err(gate("a node listed in two subgraphs", false));
                        }
                        Some(_) => {}
                        None => member_of.push((i, k)),
                    }
                }
            }
            ids.append(&mut line_ids);
            pairs.extend(line_pairs);
            labels.extend(line_labels);
        }
        // every written link with its TRUE endpoints must stand in the
        // layout: a self-loop counted but never drawn, or a dropped tail
        // relabelled as one longer edge, fails the multiset check
        // (review #3e, fuzz6)
        if layout.edges.len() != pairs.len() {
            return Err(gate("an arrow the renderer lost or invented", true));
        }
        let mut expect: Vec<(String, String)> = pairs
            .into_iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect();
        let mut actual: Vec<(String, String)> = layout
            .edges
            .iter()
            .map(|e| (e.from.clone(), e.to.clone()))
            .collect();
        expect.sort();
        actual.sort();
        if expect != actual {
            return Err(gate("an edge the renderer moved", true));
        }
        if styled
            .iter()
            .any(|t| !ids.contains(t) && !declared.contains(t))
        {
            return Err(gate("a style line mermaid draws as a box", false));
        }
        if expect
            .iter()
            .any(|(a, b)| nested.contains(&a.as_str()) || nested.contains(&b.as_str()))
        {
            return Err(gate("an edge into a nested subgraph", true));
        }
        for id in &ids {
            if !layout.nodes.contains_key(*id) {
                return Err(gate("a node the renderer lost", true));
            }
        }
        // and the other way round: every box the art would draw must be
        // an id the source wrote — `click A call cb(arg)` makes the crate
        // invent a round node `arg` (review #3f, 3); a hidden node only
        // anchors a subgraph and draws no box
        if layout
            .nodes
            .values()
            .any(|n| !n.hidden && !ids.contains(&n.id.as_str()))
        {
            return Err(gate("a node the source never wrote", true));
        }
        // each box must say what the source wrote for it: the text inside
        // one of its shapes, or its bare id when it has none. The parser
        // swallows the rest of a line into a label (`Al[[Al]] ~~~ Al[Al]`
        // drew one box reading `[Al]] ~~~ Al[Al`, review #3f fuzz6b);
        // spacing, quotes, `<br>` and shape brackets compare loosely
        let norm = |t: &str| -> String {
            let t = t.replace("<br/>", "").replace("<br>", "");
            let t = t.trim_matches(|c: char| "[](){}/\\\"`>".contains(c) || c.is_whitespace());
            t.chars()
                .filter(|c| !c.is_whitespace() && *c != '"')
                .collect()
        };
        for n in layout.nodes.values().filter(|n| !n.hidden) {
            let drawn = norm(&n.label.lines.join(" "));
            // mermaid keeps the LAST label written for an id
            let written = labels
                .iter()
                .rev()
                .find(|(i, _)| *i == n.id.as_str())
                .map(|(_, l)| norm(l));
            let ok = match written {
                None => drawn == norm(&n.id),
                Some(w) => drawn == w,
            };
            if !ok {
                return Err(gate("a node label the source never wrote", true));
            }
        }
        // and each box must be DRAWN in the frames the source put it in:
        // inside exactly as many frames as its subgraph is deep, the
        // innermost titled as that subgraph. A node named only by a `~~~`
        // link inside a subgraph is placed outside it (review #3k, 1)
        let drawn: Vec<&mermaid_rs_renderer::layout::SubgraphLayout> = layout
            .subgraphs
            .iter()
            .filter(|sg| frame_rect(sg).is_some())
            .collect();
        for n in layout.nodes.values().filter(|n| !n.hidden) {
            let (mx, my) = (n.x + n.width / 2.0, n.y + n.height / 2.0);
            let mut around: Vec<&&mermaid_rs_renderer::layout::SubgraphLayout> = drawn
                .iter()
                .filter(|sg| {
                    sg.x < mx && mx < sg.x + sg.width && sg.y < my && my < sg.y + sg.height
                })
                .collect();
            around.sort_by(|a, b| (a.width * a.height).total_cmp(&(b.width * b.height)));
            // the titles of every subgraph around it, innermost first
            let mut chain: Vec<&str> = Vec::new();
            let mut at = member_of
                .iter()
                .find(|(m, _)| *m == n.id.as_str())
                .map(|&(_, k)| k);
            while let Some(k) = at {
                let Some(&(title, parent)) = sg_info.get(k) else {
                    break;
                };
                chain.push(title);
                at = parent;
            }
            // titles compare STRICTLY (one pair of quotes off, spacing
            // collapsed): a loose match let `[(cyl)]`, which mermaid
            // rejects, draw as a frame titled `cyl` (review #3l, 2)
            let strict = |t: &str| -> String {
                let t = t.trim();
                let t = t
                    .strip_prefix('"')
                    .and_then(|r| r.strip_suffix('"'))
                    .unwrap_or(t);
                t.split_whitespace().collect::<Vec<_>>().join(" ")
            };
            let ok = around.len() == chain.len()
                && around
                    .iter()
                    .zip(&chain)
                    .all(|(sg, t)| strict(&sg.label) == strict(t));
            if !ok {
                return Err(gate(
                    "a box drawn outside the subgraph it was written in",
                    true,
                ));
            }
        }
    }
    // lost-piece audit for state (review #3d, 5): the state grammar has
    // no open/dotted/text link forms, so the canonical arrow tokens are
    // enough to demand every named id and arrow survive the layout
    if kind == DiagramKind::State {
        state_grammar(src, layout)?;
        const CANON: [&str; 4] = ["-.->", "==>", "-->", "~~~"];
        let mut arrows = 0usize;
        let mut ids: Vec<&str> = Vec::new();
        for raw in src.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with("%%") {
                continue;
            }
            // split on the canonical arrow tokens, non-overlapping
            let mut segs: Vec<&str> = Vec::new();
            let mut rest = line;
            'scan: while !rest.is_empty() {
                let mut best: Option<(usize, &str)> = None;
                for t in CANON {
                    if let Some(p) = rest.find(t) {
                        let better = match best {
                            None => true,
                            Some((bp, bt)) => p < bp || (p == bp && t.len() > bt.len()),
                        };
                        if better {
                            best = Some((p, t));
                        }
                    }
                }
                let Some((p, t)) = best else { break };
                segs.push(&rest[..p]);
                rest = &rest[p + t.len()..];
                continue 'scan;
            }
            let count = segs.len(); // arrows == splits
            if count == 0 {
                continue;
            }
            segs.push(rest);
            arrows += count;
            // ids live at segment heads; a fan-out `A & B --> C` puts
            // them elsewhere, so only the endpoints are safe to demand
            let id_of = graph_seg_id;
            if !line.contains('&') {
                if let Some(id) = id_of(segs[0]) {
                    ids.push(id);
                }
                for seg in segs[1..].iter().copied() {
                    if let Some(id) = id_of(seg) {
                        ids.push(id);
                    }
                }
            }
        }
        if layout.edges.len() < arrows {
            return Err(gate("an arrow the renderer lost", true));
        }
        for id in ids {
            if id == "[*]" {
                continue; // the start/end pseudo-state draws as a dot
            }
            if !layout.nodes.contains_key(id) {
                return Err(gate("a node the renderer lost", true));
            }
        }
    }
    // per-kind admission (docs/terminal-mermaid-plan.md): anything this
    // renderer would misstate refuses before touching the grid
    if let DiagramData::Graph { state_notes } = &layout.diagram {
        if kind == DiagramKind::State && !state_notes.is_empty() {
            return Err(gate("state notes have no drawer", false));
        }
    }
    if kind == DiagramKind::State
        && layout
            .nodes
            .values()
            .any(|n| matches!(n.shape, NodeShape::ForkJoin | NodeShape::Text))
    {
        return Err(gate("choice/fork pseudo-states are not drawn", false));
    }
    if kind == DiagramKind::Er
        && layout.edges.iter().any(|e| {
            e.from == e.to
                || [e.start_decoration, e.end_decoration]
                    .into_iter()
                    .flatten()
                    .any(|d| {
                        !matches!(
                            d,
                            EdgeDecoration::CrowsFootOne
                                | EdgeDecoration::CrowsFootZeroOne
                                | EdgeDecoration::CrowsFootMany
                                | EdgeDecoration::CrowsFootZeroMany
                        )
                    })
        })
    {
        return Err(gate(
            "er relations need crow's-foot ends, no self-links",
            false,
        ));
    }
    if kind == DiagramKind::Er {
        // the Relationships: list is one line per relation: an empty list
        // would draw boxes the source never related, and a name carrying
        // the line's own separators (space, colon) cannot be re-read
        if layout.edges.is_empty() {
            return Err(gate("erDiagram with no relations draws phantoms", false));
        }
        if layout.nodes.values().filter(|n| !n.hidden).any(|n| {
            n.label
                .lines
                .first()
                .map(|l| l.split_whitespace().count() > 1 || l.contains(':'))
                .unwrap_or(true)
        }) {
            return Err(gate("an entity name the list cannot show", false));
        }
        // the list prints the crate's decorations, which cannot hold a
        // malformed end: `|--o{` printed as `||--o{` ("exactly one"). Each
        // relation, in order, must print as the source wrote it (review
        // #3m, 4); word forms (`one or more`) refuse — over-refusal only
        const LEFT: [&str; 4] = ["|o", "||", "}o", "}|"];
        const RIGHT: [&str; 4] = ["o|", "||", "o{", "|{"];
        let mut rels: Vec<(&str, &str, &str, &str)> = Vec::new();
        let mut depth = 0i32;
        let mut fence = false;
        for raw in src.lines() {
            let line = raw.trim();
            if line == "---" {
                fence = !fence;
                continue;
            }
            if fence || line.is_empty() || line.starts_with("%%") {
                continue;
            }
            if depth > 0 {
                depth += line.matches('{').count() as i32 - line.matches('}').count() as i32;
                continue;
            }
            let bare: String = line.split('"').step_by(2).collect();
            if !(bare.contains("--") || bare.contains("..")) {
                depth += bare.matches('{').count() as i32 - bare.matches('}').count() as i32;
                continue;
            }
            // the token sits around the first `--`/`..`, spaced or not
            // (`A ||--o{B:v` is valid): 2 end chars, separator, 2 end chars
            let sep_at = match (line.find("--"), line.find("..")) {
                (Some(a), Some(b)) => a.min(b),
                (a, b) => a.or(b).unwrap_or(0),
            };
            let rel = (sep_at >= 2 && line.is_char_boundary(sep_at - 2))
                .then(|| line.get(sep_at - 2..sep_at + 4))
                .flatten()
                .filter(|t| {
                    LEFT.contains(&&t[..2])
                        && matches!(&t[2..4], "--" | "..")
                        && RIGHT.contains(&&t[4..])
                });
            let Some(tok) = rel else {
                return Err(gate("an ER relation the list may misprint", false));
            };
            let from = line[..sep_at - 2].trim();
            let (to, label) = line[sep_at + 4..].split_once(':').unwrap_or(("", ""));
            let (to, label) = (to.trim(), label.trim());
            // the label is ONE word or ONE quoted string: in `: places
            // order` mermaid labels `places` and draws an entity `order`
            // the list would drop (review #3n, 7)
            // (the list prints a quoted label verbatim, quotes and all)
            let ok = match label.strip_prefix('"') {
                Some(q) => q.strip_suffix('"').is_some_and(|t| !t.contains('"')),
                None => !label.is_empty() && !label.contains(char::is_whitespace),
            };
            let Some(label) = ok.then_some(label) else {
                return Err(gate("an ER relation the list may misprint", false));
            };
            if from.is_empty()
                || to.is_empty()
                || from.contains(char::is_whitespace)
                || to.contains(char::is_whitespace)
            {
                return Err(gate("an ER relation the list may misprint", false));
            }
            rels.push((from, tok, to, label));
        }
        if rels.len() != layout.edges.len() {
            return Err(gate("an ER relation the list may misprint", false));
        }
        for (e, (a, tok, b, label)) in layout.edges.iter().zip(&rels) {
            let sep = if matches!(e.style, mermaid_rs_renderer::ir::EdgeStyle::Dotted) {
                ".."
            } else {
                "--"
            };
            let printed = format!(
                "{}{}{}",
                er_card(e.start_decoration, true),
                sep,
                er_card(e.end_decoration, false)
            );
            let verb = e
                .label
                .as_ref()
                .map(|l| l.lines.join(" "))
                .unwrap_or_default();
            if e.from != *a || e.to != *b || printed != *tok || verb.trim() != label.trim() {
                return Err(gate("an ER relation the list may misprint", false));
            }
        }
    }
    let mut g = Grid::new(cols, rows);
    let cx = |x: f32| (x / SX).round() as i32;
    let cy = |y: f32| (y / SY).round() as i32;

    // visible (non-anchor) nodes, in stable id order. State dots ([*] start
    // and end markers) draw as a single glyph, so their footprint is that
    // one cell, not the 16 px circle's rounded rect - and the cell slides
    // a step clear of any box it rounded onto (a dot is a marker; moving
    // it half a cell is rounding's cost, eating a box wall is not)
    let mut nodes: Vec<(&str, Rect)> = layout
        .nodes
        .values()
        .filter(|n| !n.hidden)
        .map(|n| {
            let rect = Rect {
                x0: cx(n.x),
                y0: cy(n.y),
                x1: cx(n.x + n.width),
                y1: cy(n.y + n.height),
            };
            let cell = matches!(n.shape, NodeShape::Circle | NodeShape::DoubleCircle);
            (
                n.id.as_str(),
                if cell {
                    Rect {
                        x0: (rect.x0 + rect.x1) / 2,
                        y0: (rect.y0 + rect.y1) / 2,
                        x1: (rect.x0 + rect.x1) / 2,
                        y1: (rect.y0 + rect.y1) / 2,
                    }
                } else {
                    rect
                },
            )
        })
        .collect();
    let boxes: Vec<Rect> = layout
        .nodes
        .values()
        .filter(|n| !n.hidden && !matches!(n.shape, NodeShape::Circle | NodeShape::DoubleCircle))
        .map(|n| Rect {
            x0: cx(n.x),
            y0: cy(n.y),
            x1: cx(n.x + n.width),
            y1: cy(n.y + n.height),
        })
        .collect();
    let frame_lines: Vec<Rect> = layout.subgraphs.iter().filter_map(frame_rect).collect();
    let mut spiral_cands: Vec<(i32, i32, i32)> = Vec::with_capacity(49);
    for dx in -3i32..=3 {
        for dy in -3i32..=3 {
            let score = dx * dx * 4 + dy * dy * 4 + (4 - dy).min(4) + dx.abs();
            spiral_cands.push((score, dx, dy));
        }
    }
    spiral_cands.sort_unstable();
    let innermost_frame = |x: i32, y: i32| -> Option<usize> {
        frame_lines
            .iter()
            .enumerate()
            .filter(|(_, f)| f.has(x, y))
            .min_by_key(|(_, f)| (f.x1 - f.x0).saturating_mul(f.y1 - f.y0))
            .map(|(i, _)| i)
    };
    for (id, r) in &mut nodes {
        if !matches!(
            layout.nodes[*id].shape,
            NodeShape::Circle | NodeShape::DoubleCircle
        ) {
            continue;
        }
        let home_frame = innermost_frame(r.x0, r.y0);
        let mut moved = false;
        for &(_, dx, dy) in &spiral_cands {
            let cand = Rect {
                x0: r.x0 + dx,
                y0: r.y0 + dy,
                x1: r.x1 + dx,
                y1: r.y1 + dy,
            };
            if cand.x0 < 1 || cand.y0 < 0 || cand.x0 >= cols as i32 - 1 || cand.y0 >= rows as i32 {
                continue;
            }
            if boxes.iter().any(|b| b.has(cand.x0, cand.y0)) {
                continue;
            }
            if [(1, 0), (-1, 0), (0, 1), (0, -1)]
                .iter()
                .any(|(nx, ny)| boxes.iter().any(|b| b.has(cand.x0 + nx, cand.y0 + ny)))
            {
                continue;
            }
            let on_frame = frame_lines.iter().any(|f| {
                ((cand.y0 == f.y0 || cand.y0 == f.y1) && (f.x0..=f.x1).contains(&cand.x0))
                    || ((cand.x0 == f.x0 || cand.x0 == f.x1) && (f.y0..=f.y1).contains(&cand.y0))
            });
            if on_frame {
                continue;
            }
            if innermost_frame(cand.x0, cand.y0) != home_frame {
                continue;
            }
            *r = cand;
            moved = true;
            break;
        }
        if !moved {
            return Err(gate("no free cell for a state dot", true));
        }
    }
    if nodes.is_empty() || nodes.len() > MAX_NODES {
        return Err(gate("no visible nodes or too many of them", false));
    }
    // cell rounding fusing two boxes means px space was never there: refuse,
    // do not move geometry (moving it can fake subgraph membership)
    for i in 0..nodes.len() {
        for j in i + 1..nodes.len() {
            let (a, b) = (nodes[i].1, nodes[j].1);
            if a.x0 <= b.x1 && b.x0 <= a.x1 && a.y0 <= b.y1 && b.y0 <= a.y1 {
                return Err(gate("boxes share cells", true));
            }
        }
    }
    let node_at = |x: i32, y: i32| nodes.iter().position(|(_, r)| r.has(x, y));

    // everything the reader must still find after every later write: checked
    // one final time before emit, because a label eaten in passing is a lie
    let mut placed: Vec<(i32, i32, &str)> = Vec::new();

    // 1. subgraph frames under everything, rounded inward
    let mut frames: Vec<Rect> = Vec::new();
    for sg in &layout.subgraphs {
        let title = sg.label.trim();
        let Some(f) = frame_rect(sg) else {
            // skipping a small frame silently drops its title and membership
            return Err(gate("subgraph frame too small to draw", true));
        };
        // two frames whose walls share cells read as ONE frame: nested
        // subgraphs given the same rect drew one frame where the source
        // wrote two (review #3m, 1)
        let on_wall = |r: &Rect, x: i32, y: i32| {
            ((x == r.x0 || x == r.x1) && (r.y0..=r.y1).contains(&y))
                || ((y == r.y0 || y == r.y1) && (r.x0..=r.x1).contains(&x))
        };
        let shares = |prev: &Rect| {
            (f.x0..=f.x1).any(|x| on_wall(prev, x, f.y0) || on_wall(prev, x, f.y1))
                || (f.y0..=f.y1).any(|y| on_wall(prev, f.x0, y) || on_wall(prev, f.x1, y))
        };
        if frames.iter().any(shares) {
            return Err(gate("two frames drawn on one wall", true));
        }
        if !title.is_empty() && !printable(title) {
            return Err(gate("subgraph title has control characters", false));
        }
        // a box border landing on the frame line fuses them: the reader
        // cannot tell membership apart from adjacency
        for (_, r) in &nodes {
            let xover = r.x0 <= f.x1 && f.x0 <= r.x1;
            let yover = r.y0 <= f.y1 && f.y0 <= r.y1;
            // equality OR span: a box whose rows straddle a frame line fuses
            // with it just as surely as one that merely touches it
            let on_h = xover && ((r.y0..=r.y1).contains(&f.y0) || (r.y0..=r.y1).contains(&f.y1));
            let on_v = yover && ((r.x0..=r.x1).contains(&f.x0) || (r.x0..=r.x1).contains(&f.x1));
            if on_h || on_v {
                return Err(gate("box border fuses with frame line", true));
            }
        }
        let (tl, tr, bl, br, h, v) = corners(plain);
        for x in f.x0 + 1..f.x1 {
            g.put(x, f.y0, h, FRAME);
            g.put(x, f.y1, h, FRAME);
        }
        for y in f.y0 + 1..f.y1 {
            g.put(f.x0, y, v, FRAME);
            g.put(f.x1, y, v, FRAME);
        }
        g.put(f.x0, f.y0, tl, FRAME);
        g.put(f.x1, f.y0, tr, FRAME);
        g.put(f.x0, f.y1, bl, FRAME);
        g.put(f.x1, f.y1, br, FRAME);
        if !title.is_empty() {
            // titles are find-targets: they get text priority (edges and
            // node boxes must not run over them) + the survival check
            if visible_width(title) + 4 > (f.x1 - f.x0) as usize {
                return Err(gate("subgraph title does not fit", true));
            }
            g.text(f.x0 + 2, f.y0, title, TEXT);
            placed.push((f.x0 + 2, f.y0, title));
        }
        frames.push(f);
    }

    // state composites own a hidden anchor node inside their subgraph
    // frame, and transitions attach to it. Half-drawing the connection
    // would misstate which boxes link; the honest endpoint is the FRAME -
    // the members live inside it, and an arrowhead at a phantom dot would
    // be worse than one at the wall
    let mut anchors: Vec<(&str, usize)> = Vec::new(); // hidden member id -> frame
    for (fi, sg) in layout.subgraphs.iter().enumerate() {
        for m in &sg.nodes {
            if layout.nodes.get(m).is_some_and(|n| n.hidden) {
                anchors.push((m.as_str(), fi));
            }
        }
    }
    // a state composite's own pseudo-node points at its frame but is not
    // listed among the frame's members: it anchors edges (Running ->
    // Working) at the frame, exactly like a member would
    for n in layout.nodes.values() {
        if n.hidden
            && n.anchor_subgraph.is_some()
            && !anchors.iter().any(|(m, _)| *m == n.id.as_str())
        {
            if let Some(fi) = n.anchor_subgraph {
                if fi < frames.len() {
                    anchors.push((n.id.as_str(), fi));
                }
            }
        }
    }

    // an endpoint is a visible box (index < nodes) or an anchor's frame;
    // both answer "does this cell belong to the endpoint". For plain boxes
    // this is the exact old index comparison: cell rounding never fuses
    // two boxes (the overlap gate refuses first), so flowchart art is
    // unchanged
    // which cells the state dots actually draw in (their 1-cell rects):
    // the engine's polyline still aims at the px circle centre, so edge
    // endpoints must be re-aimed at the cell the reader will find
    let dot_at: Vec<Option<(i32, i32)>> = nodes
        .iter()
        .map(|(id, r)| {
            matches!(
                layout.nodes[*id].shape,
                NodeShape::Circle | NodeShape::DoubleCircle
            )
            .then_some((r.x0, r.y0))
        })
        .collect();
    // the wall ring of a box is one cell thick: a staircase rounding may
    // graze it (and the invisible cell behind it, NODE out-ranks EDGE), but
    // a route cell inside the ring is a spur the source never drew
    let end_strict = |t: usize, x: i32, y: i32| -> bool {
        if t < nodes.len() {
            nodes[t].1.x0 < x && x < nodes[t].1.x1 && nodes[t].1.y0 < y && y < nodes[t].1.y1
        } else {
            anchors
                .get(t - nodes.len())
                .and_then(|&(_, fi)| frames.get(fi))
                .is_some_and(|f| f.x0 < x && x < f.x1 && f.y0 < y && y < f.y1)
        }
    };
    let end_has = |t: usize, x: i32, y: i32| -> bool {
        if t < nodes.len() {
            nodes[t].1.has(x, y)
        } else {
            anchors
                .get(t - nodes.len())
                .and_then(|&(_, fi)| frames.get(fi))
                .is_some_and(|f| f.has(x, y))
        }
    };

    // 2. edges: polyline -> 4-connected cell walk, gated, then drawn
    let mut drawn: Vec<EdgeRec> = Vec::new();
    for (ei, e) in layout.edges.iter().enumerate() {
        let id = ei as i16;
        let edge_node = |nid: &str| -> Option<usize> {
            nodes.iter().position(|(n, _)| *n == nid).or_else(|| {
                anchors
                    .iter()
                    .position(|(a, _)| *a == nid)
                    .map(|p| nodes.len() + p)
            })
        };
        let (Some(from), Some(to)) = (edge_node(&e.from), edge_node(&e.to)) else {
            // an edge to a node this art does not model at all: drawing
            // half the connection would misrepresent which boxes are linked

            return Err(gate("edge touches an unmodelled node", false));
        };
        // start/end labels are edge syntax we would silently drop
        for lb in [e.start_label.as_ref(), e.end_label.as_ref()]
            .into_iter()
            .flatten()
        {
            if lb.lines.iter().any(|l| !l.trim().is_empty()) {
                return Err(gate("start/end edge labels are dropped syntax", false));
            }
        }
        if e.points.len() < 2 {
            return Err(gate("edge without a route", false));
        }
        let mut pts: Vec<(f32, f32)> = e.points.clone();
        if let Some((x, y)) = dot_at.get(from).copied().flatten() {
            *pts.first_mut().unwrap() = (x as f32 * SX, y as f32 * SY);
        }
        if let Some((x, y)) = dot_at.get(to).copied().flatten() {
            *pts.last_mut().unwrap() = (x as f32 * SX, y as f32 * SY);
        }
        let cells = walk(&pts);
        if cells.len() < 2 {
            return Err(gate("edge route collapses to one cell", true));
        }
        // direction bits of this route at each of its cells
        let mut dirs: HashMap<(i32, i32), u8> = HashMap::new();
        for i in 0..cells.len() {
            let mut m = 0;
            if i > 0 {
                m |= towards(cells[i], cells[i - 1]);
            }
            if i + 1 < cells.len() {
                m |= towards(cells[i], cells[i + 1]);
            }
            *dirs.entry(cells[i]).or_insert(0) |= m;
        }
        for &(x, y) in &cells {
            // a cell inside a box that is not one of this edge's endpoints
            // (endpoint cells survive anyway: nodes paint over them)
            if node_at(x, y).is_some() && !end_has(from, x, y) && !end_has(to, x, y) {
                return Err(gate("edge routed through a foreign box", true));
            }
        }
        // a route may leave its source box once and enter its target box
        // once: the staircase clipping back through either endpoint draws
        // a spur that exists in no source (review #3, B9)
        let mut left_end = false;
        for &(x, y) in &cells {
            let mine = end_has(from, x, y) || end_has(to, x, y);
            if !mine {
                left_end = true;
            } else if left_end && end_strict(from, x, y) && from != to {
                return Err(gate("route bounces back into its source box", true));
            }
        }
        let mut reentries = 0;
        let mut prev_in_to = false;
        if from != to {
            // (a self route starts and ends on one box: there it is normal)
            for &(x, y) in &cells {
                let in_to = end_strict(to, x, y);
                if in_to && !prev_in_to {
                    reentries += 1;
                }
                prev_in_to = in_to;
            }
            if reentries > 1 {
                return Err(gate("route bounces back into its target box", true));
            }
        }
        // frame riders: the route runs along a frame line (rounding fused
        // parallel lanes onto it). Perpendicular and staircase crossings have
        // no run longer than 2 steps on any one line; riding a corridor one
        // cell off a BOX border is faithful (the SVG shows the same) and not
        // gated — on a FRAME line it erases the membership information
        let riders = frame_riders(&cells, &frames);
        if riders > 0 {
            return Err(gate("edge rides a subgraph frame", true));
        }
        // cross-edge contact: sharing a cell is honest when the routes share
        // an endpoint (they converge at it anyway) or cross as two straight
        // lines (┼ reads correctly); anything else merges two connections
        // into one shape that exists in no source file
        for prev in &drawn {
            // two edges between the SAME pair of boxes must each show a
            // stroke of their own: a route that lies wholly on the other's
            // cells (outside the boxes) draws two edges as one arrow, or
            // leaves a floating head with no line (review #3f, 1)
            if (prev.from == from && prev.to == to) || (prev.from == to && prev.to == from) {
                let off_ends = |c: &(i32, i32)| !(end_has(from, c.0, c.1) || end_has(to, c.0, c.1));
                let mine_own = cells.iter().any(|c| off_ends(c) && !prev.cells.contains(c));
                let theirs_own = prev.cells.iter().any(|c| off_ends(c) && !cells.contains(c));
                if !mine_own || !theirs_own {
                    return Err(gate("two parallel edges drawn as one", true));
                }
            }
            // shared role, not just a shared node: A-->B and B-->A converge
            // at both ends yet read as two arrows, so only same-role pairs
            // (both leaving A / both entering B) may merge freely
            let shares = prev.from == from || prev.to == to;
            let shared: Vec<(i32, i32)> = cells
                .iter()
                .filter(|c| prev.cells.contains(c))
                .copied()
                .collect();
            if shared.is_empty() {
                continue;
            }
            // a later route running through an earlier route's arrowhead
            // erases where that arrow ends, unless both share the head's role
            let hits_head = shared.iter().any(|c| match prev.heads.get(c) {
                Some(roles) => {
                    (roles & 1 != 0 && prev.from != from) || (roles & 2 != 0 && prev.to != to)
                }
                None => false,
            });
            if hits_head {
                return Err(gate("route runs through a foreign arrowhead", true));
            }
            if shares {
                let turn_turn = shared.iter().any(|c| {
                    let mine = dirs.get(c).copied().unwrap_or(0);
                    let theirs = prev.dirs.get(c).copied().unwrap_or(0);
                    let sns = |m: u8| m != 0 && m & !M_NS == 0;
                    let sew = |m: u8| m != 0 && m & !M_EW == 0;
                    mine | theirs == M_ALL
                        && !((sns(mine) && sew(theirs)) || (sew(mine) && sns(theirs)))
                });
                if turn_turn {
                    return Err(gate("two routes merge into a shape no source draws", true));
                }
                // the same swap stretched over a run of shared cells away
                // from the shared box (`┬─┴`, `┤`..`├`): each route turns
                // between where it joins the run and where it leaves, so the
                // straight reading hands each tail to the other route and
                // its label with it (review #3r)
                let same_pair = prev.from == from && prev.to == to;
                let at_end = |c: &(i32, i32)| {
                    (prev.from == from && end_has(from, c.0, c.1))
                        || (prev.to == to && end_has(to, c.0, c.1))
                };
                let near_end = |c: &(i32, i32)| {
                    [(0, 0), (1, 0), (-1, 0), (0, 1), (0, -1)]
                        .iter()
                        .any(|d| at_end(&(c.0 + d.0, c.1 + d.1)))
                };
                let mut seen: HashSet<(i32, i32)> = HashSet::new();
                for &c0 in &shared {
                    if same_pair || seen.contains(&c0) {
                        continue;
                    }
                    let mut run = vec![c0];
                    seen.insert(c0);
                    let mut k = 0;
                    while k < run.len() {
                        let (x, y) = run[k];
                        for n in [(x + 1, y), (x - 1, y), (x, y + 1), (x, y - 1)] {
                            if prev.cells.contains(&n) && cells.contains(&n) && seen.insert(n) {
                                run.push(n);
                            }
                        }
                        k += 1;
                    }
                    if run.len() < 2 || run.iter().any(near_end) {
                        continue;
                    }
                    // the arms each route sticks out of the run: two
                    // opposite arms = it crosses straight, anything else
                    // = it turns inside the run. Opposite arms on two
                    // different lines are a jog (`┤`..`┴`, `┬─┤`), not a
                    // straight line: every run cell must lie on that one
                    // line too (review #3s)
                    let straight = |d: &HashMap<(i32, i32), u8>| {
                        let mut outs: Vec<u8> = Vec::new();
                        for &(x, y) in &run {
                            let m = d.get(&(x, y)).copied().unwrap_or(0);
                            for (bit, n) in [
                                (M_N, (x, y - 1)),
                                (M_E, (x + 1, y)),
                                (M_S, (x, y + 1)),
                                (M_W, (x - 1, y)),
                            ] {
                                if m & bit != 0 && !run.contains(&n) {
                                    outs.push(bit);
                                }
                            }
                        }
                        outs.len() == 2
                            && (outs[0] | outs[1] == M_NS || outs[0] | outs[1] == M_EW)
                            && run
                                .iter()
                                .all(|c| d.get(c).copied() == Some(outs[0] | outs[1]))
                    };
                    if !straight(&dirs) && !straight(&prev.dirs) {
                        return Err(gate("two routes merge into a shape no source draws", true));
                    }
                }
            }
            if !shares {
                let cross = shared.iter().all(|c| {
                    let mine = dirs.get(c).copied().unwrap_or(0);
                    let theirs = prev.dirs.get(c).copied().unwrap_or(0);
                    let straight_ns = |m: u8| m != 0 && m & !M_NS == 0;
                    let straight_ew = |m: u8| m != 0 && m & !M_EW == 0;
                    (straight_ns(mine) && straight_ew(theirs))
                        || (straight_ew(mine) && straight_ns(theirs))
                });
                if !cross {
                    return Err(gate("two routes merge into a shape no source draws", true));
                }
            }
            // stacked (parallel, same direction) beyond a few cells: spaghetti
            let inside_ends = |c: &(i32, i32)| {
                end_has(from, c.0, c.1)
                    || end_has(to, c.0, c.1)
                    || end_has(prev.from, c.0, c.1)
                    || end_has(prev.to, c.0, c.1)
            };
            if shared.iter().filter(|c| !inside_ends(c)).count() > MAX_SHARED_CELLS {
                return Err(gate("two routes stacked on each other", true));
            }
        }

        // draw
        for i in 0..cells.len() {
            g.put_edge(cells[i].0, cells[i].1, dirs[&cells[i]], id);
        }
        drawn.push(EdgeRec {
            cells: cells.iter().copied().collect(),
            dirs,
            heads: HashMap::new(),
            from,
            to,
        });

        // arrowheads: the last/first cell outside both endpoint boxes, and it
        // must actually touch the box it points at (no dangling arrows)
        let outside = |i: usize| {
            let (x, y) = cells[i];
            !end_has(from, x, y) && !end_has(to, x, y)
        };
        let mut heads: Vec<(usize, bool)> = Vec::new(); // (cell, is_start)
        if e.arrow_end {
            match (0..cells.len()).rev().find(|&i| outside(i)) {
                Some(i) => heads.push((i, false)),
                None => {
                    return Err(gate("no room for the end arrowhead", true));
                }
            }
        }
        if e.arrow_start {
            match (0..cells.len()).find(|&i| outside(i)) {
                Some(i) => heads.push((i, true)),
                None => return Err(gate("no room for the start arrowhead", true)),
            }
        }
        for (i, start) in heads {
            let (hx, hy) = cells[i];
            // aim at the endpoint box itself, not at where the line came
            // from: on a staircase the arrival step can be sideways while
            // the box sits straight below, and the glyph must point at the
            // connection the reader will trace
            let target = if start { from } else { to };
            let aim = [(hx + 1, hy), (hx - 1, hy), (hx, hy + 1), (hx, hy - 1)]
                .into_iter()
                .find(|(x, y)| end_has(target, *x, *y));
            let Some(aim) = aim else {
                return Err(gate("arrowhead dangles free of its box", true));
            };
            // a head stamped on another route's line invents an endpoint
            // there unless that route shares this head's role
            for prev in &drawn {
                let same_role = if start {
                    prev.from == from
                } else {
                    prev.to == to
                };
                if prev.cells.contains(&(hx, hy)) && !same_role {
                    return Err(gate("arrowhead stamped on a foreign line", true));
                }
                // two edges between the same boxes showing ONE head read
                // as one edge (review #3f fuzz6b)
                let same_pair =
                    (prev.from == from && prev.to == to) || (prev.from == to && prev.to == from);
                if same_pair && prev.heads.contains_key(&(hx, hy)) {
                    return Err(gate("two arrowheads land on one cell", true));
                }
            }
            let dec = if start {
                &e.start_decoration
            } else {
                &e.end_decoration
            };
            let glyph = match dec {
                Some(EdgeDecoration::Circle) => 'o',
                Some(EdgeDecoration::Cross) => 'x',
                Some(EdgeDecoration::Diamond) => diamond(plain),
                Some(EdgeDecoration::DiamondFilled) => diamond_filled(plain),
                Some(_) => return Err(gate("crow's foot etc. is not flowchart art", false)),
                // direction from the drawn cells, not px: the glyph points
                // where the reader can see the line going — into the box
                None => head_between((hx, hy), aim, plain),
            };
            g.put(hx, hy, glyph, TEXT);
            *drawn.last_mut().unwrap().heads.entry((hx, hy)).or_default() |=
                if start { 1 } else { 2 };
        }
    }

    // a `┼` reads as two straight lines (see the cross-edge loop), so one
    // that three routes build without a straight pair - a stem splitting
    // left, right and on (`◄─┼►`) - draws a line between the two side
    // boxes that no source wrote (review #3r)
    // (an arrowhead cell shows the head, not the junction)
    let mut meet: HashMap<(i32, i32), (u8, bool, bool, usize)> = HashMap::new();
    for d in &drawn {
        for (c, &m) in &d.dirs {
            let e = meet.entry(*c).or_default();
            e.0 |= m;
            e.1 |= m == M_NS;
            e.2 |= m == M_EW;
            e.3 += 1;
        }
    }
    let head_cell = |c: &(i32, i32)| drawn.iter().any(|d| d.heads.contains_key(c));
    if meet.iter().any(|(c, e)| {
        e.0 == M_ALL && e.3 >= 2 && !(e.1 && e.2) && node_at(c.0, c.1).is_none() && !head_cell(c)
    }) {
        return Err(gate("two routes merge into a shape no source draws", true));
    }

    // 3. nodes: opaque boxes, centered multi-line labels (never ellipsized)
    for (id, r) in &nodes {
        let n = layout
            .nodes
            .get(*id)
            .ok_or_else(|| gate("node vanished mid-raster", false))?;
        // defensive: any TEXT cell under this box (a title, a stray head)
        // would be erased here, and no gate promised it survives
        let cuts_text = (r.y0..=r.y1)
            .flat_map(|y| (r.x0..=r.x1).map(move |x| (x, y)))
            .any(|(x, y)| g.get(x, y).is_some_and(|c| c.owner == TEXT));
        if cuts_text {
            return Err(gate("node box would erase existing text", true));
        }
        let (w, h) = (r.x1 - r.x0, r.y1 - r.y0);
        if matches!(n.shape, NodeShape::Circle | NodeShape::DoubleCircle) {
            // state start/end pseudo-states: one dot, no box (a frame
            // around a dot at cell scale reads as a state box, which is a
            // lie); the dot carries the meaning and no text to preserve
            let glyph = match n.shape {
                NodeShape::Circle => {
                    if plain {
                        'o'
                    } else {
                        '\u{25cf}'
                    }
                }
                _ => {
                    if plain {
                        '@'
                    } else {
                        '\u{25c9}'
                    }
                }
            };
            g.put((r.x0 + r.x1) / 2, (r.y0 + r.y1) / 2, glyph, NODE);
            continue;
        }
        if w < 4 || h < 2 {
            return Err(gate("a box this thin cannot hold its label honestly", true));
        }
        let corners = shape_corners(n.shape, plain);
        put_label_box(
            &mut g,
            *r,
            &n.label.lines,
            corners,
            &mut placed,
            matches!(layout.kind, DiagramKind::Er),
        )?;
    }

    // 4. edge labels: centered on the engine's anchor; the window may cover
    // empty cells or this edge's own line, nothing else (a label sitting on
    // a stranger's line belongs to it visually); one row up/down is allowed
    for (ei, e) in layout.edges.iter().enumerate() {
        let lb = match &e.label {
            Some(lb) if lb.lines.iter().any(|l| !l.trim().is_empty()) => lb,
            _ => continue,
        };
        if lb.lines.iter().any(|l| !printable(l)) {
            return Err(gate(
                "edge label has control or zero-width characters",
                false,
            ));
        }
        let (ax, ay) = e
            .label_anchor
            .ok_or_else(|| gate("edge label without an anchor", false))?;
        let own = ei as i16;
        let w = lb.lines.iter().map(|l| visible_width(l)).max().unwrap_or(0);
        // a candidate window is free when nothing drawn is covered and
        // the border columns keep their air: two labels touching read as
        // one word ("pausedispatch" is not two labels). Frame walls are
        // never a backdrop: a label eating a wall cell breaks the wall
        // open like a door the source never drew (B8a); ASCII words may
        // not touch either way (B8b), CJK contact is fine as a fallback
        let clear_at = |x: i32, y: i32, require_gap: bool| -> bool {
            if !(g.inside(x, y) && g.inside(x + w as i32 - 1, y + lb.lines.len() as i32 - 1)) {
                return false;
            }
            for r in 0..lb.lines.len() as i32 {
                for xx in x - 1..=x + w as i32 {
                    let Some(c) = g.get(xx, y + r) else {
                        return false;
                    };
                    if xx == x - 1 || xx == x + w as i32 {
                        if c.owner == TEXT {
                            let ours = if xx == x - 1 {
                                lb.lines[r as usize].trim_start().chars().next()
                            } else {
                                lb.lines[r as usize].trim_end().chars().next_back()
                            };
                            let fuses = c.ch.is_ascii_alphanumeric()
                                && ours.is_some_and(|o| o.is_ascii_alphanumeric());
                            if require_gap || fuses {
                                return false;
                            }
                        }
                        continue;
                    }
                    // the interior admits bare air and the label's own
                    // route (the SVG label punches its line); walls,
                    // boxes, other routes and other words may not (B8a)
                    if !(c.owner == EMPTY || (c.owner == EDGE && c.edge == own)) {
                        return false;
                    }
                }
            }
            true
        };
        // attribution gate (review #3b, 8): a floated label must stay
        // the nearest thing to its OWN route - no foreign route cell
        // or box/dot rect may sit closer - and some own route cell
        // must reach the window without crossing a frame wall, so a
        // label cannot wander across a boundary and caption the
        // wrong arrow (or an unlabelled dot beside it)
        let h = lb.lines.len() as i32;
        let dwin = |x: i32, y: i32, px: i32, py: i32| -> i32 {
            (x - px).max(0).max(px - (x + w as i32 - 1)) + (y - py).max(0).max(py - (y + h - 1))
        };
        let foreign: Vec<(i32, i32)> = drawn
            .iter()
            .enumerate()
            .filter(|(j, _)| *j != ei)
            .flat_map(|(_, d)| d.cells.iter().copied())
            .collect();
        let foreign_rects: Vec<(i32, i32, i32, i32)> = nodes
            .iter()
            .filter(|(id, _)| **id != e.from && **id != e.to)
            .map(|(_, r)| (r.x0, r.y0, r.x1, r.y1))
            .collect();
        let honest = |x: i32, y: i32| -> bool {
            let drect = |x: i32, y: i32, rx0: i32, ry0: i32, rx1: i32, ry1: i32| -> i32 {
                (x - rx1).max(0).max(rx0 - (x + w as i32 - 1))
                    + (y - ry1).max(0).max(ry0 - (y + h - 1))
            };
            let d_own = drawn[ei]
                .cells
                .iter()
                .map(|&(rx, ry)| dwin(x, y, rx, ry))
                .min()
                .unwrap_or(i32::MAX);
            let d_foreign = foreign
                .iter()
                .map(|&(fx, fy)| dwin(x, y, fx, fy))
                .chain(
                    foreign_rects
                        .iter()
                        .map(|r| drect(x, y, r.0, r.1, r.2, r.3)),
                )
                .min()
                .unwrap_or(i32::MAX);
            // strictly nearer to its own route than to anything foreign:
            // a tie reads as belonging to whichever thing the eye meets
            // first, and the eye does not consult our ledger (B8 tie)
            if d_foreign <= d_own {
                return false;
            }
            drawn[ei].cells.iter().any(|&(rx, ry)| {
                // no wall row or column may lie strictly between this
                // own route cell and the window: a label that crosses a
                // boundary could caption what lives in the next box
                // (review #3b, 8)
                let (wy1, wx1) = (y + h - 1, x + w as i32 - 1);
                let between = |q: i32, lo: i32, hi: i32| q > lo && q < hi;
                frames.iter().all(|f| {
                    let row_shut = (ry < y && [f.y0, f.y1].iter().any(|&q| between(q, ry, y)))
                        || (ry > wy1 && [f.y0, f.y1].iter().any(|&q| between(q, wy1, ry)));
                    let col_shut = (rx < x && [f.x0, f.x1].iter().any(|&q| between(q, rx, x)))
                        || (rx > wx1 && [f.x0, f.x1].iter().any(|&q| between(q, wx1, rx)));
                    !row_shut && !col_shut
                })
            })
        };
        let mut spot = None;
        // the SVG label hangs loosely near its line's anchor: a few rows
        // up or down all still read as belonging to it; more than that
        // would name a different line, so the search stops at two. A gap
        // from neighbouring labels comes first; sharing a border with a
        // word is ugly, refusing the diagram is worse
        'anchor: for (require_gap, dy) in [true, false]
            .into_iter()
            .flat_map(|gap| [0i32, -1, 1, -2, 2].map(move |dy| (gap, dy)))
        {
            // SVG hangs labels beside their line, not dead centre; when
            // the centre sits on a foreign vertical, drift sideways
            for dx in [0i32, -1, 1, -2, 2, -3, 3, -4, 4] {
                let y = cy(ay) + dy - (lb.lines.len() as i32 - 1) / 2;
                let x = cx(ax) + dx - w as i32 / 2;
                if clear_at(x, y, require_gap) && honest(x, y) {
                    spot = Some((x, y));
                    break 'anchor;
                }
            }
        }
        if spot.is_none() {
            // last resort: float beside the drawn route. The SVG anchor
            // can round inside a composite's boxes while the line runs
            // free outside; one step off the polyline still names this
            // route and no other, while a refusal drops the whole diagram
            let (axc, ayc) = (cx(ax), cy(ay));
            let mut spots: Vec<(i32, i32, i32)> = Vec::new();
            for &(rx, ry) in &drawn[ei].cells {
                for dy in [-1i32, 0, 1] {
                    // window by its left edge: a label may end beside the
                    // route, not only centre on it (own route cells are
                    // legal backdrop, the SVG label punches its own line)
                    for dx in -(w as i32)..=3 {
                        let (x, y) = (rx + dx, ry + dy);
                        let d = (x + w as i32 / 2 - axc).abs() + (y - ayc).abs();
                        spots.push((d, x, y));
                    }
                }
            }
            spots.sort_unstable();
            spots.dedup_by(|a, b| a.1 == b.1 && a.2 == b.2);
            // Bound fallback search work on the UI thread (nearest candidates first).
            spots.truncate(256);
            'route: for require_gap in [true, false] {
                for &(_, x, y) in &spots {
                    if clear_at(x, y, require_gap) && honest(x, y) {
                        spot = Some((x, y));
                        break 'route;
                    }
                }
            }
        }
        if let Some((x, y)) = spot {
            for (i, line) in lb.lines.iter().enumerate() {
                let pad = (w - visible_width(line)) as i32 / 2;
                g.text(x + pad, y + i as i32, line, TEXT);
                if !line.trim().is_empty() {
                    placed.push((x + pad, y + i as i32, line));
                }
            }
        } else {
            return Err(gate("no free row for an edge label", true));
        }
    }

    // two heads of DIFFERENT edges touching back to back (`◄►`, `▲` over
    // `▼`) read as one double-headed connector between the two far boxes
    // (review #3p minor, the mermaid.live default example at 60 cols)
    let head_at: Vec<((i32, i32), usize)> = drawn
        .iter()
        .enumerate()
        .flat_map(|(i, d)| d.heads.keys().map(move |c| (*c, i)))
        .collect();
    let glyph = |c: (i32, i32)| g.get(c.0, c.1).map(|c| c.ch).unwrap_or(' ');
    let (hl, hr) = if plain {
        ('<', '>')
    } else {
        ('\u{25c4}', '\u{25ba}')
    };
    let (hu, hd) = if plain {
        ('^', 'v')
    } else {
        ('\u{25b2}', '\u{25bc}')
    };
    for &((x, y), i) in &head_at {
        let back_to_back = head_at.iter().any(|&((x2, y2), j)| {
            j != i
                && ((y2 == y && x2 == x + 1 && glyph((x, y)) == hl && glyph((x2, y2)) == hr)
                    || (x2 == x && y2 == y + 1 && glyph((x, y)) == hu && glyph((x2, y2)) == hd))
        });
        if back_to_back {
            return Err(gate("two arrowheads read as one double-headed line", true));
        }
    }

    // 5. survival check: every label and title must still be intact
    check_survival(&g, &placed)?;

    let mut out = emit(g, plain)?;

    // 6. ER: cardinality lives in decorations the SVG paints as endpoint
    // markers; placing glyphs at cell scale on arbitrary routes would
    // misstate their meaning, so the pairs are spelled out as a list under
    // the art (loss-free: notation + both entities + verb)
    if kind == DiagramKind::Er {
        out.push(String::new());
        out.push("Relationships:".to_string());
        for e in &layout.edges {
            let name = |id: &str| -> String {
                layout
                    .nodes
                    .get(id)
                    .and_then(|n| n.label.lines.first())
                    .map(|l| l.trim().to_string())
                    .filter(|l| !l.is_empty() && l != "---")
                    .unwrap_or_else(|| id.to_string())
            };
            let sep = if matches!(e.style, mermaid_rs_renderer::ir::EdgeStyle::Dotted) {
                ".."
            } else {
                "--"
            };
            let verb = e
                .label
                .as_ref()
                .map(|l| l.lines.join(" "))
                .unwrap_or_default()
                .trim()
                .to_string();
            let line = format!(
                "  {}  {}{}{}  {}{}",
                name(&e.from),
                er_card(e.start_decoration, true),
                sep,
                er_card(e.end_decoration, false),
                name(&e.to),
                if verb.is_empty() {
                    String::new()
                } else {
                    format!("   {verb}")
                }
            );
            // the list hangs under the picture, not inside it: the
            // terminal (win) is the wall it must clear, not the grid
            if visible_width(&line) > win {
                return Err(gate("a relationship line is too wide", false));
            }
            out.push(line);
        }
    }
    Ok(out)
}

/// crow's foot notation in ASCII, mirrored for the start side
fn er_card(dec: Option<EdgeDecoration>, start: bool) -> &'static str {
    match dec {
        Some(EdgeDecoration::CrowsFootOne) => "||",
        Some(EdgeDecoration::CrowsFootZeroOne) => {
            if start {
                "|o"
            } else {
                "o|"
            }
        }
        Some(EdgeDecoration::CrowsFootMany) => {
            if start {
                "}|"
            } else {
                "|{"
            }
        }
        // the start side mirrors the end side: reverse and swap brace dirs
        Some(EdgeDecoration::CrowsFootZeroMany) => {
            if start {
                "}o"
            } else {
                "o{"
            }
        }
        _ => "-", // undecorated link: the line alone carries it
    }
}

/// walk a polyline of px points as a 4-connected staircase of cells
fn walk(pts: &[(f32, f32)]) -> Vec<(i32, i32)> {
    let c = |p: (f32, f32)| ((p.0 / SX).round() as i32, (p.1 / SY).round() as i32);
    let mut out = vec![c(pts[0])];
    for seg in pts.windows(2) {
        let (mut x, mut y) = *out.last().unwrap();
        let (tx, ty) = c(seg[1]);
        let (dx, dy) = (tx - x, ty - y);
        let (adx, ady) = (dx.abs(), dy.abs());
        let (sx, sy) = (dx.signum(), dy.signum());
        // Bresenham, 4-connected: when the error term fires, step onto the
        // intermediate cell first or the path cuts a diagonal the terminal
        // cannot draw and the junction glyphs lose their neighbor
        if adx >= ady {
            let mut err = 0i32;
            for _ in 0..adx {
                x += sx;
                err += ady;
                if 2 * err >= adx {
                    out.push((x, y));
                    y += sy;
                    err -= adx;
                }
                out.push((x, y));
            }
        } else {
            let mut err = 0i32;
            for _ in 0..ady {
                y += sy;
                err += adx;
                if 2 * err >= ady {
                    out.push((x, y));
                    x += sx;
                    err -= ady;
                }
                out.push((x, y));
            }
        }
    }
    // consecutive duplicates (rounded equal points) are noise
    out.dedup();
    out
}

fn towards(from: (i32, i32), to: (i32, i32)) -> u8 {
    match (to.0 - from.0, to.1 - from.1) {
        (1, _) => M_E,
        (-1, _) => M_W,
        (_, 1) => M_S,
        _ => M_N,
    }
}

/// glyph for a line cell from its N/E/S/W mask; arrowheads are text cells and
/// connect via their neighbor's mask, so masks need no diagonal cases
fn glyph(mask: u8, plain: bool) -> char {
    // single-bit masks point at an arrowhead or one-cell stub, not a line end
    if plain {
        return match mask {
            M_N | M_S | M_NS => '|',
            M_E | M_W | M_EW => '-',
            _ => '+',
        };
    }
    match mask {
        M_N | M_S | M_NS => '│',
        M_E | M_W | M_EW => '─',
        M_NE => '└',
        M_NW => '┘',
        M_SE => '┌',
        M_SW => '┐',
        M_NES => '├',
        M_NSW => '┤',
        M_NEW => '┴',
        M_ESW => '┬',
        M_ALL => '┼',
        _ => '─',
    }
}

/// the head glyph from the two cells the reader can actually see: the head
/// points where the line came from says it is going
fn head_between(from: (i32, i32), to: (i32, i32), plain: bool) -> char {
    let (dx, dy) = (to.0 - from.0, to.1 - from.1);
    if dx.abs() >= dy.abs() {
        if dx >= 0 {
            if plain {
                '>'
            } else {
                '►'
            }
        } else if plain {
            '<'
        } else {
            '◄'
        }
    } else if dy >= 0 {
        if plain {
            'v'
        } else {
            '▼'
        }
    } else if plain {
        '^'
    } else {
        '▲'
    }
}

fn corners(plain: bool) -> (char, char, char, char, char, char) {
    if plain {
        ('+', '+', '+', '+', '-', '|')
    } else {
        ('┌', '┐', '└', '┘', '─', '│')
    }
}

fn shape_corners(shape: NodeShape, plain: bool) -> (char, char, char, char, char, char) {
    let round = matches!(
        shape,
        NodeShape::RoundRect
            | NodeShape::Stadium
            | NodeShape::Circle
            | NodeShape::DoubleCircle
            | NodeShape::Cylinder
    );
    if round && !plain {
        ('╭', '╮', '╰', '╯', '─', '│')
    } else {
        corners(plain) // diamonds etc. draw as plain boxes; the label is the point
    }
}

fn diamond(plain: bool) -> char {
    if plain {
        '>'
    } else {
        '◇'
    }
}

fn diamond_filled(plain: bool) -> char {
    if plain {
        '>'
    } else {
        '◆'
    }
}

/// opaque box with a centered multi-line label: erase interior, frame, text;
/// refuses if the label would be eaten and registers it for the survival
/// check. Shared by graph nodes and sequence actors/notes.
fn put_label_box<'a>(
    g: &mut Grid,
    r: Rect,
    label: &'a [String],
    corners: (char, char, char, char, char, char),
    placed: &mut Vec<(i32, i32, &'a str)>,
    rule: bool,
) -> Result<(), Fail> {
    let (tl, tr, bl, br, hb, vb) = corners;
    for y in r.y0 + 1..r.y1 {
        for x in r.x0 + 1..r.x1 {
            g.put(x, y, ' ', NODE); // erase edges routed under the box
        }
    }
    for x in r.x0 + 1..r.x1 {
        g.put(x, r.y0, hb, NODE);
        g.put(x, r.y1, hb, NODE);
    }
    for y in r.y0 + 1..r.y1 {
        g.put(r.x0, y, vb, NODE);
        g.put(r.x1, y, vb, NODE);
    }
    g.put(r.x0, r.y0, tl, NODE);
    g.put(r.x1, r.y0, tr, NODE);
    g.put(r.x0, r.y1, bl, NODE);
    g.put(r.x1, r.y1, br, NODE);

    let inner_w = (r.x1 - r.x0 - 1) as usize; // cells strictly inside borders
    let inner_h = (r.y1 - r.y0 - 1) as usize;
    if label.is_empty() {
        return Err(gate(
            "node without a label: fine in SVG, pointless in art",
            false,
        ));
    }
    if label.iter().any(|l| !printable(l)) {
        return Err(gate("label has control or zero-width characters", false));
    }
    if label.len() > inner_h || label.iter().any(|l| visible_width(l) > inner_w) {
        return Err(gate("label would be eaten", true));
    }
    let y0 = r.y0 + 1 + (inner_h - label.len()) as i32 / 2;
    for (i, line) in label.iter().enumerate() {
        // an ER box separates its name from the attributes with "---":
        // draw that as a rule across the box, not as three hyphens
        if rule && line.trim() == "---" {
            for xx in r.x0 + 1..r.x1 {
                g.put(xx, y0 + i as i32, hb, NODE);
            }
            continue;
        }
        let pad = (inner_w - visible_width(line)) as i32 / 2;
        let lx = r.x0 + 1 + pad;
        let ly = y0 + i as i32;
        g.text(lx, ly, line, TEXT);
        if !line.trim().is_empty() {
            placed.push((lx, ly, line));
        }
    }
    Ok(())
}

/// every label and title must still read exactly as drawn, where it was
/// drawn: a later write that ate a glyph in passing is a lie. Shared by
/// the graph and sequence rasters.
fn check_survival(g: &Grid, placed: &[(i32, i32, &str)]) -> Result<(), Fail> {
    for (x, y, s) in placed {
        let mut xx = *x;
        for ch in s.chars() {
            match g.get(xx, *y) {
                Some(c) if c.ch == ch => xx += 1,
                _ => return Err(gate("a label did not survive the drawing", true)),
            }
            if char_width(ch) == 2 {
                match g.get(xx, *y) {
                    Some(c) if c.ch == SKIP => xx += 1,
                    _ => return Err(gate("a label did not survive the drawing", true)),
                }
            }
        }
    }
    Ok(())
}

/// line masks -> glyphs, then rows: leading/trailing blank rows cut,
/// trailing spaces trimmed (render.rs re-pads for color)
fn emit(mut g: Grid, plain: bool) -> Result<Vec<String>, Fail> {
    // masks -> glyphs for bare line cells (junctions pick the right corner)
    for y in 0..g.h {
        for x in 0..g.w {
            let c = g.cells[y * g.w + x];
            // routed lines carry a direction mask; the sequence raster draws
            // its lanes and arrows as finished glyphs (mask 0) - glyph()
            // must never touch those
            if c.owner == EDGE && c.mask != 0 {
                g.cells[y * g.w + x].ch = glyph(c.mask, plain);
            }
        }
    }
    let mut out: Vec<String> = Vec::with_capacity(g.h);
    for y in 0..g.h {
        let mut s = String::with_capacity(g.w);
        for x in 0..g.w {
            let ch = g.cells[y * g.w + x].ch;
            if ch != SKIP {
                s.push(ch);
            }
        }
        while s.ends_with(' ') {
            s.pop();
        }
        out.push(s);
    }
    while out.first().is_some_and(|s| s.is_empty()) {
        out.remove(0);
    }
    while out.last().is_some_and(|s| s.is_empty()) {
        out.pop();
    }
    if out.is_empty() {
        return Err(gate("nothing drew", false));
    }
    Ok(out)
}


mod pie;
mod sequence;
#[cfg(test)]
mod tests;
