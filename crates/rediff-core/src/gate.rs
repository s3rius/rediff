//! The token gate (PLAN.md §7 step 2).

use crate::error::RediffError;

/// Rough token estimate for raw diff text: ~4 characters per token (§7 step
/// 2). Deliberately coarse — the gate exists to catch hopeless diffs before
/// expensive LSP indexing, not to be precise.
pub fn estimate_tokens(diff: &str) -> usize {
    diff.chars().count().div_ceil(4)
}

/// Hard-fail when the raw diff exceeds `[diffs].max_tokens` (§7 step 2).
/// Absence of a limit means unlimited (§6 decision 1).
pub fn check_token_gate(max_tokens: Option<usize>, diff: &str) -> Result<(), RediffError> {
    let got = estimate_tokens(diff);
    match max_tokens {
        Some(limit) if got > limit => Err(RediffError::TooLarge { got, limit }),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimate_is_chars_divided_by_four() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("abcd"), 1);
        // Rounded up: 5 chars can't fit into one whole token.
        assert_eq!(estimate_tokens("abcde"), 2);
        // Characters, not bytes.
        assert_eq!(estimate_tokens("日本語"), 1);
    }

    #[test]
    fn gate_passes_when_unlimited_or_within_limit() {
        check_token_gate(None, &"x".repeat(1000)).expect("unlimited");
        // Exactly at the limit passes (only exceeding fails).
        check_token_gate(Some(250), &"x".repeat(1000)).expect("at the limit");
    }

    #[test]
    fn gate_fails_over_limit() {
        let err = check_token_gate(Some(10), &"x".repeat(100)).expect_err("over the limit");
        match err {
            RediffError::TooLarge { got, limit } => {
                assert_eq!(got, 25);
                assert_eq!(limit, 10);
            }
            other => panic!("expected TooLarge, got {other:?}"),
        }
    }
}