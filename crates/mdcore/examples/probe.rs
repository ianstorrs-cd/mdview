use std::time::Instant;

fn probe(name: &str, src: &str) {
    let t = Instant::now();
    let r = mdcore::render_with(
        src,
        mdcore::RenderOpts {
            dark: true,
            ..Default::default()
        },
    );
    let ms = t.elapsed().as_secs_f64() * 1e3;
    let svg_bytes: usize = r
        .images
        .iter()
        .map(|i| match &i.source {
            mdcore::ImageSource::Svg { svg, .. } => svg.len(),
            _ => 0,
        })
        .sum();
    println!(
        "{name:<28} src {:>8} B  render {:>9.1} ms  text {:>8} B  spans {:>7}  images {:>4}  svg {:>9} B",
        src.len(),
        ms,
        r.text.len(),
        r.spans.len(),
        r.images.len(),
        svg_bytes
    );
}

fn main() {
    probe(
        "600KB one-line rust",
        &format!("```rust\n{}\n```\n", "let x = 1; ".repeat(60000)),
    );
    probe(
        "3000 nested <div>",
        &format!("{}deep{}\n", "<div>".repeat(3000), "</div>".repeat(3000)),
    );
    probe(
        "nested frac x200",
        &format!("${}x{}$\n", "\\frac{1}{".repeat(200), "}".repeat(200)),
    );
    probe("huge formula 20000 terms", &format!("$${}1$$\n", "x+".repeat(20000)));
    probe(
        "mermaid 400 nodes",
        &format!(
            "```mermaid\ngraph TD\n{}\n```\n",
            (0..400)
                .map(|i| format!("  N{i} --> N{}", i + 1))
                .collect::<Vec<_>>()
                .join("\n")
        ),
    );
    probe("5000 unclosed <b>", &format!("{}unclosed\n", "<b>".repeat(5000)));
    probe(
        "table 2000 rows",
        &format!("<table>{}</table>\n", "<tr><td>x</td><td>y</td></tr>".repeat(2000)),
    );
    probe(
        "300 alerts",
        &(0..300)
            .map(|i| format!("> [!NOTE]\n> alert {i}\n"))
            .collect::<Vec<_>>()
            .join("\n"),
    );
}
