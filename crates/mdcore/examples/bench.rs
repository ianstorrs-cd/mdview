use std::time::Instant;

fn doc(target: usize) -> String {
    let mut s = String::new();
    let mut i = 0;
    while s.len() < target {
        s.push_str(&format!(
            "## Section {i}\n\nSome **bold** and _italic_ text with a [link](http://example.com/{i}) and `code` here, plus ~~strike~~ words and math $x^2$.\n\n> quote {i}\n\n- item a\n- item b\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n```\nlet x = {i};\n```\n\n"
        ));
        i += 1;
    }
    s
}

fn main() {
    println!(
        "{:>10} {:>9} {:>11} {:>10} {:>12}",
        "size", "spans", "parse", "to_chars", "diff(1 edit)"
    );
    for kb in [100usize, 1_000, 10_000] {
        let t = doc(kb * 1000);
        let t0 = Instant::now();
        let sp = mdcore::spans(&t);
        let parse = t0.elapsed();
        let t1 = Instant::now();
        let ch = mdcore::to_char_offsets(&t, &sp);
        let conv = t1.elapsed();
        let mut t2s = t.clone();
        let at = t2s.len() / 2;
        let at = (at..).find(|i| t2s.is_char_boundary(*i)).unwrap();
        t2s.insert(at, 'x');
        let sp2 = mdcore::spans(&t2s);
        let t3 = Instant::now();
        let (r, a) = mdcore::diff(&mdcore::shift(&sp, at, 1), &sp2);
        let d = t3.elapsed();
        println!(
            "{:>8}KB {:>9} {:>11.2?} {:>10.2?} {:>12.2?}  (chars={}, -{} +{})",
            kb,
            sp.len(),
            parse,
            conv,
            d,
            ch.len(),
            r.len(),
            a.len()
        );
    }
}
