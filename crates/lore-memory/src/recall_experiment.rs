//! Offline prompt-ranking candidates. Available only in evaluation builds.
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, OptionalExtension};

use crate::index::{related_words, Hit, Index};

pub(crate) fn rank(
    index: &Index,
    dir: &Path,
    text: &str,
    scope: Option<&str>,
    limit: usize,
    lexical: &[Hit],
) -> Option<Vec<Hit>> {
    match std::env::var("LORE_RECALL_EXPERIMENT").ok()?.as_str() {
        "synonyms" => {
            let aliases = include_str!("recall_aliases.tsv");
            let words = related_words(text);
            let mut expanded = text.to_owned();
            for (term, alias) in aliases.lines().filter_map(|line| line.split_once('\t')) {
                if words.iter().any(|w| w == term) {
                    expanded.push(' ');
                    expanded.push_str(alias);
                }
            }
            if expanded == text {
                return None;
            }
            let extra = index.search_active_related(&expanded, scope, limit).ok()?;
            Some(fuse(lexical, extra, limit))
        }
        "hybrid" => {
            let db = Connection::open_with_flags(
                dir.join("recall-experiment.db"),
                OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .ok()?;
            db.busy_timeout(Duration::ZERO).ok()?;
            let (fingerprint, model, version): (String, String, i64) = db
                .query_row(
                    "SELECT fingerprint, model, version FROM metadata",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .ok()?;
            if version != 1
                || index.fingerprint().ok()?? != fingerprint
                || model != std::env::var("LORE_RECALL_MODEL").ok()?
            {
                return None;
            }
            let mut query = [0.0; 25];
            let mut lookup = db.prepare("SELECT vector FROM words WHERE word=?1").ok()?;
            for word in text
                .split(|c: char| !c.is_ascii_alphabetic())
                .filter(|w| !w.is_empty())
            {
                let bytes: Option<Vec<u8>> = lookup
                    .query_row([word.to_ascii_lowercase()], |r| r.get(0))
                    .optional()
                    .ok()?;
                if let Some(bytes) = bytes {
                    for (out, val) in query.iter_mut().zip(decode(&bytes)?) {
                        *out += val;
                    }
                }
            }
            let norm = query.iter().map(|v| v * v).sum::<f32>().sqrt();
            if !norm.is_finite() || norm == 0.0 {
                return None;
            }
            let mut hits = index.list_active(scope, usize::MAX).ok()?;
            let mut vectors = db
                .prepare("SELECT vector FROM note_vectors WHERE path=?1")
                .ok()?;
            for hit in &mut hits {
                let bytes: Vec<u8> = vectors.query_row([&hit.path], |r| r.get(0)).ok()?;
                hit.score = f64::from(
                    query
                        .iter()
                        .zip(decode(&bytes)?)
                        .map(|(a, b)| a * b)
                        .sum::<f32>()
                        / norm,
                );
            }
            hits.retain(|h| h.score >= 0.75);
            hits.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.path.cmp(&b.path)));
            hits.truncate(limit);
            Some(fuse(lexical, hits, limit))
        }
        _ => None,
    }
}

fn decode(bytes: &[u8]) -> Option<Vec<f32>> {
    if bytes.len() != 25 * 4 {
        return None;
    }
    bytes
        .chunks_exact(4)
        .map(|chunk| {
            let x = f32::from_le_bytes(chunk.try_into().ok()?);
            x.is_finite().then_some(x)
        })
        .collect()
}

fn fuse(lexical: &[Hit], extra: Vec<Hit>, limit: usize) -> Vec<Hit> {
    let mut scores = HashMap::new();
    for ranking in [lexical, &extra] {
        for (rank, hit) in ranking.iter().enumerate() {
            let entry = scores.entry(&hit.path).or_insert((0.0, hit));
            entry.0 += 1.0 / (61 + rank) as f64;
        }
    }
    let mut ranked: Vec<_> = scores.into_values().collect();
    ranked.sort_by(|(a, x), (b, y)| b.total_cmp(a).then(x.path.cmp(&y.path)));
    ranked
        .into_iter()
        .take(limit)
        .map(|(_, hit)| hit.clone())
        .collect()
}
