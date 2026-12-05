-- ADR-0043 P2: three-tier memory + bitemporal validity.
--
-- layer: working | episodic | semantic. Default episodic so existing rows
-- keep behaving as before; user-profile facts are promoted to semantic by
-- the service layer.
-- valid_from / valid_to: bitemporal window. Invalidation writes valid_to and
-- never deletes, so "what was true at time T" stays answerable; recall only
-- returns currently-valid rows.
ALTER TABLE memory_entries ADD COLUMN layer TEXT NOT NULL DEFAULT 'episodic';
ALTER TABLE memory_entries ADD COLUMN valid_from INTEGER NOT NULL DEFAULT 0;
ALTER TABLE memory_entries ADD COLUMN valid_to INTEGER;

-- Legacy rows have no known start; their creation time is the best estimate.
UPDATE memory_entries SET valid_from = created_at WHERE valid_from = 0;

CREATE INDEX IF NOT EXISTS idx_memory_layer_valid
    ON memory_entries(layer, valid_to);
