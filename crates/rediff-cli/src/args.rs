//! Argument parsing (§4): `rediff <ref> [options]` via clap derive — help,
//! usage errors, and their exit codes (0 for help, 2 for usage) are clap's,
//! not ours.

use std::path::PathBuf;

use clap::Parser;
use clap::builder::NonEmptyStringValueParser;
use tracing_subscriber::filter::LevelFilter;

/// Split the diff between the working tree and `<ref>` into reviewable chunks.
#[derive(Parser, Debug, PartialEq, Eq)]
// A CLI flags struct is a bag of booleans by nature.
#[allow(clippy::struct_excessive_bools)]
#[command(name = "rediff", version)]
pub struct Args {
    /// git ref to diff against (the working tree is the post-change state)
    #[arg(
        value_name = "ref",
        value_parser = NonEmptyStringValueParser::new(),
        required_unless_present = "clean",
        conflicts_with = "clean"
    )]
    pub reference: Option<String>,

    /// Non-interactive: write each chunk into <path> as 0001-<title>.diff,
    /// 0002-<title>.diff, … in stack order
    #[arg(long, value_name = "path")]
    pub output_dir: Option<PathBuf>,

    /// Purge the cache directory and exit (works outside a repo)
    #[arg(long)]
    pub clean: bool,

    /// Ignore the split-result cache: never read it, never write to it
    #[arg(long)]
    pub no_cache: bool,

    /// Log level for rediff's own logs — off, error, warn, info, debug, or
    /// trace (case-insensitive); third-party crates stay at warn. `RUST_LOG`
    /// still overrides everything when this is absent
    #[arg(long, value_name = "level")]
    pub log_level: Option<LevelFilter>,

    /// Skip language servers entirely — the LLM groups hunks on their
    /// file/line structure alone
    #[arg(long)]
    pub no_lsp: bool,

    /// Use git's diff viewer even when difftastic is installed
    #[arg(long)]
    pub git_diff: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::error::ErrorKind;

    fn parse(args: &[&str]) -> Result<Args, clap::Error> {
        let cmdline: Vec<String> = std::iter::once("rediff")
            .chain(args.iter().copied())
            .map(String::from)
            .collect();
        Args::try_parse_from(cmdline)
    }

    /// A parsed `Args` with every knob at its default but `reference`.
    fn bare(reference: &str) -> Args {
        Args {
            reference: Some(reference.to_owned()),
            output_dir: None,
            clean: false,
            no_cache: false,
            log_level: None,
            no_lsp: false,
            git_diff: false,
        }
    }

    #[test]
    fn parses_a_bare_ref() {
        let args = parse(&["HEAD"]).expect("valid");
        assert_eq!(args, bare("HEAD"));
    }

    #[test]
    fn output_dir_in_both_forms() {
        let args = parse(&["HEAD", "--output-dir", "out"]).expect("valid");
        assert_eq!(args.output_dir, Some(PathBuf::from("out")));

        let args = parse(&["--output-dir=out", "HEAD"]).expect("valid");
        assert_eq!(args.reference.as_deref(), Some("HEAD"));
        assert_eq!(args.output_dir, Some(PathBuf::from("out")));
    }

    #[test]
    fn the_knobs_parse() {
        let args = parse(&[
            "HEAD",
            "--no-cache",
            "--no-lsp",
            "--git-diff",
            "--log-level",
            "debug",
        ])
        .expect("valid");
        let expected = Args {
            no_cache: true,
            no_lsp: true,
            git_diff: true,
            log_level: Some(LevelFilter::DEBUG),
            ..bare("HEAD")
        };
        assert_eq!(args, expected);
    }

    #[test]
    fn log_levels_are_the_standard_set() {
        // LevelFilter's own FromStr: the standard names, case-insensitive.
        for (value, level) in [
            ("off", LevelFilter::OFF),
            ("error", LevelFilter::ERROR),
            ("warn", LevelFilter::WARN),
            ("info", LevelFilter::INFO),
            ("debug", LevelFilter::DEBUG),
            ("trace", LevelFilter::TRACE),
            ("DEBUG", LevelFilter::DEBUG),
        ] {
            let args = parse(&["HEAD", "--log-level", value]).expect("valid");
            assert_eq!(args.log_level, Some(level), "--log-level {value}");
        }

        let err = parse(&["HEAD", "--log-level", "loud"]).expect_err("unknown level");
        // A FromStr parser failure classifies as ValueValidation (the
        // ValueEnum kind, InvalidValue, does not apply here).
        assert_eq!(err.kind(), ErrorKind::ValueValidation);
        assert_eq!(err.exit_code(), 2);
    }

    #[test]
    fn clean_works_without_a_ref_and_rejects_one() {
        let args = parse(&["--clean"]).expect("valid");
        assert!(args.clean);

        // --clean purges and exits — a ref alongside it is a usage error.
        let err = parse(&["--clean", "HEAD"]).expect_err("conflict");
        assert_eq!(err.exit_code(), 2);
    }

    #[test]
    fn help_exits_zero() {
        let err = parse(&["--help"]).expect_err("help");
        assert_eq!(err.kind(), ErrorKind::DisplayHelp);
        assert_eq!(err.exit_code(), 0);
    }

    #[test]
    fn malformed_invocations_exit_two() {
        let bad: [&[&str]; 5] = [
            &[""],                     // empty ref
            &[],                       // missing ref
            &["a", "b"],               // extra positional
            &["--nope"],               // unknown flag
            &["HEAD", "--output-dir"], // missing value
        ];
        for case in bad {
            let err = parse(case).expect_err("usage error");
            assert_eq!(err.exit_code(), 2, "{case:?}");
        }
    }
}
