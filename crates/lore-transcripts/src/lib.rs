//! Source blocks in native transcript records. Byte offsets refer to the
//! decoded text in one block, not the JSON serialization of that record.

mod claude;
mod codex;
pub mod discovery;
mod excerpts;
pub mod git;
pub mod hash;

use serde_json::Value;
use std::ops::Range;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Agent {
    Claude,
    Codex,
}

/// A block attributed to an owner submission by the host adapter. Its text
/// may still contain material the owner quoted, pasted or later retracted.
#[derive(Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct OwnerBlock<'a> {
    /// Zero-based index into the caller's record slice.
    pub line: usize,
    /// Zero-based native content-block index (zero for a scalar string).
    pub block: usize,
    pub text: &'a str,
    /// Host turn ID, when exposed by the validated submission.
    pub turn_id: Option<&'a str>,
    /// Stable ID of this individual input record, when present.
    pub record_id: Option<&'a str>,
}

/// Whether a complete archived text block is eligible prose, without quoted,
/// pasted or recognizable machine-delivered content. The archive reader must
/// check role, session, source and independent agreement with the note.
#[must_use]
pub fn eligible_archive_prose(agent: Agent, text: &str) -> bool {
    let ordinary = match agent {
        Agent::Claude => claude::plain(text),
        Agent::Codex => !codex::machine_delivery(text),
    };
    ordinary && excerpts::exact_range(text, text.trim()).is_some()
}

impl OwnerBlock<'_> {
    /// Find the first literal occurrence in eligible prose. This establishes
    /// a source location; the caller must still judge what the quote supports.
    #[must_use]
    pub fn exact_range(&self, quote: &str) -> Option<Range<usize>> {
        excerpts::exact_range(self.text, quote)
    }

    /// Search only the supplied byte window while interpreting quotes, fences
    /// and pasted material in the original, complete block.
    #[must_use]
    pub fn exact_range_in(&self, quote: &str, window: Range<usize>) -> Option<Range<usize>> {
        excerpts::exact_range_in(self.text, quote, window)
    }
}

#[must_use]
pub fn owner_blocks(agent: Agent, entries: &[Value]) -> Vec<OwnerBlock<'_>> {
    match agent {
        Agent::Claude => claude::owner_blocks(entries),
        Agent::Codex => codex::owner_blocks(entries),
    }
}
