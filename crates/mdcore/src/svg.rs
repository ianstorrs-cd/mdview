//! Cheap facts about an SVG document, read from its header only.

/// Display size in pixels from the root `<svg>` element: `width`/`height` when they are
/// absolute (px, pt or unitless), otherwise the `viewBox`. Used to reserve layout space
/// before the image is decoded, so nothing jumps when it arrives.
pub fn size_hint(svg: &str) -> Option<(i32, i32)> {
    // Only the root element counts: skip any `<?xml ...?>` / comments before it, and stop at
    // its first '>' so nested `<marker viewBox=...>` cannot be mistaken for it.
    let start = svg.find("<svg")?;
    let root_end = svg[start..]
        .find('>')
        .map_or(svg.len(), |i| start + i)
        .min(start + 2000);
    let head = &svg[start..root_end];

    let attr = |name: &str| -> Option<&str> {
        let key = format!(" {name}=\"");
        let i = head.find(&key)? + key.len();
        let rest = &head[i..];
        Some(&rest[..rest.find('"')?])
    };
    let absolute = |v: &str| -> Option<f64> {
        let split = v.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(v.len());
        let n: f64 = v[..split].parse().ok()?;
        match v[split..].trim() {
            "pt" => Some(n * 96.0 / 72.0),
            "" | "px" => Some(n),
            _ => None, // %, em, ...: not a size we can use
        }
    };

    let from_attrs = attr("width").and_then(absolute).zip(attr("height").and_then(absolute));
    let from_viewbox = || {
        let vb = attr("viewBox")?;
        let n: Vec<f64> = vb
            .split(|c: char| c.is_whitespace() || c == ',')
            .filter(|s| !s.is_empty())
            .filter_map(|s| s.parse().ok())
            .collect();
        (n.len() == 4).then(|| (n[2], n[3]))
    };
    let (w, h) = from_attrs.or_else(from_viewbox)?;
    (w >= 1.0 && h >= 1.0 && w < 100_000.0 && h < 100_000.0).then(|| (w.round() as i32, h.round() as i32))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_sizes_in_px_pt_and_unitless() {
        assert_eq!(
            size_hint(r#"<svg xmlns="x" width="300" height="100" viewBox="0 0 1 1">"#),
            Some((300, 100))
        );
        assert_eq!(size_hint(r#"<svg width="72pt" height="36pt">"#), Some((96, 48)));
        assert_eq!(size_hint(r#"<svg width="10.5px" height="20px">"#), Some((11, 20)));
    }

    #[test]
    fn percent_width_falls_back_to_viewbox_and_ignores_nested_viewboxes() {
        let svg = r#"<svg width="100%" viewBox="0 0 817 246" style="max-width: 817px;"><defs><marker viewBox="0 0 10 10"></marker></defs>"#;
        assert_eq!(size_hint(svg), Some((817, 246)));
        assert_eq!(size_hint(r#"<svg viewBox="0,0,50,25">"#), Some((50, 25)));
    }

    #[test]
    fn unusable_headers_give_none() {
        assert_eq!(size_hint("<svg>"), None);
        assert_eq!(size_hint(r#"<svg width="100%" height="100%">"#), None);
        assert_eq!(size_hint(r#"<svg width="0" height="0">"#), None);
        assert_eq!(size_hint(""), None);
        assert_eq!(size_hint("not svg at all"), None);
    }

    #[test]
    fn xml_declaration_and_comments_before_the_root_are_skipped() {
        let svg = "<?xml version=\"1.0\"?>\n<!-- c -->\n<svg width=\"20pt\" height=\"10pt\">";
        assert_eq!(size_hint(svg), Some((27, 13)));
    }

    #[test]
    fn real_generated_images_have_sensible_sizes() {
        use crate::render::{ImageSource, render};
        let r = render("$x^2$ and\n\n```mermaid\nflowchart LR\n  A --> B\n```\n\n$$\\frac{a}{b}$$\n");
        assert_eq!(r.images.len(), 3);
        for img in &r.images {
            let ImageSource::Svg { svg, .. } = &img.source else {
                panic!()
            };
            let (w, h) = size_hint(svg).unwrap_or_else(|| panic!("no size for {:?}", &svg[..svg.len().min(120)]));
            assert!(w >= 5 && h >= 5 && w < 5000 && h < 5000, "implausible {w}x{h}");
        }
    }
}
