//! Email-session chat (no citizen API key in the browser): guest after login,
//! candidate after citizenship/mayor application.
//!
//! Auth mirrors `/api/my-applications`: client sends `email` + `email_already_verified: true`,
//! server peeks the in-memory register-verify mark. Sending a message refreshes the mark TTL.

use std::sync::Arc;

use axum::{
    extract::State,
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

use crate::chat::{
    get_or_create_session, list_messages, validate_message_content, ChatError, ChatMessageRow,
    ListMessagesQuery, SYSTEM_BOT_ID,
};
use crate::register_verify::{
    clear_recent_email_verification, email_belongs_to_citizen, email_has_candidate_application,
    is_valid_email, normalize_email, peek_recent_email_verification,
    refresh_recent_email_verification, recent_email_verification_expires_in,
    CITIZEN_USE_APP_MESSAGE,
};
use crate::response::{self, ApiResponse};
use crate::types::Role;
use crate::AppState;

const CANDIDATE_CHAT_FORBIDDEN: &str =
    "Сначала подтвердите email через вход на сайте, затем повторите запрос";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChatPersona {
    Guest,
    Candidate,
}

impl ChatPersona {
    fn as_str(self) -> &'static str {
        match self {
            Self::Guest => "guest",
            Self::Candidate => "candidate",
        }
    }

    fn label_ru(self) -> &'static str {
        match self {
            Self::Guest => "Гость",
            Self::Candidate => "Кандидат",
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct CandidateChatAuthBody {
    pub email: String,
    #[serde(default)]
    pub email_already_verified: Option<bool>,
    pub limit: Option<i64>,
    pub before: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct CandidateSendMessageRequest {
    pub email: String,
    #[serde(default)]
    pub email_already_verified: Option<bool>,
    /// Message text (alias of `content` for the site form).
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub content: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct CandidateSendMessageResponse {
    #[serde(flatten)]
    pub message: ChatMessageRow,
    pub expires_in_secs: u64,
    pub chat_role: String,
}

#[derive(Debug, Clone)]
struct CandidateIdentity {
    citizen_id: String,
    display_name: String,
    chat_role: ChatPersona,
}

fn require_verified_email_session(
    email: &str,
    claimed: Option<bool>,
) -> Result<String, axum::response::Response> {
    let email = normalize_email(email);
    if !is_valid_email(&email) {
        return Err(response::bad_request("Введите корректный email-адрес"));
    }
    let client_claims_verified = claimed.unwrap_or(false);
    if !client_claims_verified || !peek_recent_email_verification(&email) {
        return Err(response::forbidden(CANDIDATE_CHAT_FORBIDDEN));
    }
    Ok(email)
}

fn email_hash_hex(email: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(email.as_bytes());
    format!("{:x}", hasher.finalize())
}

fn display_name_from_email(email: &str) -> String {
    email
        .split('@')
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("гость")
        .chars()
        .take(40)
        .collect()
}

fn persona_display_name(persona: ChatPersona, base: &str) -> String {
    let clean = base.trim();
    let base = if clean.is_empty() {
        display_name_from_email("user@local")
    } else {
        clean.to_string()
    };
    format!("{} · {}", persona.label_ru(), base)
}

fn placeholder_public_key(email: &str) -> String {
    let hash = email_hash_hex(email);
    // 64 hex chars (citizens.public_key is free-form text; match system_bot style length).
    format!("{}{}", &hash[..32], &hash[32..64])
}

fn guest_citizen_id(email: &str) -> String {
    let hash = email_hash_hex(email);
    format!("guest-{}", &hash[..16])
}

async fn find_applicant_by_email(
    pool: &PgPool,
    email: &str,
) -> Result<Option<(String, String, Option<String>)>, sqlx::Error> {
    // Placeholders only — real citizens are blocked separately.
    sqlx::query_as::<_, (String, String, Option<String>)>(
        r#"
        SELECT id, name, candidate_type
        FROM citizens
        WHERE lower(email) = lower($1)
          AND status = 'applicant'
          AND COALESCE(role, '') = 'Candidate'
        ORDER BY
          CASE
            WHEN id LIKE 'cand-%' THEN 0
            WHEN candidate_type IS NOT NULL THEN 1
            WHEN id LIKE 'guest-%' THEN 2
            ELSE 3
          END,
          created_at DESC
        LIMIT 1
        "#,
    )
    .bind(email)
    .fetch_optional(pool)
    .await
}

async fn find_citizenship_application(
    pool: &PgPool,
    email: &str,
) -> Result<Option<(String, Option<String>)>, sqlx::Error> {
    match crate::candidates::latest_by_email_kind(
        pool,
        email,
        crate::candidates::KIND_CITIZENSHIP,
    )
    .await?
    {
        Some((id, _, login, _)) => Ok(Some((id, login))),
        None => Ok(None),
    }
}

async fn find_mayor_application(
    pool: &PgPool,
    email: &str,
) -> Result<Option<(String, Option<String>)>, sqlx::Error> {
    match crate::candidates::latest_by_email_kind(pool, email, crate::candidates::KIND_MAYOR)
        .await?
    {
        Some((id, _, login, _)) => Ok(Some((id, login))),
        None => Ok(None),
    }
}

async fn ensure_placeholder_citizen(
    pool: &PgPool,
    citizen_id: &str,
    email: &str,
    persona: ChatPersona,
) -> Result<(), ChatError> {
    let now = Utc::now().timestamp();
    let public_key = placeholder_public_key(email);
    // Unique name must not collide with application login (approve creates a real citizen).
    let name = citizen_id.to_string();
    let (candidate_type, target_role): (Option<&str>, Option<&str>) = match persona {
        ChatPersona::Candidate => (Some("citizenship"), Some("Citizen")),
        ChatPersona::Guest => (None, None),
    };
    sqlx::query(
        r#"
        INSERT INTO citizens
            (id, name, public_key, status, role, created_at, passport_issued,
             email, email_verified, candidate_type, target_role)
        VALUES
            ($1, $2, $3, 'applicant', $4, $5, FALSE,
             $6, TRUE, $7, $8)
        ON CONFLICT (id) DO NOTHING
        "#,
    )
    .bind(citizen_id)
    .bind(&name)
    .bind(&public_key)
    .bind(Role::Candidate.as_str())
    .bind(now)
    .bind(email)
    .bind(candidate_type)
    .bind(target_role)
    .execute(pool)
    .await
    .map_err(|e| ChatError::Database(e.to_string()))?;
    Ok(())
}

fn persona_from_existing_id(id: &str, candidate_type: Option<&str>) -> ChatPersona {
    if id.starts_with("guest-") {
        ChatPersona::Guest
    } else if id.starts_with("cand-") || candidate_type.is_some() {
        ChatPersona::Candidate
    } else {
        ChatPersona::Guest
    }
}

/// Resolve chat identity for a verified email: guest (login only) or candidate (has application).
async fn resolve_email_chat_identity(
    pool: &PgPool,
    email: &str,
) -> Result<CandidateIdentity, ChatError> {
    match email_belongs_to_citizen(pool, email).await {
        Ok(true) => {
            clear_recent_email_verification(email);
            return Err(ChatError::Forbidden(CITIZEN_USE_APP_MESSAGE.to_string()));
        }
        Ok(false) => {}
        Err(e) => return Err(ChatError::Database(e.to_string())),
    }

    let has_app = email_has_candidate_application(pool, email)
        .await
        .map_err(|e| ChatError::Database(e.to_string()))?;

    if has_app {
        if let Some((id, name, candidate_type)) = find_applicant_by_email(pool, email)
            .await
            .map_err(|e| ChatError::Database(e.to_string()))?
        {
            if id != SYSTEM_BOT_ID && !id.starts_with("guest-") {
                let persona = persona_from_existing_id(&id, candidate_type.as_deref());
                let base = if name == id {
                    display_name_from_email(email)
                } else {
                    name
                };
                return Ok(CandidateIdentity {
                    citizen_id: id,
                    display_name: persona_display_name(persona, &base),
                    chat_role: ChatPersona::Candidate,
                });
            }
        }

        if let Some((app_id, login)) = find_citizenship_application(pool, email)
            .await
            .map_err(|e| ChatError::Database(e.to_string()))?
        {
            let citizen_id = format!("cand-app-{app_id}");
            ensure_placeholder_citizen(pool, &citizen_id, email, ChatPersona::Candidate).await?;
            let base = login
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| display_name_from_email(email));
            return Ok(CandidateIdentity {
                citizen_id,
                display_name: persona_display_name(ChatPersona::Candidate, &base),
                chat_role: ChatPersona::Candidate,
            });
        }

        if let Some((app_id, login)) = find_mayor_application(pool, email)
            .await
            .map_err(|e| ChatError::Database(e.to_string()))?
        {
            let citizen_id = format!("cand-mayor-{app_id}");
            ensure_placeholder_citizen(pool, &citizen_id, email, ChatPersona::Candidate).await?;
            let base = login
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| display_name_from_email(email));
            return Ok(CandidateIdentity {
                citizen_id,
                display_name: persona_display_name(ChatPersona::Candidate, &base),
                chat_role: ChatPersona::Candidate,
            });
        }
    }

    // Verified email, no application yet → guest talking to the secretary.
    if let Some((id, name, _)) = find_applicant_by_email(pool, email)
        .await
        .map_err(|e| ChatError::Database(e.to_string()))?
    {
        if id != SYSTEM_BOT_ID && id.starts_with("guest-") {
            let base = if name == id {
                display_name_from_email(email)
            } else {
                name
                    .strip_prefix("Гость · ")
                    .or_else(|| name.strip_prefix("Кандидат · "))
                    .unwrap_or(&name)
                    .to_string()
            };
            return Ok(CandidateIdentity {
                citizen_id: id,
                display_name: persona_display_name(ChatPersona::Guest, &base),
                chat_role: ChatPersona::Guest,
            });
        }
    }

    let citizen_id = guest_citizen_id(email);
    ensure_placeholder_citizen(pool, &citizen_id, email, ChatPersona::Guest).await?;
    Ok(CandidateIdentity {
        citizen_id,
        display_name: persona_display_name(ChatPersona::Guest, &display_name_from_email(email)),
        chat_role: ChatPersona::Guest,
    })
}

async fn insert_candidate_message(
    state: &Arc<AppState>,
    identity: &CandidateIdentity,
    content: &str,
) -> Result<ChatMessageRow, ChatError> {
    let session_id = get_or_create_session(state, &identity.citizen_id).await?;
    let id = Uuid::new_v4().to_string();
    let now = Utc::now();

    sqlx::query(
        "INSERT INTO chat_messages (id, citizen_id, citizen_name, content, created_at, session_id)
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(&id)
    .bind(&identity.citizen_id)
    .bind(&identity.display_name)
    .bind(content)
    .bind(now)
    .bind(&session_id)
    .execute(&state.db)
    .await
    .map_err(|e| ChatError::Database(e.to_string()))?;

    sqlx::query("UPDATE chat_sessions SET last_activity = $1 WHERE id = $2")
        .bind(now)
        .bind(&session_id)
        .execute(&state.db)
        .await
        .map_err(|e| ChatError::Database(e.to_string()))?;

    let row = ChatMessageRow {
        id,
        citizen_id: identity.citizen_id.clone(),
        citizen_name: identity.display_name.clone(),
        content: content.to_string(),
        created_at: now,
        session_id,
    };

    // displayName already includes «Гость · …» / «Кандидат · …» for the secretary plugin.
    crate::channel::notify_user_message(state, &row).await;

    let state_gossip = state.clone();
    let row_gossip = row.clone();
    tokio::spawn(async move {
        crate::gossip::push_chat_message_to_peers(&state_gossip, &row_gossip).await;
    });

    Ok(row)
}

/// POST /api/chat/candidate/messages — list recent chat messages (peek mark, no refresh).
pub async fn candidate_list_messages_handler(
    State(state): State<Arc<AppState>>,
    Json(req): Json<CandidateChatAuthBody>,
) -> impl IntoResponse {
    let email = match require_verified_email_session(&req.email, req.email_already_verified) {
        Ok(e) => e,
        Err(resp) => return resp,
    };

    let identity = match resolve_email_chat_identity(&state.db, &email).await {
        Ok(id) => id,
        Err(e) => return e.into_api_response(),
    };

    let expires_in_secs = recent_email_verification_expires_in(&email).unwrap_or(0);

    match list_messages(
        &state.db,
        ListMessagesQuery {
            limit: req.limit,
            before: req.before,
            session_id: None,
        },
    )
    .await
    {
        Ok(rows) => Json(ApiResponse::success(serde_json::json!({
            "messages": rows,
            "total": rows.len(),
            "citizen_id": identity.citizen_id,
            "citizen_name": identity.display_name,
            "chat_role": identity.chat_role.as_str(),
            "expires_in_secs": expires_in_secs,
        })))
        .into_response(),
        Err(e) => e.into_api_response(),
    }
}

/// POST /api/chat/candidate/send — send a chat message; refreshes email-mark TTL on success.
pub async fn candidate_send_message_handler(
    State(state): State<Arc<AppState>>,
    Json(req): Json<CandidateSendMessageRequest>,
) -> impl IntoResponse {
    let email = match require_verified_email_session(&req.email, req.email_already_verified) {
        Ok(e) => e,
        Err(resp) => return resp,
    };

    let raw = req
        .text
        .as_deref()
        .or(req.content.as_deref())
        .unwrap_or("");
    let content = match validate_message_content(raw) {
        Ok(c) => c,
        Err(e) => return e.into_api_response(),
    };

    let identity = match resolve_email_chat_identity(&state.db, &email).await {
        Ok(id) => id,
        Err(e) => return e.into_api_response(),
    };

    let row = match insert_candidate_message(&state, &identity, &content).await {
        Ok(r) => r,
        Err(e) => return e.into_api_response(),
    };

    let Some(expires_in_secs) = refresh_recent_email_verification(&email) else {
        // Message already stored; mark vanished between peek and refresh — rare race.
        return response::forbidden(CANDIDATE_CHAT_FORBIDDEN);
    };

    tracing::info!(
        email = %email,
        citizen_id = %identity.citizen_id,
        chat_role = %identity.chat_role.as_str(),
        message_id = %row.id,
        "email-session chat message sent"
    );

    (
        StatusCode::CREATED,
        Json(ApiResponse::success(CandidateSendMessageResponse {
            message: row,
            expires_in_secs,
            chat_role: identity.chat_role.as_str().to_string(),
        })),
    )
        .into_response()
}
