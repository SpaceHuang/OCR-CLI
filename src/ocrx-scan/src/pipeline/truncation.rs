//! Port of PaddleX's `truncate_repetitive_content` and of the helpers it is
//! built from (`find_shortest_repeating_substring`,
//! `find_repeating_suffix`), translated from
//! `paddlex/inference/pipelines/paddleocr_vl/utils.py` at commit `2528f22`
//! of <https://github.com/PaddlePaddle/PaddleX>. The official pipeline
//! applies it to every recognized block before anything else (minimum
//! length 5000 for tables, 50 for everything else).
//!
//! Copyright (c) 2024 PaddlePaddle Authors. All Rights Reserved.
//!
//! Licensed under the Apache License, Version 2.0 (the "License");
//! you may not use this file except in compliance with the License.
//! You may obtain a copy of the License at
//!
//! <http://www.apache.org/licenses/LICENSE-2.0>
//!
//! Unless required by applicable law or agreed to in writing, software
//! distributed under the License is distributed on an "AS IS" BASIS,
//! WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
//! See the License for the specific language governing permissions and
//! limitations under the License.

/// Official defaults of the line- and character-level rules.
const LINE_THRESHOLD: usize = 10;
const CHAR_THRESHOLD: usize = 10;
const SUFFIX_MIN_LEN: usize = 8;
const SUFFIX_MIN_REPEATS: usize = 5;

/// Detects and truncates character-level, phrase-level or line-level
/// repetition in a decoded block. Lengths count characters, as upstream
/// does. Content shorter than `min_count` characters is returned as is.
#[must_use]
pub fn truncate_repetitive_content(content: &str, min_count: usize) -> String {
    let chars: Vec<char> = content.chars().collect();
    if chars.len() < min_count {
        return content.to_owned();
    }
    let stripped: Vec<char> = content.trim().chars().collect();
    if stripped.is_empty() {
        return content.to_owned();
    }
    let single_line = !stripped.contains(&'\n');

    // Priority 1: phrase-level suffix repetition in long single lines.
    if single_line
        && stripped.len() > 100
        && let Some((prefix, unit, count)) =
            find_repeating_suffix(&stripped, SUFFIX_MIN_LEN, SUFFIX_MIN_REPEATS)
        && unit.chars().count() * count * 2 > stripped.len()
    {
        return prefix;
    }
    // Priority 2: full-string character-level repetition (e.g. "ababab").
    if single_line
        && stripped.len() > 10
        && let Some(unit) = find_shortest_repeating_substring(&stripped)
    {
        let count = stripped.len() / unit.chars().count();
        if count >= CHAR_THRESHOLD {
            return unit;
        }
    }
    // Priority 3: line-level repetition (the same line repeated many times).
    let lines: Vec<&str> = content
        .split('\n')
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let total_lines = lines.len();
    if total_lines < LINE_THRESHOLD {
        return content.to_owned();
    }
    // The most common line; ties keep the line that appeared first.
    let mut best = (0_usize, 0_usize); // (count, first index)
    for (index, line) in lines.iter().enumerate() {
        let count = lines.iter().filter(|other| *other == line).count();
        if count > best.0 {
            best = (count, index);
        }
    }
    if best.0 >= LINE_THRESHOLD && best.0 * 5 >= total_lines * 4 {
        return lines[best.1].to_owned();
    }
    content.to_owned()
}

/// The shortest prefix that repeats to form the whole string.
fn find_shortest_repeating_substring(chars: &[char]) -> Option<String> {
    let n = chars.len();
    for i in 1..=n / 2 {
        if n % i == 0 {
            let unit = &chars[..i];
            if chars.chunks_exact(i).all(|chunk| chunk == unit) {
                return Some(unit.iter().collect());
            }
        }
    }
    None
}

/// When the string ends with a phrase repeated at least `min_repeats`
/// times: `(prefix, unit, repeats)`. The longest candidate unit is tried
/// first.
fn find_repeating_suffix(
    chars: &[char],
    min_len: usize,
    min_repeats: usize,
) -> Option<(String, String, usize)> {
    let n = chars.len();
    let mut i = n / min_repeats;
    while i >= min_len {
        let unit = &chars[n - i..];
        let repeated: Vec<char> = unit.iter().copied().cycle().take(i * min_repeats).collect();
        if ends_with(chars, &repeated) {
            let mut count = 0;
            let mut length = n;
            while ends_with(&chars[..length], unit) {
                length -= i;
                count += 1;
            }
            let start_index = n - count * i;
            let prefix: String = chars[..start_index].iter().collect();
            let unit: String = unit.iter().collect();
            return Some((prefix, unit, count));
        }
        i -= 1;
    }
    None
}

fn ends_with(chars: &[char], suffix: &[char]) -> bool {
    chars.len() >= suffix.len() && &chars[chars.len() - suffix.len()..] == suffix
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_content_is_untouched() {
        assert_eq!(
            truncate_repetitive_content("ab ab ab ab ab ab", 50),
            "ab ab ab ab ab ab"
        );
        assert_eq!(truncate_repetitive_content("", 0), "");
        assert_eq!(truncate_repetitive_content("   \n  ", 0), "   \n  ");
    }

    #[test]
    fn phrase_suffix_repetition_truncates_to_the_prefix() {
        // A long single line ending with a phrase repeated five or more
        // times, covering more than half of it: only the prefix survives
        // (checked against an independent run of the upstream algorithm).
        let unit = "lorem ipsum ";
        let content = format!("The real answer is here. {}", unit.repeat(20));
        assert_eq!(
            truncate_repetitive_content(&content, 50),
            "The real answer is here."
        );
        // Below the half-of-the-content share the content survives.
        let content = format!("{}{}", "x".repeat(400), unit.repeat(5));
        assert_eq!(truncate_repetitive_content(&content, 50), content);
    }

    #[test]
    fn full_string_repetition_collapses_to_the_unit() {
        assert_eq!(truncate_repetitive_content(&"ab".repeat(30), 50), "ab");
        assert_eq!(truncate_repetitive_content(&"abc".repeat(20), 50), "abc");
        // Fewer than ten repeats is content.
        let content = "abcdef".repeat(9);
        assert_eq!(truncate_repetitive_content(&content, 50), content);
    }

    #[test]
    fn line_level_repetition_keeps_the_most_common_line() {
        let content = format!("{}{}", "the line\n".repeat(12), "other\n");
        assert_eq!(truncate_repetitive_content(&content, 50), "the line");
        // Exactly five sixths is enough; three quarters is not.
        let content = format!("{}{}", "the line\n".repeat(10), "other\n".repeat(2));
        assert_eq!(truncate_repetitive_content(&content, 50), "the line");
        let content = format!("{}{}", "the line\n".repeat(9), "other\n".repeat(3));
        assert_eq!(truncate_repetitive_content(&content, 50), content);
        // Fewer than ten lines is content, whatever the repetition.
        let content = "the line\n".repeat(9);
        assert_eq!(truncate_repetitive_content(&content, 50), content);
    }

    #[test]
    fn lengths_count_characters_not_bytes() {
        // 52 CJK characters without repetition: untouched at min_count 50.
        let content = "这是一段用来验证截断函数的中文文本，其中没有任何重复单元，因此函数应当原样返回这段内容，而不是把它截短。";
        assert_eq!(content.chars().count(), 52);
        assert_eq!(truncate_repetitive_content(content, 50), content);
        // But a character-level repetition collapses.
        let content = "汉字".repeat(30);
        assert_eq!(truncate_repetitive_content(&content, 50), "汉字");
    }

    #[test]
    fn helpers_mirror_upstream() {
        assert_eq!(
            find_repeating_suffix(&"abcdefabc".chars().collect::<Vec<_>>(), 3, 2),
            None
        );
        // The unit repeats without a separator; the longest candidate wins.
        let s: Vec<char> = format!("head-{}", "unit-".repeat(3)).chars().collect();
        let (prefix, unit, count) = find_repeating_suffix(&s, 4, 3).expect("suffix");
        assert_eq!(
            (prefix.as_str(), unit.as_str(), count),
            ("head-", "unit-", 3)
        );
        assert_eq!(
            find_shortest_repeating_substring(&"abab".chars().collect::<Vec<_>>()).as_deref(),
            Some("ab")
        );
        assert_eq!(
            find_shortest_repeating_substring(&"abc".chars().collect::<Vec<_>>()),
            None
        );
    }
}
