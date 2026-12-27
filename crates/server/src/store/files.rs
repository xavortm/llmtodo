//! Stored files, by the hash of their bytes.

use crate::db::now;
use crate::error::ApiResult;
use crate::store::backend;
use crate::store::backend::Conn;

/// Records a file. `content` holds its bytes on a shared database, so every
/// server can serve it, and is `None` on SQLite, which keeps them in the
/// data folder's `files/`. `source` is the URL the file came from, if any.
pub async fn insert(
    c: &mut Conn,
    hash: &str,
    mime: Option<String>,
    size: i64,
    source: Option<&str>,
    content: Option<Vec<u8>>,
) -> ApiResult<()> {
    backend::query("INSERT INTO files (hash, mime, size, original_url, created_at, content) VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT (hash) DO UPDATE SET original_url = coalesce(files.original_url, excluded.original_url), content = coalesce(files.content, excluded.content)")
        .bind(hash)
        .bind(mime)
        .bind(size)
        .bind(source)
        .bind(now())
        .bind(content)
        .execute(&mut *c)
        .await?;
    Ok(())
}

/// A file's bytes, when the database holds them.
pub async fn content(c: &mut Conn, hash: &str) -> ApiResult<Option<Vec<u8>>> {
    Ok(
        backend::query_scalar::<Option<Vec<u8>>>("SELECT content FROM files WHERE hash = ?")
            .bind(hash)
            .fetch_optional(&mut *c)
            .await?
            .flatten(),
    )
}

pub async fn mime(c: &mut Conn, hash: &str) -> ApiResult<Option<Option<String>>> {
    Ok(
        backend::query_scalar("SELECT mime FROM files WHERE hash = ?")
            .bind(hash)
            .fetch_optional(&mut *c)
            .await?,
    )
}
