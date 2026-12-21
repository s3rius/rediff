//! Argument parsing: `rediff <to> [<from>] [options]` via clap derive —
//! help, usage errors, and their exit codes (0 for help, 2 for usage) are
//! clap's, not ours.

use std::path::PathBuf;

use clap::Parser;
use clap::builder::NonEmptyStringValueParser;

/// The output directory a run writes to when `--output` is not given —
/// relative to the working directory.
pub const DEFAULT_OUTPUT_DIR: &str = "rediff-out";

/// Split the diff between `<from>` and `<to>` into reviewable chunks and
/// write them as diff files into the output directory.
#[derive(Parser, Debug, PartialEq, Eq)]
#[command(name = "rediff", version)]
pub struct Args {
    /// Directory holding the `config.toml` (defaults to the XDG config
    /// location, e.g. `~/.config/rediff`)
    #[arg(long, value_name = "dir")]
    pub config: Option<PathBuf>,

    /// Directory the diff files are written to
    #[arg(
        long,
        value_name = "dir",
        default_value = DEFAULT_OUTPUT_DIR
    )]
    pub output: PathBuf,

    /// User comment added to the grouping prompt
    #[arg(long, value_name = "text", value_parser = NonEmptyStringValueParser::new())]
    pub comment: Option<String>,

    /// git ref the diff ends at (the post-change state)
    #[arg(value_name = "to", value_parser = NonEmptyStringValueParser::new())]
    pub to: String,

    /// git ref the diff starts from (defaults to the current HEAD)
    #[arg(value_name = "from", value_parser = NonEmptyStringValueParser::new())]
    pub from: Option<String>,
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

    /// A parsed `Args` with every knob at its default but `to`.
    fn bare(to: &str) -> Args {
        Args {
            config: None,
            output: PathBuf::from(DEFAULT_OUTPUT_DIR),
            comment: None,
            to: to.to_owned(),
            from: None,
        }
    }

    #[test]
    fn a_bare_to_diffs_against_the_current_head() {
        let args = parse(&["HEAD"]).expect("valid");
        assert_eq!(args, bare("HEAD"));
        assert_eq!(args.from, None, "from defaults to HEAD in the run");
    }

    #[test]
    fn both_positionals_land_in_order() {
        let args = parse(&["feature", "main"]).expect("valid");
        assert_eq!(args.to, "feature");
        assert_eq!(args.from.as_deref(), Some("main"));
    }

    #[test]
    fn the_flags_parse_in_both_forms() {
        let args = parse(&[
            "--config",
            "/etc/rediff",
            "--output",
            "out",
            "--comment",
            "focus on the storage layer",
            "HEAD",
        ])
        .expect("valid");
        assert_eq!(args.config, Some(PathBuf::from("/etc/rediff")));
        assert_eq!(args.output, PathBuf::from("out"));
        assert_eq!(args.comment.as_deref(), Some("focus on the storage layer"));
        assert_eq!(args.to, "HEAD");

        let args = parse(&[
            "--config=/etc/rediff",
            "--output=out",
            "--comment=keep it brief",
            "feature",
            "main",
        ])
        .expect("valid");
        assert_eq!(args.config, Some(PathBuf::from("/etc/rediff")));
        assert_eq!(args.output, PathBuf::from("out"));
        assert_eq!(args.comment.as_deref(), Some("keep it brief"));
        assert_eq!(args.to, "feature");
        assert_eq!(args.from.as_deref(), Some("main"));
    }

    #[test]
    fn the_output_defaults_to_rediff_out() {
        let args = parse(&["HEAD"]).expect("valid");
        assert_eq!(args.output, PathBuf::from("rediff-out"));
    }

    #[test]
    fn help_exits_zero() {
        let err = parse(&["--help"]).expect_err("help");
        assert_eq!(err.kind(), ErrorKind::DisplayHelp);
        assert_eq!(err.exit_code(), 0);
    }

    #[test]
    fn malformed_invocations_exit_two() {
        let bad: [&[&str]; 7] = [
            &[],                // missing <to>
            &[""],              // empty <to>
            &["a", "b", "c"],   // extra positional
            &["--nope"],        // unknown flag
            &["--config"],      // missing value
            &["--output"],      // missing value
            &["--comment", ""], // empty comment
        ];
        for case in bad {
            let err = parse(case).expect_err("usage error");
            assert_eq!(err.exit_code(), 2, "{case:?}");
        }
    }
}
