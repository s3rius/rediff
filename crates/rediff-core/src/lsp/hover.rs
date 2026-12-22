use lsp_types::{HoverContents, MarkedString, MarkupKind};

/// The docs a hover answer carries: the server's text about the symbol,
/// and whether it rides as markdown — fences and all — or plain prose.
///
/// What the review's hover card renders is the whole of it; the range
/// the hover covered stays behind, the card naming the symbol by the
/// word the reviewer hovers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoverDocs {
    pub markdown: bool,
    pub text: String,
}

impl HoverDocs {
    /// One server's hover contents as docs: a markup answer keeps its
    /// markdown, a marked string rides plain unless it names markdown,
    /// and several parts join into one text.
    pub(crate) fn from_contents(contents: &HoverContents) -> Self {
        match contents {
            HoverContents::Markup(markup) => Self {
                markdown: markup.kind == MarkupKind::Markdown,
                text: markup.value.clone(),
            },
            HoverContents::Scalar(scalar) => Self::from_marked_string(scalar),
            HoverContents::Array(items) => {
                let parts: Vec<Self> = items.iter().map(Self::from_marked_string).collect();
                // The parts join as one answer: the markdown flag
                // stands when any part carries it, the way [`Self::merged`]
                // joins several servers' answers.
                Self::merged(parts).unwrap_or(Self {
                    markdown: false,
                    text: String::new(),
                })
            }
        }
    }

    /// One marked string as docs: plain text unless it names markdown —
    /// a language hint of `markdown` marks the answer as such, and any
    /// other hint (a code language) leaves it plain: the review colors
    /// no code of its own here.
    fn from_marked_string(scalar: &MarkedString) -> Self {
        match scalar {
            MarkedString::String(text) => Self {
                markdown: false,
                text: text.clone(),
            },
            MarkedString::LanguageString(language) => Self {
                markdown: language.language.eq_ignore_ascii_case("markdown"),
                text: language.value.clone(),
            },
        }
    }

    /// Several servers' docs as one: every text rides in order, and the
    /// markdown flag stands when any answer carries markdown.
    pub(crate) fn merged(docs: Vec<Self>) -> Option<Self> {
        let mut docs = docs.into_iter();
        let mut first = docs.next()?;
        let mut markdown = first.markdown;
        for doc in docs {
            markdown |= doc.markdown;
            first.text.push_str("\n\n");
            first.text.push_str(&doc.text);
        }
        first.markdown = markdown;
        Some(first)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A hover answer's contents as docs: markdown keeps its flag, a
    /// marked string rides plain unless it names markdown, an array's
    /// parts join into one text with the flag standing when any part
    /// carries it.
    #[test]
    fn hover_contents_become_docs() {
        let markdown = HoverDocs::from_contents(&HoverContents::Markup(lsp_types::MarkupContent {
            kind: MarkupKind::Markdown,
            value: "The **symbol**.".to_owned(),
        }));
        assert!(markdown.markdown);
        assert_eq!(markdown.text, "The **symbol**.");

        let plain = HoverDocs::from_contents(&HoverContents::Markup(lsp_types::MarkupContent {
            kind: MarkupKind::PlainText,
            value: "the symbol".to_owned(),
        }));
        assert!(!plain.markdown);
        assert_eq!(plain.text, "the symbol");

        let string = HoverDocs::from_contents(&HoverContents::Scalar(MarkedString::String(
            "a string".to_owned(),
        )));
        assert!(!string.markdown);
        assert_eq!(string.text, "a string");

        let language = HoverDocs::from_contents(&HoverContents::Scalar(
            MarkedString::LanguageString(lsp_types::LanguageString {
                language: "rust".to_owned(),
                value: "fn main() {}".to_owned(),
            }),
        ));
        assert!(!language.markdown);
        assert_eq!(language.text, "fn main() {}");

        // A marked string naming markdown rides as markdown: the hint
        // is the server's word that its text is markup.
        let marked = HoverDocs::from_contents(&HoverContents::Scalar(
            MarkedString::LanguageString(lsp_types::LanguageString {
                language: "markdown".to_owned(),
                value: "See the [docs](https://example.com).".to_owned(),
            }),
        ));
        assert!(marked.markdown);
        assert_eq!(marked.text, "See the [docs](https://example.com).");

        let array = HoverDocs::from_contents(&HoverContents::Array(vec![
            MarkedString::String("first".to_owned()),
            MarkedString::String("second".to_owned()),
        ]));
        assert!(!array.markdown);
        assert_eq!(array.text, "first\n\nsecond");

        // An array whose parts name markdown stands as markdown, and
        // the texts join in order.
        let mixed = HoverDocs::from_contents(&HoverContents::Array(vec![
            MarkedString::LanguageString(lsp_types::LanguageString {
                language: "markdown".to_owned(),
                value: "**bold** prose".to_owned(),
            }),
            MarkedString::LanguageString(lsp_types::LanguageString {
                language: "rust".to_owned(),
                value: "fn main() {}".to_owned(),
            }),
        ]));
        assert!(mixed.markdown, "any part's markdown stands");
        assert_eq!(mixed.text, "**bold** prose\n\nfn main() {}");

        let empty = HoverDocs::from_contents(&HoverContents::Array(vec![]));
        assert!(!empty.markdown);
        assert_eq!(empty.text, "");
    }

    /// Several servers' docs as one: the texts ride in order, the
    /// markdown flag stands when any answer carries it, and no docs at
    /// all merge into nothing.
    #[test]
    fn hover_docs_merge_in_order() {
        let merged = HoverDocs::merged(vec![
            HoverDocs {
                markdown: true,
                text: "first".to_owned(),
            },
            HoverDocs {
                markdown: false,
                text: "second".to_owned(),
            },
        ])
        .expect("two docs merge");
        assert!(merged.markdown, "any answer's markdown stands");
        assert_eq!(merged.text, "first\n\nsecond");

        assert!(HoverDocs::merged(vec![]).is_none(), "nothing merges");
    }
}
