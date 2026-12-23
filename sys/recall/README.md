# Recall

**Persistent memory. Local retrieval. Accountable use.**

A PostgreSQL-native memory engine embedded in ChaOS—not a prompt dump or a
vector-search sidecar.

- **Hybrid retrieval:** concurrent semantic + lexical branches through `mcp_host::bt`,
  RRF fusion, scoped deduplication, deadlines, cancellation, and degraded results.
- **Isolation by identity:** project/session namespaces; shared globals only
  when requested.
- **Receipt-gated reinforcement:** expiring session/runtime/scope/revision-bound
  receipts; atomic, capped updates, once per receipt/document. Exposure is not use.
- **Authority stays with the caller:** opt-in previews arrive as untrusted data.
  Source opening is permission-checked and race-safe.
- **Local inference:** lazy, process-shared Model2Vec with fingerprint-pinned
  artifacts. PostgreSQL/pgvector only. No silent SQLite fallback.

A cached model loads in the background when a session starts. Otherwise the first activation starts a
single background preparation attempt and asks the caller to retry. Use the read-only `chaos://recall` resource to check the
pinned embedding model's verified cache, runtime readiness, and last error.
When it reports `ready`, retry `enable_tools` for `recall`. Switching the
session's chat model does not change Recall's embedding model.
Background downloads require session-level network access; a turn-only grant
does not authorize a download that can outlive the turn.

If Recall is needed in a network-disabled session and the cache is missing, run
`chaos recall prefetch` as the same user with the same `CHAOS_HOME` from a
network-enabled terminal. It verifies or fills the pinned snapshot under
`$CHAOS_HOME/models/recall/snapshots/<revision>` without connecting to PostgreSQL
or changing session permissions. It honors the bootstrap `egress_url` and
`CHAOS_EGRESS_URL`. For an air-gapped host, copy the snapshot directory from an
online host running the same version and use `chaos recall prefetch --offline`
to verify it without network access.

`recall_store → recall_search → recall_open → recall_use` · `recall_delete`

Relevance leads; charge breaks ties; scope/ID makes ordering deterministic.
UTC `created_at` survives upserts; `updated_at` follows content changes;
`last_used_at` follows newly applied use. Reads and replays never advance them.

Built on PostgreSQL’s battle-tested durability, transactions, and tooling—not
another hand-rolled storage engine. One shared foundation for the whole ecosystem.

No passive conversation ingestion. A model change needs an explicit reindex
(`PgRecallStore::reindex`; operators run `recall_reindex` on `chaos serve`).

Let the host own identity, journals, and consolidation. Let the kernel own recall.

[API](src/lib.rs) · [Runtime](../kern/kern/src/recall.rs) ·
[Native tools](../kern/kern/src/tools/handlers/recall.rs)
