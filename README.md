# mdview

[![CI](https://github.com/ianstorrs-cd/mdview/actions/workflows/ci.yml/badge.svg)](https://github.com/ianstorrs-cd/mdview/actions/workflows/ci.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)

A fast Markdown viewer for GTK4/libadwaita, written in Rust. **Prototype.**

It renders on worker threads and only touches the part of the document you are looking at,
so opening a 10 MB file with thousands of formulas takes about a second and scrolling stays
smooth.

```sh
mdview FILE.md            # rendered preview (default, read-only)
mdview --source FILE.md   # the Markdown source, styled
```

The header button switches between the two views. The preview is read-only by construction
(a separate text view with a guard that resets `editable`); editing, if it is ever added,
belongs to the source view only.

## Features

| Feature | How |
|---|---|
| CommonMark + GFM (tables, task lists, strikethrough, footnotes, frontmatter) | [pulldown-cmark](https://crates.io/crates/pulldown-cmark) |
| Syntax highlighting, light and dark | [syntect](https://crates.io/crates/syntect) + [two-face](https://crates.io/crates/two-face) grammars; blocks are coloured in parallel; capped per block and per document |
| GitHub alerts (`> [!NOTE]`, `TIP`, `IMPORTANT`, `WARNING`, `CAUTION`) | tinted block with a coloured title |
| Raw HTML subset (`b i u s code kbd sup sub a img br hr p div center h1-h6 ul ol li pre details summary table`) | [html5ever](https://crates.io/crates/html5ever) tokenizer; scripts, styles and comments are dropped, unknown tags are ignored and their text kept |
| Math `$…$` and `$$…$$` | [latex-rust](https://crates.io/crates/latex-rust) → SVG in the theme's colour, baseline-aligned inline |
| Mermaid diagrams | [mermaid-svg](https://crates.io/crates/mermaid-svg) → SVG in the theme's palette |
| Local images (PNG, JPEG, SVG, …) | decoded off-thread, lazily near the viewport; SVG files follow the dark theme |
| Links | `#anchor` (GitHub-style heading ids); relative `.md` links open in place with Back (button, <kbd>Alt</kbd>+<kbd>←</kbd>, mouse back button); `http(s)`/`mailto` open externally |
| Live reload | file watcher + banner; identical-content saves are ignored |
| Theme | follows the system light/dark setting live; re-renders and keeps the scroll position |

### Deliberate limits

* Remote images are **not fetched** (they appear as links): no silent network access.
* Links with other schemes (`javascript:`, `file:`, …), missing files and non-document files
  are refused (see `mdcore::links`).
* `<details>` is always shown expanded; HTML tables are plain text columns; Markdown tables are
  monospace text wrapped to the pane width (and re-wrapped on resize); cells keep bold, italic,
  code, strikethrough and links, but not images or rendered math.
* Generated images are drawn at 1x (soft on HiDPI).
* Math and Mermaid coverage is whatever the (young) crates support; failures fall back to
  showing the source. Inputs are size-capped so a document cannot hang the viewer.
* No editing yet.

## Building

Requires Rust 1.91+ and the GTK4 and libadwaita development files.

```sh
# Debian/Ubuntu
sudo apt install libgtk-4-dev libadwaita-1-dev pkg-config librsvg2-common
cargo build --release
target/release/mdview README.md
```

The workspace has two crates:

* `crates/mdcore` – everything that is not GUI: parsing, rendering to styled text, highlighting,
  link policy, SVG helpers. No GTK dependency, so it builds and tests anywhere.
* `crates/mdview` – the GTK4/libadwaita application.

## Testing

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace            # unit tests + randomised renderer invariants
```

The renderer's invariant test feeds random token soups through the renderer. For a longer
soak run: `MDCORE_FUZZ_ITERS=200000 MDCORE_FUZZ_SEED=7 cargo test -p mdcore --release --test invariants`.

Three **window-driving self-tests** (links and navigation, live reload, theme switching) open a
real GTK window, so they need a display:

```sh
cargo build --release
scripts/gui-selftests.sh                    # on a desktop
xvfb-run -a scripts/gui-selftests.sh        # headless
```

Other developer hooks: `mdview --bench FILE` (load and scroll timings with a frame-gap probe),
`mdview --shot OUT.png FILE` (renders only the app's own window to a PNG),
`MDVIEW_SIZE=WxH`, `MDVIEW_SCROLL=px`, and `cargo run --release -p mdcore --example probe`.

## Continuous integration

GitHub Actions (`.github/workflows/ci.yml`):

| Job | Runs | Gate |
|---|---|---|
| `core` | `cargo fmt --check`, clippy `-D warnings`, `cargo test` for `mdcore` | required |
| `msrv` | `mdcore` tests on the declared minimum Rust version | required |
| `app` | clippy, unit tests and a release build of `mdview` with GTK installed | required |
| `gui-selftests` | the four window tests under Xvfb with software rendering | **advisory** (`continue-on-error`) until proven stable on runners |

## Contributing / hooks

```sh
pip install pre-commit
pre-commit install          # pre-commit, pre-push and commit-msg hooks
pre-commit run --all-files
```

On commit: formatting and lint (`cargo fmt`, `cargo clippy -D warnings`), whitespace and
file hygiene, and a check that no absolute home-directory path is committed. On push:
`cargo test --workspace`. The `commit-msg` hook enforces this repository's policy that
commit messages carry no AI-tool attribution trailers.

## License

Licensed under either of

* Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
* MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.

### Third-party material

mdview is built from third-party crates, each under its own licence (see `Cargo.lock` and each
crate's metadata). Two bundle data worth knowing about: `latex-rust` embeds the **STIX Two Math**
font (SIL Open Font License 1.1), and `two-face` ships syntax definitions and colour themes
taken from the `bat` project, each with its own permissive licence. If you redistribute built
binaries, include those notices.
