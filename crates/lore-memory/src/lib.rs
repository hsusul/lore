//! Lore memory: notes a person can read, edit, grep, and diff without Lore.
//!
//! A note is a markdown file with YAML frontmatter, kept in a git repository
//! called the vault ([`vault`]). The vault is the source of truth. The full-text
//! index ([`index`]) lives in `<vault>/.lore/index.db`, is gitignored, and is
//! rebuilt from the vault alone, so it can never hold anything the vault lacks.
//!
//! Recall ([`recall`]) returns the notes for a directory's repository, each with
//! a [`anchor::Freshness`] from checking its anchors against the working tree.
//!
//! This crate has no network capability (`tests/no_network_in_memory.rs`,
//! `scripts/egress-check.sh`). It spawns the `git` binary and nothing else.

pub mod anchor;
pub mod duplicates;
pub mod encoder;
pub mod enforce;
pub mod index;
pub mod learner_undo;
pub mod learner_write;
pub mod note;
pub mod prompt_text;
pub mod recall;
#[cfg(feature = "recall-experiment")]
mod recall_experiment;
mod redact;
mod secrets;
pub use redact::redact;
pub mod repo;
pub mod session_start;
pub mod shown;
pub mod usage;
pub mod vault;
pub mod vectors;
