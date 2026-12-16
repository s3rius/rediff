//! One scanner for the chunk diffs' line shape: `filter` slices a chunk's
//! diff by hunk, `pager` reads the touched paths and strips binary sections
//! — all three walk the same text (`diff --git` boundaries, `@@` hunk
//! starts). One parser feeds them all, so the shape stays defined once.

/// One `diff --git` section of a chunk diff: the lines before its first
/// hunk (the `diff --git` boundary, file headers, mode lines, binary
/// markers) and its hunks, each hunk a vector of its full lines.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Section {
    pub header: Vec<String>,
    pub hunks: Vec<Vec<String>>,
}

impl Section {
    /// The section's verbatim text — every line, header first, then each
    /// hunk's.
    pub fn text(&self) -> String {
        let mut out = String::new();
        for line in self.header.iter().chain(self.hunks.iter().flatten()) {
            out.push_str(line);
            out.push('\n');
        }
        out
    }

    /// True when any line of the section is git's binary marker — such a
    /// section cannot apply over a tree that doesn't carry the file.
    pub fn is_binary(&self) -> bool {
        self.header
            .iter()
            .chain(self.hunks.iter().flatten())
            .any(|line| line.starts_with("Binary files "))
    }
}

/// Split `diff` into its `diff --git` sections. Lines before the first
/// boundary ride along in the first section's header; a section with no
/// hunks (mode-only changes, binary markers) keeps its content in the
/// header.
pub fn parse(diff: &str) -> Vec<Section> {
    let mut sections: Vec<Section> = Vec::new();
    let mut current = Section::default();
    let mut in_hunk = false;
    for line in diff.lines() {
        if line.starts_with("diff --git ") && (!current.header.is_empty() || in_hunk) {
            sections.push(std::mem::take(&mut current));
            in_hunk = false;
        }
        if line.starts_with("@@") {
            in_hunk = true;
            current.hunks.push(Vec::new());
        }
        if in_hunk {
            // The just-pushed hunk is the only one that can be missing.
            current
                .hunks
                .last_mut()
                .expect("hunk open")
                .push(line.to_owned());
        } else {
            current.header.push(line.to_owned());
        }
    }
    sections.push(current);
    sections
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boundaries_split_sections_and_hunks_split_them() {
        let sections = parse(
            "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n@@ -5 +5 @@\n-c\n+d\n",
        );
        assert_eq!(sections.len(), 1);
        assert_eq!(
            sections[0].header,
            ["diff --git a/x b/x", "--- a/x", "+++ b/x"]
        );
        assert_eq!(sections[0].hunks.len(), 2);
        assert_eq!(sections[0].hunks[0], ["@@ -1 +1 @@", "-a", "+b"]);
        assert_eq!(sections[0].hunks[1], ["@@ -5 +5 @@", "-c", "+d"]);

        let sections = parse(
            "diff --git a/x b/x\n--- a/x\n@@ -1 +1 @@\n-a\n+b\ndiff --git a/y b/y\n--- a/y\n\
             @@ -1 +1 @@\n-e\n+f\n",
        );
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[1].header[0], "diff --git a/y b/y");
    }

    #[test]
    fn text_rebuilds_the_section_verbatim() {
        let diff = "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n";
        assert_eq!(parse(diff)[0].text(), diff);
    }

    #[test]
    fn binary_sections_are_flagged() {
        let binary = parse("diff --git a/b.dat b/b.dat\nBinary files a/b.dat and b/b.dat differ\n");
        assert!(binary[0].is_binary());

        let text = parse("diff --git a/x b/x\n@@ -1 +1 @@\n-a\n+b\n");
        assert!(!text[0].is_binary());
    }

    #[test]
    fn hunkless_sections_keep_their_content_in_the_header() {
        // Mode-only change: no `@@` line, everything is header.
        let sections = parse("diff --git a/s.sh b/s.sh\nold mode 100644\nnew mode 100755\n");
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].hunks, Vec::<Vec<String>>::new());
        assert_eq!(sections[0].header.len(), 3);
    }
}
