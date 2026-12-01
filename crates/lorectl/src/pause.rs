use std::fs;
use std::io::ErrorKind;

use lore_memory::vault::Vault;
use serde::{Deserialize, Serialize};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

const FILE: &str = "learning-pauses.json";

#[derive(Default, Deserialize, Serialize, PartialEq)]
pub(crate) struct Pauses(Vec<Interval>);

#[derive(Deserialize, Serialize, PartialEq)]
struct Interval {
    start: i128,
    end: Option<i128>,
}

impl Pauses {
    pub(crate) fn load(vault: &Vault) -> Result<Self, String> {
        match fs::read(vault.lore_dir().join(FILE)) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("invalid {FILE}: {e}")),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.to_string()),
        }
    }

    pub(crate) fn paused(&self) -> bool {
        self.0.last().is_some_and(|interval| interval.end.is_none())
    }

    pub(crate) fn allows(&self, timestamp: Option<&str>) -> Result<bool, String> {
        if self.0.is_empty() {
            return Ok(true);
        }
        let at = timestamp
            .and_then(|s| OffsetDateTime::parse(s, &Rfc3339).ok())
            .ok_or("cannot place transcript record relative to learning pause")?
            .unix_timestamp_nanos();
        Ok(!self
            .0
            .iter()
            .any(|i| at >= i.start && i.end.is_none_or(|end| at < end)))
    }

    pub(crate) fn check_current(&self, vault: &Vault) -> Result<(), String> {
        if *self == Self::load(vault)? && !self.paused() {
            Ok(())
        } else {
            Err("learning was paused during this batch; retry after resume".into())
        }
    }
}

pub(crate) fn set(vault: &Vault, paused: bool) -> Result<(), String> {
    let _lock = vault.lock().map_err(|e| e.to_string())?;
    let mut history = Pauses::load(vault)?;
    if history.paused() == paused {
        return Ok(());
    }
    let now = OffsetDateTime::now_utc().unix_timestamp_nanos();
    if paused {
        history.0.push(Interval {
            start: now,
            end: None,
        });
    } else if let Some(last) = history.0.last_mut() {
        last.end = Some(now);
    }
    let dir = vault.lore_dir();
    let mut temp = tempfile::NamedTempFile::new_in(&dir).map_err(|e| e.to_string())?;
    serde_json::to_writer(temp.as_file_mut(), &history).map_err(|e| e.to_string())?;
    temp.as_file().sync_all().map_err(|e| e.to_string())?;
    temp.persist(dir.join(FILE)).map_err(|e| e.to_string())?;
    fs::File::open(dir)
        .and_then(|dir| dir.sync_all())
        .map_err(|e| e.to_string())
}
