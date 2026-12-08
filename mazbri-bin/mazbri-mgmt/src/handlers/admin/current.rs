use super::super::AppState;
use super::super::types::AdminUser;
use crate::response::ApiResponse;
use axum::{Extension, extract::State, response::IntoResponse};
use chrono::Utc;
pub async fn get_current_admin(
    State(state): State<AppState>,
    Extension(claims): Extension<crate::middleware::auth::AdminClaims>,
) -> impl IntoResponse {
    let mut created_at = Utc::now().to_rfc3339();
    let mut password_expiry_warning = Some(false);
    let mut password_expires_in_days = None;
    if let Ok(user_id) = uuid::Uuid::parse_str(&claims.user_id) {
        let row: Option<(chrono::DateTime<Utc>, chrono::DateTime<Utc>)> =
            sqlx::query_as("SELECT created_at, password_changed_at FROM admin_users WHERE id = $1")
                .bind(user_id)
                .fetch_optional(&*state.admin_db)
                .await
                .ok()
                .flatten();
        if let Some((created, changed_at)) = row {
            created_at = created.to_rfc3339();
            let policy = state.password_policy_cache.get().await;
            let (warn, days) = policy.expiry_warning_hint(Some(changed_at));
            password_expiry_warning = warn;
            password_expires_in_days = days;
        }
    }
    let user = AdminUser {
        id: claims.user_id.clone(),
        username: claims.sub.clone(),
        role: claims.role.clone(),
        created_at,
        password_expiry_warning,
        password_expires_in_days,
    };
    ApiResponse::ok(serde_json::json!(user))
}
