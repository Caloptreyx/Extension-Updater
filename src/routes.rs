//! The admin API, mounted at `/api/admin/extensions/dev.caloptreyx.updater`. Viewing and
//! "Check now" need `extensions.read`; installing, rolling back, turning an extension's updates
//! on or off and changing settings need `extensions.manage`, like the panel's own extension upload.

use crate::{
    discord,
    github,
    settings::{self, Settings, Update},
    updater::{self, Actor, Mode, RunError, Wanted},
};
use axum::{
    http::StatusCode,
    routing::{get, post, put},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use shared::{
    ApiError, GetState, Payload, State,
    models::{admin_activity::GetAdminActivityLogger, user::GetPermissionManager},
    response::{ApiResponse, ApiResponseResult},
};
use utoipa_axum::router::OpenApiRouter;

fn actor(logger: &GetAdminActivityLogger) -> Actor {
    Actor {
        user_uuid: logger.user_uuid.into(),
        impersonator_uuid: logger.impersonator_uuid,
        api_key_uuid: logger.api_key_uuid,
        ip: Some(logger.ip),
    }
}

fn respond(result: Result<impl Serialize, RunError>) -> ApiResponseResult {
    match result {
        Ok(body) => ApiResponse::new_serialized(body).ok(),
        Err(RunError::Busy(message)) => ApiResponse::error(message)
            .with_status(StatusCode::CONFLICT)
            .ok(),
        Err(RunError::Invalid(message)) => ApiResponse::error(message)
            .with_status(StatusCode::BAD_REQUEST)
            .ok(),
        Err(RunError::NeedsLicense(licenses)) => {
            ApiResponse::new_serialized(json!({ "needs_license": licenses }))
                .with_status(StatusCode::CONFLICT)
                .ok()
        }
        Err(RunError::Failed(message)) => ApiResponse::error(message)
            .with_status(StatusCode::INTERNAL_SERVER_ERROR)
            .ok(),
    }
}

async fn overview(state: GetState, permissions: GetPermissionManager) -> ApiResponseResult {
    permissions.has_admin_permission("extensions.read")?;
    let can_manage = permissions.has_admin_permission("extensions.manage").is_ok();
    ApiResponse::new_serialized(updater::overview(&state, can_manage).await?).ok()
}

async fn summary(state: GetState, permissions: GetPermissionManager) -> ApiResponseResult {
    permissions.has_admin_permission("extensions.read")?;
    ApiResponse::new_serialized(updater::summary(&state).await?).ok()
}

async fn check(state: GetState, permissions: GetPermissionManager) -> ApiResponseResult {
    permissions.has_admin_permission("extensions.read")?;
    let can_manage = permissions.has_admin_permission("extensions.manage").is_ok();
    updater::check(&state, Mode::Manual).await?;
    ApiResponse::new_serialized(updater::overview(&state, can_manage).await?).ok()
}

#[derive(Deserialize)]
struct UpdateRequest {
    packages: Vec<Wanted>,
    #[serde(default)]
    accept_licenses: Vec<String>,
    /// Build even inputs the supervisor saw fail before ("Retry").
    #[serde(default)]
    force: bool,
}

async fn update(
    state: GetState,
    permissions: GetPermissionManager,
    activity_logger: GetAdminActivityLogger,
    Payload(data): Payload<UpdateRequest>,
) -> ApiResponseResult {
    state.ensure_extension_management()?;
    permissions.has_admin_permission("extensions.manage")?;
    respond(
        updater::update(
            &state,
            &actor(&activity_logger),
            &data.packages,
            &data.accept_licenses,
            data.force,
            false,
        )
        .await,
    )
}

#[derive(Deserialize)]
struct RollbackRequest {
    package_name: String,
}

async fn rollback(
    state: GetState,
    permissions: GetPermissionManager,
    activity_logger: GetAdminActivityLogger,
    Payload(data): Payload<RollbackRequest>,
) -> ApiResponseResult {
    state.ensure_extension_management()?;
    permissions.has_admin_permission("extensions.manage")?;
    respond(updater::rollback(&state, &actor(&activity_logger), &data.package_name).await)
}

#[derive(Deserialize)]
struct UpdatesRequest {
    package_name: String,
    enabled: bool,
}

/// Turns an extension's updates on or off. No heavy image needed: on notify-only panels it
/// still decides what the banner counts.
async fn set_updates(
    state: GetState,
    permissions: GetPermissionManager,
    activity_logger: GetAdminActivityLogger,
    Payload(data): Payload<UpdatesRequest>,
) -> ApiResponseResult {
    permissions.has_admin_permission("extensions.manage")?;
    let result =
        updater::set_updates(&state, &actor(&activity_logger), &data.package_name, data.enabled)
            .await
            .map(|()| json!({ "package_name": data.package_name, "updates_enabled": data.enabled }));
    respond(result)
}

#[derive(Deserialize)]
struct SkipRequest {
    package_name: String,
    version: Option<String>,
}

/// Sets or clears the skipped release version of an extension. Works on notify-only panels too.
async fn set_skip(
    state: GetState,
    permissions: GetPermissionManager,
    activity_logger: GetAdminActivityLogger,
    Payload(data): Payload<SkipRequest>,
) -> ApiResponseResult {
    permissions.has_admin_permission("extensions.manage")?;
    let result = updater::set_skipped_version(
        &state,
        &actor(&activity_logger),
        &data.package_name,
        data.version.as_deref(),
    )
    .await
    .map(|skipped_version| {
        json!({
            "package_name": data.package_name,
            "skipped_version": skipped_version,
        })
    });
    respond(result)
}

#[derive(Deserialize)]
struct TestTokenRequest {
    #[serde(default)]
    github_token: Option<String>,
}

/// Tests a provided GitHub token (without saving it) or the currently stored token.
async fn test_token(
    state: GetState,
    permissions: GetPermissionManager,
    Payload(data): Payload<TestTokenRequest>,
) -> ApiResponseResult {
    permissions.has_admin_permission("extensions.manage")?;
    respond(updater::test_token(&state, data.github_token.as_deref()).await)
}

#[derive(Deserialize)]
struct TestWebhookRequest {
    /// A draft URL to try, or `null`/empty to try the stored one.
    #[serde(default)]
    webhook_url: Option<String>,
}

/// Sends a test card to a draft webhook URL or the stored one. Saves nothing and touches no
/// update-detection state, so a test cannot suppress or replay a notification.
async fn test_discord_webhook(
    state: GetState,
    permissions: GetPermissionManager,
    Payload(data): Payload<TestWebhookRequest>,
) -> ApiResponseResult {
    permissions.has_admin_permission("extensions.manage")?;
    let raw = match data.webhook_url.as_deref().map(str::trim) {
        Some(raw) if !raw.is_empty() => raw.to_string(),
        _ => settings::load(&state).await?.discord_webhook_url,
    };
    if raw.is_empty() {
        return ApiResponse::error("no Discord webhook URL is configured".to_string())
            .with_status(StatusCode::BAD_REQUEST)
            .ok();
    }
    let webhook = match discord::validate_url(&raw) {
        Ok(webhook) => webhook,
        Err(err) => {
            return ApiResponse::error(err.to_string())
                .with_status(StatusCode::BAD_REQUEST)
                .ok();
        }
    };
    let updates_url = discord::updates_page(&state).await?;
    match discord::send_test(&webhook, &updates_url).await {
        Ok(()) => ApiResponse::new_serialized(json!({ "ok": true })).ok(),
        Err(err) => ApiResponse::error(err.to_string())
            .with_status(StatusCode::BAD_REQUEST)
            .ok(),
    }
}

async fn get_settings(state: GetState, permissions: GetPermissionManager) -> ApiResponseResult {
    permissions.has_admin_permission("extensions.read")?;
    let settings = settings::load(&state).await?;
    ApiResponse::new_serialized(json!({
        "settings": settings.admin_view(),
        "timezone": updater::panel_timezone(),
        "rate_limit": github::rate_limit(),
    }))
    .ok()
}

async fn put_settings(
    state: GetState,
    permissions: GetPermissionManager,
    activity_logger: GetAdminActivityLogger,
    Payload(data): Payload<Update>,
) -> ApiResponseResult {
    permissions.has_admin_permission("extensions.manage")?;
    if let Err(errors) = data.validate() {
        return ApiResponse::new_serialized(ApiError::new_strings_value(errors))
            .with_status(StatusCode::BAD_REQUEST)
            .ok();
    }
    let token_changed = data.github_token.is_some();
    let webhook_changed = data.discord_webhook_url.is_some();
    let view = {
        let mut panel_settings = state.settings.get_mut().await?;
        let stored: &mut Settings = panel_settings.get_mut_extension_settings(crate::PACKAGE)?;
        let effective_enabled = data.discord_enabled.unwrap_or(stored.discord_enabled);
        let effective_empty = match data.discord_webhook_url.as_deref().map(str::trim) {
            Some(url) => url.is_empty(),
            None => stored.discord_webhook_url.trim().is_empty(),
        };
        if effective_enabled && effective_empty {
            return ApiResponse::new_serialized(ApiError::new_strings_value(vec![
                "discord_enabled requires a Discord webhook URL".into(),
            ]))
            .with_status(StatusCode::BAD_REQUEST)
            .ok();
        }
        data.apply(stored);
        let view = stored.admin_view();
        panel_settings.save().await?;
        view
    };
    activity_logger
        .log(
            "settings:extensions:update",
            json!({
                "extension": crate::PACKAGE,
                "settings": {
                    "check_interval_hours": view.check_interval_hours,
                    "allow_prereleases": view.allow_prereleases,
                    "auto_update": view.auto_update,
                    "auto_update_hour": view.auto_update_hour,
                    "show_banner": view.show_banner,
                    "github_token_changed": token_changed,
                    "discord_enabled": view.discord_enabled,
                    "discord_webhook_changed": webhook_changed,
                },
            }),
        )
        .await;
    ApiResponse::new_serialized(json!({
        "settings": view,
        "timezone": updater::panel_timezone(),
        "rate_limit": github::rate_limit(),
    }))
    .ok()
}

pub fn router(state: &State) -> OpenApiRouter<State> {
    OpenApiRouter::new()
        .route("/overview", get(overview))
        .route("/summary", get(summary))
        .route("/check", post(check))
        .route("/update", post(update))
        .route("/rollback", post(rollback))
        .route("/updates", put(set_updates))
        .route("/skip", put(set_skip))
        .route("/test-token", post(test_token))
        .route("/test-discord-webhook", post(test_discord_webhook))
        .route("/settings", get(get_settings).put(put_settings))
        .with_state(state.clone())
}
