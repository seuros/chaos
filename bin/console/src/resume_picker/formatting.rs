use jiff::Timestamp;

use super::row::Row;

pub(super) fn human_time_ago(ts: Timestamp) -> String {
    let secs = (Timestamp::now().as_second() - ts.as_second()).max(0);
    let (count, unit) = if secs < 60 {
        (secs.max(0), "second")
    } else if secs < 60 * 60 {
        (secs / 60, "minute")
    } else if secs < 60 * 60 * 24 {
        (secs / 3600, "hour")
    } else {
        (secs / (60 * 60 * 24), "day")
    };
    if count == 1 {
        format!("{count} {unit} ago")
    } else {
        format!("{count} {unit}s ago")
    }
}

pub(super) fn format_updated_label(row: &Row) -> String {
    match (row.updated_at, row.created_at) {
        (Some(updated), _) => human_time_ago(updated),
        (None, Some(created)) => human_time_ago(created),
        (None, None) => "-".to_string(),
    }
}

pub(super) fn format_created_label(row: &Row) -> String {
    match row.created_at {
        Some(created) => human_time_ago(created),
        None => "-".to_string(),
    }
}
