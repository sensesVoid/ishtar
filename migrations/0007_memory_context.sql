-- MEM-03: per-message memory provenance. `messages.metadata` carries
-- `memory_retrieval_id` (link to memory_retrievals) on successful recall or
-- `memory = "unavailable"` when recall could not run; see
-- crates/ishtar-core/src/services/memory_context.rs.
ALTER TABLE messages ADD COLUMN metadata JSONB NOT NULL DEFAULT '{}'::jsonb;

CREATE INDEX memory_retrievals_task_idx ON memory_retrievals(task_id, created_at DESC);
