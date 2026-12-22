use lsp_types::{Location, LocationLink, Range, SymbolKind, Uri};

/// A definition collected from a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Definition {
    /// Name of the LSP server that produced this definition.
    pub server: String,
    /// File the definition lives in.
    pub uri: Uri,
    /// Range of the definition inside [`Self::uri`].
    pub range: Range,
    /// Symbol name, when the server provided one (plain
    /// `textDocument/definition` locations carry no name).
    pub name: Option<String>,
    /// Symbol kind, when the server provided one.
    pub kind: Option<SymbolKind>,
}

impl Definition {
    /// 1-based, inclusive span of this definition's range. An end at
    /// column 0 belongs to the preceding line, not this one.
    pub const fn span(&self) -> (usize, usize) {
        let start = self.range.start.line as usize + 1;
        let mut end = self.range.end.line as usize + 1;
        if end > start && self.range.end.character == 0 {
            end -= 1;
        }
        (start, end)
    }

    pub(crate) fn from_location(server: &str, location: &Location) -> Self {
        Self {
            server: server.to_string(),
            uri: location.uri.clone(),
            range: location.range,
            name: None,
            kind: None,
        }
    }

    pub(crate) fn from_location_link(server: &str, link: &LocationLink) -> Self {
        Self {
            server: server.to_string(),
            uri: link.target_uri.clone(),
            range: link.target_selection_range,
            name: None,
            kind: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use lsp_types::Position;

    use super::*;

    /// The constructors copy the URI and range through untouched and
    /// carry no name or kind of their own.
    #[test]
    fn definition_constructors_copy_uri_and_range_without_a_name() {
        let uri = Uri::from_str("file:///proj/a.txt").unwrap();
        let location = Location {
            uri: uri.clone(),
            range: Range {
                start: Position {
                    line: 0,
                    character: 3,
                },
                end: Position {
                    line: 0,
                    character: 8,
                },
            },
        };
        let def = Definition::from_location("fake", &location);
        assert_eq!(
            (def.server.as_str(), def.uri, def.range),
            ("fake", uri.clone(), location.range)
        );
        assert_eq!((def.name, def.kind), (None, None));

        let link = LocationLink {
            target_uri: uri.clone(),
            target_range: Range {
                start: Position {
                    line: 0,
                    character: 0,
                },
                end: Position {
                    line: 2,
                    character: 1,
                },
            },
            target_selection_range: location.range,
            origin_selection_range: None,
        };
        let def = Definition::from_location_link("fake", &link);
        assert_eq!(def.range, location.range);
        assert_eq!(def.uri, uri);
    }
}
