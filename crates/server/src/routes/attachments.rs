//! Links and files attached to issues.

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use llmtodo_api_types::*;
use serde_json::json;

use crate::error::{ApiError, ApiResult};
use crate::ops;
use crate::state::{AppState, Ctx, Write};
use crate::store::attachments;

pub async fn attach(
    State(st): State<AppState>,
    ctx: Ctx,
    Path(r): Path<String>,
    Json(req): Json<CreateAttachment>,
) -> ApiResult<Json<Attachment>> {
    let mut w = Write::begin(&st, &ctx).await?;
    let id = ops::attachments::add(&mut w, &r, req).await?;
    w.commit().await?;
    let mut c = st.pool().acquire().await?;
    Ok(Json(attachments::attachment_by_id(&mut c, &id).await?.1))
}

/// Stores an image and attaches it to an issue (LLM-976).
pub async fn attach_image(
    State(st): State<AppState>,
    ctx: Ctx,
    Path(r): Path<String>,
    req: Result<Json<UploadImage>, JsonRejection>,
) -> ApiResult<Json<Attachment>> {
    let Json(req) = req.map_err(|e| match e {
        JsonRejection::BytesRejection(_) => ApiError::validation(format!(
            "the image is too big: the limit is {} MB",
            llmtodo_core::MAX_IMAGE_BYTES / (1024 * 1024)
        )),
        e => ApiError::bad_request(e.body_text()),
    })?;
    // An unknown issue is refused before its image is stored.
    crate::store::issues::resolve_live(&mut st.pool().acquire().await?, &r).await?;
    let stored = ops::files::store_images(&st, vec![req]).await?;
    let mut w = Write::begin(&st, &ctx).await?;
    let issue = crate::store::issues::resolve_live(w.c(), &r).await?;
    let mut id = String::new();
    for image in stored {
        id = ops::files::attach_image(&mut w, &issue.id, image).await?;
    }
    w.commit().await?;
    let mut c = st.pool().acquire().await?;
    Ok(Json(attachments::attachment_by_id(&mut c, &id).await?.1))
}

pub async fn detach(
    State(st): State<AppState>,
    ctx: Ctx,
    Path(id): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    let mut w = Write::begin(&st, &ctx).await?;
    ops::attachments::detach(&mut w, &id).await?;
    w.commit().await?;
    Ok(Json(json!({ "deleted": id })))
}
