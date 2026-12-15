CREATE TABLE IF NOT EXISTS ai_preferences (
    id INTEGER PRIMARY KEY DEFAULT 1 CHECK (id = 1),
    ollama_url TEXT,
    updated_at TEXT NOT NULL DEFAULT (datetime('now'))
);
