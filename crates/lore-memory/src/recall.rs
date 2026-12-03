//! Recall: the notes that apply where someone is working, each labeled with
//! how well its anchors still match the code.
//!
//! The scope comes from the directory: global notes always, plus the notes of
//! the repository that contains it. Ranking is the index's BM25, then notes
//! whose anchors changed sink below the rest and notes whose files are gone
//! sink to the bottom. A query with no words recalls every note in scope:
//! the repository's own notes before global ones, then notes with more
//! sources, then newer, then by path, before that sort. The limit applies after that sort, to a
//! bounded set of candidates, so a stale note never takes a fresher note's
//! slot among those candidates. Recall goes through [`Vault::index`], so
//! notes a person edited, renamed, or deleted by hand are picked up first; it
//! never writes a note file or the working tree. A file that no longer parses
//! cannot be searched, so recall names it in `skipped` instead of dropping it
//! unseen.
//!
//! [`anchored_to`] narrows recall to the notes anchored to one file, so an
//! agent about to change that file can be shown them.
//!
//! [`related`] recalls by what a person wrote rather than by a search query:
//! a note need not hold every word, only two of the text's content words.
//! A text without content words recalls nothing.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::Path;

use crate::anchor::{Freshness, Located, WorkTree};
use crate::index::{has_words, related_words, Index, IndexError};
use crate::note::{Note, NoteError, RelPath, RepoKey, Scope};
use crate::repo::RepoContext;
use crate::vault::{Vault, VaultError};
use crate::vectors::{Embedding, NoteVector};

/// One recalled note.
#[derive(Debug, Clone, PartialEq)]
pub struct Recalled {
    /// The note file, relative to the vault.
    pub path: String,
    /// The file name without `.md`.
    pub slug: String,
    pub note: Note,
    /// A one-line extract of the body around the match, or its start when
    /// the query has no words.
    pub excerpt: String,
    /// FTS5 BM25. Lower is a better match. 0 when the query has no words.
    pub score: f64,
    /// The worst of the anchors, `Unanchored` when the note has none, or
    /// `Unchecked` when it has some but there is no working tree.
    pub freshness: Freshness,
    /// Each anchor checked against the working tree, in the note's order.
    /// Empty when there is no working tree to check against.
    pub anchors: Vec<Located>,
}

/// What recall found, and the repository it scoped to.
#[derive(Debug, Clone, PartialEq)]
pub struct Recall {
    pub context: RepoContext,
    pub notes: Vec<Recalled>,
    /// Markdown files in the vault that are not valid notes, with the reason,
    /// as `Vault::reindex` reports them. Recall cannot search them, so the
    /// answer may be missing what they hold.
    pub skipped: Vec<(String, NoteError)>,
}

/// How many index hits recall checks per note it returns. Each candidate costs
/// a file read and an anchor check, so the set is bounded rather than the
/// whole scope.
const CANDIDATES_PER_NOTE: usize = 5;
/// The most candidates recall checks, unless `limit` alone asks for more.
const MAX_CANDIDATES: usize = 200;

/// Notes matching `query` that apply in `cwd`, best first, at most `limit`.
/// When `query` has no words, every active note that applies in `cwd`.
pub fn recall(vault: &Vault, query: &str, cwd: &Path, limit: usize) -> Result<Recall, VaultError> {
    let search = if has_words(query) {
        Search::Every(query)
    } else {
        Search::Unranked
    };
    recall_by(
        vault,
        search,
        RepoContext::discover(cwd),
        limit,
        Vault::index,
    )
}

/// Notes sharing at least two content words with `text`, or its only one,
/// that apply in `cwd`, best first, at most `limit`, ranked and labeled as in
/// [`recall`]. When `text` has no content words, no notes: unlike
/// [`recall`], it never falls back to every note in scope.
pub fn related(vault: &Vault, text: &str, cwd: &Path, limit: usize) -> Result<Recall, VaultError> {
    recall_by(
        vault,
        Search::Related(text),
        RepoContext::discover(cwd),
        limit,
        Vault::index,
    )
}

/// Prompt-hook recall that returns immediately on index or vault lock contention.
pub fn try_related(
    vault: &Vault,
    text: &str,
    cwd: &Path,
    limit: usize,
) -> Result<Recall, VaultError> {
    recall_by(
        vault,
        Search::Related(text),
        RepoContext::discover(cwd),
        limit,
        Vault::try_index,
    )
}

/// How recall finds its candidates in the index.
enum Search<'a> {
    /// Notes holding every word of the query.
    Every(&'a str),
    /// Notes holding two of the text's content words.
    Related(&'a str),
    /// Every note in scope.
    Unranked,
}

fn recall_by(
    vault: &Vault,
    search: Search<'_>,
    context: RepoContext,
    limit: usize,
    open_index: fn(&Vault) -> Result<Index, VaultError>,
) -> Result<Recall, VaultError> {
    if matches!(search, Search::Related(text) if related_words(text).is_empty()) {
        return Ok(Recall {
            context,
            notes: Vec::new(),
            skipped: Vec::new(),
        });
    }
    let repo_scope = context.key().map(|key| format!("repo:{}", key.as_str()));
    let index = open_index(vault)?;
    let candidates = limit
        .saturating_mul(CANDIDATES_PER_NOTE)
        .min(MAX_CANDIDATES)
        .max(limit);
    let ranked = !matches!(search, Search::Unranked);
    // With no words there is nothing to rank by in the index, so every note in
    // scope is read and ordered here; a path order would hand the slots to
    // whichever notes sort first by name.
    let hits = match search {
        Search::Every(query) => index.search_active(query, repo_scope.as_deref(), candidates)?,
        Search::Related(text) => {
            let lexical = index.search_active_related(text, repo_scope.as_deref(), candidates)?;
            #[cfg(feature = "recall-experiment")]
            let lexical = crate::recall_experiment::rank(
                &index,
                &vault.lore_dir(),
                text,
                repo_scope.as_deref(),
                candidates,
                &lexical,
            )
            .unwrap_or(lexical);
            lexical
        }
        Search::Unranked => index.list_active(repo_scope.as_deref(), usize::MAX)?,
    };
    let mut skipped = Vec::new();
    for rel in index.unparsed()? {
        if let Some(Err(error)) = parse_file(vault, &rel)? {
            skipped.push((rel, error));
        }
    }
    let mut parsed = Vec::new();
    for hit in hits {
        // The file changed after the index read it: gone, or no longer a note.
        match parse_file(vault, &hit.path)? {
            Some(Ok(note))
                if note.status == crate::note::Status::Active
                    && !note.contested_in(context.key()) =>
            {
                parsed.push((hit, note))
            }
            Some(Ok(_)) => (),
            Some(Err(error)) => skipped.push((hit.path, error)),
            None => {}
        }
    }
    if !ranked {
        parsed.sort_by(|(a, x), (b, y)| {
            matches!(y.scope, Scope::Repo(_))
                .cmp(&matches!(x.scope, Scope::Repo(_)))
                .then(y.sources.len().cmp(&x.sources.len()))
                .then(y.created.cmp(&x.created))
                .then(a.path.cmp(&b.path))
        });
        parsed.truncate(candidates);
    }
    let tree = context.root().map(WorkTree::new);
    let mut notes = Vec::new();
    for (hit, note) in parsed {
        let (anchors, freshness) = check_note(&note, &context, tree.as_ref());
        notes.push(Recalled {
            freshness,
            anchors,
            path: hit.path,
            slug: hit.slug,
            note,
            excerpt: hit.excerpt,
            score: hit.score,
        });
    }
    // Stable, so BM25 order (or path order) holds within a tier.
    notes.sort_by_key(|recalled| tier(recalled.freshness));
    notes.truncate(limit);
    Ok(Recall {
        context,
        notes,
        skipped,
    })
}

/// The active notes that apply in `cwd` with an anchor on `path`, a path
/// relative to the root of the repository that holds `cwd`, best first, at
/// most `limit`. An anchor whose file is gone from the working tree is on the
/// file it was renamed to, if any, not on its old path. Changed notes sink below the rest, as
/// in [`recall`]. Outside a repository, nothing is anchored.
pub fn anchored_to(
    vault: &Vault,
    cwd: &Path,
    path: &RelPath,
    limit: usize,
) -> Result<Vec<Recalled>, VaultError> {
    let context = RepoContext::discover(cwd);
    let Some(root) = context.root() else {
        return Ok(Vec::new());
    };
    let tree = WorkTree::new(root);
    let repo_scope = context.key().map(|key| format!("repo:{}", key.as_str()));
    let hits = vault
        .index()?
        .list_active(repo_scope.as_deref(), usize::MAX)?;
    let mut notes = Vec::new();
    for hit in hits {
        let Some(Ok(note)) = parse_file(vault, &hit.path)? else {
            continue;
        };
        if note.status != crate::note::Status::Active || note.contested_in(context.key()) {
            continue;
        }
        // Where each anchor's file is now: its own path while that file
        // exists, else the file it was renamed to.
        let on_path = note.anchors.iter().any(|anchor| {
            if root.join(anchor.path.as_str()).exists() {
                anchor.path == *path
            } else {
                tree.locate(anchor).path == *path
            }
        });
        if !on_path {
            continue;
        }
        let (anchors, freshness) = check_note(&note, &context, Some(&tree));
        notes.push(Recalled {
            freshness,
            anchors,
            path: hit.path,
            slug: hit.slug,
            note,
            excerpt: hit.excerpt,
            score: hit.score,
        });
    }
    notes.sort_by_key(|recalled| tier(recalled.freshness));
    notes.truncate(limit);
    Ok(notes)
}

/// Each of `note`'s anchors checked against `tree`, the working tree of
/// `context`, and the worst of them. The tree is used only when the note
/// applies in `context`, so a note from another repository is `Unchecked`.
/// Recall and the MCP `read_note` tool both label notes with this.
pub fn check_note(
    note: &Note,
    context: &RepoContext,
    tree: Option<&WorkTree>,
) -> (Vec<Located>, Freshness) {
    let applies = match &note.scope {
        Scope::Global => true,
        Scope::Repo(key) => context.key() == Some(key),
    };
    match tree.filter(|_| applies) {
        Some(tree) => {
            let anchors: Vec<Located> = note.anchors.iter().map(|a| tree.locate(a)).collect();
            let freshness = Freshness::of_note(&anchors);
            (anchors, freshness)
        }
        None if note.anchors.is_empty() => (Vec::new(), Freshness::Unanchored),
        None => (Vec::new(), Freshness::Unchecked),
    }
}

/// Read and parse one vault file the way `Vault::reindex` does: a file that
/// is not UTF-8 is not a note. `None` when the file is gone.
fn parse_file(vault: &Vault, rel: &str) -> Result<Option<Result<Note, NoteError>>, VaultError> {
    match fs::read_to_string(vault.root().join(rel)) {
        Ok(text) => Ok(Some(Note::parse(&text))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::InvalidData => Ok(Some(Err(
            NoteError::NotANote("the file is not valid UTF-8"),
        ))),
        Err(error) => Err(VaultError::Io(format!("read {rel}"), error)),
    }
}

/// Where recall puts a note by freshness: usable notes first, then changed,
/// then gone.
pub(crate) fn tier(freshness: Freshness) -> u8 {
    match freshness {
        Freshness::Fresh
        | Freshness::Moved { .. }
        | Freshness::Unanchored
        | Freshness::Unchecked => 0,
        Freshness::Changed => 1,
        Freshness::Gone => 2,
    }
}

/// A candidate from the specified repository or global scope. Ranks are fused
/// after excluding notes the caller has already shown. A missing channel score
/// means that channel did not contribute to this candidate's rank.
#[derive(Debug, PartialEq)]
pub struct HybridCandidate {
    pub path: String,
    pub id: String,
    /// SQLite BM25, lower is better.
    pub bm25: Option<f64>,
    /// Cosine similarity, higher is better.
    pub cosine: Option<f32>,
    pub rrf: f64,
}

/// Return up to `limit` candidates, using that same window for each ranking.
/// The caller decides which scores warrant displaying a note. If the bundled
/// encoder or its local cache is unavailable, retain the scoped lexical order.
pub fn hybrid_candidates(
    index: &Index,
    text: &str,
    repo: Option<&RepoKey>,
    limit: usize,
    excluded: impl Fn(&str) -> bool,
) -> Result<Vec<HybridCandidate>, IndexError> {
    potion_candidates(index, text, repo, limit, excluded, DenseEvidence::All)
}

enum DenseEvidence<'a> {
    All,
    Prompt(Option<&'a mut PromptMatches>),
}

impl DenseEvidence<'_> {
    fn prompt(&self) -> bool {
        matches!(self, Self::Prompt(_))
    }

    fn matches(&mut self) -> Option<&mut PromptMatches> {
        match self {
            Self::Prompt(matches) => matches.as_deref_mut(),
            Self::All => None,
        }
    }
}

// Keep receipts bounded even when a large vault expands the lexical search
// past many notes that were already shown.
const MAX_RECEIPT_MATCHES: usize = 256;

#[derive(Default)]
struct PromptMatches {
    ids: HashSet<String>,
    incomplete: bool,
}

fn potion_candidates(
    index: &Index,
    text: &str,
    repo: Option<&RepoKey>,
    limit: usize,
    excluded: impl Fn(&str) -> bool,
    evidence: DenseEvidence<'_>,
) -> Result<Vec<HybridCandidate>, IndexError> {
    candidates_with(index, text, repo, limit, excluded, evidence, || {
        crate::encoder::Potion::bundled().map(|model| {
            (crate::encoder::MODEL_REVISION, move |text: &str| {
                model.encode(text)
            })
        })
    })
}

/// A single prompt recall separates the ranked notes available for delivery
/// from matches observed before the session's exclusions and output cap.
#[derive(Default)]
pub struct PromptRecall {
    /// Fingerprint of the index used to select candidates before detached refresh.
    pub fingerprint: Option<String>,
    pub notes: Vec<(Note, Freshness)>,
    pub matched: HashSet<String>,
    pub incomplete: bool,
}

/// Prompt-time notes in freshness and fused rank order. A dense-only match
/// needs a clear lead and enough evidence to interrupt an agent.
pub fn for_prompt(
    vault: &Vault,
    text: &str,
    context: &RepoContext,
    limit: usize,
    excluded: impl Fn(&str) -> bool,
) -> Result<PromptRecall, VaultError> {
    if related_words(text).is_empty() {
        return Ok(PromptRecall::default());
    }
    let index = vault.cached_index()?;
    let fingerprint = index.fingerprint()?;
    #[cfg(feature = "recall-experiment")]
    if std::env::var_os("LORE_RECALL_EXPERIMENT").is_some() {
        let found = recall_by(
            vault,
            Search::Related(text),
            context.clone(),
            limit,
            Vault::cached_index,
        )?;
        let mut incomplete = !found.skipped.is_empty() || found.notes.len() >= limit;
        let mut notes = Vec::new();
        let mut matched = HashSet::new();
        for hit in found.notes {
            if !vault.indexed_file_is_current(&index, &hit.path)? {
                incomplete = true;
                continue;
            }
            matched.insert(hit.note.id.as_str().to_owned());
            if !excluded(hit.note.id.as_str()) {
                notes.push((hit.note, hit.freshness));
            }
        }
        return Ok(PromptRecall {
            matched,
            notes,
            incomplete: incomplete || fingerprint.is_none(),
            fingerprint,
        });
    }
    let mut matched = PromptMatches::default();
    let hits = potion_candidates(
        &index,
        text,
        context.key(),
        limit,
        excluded,
        DenseEvidence::Prompt(Some(&mut matched)),
    )?;
    let tree = context.root().map(WorkTree::new);
    let mut notes = Vec::new();
    for hit in hits {
        if !vault.indexed_file_is_current(&index, &hit.path)? {
            matched.incomplete = true;
            matched.ids.remove(&hit.id);
            continue;
        }
        let Some(Ok(note)) = parse_file(vault, &hit.path)? else {
            matched.incomplete = true;
            continue;
        };
        if note.id.as_str() != hit.id
            || note.status != crate::note::Status::Active
            || matches!(&note.scope, Scope::Repo(key) if Some(key) != context.key())
            || note.contested_in(context.key())
        {
            matched.incomplete = true;
            continue;
        }
        let (_, freshness) = check_note(&note, context, tree.as_ref());
        notes.push((note, freshness));
    }
    notes.sort_by_key(|(_, freshness)| tier(*freshness));
    Ok(PromptRecall {
        notes,
        matched: matched.ids,
        incomplete: matched.incomplete || fingerprint.is_none(),
        fingerprint,
    })
}

fn candidates_with<F: Fn(&str) -> Embedding>(
    index: &Index,
    text: &str,
    repo: Option<&RepoKey>,
    limit: usize,
    excluded: impl Fn(&str) -> bool,
    mut evidence: DenseEvidence<'_>,
    encoder: impl FnOnce() -> Option<(&'static str, F)>,
) -> Result<Vec<HybridCandidate>, IndexError> {
    if limit == 0 || text.trim().is_empty() {
        return Ok(Vec::new());
    }
    let scope = repo.map(|key| format!("repo:{}", key.as_str()));
    let scope = scope.as_deref();
    let mut window = limit;
    let lexical = loop {
        let hits = index.search_active_related(text, scope, window)?;
        let exhausted = hits.len() < window || window == usize::MAX;
        if let Some(matched) = evidence.matches() {
            matched.incomplete |= hits.len() > MAX_RECEIPT_MATCHES;
            matched.ids.extend(
                hits.iter()
                    .take(MAX_RECEIPT_MATCHES)
                    .map(|hit| hit.id.clone()),
            );
        }
        let mut ids = HashSet::new();
        let usable: Vec<_> = hits
            .into_iter()
            .filter(|h| !excluded(&h.id) && ids.insert(h.id.clone()))
            .take(limit)
            .collect();
        if usable.len() == limit || exhausted {
            if let Some(matched) = evidence.matches() {
                matched.incomplete |= !exhausted;
            }
            break usable;
        }
        window = window.saturating_mul(2);
    };

    let observe = evidence.matches().is_some();
    let dense = encoder().and_then(|(revision, encode)| {
        cosine_candidates(index, text, scope, revision, encode, |id| {
            !observe && excluded(id)
        })
    });
    let eligible_text = evidence.prompt() && related_words(text).len() >= 3;
    let mut dense = if let Some(dense) = dense {
        dense
    } else {
        if let Some(matched) = evidence.matches() {
            matched.incomplete = true;
        }
        Vec::new()
    };
    if let Some(matched) = evidence.matches() {
        if let Some(best) = dense_winner(&dense).filter(|_| eligible_text) {
            matched.ids.insert(best.id.clone());
        }
        dense.retain(|(note, _)| !excluded(&note.id));
    }

    let vote = |rank: usize| 1. / (61. + rank as f64);
    let mut found = HashMap::new();
    for (rank, hit) in lexical.into_iter().enumerate() {
        found.insert(
            hit.id.clone(),
            HybridCandidate {
                path: hit.path,
                id: hit.id,
                bm25: Some(hit.score),
                cosine: None,
                rrf: vote(rank),
            },
        );
    }
    let allow_semantic = eligible_text && dense_winner(&dense).is_some();
    let prompt = evidence.prompt();
    let mut ids = HashSet::new();
    for (rank, (note, cosine)) in dense
        .into_iter()
        .filter(|(note, _)| ids.insert(note.id.clone()))
        .take(limit)
        .enumerate()
    {
        if prompt && !found.contains_key(&note.id) && !(rank == 0 && allow_semantic) {
            continue;
        }
        if let Some(matched) = evidence.matches() {
            matched.ids.insert(note.id.clone());
        }
        let candidate = found
            .entry(note.id.clone())
            .or_insert_with(|| HybridCandidate {
                path: note.path,
                id: note.id,
                bm25: None,
                cosine: None,
                rrf: 0.,
            });
        candidate.cosine = Some(cosine);
        candidate.rrf += vote(rank);
    }
    let mut ranked: Vec<_> = found.into_values().collect();
    ranked.sort_unstable_by(|a, b| b.rrf.total_cmp(&a.rrf).then(a.path.cmp(&b.path)));
    ranked.truncate(limit);
    Ok(ranked)
}

fn dense_winner(ranked: &[(NoteVector, f32)]) -> Option<&NoteVector> {
    let (best, score) = ranked.first()?;
    (*score > 0.47
        && ranked
            .iter()
            .find(|(other, _)| other.id != best.id)
            .is_none_or(|(_, runner_up)| score - runner_up > 0.12))
    .then_some(best)
}

fn cosine_candidates(
    index: &Index,
    text: &str,
    scope: Option<&str>,
    revision: &str,
    encode: impl Fn(&str) -> Embedding,
    excluded: impl Fn(&str) -> bool,
) -> Option<Vec<(NoteVector, f32)>> {
    let query = encode(text);
    let query_norm = magnitude(&query);
    if query_norm == 0.0 || !query_norm.is_finite() {
        return None;
    }
    let mut ranked = Vec::new();
    for note in index.note_vectors(scope, revision, encode).ok()? {
        if excluded(&note.id) {
            continue;
        }
        let denom = query_norm * magnitude(&note.embedding);
        if denom > 0.0 && denom.is_finite() {
            let dot: f32 = query.iter().zip(&note.embedding).map(|(a, b)| a * b).sum();
            let cosine = dot / denom;
            if cosine.is_finite() {
                ranked.push((note, cosine.clamp(-1., 1.)));
            }
        }
    }
    ranked.sort_unstable_by(|(a, x), (b, y)| y.total_cmp(x).then(a.path.cmp(&b.path)));
    Some(ranked)
}

fn magnitude(v: &Embedding) -> f32 {
    v.iter().map(|x| x * x).sum::<f32>().sqrt()
}

#[cfg(test)]
mod hybrid_tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::note::{NoteId, Status};

    fn note(scope: &str, title: &str) -> Note {
        Note::parse(&format!("---\nid: {}\ntype: fact\ntitle: {title}\nscope: {scope}\nstatus: active\ncreated: 2026-07-14\n---\n", NoteId::generate().as_str())).unwrap()
    }

    #[test]
    fn both_rankings_exclude_other_repos_retirements_contests_and_shown_notes() {
        let repo = RepoKey::parse("1111111111111111").unwrap();
        let scope = format!("repo:{}", repo.as_str());
        let both = note(&scope, "amber valve tuning");
        let dense_only = note("global", "plumbing reference");
        let seen = note(&scope, "amber valve");
        let foreign = note("repo:2222222222222222", "amber pressure foreign");
        let mut retired = note("global", "amber valve retired");
        retired.status = Status::Retired;
        let mut contested = note("global", "valve pressure disputed");
        contested.contested_scopes.push(Scope::Repo(repo.clone()));
        let index = Index::in_memory([
            ("a.md", &seen),
            ("b.md", &both),
            ("c.md", &dense_only),
            ("d.md", &foreign),
            ("e.md", &retired),
            ("f.md", &contested),
        ])
        .unwrap();
        let result = candidates_with(
            &index,
            "amber valve pressure",
            Some(&repo),
            2,
            |id| id == seen.id.as_str(),
            DenseEvidence::All,
            || {
                Some(("fixture", |s: &str| {
                    let mut v = [0.; 64];
                    v[0] = 1.;
                    if s.contains("tuning") {
                        v[1] = 1.;
                    }
                    v
                }))
            },
        )
        .unwrap();
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].id, both.id.as_str());
        assert!(result[0].bm25.is_some());
        assert!((result[0].cosine.unwrap() - 1.0 / 2f32.sqrt()).abs() < 1e-6);
        assert!((result[0].rrf - (1. / 61. + 1. / 62.)).abs() < 1e-10);
        assert_eq!(result[1].id, dense_only.id.as_str());
        assert_eq!((result[1].cosine, result[1].bm25), (Some(1.), None));
    }

    #[test]
    fn dense_only_prompt_needs_a_clear_winner_and_three_content_words() {
        let train = note("global", "Rail guidance");
        let bread = note("global", "Bread techniques");
        let index = Index::in_memory([("train.md", &train), ("bread.md", &bread)]).unwrap();

        for (query, runner_up, expected) in [
            ("transport delayed ticket", 0.3_f32, Some("train.md")),
            ("transport delayed ticket", 0.95, None),
            ("transport ticket", 0.3, None),
        ] {
            // A revision change invalidates the fixture vectors between cases.
            let revision = if runner_up < 0.5 {
                "distinct"
            } else {
                "ambiguous"
            };
            let hits = candidates_with(
                &index,
                query,
                None,
                3,
                |_| false,
                DenseEvidence::Prompt(None),
                || {
                    Some((revision, |text: &str| {
                        let mut vector = [0.; 64];
                        vector[0] = if text.contains("Bread") {
                            runner_up
                        } else {
                            1.
                        };
                        vector[1] = (1. - vector[0] * vector[0]).sqrt();
                        vector
                    }))
                },
            )
            .unwrap();
            assert_eq!(hits.first().map(|hit| hit.path.as_str()), expected);
            assert!(hits.len() <= 1);
        }
    }

    #[test]
    fn observation_keeps_the_already_shown_semantic_winner_only() {
        let train = note("global", "Rail guidance");
        let bread = note("global", "Bread techniques");
        let index = Index::in_memory([("train.md", &train), ("bread.md", &bread)]).unwrap();
        let mut matches = PromptMatches::default();
        let hits = candidates_with(
            &index,
            "transport delayed ticket",
            None,
            3,
            |id| id == train.id.as_str(),
            DenseEvidence::Prompt(Some(&mut matches)),
            || {
                Some(("observed", |text: &str| {
                    let mut vector = [0.; 64];
                    vector[usize::from(text.contains("Bread"))] = 1.;
                    vector
                }))
            },
        )
        .unwrap();
        assert!(hits.is_empty());
        assert!(!matches.incomplete);
        assert_eq!(matches.ids, HashSet::from([train.id.as_str().to_owned()]));
    }

    #[test]
    fn absent_encoder_or_zero_query_returns_the_same_lexical_order_and_scores() {
        let visible = note("global", "amber valve");
        let hidden = note("global", "amber valve");
        let sparse = note("global", "bearings");
        let index =
            Index::in_memory([("a.md", &hidden), ("b.md", &visible), ("c.md", &sparse)]).unwrap();
        let lexical = index.search_active_related("amber valve", None, 3).unwrap();
        assert_eq!(lexical[0].id, hidden.id.as_str());
        let exclude = |id: &str| id == hidden.id.as_str();
        let missing = candidates_with::<fn(&str) -> Embedding>(
            &index,
            "amber valve",
            None,
            1,
            exclude,
            DenseEvidence::All,
            || None,
        )
        .unwrap();
        let zero = candidates_with(
            &index,
            "amber valve",
            None,
            1,
            exclude,
            DenseEvidence::All,
            || Some(("zero", |_: &str| [0.; 64])),
        )
        .unwrap();
        assert_eq!(missing, zero);
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0].id, visible.id.as_str());
        assert_eq!(missing[0].bm25, Some(lexical[1].score));
        assert_eq!(missing[0].cosine, None);
    }

    #[test]
    fn packaged_potion_scores_match_model2vec_for_a_query_without_lexical_hits() {
        let travel = note("global", "Book train tickets");
        let bread = note("global", "Bake sourdough bread");
        let cpu = note("global", "Measure processor temperature");
        let index = Index::in_memory([
            ("travel.md", &travel),
            ("bread.md", &bread),
            ("cpu.md", &cpu),
        ])
        .unwrap();
        let hits = hybrid_candidates(
            &index,
            "Which rail service should we reserve?",
            None,
            3,
            |_| false,
        )
        .unwrap();
        // model2vec 0.11.0, StaticModel.encode(normalize=True), pinned Potion 2M.
        let reference = [
            ("travel.md", 0.24624129),
            ("cpu.md", 0.23087934),
            ("bread.md", -0.05079731),
        ];
        assert_eq!(hits.len(), reference.len());
        for (hit, (path, cosine)) in hits.iter().zip(reference) {
            assert_eq!(hit.path, path);
            assert_eq!(hit.bm25, None);
            assert!((hit.cosine.unwrap() - cosine).abs() < 0.00001);
        }
    }

    #[test]
    fn a_lexical_match_and_semantic_match_share_one_id_and_one_vote_per_channel() {
        let original = note("global", "amber valve");
        let index = Index::in_memory([("a.md", &original), ("duplicate.md", &original)]).unwrap();
        let result = candidates_with(
            &index,
            "amber valve",
            None,
            2,
            |_| false,
            DenseEvidence::All,
            || Some(("unit", |_: &str| [1.; 64])),
        )
        .unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].path, "a.md");
        assert_eq!(result[0].rrf, 2. / 61.);
    }
}
