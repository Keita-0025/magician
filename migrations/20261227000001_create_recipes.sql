CREATE TABLE IF NOT EXISTS recipes (
    id UUID PRIMARY KEY,
    owner_id TEXT NOT NULL,
    title TEXT NOT NULL,
    summary TEXT NOT NULL DEFAULT '',
    servings DOUBLE PRECISION NOT NULL DEFAULT 2.0 CHECK (servings > 0),
    cook_time_minutes INTEGER CHECK (cook_time_minutes IS NULL OR cook_time_minutes >= 0),
    tags TEXT[] NOT NULL DEFAULT '{}',
    ingredients JSONB NOT NULL DEFAULT '[]'::jsonb,
    steps JSONB NOT NULL DEFAULT '[]'::jsonb,
    source_url TEXT,
    source_author TEXT,
    source_message_id TEXT,
    is_generated_recipe BOOLEAN NOT NULL DEFAULT FALSE,
    is_favorite BOOLEAN NOT NULL DEFAULT FALSE,
    memo TEXT NOT NULL DEFAULT '',
    status TEXT NOT NULL DEFAULT 'processing' CHECK (status IN ('processing', 'enriching', 'ready', 'failed')),
    error_message TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_recipes_owner_updated_at
    ON recipes (owner_id, updated_at DESC);

CREATE INDEX IF NOT EXISTS idx_recipes_owner_status
    ON recipes (owner_id, status);

CREATE INDEX IF NOT EXISTS idx_recipes_owner_favorite
    ON recipes (owner_id, is_favorite);

CREATE INDEX IF NOT EXISTS idx_recipes_tags_gin
    ON recipes USING GIN (tags);

CREATE UNIQUE INDEX IF NOT EXISTS idx_recipes_owner_source_mid
    ON recipes (owner_id, source_message_id)
    WHERE source_message_id IS NOT NULL;
