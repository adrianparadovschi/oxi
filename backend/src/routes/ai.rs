use std::sync::Arc;
use std::time::Duration;

use axum::extract::Extension;
use axum::Json;
use serde::{Deserialize, Serialize};

use crate::auth::session::SessionState;
use crate::config::AppConfig;
use crate::db;
use crate::error::AppError;

/// Maximum number of characters of the original email sent to the model.
const MAX_ORIGINAL_CHARS: usize = 8000;

/// Timeout for the AI API call.
const AI_TIMEOUT: Duration = Duration::from_secs(120);

/// The reply styles offered by the assistant, in order.
const STYLES: [(&str, &str); 3] = [
    ("Concis", "1-2 propoziții scurte, la esență"),
    (
        "Standard",
        "2-4 propoziții, politicoase și clare, care confirm sau răspund punctual",
    ),
    (
        "Detaliat",
        "4-7 propoziții, mai elaborate, care reiau detalii concrete din email (subiect, context)",
    ),
];

/// Maps a language code to the instruction telling the model which language to
/// write the reply in. `"auto"` (or any unknown value) means "same as email".
fn language_instruction(language: &str) -> &'static str {
    match language.trim() {
        "en" => "Scrie răspunsul exclusiv în limba engleză.",
        "ro" => "Scrie răspunsul exclusiv în limba română.",
        "zh" => "Scrie răspunsul exclusiv în limba chineză (simplă).",
        "fr" => "Scrie răspunsul exclusiv în limba franceză.",
        "de" => "Scrie răspunsul exclusiv în limba germană.",
        "es" => "Scrie răspunsul exclusiv în limba spaniolă.",
        "it" => "Scrie răspunsul exclusiv în limba italiană.",
        _ => "Scrie răspunsul în aceeași limbă ca emailul primit.",
    }
}

/// Builds the system prompt for the given target language.
fn build_system_prompt(language: &str) -> String {
    // Kept in a variable so its braces aren't treated as format! placeholders.
    let json_example = r#"{"replies": ["text 1", "text 2", "text 3"]}"#;
    format!(
        "Redactezi răspunsuri la emailuri în numele utilizatorului. {} \
Tonul este firesc, politicos și concis. \
Formatul: începe cu o formulă de adresare (salutul) scrisă pe rândul întâi, singură; apoi lasă un rând gol și abia apoi scrie corpul mesajului. \
Nu inventa fapte, sume, date sau angajamente care nu apar în email. \
Nu include subiectul, citarea mesajului original sau explicații și nu folosi markdown. \
Răspunde EXCLUSIV cu un obiect JSON valid de forma {}, cu exact câte variante sunt cerute, în ordinea cerută. \
Fiecare variantă este un element SEPARET al array-ului replies; nu le concatena și nu le îngloba într-un singur element sau rând.",
        language_instruction(language),
        json_example
    )
}

#[derive(Debug, Deserialize)]
pub struct ReplySuggestionsRequest {
    /// Plain-text content of the email being replied to.
    pub original_text: String,
    #[serde(default)]
    pub subject: String,
    #[serde(default)]
    pub sender: String,
    /// Optional user guidance for the reply (e.g. "acceptă propunerea").
    #[serde(default)]
    pub instruction: Option<String>,
    /// Target language code: "auto", "en", "ro", "zh", "fr", "de", "es", "it".
    /// Defaults to "auto" (same language as the email).
    #[serde(default)]
    pub language: Option<String>,
    /// Full name of the account holder. When provided, it is appended as a
    /// separate last line to every generated reply variant.
    #[serde(default)]
    pub sender_name: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Suggestion {
    pub label: String,
    pub text: String,
}

#[derive(Debug, Serialize)]
pub struct ReplySuggestionsResponse {
    pub suggestions: Vec<Suggestion>,
}

/// Resolves the OpenAI-compatible base URL for one request: the personal
/// per-mailbox override from Settings → Response AI (stored in the user's own
/// SQLite DB) wins; the server-wide `AI_API_URL` env var is the fallback.
/// A broken user DB never disables the assistant — it falls back to the
/// default (with a warning).
fn resolve_api_url(session: &SessionState, config: &AppConfig) -> Option<String> {
    match db::pool::open_user_db(&config.data_dir, &session.user_hash) {
        Ok(conn) => match db::ai_preferences::get_preferences(&conn) {
            Ok(prefs) => {
                let url = prefs
                    .ollama_url
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                if url.is_some() {
                    return url;
                }
            }
            Err(e) => tracing::warn!(
                error = %e,
                "could not read per-user AI preferences; using the server default"
            ),
        },
        Err(e) => tracing::warn!(
            error = %e,
            "could not open the user database for AI preferences; using the server default"
        ),
    }
    config
        .ai_api_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Maximum number of attempts to get a parseable AI response before giving up.
/// A generation that leaks thinking text or gets cut mid-JSON is retried once:
/// a second roll fixes it far more often than the user re-clicking the button.
const AI_MAX_ATTEMPTS: usize = 2;

/// One chat-completions call; returns the raw assistant content string.
async fn fetch_ai_content(
    client: &reqwest::Client,
    api_url: &str,
    api_key: Option<&str>,
    body: &serde_json::Value,
) -> Result<String, AppError> {
    let mut request = client
        .post(format!("{}/chat/completions", api_url.trim_end_matches('/')))
        .json(body);
    if let Some(key) = api_key.map(str::trim).filter(|s| !s.is_empty()) {
        request = request.bearer_auth(key);
    }

    let response = request
        .send()
        .await
        .map_err(|e| AppError::ServiceUnavailable(format!("AI request failed: {e}")))?;

    if !response.status().is_success() {
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        tracing::warn!(error = %text, status = %status, "AI API returned an error");
        return Err(AppError::ServiceUnavailable(format!(
            "AI API a returnat o eroare ({status})"
        )));
    }

    let data: serde_json::Value = response
        .json()
        .await
        .map_err(|e| AppError::InternalError(format!("Invalid AI response: {e}")))?;

    Ok(data
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string())
}

/// A "reply" that is still raw JSON (or a markdown-fenced blob) is a parse
/// failure, not a suggestion — the handler uses this to trigger the retry
/// instead of showing JSON to the user.
fn looks_like_raw_json(text: &str) -> bool {
    let t = text.trim_start();
    t.starts_with('{')
        || (t.starts_with('[') && (t.contains("\":") || t.contains("\"]")))
        || t.contains("\"replies\"")
        || t.contains("```")
}

/// Salvages the fully closed reply strings from a JSON object that was cut
/// mid-generation (`{"replies": ["unu", "doi", "tr` when max_tokens hit).
/// The incomplete tail is dropped; escapes are unescaped minimally.
fn recover_strings_from_truncated_json(raw: &str) -> Vec<String> {
    const KEY: &str = "\"replies\"";
    let Some(key_pos) = raw.find(KEY) else {
        return vec![];
    };
    let after_key = &raw[key_pos + KEY.len()..];
    let Some(open_rel) = after_key.find('[') else {
        return vec![];
    };
    let chars: Vec<char> = after_key[open_rel + 1..].chars().collect();

    let mut out: Vec<String> = vec![];
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == ']' {
            break; // the array ended cleanly
        }
        if chars[i] != '"' {
            i += 1; // skip to the next string start
            continue;
        }
        i += 1; // consume the opening quote
        let mut s = String::new();
        let mut closed = false;
        while i < chars.len() {
            match chars[i] {
                '\\' if i + 1 < chars.len() => {
                    match chars[i + 1] {
                        'n' => s.push('\n'),
                        't' => s.push('\t'),
                        'r' => s.push('\r'),
                        c => s.push(c),
                    }
                    i += 2;
                }
                '"' => {
                    i += 1;
                    closed = true;
                    break;
                }
                c => {
                    s.push(c);
                    i += 1;
                }
            }
        }
        if closed && !s.trim().is_empty() {
            out.push(s.trim().to_string());
        } else {
            break; // truncated mid-string: nothing more to salvage
        }
    }
    out
}

/// Handler for `POST /api/ai/reply-suggestions`.
///
/// Calls an OpenAI-compatible chat-completions endpoint — the URL configured
/// per mailbox in Settings → Response AI, falling back to the `AI_API_URL`
/// env var — with `AI_API_KEY` and `AI_MODEL`, and returns several reply
/// variants for the email being replied to.
pub async fn reply_suggestions_handler(
    Extension(session): Extension<SessionState>,
    Extension(config): Extension<Arc<AppConfig>>,
    Json(req): Json<ReplySuggestionsRequest>,
) -> Result<Json<ReplySuggestionsResponse>, AppError> {
    let api_url = resolve_api_url(&session, &config).ok_or_else(|| {
        AppError::ServiceUnavailable("Asistentul AI nu este configurat".to_string())
    })?;
    let model = config
        .ai_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            AppError::ServiceUnavailable("Asistentul AI nu este configurat".to_string())
        })?;

    let original = req.original_text.trim();
    if original.is_empty() {
        return Err(AppError::BadRequest(
            "Conținutul emailului căruia îi se răspunde este necesar".to_string(),
        ));
    }
    let original: String = original.chars().take(MAX_ORIGINAL_CHARS).collect();

    let user_prompt = build_user_prompt(
        &req.sender,
        &req.subject,
        &original,
        req.instruction.as_deref(),
    );

    let body = serde_json::json!({
        "model": model,
        "messages": [
            {
                "role": "system",
                "content": build_system_prompt(req.language.as_deref().unwrap_or("auto")),
            },
            {"role": "user", "content": user_prompt},
        ],
        "temperature": 0.5,
        "stream": false,
        "max_tokens": 4096,
        // Disable chain-of-thought so thinking models (e.g. Qwen3 on Ollama)
        // return the reply quickly instead of burning the token budget on
        // internal reasoning. Endpoints that don't know this field ignore it.
        "reasoning_effort": "none",
        // Grammar-constrained decoding where supported (Ollama): the output
        // is always structurally valid JSON, which kills most malformed
        // responses before parsing. Endpoints that don't know this field
        // ignore it.
        "format": "json",
    });

    let client = reqwest::Client::builder()
        .timeout(AI_TIMEOUT)
        .build()
        .map_err(|e| AppError::InternalError(format!("Failed to build HTTP client: {e}")))?;

    let mut replies: Vec<String> = Vec::new();
    for attempt in 1..=AI_MAX_ATTEMPTS {
        match fetch_ai_content(&client, &api_url, config.ai_api_key.as_deref(), &body).await {
            Ok(raw) => {
                let parsed = parse_replies(&strip_thinking(&raw), STYLES.len());
                let clean: Vec<String> = parsed
                    .into_iter()
                    .filter(|r| !looks_like_raw_json(r))
                    .collect();
                if !clean.is_empty() {
                    replies = clean;
                    break;
                }
                tracing::warn!(
                    attempt,
                    "AI output yielded no usable reply variants — retrying"
                );
            }
            // Network/HTTP errors surface immediately; only unparseable
            // generations are retried.
            Err(e) => return Err(e),
        }
    }

    if replies.is_empty() {
        return Err(AppError::ServiceUnavailable(format!(
            "Modelul nu a returnat variante lizibile de răspuns ({} tentări)",
            AI_MAX_ATTEMPTS
        )));
    }

    // Append the account holder's name as a separate last line to each variant.
    if let Some(name) = req
        .sender_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        for reply in replies.iter_mut() {
            *reply = format!("{}\n\n{}", reply.trim_end(), name);
        }
    }

    let suggestions = replies
        .into_iter()
        .enumerate()
        .map(|(i, text)| Suggestion {
            label: STYLES
                .get(i)
                .map(|(label, _)| label.to_string())
                .unwrap_or_else(|| "Variantă".to_string()),
            text,
        })
        .collect();

    Ok(Json(ReplySuggestionsResponse { suggestions }))
}

/// Builds the user prompt describing the email and the requested variants.
fn build_user_prompt(
    sender: &str,
    subject: &str,
    original: &str,
    instruction: Option<&str>,
) -> String {
    let styles: String = STYLES
        .iter()
        .enumerate()
        .map(|(i, (label, desc))| format!("{}. {label}: {desc}", i + 1))
        .collect::<Vec<_>>()
        .join("\n");

    let mut prompt = format!(
        "Email primit de la: {}\nSubiect: {}\n\nConținut:\n{}\n\nScrie {} variante de răspuns:\n{}",
        if sender.trim().is_empty() {
            "necunoscut"
        } else {
            sender.trim()
        },
        if subject.trim().is_empty() {
            "(fără subiect)"
        } else {
            subject.trim()
        },
        original,
        STYLES.len(),
        styles,
    );

    if let Some(instr) = instruction.map(str::trim).filter(|s| !s.is_empty()) {
        let instr: String = instr.chars().take(1000).collect();
        prompt.push_str(&format!(
            "\n\nIndicații ale utilizatorului pentru răspuns: {instr}"
        ));
    }

    prompt
}

/// Extracts trimmed, non-empty strings from a JSON value that is an array of strings.
fn extract_string_array(value: &serde_json::Value) -> Vec<String> {
    value
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// Finds the first JSON object in `raw` and returns the string array stored under
/// its `replies` key, or under the first key that holds a string array.
fn json_object_replies(raw: &str) -> Vec<String> {
    let (Some(start), Some(end)) = (raw.find('{'), raw.rfind('}')) else {
        return vec![];
    };
    if end <= start {
        return vec![];
    }
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&raw[start..=end]) else {
        return vec![];
    };
    if let Some(arr) = parsed.get("replies").map(extract_string_array) {
        if !arr.is_empty() {
            return arr;
        }
    }
    parsed
        .as_object()
        .and_then(|obj| {
            obj.values().find_map(|v| {
                let arr = extract_string_array(v);
                if arr.is_empty() {
                    None
                } else {
                    Some(arr)
                }
            })
        })
        .unwrap_or_default()
}

/// Parses `raw` as a top-level JSON array of strings, if possible.
fn json_top_level_array(raw: &str) -> Vec<String> {
    let (Some(start), Some(end)) = (raw.find('['), raw.rfind(']')) else {
        return vec![];
    };
    if end <= start {
        return vec![];
    }
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&raw[start..=end]) else {
        return vec![];
    };
    extract_string_array(&parsed)
}

/// Splits text on one-or-more blank lines, trimming and dropping empty parts.
fn split_on_blank_lines(text: &str) -> Vec<String> {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(r"\n[ \t]*\n").expect("valid blank-line regex")
    });
    re.split(text)
        .map(|part| part.trim().to_string())
        .filter(|part| !part.is_empty())
        .collect()
}

/// Parses the model output into a list of reply variants.
///
/// The model is asked for a JSON object `{"replies": [...]}`, but models
/// occasionally deviate: they may return a top-level array, plain text, or merge
/// all variants into a single string. We try, in order:
/// 1. a JSON object with a `replies` (or any string-array) field;
/// 2. a top-level JSON array of strings;
/// 3. salvaging the closed strings of a JSON object cut mid-generation;
/// 4. splitting on blank lines to recover merged variants;
/// 5. finally, the whole text as a single reply.
/// Whichever yields at least `count` variants wins.
fn parse_replies(raw: &str, count: usize) -> Vec<String> {
    let mut candidates = json_object_replies(raw);
    if candidates.is_empty() {
        candidates = json_top_level_array(raw);
    }

    // Already enough distinct variants? Use them.
    if candidates.len() >= count {
        return candidates.into_iter().take(count).collect();
    }

    // Complete but fewer variants than requested: keep them as they are —
    // splitting them would shatter whole replies.
    if candidates.len() >= 2 {
        return candidates;
    }

    // No complete JSON: the generation may have been cut mid-object by
    // max_tokens — salvage the closed strings before anything else.
    if candidates.is_empty() {
        let salvaged = recover_strings_from_truncated_json(raw);
        if !salvaged.is_empty() {
            return salvaged;
        }
    }

    // Otherwise the model likely merged the variants; try to split them back out.
    let source: Vec<String> = if candidates.is_empty() {
        vec![raw.trim().to_string()]
    } else {
        candidates
    };
    let mut recovered: Vec<String> = Vec::new();
    for chunk in source {
        if chunk.trim().is_empty() {
            continue;
        }
        let parts = split_on_blank_lines(&chunk);
        if parts.len() > 1 {
            recovered.extend(parts);
        } else {
            recovered.push(chunk.trim().to_string());
        }
    }

    recovered
}

/// Strips `` … `` thinking blocks that some models emit. An UNCLOSED
/// `<think>` means the generation was truncated mid-reasoning — everything
/// from that tag on is incomplete and gets dropped with it.
fn strip_thinking(text: &str) -> String {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(r"(?s)<think>.*?</think>").expect("valid thinking regex")
    });
    let stripped = re.replace_all(text, "");
    if let Some(pos) = stripped.find("<think>") {
        return stripped[..pos].trim().to_string();
    }
    stripped.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_replies_extracts_json_array() {
        let raw = r#"Sure! {"replies": ["Variantă unu", "Variantă doi", "Variantă trei"]} Gata."#;
        let replies = parse_replies(raw, 3);
        assert_eq!(replies.len(), 3);
        assert_eq!(replies[0], "Variantă unu");
        assert_eq!(replies[2], "Variantă trei");
    }

    #[test]
    fn parse_replies_limits_to_count() {
        let raw = r#"{"replies": ["a", "b", "c", "d"]}"#;
        let replies = parse_replies(raw, 3);
        assert_eq!(replies.len(), 3);
    }

    #[test]
    fn parse_replies_falls_back_to_plain_text() {
        let raw = "Doar un singur răspuns text.";
        let replies = parse_replies(raw, 3);
        assert_eq!(replies, vec!["Doar un singur răspuns text."]);
    }

    #[test]
    fn parse_replies_returns_empty_for_blank() {
        assert!(parse_replies("   ", 3).is_empty());
    }

    #[test]
    fn parse_replies_handles_top_level_array() {
        let raw = r#"["Varianta unu", "Varianta doi", "Varianta trei"]"#;
        let replies = parse_replies(raw, 3);
        assert_eq!(replies.len(), 3);
        assert_eq!(replies[0], "Varianta unu");
    }

    #[test]
    fn parse_replies_splits_merged_variants_on_blank_lines() {
        // The model collapsed everything into a single JSON element; recover it.
        let raw = r#"{"replies": ["Varianta unu.\n\nVarianta doi.\n\nVarianta trei."]}"#;
        let replies = parse_replies(raw, 3);
        assert_eq!(replies.len(), 3);
        assert_eq!(replies[0], "Varianta unu.");
        assert_eq!(replies[2], "Varianta trei.");
    }

    #[test]
    fn parse_replies_splits_plain_text_on_blank_lines() {
        let raw = "Varianta unu.\n\nVarianta doi.\n\nVarianta trei.";
        let replies = parse_replies(raw, 3);
        assert_eq!(replies.len(), 3);
        assert_eq!(replies[1], "Varianta doi.");
    }

    #[test]
    fn strip_thinking_removes_blocks() {
        let raw = "<think>gândesc...</think>Răspuns final.";
        assert_eq!(strip_thinking(raw), "Răspuns final.");
    }

    #[test]
    fn build_user_prompt_includes_sender_subject_and_styles() {
        let prompt = build_user_prompt("ana@example.com", "Ședință", "Text email.", None);
        assert!(prompt.contains("ana@example.com"));
        assert!(prompt.contains("Ședință"));
        assert!(prompt.contains("Text email."));
        assert!(prompt.contains("Concis"));
        assert!(prompt.contains("Detaliat"));
    }

    #[test]
    fn build_system_prompt_sets_language_and_greeting_format() {
        // A specific language is injected into the prompt.
        let en = build_system_prompt("en");
        assert!(en.contains("engleză"));
        // The greeting-on-its-own-line format is requested.
        assert!(en.contains("rândul întâi, singură"));
        // "auto" (and unknown codes) fall back to "same language as the email".
        let auto = build_system_prompt("auto");
        assert!(auto.contains("aceeași limbă ca emailul primit"));
        assert!(!auto.contains("engleză"));
    }

    /// Starts a minimal mock OpenAI-compatible server that serves the given
    /// raw assistant `content` strings — one per request, repeating the last
    /// when the sequence is exhausted. Returns the base URL.
    fn spawn_mock_ai_server_contents(contents: Vec<String>) -> String {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        let port = listener.local_addr().expect("local addr").port();

        std::thread::spawn(move || {
            let mut index = 0;
            for accepted in listener.incoming() {
                let Ok(mut stream) = accepted else {
                    continue;
                };
                let mut buf: Vec<u8> = Vec::new();
                let mut chunk = [0u8; 4096];

                // Read until the end of the request headers.
                let header_end = loop {
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break 0,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                };
                if header_end == 0 && buf.is_empty() {
                    continue;
                }

                // Parse Content-Length and make sure the whole body is buffered.
                let headers =
                    String::from_utf8_lossy(&buf[..header_end.min(buf.len())]).to_string();
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        if name.trim().eq_ignore_ascii_case("content-length") {
                            value.trim().parse::<usize>().ok()
                        } else {
                            None
                        }
                    })
                    .unwrap_or(0);
                while buf.len() < header_end + content_length {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }

                // Reply with the next canned chat-completions payload.
                let content = contents
                    .get(index.min(contents.len().saturating_sub(1)))
                    .cloned()
                    .unwrap_or_default();
                index += 1;
                let chat_response = serde_json::json!({
                    "choices": [ { "message": { "role": "assistant", "content": content } } ]
                })
                .to_string();

                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    chat_response.len(),
                    chat_response
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });

        format!("http://127.0.0.1:{port}/v1")
    }

    /// Starts a minimal mock OpenAI-compatible server that returns a fixed
    /// chat-completions response wrapping `replies`. Returns the base URL.
    fn spawn_mock_ai_server(replies: &[&str]) -> String {
        let replies_json: Vec<serde_json::Value> = replies
            .iter()
            .map(|r| serde_json::Value::String(r.to_string()))
            .collect();
        let content = serde_json::json!({ "replies": replies_json }).to_string();
        spawn_mock_ai_server_contents(vec![content])
    }

    fn test_config(data_dir: &str, ai_api_url: Option<String>) -> Arc<AppConfig> {
        Arc::new(AppConfig {
            host: "127.0.0.1".to_string(),
            port: 3100,
            imap_host: None,
            imap_port: 993,
            smtp_host: None,
            smtp_port: 587,
            tls_enabled: true,
            data_dir: data_dir.to_string(),
            session_timeout_hours: 24,
            static_dir: "/tmp/oxi-test-static".to_string(),
            environment: "development".to_string(),
            base_path: None,
            serve_static: true,
            cors_origin: None,
            trusted_proxies: None,
            ai_api_url,
            ai_api_key: None,
            ai_model: Some("test-model".to_string()),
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

    fn test_request() -> ReplySuggestionsRequest {
        ReplySuggestionsRequest {
            original_text: "Te rog confirmă primirea documentului.".to_string(),
            subject: "Document".to_string(),
            sender: "ana@example.com".to_string(),
            instruction: None,
            language: None,
            sender_name: Some("Ioan Pop".to_string()),
        }
    }

    #[tokio::test]
    async fn handler_calls_ai_and_returns_suggestions() {
        let api_url = spawn_mock_ai_server(&["Răspuns unu", "Răspuns doi", "Răspuns trei"]);
        let tmp = tempfile::TempDir::new().unwrap();
        let config = test_config(tmp.path().to_str().unwrap(), Some(api_url));

        let result = reply_suggestions_handler(
            Extension(test_session()),
            Extension(config),
            Json(test_request()),
        )
        .await;
        let response = result.expect("handler should succeed against the mock server");
        let suggestions = &response.0.suggestions;

        assert_eq!(suggestions.len(), 3);
        assert_eq!(suggestions[0].label, "Concis");
        // The account holder's name is appended as a separate last line.
        assert_eq!(suggestions[0].text, "Răspuns unu\n\nIoan Pop");
        assert_eq!(suggestions[1].label, "Standard");
        assert_eq!(suggestions[1].text, "Răspuns doi\n\nIoan Pop");
        assert_eq!(suggestions[2].label, "Detaliat");
        assert_eq!(suggestions[2].text, "Răspuns trei\n\nIoan Pop");
    }

    #[tokio::test]
    async fn handler_uses_per_user_ollama_url_override() {
        // The server default points at a dead endpoint; the personal override
        // in the user's DB points at the mock — success proves the override won.
        let mock_url = spawn_mock_ai_server(&["Doar din override"]);
        let tmp = tempfile::TempDir::new().unwrap();
        let config = test_config(
            tmp.path().to_str().unwrap(),
            Some("http://127.0.0.1:1/v1".to_string()),
        );
        let session = test_session();

        let conn = db::pool::open_user_db(&config.data_dir, &session.user_hash).unwrap();
        db::ai_preferences::update_preferences(
            &conn,
            &db::ai_preferences::UpdateAiPreferences {
                ollama_url: Some(Some(mock_url)),
            },
        )
        .unwrap();
        drop(conn);

        let result = reply_suggestions_handler(
            Extension(session),
            Extension(config),
            Json(test_request()),
        )
        .await;
        let response = result.expect("per-user override should route to the mock server");
        assert_eq!(response.0.suggestions[0].text, "Doar din override\n\nIoan Pop");
    }

    #[tokio::test]
    async fn handler_falls_back_to_server_default_without_override() {
        // Empty override stored → the server default (mock) must be used.
        let mock_url = spawn_mock_ai_server(&["De la server default"]);
        let tmp = tempfile::TempDir::new().unwrap();
        let config = test_config(tmp.path().to_str().unwrap(), Some(mock_url));
        let session = test_session();

        let conn = db::pool::open_user_db(&config.data_dir, &session.user_hash).unwrap();
        db::ai_preferences::update_preferences(
            &conn,
            &db::ai_preferences::UpdateAiPreferences {
                ollama_url: Some(None),
            },
        )
        .unwrap();
        drop(conn);

        let result = reply_suggestions_handler(
            Extension(session),
            Extension(config),
            Json(test_request()),
        )
        .await;
        let response = result.expect("server default should be used");
        assert_eq!(response.0.suggestions[0].text, "De la server default\n\nIoan Pop");
    }

    #[tokio::test]
    async fn handler_errors_without_any_url_configured() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = test_config(tmp.path().to_str().unwrap(), None);

        let result = reply_suggestions_handler(
            Extension(test_session()),
            Extension(config),
            Json(test_request()),
        )
        .await;
        match result {
            Err(AppError::ServiceUnavailable(message)) => {
                assert!(message.contains("Asistentul AI nu este configurat"));
            }
            other => panic!("expected ServiceUnavailable, got {other:?}"),
        }
    }

    // ---------------------------------------------------- robustness fixes --

    #[test]
    fn parse_replies_salvages_truncated_json() {
        // max_tokens cut the generation mid-object: keep the closed variants.
        let raw = r#"{"replies": ["Bună, mulțumesc pentru mesaj.", "Vă confirm și eu.", "Final trunch"#;
        let replies = parse_replies(raw, 3);
        assert_eq!(replies.len(), 2);
        assert_eq!(replies[0], "Bună, mulțumesc pentru mesaj.");
        assert_eq!(replies[1], "Vă confirm și eu.");
    }

    #[test]
    fn recover_strings_unescapes_minimally() {
        let raw = r#"{"replies": ["el a zis \"da\"", "a"#;
        let replies = recover_strings_from_truncated_json(raw);
        assert_eq!(replies, vec!["el a zis \"da\"".to_string()]);
    }

    #[test]
    fn parse_replies_keeps_few_complete_variants() {
        // Two whole variants (fewer than requested) must NOT be split apart.
        let raw = r#"{"replies": ["Varianta unu", "Varianta doi"]}"#;
        let replies = parse_replies(raw, 3);
        assert_eq!(
            replies,
            vec!["Varianta unu".to_string(), "Varianta doi".to_string()]
        );
    }

    #[test]
    fn strip_thinking_drops_unclosed_tail() {
        // Truncated mid-reasoning: nothing usable remains.
        assert_eq!(strip_thinking("<think>gândesc fără sfârșit"), "");
        // Closed blocks removed, unclosed tail dropped.
        assert_eq!(strip_thinking("Text ok<think>gândesc..."), "Text ok");
    }

    #[test]
    fn looks_like_raw_json_guard() {
        assert!(looks_like_raw_json(r#"{"replies": ["a"]}"#));
        assert!(looks_like_raw_json(r#"["a", "b"]"#));
        assert!(looks_like_raw_json("```json\n{}\n```"));
        // Prose that merely starts with a bracket is a real reply.
        assert!(!looks_like_raw_json("[Bine] am primit propunerea."));
        assert!(!looks_like_raw_json("Bună, mulțumesc pentru propunere!"));
    }

    #[tokio::test]
    async fn handler_retries_unparseable_generation() {
        // First response: truncated thinking (nothing usable after strip);
        // second: proper JSON with three variants. One button click suffices.
        let url = spawn_mock_ai_server_contents(vec![
            "<think>hm, ar trebui să răspund...".to_string(),
            serde_json::json!({"replies": ["Bun", "Bine", "Excelent"]}).to_string(),
        ]);
        let tmp = tempfile::TempDir::new().unwrap();
        let config = test_config(tmp.path().to_str().unwrap(), Some(url));

        let result = reply_suggestions_handler(
            Extension(test_session()),
            Extension(config),
            Json(test_request()),
        )
        .await;
        let response = result.expect("the retry should yield clean suggestions");
        let suggestions = &response.0.suggestions;
        assert_eq!(suggestions.len(), 3);
        assert_eq!(suggestions[0].text, "Bun\n\nIoan Pop");
    }

    #[tokio::test]
    async fn handler_errors_when_both_attempts_are_garbage() {
        // The mock repeats the last content: both attempts leak thinking only.
        let url = spawn_mock_ai_server_contents(vec!["<think>doar gândire".to_string()]);
        let tmp = tempfile::TempDir::new().unwrap();
        let config = test_config(tmp.path().to_str().unwrap(), Some(url));

        let result = reply_suggestions_handler(
            Extension(test_session()),
            Extension(config),
            Json(test_request()),
        )
        .await;
        match result {
            Err(AppError::ServiceUnavailable(message)) => {
                assert!(message.contains("lizibile"));
            }
            other => panic!("expected ServiceUnavailable, got {other:?}"),
        }
    }
}