ALTER TABLE recipes
    ADD COLUMN IF NOT EXISTS source_content_id TEXT,
    ADD COLUMN IF NOT EXISTS normalized_source_url TEXT,
    ADD COLUMN IF NOT EXISTS source_fingerprint TEXT;

CREATE UNIQUE INDEX IF NOT EXISTS idx_recipes_owner_source_content_id_active
    ON recipes (owner_id, source_content_id)
    WHERE source_content_id IS NOT NULL AND status <> 'failed';

CREATE UNIQUE INDEX IF NOT EXISTS idx_recipes_owner_normalized_source_url_active
    ON recipes (owner_id, normalized_source_url)
    WHERE normalized_source_url IS NOT NULL AND status <> 'failed';

CREATE UNIQUE INDEX IF NOT EXISTS idx_recipes_owner_source_fingerprint_active
    ON recipes (owner_id, source_fingerprint)
    WHERE source_fingerprint IS NOT NULL AND status <> 'failed';

CREATE INDEX IF NOT EXISTS idx_recipes_owner_legacy_source_url_active
    ON recipes (owner_id, updated_at DESC, id DESC)
    WHERE normalized_source_url IS NULL AND source_url IS NOT NULL AND status <> 'failed';
