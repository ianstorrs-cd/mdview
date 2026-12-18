//! Tokenise raw HTML fragments that appear inside Markdown.
//!
//! Only the WHATWG *tokenizer* (html5ever) is used: it gives correct tag/attribute
//! parsing and entity decoding without building a DOM. The renderer maps tokens onto
//! styled text; anything it does not understand is dropped while its text is kept.

use html5ever::tendril::StrTendril;
use html5ever::tokenizer::{BufferQueue, TagKind, Token, TokenSink, TokenSinkResult, Tokenizer};
use std::cell::RefCell;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HtmlTok {
    Open {
        name: String,
        attrs: Vec<(String, String)>,
        self_closing: bool,
    },
    Close(String),
    Text(String),
}

impl HtmlTok {
    pub fn attr<'a>(attrs: &'a [(String, String)], name: &str) -> Option<&'a str> {
        attrs.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }
}

struct Sink(RefCell<Vec<HtmlTok>>);

impl TokenSink for Sink {
    type Handle = ();

    fn process_token(&self, token: Token, _line: u64) -> TokenSinkResult<()> {
        let mut out = self.0.borrow_mut();
        match token {
            Token::TagToken(t) => {
                let name = t.name.to_string().to_ascii_lowercase();
                match t.kind {
                    TagKind::StartTag => out.push(HtmlTok::Open {
                        name,
                        attrs: t
                            .attrs
                            .iter()
                            .map(|a| (a.name.local.to_string().to_ascii_lowercase(), a.value.to_string()))
                            .collect(),
                        self_closing: t.self_closing,
                    }),
                    TagKind::EndTag => out.push(HtmlTok::Close(name)),
                }
            }
            Token::CharacterTokens(s) => {
                let s: &str = &s;
                // merge adjacent character runs
                if let Some(HtmlTok::Text(prev)) = out.last_mut() {
                    prev.push_str(s);
                } else {
                    out.push(HtmlTok::Text(s.to_string()));
                }
            }
            _ => {} // comments, doctype, parse errors, NULs: ignored
        }
        TokenSinkResult::Continue
    }
}

pub fn tokenize(fragment: &str) -> Vec<HtmlTok> {
    let queue = BufferQueue::default();
    queue.push_back(StrTendril::from_slice(fragment));
    let tok = Tokenizer::new(Sink(RefCell::new(Vec::new())), Default::default());
    let _ = tok.feed(&queue);
    tok.end();
    tok.sink.0.take()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_attributes_and_text() {
        let t = tokenize(r#"<p align="center">Hi <b>there</b> &amp; <img src='a.png' alt="x"/></p>"#);
        assert_eq!(
            t[0],
            HtmlTok::Open {
                name: "p".into(),
                attrs: vec![("align".into(), "center".into())],
                self_closing: false
            }
        );
        assert!(t.contains(&HtmlTok::Text("Hi ".into())));
        assert!(t.contains(&HtmlTok::Text(" & ".into()))); // entity decoded
        match t
            .iter()
            .find(|x| matches!(x, HtmlTok::Open { name, .. } if name == "img"))
            .unwrap()
        {
            HtmlTok::Open {
                attrs, self_closing, ..
            } => {
                assert_eq!(HtmlTok::attr(attrs, "src"), Some("a.png"));
                assert_eq!(HtmlTok::attr(attrs, "alt"), Some("x"));
                assert!(*self_closing);
            }
            _ => unreachable!(),
        }
        assert_eq!(t.last(), Some(&HtmlTok::Close("p".into())));
    }

    #[test]
    fn comments_are_dropped_and_names_lowercased() {
        let t = tokenize("<!-- hidden --><BR><B>x</B>");
        assert!(!t.iter().any(|x| matches!(x, HtmlTok::Text(s) if s.contains("hidden"))));
        assert!(matches!(&t[0], HtmlTok::Open { name, .. } if name == "br"));
        assert!(matches!(&t[1], HtmlTok::Open { name, .. } if name == "b"));
    }

    #[test]
    fn unclosed_and_garbage_input_does_not_panic() {
        for s in [
            "<",
            "<a href=",
            "<div><span>",
            "</p></p>",
            "<<<>>>",
            "&#xZZ; &bogus;",
            "<a b='unterminated>",
        ] {
            let _ = tokenize(s);
        }
    }
}
