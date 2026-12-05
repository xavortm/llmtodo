//! Workspace settings.

use llmtodo_api_types::*;

use crate::db;
use crate::error::{ApiError, ApiResult};
use crate::state::{AppState, Write};
use crate::store;

pub async fn read(st: &AppState) -> ApiResult<Settings> {
    let get = |k: &'static str| {
        let pool = st.pool().clone();
        async move { db::get_setting(&pool, k).await }
    };
    Ok(Settings {
        workspace_name: get("workspace_name")
            .await?
            .unwrap_or_else(|| "llmtodo".into()),
        default_team: get("default_team").await?.filter(|s| !s.is_empty()),
        github_poll_seconds: get("github_poll_seconds")
            .await?
            .and_then(|s| s.parse().ok())
            .unwrap_or(300),
        sync_folder: get("sync_folder").await?.filter(|s| !s.is_empty()),
        model_prices: crate::store::usage::prices(&mut st.pool().acquire().await?).await?,
    })
}

pub async fn update(w: &mut Write<'_>, req: UpdateSettings) -> ApiResult<()> {
    // Statuses, teams and the default team are cached per write.
    w.catalog_changed();
    if let Some(v) = &req.workspace_name {
        let v = llmtodo_core::single_line("workspace name", v, llmtodo_core::MAX_NAME)?;
        if v.is_empty() {
            return Err(ApiError::validation("the workspace name is empty"));
        }
        db::set_setting(w.c(), "workspace_name", v).await?;
    }
    if let Some(v) = &req.default_team {
        let v = v.trim();
        let key = if v.is_empty() {
            String::new()
        } else {
            crate::store::teams::team_row(w.c(), v).await?.key
        };
        db::set_setting(w.c(), "default_team", &key).await?;
    }
    if let Some(v) = req.github_poll_seconds {
        if v < 60 {
            return Err(ApiError::validation(
                "GitHub poll interval must be at least 60 seconds",
            ));
        }
        db::set_setting(w.c(), "github_poll_seconds", &v.to_string()).await?;
    }
    if let Some(v) = &req.sync_folder {
        // Empty clears it. Sync resolves `~/` itself, and a relative path
        // would depend on where the server started (LLM-871).
        let v = v.trim();
        if !v.is_empty() && !v.starts_with("~/") && !std::path::Path::new(v).is_absolute() {
            return Err(ApiError::validation(format!(
                "the sync folder must be an absolute path, such as ~/Dropbox/llmtodo, not {v:?}"
            )));
        }
        db::set_setting(w.c(), "sync_folder", v).await?;
    }
    if let Some(new) = &req.model_prices {
        if new.keys().any(|m| m.trim().is_empty()) {
            return Err(ApiError::validation("a model price needs a model name"));
        }
        if new.values().any(|p| !p.in_range()) {
            return Err(ApiError::validation(format!(
                "prices must be from 0 to {MAX_MODEL_PRICE} USD per million tokens"
            )));
        }
        let raw: Option<String> = store::settings::model_prices_raw(w.c()).await?;
        let mut stored: std::collections::BTreeMap<String, ModelPrice> = raw
            .and_then(|r| serde_json::from_str(&r).ok())
            .unwrap_or_default();
        // A stored price out of range, saved before LLM-875, goes.
        stored.retain(|_, p| p.in_range());
        stored.extend(new.clone());
        db::set_setting(w.c(), "model_prices", &serde_json::to_string(&stored)?).await?;
    }
    w.event(
        EntityType::Settings,
        "00000000-0000-0000-0000-000000000000",
        None,
        ActivityField::Settings,
        None,
        serde_json::to_value(&req).ok(),
    )
    .await?;

    Ok(())
}
