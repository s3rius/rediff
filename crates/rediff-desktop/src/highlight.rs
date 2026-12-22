//! Syntax highlighting beyond the component library's language set:
//! Vue single-file components and Terraform's HCL.
//!
//! The diff viewer and the peek sheets colour code through gpui-component's
//! tree-sitter highlighter, which carries a fixed set of grammars — `.vue`
//! and `.tofu` files are not among them, so without this module they fall
//! back to plain text while their language servers (vue-language-server,
//! tofu-ls) still answer queries about them.
//!
//! The component's [`LanguageRegistry`] is open for registration: a grammar
//! and its queries can be added under any name at any time, and the
//! highlighters already built learn of it through the registry's generation
//! counter. This module registers the two missing languages at startup —
//! [`register`], called from `main` before any window exists — and maps the
//! extensions onto them:
//!
//! - `.vue` rides the `tree-sitter-vue` grammar (the same one Zed uses). Its
//!   queries chain the HTML tag rules under the Vue-specific ones, the way
//!   the upstream `inherits` directives express it, and inject the script,
//!   style, interpolation and directive contents into JavaScript,
//!   TypeScript and CSS.
//! - `.tofu` rides the `tree-sitter-hcl` grammar under the name
//!   `terraform`: `.tofu` files are Terraform's HCL syntax, and the HCL
//!   grammar parses them as such. The highlight queries chain the HCL base
//!   rules under Terraform's refinements (`var.`/`local.`/`data.`
//!   references, the type keywords).
//!
//! The diff viewer detects a file's language from its path itself, but only
//! for the extensions its own table knows — an unknown one renders as plain
//! text no matter what the registry carries. The parsed files therefore
//! ride [`DiffFile::with_language`]'s override instead, applied by
//! [`with_extra_languages`] wherever a patch becomes files for the viewer;
//! the peek sheets' picker previews map the extensions in their own table
//! (`review::peek::preview_language`).

use gpui_kit::{
    SharedString,
    component::{
        diff::DiffFile,
        highlighter::{GrammarConfig, LanguageRegistry},
    },
};

/// The HTML tag rules the Vue query inherits: `tree-sitter-vue`'s own
/// `queries/html_tags/highlights.scm`, verbatim.
const VUE_HTML_TAGS_HIGHLIGHTS: &str = include_str!("../queries/vue/html-tags.highlights.scm");
/// The Vue-specific rules: `tree-sitter-vue`'s `queries/vue/highlights.scm`,
/// verbatim — its leading `inherits` comment names the file above.
const VUE_HIGHLIGHTS: &str = include_str!("../queries/vue/vue.highlights.scm");
/// The block and expression injections, restated for the predicates the
/// runtime enforces (see the file's header).
const VUE_INJECTIONS: &str = include_str!("../queries/vue/injections.scm");
/// The HCL base rules: nvim-treesitter's `queries/hcl/highlights.scm`,
/// verbatim — they match the node types `tree-sitter-hcl` carries.
const HCL_HIGHLIGHTS: &str = include_str!("../queries/terraform/hcl.highlights.scm");
/// Terraform's refinements over them: nvim-treesitter's
/// `queries/terraform/highlights.scm`, verbatim — its leading `inherits`
/// comment names the file above.
const TERRAFORM_HIGHLIGHTS: &str = include_str!("../queries/terraform/terraform.highlights.scm");

/// Register the extra grammars into the component's [`LanguageRegistry`].
///
/// Idempotent — the registrations simply stand again — so the test setup
/// may call it beside `main`. Every highlighter built afterwards resolves
/// the names; the ones already built learn of them through the registry's
/// generation counter.
pub fn register() {
    let registry = LanguageRegistry::singleton();
    registry.register("vue", &vue_config());
    registry.register("terraform", &terraform_config());
}

/// The Vue grammar: HTML's superset, so the tag rules chain under the
/// Vue-specific ones — HTML first, Vue second, the direction the upstream
/// `inherits` directive reads in. The queries' capture names resolve
/// against the theme like any built-in language's.
fn vue_config() -> GrammarConfig {
    GrammarConfig::new(
        "vue",
        tree_sitter_vue_next::LANGUAGE.into(),
        vec![
            SharedString::from("javascript"),
            SharedString::from("typescript"),
            SharedString::from("css"),
        ],
        &format!("{VUE_HTML_TAGS_HIGHLIGHTS}\n{VUE_HIGHLIGHTS}"),
        VUE_INJECTIONS,
        "",
    )
}

/// The Terraform grammar: `tree-sitter-hcl`'s base HCL grammar — the crate
/// compiles the Terraform dialect's parser into none of its bindings —
/// under the name `terraform`, the language `.tofu` files speak. The
/// Terraform-specific rules chain first: a capture earlier in the query
/// wins a range two patterns capture alike, so `string` under a type
/// position keeps its type colour against the HCL base rule that would
/// make every identifier a variable.
fn terraform_config() -> GrammarConfig {
    GrammarConfig::new(
        "terraform",
        tree_sitter_hcl::LANGUAGE.into(),
        vec![],
        &format!("{TERRAFORM_HIGHLIGHTS}\n{HCL_HIGHLIGHTS}"),
        "",
        "",
    )
}

/// The highlighter language a file's path names beyond the component's own
/// detection: `.vue` files are Vue, `.tofu` files Terraform. `None` for
/// every other path — the viewer's detection stands for those.
pub fn extra_language_for_path(path: &str) -> Option<&'static str> {
    // The final component decides, as the viewer's own detection does:
    // dots in a directory are not extensions.
    let name = path.rsplit(['/', '\\']).next().unwrap_or("").to_lowercase();
    match name.rsplit_once('.').map(|(_, extension)| extension) {
        Some("vue") => Some("vue"),
        Some("tofu") => Some("terraform"),
        _ => None,
    }
}

/// Carry the extra language mappings into freshly parsed diff files: a
/// `.vue` or `.tofu` file's override replaces the viewer's plain-text
/// detection, every other file stands as parsed.
pub fn with_extra_languages(files: Vec<DiffFile>) -> Vec<DiffFile> {
    files
        .into_iter()
        .map(|file| match extra_language_for_path(file.path().as_str()) {
            Some(language) => file.with_language(language),
            None => file,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::ops::Range;

    use gpui_kit::{
        HighlightStyle, Hsla, base::input::HighlightStyleResolver,
        component::highlighter::SyntaxHighlighter,
    };
    use ropey::Rope;

    use super::*;

    /// A Vue single-file component carrying every construct the
    /// registrations claim: a template tag, an interpolation, a script
    /// block, a style block.
    const VUE_SAMPLE: &str = concat!(
        "<template>\n",
        "  <div class=\"greeting\">{{ message }}</div>\n",
        "</template>\n",
        "\n",
        "<script setup>\n",
        "const message = \"hello\";\n",
        "</script>\n",
        "\n",
        "<style>\n",
        ".greeting { color: red; }\n",
        "</style>\n",
    );

    /// A `.tofu` file carrying the HCL constructs the queries claim:
    /// a block, an attribute's string, a number, a comment.
    const TOFU_SAMPLE: &str = concat!(
        "# the bucket\n",
        "resource \"aws_s3_bucket\" \"site\" {\n",
        "  bucket = \"my-bucket\"\n",
        "  count  = 42\n",
        "}\n",
    );

    /// The hues [`NamedColors`] gives the captures the assertions lean
    /// on — a capture's name reads back off the range it colours.
    const HUE_TAG: f32 = 0.0;
    const HUE_KEYWORD: f32 = 0.1;
    const HUE_STRING: f32 = 0.2;
    const HUE_NUMBER: f32 = 0.3;
    const HUE_COMMENT: f32 = 0.4;
    const HUE_PROPERTY: f32 = 0.5;
    const HUE_VARIABLE: f32 = 0.6;
    const HUE_TYPE_BUILTIN: f32 = 0.7;

    /// A resolver colouring the captures the samples' assertions lean
    /// on, each with its own hue, so a test can tell which name won a
    /// range — and an uncoloured range means no capture covered it.
    struct NamedColors;

    impl HighlightStyleResolver for NamedColors {
        fn style(&self, name: &str) -> Option<HighlightStyle> {
            let hue = match name {
                "tag" => HUE_TAG,
                "keyword" => HUE_KEYWORD,
                "string" => HUE_STRING,
                "number" => HUE_NUMBER,
                "comment" => HUE_COMMENT,
                "property" => HUE_PROPERTY,
                "variable" => HUE_VARIABLE,
                "type.builtin" => HUE_TYPE_BUILTIN,
                _ => return None,
            };
            Some(HighlightStyle {
                color: Some(Hsla {
                    h: hue,
                    s: 0.5,
                    l: 0.5,
                    a: 1.0,
                }),
                ..Default::default()
            })
        }
    }

    /// Whether every byte of `range` falls under a coloured style. The
    /// highlighter splits runs at capture boundaries even where the
    /// style stands the same, so a token's coverage — not one run's
    /// exact span — is what the assertions mean.
    fn is_colored(styles: &[(Range<usize>, HighlightStyle)], range: &Range<usize>) -> bool {
        (range.start..range.end).all(|byte| {
            styles
                .iter()
                .any(|(styled, style)| style.color.is_some() && styled.contains(&byte))
        })
    }

    /// Whether every byte of `range` is coloured with `hue` — the
    /// capture [`NamedColors`] gives that hue.
    fn is_hued(styles: &[(Range<usize>, HighlightStyle)], range: &Range<usize>, hue: f32) -> bool {
        (range.start..range.end).all(|byte| {
            styles.iter().any(|(styled, style)| {
                style
                    .color
                    .is_some_and(|color| (color.h - hue).abs() < f32::EPSILON)
                    && styled.contains(&byte)
            })
        })
    }

    /// The byte range of `needle`'s first occurrence.
    fn span_of(text: &str, needle: &str) -> Range<usize> {
        let start = text
            .find(needle)
            .unwrap_or_else(|| panic!("{needle:?} is not in the sample"));
        start..start + needle.len()
    }

    /// Highlight `text` under `language` and return the styled runs.
    fn highlight(language: &str, text: &str) -> Vec<(Range<usize>, HighlightStyle)> {
        let mut highlighter = SyntaxHighlighter::new(language);
        highlighter.update(None, &Rope::from_str(text), None);
        highlighter.styles(&(0..text.len()), &NamedColors)
    }

    #[test]
    fn the_vue_grammar_resolves_and_its_queries_compile() {
        register();
        let highlighter = SyntaxHighlighter::new("vue");
        // A query that failed to compile falls the highlighter back to
        // plain text; the language says which one stands.
        assert_eq!(highlighter.language().as_ref(), "vue");
    }

    #[test]
    fn the_terraform_grammar_resolves_and_its_queries_compile() {
        register();
        let highlighter = SyntaxHighlighter::new("terraform");
        assert_eq!(highlighter.language().as_ref(), "terraform");
    }

    #[test]
    fn a_vue_file_colours_its_template_script_and_style() {
        register();
        let styles = highlight("vue", VUE_SAMPLE);

        // The template's tag name: the HTML rules chained under Vue's.
        let tag = span_of(VUE_SAMPLE, "div");
        assert!(
            is_colored(&styles, &tag),
            "the div tag name should be coloured: {styles:?}"
        );
        // The script's keyword and string: coloured only through the
        // injection into JavaScript — the plain Vue query captures
        // nothing inside the block.
        let keyword = span_of(VUE_SAMPLE, "const");
        assert!(
            is_colored(&styles, &keyword),
            "the script's const should be coloured through the injection: {styles:?}"
        );
        let string = span_of(VUE_SAMPLE, "\"hello\"");
        assert!(
            is_colored(&styles, &string),
            "the script's string should be coloured through the injection: {styles:?}"
        );
        // The style block's property name: the injection into CSS.
        let property = span_of(VUE_SAMPLE, "color");
        assert!(
            is_colored(&styles, &property),
            "the style block's property should be coloured through the injection: {styles:?}"
        );
    }

    #[test]
    fn a_tofu_file_colours_its_blocks_strings_and_numbers() {
        register();
        let styles = highlight("terraform", TOFU_SAMPLE);

        // The block's name, the attribute's string, the number, the
        // comment: the HCL base query's captures.
        let block = span_of(TOFU_SAMPLE, "resource");
        assert!(
            is_colored(&styles, &block),
            "the resource block's name should be coloured: {styles:?}"
        );
        let string = span_of(TOFU_SAMPLE, "\"my-bucket\"");
        assert!(
            is_colored(&styles, &string),
            "the attribute's string should be coloured: {styles:?}"
        );
        let number = span_of(TOFU_SAMPLE, "42");
        assert!(
            is_colored(&styles, &number),
            "the number should be coloured: {styles:?}"
        );
        let comment = span_of(TOFU_SAMPLE, "# the bucket");
        assert!(
            is_colored(&styles, &comment),
            "the comment should be coloured: {styles:?}"
        );
    }

    #[test]
    fn a_terraform_type_keyword_keeps_its_type_colour() {
        register();
        let code = "variable \"tags\" {\n  type = string\n}\n";
        let styles = highlight("terraform", code);

        // `string` under a type position: the Terraform refinement's
        // `type.builtin` must win the range against the HCL base rule
        // that would make every identifier a variable — the chain's
        // order decides it, the first pattern taking the range.
        let token = span_of(code, "string");
        assert!(
            is_hued(&styles, &token, HUE_TYPE_BUILTIN),
            "the type keyword should keep its type colour: {styles:?}"
        );
        assert!(
            !is_hued(&styles, &token, HUE_VARIABLE),
            "the type keyword should not fall back to the variable colour: {styles:?}"
        );
    }

    #[test]
    fn the_extension_mapping_covers_vue_and_tofu_alone() {
        assert_eq!(extra_language_for_path("src/App.vue"), Some("vue"));
        assert_eq!(
            extra_language_for_path("windows/Component.VUE"),
            Some("vue")
        );
        assert_eq!(extra_language_for_path("main.tf"), None);
        assert_eq!(
            extra_language_for_path("infra/site.tofu"),
            Some("terraform")
        );
        assert_eq!(
            extra_language_for_path("infra\\site.tofu"),
            Some("terraform")
        );
        assert_eq!(extra_language_for_path("README.md"), None);
        // A dot in a directory is not an extension.
        assert_eq!(extra_language_for_path("v1.2/config"), None);
    }

    #[test]
    fn the_diff_files_carry_the_override_and_the_rest_stands() {
        let patch = concat!(
            "diff --git a/App.vue b/App.vue\n",
            "--- a/App.vue\n",
            "+++ b/App.vue\n",
            "@@ -0,0 +1 @@\n",
            "+<template><div/></template>\n",
            "diff --git a/main.rs b/main.rs\n",
            "--- a/main.rs\n",
            "+++ b/main.rs\n",
            "@@ -0,0 +1 @@\n",
            "+fn main() {}\n",
        );
        let files = DiffFile::parse(patch).expect("the patch parses");
        let files = with_extra_languages(files);
        assert_eq!(files.len(), 2);
        let vue = files
            .iter()
            .find(|file| file.path().as_str() == "App.vue")
            .unwrap();
        assert_eq!(vue.language().as_ref(), "vue");
        let rust = files
            .iter()
            .find(|file| file.path().as_str() == "main.rs")
            .unwrap();
        // No override: the viewer's own detection stands.
        assert_eq!(rust.language().as_ref(), "rust");
    }
}
