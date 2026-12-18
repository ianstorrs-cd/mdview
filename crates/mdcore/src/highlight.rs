//! Syntax highlighting for fenced code blocks (syntect grammars + two-face extras).
//!
//! Produces compact style runs (byte ranges + an index into a palette) instead of
//! HTML, so the GUI can apply them as text tags lazily, like every other span.

use std::collections::HashMap;
use std::sync::OnceLock;
use syntect::easy::HighlightLines;
use syntect::highlighting::{FontStyle, Theme};
use syntect::parsing::{SyntaxReference, SyntaxSet};
use two_face::theme::EmbeddedThemeName;

/// A distinct foreground colour + font flags. Interned in a [`Palette`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SynStyle {
    pub rgb: u32,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
}

#[derive(Debug, Default, Clone)]
pub struct Palette {
    pub styles: Vec<SynStyle>,
    index: HashMap<SynStyle, u16>,
}

impl Palette {
    pub fn intern(&mut self, s: SynStyle) -> u16 {
        if let Some(&i) = self.index.get(&s) {
            return i;
        }
        let i = self.styles.len() as u16;
        self.styles.push(s);
        self.index.insert(s, i);
        i
    }
}

/// One coloured run inside a code block: byte range (relative to the code) + palette index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Run {
    pub start: usize,
    pub end: usize,
    pub style: u16,
}

/// Blocks above this size are left plain: highlighting is linear but not free, and
/// a multi-megabyte "code block" is data, not code worth colouring.
pub const MAX_BLOCK_BYTES: usize = 256 * 1024;

fn syntaxes() -> &'static SyntaxSet {
    static S: OnceLock<SyntaxSet> = OnceLock::new();
    S.get_or_init(two_face::syntax::extra_newlines)
}

fn theme(dark: bool) -> &'static Theme {
    static D: OnceLock<Theme> = OnceLock::new();
    static L: OnceLock<Theme> = OnceLock::new();
    let cell = if dark { &D } else { &L };
    cell.get_or_init(|| {
        let set = two_face::theme::extra();
        let name = if dark {
            EmbeddedThemeName::OneHalfDark
        } else {
            EmbeddedThemeName::Github
        };
        set.get(name).clone()
    })
}

/// The first word of a fence's info string: "rust", "rust,ignore", "{.rust}", "python title=x".
pub fn language_token(info: &str) -> &str {
    let t = info.trim().trim_start_matches('{').trim_start_matches('.');
    t.split(|c: char| c.is_whitespace() || c == ',' || c == '{' || c == '}' || c == '=')
        .next()
        .unwrap_or("")
}

fn canonical(token: &str) -> String {
    let t = token.to_ascii_lowercase();
    let mapped = match t.as_str() {
        "sh" | "shell" | "zsh" | "console" | "terminal" | "shell-session" | "shellsession" => "bash",
        "js" | "node" | "mjs" => "javascript",
        "ts" => "typescript",
        "py" | "python3" => "python",
        "yml" => "yaml",
        "c++" | "cc" | "hpp" => "cpp",
        "rs" => "rust",
        "golang" => "go",
        "md" => "markdown",
        "docker" => "dockerfile",
        "make" => "makefile",
        "ps1" | "pwsh" => "powershell",
        "kt" => "kotlin",
        "rb" => "ruby",
        "objc" | "objective-c" => "objective-c",
        "html5" => "html",
        other => return other.to_string(),
    };
    mapped.to_string()
}

fn find_syntax(token: &str) -> Option<&'static SyntaxReference> {
    if token.is_empty() {
        return None;
    }
    let t = canonical(token);
    if matches!(
        t.as_str(),
        "text" | "txt" | "plain" | "plaintext" | "none" | "output" | "log"
    ) {
        return None;
    }
    let set = syntaxes();
    set.find_syntax_by_token(&t)
        .or_else(|| set.find_syntax_by_extension(&t))
}

/// Does a grammar exist for this info string?
pub fn is_known(info: &str) -> bool {
    find_syntax(language_token(info)).is_some()
}

/// A coloured run with its style inline (not yet interned): lets blocks be highlighted
/// independently, e.g. in parallel, and merged into one palette afterwards.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StyleRun {
    pub start: usize,
    pub end: usize,
    pub style: SynStyle,
}

/// Highlight `code`; `None` when the language is unknown, the block is too large, or the
/// highlighter errors. Pure (no shared mutable state), so it can run on any thread.
pub fn highlight_styles(info: &str, code: &str, dark: bool) -> Option<Vec<StyleRun>> {
    if code.len() > MAX_BLOCK_BYTES {
        return None;
    }
    let syntax = find_syntax(language_token(info))?;
    let set = syntaxes();
    let mut hl = HighlightLines::new(syntax, theme(dark));
    let mut runs: Vec<StyleRun> = Vec::new();
    let mut off = 0usize;
    for line in syntect::util::LinesWithEndings::from(code) {
        let regions = hl.highlight_line(line, set).ok()?;
        for (style, text) in regions {
            let (start, end) = (off, off + text.len());
            off = end;
            if text.trim().is_empty() {
                continue; // whitespace needs no colour
            }
            let fg = style.foreground;
            let s = SynStyle {
                rgb: (fg.r as u32) << 16 | (fg.g as u32) << 8 | fg.b as u32,
                bold: style.font_style.contains(FontStyle::BOLD),
                italic: style.font_style.contains(FontStyle::ITALIC),
                underline: style.font_style.contains(FontStyle::UNDERLINE),
            };
            // Merge with the previous run when contiguous and identical: far fewer tags.
            match runs.last_mut() {
                Some(last) if last.style == s && last.end == start => last.end = end,
                _ => runs.push(StyleRun { start, end, style: s }),
            }
        }
    }
    Some(runs)
}

/// Like [`highlight_styles`] but interns styles into `pal` and returns palette indices.
pub fn highlight(info: &str, code: &str, dark: bool, pal: &mut Palette) -> Option<Vec<Run>> {
    Some(
        highlight_styles(info, code, dark)?
            .into_iter()
            .map(|r| Run {
                start: r.start,
                end: r.end,
                style: pal.intern(r.style),
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const RUST: &str = "fn main() {\n    let x = 42; // answer\n    println!(\"hi {}\", x);\n}\n";

    #[test]
    fn rust_is_coloured_with_several_styles() {
        let mut p = Palette::default();
        let runs = highlight("rust", RUST, true, &mut p).expect("rust grammar");
        assert!(runs.len() > 8, "{} runs", runs.len());
        assert!(p.styles.len() >= 4, "only {} distinct styles", p.styles.len());
        for r in &runs {
            assert!(r.start < r.end && r.end <= RUST.len());
            assert!(RUST.is_char_boundary(r.start) && RUST.is_char_boundary(r.end));
        }
        // the comment must be one coloured run
        let c = RUST.find("// answer").unwrap();
        assert!(runs.iter().any(|r| r.start <= c && r.end >= c + "// answer".len()));
    }

    #[test]
    fn dark_and_light_themes_differ() {
        let (mut a, mut b) = (Palette::default(), Palette::default());
        highlight("rust", RUST, true, &mut a).unwrap();
        highlight("rust", RUST, false, &mut b).unwrap();
        assert_ne!(a.styles, b.styles);
    }

    #[test]
    fn aliases_and_info_string_forms() {
        let mut p = Palette::default();
        for info in [
            "sh",
            "bash",
            "shell",
            "rs",
            "py",
            "python title=\"x\"",
            "rust,ignore",
            "{.rust}",
            "json",
            "yaml",
            "toml",
            "c",
            "cpp",
            "javascript",
            "js",
            "dockerfile",
            "diff",
            "html",
            "xml",
        ] {
            assert!(
                highlight(info, "echo hi\n", true, &mut p).is_some(),
                "no grammar for {info:?}"
            );
        }
    }

    #[test]
    fn unknown_or_plain_languages_return_none() {
        let mut p = Palette::default();
        assert!(highlight("", "x", true, &mut p).is_none());
        assert!(highlight("text", "x", true, &mut p).is_none());
        assert!(highlight("definitely-not-a-language", "x", true, &mut p).is_none());
    }

    #[test]
    fn oversized_blocks_are_left_plain() {
        let mut p = Palette::default();
        let big = "let x = 1;\n".repeat(MAX_BLOCK_BYTES / 10);
        assert!(highlight("rust", &big, true, &mut p).is_none());
    }

    #[test]
    fn multibyte_text_keeps_char_boundaries() {
        let code = "let s = \"héllo — ✓\";\n";
        let mut p = Palette::default();
        let runs = highlight("rust", code, true, &mut p).unwrap();
        for r in runs {
            assert!(code.is_char_boundary(r.start) && code.is_char_boundary(r.end));
        }
    }

    #[test]
    fn language_token_parsing() {
        assert_eq!(language_token("rust,ignore"), "rust");
        assert_eq!(language_token(" {.python .numberLines} "), "python");
        assert_eq!(language_token("sh title=x"), "sh");
        assert_eq!(language_token(""), "");
    }
}
