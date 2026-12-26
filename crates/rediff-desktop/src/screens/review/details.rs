//! The `<details>` blocks a comment body carries: GitHub's collapsible
//! disclosure — the summary line over the content it hides. The split
//! reads the body's mdast tree (the same parse the Markdown views
//! ride) and cuts every top-level details block out of the prose, so
//! the page can stand each one as a foldable box and the prose between
//! them as Markdown of its own. The hidden Markdown rides verbatim —
//! nested details split in their turn when the box renders their
//! content.
//!
//! The reading follows `CommonMark`'s own: a `<details>` at a line's
//! head opens an HTML block that runs to the next blank line, so the
//! group spans several nodes — the opening tag and the summary where
//! the block carries them, the hidden Markdown parsed between them,
//! the closing tag in another. A blank line breaks the opening block
//! away from the summary's own block, and the summary stands up across
//! the break the way GitHub's reading does. Depth counts the details
//! tags inside the HTML blocks alone: a tag written inside the hidden
//! Markdown's prose or code stands as content, not structure — the way
//! GitHub reads it.

use std::ops::Range;

use markdown::{ParseOptions, mdast};

/// The tag names the split reads, as bytes — HTML tags are ASCII, and
/// the scan works on bytes so no slice can split a character.
const DETAILS: &[u8] = b"details";
const SUMMARY: &[u8] = b"summary";

/// One piece of a comment body as the page renders it.
#[derive(Debug)]
pub(super) enum BodySegment {
    /// Prose Markdown — everything that is not a details block, the
    /// source between the blocks kept verbatim.
    Markdown(String),
    /// A `<details>` block: the summary's raw inner Markdown (HTML and
    /// all — the Markdown view stands the markup up), whether the
    /// `open` attribute stands the block open to begin with, and the
    /// hidden Markdown — verbatim source, which may itself carry
    /// further details blocks.
    Details {
        summary: String,
        initially_open: bool,
        inner: String,
    },
}

/// The body split into its details blocks and the prose between them:
/// one block per `<details>` that stands at a line's head and closes
/// within the body, the rest standing as Markdown. A body the parse
/// cannot read — or an unclosed block — stands whole: the flat reading
/// never hides a word.
pub(super) fn split_details(body: &str) -> Vec<BodySegment> {
    // The common body carries no markup at all: no `<` stands no HTML
    // block, and the split owes nothing to the parse.
    if !body.contains('<') {
        return vec![BodySegment::Markdown(body.to_owned())];
    }
    let Some(mdast::Node::Root(root)) = parse_root(body) else {
        return vec![BodySegment::Markdown(body.to_owned())];
    };
    let mut segments = Vec::new();
    let mut prose_start = 0usize;
    let mut ix = 0;
    while ix < root.children.len() {
        let Some(group) = details_group(&root.children, ix) else {
            ix += 1;
            continue;
        };
        push_prose(body, prose_start..group.start, &mut segments);
        segments.push(BodySegment::Details {
            summary: group.summary,
            initially_open: group.initially_open,
            inner: body[group.inner_start..group.inner_end].to_owned(),
        });
        prose_start = group.end;
        ix = group.next;
    }
    push_prose(body, prose_start..body.len(), &mut segments);
    segments
}

/// The prose slice as a Markdown segment — a stretch that carries no
/// words at all stands no segment.
fn push_prose(body: &str, range: Range<usize>, segments: &mut Vec<BodySegment>) {
    let text = &body[range];
    if text.trim().is_empty() {
        return;
    }
    segments.push(BodySegment::Markdown(text.to_owned()));
}

/// The body's mdast root — `None` when the parse fails or panics. The
/// `markdown` crate panics on some inputs (wooorm/markdown-rs#275), and
/// a comment body comes from outside the app: the panic must not take
/// the app down. The flat reading stands in its place, the same
/// footing gpui-base's own Markdown parse rides.
fn parse_root(body: &str) -> Option<mdast::Node> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        markdown::to_mdast(body, &ParseOptions::gfm())
    }))
    .ok()
    .and_then(Result::ok)
}

/// One details block found in the body: where it stands in the source
/// and what it carries.
struct DetailsGroup {
    /// The byte range the block occupies — the opening node's start
    /// through the closing tag's end.
    start: usize,
    end: usize,
    /// The child index after the node carrying the closing tag.
    next: usize,
    summary: String,
    initially_open: bool,
    /// The hidden Markdown's byte range — verbatim source.
    inner_start: usize,
    inner_end: usize,
}

/// The details block standing at `children[ix]`, or `None` when the
/// node carries no `<details>` opening tag — or the tag never closes.
fn details_group(children: &[mdast::Node], ix: usize) -> Option<DetailsGroup> {
    let mdast::Node::Html(html) = &children[ix] else {
        return None;
    };
    let offset = children[ix].position()?.start.offset;
    let value = html.value.as_str();
    // The opening tag: the block's stand and the summary's start.
    let (tag_start, tag_end) = find_tag(value, DETAILS, 0, false)?;
    let initially_open = has_open_attribute(&value[tag_start..tag_end]);
    let (mut summary, inner_start_rel) = extract_summary(value, tag_end);
    let mut inner_start = offset + inner_start_rel;
    // The opening tag stands one disclosure open; the scan reads the
    // tags after it.
    let (mut depth, closer) = scan_details(value, tag_end, 1);
    // The closing tag may stand in the opening node itself — the
    // one-line form — or in a later HTML block. So may the summary: a
    // blank line breaks the opening block away from it, and GitHub's
    // own reading stands the summary up across the break, the hidden
    // slice starting past it. Prose or code between the blocks stands
    // as the body's Markdown, never structure of the group: only the
    // HTML blocks' tags count.
    let (close_node_offset, close_start, close_end, next) =
        if let Some((close_start, close_end)) = closer {
            (offset, close_start, close_end, ix + 1)
        } else {
            let mut found = None;
            for (later_ix, later) in children.iter().enumerate().skip(ix + 1) {
                let mdast::Node::Html(later_html) = later else {
                    continue;
                };
                let later_offset = later.position()?.start.offset;
                let later_value = later_html.value.as_str();
                if summary.is_none() {
                    let (found_summary, sum_inner_rel) = extract_summary(later_value, 0);
                    if found_summary.is_some() {
                        summary = found_summary;
                        inner_start = later_offset + sum_inner_rel;
                    }
                }
                let (new_depth, later_closer) = scan_details(later_value, 0, depth);
                depth = new_depth;
                if let Some((close_start, close_end)) = later_closer {
                    found = Some((later_offset, close_start, close_end, later_ix + 1));
                    break;
                }
            }
            found?
        };
    // A summary left unclosed swallows the fragment whole; the clamp
    // keeps the hidden slice sane — an empty block rather than a panic.
    inner_start = inner_start.min(close_node_offset + close_start);
    Some(DetailsGroup {
        start: offset,
        end: close_node_offset + close_end,
        next,
        summary: summary.unwrap_or_default(),
        initially_open,
        inner_start,
        inner_end: close_node_offset + close_start,
    })
}

/// The next `<name>` or `</name>` tag in `haystack` at or after `from`,
/// the name matched case-insensitively as HTML does. Returns the tag's
/// byte range — the start at the `<`, the end just past the `>` — or
/// `None` when no such tag stands. The name must stand whole: `<detailsx>`
/// is not `<details>`.
fn find_tag(haystack: &str, name: &[u8], from: usize, closing: bool) -> Option<(usize, usize)> {
    let bytes = haystack.as_bytes();
    let mut ix = from;
    while ix < bytes.len() {
        let rel = bytes[ix..].iter().position(|&b| b == b'<')? + ix;
        let start = rel;
        let mut cursor = start + 1;
        if closing {
            if bytes.get(cursor).copied() != Some(b'/') {
                ix = start + 1;
                continue;
            }
            cursor += 1;
        }
        if cursor + name.len() > bytes.len()
            || !bytes[cursor..cursor + name.len()].eq_ignore_ascii_case(name)
        {
            ix = start + 1;
            continue;
        }
        cursor += name.len();
        // The boundary: the tag's own shape — whitespace, `>`, or `/`.
        if !matches!(
            bytes.get(cursor),
            Some(b' ' | b'\t' | b'\n' | b'\r' | b'>' | b'/')
        ) {
            ix = start + 1;
            continue;
        }
        let rel_gt = bytes[cursor..].iter().position(|&b| b == b'>')?;
        return Some((start, cursor + rel_gt + 1));
    }
    None
}

/// Scan `value` from `from` for details tags under a running `depth` —
/// the count of disclosures open when the scan starts. Returns the
/// depth the scan ends at and, when a closing tag brought it to zero,
/// that tag's byte range in `value`.
fn scan_details(value: &str, from: usize, mut depth: i32) -> (i32, Option<(usize, usize)>) {
    let mut ix = from;
    loop {
        let open = find_tag(value, DETAILS, ix, false);
        let close = find_tag(value, DETAILS, ix, true);
        let next = match (open, close) {
            (Some(o), Some(c)) => Some(if o.0 <= c.0 { (o, false) } else { (c, true) }),
            (Some(o), None) => Some((o, false)),
            (None, Some(c)) => Some((c, true)),
            (None, None) => None,
        };
        let Some(((tag_start, tag_end), is_close)) = next else {
            return (depth, None);
        };
        ix = tag_end;
        if is_close {
            depth -= 1;
            if depth <= 0 {
                return (depth, Some((tag_start, tag_end)));
            }
        } else {
            depth += 1;
        }
    }
}

/// The summary block of a `<details>` opening: the raw Markdown between
/// `<summary>` and `</summary>` — HTML and all, GitHub's shape — and
/// the offset the hidden content starts at: past `</summary>`, or past
/// the tag the summary stands in when the opening block carries none.
/// An unclosed `<summary>` swallows the rest of the fragment. `None`
/// stands for no summary in this fragment at all.
fn extract_summary(value: &str, from: usize) -> (Option<String>, usize) {
    let Some((_, sum_end)) = find_tag(value, SUMMARY, from, false) else {
        return (None, from);
    };
    match find_tag(value, SUMMARY, sum_end, true) {
        Some((close_start, close_end)) => (Some(value[sum_end..close_start].to_owned()), close_end),
        None => (Some(value[sum_end..].to_owned()), value.len()),
    }
}

/// Whether the `<details ...>` opening tag carries the `open`
/// attribute — the disclosure GitHub stands open to begin with. The
/// attribute stands as its own word: a quoted value and a longer name
/// (`data-open`) do not count.
fn has_open_attribute(open_tag: &str) -> bool {
    let bytes = open_tag.as_bytes();
    let mut in_quote: Option<u8> = None;
    let mut ix = 0;
    while ix < bytes.len() {
        let byte = bytes[ix];
        if let Some(quote) = in_quote {
            if byte == quote {
                in_quote = None;
            }
            ix += 1;
            continue;
        }
        if byte == b'"' || byte == b'\'' {
            in_quote = Some(byte);
        } else if byte == b'o' || byte == b'O' {
            // The attribute's own word: whitespace before it, and
            // whitespace, `=`, or the tag's end after it.
            if ix + 4 <= bytes.len()
                && bytes[ix..ix + 4].eq_ignore_ascii_case(b"open")
                && bytes[..ix].last().is_some_and(u8::is_ascii_whitespace)
                && matches!(
                    bytes.get(ix + 4),
                    None | Some(b' ' | b'\t' | b'\n' | b'\r' | b'=' | b'>')
                )
            {
                return true;
            }
        }
        ix += 1;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::{BodySegment, split_details};

    /// The prose around a block stands as Markdown of its own; the
    /// block itself carries its summary, its closed stand, and the
    /// hidden Markdown verbatim.
    #[test]
    fn the_disclosure_splits_out_of_the_prose() {
        let body = "Before.\n\n<details>\n<summary>Click to expand</summary>\n\n- hidden one\n- hidden two\n\n</details>\n\nAfter.";
        let segments = split_details(body);
        assert_eq!(segments.len(), 3, "the prose on both sides stands");
        assert!(
            matches!(&segments[0], BodySegment::Markdown(text) if text.trim() == "Before."),
            "the prose before stands: {segments:?}"
        );
        assert!(
            matches!(&segments[2], BodySegment::Markdown(text) if text.trim() == "After."),
            "the prose after stands: {segments:?}"
        );
        match &segments[1] {
            BodySegment::Details {
                summary,
                initially_open,
                inner,
            } => {
                assert_eq!(summary, "Click to expand");
                assert!(!initially_open, "the block stands closed by default");
                assert_eq!(inner.trim(), "- hidden one\n- hidden two");
            }
            other @ BodySegment::Markdown(_) => panic!("the block stands: {other:?}"),
        }
    }

    /// The `open` attribute stands the block open to begin with — and
    /// only the attribute's own word: a longer name and a quoted value
    /// do not count.
    #[test]
    fn the_open_attribute_stands_the_block_open() {
        let open = split_details("<details open>\n<summary>x</summary>\n\ny\n\n</details>");
        assert!(
            matches!(
                &open[..],
                [BodySegment::Details {
                    initially_open: true,
                    ..
                }]
            ),
            "the attribute stands the block open: {open:?}"
        );
        let decoy = split_details("<details data-open>\n<summary>x</summary>\n\ny\n\n</details>");
        assert!(
            matches!(
                &decoy[..],
                [BodySegment::Details {
                    initially_open: false,
                    ..
                }]
            ),
            "a longer name does not stand the block open: {decoy:?}"
        );
        let quoted =
            split_details("<details class=\"open\">\n<summary>x</summary>\n\ny\n\n</details>");
        assert!(
            matches!(
                &quoted[..],
                [BodySegment::Details {
                    initially_open: false,
                    ..
                }]
            ),
            "a quoted value does not stand the block open: {quoted:?}"
        );
    }

    /// The one-line form — tags and content in a single HTML block —
    /// splits alike.
    #[test]
    fn the_one_line_form_splits() {
        let segments = split_details("<details><summary>x</summary>body</details>");
        assert!(
            matches!(
                &segments[..],
                [BodySegment::Details { summary, initially_open: false, inner }]
                if summary == "x" && inner == "body"
            ),
            "the one-line form stands: {segments:?}"
        );
    }

    /// A nested block rides the hidden Markdown verbatim — the inner
    /// split finds it in its turn.
    #[test]
    fn nested_details_split_in_turn() {
        let body = "<details>\n<summary>outer</summary>\n\n<details>\n<summary>inner</summary>\n\nhidden\n\n</details>\n\n</details>";
        let segments = split_details(body);
        assert_eq!(segments.len(), 1, "the outer block stands alone");
        let BodySegment::Details { inner, .. } = &segments[0] else {
            panic!("the outer block stands: {segments:?}");
        };
        let nested = split_details(inner);
        assert!(
            matches!(
                &nested[..],
                [BodySegment::Details { summary, .. }] if summary == "inner"
            ),
            "the inner block stands within the hidden Markdown: {nested:?}"
        );
    }

    /// The summary keeps its markup verbatim — the Markdown view stands
    /// the HTML up, the words and the rendering alike.
    #[test]
    fn the_summary_keeps_its_markup() {
        let body = "<details>\n<summary><b>Bold</b> click</summary>\n\nx\n\n</details>";
        assert!(
            matches!(
                &split_details(body)[..],
                [BodySegment::Details { summary, .. }] if summary == "<b>Bold</b> click"
            ),
            "the markup rides verbatim"
        );
    }

    /// The tag names stand case-insensitively, as HTML reads them.
    #[test]
    fn the_tags_stand_case_insensitively() {
        let body = "<DETAILS>\n<SUMMARY>x</SUMMARY>\n\ny\n\n</DETAILS>";
        assert!(
            matches!(
                &split_details(body)[..],
                [BodySegment::Details { summary, inner, .. }] if summary == "x" && inner.trim() == "y"
            ),
            "the upper-case tags stand: {body:?}"
        );
    }

    /// A block that never closes stands flat — the prose keeps every
    /// word, the reading never hides content behind a forgotten tag.
    #[test]
    fn the_unclosed_block_stays_flat() {
        let body = "<details>\n<summary>x</summary>\n\ncontent stands visible\n";
        assert!(
            matches!(&split_details(body)[..], [BodySegment::Markdown(text)] if text == body),
            "the unclosed block stays flat: {body:?}"
        );
    }

    /// A tag written inside the hidden Markdown's prose or code stands
    /// as content, not structure — the closer is the block's own.
    #[test]
    fn a_tag_inside_the_content_is_no_closer() {
        let body = "<details>\n<summary>code</summary>\n\n```html\n<details>fake</details>\n```\n\n</details>";
        let segments = split_details(body);
        assert_eq!(segments.len(), 1, "the fence stands inside the block");
        match &segments[0] {
            BodySegment::Details { inner, .. } => {
                assert!(inner.contains("```html"), "the fence rides: {inner:?}");
                assert!(
                    inner.contains("<details>fake</details>"),
                    "the tags ride: {inner:?}"
                );
            }
            other @ BodySegment::Markdown(_) => panic!("the block stands: {other:?}"),
        }
    }

    /// Prose carrying no details stands whole — the common comment
    /// allocates nothing for the split.
    #[test]
    fn plain_prose_stands_whole() {
        let body = "Looks good to me.\n\n- one\n- two";
        assert!(
            matches!(&split_details(body)[..], [BodySegment::Markdown(text)] if text == body),
            "the prose stands whole: {body:?}"
        );
    }

    /// A summary left unclosed swallows its fragment — the slice stays
    /// sane rather than panicking on the malformed shape.
    #[test]
    fn an_unclosed_summary_does_not_break_the_split() {
        let body = "<details><summary>x</details>";
        let segments = split_details(body);
        assert_eq!(segments.len(), 1, "the malformed block stands once");
    }

    /// The summary stands up across a blank line: the break gives the
    /// opening tag and the summary blocks of their own, and GitHub's
    /// reading stands the summary up regardless — the label rides the
    /// block, not the hidden slice that would otherwise carry the tag
    /// through whole.
    #[test]
    fn the_summary_stands_across_a_blank_line() {
        let body = "| one | two |\n| --- | --- |\n| shit | piss |\n\n\n## ONe \n\n<details>\n\n<summary>shiiiit</summary>\n\n\n# Two \n\n# Three\n\n# Four\n\n</details> \n";
        let segments = split_details(body);
        assert_eq!(
            segments.len(),
            2,
            "the prose before stands as its own segment: {segments:?}"
        );
        match &segments[1] {
            BodySegment::Details { summary, inner, .. } => {
                assert_eq!(
                    summary, "shiiiit",
                    "the summary stands across the break: {segments:?}"
                );
                assert!(
                    inner.contains("# Two"),
                    "the hidden Markdown rides: {inner:?}"
                );
                assert!(
                    !inner.contains("<summary>"),
                    "the summary does not ride twice: {inner:?}"
                );
            }
            other @ BodySegment::Markdown(_) => panic!("the block stands: {other:?}"),
        }
    }
}
