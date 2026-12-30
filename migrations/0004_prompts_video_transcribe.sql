-- Replaces punctuate with video-transcribe in the prompt set, keeping existing overrides and domain requirements.
CREATE TABLE prompts_new (
    name      TEXT NOT NULL CHECK (name IN ('video-transcribe', 'note-video', 'note-arxiv', 'note-images', 'translate')),
    domain_id INTEGER REFERENCES domains (id) ON DELETE CASCADE,
    text      TEXT NOT NULL,
    updated   TEXT NOT NULL
) STRICT;

INSERT INTO prompts_new (name, domain_id, text, updated)
SELECT name, domain_id, text, updated FROM prompts WHERE name != 'punctuate';

DROP TABLE prompts;
ALTER TABLE prompts_new RENAME TO prompts;
CREATE UNIQUE INDEX prompts_once ON prompts (ifnull(domain_id, 0), name);
