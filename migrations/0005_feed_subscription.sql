ALTER TABLE collections ADD COLUMN feed_auto INTEGER NOT NULL DEFAULT 0 CHECK (feed_auto IN (0, 1));
ALTER TABLE collections ADD COLUMN feed_translate TEXT NOT NULL DEFAULT 'auto' CHECK (feed_translate IN ('auto', 'off'));
ALTER TABLE collections ADD COLUMN feed_checked TEXT;
ALTER TABLE collections ADD COLUMN feed_error TEXT;
ALTER TABLE collections ADD COLUMN feed_baseline TEXT;
