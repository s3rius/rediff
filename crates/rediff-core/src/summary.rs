//! Per-hunk summaries: the compact structural blocks the LLM pass groups
//! into reviewable chunks. One block per candidate — hunk ids, locations,
//! touched symbols and links — never raw diffs: the LLM's context stays
//! small and structural.
//!
//! Rendering shape (exact wording iterates):
//!
//! ```text
//! Candidate 0
//!   files: src/validation.rs, src/handlers.rs
//!   hunks:
//!     #7  src/validation.rs:10-25  +struct UserValidator, +function validate_user
//!     #8  src/handlers.rs:40-52  ~function signup_handler
//!   links: #8 -> #7 (validate_user defined in src/validation.rs)
//! ```

use std::collections::BTreeMap;

use lsp_types::SymbolKind;

use crate::analysis::{Analysis, Candidate, HunkRef, Link, TouchedSymbol};

/// Render one summary block per candidate, in candidate order.
pub fn summarize(analysis: &Analysis) -> Vec<String> {
    analysis
        .candidates
        .iter()
        .enumerate()
        .map(|(index, candidate)| render_candidate(index, candidate))
        .collect()
}

fn render_candidate(index: usize, candidate: &Candidate) -> String {
    let mut lines = vec![format!("Candidate {index}")];

    // Distinct files the candidate touches, in hunk order.
    let mut files: Vec<&str> = Vec::new();
    for hunk in &candidate.hunks {
        if !files.contains(&hunk.path.as_str()) {
            files.push(hunk.path.as_str());
        }
    }
    lines.push(format!("  files: {}", files.join(", ")));

    lines.push("  hunks:".to_owned());
    for hunk in &candidate.hunks {
        lines.push(format!("    {}", render_hunk(hunk)));
    }

    // Links are a candidate-level fact; standalone candidates have none.
    let rendered_links = render_links(&candidate.links);
    if !rendered_links.is_empty() {
        lines.push(format!("  links: {rendered_links}"));
    }

    lines.join("\n")
}

/// One hunk line: `#id  location` plus its touched symbols. Pure deletions
/// carry their old-side range and a `(deleted)` marker — there is no
/// new-side content to point at or query.
fn render_hunk(hunk: &HunkRef) -> String {
    // Pure deletions have no new-side lines: the old-side range is the only
    // location that exists.
    let (mut location, deleted) = if hunk.span.new_lines == 0 {
        (
            render_range(&hunk.path, hunk.span.old_start, hunk.span.old_lines),
            true,
        )
    } else {
        (
            render_range(&hunk.path, hunk.span.new_start, hunk.span.new_lines),
            false,
        )
    };
    if deleted {
        location.push_str(" (deleted)");
    }
    let mut line = format!("#{}  {location}", hunk.id);
    if !hunk.symbols.is_empty() {
        let symbols: Vec<String> = hunk.symbols.iter().map(render_symbol).collect();
        line.push_str("  ");
        line.push_str(&symbols.join(", "));
    }
    line
}

/// `path:start-end` (1-based, inclusive); a zero-length side collapses to
/// the bare path.
fn render_range(path: &str, start: usize, lines: usize) -> String {
    if lines == 0 {
        path.to_owned()
    } else {
        format!("{path}:{start}-{}", start + lines - 1)
    }
}

/// `+struct UserValidator` for an addition, `~function signup_handler` for
/// a modification of existing code. Kinds outside the label table fall back
/// to the bare name.
fn render_symbol(symbol: &TouchedSymbol) -> String {
    let sign = if symbol.added { "+" } else { "~" };
    let kind = kind_label(symbol.kind);
    if kind.is_empty() {
        format!("{sign}{}", symbol.name)
    } else {
        format!("{sign}{kind} {}", symbol.name)
    }
}

/// Language-neutral labels for the LSP symbol kinds: the protocol's kinds
/// are the same across languages, so the labels are too. Kinds outside the
/// table (out-of-range values a server may report) render as bare names.
const KIND_LABELS: &[(SymbolKind, &str)] = &[
    (SymbolKind::FILE, "file"),
    (SymbolKind::MODULE, "module"),
    (SymbolKind::NAMESPACE, "namespace"),
    (SymbolKind::PACKAGE, "package"),
    (SymbolKind::CLASS, "class"),
    (SymbolKind::METHOD, "method"),
    (SymbolKind::PROPERTY, "property"),
    (SymbolKind::FIELD, "field"),
    (SymbolKind::CONSTRUCTOR, "constructor"),
    (SymbolKind::ENUM, "enum"),
    (SymbolKind::INTERFACE, "interface"),
    (SymbolKind::FUNCTION, "function"),
    (SymbolKind::VARIABLE, "variable"),
    (SymbolKind::CONSTANT, "constant"),
    (SymbolKind::STRING, "string"),
    (SymbolKind::NUMBER, "number"),
    (SymbolKind::BOOLEAN, "boolean"),
    (SymbolKind::ARRAY, "array"),
    (SymbolKind::OBJECT, "object"),
    (SymbolKind::KEY, "key"),
    (SymbolKind::NULL, "null"),
    (SymbolKind::ENUM_MEMBER, "member"),
    (SymbolKind::STRUCT, "struct"),
    (SymbolKind::EVENT, "event"),
    (SymbolKind::OPERATOR, "operator"),
    (SymbolKind::TYPE_PARAMETER, "type parameter"),
];

fn kind_label(kind: SymbolKind) -> &'static str {
    KIND_LABELS
        .iter()
        .find(|(candidate, _)| *candidate == kind)
        .map_or("", |(_, label)| *label)
}

/// Links grouped by target and symbol: `#8, #9 -> #7 (validate_user defined
/// in src/validation.rs)`. Definition-fallback edges carry no symbol and
/// render as a bare `#from -> #to`. Groups join with `; `.
fn render_links(links: &[Link]) -> String {
    let mut groups: BTreeMap<(usize, &str, &str), Vec<usize>> = BTreeMap::new();
    for link in links {
        groups
            .entry((
                link.to,
                link.symbol.as_deref().unwrap_or(""),
                link.symbol_file.as_deref().unwrap_or(""),
            ))
            .or_default()
            .push(link.from);
    }

    // BTreeMap keeps the group order deterministic (by target, then symbol).
    let parts: Vec<String> = groups
        .iter()
        .map(|((to, symbol, symbol_file), froms)| {
            // `links` arrives sorted by `(from, to)`, so each group's hunks
            // are already ascending.
            let froms: Vec<String> = froms.iter().map(|from| format!("#{from}")).collect();
            let detail = if symbol.is_empty() {
                String::new()
            } else if symbol_file.is_empty() {
                format!(" ({symbol})")
            } else {
                format!(" ({symbol} defined in {symbol_file})")
            };
            format!("{} -> #{to}{detail}", froms.join(", "))
        })
        .collect();
    parts.join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse::HunkSpan;

    fn symbol(name: &str, kind: SymbolKind, added: bool) -> TouchedSymbol {
        TouchedSymbol {
            name: name.to_owned(),
            kind,
            added,
        }
    }

    fn hunk(
        id: usize,
        path: &str,
        new_start: usize,
        new_lines: usize,
        symbols: Vec<TouchedSymbol>,
    ) -> HunkRef {
        HunkRef {
            id,
            path: path.to_owned(),
            span: HunkSpan {
                old_start: 1,
                old_lines: new_lines.max(1),
                new_start,
                new_lines,
            },
            symbols,
        }
    }

    #[test]
    fn renders_a_candidate_block() {
        // Hunks across three files, two of them linked through one symbol.
        let analysis = Analysis {
            candidates: vec![Candidate {
                hunks: vec![
                    hunk(
                        7,
                        "src/validation.rs",
                        10,
                        16,
                        vec![
                            symbol("UserValidator", SymbolKind::STRUCT, true),
                            symbol("validate_user", SymbolKind::FUNCTION, true),
                        ],
                    ),
                    hunk(
                        8,
                        "src/handlers.rs",
                        40,
                        13,
                        vec![symbol("signup_handler", SymbolKind::FUNCTION, false)],
                    ),
                    hunk(9, "tests/test_signup.rs", 1, 30, vec![]),
                ],
                links: vec![
                    Link {
                        from: 8,
                        to: 7,
                        symbol: Some("validate_user".to_owned()),
                        symbol_file: Some("src/validation.rs".to_owned()),
                    },
                    Link {
                        from: 9,
                        to: 7,
                        symbol: Some("validate_user".to_owned()),
                        symbol_file: Some("src/validation.rs".to_owned()),
                    },
                ],
            }],
        };

        let summaries = summarize(&analysis);
        assert_eq!(summaries.len(), 1);
        assert_eq!(
            summaries[0],
            [
                "Candidate 0",
                "  files: src/validation.rs, src/handlers.rs, tests/test_signup.rs",
                "  hunks:",
                "    #7  src/validation.rs:10-25  +struct UserValidator, +function validate_user",
                "    #8  src/handlers.rs:40-52  ~function signup_handler",
                "    #9  tests/test_signup.rs:1-30",
                "  links: #8, #9 -> #7 (validate_user defined in src/validation.rs)",
            ]
            .join("\n")
        );
    }

    #[test]
    fn deletion_hunks_show_their_old_range_and_no_links_line() {
        let analysis = Analysis {
            candidates: vec![Candidate {
                hunks: vec![HunkRef {
                    id: 3,
                    path: "src/gone.rs".to_owned(),
                    span: HunkSpan {
                        old_start: 1,
                        old_lines: 40,
                        new_start: 0,
                        new_lines: 0,
                    },
                    symbols: Vec::new(),
                }],
                links: Vec::new(),
            }],
        };

        let summaries = summarize(&analysis);
        assert_eq!(
            summaries[0],
            [
                "Candidate 0",
                "  files: src/gone.rs",
                "  hunks:",
                "    #3  src/gone.rs:1-40 (deleted)",
            ]
            .join("\n")
        );
    }

    #[test]
    fn neutral_kind_labels_render_for_any_language() {
        // The labels come from the language-neutral LSP kinds, not from any
        // one language's keywords.
        let analysis = Analysis {
            candidates: vec![Candidate {
                hunks: vec![hunk(
                    1,
                    "src/other.rs",
                    1,
                    1,
                    vec![
                        symbol("THING", SymbolKind::VARIABLE, true),
                        symbol("run", SymbolKind::FUNCTION, false),
                    ],
                )],
                links: Vec::new(),
            }],
        };

        let summaries = summarize(&analysis);
        assert_eq!(
            summaries[0],
            [
                "Candidate 0",
                "  files: src/other.rs",
                "  hunks:",
                "    #1  src/other.rs:1-1  +variable THING, ~function run",
            ]
            .join("\n")
        );
    }

    #[test]
    fn symbol_less_links_render_bare() {
        let analysis = Analysis {
            candidates: vec![Candidate {
                hunks: vec![
                    hunk(0, "src/lib.rs", 5, 2, vec![]),
                    hunk(1, "src/other.rs", 1, 1, vec![]),
                ],
                links: vec![Link {
                    from: 0,
                    to: 1,
                    symbol: None,
                    symbol_file: None,
                }],
            }],
        };

        let summaries = summarize(&analysis);
        assert_eq!(
            summaries[0],
            [
                "Candidate 0",
                "  files: src/lib.rs, src/other.rs",
                "  hunks:",
                "    #0  src/lib.rs:5-6",
                "    #1  src/other.rs:1-1",
                "  links: #0 -> #1",
            ]
            .join("\n")
        );
    }

    #[test]
    fn out_of_range_kinds_render_as_bare_names() {
        // A server may report a kind outside the protocol's range; the
        // summary degrades to the bare name rather than guessing.
        let unknown: SymbolKind =
            serde_json::from_value(serde_json::json!(999)).expect("out-of-range kind");
        let analysis = Analysis {
            candidates: vec![Candidate {
                hunks: vec![hunk(
                    0,
                    "src/lib.rs",
                    1,
                    1,
                    vec![symbol("MYSTERY", unknown, true)],
                )],
                links: Vec::new(),
            }],
        };

        let summaries = summarize(&analysis);
        assert_eq!(
            summaries[0],
            [
                "Candidate 0",
                "  files: src/lib.rs",
                "  hunks:",
                "    #0  src/lib.rs:1-1  +MYSTERY",
            ]
            .join("\n")
        );
    }

    #[test]
    fn candidates_render_in_order_and_link_groups_join() {
        let analysis = Analysis {
            candidates: vec![
                Candidate {
                    hunks: vec![hunk(0, "a.rs", 1, 1, vec![]), hunk(2, "b.rs", 1, 1, vec![])],
                    links: vec![
                        Link {
                            from: 2,
                            to: 0,
                            symbol: Some("foo".to_owned()),
                            symbol_file: Some("a.rs".to_owned()),
                        },
                        Link {
                            from: 0,
                            to: 2,
                            symbol: None,
                            symbol_file: None,
                        },
                    ],
                },
                Candidate {
                    hunks: vec![hunk(
                        5,
                        "c.rs",
                        3,
                        2,
                        vec![symbol("baz", SymbolKind::ENUM, false)],
                    )],
                    links: Vec::new(),
                },
            ],
        };

        let summaries = summarize(&analysis);
        assert_eq!(summaries.len(), 2);
        assert_eq!(
            summaries[0],
            [
                "Candidate 0",
                "  files: a.rs, b.rs",
                "  hunks:",
                "    #0  a.rs:1-1",
                "    #2  b.rs:1-1",
                // Groups sort by target hunk: (0, "foo", …) before (2, "", …).
                "  links: #2 -> #0 (foo defined in a.rs); #0 -> #2",
            ]
            .join("\n")
        );
        assert_eq!(
            summaries[1],
            [
                "Candidate 1",
                "  files: c.rs",
                "  hunks:",
                "    #5  c.rs:3-4  ~enum baz",
            ]
            .join("\n")
        );
    }

    #[test]
    fn no_candidates_renders_no_blocks() {
        let summaries = summarize(&Analysis {
            candidates: Vec::new(),
        });
        assert_eq!(summaries, Vec::<String>::new());
    }
}
