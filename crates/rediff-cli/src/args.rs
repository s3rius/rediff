//! Argument parsing (§4): `rediff <ref> [--output-dir <path>]` via clap
//! derive — help, usage errors, and their exit codes (0 for help, 2 for
//! usage) are clap's, not ours.

use std::path::PathBuf;

use clap::Parser;
use clap::builder::NonEmptyStringValueParser;

/// Split the diff between the working tree and `<ref>` into reviewable chunks.
#[derive(Parser, Debug, PartialEq, Eq)]
#[command(name = "rediff", version)]
pub struct Args {
    /// git ref to diff against (the working tree is the post-change state)
    #[arg(value_name = "ref", value_parser = NonEmptyStringValueParser::new())]
    pub reference: String,

    /// Non-interactive: write each chunk into <path> as 0001-<title>.diff,
    /// 0002-<title>.diff, … in stack order
    #[arg(long, value_name = "path")]
    pub output_dir: Option<PathBuf>,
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

    #[test]
    fn parses_a_bare_ref() {
        let args = parse(&["HEAD"]).expect("valid");
        assert_eq!(
            args,
            Args {
                reference: "HEAD".to_owned(),
                output_dir: None,
            }
        );
    }

    #[test]
    fn output_dir_in_both_forms() {
        let args = parse(&["HEAD", "--output-dir", "out"]).expect("valid");
        assert_eq!(args.output_dir, Some(PathBuf::from("out")));

        let args = parse(&["--output-dir=out", "HEAD"]).expect("valid");
        assert_eq!(args.reference, "HEAD");
        assert_eq!(args.output_dir, Some(PathBuf::from("out")));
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
