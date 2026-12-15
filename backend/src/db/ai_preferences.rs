use rusqlite::Connection;
use serde::{Deserialize, Deserializer, Serialize};

/// Per-user AI assistant settings. Each account (mailbox) has its own SQLite
/// DB under `DATA_DIR/{email_hash}/`, so these preferences are personal per
/// mailbox — the server-wide `AI_API_URL` stays only as the fallback default.
#[derive(Debug, Clone, Serialize)]
pub struct AiPreferences {
    /// OpenAI-compatible base URL override (e.g. "http://host:11434/v1").
    /// `None` = use the server-wide default from the `AI_API_URL` env var.
    pub ollama_url: Option<String>,
    pub updated_at: String,
}

#[derive(Debug, Deserialize)]
pub struct UpdateAiPreferences {
    /// Field omitted = no change; `null` (or an empty string) = reset to the
    /// server default; a string = per-user override.
    #[serde(default, deserialize_with = "deserialize_ollama_url_field")]
    pub ollama_url: Option<Option<String>>,
}

fn deserialize_ollama_url_field<'de, D>(
    deserializer: D,
) -> Result<Option<Option<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<String>::deserialize(deserializer)?;
    Ok(Some(value))
}

/// Retrieve the singleton AI preferences row.
/// Returns the defaults (no override) if the row does not yet exist.
pub fn get_preferences(conn: &Connection) -> Result<AiPreferences, String> {
    let result = conn.query_row(
        "SELECT ollama_url, updated_at FROM ai_preferences WHERE id = 1",
        [],
        |row| {
            Ok(AiPreferences {
                ollama_url: row.get(0)?,
                updated_at: row.get(1)?,
            })
        },
    );

    match result {
        Ok(prefs) => Ok(prefs),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(AiPreferences {
            ollama_url: None,
            updated_at: String::new(),
        }),
        Err(e) => Err(format!("Failed to get AI preferences: {e}")),
    }
}

/// Validates a user-supplied Ollama URL: a trimmed, whitespace-free
/// `http://` or `https://` base URL. An empty value resets to the default.
fn normalize_ollama_url(value: &str) -> Result<Option<String>, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://"))
        || trimmed.chars().any(char::is_whitespace)
    {
        return Err(format!("Invalid ollama_url: {trimmed}"));
    }
    Ok(Some(trimmed.to_string()))
}

/// Update the singleton AI preferences row. Returns the updated preferences.
pub fn update_preferences(
    conn: &Connection,
    data: &UpdateAiPreferences,
) -> Result<AiPreferences, String> {
    // Ensure the row exists.
    conn.execute(
        "INSERT OR IGNORE INTO ai_preferences (id) VALUES (1)",
        [],
    )
    .map_err(|e| format!("Failed to ensure AI preferences row: {e}"))?;

    let Some(field) = &data.ollama_url else {
        // Field omitted: nothing to change.
        return get_preferences(conn);
    };

    let normalized = match field {
        Some(value) => normalize_ollama_url(value)?,
        None => None,
    };

    conn.execute(
        "UPDATE ai_preferences SET ollama_url = ?1, updated_at = datetime('now') WHERE id = 1",
        [normalized],
    )
    .map_err(|e| format!("Failed to update AI preferences: {e}"))?;

    get_preferences(conn)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::pool::open_test_db;

    fn update(value: Option<Option<String>>) -> UpdateAiPreferences {
        UpdateAiPreferences {
            ollama_url: value,
        }
    }

    #[test]
    fn test_get_default_preferences() {
        let conn = open_test_db();
        let prefs = get_preferences(&conn).unwrap();
        assert_eq!(prefs.ollama_url, None);
    }

    #[test]
    fn test_update_ollama_url() {
        let conn = open_test_db();
        let prefs = update_preferences(
            &conn,
            &update(Some(Some("http://192.168.2.50:11434/v1".to_string()))),
        )
        .unwrap();
        assert_eq!(
            prefs.ollama_url.as_deref(),
            Some("http://192.168.2.50:11434/v1")
        );
    }

    #[test]
    fn test_update_trims_whitespace() {
        let conn = open_test_db();
        let prefs = update_preferences(
            &conn,
            &update(Some(Some("  http://host:11434/v1  ".to_string()))),
        )
        .unwrap();
        assert_eq!(prefs.ollama_url.as_deref(), Some("http://host:11434/v1"));
    }

    #[test]
    fn test_update_null_clears_to_default() {
        let conn = open_test_db();
        update_preferences(
            &conn,
            &update(Some(Some("http://host:11434/v1".to_string()))),
        )
        .unwrap();
        let prefs = update_preferences(&conn, &update(Some(None))).unwrap();
        assert_eq!(prefs.ollama_url, None);
    }

    #[test]
    fn test_update_empty_string_clears_to_default() {
        let conn = open_test_db();
        update_preferences(
            &conn,
            &update(Some(Some("http://host:11434/v1".to_string()))),
        )
        .unwrap();
        let prefs = update_preferences(&conn, &update(Some(Some("   ".to_string())))).unwrap();
        assert_eq!(prefs.ollama_url, None);
    }

    #[test]
    fn test_update_omitted_keeps_existing_value() {
        let conn = open_test_db();
        update_preferences(
            &conn,
            &update(Some(Some("http://host:11434/v1".to_string()))),
        )
        .unwrap();
        let prefs = update_preferences(&conn, &update(None)).unwrap();
        assert_eq!(prefs.ollama_url.as_deref(), Some("http://host:11434/v1"));
    }

    #[test]
    fn test_invalid_urls_rejected() {
        let conn = open_test_db();
        for invalid in [
            "ftp://host:11434/v1",
            "192.168.2.50:11434",
            "not a url",
            "http://host:11434/v1 extra",
        ] {
            let result = update_preferences(
                &conn,
                &update(Some(Some(invalid.to_string()))),
            );
            assert!(result.is_err(), "value {invalid:?} should be rejected");
            assert!(result.unwrap_err().contains("Invalid ollama_url"));
        }
        // The rejected update must not have changed the stored value.
        let prefs = get_preferences(&conn).unwrap();
        assert_eq!(prefs.ollama_url, None);
    }

    #[test]
    fn test_https_accepted() {
        let conn = open_test_db();
        let prefs = update_preferences(
            &conn,
            &update(Some(Some("https://ai.example.com/v1".to_string()))),
        )
        .unwrap();
        assert_eq!(prefs.ollama_url.as_deref(), Some("https://ai.example.com/v1"));
    }
}
