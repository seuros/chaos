//! Shared cache envelope and lossless SQLite prefix pages. PostgreSQL stores
//! a sparse projection in the same bounded, checksummed envelope.
use crate::store::timestamp_from_epoch_seconds;
use crate::{JournalEntry, JournalError};
use sha2::{Digest, Sha256};

pub(crate) const PAGE: usize = 256;
const LIMIT: usize = 32 * 1024 * 1024;
pub(crate) type Row = (i64, i64, String);
pub(crate) type Page = (i64, i64, Vec<u8>);
pub(crate) const UPSERT: &str = "INSERT INTO journal_resume_pages
    (process_id, first_seq, end_seq, body) VALUES ($1, $2, $3, $4)
    ON CONFLICT(process_id, first_seq) DO UPDATE SET end_seq = excluded.end_seq, body = excluded.body";

fn digest(id: &str, start: i64, body: &[u8]) -> [u8; 32] {
    Sha256::new()
        .chain_update(b"journal-v1")
        .chain_update(id)
        .chain_update(start.to_le_bytes())
        .chain_update(body)
        .finalize()
        .into()
}

pub(crate) fn pack(key: &str, cursor: i64, raw: &[u8]) -> Option<Vec<u8>> {
    if raw.len() > LIMIT {
        return None;
    }
    let mut body = zstd::bulk::compress(raw, 1).ok()?;
    body.extend(digest(key, cursor, &body));
    Some(body)
}

pub(crate) fn unpack(key: &str, cursor: i64, body: &[u8]) -> Option<Vec<u8>> {
    let (data, checksum) = body.split_at_checked(body.len().checked_sub(32)?)?;
    if digest(key, cursor, data) != checksum {
        return None;
    }
    zstd::bulk::decompress(data, LIMIT).ok()
}

pub(crate) fn encode(id: &str, rows: &[Row]) -> Option<Page> {
    if rows.len() != PAGE {
        return None;
    }
    let start = rows[0].0;
    let mut raw = Vec::new();
    for (index, (seq, time, json)) in rows.iter().enumerate() {
        if start.checked_add(index as i64)? != *seq || raw.len() + 12 + json.len() > LIMIT {
            return None;
        }
        raw.extend(time.to_le_bytes());
        raw.extend((json.len() as u32).to_le_bytes());
        raw.extend(json.as_bytes());
    }
    let body = pack(id, start, &raw)?;
    Some((start, start.checked_add(PAGE as i64)?, body))
}

pub(crate) fn entries(rows: &[Row]) -> Result<Vec<JournalEntry>, JournalError> {
    rows.iter()
        .map(|(seq, time, json)| entry(*seq, *time, json.as_bytes()))
        .collect()
}

pub(crate) fn entry(seq: i64, time: i64, json: &[u8]) -> Result<JournalEntry, JournalError> {
    Ok(JournalEntry {
        seq,
        recorded_at: timestamp_from_epoch_seconds(time)?,
        item: serde_json::from_slice(json).map_err(|source| JournalError::Deserialize {
            field: "payload_json",
            source,
        })?,
    })
}

pub(crate) fn decode(id: &str, start: i64, body: &[u8]) -> Option<Vec<JournalEntry>> {
    let raw = unpack(id, start, body)?;
    let mut bytes = raw.as_slice();
    let mut items = Vec::with_capacity(PAGE);
    for index in 0..PAGE {
        let time = i64::from_le_bytes(bytes.split_off(..8)?.try_into().ok()?);
        let size = u32::from_le_bytes(bytes.split_off(..4)?.try_into().ok()?) as usize;
        let json = bytes.split_off(..size)?;
        items.push(entry(start.checked_add(index as i64)?, time, json).ok()?);
    }
    bytes.is_empty().then_some(items)
}

// Stop at the first missing or invalid page. The canonical suffix repairs it.
pub(crate) async fn prefix(id: String, pages: Vec<Page>) -> Vec<JournalEntry> {
    if pages.is_empty() {
        return Vec::new();
    }
    tokio::task::spawn_blocking(move || {
        let mut items = Vec::new();
        for (start, end, body) in pages {
            if start != items.len() as i64 || end != start + PAGE as i64 {
                break;
            }
            let Some(page) = decode(&id, start, &body) else {
                break;
            };
            items.extend(page);
        }
        items
    })
    .await
    .unwrap_or_default()
}

pub(crate) async fn replay(
    id: String,
    mut items: Vec<JournalEntry>,
    rows: Vec<Row>,
) -> Result<(Vec<JournalEntry>, Vec<Page>), JournalError> {
    if rows.is_empty() {
        return Ok((items, Vec::new()));
    }
    tokio::task::spawn_blocking(move || {
        items.reserve(rows.len());
        let mut pages = Vec::new();
        for chunk in rows.chunks(PAGE) {
            if chunk[0].0 == items.len() as i64
                && let Some(page) = encode(&id, chunk)
            {
                pages.push(page);
            }
            for (seq, time, json) in chunk {
                items.push(entry(*seq, *time, json.as_bytes())?);
            }
        }
        Ok((items, pages))
    })
    .await
    .map_err(std::io::Error::other)?
}
