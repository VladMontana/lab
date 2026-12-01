//! Administrative authentication routes: login, logout, and current session check.

use axum::{
    extract::{ConnectInfo, FromRequestParts, Path, State},
    http::{header, request::Parts, HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{get, patch, post},
    Json, Router,
};

use crate::auth::{
    build_logout_cookie, build_session_cookie, create_session, derive_csrf_token,
    extract_session_cookie, hash_password, resolve_client_ip, revoke_session,
    validate_csrf_token, validate_origin, validate_session, verify_password, AdminUser,
    CsrfProtected,
};
use crate::error::{AppError, AppResult};
use crate::models::{
    AdminAccountDto, AdminUserDto, CreateAdminAccountRequest, LoginRequest, LoginResponse,
    LogoutResponse, MeResponse, SuccessResponse, UpdateAdminAccountRequest,
};
use crate::AppState;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/admin/login", post(login_handler))
        .route("/api/admin/logout", post(logout_handler))
        .route("/api/admin/me", get(me_handler))
        .route("/api/admin/users", get(list_users).post(create_user))
        .route(
            "/api/admin/users/{id}",
            patch(update_user).delete(delete_user),
        )
}

pub struct MaybeConnectInfo(pub Option<ConnectInfo<std::net::SocketAddr>>);

impl<S: Send + Sync> FromRequestParts<S> for MaybeConnectInfo {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        Ok(MaybeConnectInfo(parts.extensions.get::<ConnectInfo<std::net::SocketAddr>>().copied()))
    }
}

/// POST /api/admin/login
/// Authenticates admin via Argon2id with rate limiting and issues HttpOnly session cookie.
pub async fn login_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    MaybeConnectInfo(connect_info): MaybeConnectInfo,
    Json(payload): Json<LoginRequest>,
) -> AppResult<impl IntoResponse> {
    let client_ip = resolve_client_ip(
        &headers,
        connect_info.as_ref(),
        &state.config.trusted_proxy_ips,
    );

    // 1. Check rate limiter
    if let Err(retry_after) = state.rate_limiter.check(client_ip) {
        return Err(AppError::RateLimitExceeded {
            retry_after_secs: retry_after,
        });
    }

    // 2. Validate input fields
    if payload.username.trim().is_empty() || payload.password.is_empty() {
        return Err(AppError::validation("Username and password are required"));
    }

    // 3. Lookup admin by username
    let admin_row: Option<(i64, String, String, String)> =
        sqlx::query_as("SELECT id, username, password_hash, role FROM admin WHERE username = ?")
            .bind(&payload.username)
            .fetch_optional(&state.db)
            .await
            .map_err(AppError::Database)?;

    let (admin_id, admin_username, password_hash, role) = match admin_row {
        Some(row) => row,
        None => {
            state.rate_limiter.record_failure(client_ip);
            return Err(AppError::InvalidCredentials);
        }
    };

    // 3. Verify Argon2id password in blocking thread
    let is_valid = verify_password(payload.password, password_hash).await?;
    if !is_valid {
        state.rate_limiter.record_failure(client_ip);
        return Err(AppError::InvalidCredentials);
    }

    // 4. Reset rate limiter on successful login
    state.rate_limiter.record_success(client_ip);

    // 5. Create new session in SQLite
    let (raw_token, token_hash) = create_session(&state.db, admin_id).await?;
    let csrf_token = derive_csrf_token(&token_hash, &state.config.session_secret);
    let cookie_val = build_session_cookie(&raw_token, state.config.cookie_secure);

    let body = Json(LoginResponse {
        success: true,
        user: AdminUserDto {
            id: admin_id,
            username: admin_username,
            role,
        },
        csrf_token,
    });

    Ok((StatusCode::OK, [(header::SET_COOKIE, cookie_val)], body))
}

/// POST /api/admin/logout
/// Revokes active session from SQLite and clears the session cookie.
pub async fn logout_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> AppResult<impl IntoResponse> {
    if let Some(raw_token) = extract_session_cookie(&headers) {
        if let Ok(Some(session)) = validate_session(&state.db, &raw_token).await {
            let csrf_token = derive_csrf_token(&session.token_hash, &state.config.session_secret);
            validate_origin(&headers, &state.config)?;
            validate_csrf_token(&headers, &csrf_token)?;
            let _ = revoke_session(&state.db, &raw_token).await;
        }
    }

    let cookie_val = build_logout_cookie(state.config.cookie_secure);

    Ok((
        StatusCode::OK,
        [(header::SET_COOKIE, cookie_val)],
        Json(LogoutResponse { success: true }),
    ))
}

/// GET /api/admin/me
/// Returns current authenticated administrator profile and active CSRF token.
pub async fn me_handler(admin: AdminUser) -> AppResult<impl IntoResponse> {
    Ok((
        StatusCode::OK,
        Json(MeResponse {
            id: admin.id,
            username: admin.username,
            role: admin.role,
            csrf_token: admin.csrf_token,
        }),
    ))
}

/// GET /api/admin/users
/// Lists all admin and teacher accounts with their assigned subject IDs.
pub async fn list_users(
    admin: AdminUser,
    State(state): State<AppState>,
) -> AppResult<Json<Vec<AdminAccountDto>>> {
    admin.require_admin()?;

    let users = sqlx::query_as::<_, (i64, String, String, String, String)>(
        "SELECT id, username, role, created_at, updated_at FROM admin ORDER BY id ASC",
    )
    .fetch_all(&state.db)
    .await?;

    let access_rows = sqlx::query_as::<_, (i64, String)>(
        "SELECT admin_id, subject_id FROM admin_subject_access",
    )
    .fetch_all(&state.db)
    .await?;

    let result = users
        .into_iter()
        .map(|(id, username, role, created_at, updated_at)| {
            let subject_ids = access_rows
                .iter()
                .filter(|(aid, _)| *aid == id)
                .map(|(_, sid)| sid.clone())
                .collect();
            AdminAccountDto {
                id,
                username,
                role,
                subject_ids,
                created_at,
                updated_at,
            }
        })
        .collect();

    Ok(Json(result))
}

/// POST /api/admin/users
/// Creates a new teacher account with assigned subject IDs.
pub async fn create_user(
    admin: CsrfProtected,
    State(state): State<AppState>,
    Json(req): Json<CreateAdminAccountRequest>,
) -> AppResult<(StatusCode, Json<AdminAccountDto>)> {
    admin.require_admin()?;

    let username = req.username.trim();
    if username.is_empty() || username.chars().count() > 64 {
        return Err(AppError::validation(
            "Username must be between 1 and 64 characters",
        ));
    }
    if req.password.len() < 8 {
        return Err(AppError::validation(
            "Password must be at least 8 characters long",
        ));
    }

    let existing: Option<(i64,)> = sqlx::query_as("SELECT id FROM admin WHERE username = ?")
        .bind(username)
        .fetch_optional(&state.db)
        .await?;
    if existing.is_some() {
        return Err(AppError::validation(format!(
            "User '{username}' already exists"
        )));
    }

    let password_owned = req.password.clone();
    let password_hash = tokio::task::spawn_blocking(move || hash_password(&password_owned))
        .await
        .map_err(|e| AppError::Internal(format!("Failed to hash password: {e}")))??;

    let mut tx = state.db.begin().await?;

    let row = sqlx::query_as::<_, (i64, String, String, String, String)>(
        r#"
        INSERT INTO admin (username, password_hash, role, created_at, updated_at)
        VALUES (?1, ?2, 'teacher', datetime('now'), datetime('now'))
        RETURNING id, username, role, created_at, updated_at
        "#,
    )
    .bind(username)
    .bind(&password_hash)
    .fetch_one(&mut *tx)
    .await?;

    let mut assigned = Vec::new();
    for sid in &req.subject_ids {
        let subj_exists: Option<(String,)> =
            sqlx::query_as("SELECT id FROM subjects WHERE id = ?")
                .bind(sid)
                .fetch_optional(&mut *tx)
                .await?;
        if subj_exists.is_none() {
            return Err(AppError::not_found(format!("Subject '{sid}' not found")));
        }
        sqlx::query(
            "INSERT OR IGNORE INTO admin_subject_access (admin_id, subject_id) VALUES (?, ?)",
        )
        .bind(row.0)
        .bind(sid)
        .execute(&mut *tx)
        .await?;
        if !assigned.contains(sid) {
            assigned.push(sid.clone());
        }
    }

    tx.commit().await?;

    Ok((
        StatusCode::CREATED,
        Json(AdminAccountDto {
            id: row.0,
            username: row.1,
            role: row.2,
            subject_ids: assigned,
            created_at: row.3,
            updated_at: row.4,
        }),
    ))
}

/// PATCH /api/admin/users/{id}
/// Updates a user's password (revoking their sessions) and/or assigned subject IDs.
pub async fn update_user(
    admin: CsrfProtected,
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(req): Json<UpdateAdminAccountRequest>,
) -> AppResult<Json<SuccessResponse>> {
    admin.require_admin()?;

    if req.password.is_none() && req.subject_ids.is_none() {
        return Err(AppError::validation(
            "At least password or subject_ids must be provided",
        ));
    }

    let exists: Option<(i64,)> = sqlx::query_as("SELECT id FROM admin WHERE id = ?")
        .bind(id)
        .fetch_optional(&state.db)
        .await?;
    if exists.is_none() {
        return Err(AppError::not_found(format!("User '{id}' not found")));
    }

    let new_hash = if let Some(ref pwd) = req.password {
        if pwd.len() < 8 {
            return Err(AppError::validation(
                "Password must be at least 8 characters long",
            ));
        }
        let pwd_owned = pwd.clone();
        Some(
            tokio::task::spawn_blocking(move || hash_password(&pwd_owned))
                .await
                .map_err(|e| AppError::Internal(format!("Failed to hash password: {e}")))??,
        )
    } else {
        None
    };

    let mut tx = state.db.begin().await?;

    if let Some(ref hash) = new_hash {
        sqlx::query("UPDATE admin SET password_hash = ?, updated_at = datetime('now') WHERE id = ?")
            .bind(hash)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM sessions WHERE admin_id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }

    if let Some(ref subject_ids) = req.subject_ids {
        sqlx::query("DELETE FROM admin_subject_access WHERE admin_id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;

        for sid in subject_ids {
            let subj_exists: Option<(String,)> =
                sqlx::query_as("SELECT id FROM subjects WHERE id = ?")
                    .bind(sid)
                    .fetch_optional(&mut *tx)
                    .await?;
            if subj_exists.is_none() {
                return Err(AppError::not_found(format!("Subject '{sid}' not found")));
            }
            sqlx::query(
                "INSERT OR IGNORE INTO admin_subject_access (admin_id, subject_id) VALUES (?, ?)",
            )
            .bind(id)
            .bind(sid)
            .execute(&mut *tx)
            .await?;
        }
    }

    tx.commit().await?;

    Ok(Json(SuccessResponse { success: true }))
}

/// DELETE /api/admin/users/{id}
/// Deletes a teacher/admin account (prevents deleting self or the last admin).
pub async fn delete_user(
    admin: CsrfProtected,
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> AppResult<Json<SuccessResponse>> {
    admin.require_admin()?;

    if id == admin.id {
        return Err(AppError::validation(
            "Cannot delete your own active account",
        ));
    }

    let target_role: Option<(String,)> = sqlx::query_as("SELECT role FROM admin WHERE id = ?")
        .bind(id)
        .fetch_optional(&state.db)
        .await?;

    let Some((role,)) = target_role else {
        return Err(AppError::not_found(format!("User '{id}' not found")));
    };

    if role == "admin" {
        let admin_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM admin WHERE role = 'admin'")
                .fetch_one(&state.db)
                .await?;
        if admin_count <= 1 {
            return Err(AppError::validation(
                "Cannot delete the last administrator account",
            ));
        }
    }

    sqlx::query("DELETE FROM admin WHERE id = ?")
        .bind(id)
        .execute(&state.db)
        .await?;

    Ok(Json(SuccessResponse { success: true }))
}
