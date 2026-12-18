//! Randomised structural checks on the renderer.
//!
//! The viewer trusts a handful of properties of `Rendered` (offsets in range and on char
//! boundaries, exactly one placeholder char per image, valid palette indices, ...). This
//! test feeds thousands of random token soups through the renderer and checks them all,
//! so a regression on odd input shows up here instead of as a GTK critical at runtime.

use mdcore::{ImageSource, Kind, RenderOpts, Rendered, render_with};

/// Small deterministic PRNG (xorshift64*): no dependency, reproducible failures.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// Iterations and seed can be raised for a long soak run:
/// `MDCORE_FUZZ_ITERS=200000 MDCORE_FUZZ_SEED=7 cargo test -p mdcore --release --test invariants`
fn fuzz_params(default_seed: u64) -> (usize, u64) {
    let get = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<u64>().ok());
    (
        get("MDCORE_FUZZ_ITERS").unwrap_or(1500) as usize,
        get("MDCORE_FUZZ_SEED").unwrap_or(default_seed),
    )
}

const TOKENS: &[&str] = &[
    "# ",
    "## Title\n",
    "**",
    "_",
    "~~",
    "`",
    "``",
    "```rust\n",
    "```python\n",
    "```\n",
    "~~~\n",
    "```mermaid\ngraph TD\nA-->B\n",
    "```mermaid\nnot a diagram\n",
    "$",
    "$$",
    "\\frac{a}{b}",
    "\\alpha_i^2",
    "\\notacommand{",
    "{",
    "}",
    "<b>",
    "</b>",
    "<i>",
    "</i>",
    "<p align=center>",
    "</p>",
    "<div>",
    "</div>",
    "<img src=\"a.png\" alt=\"x\">",
    "<img src=\"https://e.com/i.png\">",
    "![alt](y.png)",
    "![alt](https://e.com/z.png)",
    "[l](u)",
    "[l](#anchor)",
    "[ref]",
    "<a href=\"https://e.com\">",
    "</a>",
    "> ",
    "> [!NOTE]\n> ",
    "> [!WARNING]\n",
    "- ",
    "1. ",
    "- [x] ",
    "| a | b |\n|---|---|\n| 1 | 2 |\n",
    "| x |\n",
    "\n\n",
    "\n",
    " ",
    "\t",
    "text",
    "word ",
    "é",
    "✓",
    "—",
    "日本語",
    "<!--",
    "-->",
    "<script>",
    "</script>",
    "<style>",
    "</style>",
    "&amp;",
    "&bogus;",
    "<table><tr><td>",
    "</td></tr></table>",
    "<pre>",
    "</pre>",
    "<pre><code class=\"language-rust\">",
    "</code>",
    "<details><summary>",
    "</summary>",
    "</details>",
    "<ul><li>",
    "</li></ul>",
    "<h2>",
    "</h2>",
    "<br>",
    "<hr>",
    "---\n",
    "***\n",
    "[^1]",
    "[^1]: note\n",
    "<<",
    ">>",
    "<",
    ">",
    "\u{FFFC}",
    "\r\n",
    "\u{0}",
    "http://x.y",
    "<http://x.y>",
];

fn random_doc(rng: &mut Rng) -> String {
    let n = 1 + rng.below(60);
    (0..n).map(|_| TOKENS[rng.below(TOKENS.len())]).collect()
}

fn check(src: &str, dark: bool) -> Rendered {
    let r = render_with(
        src,
        RenderOpts {
            dark,
            ..Default::default()
        },
    );
    let len = r.text.len();
    let boundary = |o: usize| r.text.is_char_boundary(o);

    for s in &r.spans {
        assert!(
            s.start < s.end && s.end <= len,
            "span out of range {s:?} (len {len}) for {src:?}"
        );
        assert!(
            boundary(s.start) && boundary(s.end),
            "span not on char boundary {s:?} for {src:?}"
        );
        if let Kind::Syn(i) = s.kind {
            assert!(
                (i as usize) < r.palette.len(),
                "palette index {i} out of range for {src:?}"
            );
        }
    }
    // spans are sorted by (start, longest first): the GUI binary-searches on `start`
    assert!(
        r.spans.windows(2).all(|w| w[0].start <= w[1].start),
        "spans not sorted for {src:?}"
    );

    for (s, url) in &r.links {
        assert!(
            s.start < s.end && s.end <= len && boundary(s.start) && boundary(s.end),
            "bad link span for {src:?}"
        );
        assert!(!url.is_empty() || len > 0);
    }
    assert!(
        r.links.windows(2).all(|w| w[0].0.start <= w[1].0.start),
        "links not sorted for {src:?}"
    );

    for (slug, off) in &r.anchors {
        assert!(
            *off <= len && boundary(*off),
            "anchor {slug:?} offset out of range for {src:?}"
        );
    }

    // Exactly one U+FFFC per image, at the recorded byte offset, in increasing order.
    let placeholders = r.text.matches('\u{FFFC}').count();
    assert_eq!(
        placeholders,
        r.images.len(),
        "placeholder count != image count for {src:?}"
    );
    let mut prev = None;
    for img in &r.images {
        assert!(
            img.byte + 3 <= len && boundary(img.byte),
            "image offset out of range for {src:?}"
        );
        assert_eq!(
            &r.text[img.byte..img.byte + 3],
            "\u{FFFC}",
            "no placeholder at image offset for {src:?}"
        );
        assert!(prev.is_none_or(|p| p < img.byte), "images not in order for {src:?}");
        prev = Some(img.byte);
        if let ImageSource::Svg { svg, .. } = &img.source {
            assert!(svg.contains("<svg"), "generated image is not SVG for {src:?}");
        }
    }

    // Output never ends in a blank line and never contains NUL or the raw markup we strip.
    assert!(!r.text.ends_with("\n\n"), "trailing blank lines for {src:?}");
    assert!(!r.text.contains('\0'), "NUL in output for {src:?}");
    r
}

#[test]
fn random_documents_keep_all_invariants() {
    let (iters, seed) = fuzz_params(0x9E37_79B9_7F4A_7C15);
    let mut rng = Rng(seed | 1);
    for i in 0..iters {
        let doc = random_doc(&mut rng);
        let a = check(&doc, i % 2 == 0);
        // rendering is deterministic (including the parallel highlighting pass)
        let b = render_with(
            &doc,
            RenderOpts {
                dark: i % 2 == 0,
                ..Default::default()
            },
        );
        assert_eq!(a.text, b.text, "non-deterministic text for {doc:?}");
        assert_eq!(a.spans, b.spans, "non-deterministic spans for {doc:?}");
    }
}

#[test]
fn every_prefix_of_a_rich_document_is_safe() {
    // Truncation at any byte exercises unclosed fences, tags, math and tables.
    let doc = "# T\n\n**b** _i_ `c` [l](#t) ![i](a.png) $x^2$ <b>h</b>\n\n```rust\nfn f() {}\n```\n\n> [!TIP]\n> t\n\n| a |\n|---|\n| 1 |\n\n$$\\frac{1}{2}$$\n\n```mermaid\ngraph TD\nA-->B\n```\n\n<details><summary>s</summary>\n\nbody\n\n</details>\n";
    for end in (0..=doc.len()).filter(|e| doc.is_char_boundary(*e)) {
        check(&doc[..end], true);
    }
}

#[test]
fn stray_placeholder_characters_in_the_input_are_neutralised() {
    let r = render_with("a \u{FFFC} b ![i](x.png) c \u{FFFC}\n", RenderOpts::default());
    assert_eq!(r.images.len(), 1);
    assert_eq!(
        r.text.matches('\u{FFFC}').count(),
        1,
        "only the real placeholder may remain: {:?}",
        r.text
    );
}

#[test]
fn sanitize_only_touches_nul_and_object_markers() {
    assert!(matches!(
        mdcore::sanitize("plain é ✓ text"),
        std::borrow::Cow::Borrowed(_)
    ));
    assert_eq!(mdcore::sanitize("a\0b\u{FFFC}c"), "a\u{FFFD}b\u{FFFD}c");
}

#[test]
fn source_mode_spans_are_valid_for_random_documents() {
    let (iters, seed) = fuzz_params(0xDEAD_BEEF_CAFE_F00D);
    let mut rng = Rng(seed | 1);
    for _ in 0..iters {
        let raw = random_doc(&mut rng);
        let text = mdcore::sanitize(&raw);
        let spans = mdcore::spans(&text);
        for s in &spans {
            assert!(
                s.start < s.end && s.end <= text.len(),
                "span {s:?} out of range for {raw:?}"
            );
            assert!(
                text.is_char_boundary(s.start) && text.is_char_boundary(s.end),
                "span {s:?} off boundary for {raw:?}"
            );
        }
        // byte -> char conversion must keep every span inside the character count
        let chars = text.chars().count();
        for s in mdcore::to_char_offsets(&text, &spans) {
            assert!(
                s.start < s.end && s.end <= chars,
                "char span {s:?} out of range ({chars} chars) for {raw:?}"
            );
        }
    }
}
