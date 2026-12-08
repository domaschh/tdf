use std::cmp::Ordering;

/// Result of a fuzzy match against a candidate string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FuzzyMatch {
	pub score: i32,
	/// Sorted, deduplicated character indices in the candidate string that matched.
	pub matched_indices: Vec<usize>
}

/// Fuzzy-matches `query` against a short title or TOC entry (fzf-style multi-token
/// subsequence matching plus typo tolerance for longer tokens).
#[must_use]
pub fn fuzzy_match_title(query: &str, candidate: &str) -> Option<FuzzyMatch> {
	let tokens: Vec<Vec<char>> = tokenize(query);
	if tokens.is_empty() {
		return Some(FuzzyMatch {
			score: 0,
			matched_indices: Vec::new()
		});
	}

	let cand_chars: Vec<char> = candidate.chars().collect();
	let cand_lower: Vec<char> = cand_chars
		.iter()
		.map(char::to_ascii_lowercase)
		.collect();

	if cand_chars.is_empty() {
		return None;
	}

	let mut total_score: i32 = 0;
	let mut all_indices: Vec<usize> = Vec::new();
	let mut prev_start: Option<usize> = None;

	for token in &tokens {
		let token_match = match_token_substring(token, &cand_chars, &cand_lower)
			.or_else(|| match_token_subsequence(token, &cand_chars, &cand_lower, None))
			.or_else(|| match_token_typo_word(token, &cand_lower))?;

		total_score += token_match.score;
		if let Some(first) = token_match.matched_indices.first().copied() {
			if let Some(prev) = prev_start
				&& first > prev
			{
				total_score += 10;
			}
			prev_start = Some(first);
		}
		all_indices.extend(token_match.matched_indices);
	}

	// Bonus when the entire multi-word query appears as a contiguous substring.
	if tokens.len() > 1 {
		let full_lower: Vec<char> = query.trim().chars().map(|c| c.to_ascii_lowercase()).collect();
		if find_substring_start(&full_lower, &cand_lower).is_some() {
			total_score += 40;
		}
	}

	// Slight preference for shorter, tighter titles.
	total_score -= (cand_chars.len() as i32) / 8;

	all_indices.sort_unstable();
	all_indices.dedup();

	Some(FuzzyMatch {
		score: total_score,
		matched_indices: all_indices
	})
}

/// High-precision fuzzy match for a line of full-PDF text.
///
/// Unlike TOC matching, this constrains fuzzy matches to tight word/span windows so
/// short queries don't produce noisy matches spread across an entire line.
#[must_use]
pub fn fuzzy_match_line(query: &str, line: &str) -> Option<FuzzyMatch> {
	let tokens: Vec<Vec<char>> = tokenize(query);
	if tokens.is_empty() {
		return None;
	}

	let line_chars: Vec<char> = line.chars().collect();
	let line_lower: Vec<char> = line_chars
		.iter()
		.map(char::to_ascii_lowercase)
		.collect();

	if line_chars.is_empty() {
		return None;
	}

	let mut total_score: i32 = 0;
	let mut all_indices: Vec<usize> = Vec::new();
	let mut prev_pos: Option<usize> = None;

	for token in &tokens {
		let token_match = match_token_line(token, &line_chars, &line_lower)?;
		total_score += token_match.score;

		if let Some(first) = token_match.matched_indices.first().copied() {
			if let Some(prev) = prev_pos {
				let dist = first.abs_diff(prev);
				if first > prev && dist <= 32 {
					total_score += 20 - (dist as i32 / 2);
				} else if dist <= 40 {
					total_score += 8;
				}
			}
			prev_pos = Some(first);
		}

		all_indices.extend(token_match.matched_indices);
	}

	// Strong bonus when the full multi-token phrase matches contiguously.
	if tokens.len() > 1 {
		let full_lower: Vec<char> = query.trim().chars().map(|c| c.to_ascii_lowercase()).collect();
		if find_substring_start(&full_lower, &line_lower).is_some() {
			total_score += 60;
		}
	}

	all_indices.sort_unstable();
	all_indices.dedup();

	Some(FuzzyMatch {
		score: total_score,
		matched_indices: all_indices
	})
}

/// Finds all contiguous character-index ranges `(start, end_exclusive)` on `line` that
/// match `query` (either exact or fuzzy), used for highlighting hits directly on PDF pages.
#[must_use]
pub fn fuzzy_match_spans(query: &str, line: &str) -> Vec<(usize, usize)> {
	let tokens = tokenize(query);
	if tokens.is_empty() {
		return Vec::new();
	}

	let line_chars: Vec<char> = line.chars().collect();
	let line_lower: Vec<char> = line_chars
		.iter()
		.map(char::to_ascii_lowercase)
		.collect();

	if line_chars.is_empty() {
		return Vec::new();
	}

	// First ensure EVERY token matches somewhere on the line so multi-word queries
	// only highlight lines that actually match the whole query.
	let mut spans: Vec<(usize, usize)> = Vec::new();
	for token in &tokens {
		let token_spans = find_all_token_spans_on_line(token, &line_chars, &line_lower);
		if token_spans.is_empty() {
			return Vec::new();
		}
		spans.extend(token_spans);
	}

	merge_overlapping_spans(&mut spans);
	spans
}

fn tokenize(query: &str) -> Vec<Vec<char>> {
	query
		.split_whitespace()
		.filter(|part| !part.is_empty())
		.map(|part| part.chars().map(|c| c.to_ascii_lowercase()).collect())
		.collect()
}

fn match_token_line(
	token: &[char],
	line_chars: &[char],
	line_lower: &[char]
) -> Option<FuzzyMatch> {
	if let Some(exact) = match_token_substring(token, line_chars, line_lower) {
		return Some(exact);
	}

	let mut best = match_token_typo_word(token, line_lower);

	// Allow tight subsequence match inside a word / bounded span for tokens of length >= 3.
	if token.len() >= 3 {
		let max_span = token.len() + (token.len() / 2).max(2);
		if let Some(sub) = match_token_subsequence(token, line_chars, line_lower, Some(max_span)) {
			// Require the tight subsequence to start at a word boundary to avoid noise.
			let starts_at_boundary = sub
				.matched_indices
				.first()
				.is_some_and(|&idx| is_word_boundary(line_chars, idx));
			if starts_at_boundary
				&& best
					.as_ref()
					.is_none_or(|prev| sub.score > prev.score)
			{
				best = Some(sub);
			}
		}
	}

	best
}

fn find_all_token_spans_on_line(
	token: &[char],
	line_chars: &[char],
	line_lower: &[char]
) -> Vec<(usize, usize)> {
	let mut spans = Vec::new();

	// 1. All exact case-insensitive substring occurrences.
	if token.len() <= line_lower.len() {
		let mut idx = 0;
		while idx + token.len() <= line_lower.len() {
			if line_lower[idx..idx + token.len()] == *token {
				spans.push((idx, idx + token.len()));
				idx += token.len();
			} else {
				idx += 1;
			}
		}
	}

	if !spans.is_empty() {
		return spans;
	}

	// 2. Typo-tolerant matches against words on the line.
	if let Some(max_dist) = max_edit_distance(token.len()) {
		for (word_start, word_end) in word_ranges(line_lower) {
			let word = &line_lower[word_start..word_end];
			if word_matches_typo(token, word, max_dist).is_some() {
				let highlight_end = word_end.min(word_start + token.len() + max_dist);
				spans.push((word_start, highlight_end.max(word_start + 1)));
			}
		}
	}

	if !spans.is_empty() {
		return spans;
	}

	// 3. Tight word-boundary subsequence fallback (for abbreviated tokens >= 3 chars).
	if token.len() >= 3 {
		let max_span = token.len() + (token.len() / 2).max(2);
		if let Some(sub) = match_token_subsequence(token, line_chars, line_lower, Some(max_span))
			&& let (Some(&first), Some(&last)) =
				(sub.matched_indices.first(), sub.matched_indices.last())
			&& is_word_boundary(line_chars, first)
		{
			spans.push((first, last + 1));
		}
	}

	spans
}

fn merge_overlapping_spans(spans: &mut Vec<(usize, usize)>) {
	if spans.len() <= 1 {
		return;
	}
	spans.sort_unstable();
	let mut write = 0;
	for read in 1..spans.len() {
		if spans[read].0 <= spans[write].1 {
			spans[write].1 = spans[write].1.max(spans[read].1);
		} else {
			write += 1;
			spans[write] = spans[read];
		}
	}
	spans.truncate(write + 1);
}

fn find_substring_start(needle: &[char], haystack: &[char]) -> Option<usize> {
	if needle.is_empty() || needle.len() > haystack.len() {
		return None;
	}
	haystack.windows(needle.len()).position(|w| w == needle)
}

fn match_token_substring(
	token: &[char],
	cand_chars: &[char],
	cand_lower: &[char]
) -> Option<FuzzyMatch> {
	if token.is_empty() || token.len() > cand_lower.len() {
		return None;
	}

	let mut best: Option<(i32, usize)> = None;
	for start in 0..=(cand_lower.len() - token.len()) {
		if cand_lower[start..start + token.len()] != *token {
			continue;
		}
		let mut score = 100 + (token.len() as i32) * 12;
		if start == 0 {
			score += 35;
		} else if is_word_boundary(cand_chars, start) {
			score += 25;
		}
		let end = start + token.len();
		if end == cand_chars.len() || is_word_end(cand_chars, end) {
			score += 15;
		}
		// Prefer earlier occurrences on ties.
		score -= (start as i32) / 4;

		if best.is_none_or(|(best_score, _)| score > best_score) {
			best = Some((score, start));
		}
	}

	best.map(|(score, start)| FuzzyMatch {
		score,
		matched_indices: (start..start + token.len()).collect()
	})
}

fn match_token_subsequence(
	token: &[char],
	cand_chars: &[char],
	cand_lower: &[char],
	max_span: Option<usize>
) -> Option<FuzzyMatch> {
	let q_len = token.len();
	let c_len = cand_lower.len();
	if q_len == 0 || q_len > c_len {
		return None;
	}

	// Quick forward feasibility check before running scoring search.
	let mut qi = 0;
	for &ch in cand_lower {
		if ch == token[qi] {
			qi += 1;
			if qi == q_len {
				break;
			}
		}
	}
	if qi < q_len {
		return None;
	}

	// Try starting from every occurrence of token[0] and greedily choose the highest-scoring
	// alignment (choosing the next match position that maximizes boundary/consecutive bonus).
	let mut best: Option<FuzzyMatch> = None;

	for start in 0..c_len {
		if cand_lower[start] != token[0] {
			continue;
		}

		let mut indices = Vec::with_capacity(q_len);
		indices.push(start);
		let mut score = 10;
		if start == 0 {
			score += 25;
		} else if is_word_boundary(cand_chars, start) {
			score += 20;
		}

		let mut pos = start + 1;
		let mut streak = 0i32;
		let mut ok = true;

		for &target in &token[1..] {
			let limit = max_span.map_or(c_len, |span| (start + span).min(c_len));
			if pos >= limit {
				ok = false;
				break;
			}

			// Prefer immediate consecutive match; otherwise pick the earliest word-boundary match
			// within a reasonable lookahead, or the earliest match overall.
			let chosen = if cand_lower[pos] == target {
				Some(pos)
			} else {
				let mut earliest = None;
				let mut earliest_boundary = None;
				for (idx, &ch) in cand_lower.iter().enumerate().take(limit).skip(pos) {
					if ch == target {
						if earliest.is_none() {
							earliest = Some(idx);
						}
						if is_word_boundary(cand_chars, idx) {
							earliest_boundary = Some(idx);
							break;
						}
					}
				}
				// Prefer a word-boundary match only if it's not too far past the earliest match.
				match (earliest, earliest_boundary) {
					(Some(e), Some(b)) if b - e <= 6 => Some(b),
					(e, _) => e
				}
			};

			let Some(next_idx) = chosen else {
				ok = false;
				break;
			};

			let gap = next_idx - pos;
			if gap == 0 {
				streak += 1;
				score += 15 + (streak * 2).min(10);
			} else {
				streak = 0;
				score -= (gap as i32).min(12);
				if is_word_boundary(cand_chars, next_idx) {
					score += 20;
				}
			}

			indices.push(next_idx);
			pos = next_idx + 1;
		}

		if !ok {
			continue;
		}

		if let Some(span_limit) = max_span
			&& let (Some(&first), Some(&last)) = (indices.first(), indices.last())
			&& (last - first + 1) > span_limit
		{
			continue;
		}

		score -= (start as i32) / 4;

		let is_better = best.as_ref().is_none_or(|prev| {
			match score.cmp(&prev.score) {
				Ordering::Greater => true,
				Ordering::Equal => indices < prev.matched_indices,
				Ordering::Less => false
			}
		});
		if is_better {
			best = Some(FuzzyMatch {
				score,
				matched_indices: indices
			});
		}
	}

	best
}

const fn max_edit_distance(token_len: usize) -> Option<usize> {
	if token_len >= 7 {
		Some(2)
	} else if token_len >= 4 {
		Some(1)
	} else {
		None
	}
}

fn match_token_typo_word(token: &[char], cand_lower: &[char]) -> Option<FuzzyMatch> {
	let max_dist = max_edit_distance(token.len())?;

	let mut best: Option<(i32, usize, usize)> = None;
	for (word_start, word_end) in word_ranges(cand_lower) {
		let word = &cand_lower[word_start..word_end];
		if let Some((dist, matched_len)) = word_matches_typo(token, word, max_dist) {
			let mut score = 85 - (dist as i32) * 28 + (token.len() as i32) * 6;
			if word.len() == matched_len {
				score += 10;
			}
			score -= (word_start as i32) / 6;

			if best.is_none_or(|(best_score, _, _)| score > best_score) {
				best = Some((score, word_start, word_start + matched_len));
			}
		}
	}

	best.map(|(score, start, end)| FuzzyMatch {
		score,
		matched_indices: (start..end).collect()
	})
}

/// Checks if `token` matches `word` (or a prefix of `word`) within `max_dist` Damerau-Levenshtein edits.
/// Returns `Some((distance, matched_word_len))`.
fn word_matches_typo(token: &[char], word: &[char], max_dist: usize) -> Option<(usize, usize)> {
	if word.len() + max_dist < token.len() {
		return None;
	}

	// Check against the whole word first if length is within max_dist.
	let mut best: Option<(usize, usize)> = None;
	if word.len().abs_diff(token.len()) <= max_dist {
		let d = damerau_levenshtein_bounded(token, word, max_dist);
		if d <= max_dist {
			best = Some((d, word.len()));
		}
	}

	// Also allow matching a prefix of a longer word (e.g., "topolgy" -> "topological").
	if word.len() > token.len() {
		let max_prefix = (token.len() + max_dist).min(word.len());
		let min_prefix = token.len().saturating_sub(max_dist).max(1);
		for prefix_len in min_prefix..=max_prefix {
			let d = damerau_levenshtein_bounded(token, &word[..prefix_len], max_dist);
			if d <= max_dist && best.is_none_or(|(bd, _)| d < bd) {
				best = Some((d, prefix_len));
			}
		}
	}

	best
}

fn damerau_levenshtein_bounded(a: &[char], b: &[char], max_dist: usize) -> usize {
	let n = a.len();
	let m = b.len();
	if n.abs_diff(m) > max_dist {
		return max_dist + 1;
	}
	if n == 0 {
		return m;
	}
	if m == 0 {
		return n;
	}

	// Small stack-friendly matrix (tokens are short words).
	let cols = m + 1;
	let mut dp = vec![0usize; (n + 1) * cols];
	for i in 0..=n {
		dp[i * cols] = i;
	}
	for (j, cell) in dp.iter_mut().enumerate().take(m + 1) {
		*cell = j;
	}

	for i in 1..=n {
		let mut row_min = max_dist + 1;
		for j in 1..=m {
			let cost = usize::from(a[i - 1] != b[j - 1]);
			let mut val = (dp[(i - 1) * cols + j] + 1)
				.min(dp[i * cols + (j - 1)] + 1)
				.min(dp[(i - 1) * cols + (j - 1)] + cost);

			if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
				val = val.min(dp[(i - 2) * cols + (j - 2)] + 1);
			}

			dp[i * cols + j] = val;
			if val < row_min {
				row_min = val;
			}
		}
		if row_min > max_dist {
			return max_dist + 1;
		}
	}

	dp[n * cols + m]
}

fn word_ranges(chars: &[char]) -> impl Iterator<Item = (usize, usize)> + '_ {
	let mut idx = 0;
	let len = chars.len();
	core::iter::from_fn(move || {
		while idx < len && !chars[idx].is_alphanumeric() {
			idx += 1;
		}
		if idx >= len {
			return None;
		}
		let start = idx;
		while idx < len && chars[idx].is_alphanumeric() {
			idx += 1;
		}
		Some((start, idx))
	})
}

fn is_word_boundary(chars: &[char], idx: usize) -> bool {
	if idx == 0 {
		return true;
	}
	let prev = chars[idx - 1];
	let curr = chars[idx];
	!prev.is_alphanumeric() || (prev.is_lowercase() && curr.is_uppercase())
}

fn is_word_end(chars: &[char], end_idx: usize) -> bool {
	end_idx >= chars.len() || !chars[end_idx].is_alphanumeric()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn title_fuzzy_matches_subsequence_and_multi_token() {
		let m = fuzzy_match_title("ch3 topo", "Chapter 3: Algebraic Topology")
			.expect("should match multi-token title");
		assert!(!m.matched_indices.is_empty(), "should report matched indices");

		let exact = fuzzy_match_title("Topology", "Chapter 3: Algebraic Topology")
			.expect("exact word should match");
		let abbr = fuzzy_match_title("tplgy", "Chapter 3: Algebraic Topology")
			.expect("abbreviated subsequence should match");
		assert!(
			exact.score > abbr.score,
			"exact match ({}) should outrank abbreviated subsequence ({})",
			exact.score,
			abbr.score
		);
	}

	#[test]
	fn title_and_line_tolerate_typos() {
		let title_hit = fuzzy_match_title("topolgy", "2.1 Algebraic Topology")
			.expect("typo query should match TOC title");
		assert!(!title_hit.matched_indices.is_empty(), "should highlight matched word");

		let line_hit = fuzzy_match_line("topolgy", "An introduction to algebraic topology.")
			.expect("typo query should match PDF line");
		assert!(!line_hit.matched_indices.is_empty(), "should highlight typo match");

		let spans = fuzzy_match_spans("topolgy", "Topology and topological spaces");
		assert_eq!(spans.len(), 2, "should find both typo-matching words on line");
	}

	#[test]
	fn line_fuzzy_avoids_distant_subsequence_noise() {
		// Short query "cat" must NOT match scattered c...a...t across unrelated words.
		assert!(
			fuzzy_match_line("cat", "consider a very long test sentence").is_none(),
			"distant scattered characters should not falsely match in full-PDF search"
		);
		assert!(
			fuzzy_match_line("cat", "The category theory fundamentals").is_some(),
			"exact substring in word should match"
		);
	}

	#[test]
	fn multi_word_line_search_requires_all_tokens() {
		assert!(
			fuzzy_match_line("alg topo", "Algebraic Topology basics").is_some(),
			"both tokens present should match"
		);
		assert!(
			fuzzy_match_line("alg topo", "Linear Algebra basics").is_none(),
			"missing second token should not match"
		);
	}
}
