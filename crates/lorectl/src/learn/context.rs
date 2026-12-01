use std::ops::Range;

use lore_transcripts::OwnerBlock;
use serde::{Deserialize, Serialize};

pub(super) const MAX_INPUT: usize = 48_000;
pub(super) const MAX_RECEIPT: usize = 4_000;
// Leave room for two 500-character assistant excerpts and the field names.
const MAX_TEXT: usize = 40_000;

#[derive(Clone, Copy, Deserialize, Serialize)]
pub(super) struct Position {
    pub block: usize,
    pub byte: usize,
}

pub(super) struct Part<'a> {
    pub source: &'a OwnerBlock<'a>,
    pub window: Range<usize>,
    pub fresh: usize,
}

impl Part<'_> {
    pub fn receipt(&self, quote: &str) -> Option<Range<usize>> {
        // At least one byte of the receipt must be new in this part.
        let mut start = self
            .window
            .start
            .max(self.fresh.saturating_sub(quote.len().saturating_sub(1)));
        while !self.source.text.is_char_boundary(start) {
            start += 1;
        }
        self.source.exact_range_in(quote, start..self.window.end)
    }
}

pub(super) fn parts<'a>(
    source: &'a OwnerBlock<'a>,
    mut fresh: usize,
) -> impl Iterator<Item = Part<'a>> {
    std::iter::from_fn(move || {
        if fresh >= source.text.len() {
            return None;
        }
        let mut start = fresh.saturating_sub(MAX_RECEIPT - 1);
        while !source.text.is_char_boundary(start) {
            start += 1;
        }
        let mut cost = 0;
        let mut end = start;
        for ch in source.text[start..].chars() {
            // JSON escapes control characters with at most six ASCII bytes.
            cost += match ch {
                '"' | '\\' => 2,
                c if c.is_ascii_control() => 6,
                c => c.len_utf8(),
            };
            if cost > MAX_TEXT {
                break;
            }
            end += ch.len_utf8();
        }
        let part = Part {
            source,
            window: start..end,
            fresh,
        };
        fresh = end;
        Some(part)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use lore_transcripts::{owner_blocks, Agent};
    use serde_json::json;

    #[test]
    fn receipt_must_be_in_visible_eligible_original_text_and_include_new_bytes() {
        let across = "Keep this rule.";
        let quoted = "Skip this rule.";
        let text = format!(
            "{}{across} “{}{quoted}”",
            "a".repeat(MAX_TEXT - 5),
            "b".repeat(4_800)
        );
        let rows =
            [json!({"type":"user","userType":"external","message":{"role":"user","content":text}})];
        let blocks = owner_blocks(Agent::Claude, &rows);
        let slices: Vec<_> = parts(&blocks[0], 0).collect();
        let cut = MAX_TEXT - 5;
        assert_eq!(slices[0].receipt(across), None);
        assert_eq!(slices[1].receipt(across), Some(cut..cut + across.len()));
        assert!(slices.iter().all(|p| p.receipt(quoted).is_none()));
        assert!(slices[1].receipt("aaaa").is_none());
    }
}
