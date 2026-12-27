use super::PostgresJournalStore;
use crate::resume::{self, Row};
use crate::{JournalError, JournalStore, LoadedJournal};
use chaos_ipc::ProcessId;
use chaos_ipc::protocol::{EventMsg, RolloutItem};
use chaos_snitch::tracing;
use std::collections::HashSet;

// Original JSON plus an optional last-write-wins key from journal_resume_delta.
type StateRow = (i64, i64, String, Option<String>);

fn decode(key: &str, end: i64, body: &[u8]) -> Option<Vec<StateRow>> {
    let raw = resume::unpack(key, end, body)?;
    let rows: Vec<StateRow> = serde_json::from_slice(&raw).ok()?;
    (rows.iter().all(|r| (0..end).contains(&r.0)) && rows.windows(2).all(|w| w[0].0 < w[1].0))
        .then_some(rows)
}

fn encode(key: &str, end: i64, rows: &[StateRow]) -> Option<Vec<u8>> {
    let raw = serde_json::to_vec(rows).ok()?;
    resume::pack(key, end, &raw)
}

impl PostgresJournalStore {
    pub(crate) async fn resume(
        &self,
        process: ProcessId,
    ) -> Result<Option<LoadedJournal>, JournalError> {
        let id = process.to_string();
        let (next, checkpoint, end, body): (i64, Option<i64>, Option<i64>, Option<Vec<u8>>) =
            sqlx::query_as(
                "SELECT next_seq, checkpoint, end_seq, body FROM journal_resume_heads h
                 LEFT JOIN journal_resume_state s ON s.process_id=h.process_id AND s.end_seq<=h.checkpoint
                 WHERE h.process_id=$1",
            )
            .bind(&id)
            .fetch_one(&self.pool)
            .await?;
        let Some(base) = checkpoint.filter(|n| *n >= 256 && *n < next) else {
            return Ok(None);
        };
        let Some(record) = self.get_process(&process).await? else {
            return Ok(None);
        };
        let tail = sqlx::query_as::<_, Row>(
            "SELECT seq, recorded_at, payload_json::text FROM journal_entries
             WHERE process_id=$1 AND seq >= $2 AND seq < $3 ORDER BY seq",
        )
        .bind(&id)
        .bind(base)
        .bind(next)
        .fetch_all(&self.pool)
        .await?;
        let tail = resume::entries(&tail)?;
        if tail.len() as i64 != next - base
            || !matches!(
                tail.first().map(|e| &e.item),
                Some(RolloutItem::Compacted(_))
            )
            || tail.iter().enumerate().any(|(i, e)| {
                e.seq != base + i as i64
                    || matches!(
                        e.item,
                        RolloutItem::EventMsg(EventMsg::ProcessRolledBack(_))
                    )
            })
        {
            return Ok(None);
        }
        let key = format!("pg-state-v2:{id}");
        let cache_key = key.clone();
        let (start, mut rows) = tokio::task::spawn_blocking(move || {
            let end = end?;
            decode(&cache_key, end, &body?).map(|rows| (end, rows))
        })
        .await
        .map_err(std::io::Error::other)?
        .unwrap_or_default();
        if start < base {
            let delta = sqlx::query_as::<_, StateRow>(
                "SELECT * FROM journal_resume_delta($1,$2,$3) ORDER BY seq",
            )
            .bind(&id)
            .bind(start)
            .bind(base)
            .fetch_all(&self.pool)
            .await?;
            let replaced: HashSet<_> = delta.iter().filter_map(|r| r.3.as_ref()).collect();
            rows.retain(|r| r.3.as_ref().is_none_or(|k| !replaced.contains(k)));
            rows.extend(delta);
        }
        let (mut items, update) = tokio::task::spawn_blocking(move || {
            let items = rows
                .iter()
                .map(|(seq, time, json, _)| resume::entry(*seq, *time, json.as_bytes()))
                .collect::<Result<Vec<_>, _>>()?;
            let update = if start < base {
                encode(&key, base, &rows)
            } else {
                None
            };
            Ok::<_, JournalError>((items, update))
        })
        .await
        .map_err(std::io::Error::other)??;
        if let Some(body) = update
            && let Err(error) = sqlx::query(
                "INSERT INTO journal_resume_state(process_id,end_seq,body) VALUES ($1,$2,$3)
                 ON CONFLICT(process_id) DO UPDATE SET end_seq=excluded.end_seq,body=excluded.body
                 WHERE journal_resume_state.end_seq <= excluded.end_seq",
            )
            .bind(&id)
            .bind(base)
            .bind(body)
            .execute(&self.pool)
            .await
        {
            tracing::warn!(%error, "could not cache journal resume state");
        }
        items.extend(tail);
        Ok(Some(LoadedJournal {
            process_id: process,
            parent: record.parent,
            items,
            next_seq: next,
        }))
    }
}
