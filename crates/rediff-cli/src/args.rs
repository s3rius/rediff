//! Argument parsing (§4): `rediff <ref> [--output-dir <path>]`.
//!
//! Hand-rolled on purpose — the surface is one positional plus one option;
//! an arg-parsing framework would be more machinery than surface.

use std::path::PathBuf;

/// A parsed invocation.
#[derive(Debug, PartialEq, Eq)]
pub struct Args {
    /// The git ref to diff against.
    pub reference: String,
    /// `--output-dir`: non-interactive chunk output (§4).
    pub output_dir: Option<PathBuf>,
}

/// Why parsing stopped without an `Args`.
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// `-h` / `--help`: print usage on stdout, exit 0.
    Help,
    /// Anything else malformed: print usage on stderr, exit 2.
    Usage,
}

const OUTPUT_DIR: &str = "--output-dir";
const OUTPUT_DIR_EQUALS: &str = "--output-dir=";

pub fn parse(args: impl Iterator<Item = String>) -> Result<Args, Error> {
    let mut reference: Option<String> = None;
    let mut output_dir: Option<PathBuf> = None;
    let mut args = args.into_iter();

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => return Err(Error::Help),
            OUTPUT_DIR => output_dir = Some(take_value(&mut args)?),
            _ if arg.starts_with(OUTPUT_DIR_EQUALS) => {
                let value = &arg[OUTPUT_DIR_EQUALS.len()..];
                if value.is_empty() {
                    return Err(Error::Usage);
                }
                output_dir = Some(PathBuf::from(value));
            }
            _ if arg.starts_with('-') => return Err(Error::Usage),
            _ => {
                // One positional, non-empty; a second one or an empty
                // string is a usage error, not something to guess about.
                if reference.is_some() || arg.is_empty() {
                    return Err(Error::Usage);
                }
                reference = Some(arg);
            }
        }
    }

    let reference = reference.ok_or(Error::Usage)?;
    Ok(Args {
        reference,
        output_dir,
    })
}

/// The value after a space-separated `--output-dir`. A missing value (or a
/// dash-prefixed one, which reads as another flag) is a usage error.
fn take_value(args: &mut impl Iterator<Item = String>) -> Result<PathBuf, Error> {
    match args.next() {
        Some(value) if !value.is_empty() && !value.starts_with('-') => Ok(PathBuf::from(value)),
        _ => Err(Error::Usage),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_args(args: &[&str]) -> Result<Args, Error> {
        parse(args.iter().map(|arg| (*arg).to_owned()))
    }

    #[test]
    fn parses_a_bare_ref() {
        assert_eq!(
            parse_args(&["HEAD"]).expect("valid"),
            Args {
                reference: "HEAD".to_owned(),
                output_dir: None,
            }
        );
    }

    #[test]
    fn help_wins_anywhere() {
        assert_eq!(parse_args(&["-h"]), Err(Error::Help));
        assert_eq!(parse_args(&["--help"]), Err(Error::Help));
        assert_eq!(parse_args(&["HEAD", "--help"]), Err(Error::Help));
    }

    #[test]
    fn output_dir_in_both_forms() {
        let args = parse_args(&["HEAD", "--output-dir", "out"]).expect("valid");
        assert_eq!(args.output_dir, Some(PathBuf::from("out")));

        let args = parse_args(&["--output-dir=out", "HEAD"]).expect("valid");
        assert_eq!(args.reference, "HEAD");
        assert_eq!(args.output_dir, Some(PathBuf::from("out")));
    }

    #[test]
    fn output_dir_missing_or_dashed_value_is_usage() {
        assert_eq!(parse_args(&["HEAD", "--output-dir"]), Err(Error::Usage));
        assert_eq!(
            parse_args(&["HEAD", "--output-dir", "--help"]),
            Err(Error::Usage)
        );
        assert_eq!(
            parse_args(&["HEAD", "--output-dir=", ""]),
            Err(Error::Usage)
        );
    }

    #[test]
    fn unknown_flags_and_shape_violations_are_usage() {
        assert_eq!(parse_args(&[]), Err(Error::Usage));
        assert_eq!(parse_args(&[""]), Err(Error::Usage));
        assert_eq!(parse_args(&["a", "b"]), Err(Error::Usage));
        assert_eq!(parse_args(&["--nope"]), Err(Error::Usage));
        assert_eq!(parse_args(&["HEAD", "-x"]), Err(Error::Usage));
    }
}
