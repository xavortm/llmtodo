//! Stored files, and the images attached to issues (LLM-976).

use std::path::Path;

use base64::Engine;
use llmtodo_api_types::*;
use llmtodo_core::images::{self, ImageType, MAX_IMAGES_BYTES};
use serde_json::json;
use sha2::Digest;

use crate::db::new_id;
use crate::error::{ApiError, ApiResult};
use crate::state::{AppState, Write};
use crate::store;
use crate::store::backend::Conn;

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

/// An image the server holds, not yet attached to an issue.
pub struct StoredImage {
    name: Option<String>,
    hash: String,
    format: ImageType,
    size: usize,
}

/// Checks uploaded images and stores their bytes. It runs before the write
/// that attaches them: that write holds a lock on the whole database, and a
/// slow upload to a shared one would keep every laptop waiting. When the
/// write then fails, the bytes stay under their hash and harm nothing.
pub async fn store_images(st: &AppState, images: Vec<UploadImage>) -> ApiResult<Vec<StoredImage>> {
    if images.is_empty() {
        return Ok(Vec::new());
    }
    let mut checked = Vec::new();
    for image in images {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(image.data.as_bytes())
            .map_err(|e| refused(format!("the image data is not base64: {e}")))?;
        if let Some(reason) = images::too_big(bytes.len()) {
            return Err(refused(reason));
        }
        let format = ImageType::of(&bytes)
            .ok_or_else(|| refused("the file is not a PNG, JPEG, GIF or WebP image".into()))?;
        checked.push((image.name, format, bytes));
    }
    if checked.iter().map(|(_, _, b)| b.len()).sum::<usize>() > MAX_IMAGES_BYTES {
        return Err(refused(format!(
            "the images of one new issue can be {} MB together",
            MAX_IMAGES_BYTES / (1024 * 1024)
        )));
    }
    let _guard = st.writable().await?;
    let mut stored = Vec::new();
    for (name, format, bytes) in checked {
        let size = bytes.len();
        let mut c = st.pool().acquire().await?;
        let mime = Some(format.mime().to_string());
        let hash = put(&mut c, &st.data_dir, bytes, mime, None).await?;
        stored.push(StoredImage {
            name,
            hash,
            format,
            size,
        });
    }
    Ok(stored)
}

/// Attaches a stored image to an issue. Returns the attachment's ID.
pub async fn attach_image(
    w: &mut Write<'_>,
    issue_id: &str,
    image: StoredImage,
) -> ApiResult<String> {
    let url = images::file_url(&image.hash);
    // The same image again keeps its attachment and its name.
    if let Some(id) = store::attachments::id_by_url(w.c(), issue_id, &url).await? {
        return Ok(id);
    }
    let held = store::attachments::attachments(w.c(), issue_id).await?;
    let name = images::image_name(image.name.as_deref(), image.format, |name| {
        held.iter().any(|a| a.title.as_deref() == Some(name))
    });
    super::attachments::attach(
        w,
        issue_id,
        &url,
        Some(&name),
        Some(AttachmentKind::File),
        "manual",
        json!({ "mime": image.format.mime(), "size": image.size }),
    )
    .await
}

/// The ID of a stored file's attachment to an issue. It follows from both,
/// so an image attached offline has the same ID after the replay, and a
/// change made to it offline, such as its removal, still finds it.
pub fn attachment_id(issue_id: &str, url: &str) -> String {
    let hash = sha2::Sha256::digest(format!("{issue_id} {url}"));
    let bytes: [u8; 16] = hash[..16].try_into().expect("a SHA-256 has 32 bytes");
    uuid::Builder::from_random_bytes(bytes)
        .into_uuid()
        .to_string()
}

fn refused(reason: String) -> ApiError {
    ApiError::validation(reason).with_details(json!({ "field": "data", "rule": "image" }))
}
