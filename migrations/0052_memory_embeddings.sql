-- ADR-0044: vector index for semantic / hybrid memory retrieval.
--
-- One row per (memory row, embedding model). Vectors are stored as packed
-- little-endian f32, already L2-normalized, so cosine similarity is a plain
-- dot product at query time. The model id is part of the primary key because
-- vectors from different models (or dimensions) are not comparable: switching
-- models never has to delete old rows, and a query can only ever see the
-- vectors of the model it embeds with.
--
-- content_hash guards against a stale vector surviving an edit: the read path
-- compares it with the current content and treats a mismatch as "no vector".
-- Append-only migrations: never edit shipped files.

CREATE TABLE memory_embeddings (
    memory_id    TEXT NOT NULL,
    model_id     TEXT NOT NULL,
    dim          INTEGER NOT NULL,
    vec          BLOB NOT NULL,
    content_hash TEXT NOT NULL,
    created_at   INTEGER NOT NULL,
    PRIMARY KEY (memory_id, model_id)
);

CREATE INDEX idx_memory_embeddings_model ON memory_embeddings(model_id);
