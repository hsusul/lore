//! Decode the v21 message views using their original per-connection dictionary cache.
use rusqlite::functions::{Context, FunctionFlags};
use rusqlite::types::ValueRef;
use rusqlite::Connection;
use std::sync::{Arc, Mutex};

// A tagged value stores its archive dictionary ID before the zstd frame.
const MAGIC: u8 = 0xFF;
const HEADER_LEN: usize = 5;

// Bound allocations from an untrusted frame before decompressing.
const MAX_DECODED: usize = 64 * 1024 * 1024;
const MAX_RATIO: usize = 1024;
const RATIO_FLOOR: usize = 1024 * 1024;

#[must_use]
fn decoded_limit(frame_len: usize) -> usize {
    frame_len
        .saturating_mul(MAX_RATIO)
        .clamp(RATIO_FLOOR, MAX_DECODED)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
enum DecodeError {
    #[error("compressed value has a bad header")]
    Header,
    #[error("compressed value needs a dictionary that is missing")]
    MissingDictionary,
    #[error("compressed value claims an impossible size")]
    Size,
    #[error("compressed value does not decompress")]
    Frame,
    #[error("compressed value is not UTF-8 text")]
    NotText,
    #[error("value is neither text nor a compressed body")]
    Type,
}

#[must_use]
fn dict_id(value: &[u8]) -> Option<u32> {
    match value {
        [MAGIC, a, b, c, d, ..] => Some(u32::from_le_bytes([*a, *b, *c, *d])),
        _ => None,
    }
}

fn frame_dict_id(value: &[u8]) -> u32 {
    value
        .get(HEADER_LEN..)
        .and_then(zstd::zstd_safe::get_dict_id_from_frame)
        .map_or(0, std::num::NonZeroU32::get)
}

// A cached dictionary must match both the archive ID and the frame’s zstd ID.
struct Prepared {
    id: u32,
    zstd_id: u32,
    dict: zstd::dict::DecoderDictionary<'static>,
}

impl Prepared {
    fn new(id: u32, bytes: &[u8]) -> Self {
        Self {
            id,
            zstd_id: zstd::zstd_safe::get_dict_id_from_dict(bytes)
                .map_or(0, std::num::NonZeroU32::get),
            dict: zstd::dict::DecoderDictionary::copy(bytes),
        }
    }
}

const DICTS_KEPT: usize = 8;

const MEMO: usize = 4;

// Stored views may evaluate the same column several times per row.
#[derive(Default)]
struct UnpackState {
    dicts: Vec<Prepared>,
    memo: [Option<(Vec<u8>, String)>; MEMO],
    next: usize,
}

impl UnpackState {
    fn prepared(&self, value: &[u8]) -> Option<&Prepared> {
        let id = dict_id(value)?;
        let zstd_id = frame_dict_id(value);
        self.dicts
            .iter()
            .find(|p| p.id == id && p.zstd_id == zstd_id)
    }

    fn miss(&self, value: &[u8]) -> Option<u32> {
        match dict_id(value)? {
            0 => None,
            id => self.prepared(value).is_none().then_some(id),
        }
    }

    fn unpack(&mut self, value: &[u8], dict: Option<&[u8]>) -> Result<String, DecodeError> {
        let id = dict_id(value).ok_or(DecodeError::Header)?;
        if let (Some(bytes), true) = (dict, id != 0) {
            if self.prepared(value).is_none() {
                if self.dicts.len() >= DICTS_KEPT {
                    self.dicts.clear();
                }
                self.dicts.retain(|p| p.id != id);
                self.dicts.push(Prepared::new(id, bytes));
            }
        }
        if let Some((_, out)) = self.memo.iter().flatten().find(|(v, _)| v == value) {
            return Ok(out.clone());
        }
        let out = if id == 0 {
            decode_frame(value, None)?
        } else {
            let prepared = self.prepared(value).ok_or(DecodeError::MissingDictionary)?;
            decode_frame(value, Some(&prepared.dict))?
        };
        self.memo[self.next] = Some((value.to_vec(), out.clone()));
        self.next = (self.next + 1) % MEMO;
        Ok(out)
    }
}

fn decode_frame(
    value: &[u8],
    dict: Option<&zstd::dict::DecoderDictionary<'static>>,
) -> Result<String, DecodeError> {
    let id = dict_id(value).ok_or(DecodeError::Header)?;
    let frame = value.get(HEADER_LEN..).ok_or(DecodeError::Header)?;
    let size = zstd::zstd_safe::get_frame_content_size(frame)
        .map_err(|_| DecodeError::Frame)?
        .ok_or(DecodeError::Size)?;
    let size = usize::try_from(size).map_err(|_| DecodeError::Size)?;
    if size > decoded_limit(frame.len()) {
        return Err(DecodeError::Size);
    }
    let bytes = match (id, dict) {
        (0, _) => zstd::bulk::Decompressor::new()
            .and_then(|mut d| d.decompress(frame, size))
            .map_err(|_| DecodeError::Frame)?,
        (_, None) => return Err(DecodeError::MissingDictionary),
        (_, Some(dict)) => zstd::bulk::Decompressor::with_prepared_dictionary(dict)
            .and_then(|mut d| d.decompress(frame, size))
            .map_err(|_| DecodeError::Frame)?,
    };
    if bytes.len() != size {
        return Err(DecodeError::Frame);
    }
    String::from_utf8(bytes).map_err(|_| DecodeError::NotText)
}

fn user_error(e: DecodeError) -> rusqlite::Error {
    rusqlite::Error::UserFunctionError(Box::new(e))
}

pub(super) fn register(conn: &Connection) -> rusqlite::Result<()> {
    let flags = FunctionFlags::SQLITE_UTF8
        | FunctionFlags::SQLITE_DETERMINISTIC
        | FunctionFlags::SQLITE_INNOCUOUS;
    let state: Arc<Mutex<UnpackState>> = Arc::new(Mutex::new(UnpackState::default()));
    let miss_state = Arc::clone(&state);
    // Cache residency changes across rows, so this UDF cannot be deterministic.
    conn.create_scalar_function(
        "lore_dict_miss",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_INNOCUOUS,
        move |ctx: &Context<'_>| {
            Ok(match ctx.get_raw(0) {
                ValueRef::Blob(b) => miss_state
                    .lock()
                    .map_err(|_| user_error(DecodeError::MissingDictionary))?
                    .miss(b)
                    .map(i64::from),
                _ => None,
            })
        },
    )?;
    conn.create_scalar_function("lore_unpack", 2, flags, move |ctx: &Context<'_>| {
        let dict = match ctx.get_raw(1) {
            ValueRef::Blob(d) => Some(d),
            ValueRef::Null => None,
            _ => return Err(user_error(DecodeError::Type)),
        };
        match ctx.get_raw(0) {
            ValueRef::Null => Ok(None),
            ValueRef::Text(t) => std::str::from_utf8(t)
                .map(|s| Some(s.to_owned()))
                .map_err(|_| user_error(DecodeError::NotText)),
            ValueRef::Blob(b) => {
                let mut state = state
                    .lock()
                    .map_err(|_| user_error(DecodeError::MissingDictionary))?;
                state.unpack(b, dict).map(Some).map_err(user_error)
            }
            _ => Err(user_error(DecodeError::Type)),
        }
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_views_refuse_invalid_values() {
        let conn = Connection::open_in_memory().unwrap();
        register(&conn).unwrap();
        for (value, reason) in [
            ("1", "neither text nor a compressed body"),
            ("CAST(X'FF' AS TEXT)", "not UTF-8"),
            ("X'00'", "bad header"),
            ("X'FF0100000000'", "dictionary that is missing"),
            ("X'FF0000000000'", "does not decompress"),
        ] {
            let sql = format!("SELECT lore_unpack({value}, NULL)");
            let error = conn
                .query_row(&sql, [], |row| row.get::<_, String>(0))
                .unwrap_err();
            assert!(error.to_string().contains(reason), "{value}: {error}");
        }
    }
}
