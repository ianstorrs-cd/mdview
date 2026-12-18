//! Markdown -> display text + styled spans, with the markup removed.
//!
//! The output is plain text meant for a read-only GtkTextBuffer, plus spans (byte
//! offsets into that text) and link targets. Offsets do NOT map back to the source;
//! that is fine for a viewer and is why editing lives in a separate source mode.
//!
//! Beyond CommonMark/GFM this handles, to match what Apostrophe/GitHub readers see:
//! syntax-highlighted fences, GitHub alerts, a subset of raw HTML, LaTeX math (as SVG)
//! and Mermaid diagrams (as SVG).

use crate::highlight::{self, Palette, SynStyle};
use crate::html::{self, HtmlTok};
use crate::{Kind, Span, options};
use pulldown_cmark::{BlockQuoteKind, CodeBlockKind, Event, Parser, Tag, TagEnd};
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, Default)]
pub struct RenderOpts {
    /// Dark colour scheme: picks highlighting/diagram/math colours.
    pub dark: bool,
    /// Width in monospace columns available to tables; `0` means the default.
    pub table_cols: usize,
}

#[derive(Debug, Clone)]
pub enum ImageSource {
    /// A path or URL as written in the document (resolved by the viewer).
    File(String),
    /// Generated SVG (math, diagrams). `themed`: already drawn in the current theme's
    /// colours, so the viewer must not recolour it.
    Svg { svg: String, themed: bool },
}

/// An inline or block image: `byte` is the offset of a U+FFFC placeholder char in
/// `Rendered::text`. The viewer swaps that one char for a widget, so char offsets
/// stay valid.
#[derive(Debug, Clone)]
pub struct ImageRef {
    pub byte: usize,
    pub source: ImageSource,
    pub alt: String,
    /// How far the image extends below the text baseline, in points (inline math).
    /// GTK sits an inline widget's bottom on the baseline, so the viewer lowers it by this.
    pub depth_pt: f32,
}

pub struct Rendered {
    pub text: String,
    pub spans: Vec<Span>,
    pub links: Vec<(Span, String)>,
    /// GitHub-style heading anchors: (slug, byte offset of the heading).
    pub anchors: Vec<(String, usize)>,
    pub images: Vec<ImageRef>,
    /// Colours referenced by `Kind::Syn(i)` spans.
    pub palette: Vec<SynStyle>,
}

/// GitHub's heading id: lowercase, keep letters/digits/`-`/`_`, spaces become `-`.
pub fn github_slug(text: &str) -> String {
    text.trim()
        .chars()
        .flat_map(|c| c.to_lowercase())
        .filter_map(|c| match c {
            ' ' => Some('-'),
            '-' | '_' => Some(c),
            c if c.is_alphanumeric() => Some(c),
            _ => None,
        })
        .collect()
}

/// Images with a URL scheme (http://, data:, ...) are not loaded by the viewer:
/// fetching remote content leaks the reader's IP and is not done silently.
fn is_local(url: &str) -> bool {
    !url.is_empty()
        && !url.starts_with("//")
        && !url.contains("://")
        && !url.starts_with("data:")
        && !url.starts_with("mailto:")
}

// ---------------------------------------------------------------- math & diagrams

// Limits: a document must not be able to make the viewer spend minutes or gigabytes.
const MAX_MATH_SRC: usize = 4_000; // chars of TeX per formula
const MAX_MATH_SVG: usize = 400_000; // bytes of SVG per formula
const MAX_MERMAID_SRC: usize = 64_000;
const MAX_MERMAID_SVG: usize = 1_500_000;
const SVG_BUDGET: usize = 24_000_000; // total generated SVG per document
const HIGHLIGHT_BUDGET: usize = 8_000_000; // total code bytes highlighted per document

const MAX_CODE_LINE: usize = 3_000; // bytes per displayed line in code blocks
const MAX_TEXT_LINE: usize = 20_000; // bytes per displayed line in prose

const BODY_PT: i64 = 11; // matches the viewer's body text size
const INLINE_MATH_PT: i64 = 12; // inline formulas read a touch small at body size

/// LaTeX -> (SVG in the theme's text colour, depth below the baseline in pt).
/// `None` if the formula does not parse.
fn math_svg(tex: &str, display: bool, dark: bool) -> Option<(String, f32)> {
    if tex.len() > MAX_MATH_SRC {
        return None;
    }
    use latex_rust::{Color, Dim, MathFont, MathStyle, SvgOptions, layout_with_em_size_pt, parse, render_svg};
    thread_local! {
        static FONT: Option<MathFont> = MathFont::stix_two_math().ok();
    }
    FONT.with(|f| {
        let font = f.as_ref()?;
        let mut o = SvgOptions::new();
        o.font_size_pt = Dim::from_i64(if display { BODY_PT + 3 } else { INLINE_MATH_PT });
        o.display = display;
        o.color = if dark {
            Color::rgb(0xe8, 0xe8, 0xe8)
        } else {
            Color::rgb(0x2e, 0x2e, 0x2e)
        };
        let ast = parse(tex.trim()).ok()?;
        let style = if display { MathStyle::Display } else { MathStyle::Text };
        let tree = layout_with_em_size_pt(&ast, font, style, &o.font_size_pt).ok()?;
        let svg = render_svg(&tree, font, &o).ok()?;
        let depth_pt = (&tree.depth * &o.font_size_pt)
            .to_string()
            .parse::<f32>()
            .unwrap_or(0.0);
        (svg.contains("<svg") && svg.len() <= MAX_MATH_SVG).then_some((svg, depth_pt.max(0.0)))
    })
}

fn mermaid_svg(src: &str, dark: bool) -> Option<String> {
    if src.len() > MAX_MERMAID_SRC {
        return None;
    }
    let theme = if dark {
        mermaid_svg::Theme::dark()
    } else {
        mermaid_svg::Theme::default_theme()
    };
    // The renderer is young: never let a panic on odd input take the viewer down.
    std::panic::catch_unwind(|| mermaid_svg::render_with(src, &theme).ok())
        .ok()
        .flatten()
        .filter(|svg| svg.len() <= MAX_MERMAID_SVG)
}

/// Merge overlapping/touching spans of the same inline style (applying a tag twice to
/// the same text is a no-op, but GTK pays for every overlapping range: 5000 nested `<b>`
/// tags once cost seconds), drop exact duplicates, and sort by start.
fn coalesce(mut spans: Vec<Span>) -> Vec<Span> {
    let mergeable = |k: Kind| {
        matches!(
            k,
            Kind::Bold
                | Kind::Italic
                | Kind::Strike
                | Kind::Underline
                | Kind::Sup
                | Kind::Sub
                | Kind::Code
                | Kind::Math
        )
    };
    spans.sort_by_key(|s| (s.start, std::cmp::Reverse(s.end)));
    spans.dedup();
    let mut out: Vec<Span> = Vec::with_capacity(spans.len());
    // index in `out` of the latest span of each mergeable kind
    let mut last: HashMap<Kind, usize> = HashMap::new();
    for s in spans {
        if mergeable(s.kind) {
            if let Some(&i) = last.get(&s.kind)
                && s.start <= out[i].end
            {
                out[i].end = out[i].end.max(s.end);
                continue;
            }
            last.insert(s.kind, out.len());
        }
        out.push(s);
    }
    out.sort_by_key(|s| (s.start, std::cmp::Reverse(s.end)));
    out
}

/// Map `f` over `items` on up to 8 threads (each item is independent). Order is kept.
fn parallel_map<T: Sync, U: Send, F: Fn(&T) -> U + Sync>(items: &[T], f: F) -> Vec<U> {
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2)
        .min(8)
        .min(items.len());
    if threads <= 1 {
        return items.iter().map(f).collect();
    }
    let next = AtomicUsize::new(0);
    let slots: Vec<Mutex<Option<U>>> = (0..items.len()).map(|_| Mutex::new(None)).collect();
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= items.len() {
                        break;
                    }
                    *slots[i].lock().unwrap() = Some(f(&items[i]));
                }
            });
        }
    });
    slots
        .into_iter()
        .map(|m| m.into_inner().unwrap().expect("every slot filled"))
        .collect()
}

/// Total character width a rendered table may occupy before its cells wrap.
const MAX_TABLE_WIDTH: usize = 100;
const MIN_COL_WIDTH: usize = 8;

/// Narrow the widest columns one character at a time until the table fits `max` columns.
fn shrink_columns(w: &mut [usize], max: usize) {
    let seps = 3 * w.len().saturating_sub(1);
    while w.iter().sum::<usize>() + seps > max {
        let Some((i, &widest)) = w.iter().enumerate().max_by_key(|&(_, &x)| x) else {
            return;
        };
        if widest <= MIN_COL_WIDTH {
            return;
        }
        w[i] -= 1;
    }
}

/// One wrapped line of a cell: each entry is the index of a source character, or `None`
/// for a space inserted between words.
type Line = Vec<Option<usize>>;

fn r_spans(row: &[Cell], i: usize) -> &[CellSpan] {
    row.get(i).map_or(&[], |c| c.spans.as_slice())
}

/// Word-wrap `text` to `width` characters; words longer than `width` are split.
/// Whitespace runs collapse to one space; `\n` forces a break.
fn wrap_cell(text: &[char], width: usize) -> Vec<Line> {
    let width = width.max(1);
    // Split into words (as source indices); `None` marks a forced break.
    let mut words: Vec<Option<Vec<usize>>> = Vec::new();
    let mut cur: Vec<usize> = Vec::new();
    for (i, &ch) in text.iter().enumerate() {
        if ch == '\n' || ch.is_whitespace() {
            if !cur.is_empty() {
                words.push(Some(std::mem::take(&mut cur)));
            }
            if ch == '\n' {
                words.push(None);
            }
        } else {
            cur.push(i);
        }
    }
    if !cur.is_empty() {
        words.push(Some(cur));
    }
    let mut lines: Vec<Line> = Vec::new();
    let mut line: Line = Vec::new();
    for word in words {
        let Some(mut word) = word else {
            lines.push(std::mem::take(&mut line));
            continue;
        };
        loop {
            let sep = usize::from(!line.is_empty());
            if line.len() + sep + word.len() <= width {
                if sep == 1 {
                    line.push(None);
                }
                line.extend(word.iter().map(|&k| Some(k)));
                break;
            }
            if !line.is_empty() {
                lines.push(std::mem::take(&mut line));
            } else {
                let rest = word.split_off(width);
                lines.push(word.iter().map(|&k| Some(k)).collect());
                word = rest;
            }
        }
    }
    lines.push(line);
    lines
}

// ---------------------------------------------------------------- renderer state

/// Inline styling inside a table cell; offsets are in characters of the cell text.
struct CellSpan {
    start: usize,
    end: usize,
    kind: Kind,
    url: Option<String>,
}

#[derive(Default)]
struct Cell {
    text: String,
    spans: Vec<CellSpan>,
}

struct Table {
    rows: Vec<Vec<Cell>>,
    row: Vec<Cell>,
    cell: Cell,
    header_rows: usize,
}

/// Most styled spans kept per table cell (guards against pathological nesting).
const MAX_CELL_SPANS: usize = 64;

/// An open Markdown inline: start position, whether that is in cell coordinates, style, link.
type Frame = (usize, bool, Kind, Option<String>);

struct HFrame {
    name: String,
    start: usize,
    in_cell: bool,
    kind: Option<Kind>,
    url: Option<String>,
}

struct R {
    opts: RenderOpts,
    out: String,
    spans: Vec<Span>,
    links: Vec<(Span, String)>,
    /// Open Markdown spans. `None` where styling is suppressed (inside tables).
    frames: Vec<Option<Frame>>,
    lists: Vec<Option<u64>>, // ordered counter per open list
    item_starts: Vec<usize>,
    quote_starts: Vec<(usize, Option<u8>)>, // (start, alert kind)
    just_prefixed: bool,
    table: Option<Table>,
    anchors: Vec<(String, usize)>,
    slug_counts: HashMap<String, usize>,
    images: Vec<ImageRef>,
    /// Open local image: (url, alt text collected so far).
    image: Option<(String, String)>,
    palette: Palette,
    /// Open fenced code block: (start offset in `out`, info string).
    code: Option<(usize, String)>,
    // --- raw HTML state (persists across events: a tag and its close can be far apart)
    hstack: Vec<HFrame>,
    hskip: Option<String>, // inside <script>/<style>: drop everything until its close
    hpre: usize,           // inside <pre>
    hpre_start: usize,
    hpre_lang: String,
    hlists: Vec<Option<u64>>, // <ul>/<ol> nesting
    htable: usize,
    hcell_first: bool,
    math_cache: HashMap<(String, bool), Option<(String, f32)>>,
    svg_bytes: usize,
    /// Characters since the last newline (heuristic; see `push_raw`).
    col: usize,
    /// Code blocks to colour at the end, in parallel: (start offset in `out`, info, code).
    pending_hl: Vec<(usize, String, String)>,
    hl_bytes: usize,
}

const RULE: &str = "────────────────────────────────────────";

impl R {
    fn new(opts: RenderOpts) -> Self {
        R {
            opts,
            out: String::new(),
            spans: vec![],
            links: vec![],
            frames: vec![],
            lists: vec![],
            item_starts: vec![],
            quote_starts: vec![],
            just_prefixed: false,
            table: None,
            anchors: vec![],
            slug_counts: HashMap::new(),
            images: vec![],
            image: None,
            palette: Palette::default(),
            code: None,
            hstack: vec![],
            hskip: None,
            hpre: 0,
            hpre_start: 0,
            hpre_lang: String::new(),
            hlists: vec![],
            htable: 0,
            hcell_first: true,
            math_cache: HashMap::new(),
            svg_bytes: 0,
            col: 0,
            pending_hl: vec![],
            hl_bytes: 0,
        }
    }

    fn push(&mut self, s: &str) {
        // GTK paints a paragraph background only on non-empty lines; inside a code block
        // an empty line would punch a hole in the block. A single space fixes the paint.
        if self.code.is_some() && s.contains("\n\n") {
            let mut fixed = s.to_string();
            while fixed.contains("\n\n") {
                fixed = fixed.replace("\n\n", "\n \n");
            }
            return self.push_raw(&fixed);
        }
        self.push_raw(s)
    }

    fn push_raw(&mut self, s: &str) {
        if let Some((_, alt)) = &mut self.image {
            alt.push_str(s);
            return;
        }
        match &mut self.table {
            Some(t) => t.cell.text.push_str(s),
            None => {
                if s.is_empty() {
                    return;
                }
                self.just_prefixed = false;
                // Safety valve: Pango lays out one text line as a unit, so a 600 KB line
                // costs seconds and cannot be virtualised. Break absurdly long lines
                // (hard in code, at whitespace in prose) so layout cost stays bounded.
                let code = self.code.is_some() || self.hpre > 0;
                let limit = if code { MAX_CODE_LINE } else { MAX_TEXT_LINE };
                if self.col + s.len() <= limit {
                    self.out.push_str(s);
                    match s.rfind('\n') {
                        Some(i) => self.col = s.len() - i - 1,
                        None => self.col += s.len(),
                    }
                } else {
                    for ch in s.chars() {
                        if ch == '\n' {
                            self.nl();
                            continue;
                        }
                        if self.col >= limit && (code || ch.is_whitespace() || self.col >= limit * 2) {
                            self.nl();
                            if !code && ch.is_whitespace() {
                                continue; // prose: the break replaces the space; code: keep every char
                            }
                        }
                        self.out.push(ch);
                        self.col += ch.len_utf8();
                    }
                }
            }
        }
    }

    fn nl(&mut self) {
        self.out.push('\n');
        self.col = 0;
    }

    fn block_start(&mut self) {
        if !self.just_prefixed && !self.out.is_empty() && !self.out.ends_with('\n') {
            self.nl();
        }
    }

    /// Finish a block: leave exactly one blank line after it.
    fn end_block(&mut self) {
        if self.out.is_empty() {
            return;
        }
        while !self.out.ends_with("\n\n") {
            self.nl();
        }
    }

    fn ensure_newline(&mut self) {
        if !self.out.is_empty() && !self.out.ends_with('\n') {
            self.nl();
        }
    }

    fn add_span(&mut self, start: usize, kind: Kind) {
        if start < self.out.len() {
            self.spans.push(Span {
                start,
                end: self.out.len(),
                kind,
            });
        }
    }

    /// Current position for span bookkeeping: characters into the open table cell, or
    /// bytes into the output when outside a table.
    fn pos(&self) -> usize {
        match &self.table {
            Some(t) => t.cell.text.chars().count(),
            None => self.out.len(),
        }
    }

    /// Record a styled span (and link target) from `start` to the current position.
    /// `in_cell` says which coordinate system `start` is in; a span that was opened inside
    /// a table cell and closed outside it (or vice versa) cannot be placed and is dropped.
    fn finish_span(&mut self, start: usize, in_cell: bool, kind: Kind, url: Option<String>) {
        let end = self.pos();
        if start >= end || in_cell != self.table.is_some() {
            return;
        }
        if let Some(t) = &mut self.table {
            if t.cell.spans.len() < MAX_CELL_SPANS {
                t.cell.spans.push(CellSpan { start, end, kind, url });
            }
        } else {
            let sp = Span { start, end, kind };
            self.spans.push(sp);
            if let Some(u) = url {
                self.links.push((sp, u));
            }
        }
    }

    fn open(&mut self, kind: Kind, url: Option<String>) {
        let start = self.pos();
        self.frames.push(Some((start, self.table.is_some(), kind, url)));
    }

    fn close(&mut self) {
        if let Some(Some((start, in_cell, kind, url))) = self.frames.pop() {
            self.finish_span(start, in_cell, kind, url);
        }
    }

    fn placeholder(&mut self, source: ImageSource, alt: String) {
        self.placeholder_at(source, alt, 0.0);
    }

    fn placeholder_at(&mut self, source: ImageSource, alt: String, depth_pt: f32) {
        let byte = self.out.len();
        self.out.push('\u{FFFC}');
        self.just_prefixed = false;
        self.images.push(ImageRef {
            byte,
            source,
            alt,
            depth_pt,
        });
    }

    fn can_place_image(&self) -> bool {
        self.table.is_none() && self.image.is_none()
    }

    fn math(&mut self, tex: &str, display: bool) {
        let dark = self.opts.dark;
        let svg = if self.can_place_image() && self.svg_bytes < SVG_BUDGET {
            self.math_cache
                .entry((tex.to_string(), display))
                .or_insert_with(|| math_svg(tex, display, dark))
                .clone()
        } else {
            None
        };
        if let Some((svg, _)) = &svg {
            self.svg_bytes += svg.len();
        }
        match svg {
            Some((svg, _)) if display => {
                self.block_start();
                let start = self.out.len();
                self.placeholder(ImageSource::Svg { svg, themed: true }, tex.to_string());
                self.add_span(start, Kind::Center);
                self.nl();
            }
            Some((svg, depth)) => self.placeholder_at(ImageSource::Svg { svg, themed: true }, tex.to_string(), depth),
            None => {
                // Not renderable (or inside a table): show the TeX source, styled.
                if display {
                    self.block_start();
                }
                self.open(Kind::Math, None);
                self.push(tex);
                self.close();
                if display {
                    self.nl();
                }
            }
        }
    }

    /// Finish a fenced/`<pre>` code block that started at `start`: Mermaid becomes a
    /// diagram; known languages are queued for (parallel) colouring at the end.
    fn finish_code(&mut self, start: usize, info: &str) {
        let lang = highlight::language_token(info).to_ascii_lowercase();
        let code = self.out[start..].to_string();
        if lang == "mermaid"
            && self.can_place_image()
            && self.svg_bytes < SVG_BUDGET
            && let Some(svg) = mermaid_svg(&code, self.opts.dark)
        {
            self.svg_bytes += svg.len();
            self.out.truncate(start);
            self.just_prefixed = false;
            self.placeholder(ImageSource::Svg { svg, themed: true }, "Mermaid diagram".into());
            self.nl();
            return;
        }
        if self.hl_bytes + code.len() <= HIGHLIGHT_BUDGET && highlight::is_known(info) {
            self.hl_bytes += code.len();
            self.pending_hl.push((start, info.to_string(), code));
        }
    }

    /// Colour all queued code blocks, spreading them over the available cores.
    fn run_highlights(&mut self) {
        let jobs = std::mem::take(&mut self.pending_hl);
        if jobs.is_empty() {
            return;
        }
        let dark = self.opts.dark;
        let results = parallel_map(&jobs, |(_, info, code)| highlight::highlight_styles(info, code, dark));
        for ((start, _, _), runs) in jobs.iter().zip(results) {
            for r in runs.into_iter().flatten() {
                let idx = self.palette.intern(r.style);
                self.spans.push(Span {
                    start: start + r.start,
                    end: start + r.end,
                    kind: Kind::Syn(idx),
                });
            }
        }
    }

    fn emit_table(&mut self) {
        let Some(t) = self.table.take() else { return };
        let cols = t.rows.iter().map(|r| r.len()).max().unwrap_or(0);
        let mut w = vec![0usize; cols];
        for r in &t.rows {
            for (i, c) in r.iter().enumerate() {
                w[i] = w[i].max(c.text.chars().count());
            }
        }
        let max = if self.opts.table_cols == 0 {
            MAX_TABLE_WIDTH
        } else {
            self.opts.table_cols
        };
        shrink_columns(&mut w, max);
        // Wrap every cell ourselves so the text view never has to wrap a table row.
        let empty = Cell::default();
        let chars: Vec<Vec<Vec<char>>> = t
            .rows
            .iter()
            .map(|r| {
                (0..cols)
                    .map(|i| r.get(i).unwrap_or(&empty).text.chars().collect())
                    .collect()
            })
            .collect();
        let wrapped: Vec<Vec<Vec<Line>>> = chars
            .iter()
            .map(|r| r.iter().enumerate().map(|(i, c)| wrap_cell(c, w[i])).collect())
            .collect();
        let multiline = wrapped.iter().any(|r| r.iter().any(|c| c.len() > 1));
        let rule = |out: &mut String, w: &[usize]| {
            for (i, &width) in w.iter().enumerate() {
                out.extend(std::iter::repeat_n('─', width));
                if i + 1 < cols {
                    out.push_str("─┼─");
                }
            }
        };
        self.block_start();
        let start = self.out.len();
        for (ri, r) in wrapped.iter().enumerate() {
            let row_start = self.out.len();
            let height = r.iter().map(Vec::len).max().unwrap_or(1);
            for li in 0..height {
                for (i, &width) in w.iter().enumerate() {
                    let mut used = 0;
                    if let Some(line) = r[i].get(li) {
                        used = line.len();
                        // Byte offset in `out` of every character of this line, plus the end.
                        let mut offs = Vec::with_capacity(line.len() + 1);
                        for e in line {
                            offs.push(self.out.len());
                            self.out.push(e.map_or(' ', |k| chars[ri][i][k]));
                        }
                        offs.push(self.out.len());
                        let spans = r_spans(&t.rows[ri], i);
                        for cs in spans {
                            let first = line
                                .iter()
                                .position(|e| e.is_some_and(|k| (cs.start..cs.end).contains(&k)));
                            let last = line
                                .iter()
                                .rposition(|e| e.is_some_and(|k| (cs.start..cs.end).contains(&k)));
                            if let (Some(f), Some(l)) = (first, last) {
                                let sp = Span {
                                    start: offs[f],
                                    end: offs[l + 1],
                                    kind: cs.kind,
                                };
                                self.spans.push(sp);
                                if let Some(u) = &cs.url {
                                    self.links.push((sp, u.clone()));
                                }
                            }
                        }
                    }
                    self.out.extend(std::iter::repeat_n(' ', width - used));
                    if i + 1 < cols {
                        self.out.push_str(" │ ");
                    }
                }
                if li + 1 < height {
                    self.nl();
                }
            }
            if ri < t.header_rows {
                self.spans.push(Span {
                    start: row_start,
                    end: self.out.len(),
                    kind: Kind::Bold,
                });
            }
            self.nl();
            let last = ri + 1 == wrapped.len();
            if !last && (ri + 1 == t.header_rows || multiline) {
                rule(&mut self.out, &w);
                self.nl();
            }
        }
        self.spans.push(Span {
            start,
            end: self.out.len(),
            kind: Kind::Table,
        });
        self.just_prefixed = false;
        self.end_block();
    }

    fn add_anchor(&mut self, start: usize) {
        let base = github_slug(&self.out[start..]);
        let n = self.slug_counts.entry(base.clone()).or_insert(0);
        let slug = if *n == 0 { base } else { format!("{base}-{n}") };
        *n += 1;
        self.anchors.push((slug, start));
    }

    // ------------------------------------------------------------ raw HTML

    fn html(&mut self, fragment: &str) {
        for t in html::tokenize(fragment) {
            self.html_token(t);
        }
    }

    fn html_token(&mut self, t: HtmlTok) {
        if let Some(skip) = &self.hskip {
            if matches!(&t, HtmlTok::Close(n) if n == skip) {
                self.hskip = None;
            }
            return;
        }
        match t {
            HtmlTok::Text(txt) => {
                if self.hpre > 0 {
                    self.push(&txt);
                    return;
                }
                // Collapse whitespace like a browser; drop it at line starts.
                let mut s = String::with_capacity(txt.len());
                let mut prev_ws = false;
                for c in txt.chars() {
                    if c.is_whitespace() && c != '\u{a0}' {
                        if !prev_ws {
                            s.push(' ');
                        }
                        prev_ws = true;
                    } else {
                        s.push(c);
                        prev_ws = false;
                    }
                }
                let at_line_start =
                    self.out.is_empty() || self.out.ends_with('\n') || self.out.ends_with(' ') || self.just_prefixed;
                let s = if at_line_start { s.trim_start().to_string() } else { s };
                if !s.is_empty() {
                    self.push(&s);
                }
            }
            HtmlTok::Open {
                name,
                attrs,
                self_closing,
            } => self.html_open(&name, &attrs, self_closing),
            HtmlTok::Close(name) => self.html_close(&name),
        }
    }

    fn hpush(&mut self, name: &str, kind: Option<Kind>, url: Option<String>) {
        self.hstack.push(HFrame {
            name: name.to_string(),
            start: self.pos(),
            in_cell: self.table.is_some(),
            kind,
            url,
        });
    }

    /// Close the innermost open HTML element called `name` (and anything opened inside it).
    fn hclose(&mut self, name: &str) -> bool {
        let Some(i) = self.hstack.iter().rposition(|f| f.name == name) else {
            return false;
        };
        while self.hstack.len() > i {
            let f = self.hstack.pop().unwrap();
            if let Some(kind) = f.kind {
                self.finish_span(f.start, f.in_cell, kind, f.url);
            }
        }
        true
    }

    fn html_open(&mut self, name: &str, attrs: &[(String, String)], self_closing: bool) {
        let attr = |n: &str| HtmlTok::attr(attrs, n);
        let centered = attr("align").is_some_and(|a| a.eq_ignore_ascii_case("center"));
        match name {
            "script" | "style" | "template" | "noscript" | "iframe" | "object" | "embed" => {
                if !self_closing {
                    self.hskip = Some(name.to_string());
                }
            }
            "br" => self.push("\n"),
            "hr" => {
                self.block_start();
                let s = self.out.len();
                self.push(RULE);
                self.add_span(s, Kind::Rule);
                self.end_block();
            }
            "img" => {
                let src = attr("src").unwrap_or("").to_string();
                let alt = attr("alt").or(attr("title")).unwrap_or("").to_string();
                if is_local(&src) && self.can_place_image() {
                    self.placeholder(ImageSource::File(src), alt);
                } else if !src.is_empty() {
                    // Remote image: shown as a link to it (never fetched silently).
                    let s = self.pos();
                    let label = if alt.is_empty() { "image".to_string() } else { alt };
                    self.push(&label);
                    self.finish_span(s, self.table.is_some(), Kind::Link, Some(src));
                } else if !alt.is_empty() {
                    self.push(&alt);
                }
            }
            "a" => {
                let href = attr("href").map(str::to_string);
                self.hpush("a", href.as_ref().map(|_| Kind::Link), href);
            }
            "b" | "strong" => self.hpush(name, Some(Kind::Bold), None),
            "i" | "em" | "cite" | "dfn" | "var" => self.hpush(name, Some(Kind::Italic), None),
            "s" | "strike" | "del" => self.hpush(name, Some(Kind::Strike), None),
            "u" | "ins" => self.hpush(name, Some(Kind::Underline), None),
            "sup" => self.hpush(name, Some(Kind::Sup), None),
            "sub" => self.hpush(name, Some(Kind::Sub), None),
            "kbd" | "tt" | "samp" => self.hpush(name, Some(Kind::Code), None),
            "code" => {
                if self.hpre > 0 {
                    if let Some(c) = attr("class")
                        && let Some(l) = c.split_whitespace().find_map(|w| w.strip_prefix("language-"))
                    {
                        self.hpre_lang = l.to_string();
                    }
                } else {
                    self.hpush(name, Some(Kind::Code), None);
                }
            }
            "pre" => {
                self.block_start();
                self.hpre += 1;
                if self.hpre == 1 {
                    self.hpre_start = self.out.len();
                    self.hpre_lang.clear();
                }
                self.hpush("pre", None, None);
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                self.block_start();
                let lvl = name.as_bytes()[1] - b'0';
                self.hpush(name, Some(Kind::Heading(lvl)), None);
                if centered {
                    self.hpush("h-center", Some(Kind::Center), None);
                }
            }
            "p" | "div" | "section" | "article" | "header" | "footer" | "main" | "nav" | "aside" | "figure"
            | "figcaption" | "center" | "details" | "blockquote" => {
                self.block_start();
                if name == "center" || centered {
                    self.hpush(name, Some(Kind::Center), None);
                } else if name == "blockquote" {
                    self.hpush(name, Some(Kind::Quote), None);
                } else {
                    self.hpush(name, None, None);
                }
            }
            "summary" => {
                self.block_start();
                self.push("▸ ");
                self.hpush("summary", Some(Kind::Bold), None);
            }
            "ul" | "ol" => {
                self.block_start();
                self.hlists.push(if name == "ol" { Some(1) } else { None });
                self.hpush(name, None, None);
            }
            "li" => {
                self.ensure_newline();
                let prefix = match self.hlists.last_mut() {
                    Some(Some(n)) => {
                        let p = format!("{n}. ");
                        *n += 1;
                        p
                    }
                    _ => "• ".to_string(),
                };
                self.hpush("li", Some(Kind::Item(self.hlists.len().clamp(1, 8) as u8)), None);
                self.push(&prefix);
                self.just_prefixed = true;
            }
            "table" => {
                self.block_start();
                self.htable += 1;
                self.hpush("table", None, None);
            }
            "tr" => {
                self.ensure_newline();
                self.hcell_first = true;
            }
            "td" | "th" => {
                if !self.hcell_first {
                    self.push("  │  ");
                }
                self.hcell_first = false;
                if name == "th" {
                    self.hpush("th", Some(Kind::Bold), None);
                }
            }
            _ => {} // unknown tags are ignored; their text is kept
        }
        if self_closing && !matches!(name, "br" | "hr" | "img") {
            self.html_close(name);
        }
    }

    fn html_close(&mut self, name: &str) {
        match name {
            "pre" => {
                if self.hpre > 0 {
                    self.hpre -= 1;
                    if self.hpre == 0 {
                        self.ensure_newline();
                        let (start, lang) = (self.hpre_start, std::mem::take(&mut self.hpre_lang));
                        self.finish_code(start, &lang);
                        self.add_span(start, Kind::CodeBlock);
                    }
                }
                self.hclose("pre");
                self.end_block();
            }
            "code" if self.hpre > 0 => {}
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                self.hclose("h-center");
                // anchor for html headings too, so `#id` links to them work
                if let Some(f) = self.hstack.iter().rev().find(|f| f.name == name && !f.in_cell) {
                    let start = f.start;
                    self.add_anchor(start);
                }
                self.hclose(name);
                self.end_block();
            }
            "p" | "section" | "article" | "header" | "footer" | "main" | "nav" | "aside" | "figure" | "center"
            | "blockquote" | "details" => {
                self.hclose(name);
                self.end_block();
            }
            "div" | "figcaption" => {
                self.hclose(name);
                self.ensure_newline();
            }
            "summary" => {
                self.hclose("summary");
                self.ensure_newline();
            }
            "ul" | "ol" => {
                self.hclose(name);
                self.hlists.pop();
                if self.hlists.is_empty() {
                    self.end_block();
                } else {
                    self.ensure_newline();
                }
            }
            "li" => {
                self.ensure_newline();
                self.hclose("li");
            }
            "tr" => self.ensure_newline(),
            "td" => {}
            "table" => {
                self.hclose("table");
                self.htable = self.htable.saturating_sub(1);
                self.end_block();
            }
            other => {
                self.hclose(other);
            }
        }
    }
}

pub fn render(src: &str) -> Rendered {
    render_with(src, RenderOpts::default())
}

pub fn render_with(src: &str, opts: RenderOpts) -> Rendered {
    let src = &*crate::sanitize(src);
    let mut r = R::new(opts);
    for ev in Parser::new_ext(src, options()) {
        match ev {
            Event::Start(tag) => match tag {
                Tag::Paragraph => r.block_start(),
                Tag::Heading { level, .. } => {
                    r.block_start();
                    r.open(Kind::Heading(level as u8), None);
                }
                Tag::BlockQuote(kind) => {
                    r.block_start();
                    let alert = kind.map(|k| match k {
                        BlockQuoteKind::Note => 0u8,
                        BlockQuoteKind::Tip => 1,
                        BlockQuoteKind::Important => 2,
                        BlockQuoteKind::Warning => 3,
                        BlockQuoteKind::Caution => 4,
                    });
                    r.quote_starts.push((r.out.len(), alert));
                    if let Some(a) = alert {
                        const TITLES: [&str; 5] = ["ⓘ Note", "✦ Tip", "‼ Important", "⚠ Warning", "⊘ Caution"];
                        let s = r.out.len();
                        r.push(TITLES[a as usize]);
                        r.add_span(s, Kind::AlertTitle(a));
                        r.nl();
                    }
                }
                Tag::CodeBlock(kind) => {
                    r.block_start();
                    r.open(Kind::CodeBlock, None);
                    let info = match kind {
                        CodeBlockKind::Fenced(i) => i.to_string(),
                        CodeBlockKind::Indented => String::new(),
                    };
                    r.code = Some((r.out.len(), info));
                }
                Tag::MetadataBlock(_) => {
                    r.block_start();
                    r.open(Kind::Meta, None);
                }
                Tag::List(first) => {
                    r.block_start();
                    r.lists.push(first);
                }
                Tag::Item => {
                    r.block_start();
                    let prefix = match r.lists.last_mut() {
                        Some(Some(n)) => {
                            let p = format!("{n}. ");
                            *n += 1;
                            p
                        }
                        _ => "• ".to_string(),
                    };
                    r.item_starts.push(r.out.len());
                    r.push(&prefix);
                    r.just_prefixed = true;
                }
                Tag::Emphasis => r.open(Kind::Italic, None),
                Tag::Strong => r.open(Kind::Bold, None),
                Tag::Strikethrough => r.open(Kind::Strike, None),
                Tag::Superscript => r.open(Kind::Sup, None),
                Tag::Subscript => r.open(Kind::Sub, None),
                Tag::Image { dest_url, .. } if is_local(&dest_url) && r.table.is_none() => {
                    r.image = Some((dest_url.to_string(), String::new()));
                }
                Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. } => {
                    r.open(Kind::Link, Some(dest_url.to_string()))
                }
                Tag::FootnoteDefinition(label) => {
                    r.block_start();
                    r.push(&format!("[{label}]: "));
                }
                Tag::Table(_) => {
                    r.block_start();
                    r.table = Some(Table {
                        rows: vec![],
                        row: vec![],
                        cell: Cell::default(),
                        header_rows: 0,
                    });
                }
                _ => {}
            },
            Event::End(end) => match end {
                TagEnd::Paragraph => r.end_block(),
                TagEnd::Heading(_) => {
                    if let Some(Some((start, false, _, _))) = r.frames.last() {
                        let start = *start;
                        r.add_anchor(start);
                    }
                    r.close();
                    r.end_block();
                }
                TagEnd::BlockQuote(_) => {
                    r.end_block();
                    if let Some((start, alert)) = r.quote_starts.pop() {
                        r.spans.push(Span {
                            start,
                            end: r.out.len(),
                            kind: Kind::Quote,
                        });
                        if let Some(a) = alert {
                            r.spans.push(Span {
                                start,
                                end: r.out.len(),
                                kind: Kind::Alert(a),
                            });
                        }
                    }
                }
                TagEnd::CodeBlock => {
                    r.ensure_newline();
                    if let Some((start, info)) = r.code.take() {
                        let before = r.out.len();
                        r.finish_code(start, &info);
                        if r.out.len() != before {
                            // Became a diagram: the code-block frame must not style it.
                            r.frames.pop();
                            r.end_block();
                            continue;
                        }
                    }
                    r.close();
                    r.end_block();
                }
                TagEnd::MetadataBlock(_) => {
                    r.ensure_newline();
                    r.close();
                    r.end_block();
                }
                TagEnd::List(_) => {
                    r.lists.pop();
                    if r.lists.is_empty() {
                        r.end_block();
                    } else {
                        r.ensure_newline();
                    }
                }
                TagEnd::Item => {
                    r.ensure_newline();
                    let depth = (r.lists.len().clamp(1, 8)) as u8;
                    if let Some(start) = r.item_starts.pop() {
                        r.spans.push(Span {
                            start,
                            end: r.out.len(),
                            kind: Kind::Item(depth),
                        });
                    }
                }
                TagEnd::Image if r.image.is_some() => {
                    let (url, alt) = r.image.take().unwrap();
                    r.placeholder(ImageSource::File(url), alt);
                }
                TagEnd::Emphasis
                | TagEnd::Strong
                | TagEnd::Strikethrough
                | TagEnd::Superscript
                | TagEnd::Subscript
                | TagEnd::Link
                | TagEnd::Image => r.close(),
                TagEnd::FootnoteDefinition => r.end_block(),
                TagEnd::TableCell => {
                    if let Some(t) = &mut r.table {
                        let c = std::mem::take(&mut t.cell);
                        t.row.push(c);
                    }
                }
                TagEnd::TableHead => {
                    if let Some(t) = &mut r.table {
                        let row = std::mem::take(&mut t.row);
                        t.rows.push(row);
                        t.header_rows = 1;
                    }
                }
                TagEnd::TableRow => {
                    if let Some(t) = &mut r.table {
                        let row = std::mem::take(&mut t.row);
                        t.rows.push(row);
                    }
                }
                TagEnd::Table => r.emit_table(),
                _ => {}
            },
            Event::Text(s) => r.push(&s),
            Event::Code(s) => {
                r.open(Kind::Code, None);
                r.push(&s);
                r.close();
            }
            Event::InlineMath(s) => r.math(&s, false),
            Event::DisplayMath(s) => r.math(&s, true),
            Event::Html(s) | Event::InlineHtml(s) => r.html(&s),
            Event::SoftBreak => r.push(" "),
            Event::HardBreak => r.push("\n"),
            Event::Rule => {
                r.block_start();
                r.open(Kind::Rule, None);
                r.push(RULE);
                r.close();
                r.end_block();
            }
            Event::FootnoteReference(l) => r.push(&format!("[{l}]")),
            Event::TaskListMarker(done) => {
                if let Some(&start) = r.item_starts.last() {
                    r.out.truncate(start);
                    r.push(if done { "☑ " } else { "☐ " });
                    r.just_prefixed = true;
                }
            }
        }
    }
    r.run_highlights();
    // Close anything raw HTML left open (spans simply end at the end of the text).
    while let Some(name) = r.hstack.last().map(|f| f.name.clone()) {
        r.hclose(&name);
    }
    while r.out.ends_with("\n\n") {
        r.out.pop();
    }
    // Trimming can leave spans ending past the text (e.g. a quote at the very end).
    let len = r.out.len();
    for s in r.spans.iter_mut().chain(r.links.iter_mut().map(|(s, _)| s)) {
        s.end = s.end.min(len);
    }
    r.spans.retain(|s| s.start < s.end);
    r.links.retain(|(s, _)| s.start < s.end);
    // An empty heading has an empty slug (nothing to link to) and its offset can lie past
    // the trimmed text.
    r.anchors.retain(|(slug, off)| !slug.is_empty() && *off <= len);
    r.spans = coalesce(r.spans);
    r.links.sort_by_key(|(s, _)| s.start);
    Rendered {
        text: r.out,
        spans: r.spans,
        links: r.links,
        anchors: r.anchors,
        images: r.images,
        palette: r.palette.styles,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn has(r: &Rendered, k: Kind, txt: &str) -> bool {
        r.spans.iter().any(|s| s.kind == k && &r.text[s.start..s.end] == txt)
    }
    fn file_url(i: &ImageRef) -> &str {
        match &i.source {
            ImageSource::File(u) => u,
            _ => panic!("not a file image"),
        }
    }

    #[test]
    fn markup_is_removed_and_styled() {
        let r = render("# Title\n\nSome **bold** and _it_ and `code`.\n");
        assert_eq!(r.text, "Title\n\nSome bold and it and code.\n");
        assert!(has(&r, Kind::Heading(1), "Title"));
        assert!(has(&r, Kind::Bold, "bold"));
        assert!(has(&r, Kind::Italic, "it"));
        assert!(has(&r, Kind::Code, "code"));
    }

    #[test]
    fn lists_have_bullets_numbers_and_depth() {
        let r = render("- a\n- b\n  - c\n\n1. x\n2. y\n");
        assert!(r.text.contains("• a\n• b\n• c\n"), "{:?}", r.text);
        assert!(r.text.contains("1. x\n2. y"), "{:?}", r.text);
        assert!(
            r.spans
                .iter()
                .any(|s| s.kind == Kind::Item(2) && r.text[s.start..s.end].starts_with("• c"))
        );
    }

    #[test]
    fn links_record_targets() {
        let r = render("see [docs](https://example.com/x) now\n");
        assert_eq!(r.text, "see docs now\n");
        assert_eq!(r.links.len(), 1);
        assert_eq!(r.links[0].1, "https://example.com/x");
        assert_eq!(&r.text[r.links[0].0.start..r.links[0].0.end], "docs");
    }

    #[test]
    fn table_cells_keep_bold_italic_code_and_links() {
        let src = "| H | B |\n|---|---|\n| **bold** and `code` | see [the docs](https://example.com/x) now |\n";
        let r = render(src);
        let text_of = |sp: &Span| r.text[sp.start..sp.end].to_string();
        let of_kind = |k: Kind| r.spans.iter().filter(|s| s.kind == k).map(&text_of).collect::<Vec<_>>();
        assert_eq!(of_kind(Kind::Code), ["code"]);
        assert!(of_kind(Kind::Bold).contains(&"bold".to_string()));
        assert_eq!(r.links.len(), 1);
        assert_eq!(r.links[0].1, "https://example.com/x");
        assert_eq!(text_of(&r.links[0].0), "the docs");
    }

    #[test]
    fn styled_spans_survive_wrapping() {
        // A link long enough to wrap: every piece must be a link span and no text may leak.
        let src = "| H | B |\n|---|---|\n| a | start [one two three four five six seven](https://e.com/) end |\n";
        for cols in [20, 30, 100] {
            let r = render_with(
                src,
                RenderOpts {
                    table_cols: cols,
                    ..Default::default()
                },
            );
            assert!(!r.links.is_empty(), "cols={cols}");
            let linked: Vec<String> = r
                .links
                .iter()
                .map(|(s, _)| r.text[s.start..s.end].to_string())
                .collect();
            let joined = linked.join(" ");
            for w in ["one", "two", "three", "four", "five", "six", "seven"] {
                assert!(joined.contains(w), "cols={cols}: {w} not linked in {linked:?}");
            }
            assert!(
                !joined.contains("start") && !joined.contains("end"),
                "cols={cols}: {linked:?}"
            );
            assert!(r.links.iter().all(|(_, u)| u == "https://e.com/"));
        }
    }

    #[test]
    fn html_inline_in_table_cell() {
        let r = render("| A |\n|---|\n| <b>hi</b> <a href=\"https://e.com/\">go</a> |\n");
        assert!(
            r.spans
                .iter()
                .any(|s| s.kind == Kind::Bold && &r.text[s.start..s.end] == "hi")
        );
        assert_eq!(r.links.len(), 1);
        assert_eq!(&r.text[r.links[0].0.start..r.links[0].0.end], "go");
    }

    #[test]
    fn wide_table_wraps_cells_within_width() {
        let long = "word ".repeat(60);
        let src = format!("| A | B |\n|---|---|\n| short | {long} |\n| x | y |\n");
        let r = render(&src);
        for line in r.text.lines() {
            assert!(line.chars().count() <= MAX_TABLE_WIDTH, "line too wide: {line:?}");
        }
        assert!(r.text.matches("word").count() == 60, "no text lost");
        let txt = |s: &str, w| {
            let c: Vec<char> = s.chars().collect();
            wrap_cell(&c, w)
                .iter()
                .map(|l| l.iter().map(|e| e.map_or(' ', |k| c[k])).collect::<String>())
                .collect::<Vec<_>>()
        };
        assert_eq!(txt("abcdefghij", 4), ["abcd", "efgh", "ij"]);
        assert_eq!(txt("aa  bb\ncc", 5), ["aa bb", "cc"]);
        for cols in [30, 45, 60, 140] {
            let r = render_with(
                &src,
                RenderOpts {
                    table_cols: cols,
                    ..Default::default()
                },
            );
            assert!(r.text.lines().all(|l| l.chars().count() <= cols), "cols={cols}");
            assert_eq!(r.text.matches("word").count(), 60);
        }
    }

    #[test]
    fn table_is_aligned() {
        let r = render("| a | bbb |\n|---|---|\n| 1 | 2 |\n");
        let lines: Vec<&str> = r.text.lines().collect();
        assert_eq!(lines[0], "a │ bbb");
        assert!(lines[1].contains('┼'));
        assert_eq!(lines[2], "1 │ 2  ");
        assert!(r.spans.iter().any(|s| s.kind == Kind::Table));
    }

    #[test]
    fn code_block_keeps_content_verbatim() {
        let r = render("```\n**x**\n  y\n```\n\nafter\n");
        assert!(r.text.starts_with("**x**\n  y\n"), "{:?}", r.text);
        assert!(r.spans.iter().any(|s| s.kind == Kind::CodeBlock));
        assert!(!r.spans.iter().any(|s| s.kind == Kind::Bold));
    }

    #[test]
    fn quote_rule_and_tasks() {
        let r = render("> q\n\n---\n\n- [x] done\n- [ ] todo\n");
        assert!(r.spans.iter().any(|s| s.kind == Kind::Quote));
        assert!(r.spans.iter().any(|s| s.kind == Kind::Rule));
        assert!(r.text.contains("☑ done") && r.text.contains("☐ todo"), "{:?}", r.text);
    }

    #[test]
    fn github_style_anchors() {
        let r = render(
            "# Quickstart for pip consumers\n\n## Running Tests (in a framework repo checkout)\n\n## Dup\n\n## Dup\n",
        );
        let slugs: Vec<&str> = r.anchors.iter().map(|(s, _)| s.as_str()).collect();
        assert_eq!(
            slugs,
            [
                "quickstart-for-pip-consumers",
                "running-tests-in-a-framework-repo-checkout",
                "dup",
                "dup-1"
            ]
        );
        assert_eq!(&r.text[r.anchors[0].1..r.anchors[0].1 + 10], "Quickstart");
    }

    #[test]
    fn local_images_become_placeholders_remote_stay_links() {
        let r = render("a ![Topo *map*](./assets/t.svg) b ![x](https://e.com/i.png) c\n");
        assert_eq!(r.images.len(), 1);
        assert_eq!(file_url(&r.images[0]), "./assets/t.svg");
        assert_eq!(r.images[0].alt, "Topo map");
        assert_eq!(&r.text[r.images[0].byte..r.images[0].byte + 3], "\u{FFFC}");
        assert_eq!(r.links.len(), 1);
        assert!(r.text.contains("a \u{FFFC} b x c"), "{:?}", r.text);
    }

    #[test]
    fn spans_within_text_and_on_char_boundaries() {
        let r = render("é **ü** — [x](y)\n\n| é | ü |\n|---|---|\n| 1 | 2 |\n");
        for s in &r.spans {
            assert!(s.end <= r.text.len());
            assert!(r.text.is_char_boundary(s.start) && r.text.is_char_boundary(s.end));
        }
    }

    // ---- syntax highlighting

    #[test]
    fn fenced_code_is_highlighted_inside_the_code_block_only() {
        let r = render("before\n\n```rust\nfn main() { let x = 1; }\n```\n\nafter\n");
        let cb = r.spans.iter().find(|s| s.kind == Kind::CodeBlock).unwrap();
        let syn: Vec<_> = r.spans.iter().filter(|s| matches!(s.kind, Kind::Syn(_))).collect();
        assert!(syn.len() >= 4, "{} syntax runs", syn.len());
        assert!(syn.iter().all(|s| s.start >= cb.start && s.end <= cb.end));
        assert!(!r.palette.is_empty());
        for s in &r.spans {
            if let Kind::Syn(i) = s.kind {
                assert!((i as usize) < r.palette.len());
            }
        }
    }

    #[test]
    fn unknown_language_is_not_highlighted_and_theme_changes_palette() {
        let r = render("```nosuchlang\nabc\n```\n");
        assert!(!r.spans.iter().any(|s| matches!(s.kind, Kind::Syn(_))));
        let src = "```rust\nfn f() {}\n```\n";
        let (d, l) = (
            render_with(
                src,
                RenderOpts {
                    dark: true,
                    ..Default::default()
                },
            ),
            render_with(
                src,
                RenderOpts {
                    dark: false,
                    ..Default::default()
                },
            ),
        );
        assert_ne!(d.palette, l.palette);
    }

    // ---- GitHub alerts

    #[test]
    fn github_alerts_get_a_title_and_kind() {
        for (k, title, idx) in [
            ("NOTE", "Note", 0u8),
            ("TIP", "Tip", 1),
            ("IMPORTANT", "Important", 2),
            ("WARNING", "Warning", 3),
            ("CAUTION", "Caution", 4),
        ] {
            let r = render(&format!("> [!{k}]\n> body text\n"));
            assert!(
                r.text.contains(title) && r.text.contains("body text"),
                "{k}: {:?}",
                r.text
            );
            assert!(!r.text.contains("[!"), "{k}: marker must be removed: {:?}", r.text);
            assert!(r.spans.iter().any(|s| s.kind == Kind::Alert(idx)), "{k}");
            assert!(r.spans.iter().any(|s| s.kind == Kind::AlertTitle(idx)), "{k}");
        }
        // a normal quote is not an alert
        let r = render("> just a quote\n");
        assert!(!r.spans.iter().any(|s| matches!(s.kind, Kind::Alert(_))));
    }

    // ---- raw HTML

    #[test]
    fn html_inline_tags_are_styled_and_text_kept() {
        let r = render("x <b>bold</b> <i>it</i> <code>c</code> <sup>2</sup> <a href=\"https://e.com\">link</a> y\n");
        assert!(has(&r, Kind::Bold, "bold") && has(&r, Kind::Italic, "it") && has(&r, Kind::Code, "c"));
        assert!(has(&r, Kind::Sup, "2"));
        assert_eq!(r.links.len(), 1);
        assert_eq!(r.links[0].1, "https://e.com");
        assert!(!r.text.contains('<'), "{:?}", r.text);
    }

    #[test]
    fn html_centered_block_with_local_image_and_br() {
        let r = render(
            "<p align=\"center\">\n  <img src=\"./logo.png\" alt=\"Logo\" width=\"100\">\n  <br>\n  <b>Title</b>\n</p>\n\nnext\n",
        );
        assert_eq!(r.images.len(), 1);
        assert_eq!(file_url(&r.images[0]), "./logo.png");
        assert!(r.spans.iter().any(|s| s.kind == Kind::Center));
        assert!(has(&r, Kind::Bold, "Title"));
        assert!(!r.text.contains('<'));
    }

    #[test]
    fn html_remote_image_is_a_link_never_loaded() {
        let r = render("<img src=\"https://example.com/badge.svg\" alt=\"build\">\n");
        assert!(r.images.is_empty());
        assert_eq!(r.links.len(), 1);
        assert!(r.text.contains("build"));
    }

    #[test]
    fn html_script_style_and_comments_are_dropped() {
        let r = render("a\n\n<script>alert('x')</script>\n\n<style>p{color:red}</style>\n\n<!-- secret -->\n\nb\n");
        for bad in ["alert", "color", "secret", "<script", "<style"] {
            assert!(!r.text.contains(bad), "{bad} leaked: {:?}", r.text);
        }
        assert!(r.text.contains('a') && r.text.contains('b'));
    }

    #[test]
    fn html_lists_headings_details_table_and_pre() {
        let r = render(
            "<h2>Head</h2>\n\n<ul>\n<li>one</li>\n<li>two</li>\n</ul>\n\n<details>\n<summary>More</summary>\n\nhidden body\n\n</details>\n\n<table><tr><th>A</th><th>B</th></tr><tr><td>1</td><td>2</td></tr></table>\n\n<pre><code class=\"language-rust\">fn x() {}\n</code></pre>\n",
        );
        assert!(has(&r, Kind::Heading(2), "Head"));
        assert!(r.text.contains("• one") && r.text.contains("• two"), "{:?}", r.text);
        assert!(r.text.contains("▸ More") && r.text.contains("hidden body"));
        assert!(r.text.contains("A  │  B") && r.text.contains("1  │  2"), "{:?}", r.text);
        assert!(r.spans.iter().any(|s| s.kind == Kind::CodeBlock));
        assert!(
            r.spans.iter().any(|s| matches!(s.kind, Kind::Syn(_))),
            "html <pre><code class=language-rust> highlighted"
        );
        assert!(r.anchors.iter().any(|(s, _)| s == "head"));
    }

    #[test]
    fn html_unbalanced_and_hostile_input_is_safe() {
        for s in [
            "<b>unclosed",
            "</b></i></p>",
            "<div><div><div>",
            "<a href='javascript:x'>t</a>",
            "<img>",
            "<<>>",
            "<table><td>x",
            "<li>orphan",
            "<pre>no end",
            "<script>never closed",
        ] {
            let r = render(s);
            for sp in &r.spans {
                assert!(sp.start <= sp.end && sp.end <= r.text.len(), "{s:?}");
                assert!(
                    r.text.is_char_boundary(sp.start) && r.text.is_char_boundary(sp.end),
                    "{s:?}"
                );
            }
        }
        // javascript: href is kept as a link target; the viewer's link policy refuses it
        let r = render("<a href='javascript:x'>t</a>");
        assert_eq!(r.links[0].1, "javascript:x");
    }

    // ---- math

    #[test]
    fn inline_and_display_math_become_svg_images() {
        let r = render("Euler: $e^{i\\pi}+1=0$ done.\n\n$$\\frac{a}{b}$$\n");
        let svgs: Vec<_> = r
            .images
            .iter()
            .filter(|i| matches!(i.source, ImageSource::Svg { .. }))
            .collect();
        assert_eq!(svgs.len(), 2, "{:?}", r.text);
        for i in &svgs {
            match &i.source {
                ImageSource::Svg { svg, themed } => {
                    assert!(svg.contains("<svg") && *themed);
                }
                _ => unreachable!(),
            }
            assert_eq!(&r.text[i.byte..i.byte + 3], "\u{FFFC}");
        }
        assert!(
            r.spans.iter().any(|s| s.kind == Kind::Center),
            "display math is centred"
        );
    }

    #[test]
    fn math_colour_follows_theme_and_bad_math_falls_back_to_source() {
        let src = "$x^2$\n";
        let get = |dark| match &render_with(
            src,
            RenderOpts {
                dark,
                ..Default::default()
            },
        )
        .images[0]
            .source
        {
            ImageSource::Svg { svg, .. } => svg.clone(),
            _ => panic!(),
        };
        assert_ne!(get(true), get(false));
        let r = render("bad: $\\notacommand{ $\n");
        assert!(r.images.is_empty() || r.text.contains("notacommand"));
    }

    #[test]
    fn math_in_table_cell_stays_text() {
        let r = render("| a |\n|---|\n| $x^2$ |\n");
        assert!(r.images.is_empty());
        assert!(r.text.contains("x^2"));
    }

    // ---- span coalescing

    #[test]
    fn nested_unclosed_html_tags_merge_into_one_span() {
        let r = render(&format!("{}unclosed\n", "<b>".repeat(5000)));
        let bold = r.spans.iter().filter(|s| s.kind == Kind::Bold).count();
        assert_eq!(bold, 1, "5000 nested bold spans must collapse to one");
        // different kinds are never merged, separate ranges stay separate
        let r = render("**a** x **b**\n");
        assert_eq!(r.spans.iter().filter(|s| s.kind == Kind::Bold).count(), 2);
    }

    // ---- line-length safety valve

    #[test]
    fn absurdly_long_lines_are_broken() {
        let r = render(&format!("```text\n{}\n```\n", "word ".repeat(200_000)));
        let longest = r.text.lines().map(|l| l.len()).max().unwrap();
        assert!(longest <= MAX_CODE_LINE + 8, "longest code line {longest}");
        let r = render(&format!("{}\n", "word ".repeat(100_000)));
        let longest = r.text.lines().map(|l| l.len()).max().unwrap();
        assert!(longest <= MAX_TEXT_LINE + 8, "longest prose line {longest}");
        // ordinary documents are untouched
        let r = render("a normal line of text\n\n```\ncode line\n```\n");
        assert_eq!(r.text, "a normal line of text\n\ncode line\n");
    }

    #[test]
    fn long_line_breaking_keeps_spans_valid_and_text_content() {
        let src = format!("```rust\n{}\n```\n", "let x = 1; ".repeat(2000));
        let r = render(&src);
        for s in &r.spans {
            assert!(s.end <= r.text.len() && r.text.is_char_boundary(s.start) && r.text.is_char_boundary(s.end));
        }
        assert_eq!(r.text.replace('\n', "").len(), "let x = 1; ".repeat(2000).len());
    }

    // ---- limits

    #[test]
    fn oversized_math_and_diagrams_fall_back_to_source() {
        let big = "x+".repeat(MAX_MATH_SRC);
        let r = render(&format!("$${big}1$$\n"));
        assert!(r.images.is_empty());
        assert!(r.text.contains("x+x+"));
        let r = render(&format!(
            "```mermaid\ngraph TD\n{}\n```\n",
            "  A --> B\n".repeat(MAX_MERMAID_SRC / 10)
        ));
        assert!(r.images.is_empty(), "oversized diagram must not be rendered");
        assert!(r.text.contains("A --> B"), "source stays visible");
    }

    #[test]
    fn parallel_highlight_is_deterministic_and_matches_serial() {
        let src: String = (0..40)
            .map(|i| {
                format!("```rust\nfn f{i}() {{ let a = {i}; }}\n```\n\n```python\ndef g{i}(): return {i}\n```\n\n")
            })
            .collect();
        let a = render(&src);
        let b = render(&src);
        assert_eq!(a.spans, b.spans);
        assert_eq!(a.palette, b.palette);
        // every code block got coloured
        let blocks = a.spans.iter().filter(|s| s.kind == Kind::CodeBlock).count();
        assert_eq!(blocks, 80);
        let mut coloured = 0;
        for cb in a.spans.iter().filter(|s| s.kind == Kind::CodeBlock) {
            if a.spans
                .iter()
                .any(|s| matches!(s.kind, Kind::Syn(_)) && s.start >= cb.start && s.end <= cb.end)
            {
                coloured += 1;
            }
        }
        assert_eq!(coloured, 80);
    }

    // ---- mermaid

    #[test]
    fn mermaid_fence_becomes_a_diagram_and_others_do_not() {
        let r = render("```mermaid\nflowchart LR\n  A --> B\n```\n\n```text\nflowchart LR\n```\n");
        assert_eq!(r.images.len(), 1);
        assert!(matches!(&r.images[0].source, ImageSource::Svg { themed: true, .. }));
        assert!(
            !r.text.contains("A --> B"),
            "diagram source must be replaced: {:?}",
            r.text
        );
        assert!(r.text.contains("flowchart LR"), "ordinary code block stays");
    }

    #[test]
    fn broken_mermaid_falls_back_to_the_code_block() {
        let r = render("```mermaid\nthis is not a diagram @@@ \n```\n");
        // either it renders something or it shows the source; it must never vanish
        assert!(!r.images.is_empty() || r.text.contains("not a diagram"));
    }

    #[test]
    fn mermaid_theme_follows_dark_flag() {
        let src = "```mermaid\nflowchart LR\n  A --> B\n```\n";
        let svg = |dark| match &render_with(
            src,
            RenderOpts {
                dark,
                ..Default::default()
            },
        )
        .images[0]
            .source
        {
            ImageSource::Svg { svg, .. } => svg.clone(),
            _ => panic!(),
        };
        assert_ne!(svg(true), svg(false));
    }
}
