//! Cached local embeddings for the current Markdown index.
use rusqlite::{params, types::ValueRef, Connection};

use crate::index::IndexError;

/// The pinned Potion 2M encoder's output width.
pub type Embedding = [f32; 64];

#[derive(Debug, PartialEq)]
pub struct NoteVector {
    pub path: String,
    pub id: String,
    pub embedding: Embedding,
}

// Retain a warm vector if only unrelated Markdown fields changed.
pub(super) const REMOVE_STALE: &str = "DELETE FROM note_vectors WHERE path = ?1 AND NOT EXISTS (
    SELECT 1 FROM notes WHERE notes.path = ?1 AND notes.id = note_vectors.note_id
        AND notes.status = 'active' AND notes.vector_revision = note_vectors.note_revision)";

pub(super) fn input(lesson: &str) -> &str {
    let Some((title, body)) = lesson.split_once('\n') else {
        return lesson.trim_end();
    };
    let mut offset = title.len() + 1;
    for line in body.split_inclusive('\n') {
        if line.trim_end() == "## Learner receipts" {
            return lesson[..offset].trim_end();
        }
        offset += line.len();
    }
    lesson.trim_end()
}

fn checksum(revision: &[u8], model: &str, bytes: &[u8]) -> blake3::Hash {
    let mut hash = blake3::Hasher::new();
    hash.update(revision);
    hash.update(model.as_bytes());
    hash.update(bytes);
    hash.finalize()
}

fn decode(
    revision: &[u8],
    model: &str,
    blob: ValueRef<'_>,
    digest: ValueRef<'_>,
) -> Option<Embedding> {
    let bytes = blob.as_blob().ok()?;
    if bytes.len() != size_of::<Embedding>()
        || checksum(revision, model, bytes).as_bytes() != digest.as_blob().ok()?
    {
        return None;
    }
    let mut embedding = [0.; 64];
    for (value, chunk) in embedding.iter_mut().zip(bytes.chunks_exact(4)) {
        *value = f32::from_le_bytes(chunk.try_into().ok()?);
    }
    embedding.iter().all(|v| v.is_finite()).then_some(embedding)
}

pub(super) fn load(
    conn: &Connection,
    repo: Option<&str>,
    model: &str,
    mut encode: impl FnMut(&str) -> Embedding,
) -> Result<Vec<NoteVector>, IndexError> {
    let mut results = Vec::new();
    let mut misses = Vec::new();
    {
        let mut stmt = conn.prepare_cached("SELECT n.path,n.id,n.vector_revision,n.lesson,n.rowid,v.embedding,v.checksum
            FROM notes AS n LEFT JOIN note_vectors AS v ON v.path = n.path AND v.note_id = n.id
                AND v.note_revision = n.vector_revision AND v.model_revision = ?2
            WHERE n.status = 'active' AND n.scope IN ('global', ?1)
                AND NOT EXISTS (SELECT 1 FROM json_each(n.contested_scopes) WHERE value IN ('global', ?1))
            ORDER BY n.path")?;
        let mut rows = stmt.query(params![repo.unwrap_or("global"), model])?;
        while let Some(r) = rows.next()? {
            let path = r.get(0)?;
            let id = r.get(1)?;
            let revision: Vec<u8> = r.get(2)?;
            let embedding =
                if let Some(vector) = decode(&revision, model, r.get_ref(5)?, r.get_ref(6)?) {
                    vector
                } else {
                    let lesson: String = r.get(3)?;
                    let vector = encode(input(&lesson));
                    if !vector.iter().all(|v| v.is_finite()) {
                        return Err(IndexError::InvalidEmbedding);
                    }
                    misses.push((results.len(), r.get::<_, i64>(4)?, revision));
                    vector
                };
            results.push(NoteVector {
                path,
                id,
                embedding,
            });
        }
    }
    if !misses.is_empty() {
        // Release the read snapshot before taking a write lock. A concurrent note
        // edit, rename or deletion must not repopulate its obsolete cache entry.
        let tx = conn.unchecked_transaction()?;
        {
            let mut insert = tx.prepare("INSERT OR REPLACE INTO note_vectors
                (path,note_id,note_revision,model_revision,embedding,checksum)
                SELECT path,id,vector_revision,?5,?6,?7 FROM notes
                WHERE rowid = ?1 AND path = ?2 AND id = ?3 AND vector_revision = ?4 AND status = 'active'")?;
            for (i, rowid, revision) in misses {
                let v = &results[i];
                let bytes: Vec<_> = v.embedding.iter().flat_map(|f| f.to_le_bytes()).collect();
                let hash = checksum(&revision, model, &bytes);
                insert.execute(params![
                    rowid,
                    v.path,
                    v.id,
                    revision,
                    model,
                    bytes,
                    hash.as_bytes().as_slice()
                ])?;
            }
        }
        tx.commit()?;
    }
    Ok(results)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::index::{Index, INDEX_FILE};
    use crate::note::{Note, NoteId, Scope, Status};
    use crate::vault::Vault;
    use std::fs;

    fn note(scope: &str, body: &str) -> Note {
        Note::parse(&format!("---\nid: {}\ntype: fact\ntitle: Headings\nscope: {scope}\nstatus: active\ncreated: 2026-04-01\n---\n{body}\n", NoteId::generate().as_str())).unwrap()
    }

    fn read(index: &Index, model: &str, value: f32, calls: &mut Vec<String>) -> Vec<NoteVector> {
        index
            .note_vectors(None, model, |text| {
                calls.push(text.to_owned());
                [value; 64]
            })
            .unwrap()
    }

    #[test]
    fn canonical_text_excludes_receipts_with_native_and_crlf_line_endings() {
        assert_eq!(
            input("Title\nBody\n\n## Learner receipts\r\nquote"),
            "Title\nBody"
        );
        assert_eq!(
            input("Title\nBody mentions ## Learner receipts inline."),
            "Title\nBody mentions ## Learner receipts inline."
        );
    }

    #[test]
    fn reopened_cache_tracks_text_model_renames_and_deletions() {
        let tmp = tempfile::tempdir().unwrap();
        let (vault, _) = Vault::init(tmp.path()).unwrap();
        let rel = "headings.md";
        let file = vault.root().join(rel);
        let mut n = note(
            "global",
            "Use sentence case.\n\n## Learner receipts\n\nA private receipt.",
        );
        fs::write(&file, n.render()).unwrap();
        let mut calls = Vec::new();
        assert_eq!(
            read(&vault.index().unwrap(), "model-a", 1., &mut calls)[0].embedding,
            [1.; 64]
        );
        assert_eq!(calls, ["Headings\nUse sentence case."]);
        calls.clear();
        n.body.push_str("\nAn additional receipt.\n");
        fs::write(&file, n.render()).unwrap();
        assert_eq!(
            read(&vault.index().unwrap(), "model-a", 2., &mut calls)[0].embedding,
            [1.; 64]
        );
        assert!(calls.is_empty());
        n.body = "Use title case.".into();
        fs::write(&file, n.render()).unwrap();
        assert_eq!(
            read(&vault.index().unwrap(), "model-a", 2., &mut calls)[0].embedding,
            [2.; 64]
        );
        assert_eq!(calls, ["Headings\nUse title case."]);
        calls.clear();
        assert_eq!(
            read(&vault.index().unwrap(), "model-b", 3., &mut calls)[0].embedding,
            [3.; 64]
        );
        assert_eq!(calls.len(), 1);
        fs::rename(&file, vault.root().join("moved.md")).unwrap();
        assert_eq!(
            read(&vault.index().unwrap(), "model-b", 4., &mut calls)[0].path,
            "moved.md"
        );
        fs::remove_file(vault.root().join("moved.md")).unwrap();
        assert!(read(&vault.index().unwrap(), "model-b", 5., &mut calls).is_empty());
        let db = Connection::open(vault.lore_dir().join(INDEX_FILE)).unwrap();
        assert_eq!(
            db.query_row("SELECT count(*) FROM note_vectors", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    #[test]
    fn replacing_a_path_cannot_reuse_the_previous_note_id() {
        let original = note("global", "Keep headings short.");
        let mut replacement = note("global", "Keep headings short.");
        let index = Index::in_memory([("heading.md", &original)]).unwrap();
        let mut calls = Vec::new();
        read(&index, "m", 1., &mut calls);
        index.upsert("heading.md", &replacement).unwrap();
        let hits = read(&index, "m", 2., &mut calls);
        assert_eq!(hits[0].id, replacement.id.as_str());
        assert_eq!(hits[0].embedding, [2.; 64]);
        assert_eq!(calls.len(), 2);
        replacement.status = Status::Retired;
        index.upsert("heading.md", &replacement).unwrap();
        assert!(read(&index, "m", 3., &mut calls).is_empty());
    }

    #[test]
    fn invalid_rows_and_schemas_rebuild_from_the_note() {
        let tmp = tempfile::tempdir().unwrap();
        let (vault, _) = Vault::init(tmp.path()).unwrap();
        let n = note("global", "Keep titles short.");
        let markdown = n.render();
        let file = vault.root().join("titles.md");
        fs::write(&file, &markdown).unwrap();
        let path = vault.lore_dir().join(INDEX_FILE);
        let mut calls = Vec::new();
        read(&vault.index().unwrap(), "m", 1., &mut calls);
        for sql in [
            "UPDATE note_vectors SET embedding=zeroblob(256)",
            "UPDATE note_vectors SET checksum='wrong type'",
            "PRAGMA user_version=4",
            "DROP TABLE note_vectors",
        ] {
            Connection::open(&path).unwrap().execute_batch(sql).unwrap();
            calls.clear();
            assert_eq!(
                read(&vault.index().unwrap(), "m", 2., &mut calls)[0].embedding,
                [2.; 64]
            );
            assert_eq!(calls, ["Headings\nKeep titles short."]);
        }
        fs::write(path, b"not sqlite").unwrap();
        calls.clear();
        read(&vault.index().unwrap(), "m", 3., &mut calls);
        assert_eq!(calls.len(), 1);
        assert_eq!(fs::read_to_string(file).unwrap(), markdown);
    }

    #[test]
    fn dense_candidates_follow_active_repo_and_contest_filters() {
        let repo = "repo:3f9a1c0b5e2d7a46";
        let other = "repo:3f9a1c0b5e2d7a47";
        let local = note(repo, "Local note.");
        let mut global = note("global", "Global note.");
        global.contested_scopes.push(Scope::parse(repo).unwrap());
        let mut retired = note("global", "Retired.");
        retired.status = Status::Retired;
        let index = Index::in_memory([("a", &local), ("b", &global), ("c", &retired)]).unwrap();
        for (scope, wanted) in [(Some(repo), "a"), (Some(other), "b"), (None, "b")] {
            let hits = index.note_vectors(scope, "m", |_| [1.; 64]).unwrap();
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].path, wanted);
        }
        assert!(index
            .note_vectors(Some(repo), "broken", |_| [f32::NAN; 64])
            .is_err());
        assert_eq!(
            index.note_vectors(Some(repo), "m", |_| [9.; 64]).unwrap()[0].embedding,
            [1.; 64]
        );
    }
}
