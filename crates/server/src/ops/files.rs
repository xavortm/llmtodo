//! Stored files, and the images attached to issues (LLM-976).

use std::path::Path;

use base64::Engine;
use llmtodo_api_types::*;
use llmtodo_core::images::{self, ImageType, MAX_IMAGES_BYTES};
use serde_json::json;
use sha2::Digest;

use crate::db::new_id;
use crate::error::{ApiError, ApiResult};
use crate::state::Write;
use crate::store::backend::Conn;
use crate::store::{self, issues};

/// Stores `bytes` under their hash and returns it. The same bytes again
/// change nothing. `source` is the URL they came from, if any.
pub async fn put(
    c: &mut Conn,
    data_dir: &Path,
    bytes: Vec<u8>,
    mime: Option<String>,
    source: Option<&str>,
) -> ApiResult<String> {
    let hash = hex::encode(sha2::Sha256::digest(&bytes));
    let size = bytes.len() as i64;
    // A shared database keeps the bytes, so every server can serve them
    // (LLM-458). SQLite keeps them in `files/`.
    let content = if c.is_postgres() {
        Some(bytes)
    } else {
        write_file(data_dir, &hash, bytes).await?;
        None
    };
    store::files::insert(c, &hash, mime, size, source, content).await?;
    Ok(hash)
}

/// Writes a file into `files/` in one step: a crash halfway leaves no short
/// file under a hash it does not have.
async fn write_file(data_dir: &Path, hash: &str, bytes: Vec<u8>) -> ApiResult<()> {
    let path = data_dir.join("files").join(hash);
    let partial = data_dir.join(format!(".file-{}", new_id()));
    tokio::task::spawn_blocking(move || {
        if path.exists() {
            return Ok(());
        }
        std::fs::create_dir_all(path.parent().expect("the files folder"))?;
        std::fs::write(&partial, &bytes)
            .and_then(|_| std::fs::rename(&partial, &path))
            .inspect_err(|_| {
                std::fs::remove_file(&partial).ok();
            })
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(|e: std::io::Error| ApiError::internal(format!("could not store the file: {e}")))
}

/// Stores an image and attaches it to an issue. Returns the attachment's ID.
pub async fn attach_image(w: &mut Write<'_>, r: &str, req: UploadImage) -> ApiResult<String> {
    let row = issues::resolve_live(w.c(), r).await?;
    add_image(w, &row.id, req).await
}

/// Stores the images a new issue brings, and attaches them.
pub async fn attach_images(
    w: &mut Write<'_>,
    issue_id: &str,
    images: Vec<UploadImage>,
) -> ApiResult<()> {
    // Four base64 characters hold three bytes.
    let total: usize = images.iter().map(|i| i.data.len() / 4 * 3).sum();
    if total > MAX_IMAGES_BYTES {
        return Err(refused(format!(
            "the images of one new issue can be {} MB together",
            MAX_IMAGES_BYTES / (1024 * 1024)
        )));
    }
    for image in images {
        add_image(w, issue_id, image).await?;
    }
    Ok(())
}

async fn add_image(w: &mut Write<'_>, issue_id: &str, req: UploadImage) -> ApiResult<String> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(req.data.as_bytes())
        .map_err(|e| refused(format!("the image data is not base64: {e}")))?;
    if let Some(reason) = images::too_big(bytes.len()) {
        return Err(refused(reason));
    }
    let format = ImageType::of(&bytes)
        .ok_or_else(|| refused("the file is not a PNG, JPEG, GIF or WebP image".into()))?;
    let size = bytes.len();
    let data_dir = w.data_dir().to_path_buf();
    let hash = put(w.c(), &data_dir, bytes, Some(format.mime().into()), None).await?;
    let url = images::file_url(&hash);
    // The same image again keeps its attachment and its name.
    if let Some(id) = store::attachments::id_by_url(w.c(), issue_id, &url).await? {
        return Ok(id);
    }
    let held = store::attachments::attachments(w.c(), issue_id).await?;
    let name = images::image_name(req.name.as_deref(), format, |name| {
        held.iter().any(|a| a.title.as_deref() == Some(name))
    });
    super::attachments::attach(
        w,
        issue_id,
        &url,
        Some(&name),
        Some(AttachmentKind::File),
        "manual",
        json!({ "mime": format.mime(), "size": size }),
    )
    .await
}

fn refused(reason: String) -> ApiError {
    ApiError::validation(reason).with_details(json!({ "field": "data", "rule": "image" }))
}
