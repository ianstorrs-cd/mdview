//! Markdown -> styled spans. No GUI dependencies, so it is easy to test and benchmark.
//!
//! One pass of a real CommonMark parser replaces the ~15 whole-document regexes,
//! and spans carry byte offsets that `to_char_offsets` converts in a single sweep.

use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag};

pub mod highlight;
pub mod html;
pub mod links;
pub mod render;
pub mod svg;
/// Make document text safe to hand to the text buffer: NUL and U+FFFC (GTK's own
/// "object here" marker, which this crate also uses for inline images) become U+FFFD.
/// Call this on the text *before* computing any offsets.
pub fn sanitize(src: &str) -> std::borrow::Cow<'_, str> {
    if src.contains(['\0', '\u{FFFC}']) {
        std::borrow::Cow::Owned(src.replace(['\0', '\u{FFFC}'], "\u{FFFD}"))
    } else {
        std::borrow::Cow::Borrowed(src)
    }
}

pub use render::{ImageRef, ImageSource, RenderOpts, Rendered, github_slug, render, render_with};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Heading(u8),
    Bold,
    Italic,
    Strike,
    Code,
    CodeBlock,
    Link,
    Quote,
    Rule,
    Table,
    Meta,
    Math,
    /// List item (nesting depth, 1-based); rendered mode only.
    Item(u8),
    /// Syntax-highlight colour: index into `Rendered::palette`.
    Syn(u16),
    /// GitHub alert block (0 note, 1 tip, 2 important, 3 warning, 4 caution) and its title line.
    Alert(u8),
    AlertTitle(u8),
    Underline,
    Sup,
    Sub,
    Center,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub start: usize,
    pub end: usize,
    pub kind: Kind,
}

pub(crate) fn options() -> Options {
    Options::ENABLE_TABLES
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_MATH
        | Options::ENABLE_YAML_STYLE_METADATA_BLOCKS
        | Options::ENABLE_GFM // GitHub alerts: > [!NOTE]
}

fn level(l: HeadingLevel) -> u8 {
    l as u8
}

/// Parse `text` into spans (byte offsets), sorted by start.
pub fn spans(text: &str) -> Vec<Span> {
    let mut out = Vec::with_capacity(text.len() / 32);
    // One entry per open container; `None` for containers we don't style.
    let mut stack: Vec<Option<(usize, Kind)>> = Vec::new();

    for (ev, range) in Parser::new_ext(text, options()).into_offset_iter() {
        match ev {
            Event::Start(tag) => {
                let kind = match tag {
                    Tag::Heading { level: l, .. } => Some(Kind::Heading(level(l))),
                    Tag::Strong => Some(Kind::Bold),
                    Tag::Emphasis => Some(Kind::Italic),
                    Tag::Strikethrough => Some(Kind::Strike),
                    Tag::CodeBlock(_) => Some(Kind::CodeBlock),
                    Tag::Link { .. } | Tag::Image { .. } => Some(Kind::Link),
                    Tag::BlockQuote(_) => Some(Kind::Quote),
                    Tag::Table(_) => Some(Kind::Table),
                    Tag::MetadataBlock(_) => Some(Kind::Meta),
                    _ => None,
                };
                stack.push(kind.map(|k| (range.start, k)));
            }
            Event::End(_) => {
                if let Some(Some((start, kind))) = stack.pop() {
                    out.push(Span {
                        start,
                        end: range.end,
                        kind,
                    });
                }
            }
            Event::Code(_) => out.push(Span {
                start: range.start,
                end: range.end,
                kind: Kind::Code,
            }),
            Event::InlineMath(_) | Event::DisplayMath(_) => out.push(Span {
                start: range.start,
                end: range.end,
                kind: Kind::Math,
            }),
            Event::Rule => out.push(Span {
                start: range.start,
                end: range.end,
                kind: Kind::Rule,
            }),
            _ => {}
        }
    }
    out.sort_by_key(|s| (s.start, std::cmp::Reverse(s.end)));
    out
}

/// Convert byte offsets to char offsets (what GtkTextBuffer iters use) in one
/// linear sweep over the text, instead of an O(n) lookup per span.
pub fn to_char_offsets(text: &str, spans: &[Span]) -> Vec<Span> {
    let mut points: Vec<usize> = Vec::with_capacity(spans.len() * 2);
    for s in spans {
        points.push(s.start);
        points.push(s.end);
    }
    points.sort_unstable();
    points.dedup();

    let mut map = std::collections::HashMap::with_capacity(points.len());
    let mut chars = 0usize;
    let mut pi = 0usize;
    for (byte, _) in text.char_indices() {
        while pi < points.len() && points[pi] == byte {
            map.insert(byte, chars);
            pi += 1;
        }
        chars += 1;
    }
    // Offsets at (or beyond) the end of the text.
    while pi < points.len() {
        map.insert(points[pi], chars);
        pi += 1;
    }
    spans
        .iter()
        .map(|s| Span {
            start: map[&s.start],
            end: map[&s.end],
            kind: s.kind,
        })
        .collect()
}

/// Spans that intersect `[lo, hi)` (byte offsets). `spans` must be sorted by start.
pub fn in_range(spans: &[Span], lo: usize, hi: usize) -> &[Span] {
    let first = spans.partition_point(|s| s.end <= lo && s.start < lo);
    let last = spans.partition_point(|s| s.start < hi);
    &spans[first.min(last)..last]
}

/// Move spans to account for an edit: `delta` bytes inserted (or removed, if
/// negative) at byte offset `at`. Mirrors how GtkTextBuffer shifts its own tags,
/// so that `diff` compares like with like and only reports real changes.
pub fn shift(spans: &[Span], at: usize, delta: isize) -> Vec<Span> {
    let mv = |o: usize| {
        if o >= at {
            (o as isize + delta).max(at as isize) as usize
        } else {
            o
        }
    };
    spans
        .iter()
        .map(|s| Span {
            start: mv(s.start),
            end: mv(s.end),
            kind: s.kind,
        })
        .collect()
}

/// Spans to add/remove to turn `old` into `new` (both sorted). Only changed spans
/// need touching in the text buffer.
pub fn diff(old: &[Span], new: &[Span]) -> (Vec<Span>, Vec<Span>) {
    use std::collections::HashSet;
    let o: HashSet<_> = old.iter().copied().map(key).collect();
    let n: HashSet<_> = new.iter().copied().map(key).collect();
    let remove = old.iter().copied().filter(|s| !n.contains(&key(*s))).collect();
    let add = new.iter().copied().filter(|s| !o.contains(&key(*s))).collect();
    (remove, add)
}

fn key(s: Span) -> (usize, usize, Kind) {
    (s.start, s.end, s.kind)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_inline_and_blocks() {
        let t = "# Title\n\nSome **bold** and _it_ and `code` and ~~gone~~.\n\n> quote\n\n```\nlet x = 1;\n```\n";
        let s = spans(t);
        let has = |k| s.iter().any(|x| x.kind == k);
        assert!(has(Kind::Heading(1)));
        assert!(has(Kind::Bold));
        assert!(has(Kind::Italic));
        assert!(has(Kind::Code));
        assert!(has(Kind::Strike));
        assert!(has(Kind::Quote));
        assert!(has(Kind::CodeBlock));
    }

    #[test]
    fn markup_inside_code_block_is_not_styled() {
        let t = "```\n**not bold** _nor italic_\n```\n";
        let s = spans(t);
        assert!(!s.iter().any(|x| matches!(x.kind, Kind::Bold | Kind::Italic)));
    }

    #[test]
    fn frontmatter_is_meta() {
        let t = "---\ntitle: x\n---\n\n# H\n";
        assert!(spans(t).iter().any(|x| x.kind == Kind::Meta));
    }

    #[test]
    fn char_offsets_with_multibyte() {
        let t = "é **b**";
        let s = spans(t);
        let c = to_char_offsets(t, &s);
        let b = c.iter().find(|x| x.kind == Kind::Bold).unwrap();
        assert_eq!((b.start, b.end), (2, 7));
    }

    #[test]
    fn diff_after_shift_ignores_moved_tail() {
        let a = "# H\n\n**a** _b_\n\n**c** and `d`\n";
        let at = a.find("_b_").unwrap() + 1;
        let mut b = a.to_string();
        b.insert(at, 'x');
        let (rem, add) = diff(&shift(&spans(a), at, 1), &spans(&b));
        // only the edited italic span changes, not the paragraph after it
        assert!(rem.len() <= 1 && add.len() <= 1, "rem={rem:?} add={add:?}");
    }

    #[test]
    fn diff_only_changed() {
        let a = spans("**a** _b_\n");
        let b = spans("**a** _bb_\n");
        let (rem, add) = diff(&a, &b);
        assert_eq!(rem.len(), 1);
        assert_eq!(add.len(), 1);
    }
}
