//! Айя предлагает. Граждане нужного статуса распоряжаются. Исполнение — после 50%+1.

use std::sync::Arc;

use axum::{
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use sqlx::PgPool;
use uuid::Uuid;

use crate::auth::{AuthContext, AYA_OFFICE_NAME};
use crate::response::ApiResponse;
use crate::types::majority_of;
use crate::AppState;

const STATUS_PROPOSED: &str = "Proposed";
const STATUS_ORDERED: &str = "Ordered";

#[derive(Debug, Clone, FromRow, Serialize)]
pub struct ProposalRow {
    pub id: String,
    pub title: String,
    pub body: String,
    pub article: Option<String>,
    pub status: String,
    pub proposer: String,
    pub orders_for: i32,
    pub threshold: i32,
}

#[derive(Debug, Deserialize)]
pub struct ProposeRequest {
    pub title: String,
    pub body: String,
    pub article: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ListQuery {
    pub status: Option<String>,
}

#[derive(Debug)]
pub enum DirectiveError {
    Message(String),
    Database(String),
}

impl DirectiveError {
    fn bad_request(msg: impl Into<String>) -> Self {
        Self::Message(msg.into())
    }

    fn to_response(self) -> (StatusCode, Json<ApiResponse>) {
        let (status, message) = match &self {
            DirectiveError::Message(m) => (StatusCode::BAD_REQUEST, m.clone()),
            DirectiveError::Database(m) => (StatusCode::INTERNAL_SERVER_ERROR, m.clone()),
        };
        (status, Json(ApiResponse::error(message)))
    }
}

async fn active_citizen_count(pool: &PgPool) -> Result<i64, DirectiveError> {
    sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM citizens WHERE status = 'active' AND passport_issued = TRUE",
    )
    .fetch_one(pool)
    .await
    .map_err(|e| DirectiveError::Database(e.to_string()))
}

async fn load_active_citizen(
    pool: &PgPool,
    citizen_id: &str,
) -> Result<(String, String), DirectiveError> {
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT id, name FROM citizens WHERE id = $1 AND status = 'active' AND passport_issued = TRUE",
    )
    .bind(citizen_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| DirectiveError::Database(e.to_string()))?;
    row.ok_or_else(|| {
        DirectiveError::bad_request(
            "Распоряжение даёт только гражданин с действующим паспортом",
        )
    })
}

async fn fetch_proposal(pool: &PgPool, id: &str) -> Result<ProposalRow, DirectiveError> {
    sqlx::query_as::<_, ProposalRow>(
        "SELECT id, title, body, article, status, proposer, orders_for, threshold FROM aya_proposals WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(|e| DirectiveError::Database(e.to_string()))?
    .ok_or_else(|| DirectiveError::bad_request("Предложение Айи не найдено"))
}

pub async fn propose_aya(
    state: Arc<AppState>,
    auth: &AuthContext,
    req: ProposeRequest,
) -> Result<ProposalRow, DirectiveError> {
    if !auth.can_file_aya_proposal() {
        return Err(DirectiveError::bad_request(
            "Предложение Айи вносит канцелярия республики или сама Айя, не частное лицо",
        ));
    }

    let title = req.title.trim().to_string();
    let body = req.body.trim().to_string();
    if title.is_empty() || body.is_empty() {
        return Err(DirectiveError::bad_request("title и body обязательны"));
    }

    let threshold = majority_of(active_citizen_count(&state.db).await?);
    let id = Uuid::new_v4().to_string();
    let article = req
        .article
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let now = Utc::now();
    let proposer = if auth.is_aya_office {
        AYA_OFFICE_NAME.to_string()
    } else {
        format!("{AYA_OFFICE_NAME} via {}", auth.citizen_name)
    };

    sqlx::query(
        "INSERT INTO aya_proposals (id, title, body, article, status, proposer, orders_for, threshold, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, 0, $7, $8)",
    )
    .bind(&id)
    .bind(&title)
    .bind(&body)
    .bind(&article)
    .bind(STATUS_PROPOSED)
    .bind(&proposer)
    .bind(threshold)
    .bind(now)
    .execute(&state.db)
    .await
    .map_err(|e| DirectiveError::Database(e.to_string()))?;

    fetch_proposal(&state.db, &id).await
}

pub async fn order_proposal(
    state: Arc<AppState>,
    auth: &AuthContext,
    proposal_id: &str,
) -> Result<ProposalRow, DirectiveError> {
    if auth.is_node || auth.is_aya_office {
        return Err(DirectiveError::bad_request(
            "Распоряжение даёт гражданин, не узел и не Айя",
        ));
    }

    let citizen_id = auth.resolve_account_id(&state.db).await;
    load_active_citizen(&state.db, &citizen_id).await?;

    let current = fetch_proposal(&state.db, proposal_id).await?;
    if current.status != STATUS_PROPOSED {
        return Err(DirectiveError::bad_request(
            "Распоряжение принимается только по открытому предложению",
        ));
    }

    sqlx::query(
        "INSERT INTO aya_proposal_orders (proposal_id, citizen_id) VALUES ($1, $2)
         ON CONFLICT DO NOTHING",
    )
    .bind(proposal_id)
    .bind(&citizen_id)
    .execute(&state.db)
    .await
    .map_err(|e| DirectiveError::Database(e.to_string()))?;

    sqlx::query(
        "UPDATE aya_proposals SET orders_for = (
            SELECT COUNT(*)::int FROM aya_proposal_orders WHERE proposal_id = $1
         ) WHERE id = $1",
    )
    .bind(proposal_id)
    .execute(&state.db)
    .await
    .map_err(|e| DirectiveError::Database(e.to_string()))?;

    let updated = fetch_proposal(&state.db, proposal_id).await?;
    if updated.orders_for >= updated.threshold && updated.status == STATUS_PROPOSED {
        sqlx::query(
            "UPDATE aya_proposals SET status = $2, ordered_at = $3 WHERE id = $1 AND status = $4",
        )
        .bind(proposal_id)
        .bind(STATUS_ORDERED)
        .bind(Utc::now())
        .bind(STATUS_PROPOSED)
        .execute(&state.db)
        .await
        .map_err(|e| DirectiveError::Database(e.to_string()))?;
        return fetch_proposal(&state.db, proposal_id).await;
    }

    Ok(updated)
}

pub async fn list_proposals(
    pool: &PgPool,
    query: ListQuery,
) -> Result<Vec<ProposalRow>, DirectiveError> {
    let status = query
        .status
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(status) = status {
        sqlx::query_as::<_, ProposalRow>(
            "SELECT id, title, body, article, status, proposer, orders_for, threshold
             FROM aya_proposals WHERE status = $1 ORDER BY created_at DESC",
        )
        .bind(status)
        .fetch_all(pool)
        .await
        .map_err(|e| DirectiveError::Database(e.to_string()))
    } else {
        sqlx::query_as::<_, ProposalRow>(
            "SELECT id, title, body, article, status, proposer, orders_for, threshold
             FROM aya_proposals ORDER BY created_at DESC",
        )
        .fetch_all(pool)
        .await
        .map_err(|e| DirectiveError::Database(e.to_string()))
    }
}

pub async fn get_proposal(pool: &PgPool, id: &str) -> Result<ProposalRow, DirectiveError> {
    fetch_proposal(pool, id).await
}

pub async fn propose_handler(
    Extension(auth): Extension<AuthContext>,
    State(state): State<Arc<AppState>>,
    Json(req): Json<ProposeRequest>,
) -> impl IntoResponse {
    match propose_aya(state, &auth, req).await {
        Ok(row) => (StatusCode::ACCEPTED, Json(ApiResponse::success(row))).into_response(),
        Err(e) => e.to_response().into_response(),
    }
}

pub async fn order_handler(
    Extension(auth): Extension<AuthContext>,
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match order_proposal(state, &auth, &id).await {
        Ok(row) => Json(ApiResponse::success(row)).into_response(),
        Err(e) => e.to_response().into_response(),
    }
}

pub async fn get_handler(Path(id): Path<String>, State(state): State<Arc<AppState>>) -> impl IntoResponse {
    match get_proposal(&state.db, &id).await {
        Ok(row) => Json(ApiResponse::success(row)).into_response(),
        Err(e) => e.to_response().into_response(),
    }
}

pub async fn list_handler(
    Query(query): Query<ListQuery>,
    State(state): State<Arc<AppState>>,
) -> impl IntoResponse {
    match list_proposals(&state.db, query).await {
        Ok(rows) => Json(ApiResponse::success(rows)).into_response(),
        Err(e) => e.to_response().into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn order_threshold_matches_constitution() {
        assert_eq!(majority_of(1), 1);
        assert_eq!(majority_of(3), 2);
        assert_eq!(majority_of(10), 6);
    }
}
