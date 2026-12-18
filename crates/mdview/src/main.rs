//! Prototype: fast Markdown viewer on GTK4/libadwaita.
//!
//! Two panes in a stack:
//!   * Preview (default): rendered Markdown, markup removed. Read-only by construction:
//!     the view is never editable and has no edit path.
//!   * Source: the Markdown text with styling. Editing, if added, belongs only here.
//!
//! Loading: parse/render on a worker thread, insert text in slices so the UI keeps
//! drawing, and apply tags only to chunks near the viewport.
//! `--bench` times load + jumps in both panes, then exits. `--source` starts in Source.

use adw::prelude::*;
use gtk::{glib, glib::translate::IntoGlib, pango};
use mdcore::{Kind, Span};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::{Duration, Instant},
};

/// A paintable with a fixed size whose picture can be set later. Generated images (math,
/// diagrams) are inserted into the text buffer as these: they cost almost nothing (no
/// widget), reserve their final size immediately, and are filled in when decoded.
mod swap {
    use gtk::{gdk, glib, prelude::*, subclass::prelude::*};
    use std::cell::{Cell, RefCell};

    mod imp {
        use super::*;

        #[derive(Default)]
        pub struct SwapPaintable {
            pub tex: RefCell<Option<gdk::Texture>>,
            pub w: Cell<i32>,
            pub h: Cell<i32>,
        }

        #[glib::object_subclass]
        impl ObjectSubclass for SwapPaintable {
            const NAME: &'static str = "MdviewSwapPaintable";
            type Type = super::SwapPaintable;
            type ParentType = glib::Object;
            type Interfaces = (gdk::Paintable,);
        }

        impl ObjectImpl for SwapPaintable {}

        impl PaintableImpl for SwapPaintable {
            fn intrinsic_width(&self) -> i32 {
                self.w.get()
            }
            fn intrinsic_height(&self) -> i32 {
                self.h.get()
            }
            fn snapshot(&self, snapshot: &gdk::Snapshot, width: f64, height: f64) {
                if let Some(t) = self.tex.borrow().as_ref() {
                    t.snapshot(snapshot, width, height);
                }
            }
            fn flags(&self) -> gdk::PaintableFlags {
                gdk::PaintableFlags::SIZE // GDK_PAINTABLE_STATIC_SIZE: the picture changes once, the size never
            }
        }
    }

    glib::wrapper! {
        pub struct SwapPaintable(ObjectSubclass<imp::SwapPaintable>) @implements gdk::Paintable;
    }

    impl SwapPaintable {
        pub fn new(w: i32, h: i32) -> Self {
            let p: Self = glib::Object::new();
            p.imp().w.set(w.max(1));
            p.imp().h.set(h.max(1));
            p
        }

        pub fn set_texture(&self, t: gdk::Texture) {
            *self.imp().tex.borrow_mut() = Some(t);
            self.invalidate_contents();
        }
    }
}
use swap::SwapPaintable;

/// A boxed local future: what the async navigation/load closures return.
type Fut = std::pin::Pin<Box<dyn std::future::Future<Output = ()>>>;
/// Called with the URL of a clicked link; set once the window exists.
type LinkHandler = Rc<dyn Fn(&str)>;
type LinkHandlerCell = Rc<RefCell<Option<LinkHandler>>>;
/// Reports timing stats for a pane (bench/test output).
type ReportFn = Rc<dyn Fn(&str, Mode)>;

const CHUNK: usize = 8192; // chars per tagging chunk
const MARGIN: usize = 3; // chunks above/below the viewport
const SLICE: usize = 256 * 1024; // bytes inserted per main-loop turn

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    Preview,
    Source,
}

struct Doc {
    spans: Vec<Span>, // char offsets, sorted, each <= CHUNK long
    tagged: Vec<bool>,
    tags: HashMap<Kind, gtk::TextTag>,
    tag_ms: f64,
    tag_calls: usize,
    loaded: usize, // chars inserted so far
    done: bool,
    /// Images whose anchor exists but are not decoded yet, sorted by char offset. They are
    /// decoded when their chunk nears the viewport, like tagging (cost independent of size).
    pending_images: Vec<PendingImg>,
    /// Images chosen for loading, started a few at a time by a driver task.
    ready_images: std::collections::VecDeque<PendingImg>,
    driver_running: bool,
    base_file: String,
    doc_gen: u32, // mirrors Pane::generation; lets queued loads notice a reload
}

/// Where a decoded image goes: file images get a widget (tooltips, theme filter, fallback
/// label); generated ones (math, diagrams) get a swappable inline paintable.
enum Target {
    Widget(gtk::Box),
    Paint(SwapPaintable),
}

struct PendingImg {
    off: usize,
    target: Target,
    src: mdcore::ImageSource,
    alt: String,
}

struct Pane {
    mode: Mode,
    buf: gtk::TextBuffer,
    view: gtk::TextView,
    scrolled: gtk::ScrolledWindow,
    doc: Rc<RefCell<Doc>>,
    links: Rc<RefCell<Vec<(Span, String)>>>, // char offsets, sorted
    schedule: Rc<dyn Fn()>,
    started: Cell<bool>,                      // load kicked off
    generation: Cell<u32>,                    // bumped on reload so in-flight loads abandon themselves
    anchors: RefCell<HashMap<String, usize>>, // heading slug -> char offset (Preview only)
    /// Called with the URL of a clicked link (set once the window exists).
    on_link: LinkHandlerCell,
}

impl Pane {
    /// Drop all content and load state (used by reload). The pane reloads lazily.
    fn reset(&self) {
        self.generation.set(self.generation.get().wrapping_add(1));
        self.buf.set_text("");
        {
            let mut d = self.doc.borrow_mut();
            d.spans.clear();
            d.tagged.clear();
            d.loaded = 0;
            d.done = false;
            d.pending_images.clear();
            d.ready_images.clear();
            d.doc_gen = self.generation.get();
        }
        self.links.borrow_mut().clear();
        self.anchors.borrow_mut().clear();
        // Syntax colours are per document (and per theme): drop their tags with the text.
        {
            let mut d = self.doc.borrow_mut();
            let syn: Vec<Kind> = d.tags.keys().copied().filter(|k| matches!(k, Kind::Syn(_))).collect();
            for k in syn {
                if let Some(tag) = d.tags.remove(&k) {
                    self.buf.tag_table().remove(&tag);
                }
            }
        }
        self.started.set(false);
    }
}

/// What the worker thread hands back. Plain data, `Send`.
struct Payload {
    text: String,
    spans: Vec<Span>,
    links: Vec<(Span, String)>,
    anchors: Vec<(String, usize)>,             // char offsets
    images: Vec<mdcore::ImageRef>,             // byte offsets of U+FFFC placeholders
    palette: Vec<mdcore::highlight::SynStyle>, // colours for Kind::Syn(i)
    work_ms: f64,
}

/// `base` is the view's own left/right margin: a tag's margin replaces it, so tag
/// margins must include it or indented blocks would sit left of the paragraphs.
fn make_tags(buf: &gtk::TextBuffer, base: i32) -> HashMap<Kind, gtk::TextTag> {
    let mut m = HashMap::new();
    let mut add = |k: Kind, tag: gtk::TextTag| {
        buf.tag_table().add(&tag);
        m.insert(k, tag);
    };
    let mono = |name: &str| gtk::TextTag::builder().name(name).family("monospace").build();
    // Tags created later win on conflicting properties: outer constructs first.
    let quote = gtk::TextTag::builder()
        .name("quote")
        .foreground("#77767b")
        .left_margin(base + 16)
        .build();
    add(Kind::Quote, quote);
    for d in 1..=8u8 {
        let margin = base + 24 * d as i32;
        add(
            Kind::Item(d),
            gtk::TextTag::builder()
                .name(format!("item{d}"))
                .left_margin(margin)
                .indent(-18)
                .build(),
        );
    }
    for (lvl, scale) in [(1u8, 1.8), (2, 1.5), (3, 1.3), (4, 1.15), (5, 1.05), (6, 1.0)] {
        add(
            Kind::Heading(lvl),
            gtk::TextTag::builder()
                .name(format!("h{lvl}"))
                .weight(pango::Weight::Bold.into_glib())
                .scale(scale)
                .pixels_above_lines(if lvl <= 2 { 6 } else { 2 })
                .build(),
        );
    }
    add(
        Kind::Bold,
        gtk::TextTag::builder()
            .name("bold")
            .weight(pango::Weight::Bold.into_glib())
            .build(),
    );
    add(
        Kind::Italic,
        gtk::TextTag::builder()
            .name("italic")
            .style(pango::Style::Italic)
            .build(),
    );
    add(
        Kind::Strike,
        gtk::TextTag::builder().name("strike").strikethrough(true).build(),
    );
    let code = mono("code");
    code.set_background(Some("rgba(128,128,128,0.18)"));
    add(Kind::Code, code);
    let cb = mono("codeblock");
    cb.set_paragraph_background(Some("rgba(128,128,128,0.14)"));
    cb.set_left_margin(base + 8);
    cb.set_right_margin(base);
    add(Kind::CodeBlock, cb);
    add(
        Kind::Link,
        gtk::TextTag::builder()
            .name("link")
            .foreground("#3584e4")
            .underline(pango::Underline::Single)
            .build(),
    );
    add(
        Kind::Rule,
        gtk::TextTag::builder().name("rule").foreground("#9a9996").build(),
    );
    // GitHub alerts: tinted block + coloured bold title (note, tip, important, warning, caution).
    for (i, (name, hex, tint)) in [
        ("note", "#3584e4", "rgba(53,132,228,0.12)"),
        ("tip", "#26a269", "rgba(38,162,105,0.12)"),
        ("important", "#9141ac", "rgba(145,65,172,0.14)"),
        ("warning", "#cd9309", "rgba(205,147,9,0.14)"),
        ("caution", "#e01b24", "rgba(224,27,36,0.12)"),
    ]
    .into_iter()
    .enumerate()
    {
        let alert = gtk::TextTag::builder()
            .name(format!("alert-{name}"))
            .left_margin(base + 16)
            .build();
        alert.set_paragraph_background(Some(tint));
        add(Kind::Alert(i as u8), alert);
        add(
            Kind::AlertTitle(i as u8),
            gtk::TextTag::builder()
                .name(format!("alert-title-{name}"))
                .foreground(hex)
                .weight(pango::Weight::Bold.into_glib())
                .build(),
        );
    }
    add(
        Kind::Underline,
        gtk::TextTag::builder()
            .name("underline")
            .underline(pango::Underline::Single)
            .build(),
    );
    add(
        Kind::Sup,
        gtk::TextTag::builder().name("sup").rise(5 * 1024).scale(0.75).build(),
    );
    add(
        Kind::Sub,
        gtk::TextTag::builder().name("sub").rise(-3 * 1024).scale(0.75).build(),
    );
    add(
        Kind::Center,
        gtk::TextTag::builder()
            .name("center")
            .justification(gtk::Justification::Center)
            .build(),
    );
    // No extra inter-line spacing, so the │ rules of wrapped table rows join up.
    add(
        Kind::Table,
        gtk::TextTag::builder()
            .name("table")
            .family("monospace")
            .pixels_below_lines(0)
            .pixels_above_lines(0)
            .build(),
    );
    add(
        Kind::Meta,
        gtk::TextTag::builder()
            .name("meta")
            .foreground("#9a9996")
            .family("monospace")
            .build(),
    );
    add(Kind::Math, mono("math"));
    m
}

fn tag_chunk(buf: &gtk::TextBuffer, doc: &mut Doc, c: usize) {
    let (cs, ce) = (c * CHUNK, (c + 1) * CHUNK);
    let hi = doc.spans.partition_point(|s| s.start < ce);
    let lo = doc.spans.partition_point(|s| s.start < cs);
    for s in &doc.spans[lo..hi] {
        if let Some(tag) = doc.tags.get(&s.kind) {
            buf.apply_tag(
                tag,
                &buf.iter_at_offset(s.start as i32),
                &buf.iter_at_offset(s.end as i32),
            );
            doc.tag_calls += 1;
        }
    }
    doc.tagged[c] = true;
}

fn update_visible(view: &gtk::TextView, buf: &gtk::TextBuffer, doc: &Rc<RefCell<Doc>>) {
    let r = view.visible_rect();
    if r.height() == 0 {
        return; // not allocated yet
    }
    // line_at_y uses the buffer's line-height index, so it works even for lines
    // GTK has not laid out yet (iter_at_location does not).
    let top = view.line_at_y(r.y()).0.offset().max(0) as usize;
    let bot = view.line_at_y(r.y() + r.height()).0.offset().max(0) as usize;
    let nchunks = doc.borrow().tagged.len();
    if nchunks == 0 {
        return;
    }
    let c0 = (top / CHUNK).saturating_sub(MARGIN);
    let c1 = ((bot / CHUNK) + MARGIN).min(nchunks - 1);
    let t = Instant::now();
    let mut d = doc.borrow_mut();
    for c in c0..=c1 {
        // only chunks whose text has fully arrived
        if !d.tagged[c] && (d.done || (c + 1) * CHUNK <= d.loaded) {
            tag_chunk(buf, &mut d, c);
        }
    }
    d.tag_ms += t.elapsed().as_secs_f64() * 1e3;
    // Start decoding images near the viewport. "Near" is measured in pixels (a page of
    // formulas can be a few thousand characters but many screens tall): within 1.5
    // screens above/below. y grows with the char offset, so a binary search finds the
    // window with O(log n) layout lookups.
    let (y_lo, y_hi) = (r.y() - r.height() * 3 / 2, r.y() + r.height() + r.height() * 3 / 2);
    let y_of = |off: usize| view.iter_location(&buf.iter_at_offset(off as i32)).y();
    let a = d.pending_images.partition_point(|p| y_of(p.off) < y_lo);
    let b = d.pending_images.partition_point(|p| y_of(p.off) <= y_hi);
    let ready: Vec<PendingImg> = d.pending_images.drain(a..b.max(a)).collect();
    d.ready_images.extend(ready);
    if d.driver_running || d.ready_images.is_empty() {
        return;
    }
    d.driver_running = true;
    let (queued_gen, base) = (d.doc_gen, d.base_file.clone());
    drop(d);
    // Start images a few at a time: creating each widget costs main-thread time, and
    // ~100 at once would be a visible stall.
    let doc = doc.clone();
    glib::spawn_future_local(async move {
        let mut started = 0;
        loop {
            let next = {
                let mut d = doc.borrow_mut();
                if d.doc_gen != queued_gen {
                    return; // reloaded: this load belongs to a discarded document
                }
                let n = d.ready_images.pop_front();
                if n.is_none() {
                    d.driver_running = false;
                }
                n
            };
            let Some(p) = next else { return };
            let (base2, doc2) = (base.clone(), doc.clone());
            glib::spawn_future_local(async move {
                if doc2.borrow().doc_gen != queued_gen {
                    return;
                }
                match &p.target {
                    Target::Widget(holder) => load_image(holder, &base2, &p.src, &p.alt).await,
                    Target::Paint(sp) => load_generated(sp, &p.src).await,
                }
            });
            started += 1;
            if started % 4 == 0 {
                glib::timeout_future(Duration::from_millis(12)).await;
            }
        }
    });
}

/// (mtime, size): cheap way to tell whether the file on disk differs from what we loaded.
type Sig = Option<(Option<std::time::SystemTime>, u64)>;

fn file_sig(path: &str) -> Sig {
    std::fs::metadata(path).ok().map(|m| (m.modified().ok(), m.len()))
}

/// Only these schemes may be handed to the desktop's default handler.
fn is_external_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    ["http://", "https://", "mailto:"].iter().any(|p| lower.starts_with(p))
}

fn open_link(url: &str) {
    // A viewer must not launch arbitrary schemes (file:, javascript:, custom handlers).
    if is_external_url(url) {
        let _ = gtk::gio::AppInfo::launch_default_for_uri(url, gtk::gio::AppLaunchContext::NONE);
    } else {
        eprintln!("not opening link with unsupported scheme: {url}");
    }
}

fn link_at(pane_links: &RefCell<Vec<(Span, String)>>, off: usize) -> Option<String> {
    let l = pane_links.borrow();
    let i = l.partition_point(|(s, _)| s.start <= off);
    l[..i]
        .iter()
        .rev()
        .take(4)
        .find(|(s, _)| off >= s.start && off < s.end)
        .map(|(_, u)| u.clone())
}

fn make_pane(mode: Mode) -> Rc<Pane> {
    let buf = gtk::TextBuffer::new(None);
    let base = if mode == Mode::Preview { 40 } else { 24 };
    let tags = make_tags(&buf, base);
    let doc = Rc::new(RefCell::new(Doc {
        spans: Vec::new(),
        tagged: Vec::new(),
        tags,
        tag_ms: 0.0,
        tag_calls: 0,
        loaded: 0,
        done: false,
        pending_images: Vec::new(),
        ready_images: std::collections::VecDeque::new(),
        driver_running: false,
        base_file: String::new(),
        doc_gen: 0,
    }));
    // Both panes are non-editable: the Preview pane must never be editable, and the
    // Source pane is read-only until an editing layer is added (Source mode only).
    let view = gtk::TextView::builder()
        .buffer(&buf)
        .editable(false)
        .cursor_visible(false)
        .wrap_mode(gtk::WrapMode::WordChar)
        .left_margin(if mode == Mode::Preview { 40 } else { 24 })
        .right_margin(if mode == Mode::Preview { 40 } else { 24 })
        .top_margin(16)
        .bottom_margin(16)
        .pixels_below_lines(if mode == Mode::Preview { 2 } else { 0 })
        .build();
    let scrolled = gtk::ScrolledWindow::builder()
        .child(&view)
        .hexpand(true)
        .vexpand(true)
        .build();
    let links: Rc<RefCell<Vec<(Span, String)>>> = Rc::new(RefCell::new(Vec::new()));
    let on_link: LinkHandlerCell = Rc::new(RefCell::new(None));

    // Never query the viewport inside GTK's layout pass. A one-shot frame-clock tick
    // runs after the previous frame was laid out. Bursts coalesce into one per frame.
    let pending = Rc::new(Cell::new(false));
    let schedule: Rc<dyn Fn()> = {
        let (v, b, d, p) = (view.clone(), buf.clone(), doc.clone(), pending.clone());
        Rc::new(move || {
            if p.replace(true) {
                return;
            }
            let (b, d, p) = (b.clone(), d.clone(), p.clone());
            v.add_tick_callback(move |v, _| {
                p.set(false);
                update_visible(v, &b, &d);
                glib::ControlFlow::Break
            });
        })
    };
    let s1 = schedule.clone();
    scrolled.vadjustment().connect_value_changed(move |_| s1());
    let s2 = schedule.clone();
    scrolled.vadjustment().connect_upper_notify(move |_| s2());

    if mode == Mode::Preview {
        // Clickable links.
        let click = gtk::GestureClick::new();
        let (v, l, h) = (view.clone(), links.clone(), on_link.clone());
        click.connect_released(move |_, _, x, y| {
            if v.buffer().has_selection() {
                return; // user was selecting text
            }
            let (bx, by) = v.window_to_buffer_coords(gtk::TextWindowType::Widget, x as i32, y as i32);
            if let Some(it) = v.iter_at_location(bx, by)
                && let Some(u) = link_at(&l, it.offset() as usize)
            {
                let handler = h.borrow().clone();
                if let Some(handler) = handler {
                    handler(&u);
                }
            }
        });
        view.add_controller(click);
        let motion = gtk::EventControllerMotion::new();
        let (v, l) = (view.clone(), links.clone());
        motion.connect_motion(move |_, x, y| {
            let (bx, by) = v.window_to_buffer_coords(gtk::TextWindowType::Widget, x as i32, y as i32);
            let over = v
                .iter_at_location(bx, by)
                .and_then(|it| link_at(&l, it.offset() as usize))
                .is_some();
            v.set_cursor_from_name(if over { Some("pointer") } else { Some("default") });
        });
        view.add_controller(motion);
    }

    Rc::new(Pane {
        mode,
        buf,
        view,
        scrolled,
        doc,
        links,
        schedule,
        started: Cell::new(false),
        generation: Cell::new(0),
        anchors: RefCell::new(HashMap::new()),
        on_link,
    })
}

/// Table width (in columns) the last render was laid out for.
static TABLE_COLS: AtomicUsize = AtomicUsize::new(0);
/// Whether the last rendered document contains a table (only then does a resize matter).
static HAS_TABLE: AtomicBool = AtomicBool::new(false);

/// How many monospace columns fit in the text view right now (never below 20).
fn table_cols(view: &gtk::TextView) -> usize {
    let width = view.width() - view.left_margin() - view.right_margin();
    if width <= 0 {
        return 100;
    }
    let layout = view.create_pango_layout(Some("0"));
    let mut font = pango::FontDescription::new();
    font.set_family("monospace");
    layout.set_font_description(Some(&font));
    let ch = layout.pixel_size().0.max(1);
    // One column of slack for the scrollbar and rounding.
    ((width / ch) as usize).saturating_sub(2).max(20)
}

/// Parse/render on the worker thread.
fn make_payload(text: String, mode: Mode, dark: bool, table_cols: usize) -> Payload {
    let t = Instant::now();
    match mode {
        Mode::Source => {
            let text = mdcore::sanitize(&text).into_owned();
            let spans = mdcore::to_char_offsets(&text, &mdcore::spans(&text));
            Payload {
                text,
                spans,
                links: Vec::new(),
                anchors: Vec::new(),
                images: Vec::new(),
                palette: Vec::new(),
                work_ms: t.elapsed().as_secs_f64() * 1e3,
            }
        }
        Mode::Preview => {
            let r = mdcore::render_with(&text, mdcore::RenderOpts { dark, table_cols });
            HAS_TABLE.store(r.spans.iter().any(|s| s.kind == Kind::Table), Ordering::Relaxed);
            // Convert spans and link spans to char offsets together, in one sweep.
            let mut all = r.spans.clone();
            all.extend(r.links.iter().map(|(s, _)| *s));
            // Anchors are points: encode as empty spans so they convert in the same sweep.
            all.extend(r.anchors.iter().map(|(_, b)| Span {
                start: *b,
                end: *b,
                kind: Kind::Rule,
            }));
            let conv = mdcore::to_char_offsets(&r.text, &all);
            let (spans, rest) = conv.split_at(r.spans.len());
            let (link_spans, anchor_pts) = rest.split_at(r.links.len());
            let links: Vec<(Span, String)> = link_spans
                .iter()
                .copied()
                .zip(r.links.into_iter().map(|(_, u)| u))
                .collect();
            let anchors: Vec<(String, usize)> = anchor_pts
                .iter()
                .zip(r.anchors)
                .map(|(p, (slug, _))| (slug, p.start))
                .collect();
            Payload {
                text: r.text,
                spans: spans.to_vec(),
                links,
                anchors,
                images: r.images,
                palette: r.palette,
                work_ms: t.elapsed().as_secs_f64() * 1e3,
            }
        }
    }
}

/// The mode button names the view you would switch TO, not the one you are in.
fn mode_caption(current: Mode) -> (&'static str, &'static str) {
    match current {
        Mode::Preview => ("View Source", "Show the Markdown source"),
        Mode::Source => ("View Preview", "Show the rendered preview (read-only)"),
    }
}

/// Where `go()` should take the viewer.
enum Nav {
    Reload,
    /// Same document, new colours (system theme changed): no disk read, banner untouched.
    Rerender,
    To {
        path: String,
        anchor: Option<String>,
    },
    Back,
}

static IMG_OK: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static IMG_FALLBACK: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

const MAX_IMG_W: i32 = 720;
const MAX_IMAGE_FILE: u64 = 40 * 1024 * 1024; // refuse to decode huge image files inline
const MAX_IMAGE_SVG: usize = 2 * 1024 * 1024;

/// Fill an inline image holder; on failure show the alt text instead. Decoding happens
/// on a worker thread (a large PNG or a complex SVG can take 100 ms+).
async fn load_image(holder: &gtk::Box, base_file: &str, src: &mdcore::ImageSource, alt: &str) {
    use gtk::gdk::Texture;
    let fallback = |why: &str| {
        let text = if alt.is_empty() {
            format!("[image: {why}]")
        } else {
            format!("[image: {alt}]")
        };
        let l = gtk::Label::new(Some(&text));
        l.add_css_class("dim-label");
        l.set_tooltip_text(Some(why));
        holder.append(&l);
        IMG_FALLBACK.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    };
    // (decoded texture, path for the widget-loader fallback, recolour-with-theme?, svg?)
    let (decoded, path, recolour, is_svg) = match src {
        mdcore::ImageSource::File(url) => {
            let Some(path) = mdcore::links::resolve_local(std::path::Path::new(base_file), url) else {
                return fallback(&format!("not found: {url}"));
            };
            if std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) > MAX_IMAGE_FILE {
                return fallback(&format!("too large to display inline: {url}"));
            }
            let p = path.clone();
            let d = gtk::gio::spawn_blocking(move || Texture::from_file(&gtk::gio::File::for_path(&p))).await;
            let svg = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("svg"));
            (d, Some(path), svg, svg)
        }
        mdcore::ImageSource::Svg { svg, themed } => {
            if svg.len() > MAX_IMAGE_SVG {
                return fallback("generated image too large");
            }
            let bytes = svg.clone().into_bytes();
            let d = gtk::gio::spawn_blocking(move || Texture::from_bytes(&glib::Bytes::from_owned(bytes))).await;
            (d, None, !*themed, true)
        }
    };
    let pic = match decoded {
        Ok(Ok(tex)) => gtk::Picture::for_paintable(&tex),
        other => {
            if let Ok(Err(e)) = &other {
                eprintln!("image: texture decode failed ({e})");
            }
            match &path {
                // Not decodable off-thread as a texture: try the synchronous widget loader.
                Some(p) => gtk::Picture::for_filename(p),
                None => return fallback("cannot decode generated image"),
            }
        }
    };
    pic.set_can_shrink(true);
    pic.set_halign(gtk::Align::Start);
    match pic.paintable() {
        Some(p) if p.intrinsic_width() > 0 && p.intrinsic_height() > 0 => {
            let (iw, ih) = (p.intrinsic_width(), p.intrinsic_height());
            let w = iw.min(MAX_IMG_W);
            pic.set_size_request(w, (ih as f64 * w as f64 / iw as f64).round() as i32);
        }
        Some(_) => pic.set_size_request(MAX_IMG_W / 2, MAX_IMG_W / 3), // no intrinsic size (e.g. bare SVG)
        None => return fallback("cannot decode image"),
    }
    if !alt.is_empty() {
        pic.set_tooltip_text(Some(alt));
    }
    // Diagrams from files are usually drawn for a white page; the theme CSS adapts them
    // (see build()). Generated math/diagrams are already drawn in the theme's colours.
    if is_svg && recolour {
        holder.add_css_class("mdview-svg");
    }
    holder.append(&pic);
    IMG_OK.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// Decode a generated SVG (math, diagram) off-thread and put it in its inline paintable.
async fn load_generated(target: &SwapPaintable, src: &mdcore::ImageSource) {
    let mdcore::ImageSource::Svg { svg, .. } = src else {
        return;
    };
    if svg.len() > MAX_IMAGE_SVG {
        IMG_FALLBACK.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        return;
    }
    let bytes = svg.clone().into_bytes();
    let decoded =
        gtk::gio::spawn_blocking(move || gtk::gdk::Texture::from_bytes(&glib::Bytes::from_owned(bytes))).await;
    match decoded {
        Ok(Ok(tex)) => {
            target.set_texture(tex);
            IMG_OK.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        other => {
            if let Ok(Err(e)) = &other {
                eprintln!("generated image: decode failed ({e})");
            }
            IMG_FALLBACK.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// Scroll the Preview pane to a heading id. Returns false if there is no such heading.
fn scroll_to_anchor(pane: &Pane, slug: &str) -> bool {
    let off = pane.anchors.borrow().get(slug).copied();
    match off {
        Some(o) => {
            let mut it = pane.buf.iter_at_offset(o as i32);
            pane.view.scroll_to_iter(&mut it, 0.0, true, 0.0, 0.05);
            true
        }
        None => false,
    }
}

/// Insert a payload into a pane in slices, yielding to the main loop in between.
async fn fill_pane(pane: Rc<Pane>, p: Payload, base_file: String, t_start: Instant, title: impl Fn(&str)) {
    let gen_at_start = pane.generation.get();
    let Payload {
        text,
        spans,
        links,
        anchors,
        images,
        palette,
        work_ms,
    } = p;
    let total_chars = text.chars().count();
    *pane.links.borrow_mut() = links;
    {
        // One text tag per distinct syntax colour used in this document.
        let mut d = pane.doc.borrow_mut();
        for (i, st) in palette.iter().enumerate() {
            let tag = gtk::TextTag::builder()
                .name(format!("syn{i}"))
                .foreground(format!("#{:06x}", st.rgb))
                .build();
            if st.bold {
                tag.set_weight(pango::Weight::Bold.into_glib());
            }
            if st.italic {
                tag.set_style(pango::Style::Italic);
            }
            if st.underline {
                tag.set_underline(pango::Underline::Single);
            }
            pane.buf.tag_table().add(&tag);
            d.tags.insert(Kind::Syn(i as u16), tag);
        }
    }
    {
        let mut m = pane.anchors.borrow_mut();
        m.clear();
        for (slug, off) in anchors {
            m.entry(slug).or_insert(off); // first heading wins, as on GitHub
        }
    }
    {
        let mut d = pane.doc.borrow_mut();
        d.spans = spans.iter().copied().filter(|s| s.end - s.start <= CHUNK).collect();
        d.tagged = vec![false; total_chars / CHUNK + 1];
    }
    // Spans longer than a chunk (big code blocks, quotes, tables) are applied once
    // loading is done; the per-chunk pass must not re-apply them.
    let long: Vec<Span> = spans.iter().copied().filter(|s| s.end - s.start > CHUNK).collect();
    eprintln!(
        "[{:?}] worker done at {:.0} ms: {} KB text, {} spans ({} long), {} links, {} images; parse/render+convert {:.1} ms (off main thread)",
        pane.mode,
        t_start.elapsed().as_secs_f64() * 1e3,
        text.len() / 1000,
        spans.len(),
        long.len(),
        pane.links.borrow().len(),
        images.len(),
        work_ms
    );
    {
        let mut d = pane.doc.borrow_mut();
        d.base_file = base_file.clone();
        d.doc_gen = gen_at_start;
    }
    let mut pos = 0;
    let mut next_img = 0;
    let mut worst = 0.0f64;
    let mut queued = 0usize;
    let mut depth_tags: HashMap<i32, gtk::TextTag> = HashMap::new();
    let mut last_yield = Instant::now();
    while pos < text.len() {
        // A slice never crosses an image placeholder: the placeholder char (U+FFFC, one
        // char) is replaced by an inline widget anchor (also one char), so every span
        // offset stays valid.
        let img_at = images.get(next_img).map(|i| i.byte);
        let mut end = (pos + SLICE).min(text.len());
        if let Some(b) = img_at {
            end = end.min(b.max(pos));
        }
        while !text.is_char_boundary(end) {
            end += 1;
        }
        let t = Instant::now();
        if end > pos {
            pane.buf.insert(&mut pane.buf.end_iter(), &text[pos..end]);
            pos = end;
        }
        if img_at == Some(pos) {
            let off = pane.buf.char_count() as usize;
            let img = &images[next_img];
            let target = match &img.source {
                mdcore::ImageSource::Svg { svg, .. } => {
                    // Generated image: an inline paintable of the final size (no widget).
                    let (w, h) = mdcore::svg::size_hint(svg).unwrap_or((64, 24));
                    let w2 = w.min(MAX_IMG_W);
                    let sp = SwapPaintable::new(w2, (h as f64 * w2 as f64 / w as f64).round() as i32);
                    pane.buf.insert_paintable(&mut pane.buf.end_iter(), &sp);
                    Target::Paint(sp)
                }
                mdcore::ImageSource::File(_) => {
                    let mut it = pane.buf.end_iter();
                    let anchor = pane.buf.create_child_anchor(&mut it);
                    let holder = gtk::Box::new(gtk::Orientation::Vertical, 0);
                    pane.view.add_child_at_anchor(&holder, &anchor);
                    Target::Widget(holder)
                }
            };
            if img.depth_pt > 0.05 {
                // Inline formula with a descender: GTK puts the image's bottom on the text
                // baseline, so lower it by its depth (Pango `rise`, 1024 units per pixel).
                let px = (img.depth_pt as f64 * 96.0 / 72.0 * 4.0).round() / 4.0;
                let key = (px * 4.0) as i32;
                let tag = depth_tags.entry(key).or_insert_with(|| {
                    // Reuse the table's tag when an earlier load already made it: applying a
                    // tag object that is not the registered one is invalid in GTK.
                    let name = format!("rise{key}");
                    pane.buf.tag_table().lookup(&name).unwrap_or_else(|| {
                        let t = gtk::TextTag::builder()
                            .name(&name)
                            .rise(-((px * 1024.0) as i32))
                            .build();
                        pane.buf.tag_table().add(&t);
                        t
                    })
                });
                let end = pane.buf.end_iter();
                let mut start = end;
                start.backward_char();
                pane.buf.apply_tag(tag, &start, &end);
            }
            pane.doc.borrow_mut().pending_images.push(PendingImg {
                off,
                target,
                src: img.source.clone(),
                alt: img.alt.clone(),
            });
            queued += 1;
            pos += '\u{FFFC}'.len_utf8();
            next_img += 1;
        }
        worst = worst.max(t.elapsed().as_secs_f64() * 1e3);
        pane.doc.borrow_mut().loaded = pane.buf.char_count() as usize;
        // Yield to the main loop about every 8 ms (not per image: a document can hold
        // thousands), so frames and input keep flowing during a big load.
        if last_yield.elapsed() >= Duration::from_millis(8) || pos >= text.len() {
            (pane.schedule)();
            title(&format!("loading... {}%", pos * 100 / text.len().max(1)));
            glib::timeout_future(Duration::from_millis(1)).await;
            last_yield = Instant::now();
            if pane.generation.get() != gen_at_start {
                return; // reloaded while loading: this text is stale
            }
        }
    }
    for s in &long {
        if let Some(tag) = pane.doc.borrow().tags.get(&s.kind) {
            pane.buf.apply_tag(
                tag,
                &pane.buf.iter_at_offset(s.start as i32),
                &pane.buf.iter_at_offset(s.end as i32),
            );
        }
    }
    pane.doc.borrow_mut().done = true;
    (pane.schedule)();
    eprintln!(
        "[{:?}] fully loaded at {:.0} ms (worst single insert slice {worst:.1} ms)",
        pane.mode,
        t_start.elapsed().as_secs_f64() * 1e3
    );
    if queued > 0 {
        eprintln!(
            "[{:?}] {queued} image(s) queued for lazy decoding near the viewport",
            pane.mode
        );
        (pane.schedule)(); // images near the current viewport start now
    }
}

/// Everything the command line selects.
#[derive(Clone)]
struct Opts {
    path: String,
    bench: bool,
    test_reload: bool,
    test_nav: bool,
    test_theme: bool,
    test_resize: bool,
    shot: Option<String>,
    start_mode: Mode,
}

fn build(app: &adw::Application, opts: &Opts, t_start: Instant) {
    let Opts {
        path,
        bench,
        test_reload,
        test_nav,
        test_theme,
        test_resize,
        shot,
        start_mode,
    } = opts.clone();
    let preview = make_pane(Mode::Preview);
    let source = make_pane(Mode::Source);
    // Hard guarantee: the rendered pane can never become editable, whatever code is
    // added later. Editing (if any) is Source-only and re-renders Preview from source.
    preview.view.connect_editable_notify(|v| {
        if v.is_editable() {
            v.set_editable(false);
        }
    });
    debug_assert!(!preview.view.is_editable());
    let stack = gtk::Stack::new();
    stack.add_named(&preview.scrolled, Some("preview"));
    stack.add_named(&source.scrolled, Some("source"));

    let (cap, tip) = mode_caption(start_mode);
    let toggle = gtk::Button::builder().label(cap).tooltip_text(tip).build();
    let back_btn = gtk::Button::from_icon_name("go-previous-symbolic");
    back_btn.set_tooltip_text(Some("Back (Alt+Left)"));
    back_btn.set_sensitive(false);
    let header = adw::HeaderBar::new();
    header.pack_start(&back_btn);
    header.pack_start(&toggle);
    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    // Test hook: MDVIEW_SIZE=WIDTHxHEIGHT (e.g. a tall window for whole-document screenshots).
    let size = std::env::var("MDVIEW_SIZE")
        .ok()
        .and_then(|v| {
            v.split_once('x')
                .and_then(|(w, h)| Some((w.parse::<i32>().ok()?, h.parse::<i32>().ok()?)))
        })
        .unwrap_or((900, 800));
    let banner = adw::Banner::builder()
        .title("File changed on disk")
        .button_label("Reload")
        .revealed(false)
        .build();
    content.append(&header);
    content.append(&banner);
    content.append(&stack);
    let win = adw::ApplicationWindow::builder()
        .application(app)
        .default_width(size.0)
        .default_height(size.1)
        .title(format!("{path} - loading..."))
        .content(&content)
        .build();

    // Frame-gap probe: longest time between two frames = longest UI stall.
    let frames = Rc::new(RefCell::new((Instant::now(), 0.0f64, 0usize, 0.0f64)));
    {
        let f = frames.clone();
        win.add_tick_callback(move |_, _| {
            let mut f = f.borrow_mut();
            let now = Instant::now();
            let gap = now.duration_since(f.0).as_secs_f64() * 1e3;
            if f.2 > 0 && gap > f.1 {
                f.1 = gap;
                f.3 = t_start.elapsed().as_secs_f64() * 1e3;
            }
            f.0 = now;
            f.2 += 1;
            glib::ControlFlow::Continue
        });
    }
    {
        let css = gtk::CssProvider::new();
        // SVG diagrams are usually drawn for a white page. In a dark theme, invert them and
        // rotate the hue back so colours stay recognisable (the browser dark-mode trick).
        css.load_from_data(".mdview-dark .mdview-svg { filter: invert(1) hue-rotate(180deg); }");
        if let Some(display) = gtk::gdk::Display::default() {
            gtk::style_context_add_provider_for_display(&display, &css, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
        }
    }
    {
        // Follow the system colour scheme, including live changes.
        let sm = adw::StyleManager::default();
        let apply = {
            let w = win.clone();
            move |sm: &adw::StyleManager| {
                if sm.is_dark() {
                    w.add_css_class("mdview-dark");
                } else {
                    w.remove_css_class("mdview-dark");
                }
            }
        };
        apply(&sm);
        sm.connect_dark_notify(apply);
    }
    win.present();
    eprintln!(
        "window presented: {:.1} ms after start",
        t_start.elapsed().as_secs_f64() * 1e3
    );

    let source_text: Rc<RefCell<Option<Rc<String>>>> = Rc::new(RefCell::new(None));
    let current = Rc::new(Cell::new(start_mode));
    let sig: Rc<Cell<Sig>> = Rc::new(Cell::new(None));
    // The document currently shown (changes when a link to another file is followed).
    let cur_path: Rc<RefCell<String>> = Rc::new(RefCell::new(path.clone()));
    let history: Rc<RefCell<Vec<(String, f64)>>> = Rc::new(RefCell::new(Vec::new()));

    let report = {
        let (pp, sp, fr) = (preview.clone(), source.clone(), frames.clone());
        Rc::new(move |label: &str, m: Mode| {
            let pane = if m == Mode::Preview { &pp } else { &sp };
            let d = pane.doc.borrow();
            let f = fr.borrow();
            eprintln!(
                "[{m:?}] {label}: tagging {:.1} ms total, {} apply_tag calls, {}/{} chunks | frames {}, worst frame gap {:.0} ms (at t={:.0} ms)",
                d.tag_ms,
                d.tag_calls,
                d.tagged.iter().filter(|x| **x).count(),
                d.tagged.len(),
                f.2,
                f.1,
                f.3
            );
        })
    };

    // Load a pane on demand (first time it is shown). Returns when fully loaded.
    let ensure_loaded: Rc<dyn Fn(Mode) -> Fut> = {
        let (pp, sp, st, w, cp, sg) = (
            preview.clone(),
            source.clone(),
            source_text.clone(),
            win.clone(),
            cur_path.clone(),
            sig.clone(),
        );
        Rc::new(move |m: Mode| {
            let (pane, st, w, cp, sg) = (
                if m == Mode::Preview { pp.clone() } else { sp.clone() },
                st.clone(),
                w.clone(),
                cp.clone(),
                sg.clone(),
            );
            Box::pin(async move {
                let gen_at_start = pane.generation.get();
                let path = cp.borrow().clone();
                if pane.started.replace(true) {
                    // Another call started it; wait until done (or until a reload supersedes it).
                    while !pane.doc.borrow().done && pane.generation.get() == gen_at_start {
                        glib::timeout_future(Duration::from_millis(5)).await;
                    }
                    return;
                }
                let cached = st.borrow().clone();
                let text = match cached {
                    Some(t) => t,
                    None => {
                        sg.set(file_sig(&path)); // before reading, so a racing write is noticed
                        let p = path.clone();
                        let read = gtk::gio::spawn_blocking(move || {
                            std::fs::read_to_string(&p).unwrap_or_else(|e| format!("cannot read {p}: {e}"))
                        })
                        .await
                        .unwrap_or_default();
                        let t = Rc::new(read);
                        if pane.generation.get() == gen_at_start {
                            *st.borrow_mut() = Some(t.clone());
                        }
                        t
                    }
                };
                let owned = (*text).clone();
                let dark = adw::StyleManager::default().is_dark();
                let table_cols = table_cols(&pane.view);
                TABLE_COLS.store(table_cols, Ordering::Relaxed);
                let payload = gtk::gio::spawn_blocking(move || make_payload(owned, m, dark, table_cols)).await;
                let Ok(payload) = payload else {
                    eprintln!("worker thread panicked");
                    return;
                };
                if pane.generation.get() != gen_at_start {
                    return; // a reload superseded this load
                }
                let w2 = w.clone();
                fill_pane(pane, payload, path.clone(), t_start, move |s| w2.set_title(Some(s))).await;
                let name = std::path::Path::new(&path)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or(path.clone());
                w.set_title(Some(&format!("{name} - {:.1} KB", text.len() as f64 / 1000.0)));
            })
        })
    };

    // Navigation: reload, follow a link to another document, or go back.
    // All three drop both panes and reload; they differ in path and scroll handling.
    enum Restore {
        Keep(f64),
        Top,
        Anchor(String),
    }

    // Watch the current file. Editors save in different ways (in place, or
    // write-temp-then-rename), so events are debounced and then compared against what
    // we last loaded.
    let deleted = Rc::new(Cell::new(false));
    let check: Rc<dyn Fn()> = {
        let (cp, sg, bn, del, st) = (
            cur_path.clone(),
            sig.clone(),
            banner.clone(),
            deleted.clone(),
            source_text.clone(),
        );
        Rc::new(move || {
            let path = cp.borrow().clone();
            match file_sig(&path) {
                None => {
                    del.set(true);
                    bn.set_title("File was deleted or moved");
                    bn.set_button_label(None);
                    bn.set_revealed(true);
                    eprintln!("watch: file missing");
                }
                Some(now) => {
                    let was_deleted = del.replace(false);
                    // mtime/size differ. Many editors rewrite identical bytes on save, so
                    // compare the content before bothering the user.
                    let really_changed = Some(now) != sg.get()
                        && match (st.borrow().as_ref(), std::fs::read_to_string(&path)) {
                            (Some(loaded), Ok(disk)) => **loaded != disk,
                            _ => true,
                        };
                    if Some(now) != sg.get() && !really_changed {
                        sg.set(Some(now)); // same content: remember the new mtime, stay quiet
                        eprintln!("watch: mtime changed but content is identical -> no banner");
                    }
                    if really_changed {
                        bn.set_title("File changed on disk");
                        bn.set_button_label(Some("Reload"));
                        bn.set_revealed(true);
                        eprintln!("watch: file differs from the loaded version -> banner shown");
                    } else if was_deleted {
                        bn.set_revealed(false); // came back unchanged
                    }
                }
            }
        })
    };
    let monitor: Rc<RefCell<Option<gtk::gio::FileMonitor>>> = Rc::new(RefCell::new(None));
    let watch: Rc<dyn Fn(&str)> = {
        let (mon, check) = (monitor.clone(), check.clone());
        Rc::new(move |p: &str| {
            *mon.borrow_mut() = None; // drop the previous file's monitor
            match gtk::gio::File::for_path(p)
                .monitor_file(gtk::gio::FileMonitorFlags::WATCH_MOVES, gtk::gio::Cancellable::NONE)
            {
                Ok(m) => {
                    let pending = Rc::new(Cell::new(false));
                    let c = check.clone();
                    m.connect_changed(move |_, _, _, _| {
                        if pending.replace(true) {
                            return;
                        }
                        let (p, c) = (pending.clone(), c.clone());
                        glib::timeout_add_local_once(Duration::from_millis(300), move || {
                            p.set(false);
                            c();
                        });
                    });
                    *mon.borrow_mut() = Some(m);
                }
                Err(e) => eprintln!("cannot watch {p}: {e}"),
            }
        })
    };
    watch(&path);

    let go: Rc<dyn Fn(Nav) -> Fut> = {
        let (pp, sp, st, cur, ens, bn, cp, hist, back, watch) = (
            preview.clone(),
            source.clone(),
            source_text.clone(),
            current.clone(),
            ensure_loaded.clone(),
            banner.clone(),
            cur_path.clone(),
            history.clone(),
            back_btn.clone(),
            watch.clone(),
        );
        Rc::new(move |nav: Nav| {
            let (pp, sp, st, cur, ens, bn, cp, hist, back, watch) = (
                pp.clone(),
                sp.clone(),
                st.clone(),
                cur.clone(),
                ens.clone(),
                bn.clone(),
                cp.clone(),
                hist.clone(),
                back.clone(),
                watch.clone(),
            );
            Box::pin(async move {
                let m = cur.get();
                let pane = if m == Mode::Preview { pp.clone() } else { sp.clone() };
                let adj = pane.scrolled.vadjustment();
                let t = Instant::now();
                let rerender = matches!(nav, Nav::Rerender);
                let restore = match nav {
                    Nav::Reload | Nav::Rerender => Restore::Keep(adj.value()),
                    Nav::To { path, anchor } => {
                        hist.borrow_mut().push((cp.borrow().clone(), adj.value()));
                        *cp.borrow_mut() = path;
                        anchor.map(Restore::Anchor).unwrap_or(Restore::Top)
                    }
                    Nav::Back => {
                        let prev = hist.borrow_mut().pop();
                        let Some((p, v)) = prev else { return };
                        *cp.borrow_mut() = p;
                        Restore::Keep(v)
                    }
                };
                let now_path = cp.borrow().clone();
                if !rerender {
                    bn.set_revealed(false);
                    watch(&now_path);
                    st.borrow_mut().take(); // re-read from disk
                }
                pp.reset();
                sp.reset();
                ens(m).await;
                glib::timeout_future(Duration::from_millis(50)).await; // let layout settle
                let what = match restore {
                    Restore::Keep(v) => {
                        adj.set_value(v);
                        format!("scroll restored to {v:.0}px")
                    }
                    Restore::Top => {
                        adj.set_value(0.0);
                        "at top".to_string()
                    }
                    Restore::Anchor(a) => {
                        if m == Mode::Preview && scroll_to_anchor(&pp, &a) {
                            format!("scrolled to #{a}")
                        } else {
                            adj.set_value(0.0);
                            format!("no heading #{a}, at top")
                        }
                    }
                };
                back.set_sensitive(!hist.borrow().is_empty());
                eprintln!(
                    "nav: {now_path} loaded in {:.0} ms, {what}",
                    t.elapsed().as_secs_f64() * 1e3
                );
            })
        })
    };
    // Syntax/math/diagram colours are chosen when a document is rendered, so a system
    // light/dark switch re-renders the open document (scroll position kept).
    {
        let go = go.clone();
        adw::StyleManager::default().connect_dark_notify(move |_| {
            let go = go.clone();
            glib::spawn_future_local(async move { go(Nav::Rerender).await });
        });
    }
    // Tables are wrapped to the pane width, so a resize that changes the column count re-renders.
    {
        let go = go.clone();
        let pp = preview.clone();
        let current = current.clone();
        let pending = Rc::new(Cell::new(false));
        pp.scrolled.hadjustment().connect_page_size_notify(move |_| {
            if pending.replace(true) {
                return;
            }
            let (go, pp, pending, current) = (go.clone(), pp.clone(), pending.clone(), current.clone());
            glib::spawn_future_local(async move {
                glib::timeout_future(Duration::from_millis(250)).await;
                pending.set(false);
                let last = TABLE_COLS.load(Ordering::Relaxed);
                if last != 0
                    && HAS_TABLE.load(Ordering::Relaxed)
                    && current.get() == Mode::Preview
                    && table_cols(&pp.view) != last
                {
                    go(Nav::Rerender).await;
                }
            });
        });
    }
    let reload: Rc<dyn Fn() -> Fut> = {
        let go = go.clone();
        Rc::new(move || go(Nav::Reload))
    };
    {
        let r = reload.clone();
        banner.connect_button_clicked(move |_| {
            let r = r.clone();
            glib::spawn_future_local(async move { r().await });
        });
    }

    // Links in the rendered document.
    {
        let (go, cp, pp) = (go.clone(), cur_path.clone(), preview.clone());
        let handler: Rc<dyn Fn(&str)> = Rc::new(move |url: &str| {
            use mdcore::links::{LinkAction, classify_link};
            let cur = std::path::PathBuf::from(cp.borrow().clone());
            match classify_link(&cur, url) {
                LinkAction::Anchor(slug) => {
                    if !scroll_to_anchor(&pp, &slug) {
                        eprintln!("link: no heading '#{slug}' in this document");
                    }
                }
                LinkAction::External(u) => open_link(&u),
                LinkAction::Markdown { path, anchor } => {
                    let go = go.clone();
                    let p = path.to_string_lossy().into_owned();
                    glib::spawn_future_local(async move { go(Nav::To { path: p, anchor }).await });
                }
                LinkAction::Image(p) => {
                    let uri = gtk::gio::File::for_path(&p).uri();
                    let _ = gtk::gio::AppInfo::launch_default_for_uri(&uri, gtk::gio::AppLaunchContext::NONE);
                }
                LinkAction::Refuse(why) => eprintln!("link not followed: {why}"),
            }
        });
        *preview.on_link.borrow_mut() = Some(handler);
    }
    // Back: button, Alt+Left, and the mouse's back button.
    {
        let go_btn = go.clone();
        back_btn.connect_clicked(move |_| {
            let go = go_btn.clone();
            glib::spawn_future_local(async move { go(Nav::Back).await });
        });
        let (go_key, keys) = (go.clone(), gtk::EventControllerKey::new());
        keys.connect_key_pressed(move |_, key, _, state| {
            if state.contains(gtk::gdk::ModifierType::ALT_MASK) && key == gtk::gdk::Key::Left {
                let go = go_key.clone();
                glib::spawn_future_local(async move { go(Nav::Back).await });
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        win.add_controller(keys);
        let (go_mouse, mouse) = (go.clone(), gtk::GestureClick::builder().button(8).build());
        mouse.connect_pressed(move |_, _, _, _| {
            let go = go_mouse.clone();
            glib::spawn_future_local(async move { go(Nav::Back).await });
        });
        win.add_controller(mouse);
    }

    // Switching modes. Editing (later) is Source only; Preview never becomes editable.
    let set_mode: Rc<dyn Fn(Mode)> = {
        let (stack, ens, cur, btn) = (stack.clone(), ensure_loaded.clone(), current.clone(), toggle.clone());
        Rc::new(move |m: Mode| {
            cur.set(m);
            stack.set_visible_child_name(if m == Mode::Preview { "preview" } else { "source" });
            let (cap, tip) = mode_caption(m);
            btn.set_label(cap);
            btn.set_tooltip_text(Some(tip));
            let ens = ens.clone();
            glib::spawn_future_local(async move { ens(m).await });
        })
    };
    {
        let (set_mode, cur) = (set_mode.clone(), current.clone());
        toggle.connect_clicked(move |_| {
            set_mode(if cur.get() == Mode::Preview {
                Mode::Source
            } else {
                Mode::Preview
            });
        });
    }
    stack.set_visible_child_name(if start_mode == Mode::Preview {
        "preview"
    } else {
        "source"
    });

    let nav_ctx = (
        go.clone(),
        cur_path.clone(),
        history.clone(),
        back_btn.clone(),
        preview.clone(),
    );
    let win2 = win.clone();
    let (rl, bn2, pbuf, path2) = (reload.clone(), banner.clone(), preview.buf.clone(), path.clone());
    let sv = preview.scrolled.vadjustment();
    let (ens, rep, app2, pp, sp, tg) = (
        ensure_loaded.clone(),
        report.clone(),
        app.clone(),
        preview.clone(),
        source.clone(),
        set_mode.clone(),
    );
    glib::spawn_future_local(async move {
        ens(start_mode).await;
        glib::timeout_future(Duration::from_millis(600)).await;
        let jump = |pane: Rc<Pane>, m: Mode, rep: ReportFn| async move {
            rep("initial view", m);
            let adj = pane.scrolled.vadjustment();
            adj.set_value((adj.upper() - adj.page_size()) * 0.5);
            glib::timeout_future(Duration::from_millis(500)).await;
            rep("after jump to middle", m);
            adj.set_value(adj.upper() - adj.page_size());
            glib::timeout_future(Duration::from_millis(500)).await;
            rep("after jump to end", m);
        };
        if test_resize {
            let mut ok = true;
            let mut check = |name: &str, cond: bool| {
                eprintln!("  {} {name}", if cond { "PASS" } else { "FAIL" });
                ok &= cond;
            };
            // Widest line of the table, in characters.
            let widest = |pp: &Pane| {
                let b = &pp.buf;
                let t = b.text(&b.start_iter(), &b.end_iter(), false);
                t.lines()
                    .filter(|l| l.contains('│') || l.contains('─'))
                    .map(|l| l.chars().count())
                    .max()
                    .unwrap_or(0)
            };
            let settle = || glib::timeout_future(Duration::from_millis(1500));
            settle().await;
            let wide = widest(&pp);
            let cols_wide = table_cols(&pp.view);
            check("wide: table fits the pane", wide > 0 && wide <= cols_wide);
            for (width, label) in [(420, "narrow"), (700, "medium"), (1200, "wide again")] {
                win2.set_default_size(width, 900);
                settle().await;
                let cols = table_cols(&pp.view);
                let got = widest(&pp);
                check(
                    &format!("{label} ({width}px, {cols} cols): table fits, {got} chars"),
                    got > 0 && got <= cols,
                );
                let has_link = pp.links.borrow().iter().any(|(_, u)| u == "https://example.com/docs");
                check(&format!("{label}: link inside the table is still a link"), has_link);
                if label == "narrow" {
                    check("narrow: table is narrower than the wide one", got < wide);
                }
            }
            check("wide again: table grew back", widest(&pp) > 50);
            eprintln!("RESIZE SELFTEST: {}", if ok { "PASS" } else { "FAIL" });
            app2.quit();
            return;
        }
        if test_theme {
            let mut ok = true;
            let mut check = |name: &str, cond: bool| {
                eprintln!("  {} {name}", if cond { "PASS" } else { "FAIL" });
                ok &= cond;
            };
            let sm = adw::StyleManager::default();
            let colour = |kind: Kind| -> Option<String> {
                pp.doc
                    .borrow()
                    .tags
                    .get(&kind)
                    .map(|t| format!("{:?}", t.property::<Option<gtk::gdk::RGBA>>("foreground-rgba")))
            };
            let settle = |pp: Rc<Pane>| async move {
                for _ in 0..80 {
                    glib::timeout_future(Duration::from_millis(50)).await;
                    if pp.doc.borrow().done {
                        break;
                    }
                }
                glib::timeout_future(Duration::from_millis(400)).await; // images
            };
            sm.set_color_scheme(adw::ColorScheme::ForceDark);
            settle(pp.clone()).await;
            let dark_col = colour(Kind::Syn(0));
            check("dark: syntax tags exist", dark_col.is_some());
            check("dark: window has dark class", win2.has_css_class("mdview-dark"));
            let adj = pp.scrolled.vadjustment();
            adj.set_value(600.0);
            glib::timeout_future(Duration::from_millis(300)).await;
            let before_scroll = adj.value();
            let ok_before = IMG_OK.load(std::sync::atomic::Ordering::Relaxed);

            sm.set_color_scheme(adw::ColorScheme::ForceLight);
            settle(pp.clone()).await;
            let light_col = colour(Kind::Syn(0));
            check(
                "light: syntax colours changed",
                light_col.is_some() && light_col != dark_col,
            );
            check("light: dark class removed", !win2.has_css_class("mdview-dark"));
            check(
                "light: math/diagram images re-rendered",
                IMG_OK.load(std::sync::atomic::Ordering::Relaxed) >= ok_before + 5,
            );
            check(
                "light: scroll position kept",
                (adj.value() - before_scroll).abs() < 60.0,
            );
            check("light: banner not shown by re-render", !bn2.is_revealed());
            if let Some(out) = &shot {
                save_shot(&win2, out).await;
            }

            sm.set_color_scheme(adw::ColorScheme::ForceDark);
            settle(pp.clone()).await;
            check(
                "back to dark: original syntax colours restored",
                colour(Kind::Syn(0)) == dark_col,
            );
            eprintln!("THEME SELFTEST: {}", if ok { "PASS" } else { "FAIL" });
            app2.quit();
            return;
        }
        if test_nav {
            use std::sync::atomic::Ordering::Relaxed;
            let (go, cp, hist, back, pp) = nav_ctx;
            let mut ok = true;
            let mut check = |name: &str, cond: bool| {
                eprintln!("  {} {name}", if cond { "PASS" } else { "FAIL" });
                ok &= cond;
            };
            let handler = pp.on_link.borrow().clone().expect("link handler installed");
            let adj = pp.scrolled.vadjustment();
            let doc_a = cp.borrow().clone();
            let buf_has = |needle: &str| {
                let b = &pp.buf;
                b.text(&b.start_iter(), &b.end_iter(), false).contains(needle)
            };
            let link_url = |frag: &str| -> Option<String> {
                pp.links
                    .borrow()
                    .iter()
                    .map(|(_, u)| u.clone())
                    .find(|u| u.contains(frag))
            };
            glib::timeout_future(Duration::from_millis(400)).await; // images finish
            check("local images loaded (png + svg)", IMG_OK.load(Relaxed) >= 2);
            check("missing image falls back to alt text", IMG_FALLBACK.load(Relaxed) >= 1);
            check(
                "remote image is not fetched (shown as a link)",
                link_url("example.com/remote.png").is_some() && IMG_OK.load(Relaxed) + IMG_FALLBACK.load(Relaxed) == 3,
            );
            check("back button disabled initially", !back.is_sensitive());

            // 1. in-page anchor
            let v0 = adj.value();
            handler(&link_url("#section-two").expect("anchor link present"));
            glib::timeout_future(Duration::from_millis(500)).await;
            let v1 = adj.value();
            eprintln!("  (scroll {v0:.0}px -> {v1:.0}px after #section-two)");
            check("anchor link scrolls down to the heading", v1 > v0 + 200.0);

            // 2. another document, with an anchor, then Back restores position
            handler(&link_url("b.md#deep").expect("link to b.md present"));
            for _ in 0..60 {
                if cp.borrow().ends_with("b.md") && pp.doc.borrow().done {
                    break;
                }
                glib::timeout_future(Duration::from_millis(50)).await;
            }
            glib::timeout_future(Duration::from_millis(300)).await;
            check("followed relative link to b.md", cp.borrow().ends_with("sub/b.md"));
            check(
                "b.md content shown, a.md content gone",
                buf_has("Document B") && !buf_has("Section Two"),
            );
            check(
                "history has one entry, back enabled",
                hist.borrow().len() == 1 && back.is_sensitive(),
            );
            check("b.md#deep scrolled to its heading", adj.value() > 100.0);
            go(Nav::Back).await;
            check("back returns to a.md", *cp.borrow() == doc_a && buf_has("Section Two"));
            check("back restores scroll position", (adj.value() - v1).abs() < 40.0);
            check("back button disabled again", !back.is_sensitive());

            // 3. things that must NOT navigate
            let before = cp.borrow().clone();
            for bad in [
                "javascript:alert(1)",
                "file:///etc/passwd",
                "./nope.md",
                "./run.sh",
                "//evil.example/x",
            ] {
                handler(bad);
            }
            glib::timeout_future(Duration::from_millis(300)).await;
            check(
                "refused links change nothing",
                *cp.borrow() == before && hist.borrow().is_empty(),
            );
            handler("#no-such-heading");
            check("unknown anchor is harmless", *cp.borrow() == before);

            if let Some(out) = &shot {
                adj.set_value(0.0);
                glib::timeout_future(Duration::from_millis(300)).await;
                save_shot(&win2, out).await;
            }
            eprintln!("NAV SELFTEST: {}", if ok { "PASS" } else { "FAIL" });
            app2.quit();
            return;
        }
        if test_reload {
            // Self-test: change the file from outside while the app is running.
            // WARNING: modifies FILE. Run it on a scratch copy.
            let has = |needle: &str| pbuf.text(&pbuf.start_iter(), &pbuf.end_iter(), false).contains(needle);
            let wait_banner = |want: bool| {
                let b = bn2.clone();
                async move {
                    for i in 0..60 {
                        if b.is_revealed() == want {
                            return Some(i * 50);
                        }
                        glib::timeout_future(Duration::from_millis(50)).await;
                    }
                    None
                }
            };
            let mut ok = true;
            let mut check = |name: &str, cond: bool| {
                eprintln!("  {} {name}", if cond { "PASS" } else { "FAIL" });
                ok &= cond;
            };
            check("no banner right after load", !bn2.is_revealed());
            eprintln!("  (scroll value before any edit: {:.1}px)", sv.value());

            // 1. in-place append
            {
                use std::io::Write;
                let mut f = std::fs::OpenOptions::new().append(true).open(&path2).unwrap();
                f.write_all(b"\n\n# Added section\n\nappended text\n").unwrap();
            }
            let t = wait_banner(true).await;
            check("banner appears after in-place edit", t.is_some());
            eprintln!("  (banner after ~{} ms, title: {:?})", t.unwrap_or(0), bn2.title());
            check("old content still shown until reload", !has("Added section"));
            glib::timeout_future(Duration::from_millis(500)).await; // let the banner finish sliding in
            if let Some(out) = &shot {
                save_shot(&win2, out).await;
            }
            rl().await;
            check("banner hidden after reload", !bn2.is_revealed());
            check("reload shows the appended section", has("Added section"));
            if !has("Added section") {
                let t = pbuf.text(&pbuf.start_iter(), &pbuf.end_iter(), false);
                let disk = std::fs::read_to_string(&path2).unwrap_or_default();
                eprintln!(
                    "  DIAG: buffer {} bytes, disk {} bytes, disk has section: {}, buffer tail: {:?}",
                    t.len(),
                    disk.len(),
                    disk.contains("Added section"),
                    t.chars()
                        .rev()
                        .take(60)
                        .collect::<String>()
                        .chars()
                        .rev()
                        .collect::<String>()
                );
            }

            // 2. atomic replace (write temp, rename over) - what most editors do
            let tmp = format!("{path2}.tmp");
            std::fs::write(&tmp, "# Atomic replace\n\nreplaced via rename\n").unwrap();
            std::fs::rename(&tmp, &path2).unwrap();
            let t = wait_banner(true).await;
            check("banner appears after atomic replace", t.is_some());
            rl().await;
            check(
                "reload shows the replaced content",
                has("Atomic replace") && !has("Added section"),
            );

            // 3. no change -> no banner (touch only the mtime back to a same-size rewrite)
            let same = std::fs::read_to_string(&path2).unwrap();
            std::fs::write(&path2, &same).unwrap(); // same bytes, new mtime
            glib::timeout_future(Duration::from_millis(800)).await;
            check("identical-content rewrite does not show the banner", !bn2.is_revealed());

            // 4. delete
            std::fs::remove_file(&path2).unwrap();
            let t = wait_banner(true).await;
            check(
                "banner appears when file is deleted",
                t.is_some() && bn2.title().contains("deleted"),
            );

            eprintln!("RELOAD SELFTEST: {}", if ok { "PASS" } else { "FAIL" });
            app2.quit();
            return;
        }
        if let Some(out) = shot {
            // Test hook: MDVIEW_SCROLL=<px> scrolls before the screenshot.
            if let Some(px) = std::env::var("MDVIEW_SCROLL").ok().and_then(|v| v.parse::<f64>().ok()) {
                let adj = pp.scrolled.vadjustment();
                adj.set_value(px);
                glib::timeout_future(Duration::from_millis(500)).await;
            }
            rep("at screenshot", start_mode);
            save_shot(&win2, &out).await;
            app2.quit();
            return;
        }
        if bench {
            let first = if start_mode == Mode::Preview {
                pp.clone()
            } else {
                sp.clone()
            };
            let second_mode = if start_mode == Mode::Preview {
                Mode::Source
            } else {
                Mode::Preview
            };
            jump(first, start_mode, rep.clone()).await;
            // Switch to the other pane (loads it on demand) and measure that too.
            let t = Instant::now();
            tg(second_mode); // same path as a user click
            ens(second_mode).await;
            eprintln!(
                "[{second_mode:?}] first switch: loaded in {:.0} ms",
                t.elapsed().as_secs_f64() * 1e3
            );
            glib::timeout_future(Duration::from_millis(600)).await;
            jump(if second_mode == Mode::Preview { pp } else { sp }, second_mode, rep).await;
            app2.quit();
        }
    });
}

/// Render only our own window to a PNG (no desktop capture).
async fn save_shot(win: &adw::ApplicationWindow, out: &str) {
    use gtk::prelude::NativeExt;
    let (w, h) = (win.width(), win.height());
    let paintable = gtk::WidgetPaintable::new(Some(win));
    glib::timeout_future(Duration::from_millis(150)).await; // a new paintable needs a frame to pick up the widget
    let snap = gtk::Snapshot::new();
    paintable.snapshot(&snap, w as f64, h as f64);
    let (node, native) = (snap.to_node(), win.native());
    if node.is_none() || native.is_none() {
        eprintln!(
            "screenshot failed: node={} native={} size={w}x{h} mapped={}",
            node.is_some(),
            native.is_some(),
            win.is_mapped()
        );
    }
    if let (Some(node), Some(native)) = (node, native) {
        if native.renderer().is_none() {
            eprintln!("screenshot failed: no renderer");
        }
        if let Some(renderer) = native.renderer() {
            let tex = renderer.render_texture(&node, None);
            match tex.save_to_png(out) {
                Ok(()) => eprintln!("screenshot of the window written to {out} ({w}x{h})"),
                Err(e) => eprintln!("screenshot failed: {e}"),
            }
        }
    }
}

fn main() -> glib::ExitCode {
    let t_start = Instant::now();
    let mut path = None;
    let (mut bench, mut test_reload, mut test_nav, mut test_theme, mut test_resize, mut start_mode) =
        (false, false, false, false, false, Mode::Preview);
    let (mut shot, mut shot_next): (Option<String>, bool) = (None, false);
    for a in std::env::args().skip(1) {
        match a.as_str() {
            "--bench" => bench = true,
            "--test-reload" => test_reload = true,
            "--test-nav" => test_nav = true,
            "--test-theme" => test_theme = true,
            "--test-resize" => test_resize = true,
            "--source" => start_mode = Mode::Source,
            "--shot" => shot_next = true,
            _ if shot_next => {
                shot = Some(a.clone());
                shot_next = false;
            }
            _ => path = Some(a),
        }
    }
    let Some(path) = path else {
        eprintln!(
            "usage: mdview [--bench] [--source] [--shot OUT.png] [--test-reload|--test-nav|--test-theme|--test-resize] FILE.md"
        );
        std::process::exit(2)
    };
    let opts = Opts {
        path,
        bench,
        test_reload,
        test_nav,
        test_theme,
        test_resize,
        shot,
        start_mode,
    };
    let app = adw::Application::builder()
        .application_id("dev.local.mdview")
        .flags(gtk::gio::ApplicationFlags::NON_UNIQUE) // every launch is its own process
        .build();
    app.connect_activate(move |app| build(app, &opts, t_start));
    app.run_with_args::<&str>(&[])
}

#[cfg(test)]
mod tests {
    //! Logic that does not need a display. The window-driving checks are the
    //! `--test-nav`, `--test-reload` and `--test-theme` self-tests (see scripts/).
    use super::*;

    fn span(start: usize, end: usize) -> Span {
        Span {
            start,
            end,
            kind: Kind::Link,
        }
    }

    #[test]
    fn mode_button_names_the_destination_not_the_current_mode() {
        assert_eq!(mode_caption(Mode::Preview).0, "View Source");
        assert_eq!(mode_caption(Mode::Source).0, "View Preview");
        assert_ne!(mode_caption(Mode::Preview).1, mode_caption(Mode::Source).1);
    }

    #[test]
    fn link_hit_testing_is_half_open_and_picks_the_right_link() {
        let links = RefCell::new(vec![
            (span(2, 6), "a".to_string()),
            (span(10, 12), "b".to_string()),
            (span(12, 20), "c".to_string()),
        ]);
        assert_eq!(link_at(&links, 1), None);
        assert_eq!(link_at(&links, 2).as_deref(), Some("a"));
        assert_eq!(link_at(&links, 5).as_deref(), Some("a"));
        assert_eq!(link_at(&links, 6), None, "end is exclusive");
        assert_eq!(link_at(&links, 11).as_deref(), Some("b"));
        assert_eq!(link_at(&links, 12).as_deref(), Some("c"), "adjacent links do not bleed");
        assert_eq!(link_at(&links, 20), None);
        assert_eq!(link_at(&RefCell::new(Vec::new()), 0), None);
    }

    #[test]
    fn only_web_and_mail_urls_are_handed_to_the_desktop() {
        for ok in ["http://a.b", "https://a.b/c?d#e", "HTTPS://A.B", "mailto:x@y.z"] {
            assert!(is_external_url(ok), "{ok}");
        }
        for bad in [
            "javascript:alert(1)",
            "file:///etc/passwd",
            "ftp://h/f",
            "ssh://h",
            "//host/x",
            "./local.md",
            "",
            " https://leading-space",
        ] {
            assert!(!is_external_url(bad), "{bad:?}");
        }
    }

    #[test]
    fn file_signature_tracks_existence_and_size() {
        let dir = std::env::temp_dir().join(format!("mdview-sig-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("a.md");
        let path = f.to_str().unwrap();
        assert_eq!(file_sig(path), None);
        std::fs::write(&f, "one").unwrap();
        let first = file_sig(path).expect("exists");
        assert_eq!(first.1, 3);
        std::fs::write(&f, "longer content").unwrap();
        assert_ne!(file_sig(path), Some(first), "size change must change the signature");
        std::fs::remove_file(&f).unwrap();
        assert_eq!(file_sig(path), None);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn svg_size_hint_is_the_core_crates_and_reserves_space() {
        // the viewer reserves layout space from this before images decode
        assert_eq!(
            mdcore::svg::size_hint(r#"<svg width="72pt" height="36pt">"#),
            Some((96, 48))
        );
    }
}
