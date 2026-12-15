use std::sync::Arc;

use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::Serialize;

use crate::auth::session::SessionState;
use crate::config::AppConfig;
use crate::db;
use crate::db::ai_preferences::UpdateAiPreferences;
use crate::error::AppError;

/// `GET /api/settings/ai` / `PUT /api/settings/ai` response: the personal
/// override plus the server-wide default so the settings UI can prefill the
/// field and show which endpoint is actually in effect.
#[derive(Serialize)]
struct AiSettingsResponse {
    /// Per-user override stored in this mailbox's DB; `null` = use default.
    ollama_url: Option<String>,
    /// Server-wide default from the `AI_API_URL` env var; `null` = unset.
    default_url: Option<String>,
}

fn response_for(prefs: &db::ai_preferences::AiPreferences, config: &AppConfig) -> AiSettingsResponse {
    AiSettingsResponse {
        ollama_url: prefs.ollama_url.clone(),
        default_url: config
            .ai_api_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
    }
}

fn map_update_error(message: String) -> AppError {
    if message.starts_with("Invalid ollama_url:") {
        AppError::BadRequest(message)
    } else {
        AppError::InternalError(message)
    }
}

/// `GET /api/settings/ai`
pub async fn get_ai_settings(
    Extension(session): Extension<SessionState>,
    Extension(config): Extension<Arc<AppConfig>>,
) -> Result<Response, AppError> {
    let conn = db::pool::open_user_db(&config.data_dir, &session.user_hash)
        .map_err(|e| AppError::InternalError(format!("Failed to open database: {e}")))?;

    let prefs = db::ai_preferences::get_preferences(&conn)
        .map_err(AppError::InternalError)?;

    Ok(Json(response_for(&prefs, &config)).into_response())
}

/// `PUT /api/settings/ai`
pub async fn update_ai_settings(
    Extension(session): Extension<SessionState>,
    Extension(config): Extension<Arc<AppConfig>>,
    Json(data): Json<UpdateAiPreferences>,
) -> Result<Response, AppError> {
    let conn = db::pool::open_user_db(&config.data_dir, &session.user_hash)
        .map_err(|e| AppError::InternalError(format!("Failed to open database: {e}")))?;

    let prefs = db::ai_preferences::update_preferences(&conn, &data)
        .map_err(map_update_error)?;

    Ok(Json(response_for(&prefs, &config)).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    fn test_config(data_dir: &str, ai_api_url: Option<&str>) -> Arc<AppConfig> {
        Arc::new(AppConfig {
            host: "127.0.0.1".to_string(),
            port: 3001,
            imap_host: None,
            imap_port: 993,
            smtp_host: None,
            smtp_port: 587,
            tls_enabled: true,
            data_dir: data_dir.to_string(),
            session_timeout_hours: 24,
            static_dir: "nonexistent_static_dir".to_string(),
            environment: "development".to_string(),
            base_path: None,
            serve_static: true,
            cors_origin: None,
            trusted_proxies: None,
            ai_api_url: ai_api_url.map(str::to_string),
            ai_api_key: None,
            ai_model: None,
            sso_shared_secret: None,
        })
    }

    fn test_session() -> SessionState {
        SessionState {
            account_id: "acc-1".to_string(),
            email: "alice@example.com".to_string(),
            password: "password".to_string(),
            user_hash: crate::auth::user_data::hash_email("alice@example.com"),
            imap_host: "imap.example.com".to_string(),
            imap_port: 993,
            imap_tls: true,
            smtp_host: "smtp.example.com".to_string(),
            smtp_port: 587,
            smtp_tls: true,
            last_accessed: std::time::Instant::now(),
            timeout_override: None,
        }
    }

    #[tokio::test]
    async fn test_get_reports_default_without_stored_override() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path().to_str().unwrap(), Some("http://server-default:11434/v1"));
        let session = test_session();

        get_ai_settings(Extension(session.clone()), Extension(config.clone()))
            .await
            .expect("GET should succeed");

        // Fresh user DB: nothing stored yet.
        let conn = db::pool::open_user_db(&config.data_dir, &session.user_hash).unwrap();
        let prefs = db::ai_preferences::get_preferences(&conn).unwrap();
        let response = response_for(&prefs, &config);
        assert_eq!(response.ollama_url, None);
        assert_eq!(
            response.default_url.as_deref(),
            Some("http://server-default:11434/v1")
        );
    }

    #[tokio::test]
    async fn test_get_reflects_stored_override() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path().to_str().unwrap(), Some("http://server-default:11434/v1"));
        let session = test_session();

        let conn = db::pool::open_user_db(&config.data_dir, &session.user_hash).unwrap();
        db::ai_preferences::update_preferences(
            &conn,
            &UpdateAiPreferences {
                ollama_url: Some(Some("http://personal:11434/v1".to_string())),
            },
        )
        .unwrap();
        let prefs = db::ai_preferences::get_preferences(&conn).unwrap();
        drop(conn);

        let response = response_for(&prefs, &config);
        assert_eq!(response.ollama_url.as_deref(), Some("http://personal:11434/v1"));
        assert_eq!(
            response.default_url.as_deref(),
            Some("http://server-default:11434/v1")
        );
    }

    #[tokio::test]
    async fn test_put_invalid_url_returns_bad_request() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path().to_str().unwrap(), None);
        let session = test_session();

        let result = update_ai_settings(
            Extension(session),
            Extension(config),
            Json(serde_json::from_value(json!({"ollama_url": "garbage"})).unwrap()),
        )
        .await;

        match result {
            Err(AppError::BadRequest(message)) => {
                assert!(message.contains("Invalid ollama_url"));
            }
            other => panic!("expected BadRequest, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_put_stores_and_null_resets() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path().to_str().unwrap(), Some("http://default:11434/v1"));
        let session = test_session();

        update_ai_settings(
            Extension(session.clone()),
            Extension(config.clone()),
            Json(serde_json::from_value(json!({"ollama_url": "http://mine:11434/v1"})).unwrap()),
        )
        .await
        .expect("PUT should succeed");

        let conn = db::pool::open_user_db(&config.data_dir, &session.user_hash).unwrap();
        let prefs = db::ai_preferences::get_preferences(&conn).unwrap();
        assert_eq!(prefs.ollama_url.as_deref(), Some("http://mine:11434/v1"));

        update_ai_settings(
            Extension(session.clone()),
            Extension(config.clone()),
            Json(serde_json::from_value(json!({"ollama_url": null})).unwrap()),
        )
        .await
        .expect("reset PUT should succeed");

        let prefs = db::ai_preferences::get_preferences(&conn).unwrap();
        assert_eq!(prefs.ollama_url, None);
    }

    #[test]
    fn test_map_update_error_mapping() {
        assert!(matches!(
            map_update_error("Invalid ollama_url: x".to_string()),
            AppError::BadRequest(_)
        ));
        assert!(matches!(
            map_update_error("boom".to_string()),
            AppError::InternalError(_)
        ));
    }
}
