//! Lightweight `fzf`-style fuzzy matching and scoring for command, model, and file menus.

/// Result of a successful fuzzy match.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FuzzyMatch {
    /// Higher score means a better match.
    pub score: i32,
    /// Matched character indices within the candidate string (sorted, deduplicated).
    pub indices: Vec<usize>,
}

/// Match a possibly space-separated `fzf` query against `candidate`.
///
/// Every whitespace-delimited token in `query` must fuzzy-match `candidate`.
/// Returns `Some(FuzzyMatch)` with summed score and merged highlight indices.
/// An empty or whitespace-only query matches everything with score `0`.
#[must_use]
pub fn fuzzy_match(query: &str, candidate: &str) -> Option<FuzzyMatch> {
    let tokens: Vec<&str> = query.split_whitespace().collect();
    if tokens.is_empty() {
        return Some(FuzzyMatch {
            score: 0,
            indices: Vec::new(),
        });
    }

    let mut total_score = 0_i32;
    let mut all_indices = Vec::new();

    for token in tokens {
        let m = fuzzy_match_token(token, candidate)?;
        total_score = total_score.saturating_add(m.score);
        all_indices.extend(m.indices);
    }

    all_indices.sort_unstable();
    all_indices.dedup();

    // Slight preference for shorter candidates on equal match quality.
    let len_penalty = i32::try_from(candidate.chars().count()).unwrap_or(1000) / 4;
    total_score = total_score.saturating_sub(len_penalty);

    Some(FuzzyMatch {
        score: total_score,
        indices: all_indices,
    })
}

/// Score a single non-whitespace query token against `candidate` using dynamic programming
/// so contiguous runs and word-boundary matches win over scattered earlier characters.
fn fuzzy_match_token(query: &str, candidate: &str) -> Option<FuzzyMatch> {
    const NEG_INF: i32 = i32::MIN / 4;
    const MATCH_BASE: i32 = 16;
    const CONSECUTIVE_BONUS: i32 = 24;
    const GAP_START_PENALTY: i32 = -5;
    const GAP_EXTEND_PENALTY: i32 = -1;

    let case_sensitive = query.chars().any(char::is_uppercase);
    let q_chars: Vec<char> = if case_sensitive {
        query.chars().collect()
    } else {
        query.chars().flat_map(char::to_lowercase).collect()
    };
    let raw_c_chars: Vec<char> = candidate.chars().collect();
    let c_chars: Vec<char> = if case_sensitive {
        raw_c_chars.clone()
    } else {
        raw_c_chars
            .iter()
            .map(|c| c.to_lowercase().next().unwrap_or(*c))
            .collect()
    };

    let q_len = q_chars.len();
    let c_len = c_chars.len();
    if q_len == 0 {
        return Some(FuzzyMatch {
            score: 0,
            indices: Vec::new(),
        });
    }
    if q_len > c_len {
        return None;
    }

    // Exact match shortcut.
    if q_len == c_len && q_chars == c_chars {
        return Some(FuzzyMatch {
            score: 10_000 + i32::try_from(q_len * 32).unwrap_or(0),
            indices: (0..c_len).collect(),
        });
    }

    // Fast subsequence pre-check to reject non-matches in O(c_len).
    {
        let mut qi = 0;
        for &cc in &c_chars {
            if cc == q_chars[qi] {
                qi += 1;
                if qi == q_len {
                    break;
                }
            }
        }
        if qi < q_len {
            return None;
        }
    }

    // Guard DP memory for unusually long candidate strings.
    if q_len.saturating_mul(c_len) > 32_768 {
        return greedy_match(&q_chars, &c_chars, &raw_c_chars);
    }

    // Precompute per-character boundary bonuses.
    let bonuses: Vec<i32> = (0..c_len)
        .map(|i| position_bonus(&raw_c_chars, i))
        .collect();

    // dp_match[qi][ci]: best score matching q[0..=qi] with q[qi] matched at c[ci]
    // dp_best[qi][ci]:  best score matching q[0..=qi] within c[0..=ci]
    let mut dp_match = vec![vec![NEG_INF; c_len]; q_len];
    let mut dp_best = vec![vec![NEG_INF; c_len]; q_len];
    // Backpointer: previous matched ci for dp_match[qi][ci], and whether it came from consecutive.
    let mut prev_match = vec![vec![usize::MAX; c_len]; q_len];

    // Row 0: matching first query char.
    for ci in 0..c_len {
        if c_chars[ci] == q_chars[0] {
            let leading_penalty = -i32::try_from(ci.min(24)).unwrap_or(24);
            let score = MATCH_BASE + bonuses[ci] * 2 + leading_penalty;
            dp_match[0][ci] = score;
        }
        let prev = if ci > 0 { dp_best[0][ci - 1] } else { NEG_INF };
        dp_best[0][ci] = prev.max(dp_match[0][ci]);
    }

    // Remaining rows.
    for qi in 1..q_len {
        // Track best predecessor index from row qi - 1 with gap decay.
        let mut best_gap_score = NEG_INF;
        let mut best_gap_idx = usize::MAX;

        for ci in qi..c_len {
            // Candidate from previous row at ci - 1 (starting a new gap or extending).
            if dp_match[qi - 1][ci - 1] > NEG_INF {
                let start_gap = dp_match[qi - 1][ci - 1] + GAP_START_PENALTY;
                if start_gap >= best_gap_score {
                    best_gap_score = start_gap;
                    best_gap_idx = ci - 1;
                }
            }

            if c_chars[ci] == q_chars[qi] {
                let mut best = NEG_INF;
                let mut best_prev = usize::MAX;

                // Option 1: consecutive match from (qi - 1, ci - 1)
                if dp_match[qi - 1][ci - 1] > NEG_INF {
                    let s = dp_match[qi - 1][ci - 1] + MATCH_BASE + CONSECUTIVE_BONUS + bonuses[ci];
                    if s > best {
                        best = s;
                        best_prev = ci - 1;
                    }
                }

                // Option 2: non-consecutive match after a gap
                if best_gap_idx != usize::MAX && best_gap_idx < ci - 1 {
                    let s = best_gap_score + MATCH_BASE + bonuses[ci];
                    if s > best {
                        best = s;
                        best_prev = best_gap_idx;
                    }
                }

                dp_match[qi][ci] = best;
                prev_match[qi][ci] = best_prev;
            }

            let prev = dp_best[qi][ci - 1];
            dp_best[qi][ci] = prev.max(dp_match[qi][ci]);

            if best_gap_score > NEG_INF {
                best_gap_score += GAP_EXTEND_PENALTY;
            }
        }
    }

    // Find best ending column in last row.
    let mut best_score = NEG_INF;
    let mut end_ci = usize::MAX;
    for (ci, &score) in dp_match[q_len - 1].iter().enumerate().skip(q_len - 1) {
        if score > best_score {
            best_score = score;
            end_ci = ci;
        }
    }

    if end_ci == usize::MAX {
        return None;
    }

    // Reconstruct matched indices.
    let mut indices = Vec::with_capacity(q_len);
    let mut ci = end_ci;
    for qi in (0..q_len).rev() {
        indices.push(ci);
        ci = prev_match[qi][ci];
    }
    indices.reverse();

    // Extra bonus when match is a contiguous prefix starting at index 0.
    if indices.first() == Some(&0) && indices.windows(2).all(|w| w[1] == w[0] + 1) {
        best_score = best_score.saturating_add(120);
    }

    Some(FuzzyMatch {
        score: best_score,
        indices,
    })
}

fn greedy_match(q_chars: &[char], c_chars: &[char], raw_c_chars: &[char]) -> Option<FuzzyMatch> {
    let mut indices = Vec::with_capacity(q_chars.len());
    let mut score = 0_i32;
    let mut qi = 0;
    let mut prev_ci: Option<usize> = None;

    for (ci, &cc) in c_chars.iter().enumerate() {
        if cc == q_chars[qi] {
            indices.push(ci);
            score += 16 + position_bonus(raw_c_chars, ci);
            if prev_ci.is_some_and(|p| p + 1 == ci) {
                score += 20;
            }
            prev_ci = Some(ci);
            qi += 1;
            if qi == q_chars.len() {
                return Some(FuzzyMatch { score, indices });
            }
        }
    }
    None
}

fn position_bonus(chars: &[char], idx: usize) -> i32 {
    if idx == 0 {
        return 30;
    }
    let prev = chars[idx - 1];
    let curr = chars[idx];
    if matches!(prev, '/' | '\\') {
        return 28;
    }
    if matches!(prev, '-' | '_' | '.' | ' ' | ':' | '[' | '(') {
        return 22;
    }
    if prev.is_lowercase() && curr.is_uppercase() {
        return 20;
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranks_prefix_and_contiguous_matches_higher() {
        let m_provider = fuzzy_match("pro", "provider").unwrap();
        let m_approval = fuzzy_match("pro", "approval").unwrap();
        assert!(m_provider.score > m_approval.score);
        assert_eq!(m_provider.indices, vec![0, 1, 2]);
    }

    #[test]
    fn prefers_filename_boundary_match() {
        let m = fuzzy_match("app", "crates/loomd-tui/src/app.rs").unwrap();
        assert_eq!(m.indices, vec![21, 22, 23]);
    }

    #[test]
    fn supports_multi_token_fzf_queries() {
        let m = fuzzy_match("claude 5", "ai-router/claude-fable-5-1").unwrap();
        assert_ne!(m.indices, Vec::<usize>::new());
        assert!(fuzzy_match("claude 9", "ai-router/claude-fable-5-1").is_none());
    }

    #[test]
    fn smart_case_matching() {
        assert!(fuzzy_match("gpt", "GPT-6.1-Sol").is_some());
        assert!(fuzzy_match("GPT", "gpt-6.1-sol").is_none());
        assert!(fuzzy_match("GPT", "GPT-6.1-Sol").is_some());
    }

    #[test]
    fn empty_query_matches_all() {
        let m = fuzzy_match("", "anything").unwrap();
        assert_eq!(m.score, 0);
        assert_eq!(m.indices, Vec::<usize>::new());
    }
}
