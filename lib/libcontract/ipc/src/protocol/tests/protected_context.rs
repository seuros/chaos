use pretty_assertions::assert_eq;

use crate::protocol::InitialHistory;
use crate::protocol::ProtectedContext;
use crate::protocol::ProtectedContextFile;
use crate::protocol::RolloutItem;
use crate::protocol::SessionMeta;
use crate::protocol::SessionMetaLine;

#[test]
fn meta_round_trips_the_snapshot_and_old_meta_reads_without_one() {
    let snapshot = ProtectedContext {
        files: vec![ProtectedContextFile {
            path: "/abs/soul.md".to_string(),
            text: "soul".to_string(),
        }],
        truncated: false,
    };
    let meta = SessionMeta {
        protected_context: Some(snapshot.clone()),
        ..SessionMeta::default()
    };
    let line = SessionMetaLine { meta, git: None };
    let json = serde_json::to_string(&RolloutItem::SessionMeta(line)).expect("serialize");
    assert!(
        !json.contains("truncated"),
        "false is not serialized: {json}"
    );
    let item: RolloutItem = serde_json::from_str(&json).expect("deserialize");
    let history = InitialHistory::Forked(vec![item]);
    assert_eq!(history.get_protected_context(), Some(snapshot));

    let old = serde_json::to_value(RolloutItem::SessionMeta(SessionMetaLine {
        meta: SessionMeta::default(),
        git: None,
    }))
    .expect("serialize old meta");
    assert!(old.to_string().find("protected_context").is_none());
    let item: RolloutItem = serde_json::from_value(old).expect("old meta still reads");
    assert_eq!(
        InitialHistory::Forked(vec![item]).get_protected_context(),
        None
    );
}
