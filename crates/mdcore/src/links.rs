//! What should happen when a link in a document is activated?
//!
//! Pure functions, so the policy is testable without a GUI. The policy is
//! deliberately conservative: a viewer must not launch arbitrary schemes or files.

use std::path::{Path, PathBuf};

#[derive(Debug, PartialEq, Eq)]
pub enum LinkAction {
    /// `#heading-id` in the current document.
    Anchor(String),
    /// http(s)/mailto: hand to the desktop's default handler.
    External(String),
    /// Another Markdown/text document: open it in the viewer (optionally at an anchor).
    Markdown { path: PathBuf, anchor: Option<String> },
    /// A local image: open with the default image viewer.
    Image(PathBuf),
    /// Anything else (unknown scheme, missing file, other file types).
    Refuse(String),
}

pub fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let (Some(h), Some(l)) = ((b[i + 1] as char).to_digit(16), (b[i + 2] as char).to_digit(16))
        {
            out.push((h * 16 + l) as u8);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn scheme(url: &str) -> Option<&str> {
    let i = url.find(':')?;
    let s = &url[..i];
    let ok = !s.is_empty()
        && s.chars().next().unwrap().is_ascii_alphabetic()
        && s.chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c));
    ok.then_some(s)
}

fn ext(p: &Path) -> String {
    p.extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

/// Resolve a relative/absolute file reference (ignoring `#fragment` and `?query`)
/// against the directory of `current`. Returns the path only if the file exists.
pub fn resolve_local(current: &Path, url: &str) -> Option<PathBuf> {
    let rel = url.split(['#', '?']).next().unwrap_or("");
    if rel.is_empty() || scheme(rel).is_some() || rel.starts_with("//") {
        return None;
    }
    let rel = percent_decode(rel);
    let p = Path::new(&rel);
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        current.parent().unwrap_or(Path::new(".")).join(p)
    };
    joined.canonicalize().ok()
}

pub fn classify_link(current: &Path, url: &str) -> LinkAction {
    let url = url.trim();
    if let Some(frag) = url.strip_prefix('#') {
        return LinkAction::Anchor(percent_decode(frag).to_lowercase());
    }
    if let Some(s) = scheme(url) {
        return match s.to_ascii_lowercase().as_str() {
            "http" | "https" | "mailto" => LinkAction::External(url.to_string()),
            other => LinkAction::Refuse(format!("unsupported link scheme '{other}:'")),
        };
    }
    if url.starts_with("//") {
        return LinkAction::Refuse("protocol-relative links are not followed".into());
    }
    let frag = url
        .split_once('#')
        .map(|(_, f)| percent_decode(f).to_lowercase())
        .filter(|f| !f.is_empty());
    let Some(path) = resolve_local(current, url) else {
        return LinkAction::Refuse(format!("file not found: {url}"));
    };
    if !path.is_file() {
        return LinkAction::Refuse(format!("not a regular file: {}", path.display()));
    }
    match ext(&path).as_str() {
        "md" | "markdown" | "mdown" | "mkd" | "txt" => {
            if path == current.canonicalize().unwrap_or_else(|_| current.to_path_buf()) {
                return match frag {
                    Some(f) => LinkAction::Anchor(f),
                    None => LinkAction::Refuse("link points at this document".into()),
                };
            }
            LinkAction::Markdown { path, anchor: frag }
        }
        "png" | "jpg" | "jpeg" | "gif" | "svg" | "webp" | "bmp" => LinkAction::Image(path),
        other => LinkAction::Refuse(format!("not opening .{other} files from a document")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (PathBuf, PathBuf) {
        let d = std::env::temp_dir().join(format!("mdcore-links-{}", std::process::id()));
        std::fs::create_dir_all(d.join("docs")).unwrap();
        std::fs::create_dir_all(d.join("assets")).unwrap();
        let cur = d.join("README.md");
        for f in ["README.md", "docs/other doc.md", "assets/t.svg", "run.sh"] {
            std::fs::write(d.join(f), "x").unwrap();
        }
        (d, cur)
    }

    #[test]
    fn anchors_and_external() {
        let (_, cur) = setup();
        assert_eq!(
            classify_link(&cur, "#Quickstart-For"),
            LinkAction::Anchor("quickstart-for".into())
        );
        assert!(matches!(
            classify_link(&cur, "https://example.com/x"),
            LinkAction::External(_)
        ));
        assert!(matches!(classify_link(&cur, "mailto:a@b.c"), LinkAction::External(_)));
    }

    #[test]
    fn dangerous_schemes_are_refused() {
        let (_, cur) = setup();
        for u in [
            "javascript:alert(1)",
            "file:///etc/passwd",
            "ssh://host",
            "//evil.example/x",
            "vscode://x",
        ] {
            assert!(matches!(classify_link(&cur, u), LinkAction::Refuse(_)), "{u}");
        }
    }

    #[test]
    fn relative_markdown_with_anchor_and_encoding() {
        let (d, cur) = setup();
        match classify_link(&cur, "./docs/other%20doc.md#Setup") {
            LinkAction::Markdown { path, anchor } => {
                assert_eq!(path, d.join("docs/other doc.md").canonicalize().unwrap());
                assert_eq!(anchor.as_deref(), Some("setup"));
            }
            o => panic!("{o:?}"),
        }
    }

    #[test]
    fn images_open_externally_other_files_refused_missing_refused() {
        let (_, cur) = setup();
        assert!(matches!(classify_link(&cur, "./assets/t.svg"), LinkAction::Image(_)));
        assert!(matches!(classify_link(&cur, "./run.sh"), LinkAction::Refuse(_)));
        assert!(matches!(classify_link(&cur, "./nope.md"), LinkAction::Refuse(_)));
    }

    #[test]
    fn link_to_self_with_anchor_is_an_anchor() {
        let (_, cur) = setup();
        assert_eq!(classify_link(&cur, "./README.md#top"), LinkAction::Anchor("top".into()));
    }

    #[test]
    fn resolve_local_strips_fragment_and_query() {
        let (d, cur) = setup();
        assert_eq!(
            resolve_local(&cur, "assets/t.svg?raw=1#x"),
            Some(d.join("assets/t.svg").canonicalize().unwrap())
        );
        assert_eq!(resolve_local(&cur, "https://x/y.png"), None);
    }

    #[test]
    fn percent_decode_edge_cases() {
        assert_eq!(percent_decode("a%20b%2"), "a b%2");
        assert_eq!(percent_decode("%"), "%");
        assert_eq!(percent_decode("%e2%9c%93"), "✓");
    }
}
