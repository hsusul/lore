//! First predictions for pending proposals and independent human outcomes.
//! Recording and human review share the vault lock. A second run can never
//! replace the first prediction for the same proposal and policy version.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io;

use serde_json::{json, Value};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

use crate::eval::{self, Case, Label};
use crate::inbox::Proposal;
use crate::note::{Note, NoteId, Relation};
use crate::own_words::VERSION;
use crate::review::{self, Decision};
use crate::vault::{Vault, VaultError, WriteLock};

use crate::policy_store::{self, SHADOW as FILE};
/// Zero errors in 59 independent accepts gives a one-sided 95% lower
/// confidence bound just above .95 for precision under a binomial model.
pub const REQUIRED_ACCEPTS: usize = 59;

#[derive(Default)]
pub struct Shadow {
    rows: BTreeMap<String, Value>,
}

impl Shadow {
    pub fn read(vault: &Vault) -> Result<Self, VaultError> {
        let raw = match fs::read(policy_store::dir(vault)?.join(FILE)) {
            Ok(raw) => raw,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(VaultError::Io(format!("read {FILE}"), e)),
        };
        let rows = serde_json::from_slice(&raw)
            .map_err(|e| VaultError::Io(format!("parse {FILE}"), e.into()))?;
        Ok(Self { rows })
    }

    pub fn observe(&mut self, p: &Proposal, mut prediction: Value, at: OffsetDateTime) -> bool {
        let key = format!("{VERSION}/{}", p.id.as_str());
        if self.rows.contains_key(&key) {
            return false;
        }
        prediction["proposal_hash"] = json!(hash(p));
        prediction["observed_at"] = json!(at.format(&Rfc3339).unwrap_or_default());
        self.rows.insert(key, prediction);
        true
    }

    pub fn save_locked(&self, vault: &Vault, _lock: &WriteLock) -> Result<(), VaultError> {
        let text = serde_json::to_string(&self.rows)
            .map_err(|e| VaultError::Io(format!("encode {FILE}"), e.into()))?;
        policy_store::replace(&policy_store::dir(vault)?.join(FILE), text.as_bytes())
    }

    /// Sessions used as source or support for any frozen prediction. A
    /// behavioral holdout cannot reuse a model or human evaluation example.
    pub fn observed_sessions(&self) -> BTreeSet<String> {
        let mut ids = BTreeSet::new();
        for row in self.rows.values() {
            if let Some(source) = row["source_session"].as_str() {
                ids.insert(source.to_owned());
            }
            for r in row["receipts"].as_array().into_iter().flatten() {
                if let Some(source) = r["session"].as_str() {
                    ids.insert(source.to_owned());
                }
            }
        }
        ids
    }

    /// A prospective case never contributes to the retrospective gate, even
    /// if it was edited, unlabeled or belongs to an earlier policy version.
    pub fn has_observation(&self, p: &Proposal) -> bool {
        self.rows
            .values()
            .any(|row| row["proposal_id"].as_str() == Some(p.id.as_str()))
    }

    pub fn score(&self, cases: &[(Case, OffsetDateTime)], historical_pass: bool) -> Value {
        let mut scopes = BTreeMap::new();
        for (case, decided_at) in cases {
            let p = &case.proposal;
            let scope = scopes
                .entry(p.scope.as_str().into_owned())
                .or_insert_with(Sample::default);
            let Some(row) = self.rows.get(&format!("{VERSION}/{}", p.id.as_str())) else {
                continue;
            };
            let observed_at = row["observed_at"]
                .as_str()
                .and_then(|s| OffsetDateTime::parse(s, &Rfc3339).ok());
            if !observed_at.is_some_and(|at| p.proposed_at <= at && at < *decided_at)
                || row["proposal_hash"] != hash(p)
                || row["scope"] != p.scope.as_str().as_ref()
                || row["policy_version"] != VERSION
                || row["verdict"] != "accept"
            {
                continue;
            }
            if case.label == Label::Reject {
                scope.errors += 1;
            } else if let Some(receipts) = row["receipts"].as_array() {
                // Count at most one observation for each rule and each primary
                // session, so repeated filings cannot manufacture 59 examples.
                if let Some(session) = row["source_session"]
                    .as_str()
                    .filter(|_| !receipts.is_empty())
                {
                    scope
                        .accepts
                        .push((p.title.to_lowercase(), session.to_owned()));
                }
            }
        }
        Value::Object(
            scopes
                .into_iter()
                .map(|(scope, mut sample)| {
                    sample.accepts.sort();
                    let (mut rules, mut sessions) = (
                        std::collections::HashSet::new(),
                        std::collections::HashSet::new(),
                    );
                    let count = sample
                        .accepts
                        .into_iter()
                        .filter(|(rule, session)| {
                            if rules.contains(rule) || sessions.contains(session) {
                                return false;
                            }
                            rules.insert(rule.clone());
                            sessions.insert(session.clone());
                            true
                        })
                        .count();
                    (
                        scope,
                        json!({"shadow_accepts":count,"shadow_false_accepts":sample.errors,
                "required_accepts":REQUIRED_ACCEPTS,
                "eligible":historical_pass && count>=REQUIRED_ACCEPTS && sample.errors==0}),
                    )
                })
                .collect(),
        )
    }
}

#[derive(Default)]
struct Sample {
    accepts: Vec<(String, String)>,
    errors: usize,
}

fn hash(p: &Proposal) -> String {
    blake3::hash(p.to_line().as_bytes()).to_hex().to_string()
}

/// Only explicit human decisions are labels. An accept with edited note
/// text is a rejection of the original wording. A missing commit, decision
/// timestamp or recoverable decision line is insufficient gate evidence.
pub fn human_cases(
    vault: &Vault,
    cases: Vec<Case>,
) -> Result<Vec<(Case, OffsetDateTime)>, VaultError> {
    let file = vault.lore_dir().join("decisions.jsonl");
    let raw = match fs::read(&file) {
        Ok(raw) => raw,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(VaultError::Io("read decision actors".into(), e)),
    };
    let mut human = HashMap::new();
    for line in raw.split(|b| *b == b'\n') {
        let Ok(row) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        if let Some(id) = row["id"].as_str().and_then(|id| NoteId::parse(id).ok()) {
            human.insert(id, row.get("by").is_none() || row["by"] == "human");
        }
    }
    let decisions = review::decisions_at(vault)?;
    let commits: HashMap<_, _> = review::proposal_commits(vault, None)?.into_iter().collect();
    let mut labeled = Vec::new();
    for mut case in cases {
        let id = &case.proposal.id;
        if human.get(id) != Some(&true) {
            continue;
        }
        let Some((decision, Some(at))) = decisions.get(id) else {
            continue;
        };
        if let Decision::Accepted { note, .. } = decision {
            let Some(sha) = commits.get(id) else { continue };
            let original = Note::parse(&vault.git(&["show", &format!("{sha}:{note}")])?)?;
            let p = &case.proposal;
            // An accepted update replaces the body and retains the target's
            // title and type, even when the proposal suggests different ones.
            let update = matches!(&p.relation, Some(Relation::Updates(_)));
            if (!update && (original.title != p.title || original.note_type != p.note_type))
                || original.scope != p.scope
                || original
                    .body
                    .split("\n## Timeline")
                    .next()
                    .unwrap_or("")
                    .trim()
                    != p.body.trim()
            {
                case.label = Label::Reject;
            }
        }
        labeled.push((case, *at));
    }
    Ok(labeled)
}

/// Historical and prospective evidence for one policy version. A scope
/// clearing both still requires the operator's opt-in and behavioral replay.
pub struct Evaluation {
    pub report: eval::Report,
    pub predictions: Vec<Value>,
    pub scopes: Value,
}

impl Evaluation {
    pub fn eligible_scopes(&self) -> BTreeSet<String> {
        self.scopes
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(_, gate)| gate["eligible"] == true)
            .map(|(scope, _)| scope.clone())
            .collect()
    }
}

/// Score only independent, recorded human decisions. The caller supplies a
/// read transaction for a consistent archive view across all predictions.
pub fn evaluate(
    vault: &Vault,
    conn: Option<&rusqlite::Connection>,
) -> Result<Evaluation, review::ReviewError> {
    let shadow = Shadow::read(vault)?;
    let humans = human_cases(vault, eval::cases(vault)?)?;
    let cases: Vec<_> = humans
        .iter()
        .filter(|(case, _)| !shadow.has_observation(&case.proposal))
        .map(|(case, _)| case.clone())
        .collect();
    let mut accepted = BTreeSet::new();
    let mut predictions = vec![];
    for case in &cases {
        let p = &case.proposal;
        let until =
            i64::try_from(p.proposed_at.unix_timestamp_nanos() / 1_000_000).unwrap_or(i64::MAX);
        let mut prediction = crate::own_words::predict(conn, p, until, &[]);
        if prediction.verdict == "accept" {
            let notes = crate::own_words::historical_notes(vault, p.proposed_at)?;
            prediction = crate::own_words::predict(conn, p, until, &notes);
        }
        if prediction.verdict == "accept" {
            accepted.insert(p.id.as_str().to_owned());
        }
        predictions.push(prediction.json(p));
    }
    let report = eval::score(&OwnWordsAccepts(accepted), &cases);
    let scopes = shadow.score(
        &humans,
        report.shortfalls(&eval::Gate::default()).is_empty(),
    );
    Ok(Evaluation {
        report,
        predictions,
        scopes,
    })
}
struct OwnWordsAccepts(BTreeSet<String>);

impl crate::eval::Policy for OwnWordsAccepts {
    fn name(&self) -> &'static str {
        "own-words"
    }

    fn decide(&self, p: &Proposal, _: &[&Proposal]) -> eval::Verdict {
        if self.0.contains(p.id.as_str()) {
            eval::Verdict::Accept
        } else {
            eval::Verdict::Hold
        }
    }
}
