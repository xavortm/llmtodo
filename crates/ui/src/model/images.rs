//! Pasted images before they reach the server (LLM-976): reading them,
//! naming them and linking them in a description.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use llmtodo_core::images::{self, ImageType};
use sha2::Digest as _;

/// The images a paste brings, not read yet.
#[derive(Clone, Debug)]
pub enum Pasted {
    /// Copied image files.
    Files(Vec<PathBuf>),
    /// An image with no file, such as a screenshot.
    Bytes(Vec<u8>),
}

impl Pasted {
    /// Reads and checks the images, or says why the app cannot store one.
    /// It can take seconds, for big files and slow disks, so run it on a
    /// background thread.
    pub fn read(self) -> Result<Vec<NewImage>, String> {
        match self {
            Self::Files(paths) => paths.iter().map(|p| read_file(p)).collect(),
            Self::Bytes(bytes) => load(None, bytes).map(|i| vec![i]),
        }
    }
}

/// An image from the clipboard, before it has a name in the description.
#[derive(Clone, Debug)]
pub struct NewImage {
    /// The name of the file it was copied from. A screenshot has none.
    pub name: Option<String>,
    pub bytes: Arc<Vec<u8>>,
    pub format: ImageType,
    /// The SHA-256 of the bytes, which is its address on the server.
    pub hash: String,
}

/// An image with the name its link shows.
#[derive(Clone, Debug)]
pub struct NamedImage {
    pub name: String,
    pub bytes: Arc<Vec<u8>>,
    /// Its address on the server, which follows from its bytes.
    pub url: String,
}

const FORMATS: &str = "PNG, JPEG, GIF, WebP, TIFF and BMP";

/// The extensions of the image files a paste takes.
const STORED: &[&str] = &["png", "jpg", "jpeg", "gif", "webp"];
const CONVERTED: &[&str] = &["tif", "tiff", "bmp"];

/// The biggest TIFF or BMP file the app reads to make a PNG from it. They
/// are often not compressed, so the PNG is far smaller.
const MAX_CONVERTED_BYTES: u64 = 256 * 1024 * 1024;

fn has_extension(path: &Path, list: &[&str]) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| list.iter().any(|x| x.eq_ignore_ascii_case(e)))
}

/// True for a file a paste takes as an image, by its extension.
pub fn is_image_file(path: &Path) -> bool {
    has_extension(path, STORED) || has_extension(path, CONVERTED)
}

/// Reads a copied image file.
fn read_file(path: &Path) -> Result<NewImage, String> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let failed = |e: std::io::Error| format!("Could not read {name}: {e}");
    let size = std::fs::metadata(path).map_err(failed)?.len();
    // The size first, so a huge file is not read whole. `load` checks what a
    // TIFF or BMP becomes.
    let fits = has_extension(path, CONVERTED) && size <= MAX_CONVERTED_BYTES;
    let size = usize::try_from(size).unwrap_or(usize::MAX);
    if let Some(why) = images::too_big(size).filter(|_| !fits) {
        return Err(format!("Could not paste {name}: {why}"));
    }
    let bytes = std::fs::read(path).map_err(failed)?;
    load(Some(name), bytes)
}

/// Checks an image. TIFF, which macOS apps such as Preview copy, and BMP
/// become PNG: browsers do not show TIFF, and both are large.
pub fn load(name: Option<String>, bytes: Vec<u8>) -> Result<NewImage, String> {
    let what = name.as_deref().unwrap_or("the image").to_string();
    let (name, bytes, format) = match ImageType::of(&bytes) {
        Some(format) => (name, bytes, format),
        None => {
            let decoded = image::load_from_memory(&bytes)
                .map_err(|_| format!("Could not paste {what}: the app takes {FORMATS} images"))?;
            let mut png = std::io::Cursor::new(Vec::new());
            decoded
                .write_to(&mut png, image::ImageFormat::Png)
                .map_err(|e| format!("Could not paste {what}: {e}"))?;
            let name = name.map(|n| match n.rsplit_once('.') {
                Some((stem, _)) => format!("{stem}.png"),
                None => n,
            });
            (name, png.into_inner(), ImageType::Png)
        }
    };
    if let Some(why) = images::too_big(bytes.len()) {
        return Err(format!("Could not paste {what}: {why}"));
    }
    let hash = sha2::Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Ok(NewImage {
        name,
        bytes: Arc::new(bytes),
        format,
        hash,
    })
}

/// Names `images` for a description that holds `text` and an issue that
/// holds the images `held`, as names and addresses. Returns the Markdown to insert, one link per
/// line, and the images to send. One the issue already holds keeps its name
/// and is not sent again.
pub fn place(
    images: Vec<NewImage>,
    text: &str,
    held: &[(&str, &str)],
) -> (String, Vec<NamedImage>) {
    let mut links: Vec<String> = Vec::new();
    let mut send: Vec<NamedImage> = Vec::new();
    for image in images {
        let url = images::file_url(&image.hash);
        let attached = held
            .iter()
            .find(|(_, held)| *held == url)
            .map(|(name, _)| name.to_string());
        let known = attached
            .clone()
            .or_else(|| send.iter().find(|i| i.url == url).map(|i| i.name.clone()))
            .or_else(|| linked_name(text, &url));
        let name = known.unwrap_or_else(|| {
            images::image_name(image.name.as_deref(), image.format, |name| {
                held.iter().any(|(held, _)| *held == name)
                    || send.iter().any(|i| i.name == name)
                    || text.contains(&format!("[{name}]("))
            })
        });
        links.push(images::image_reference(&name, &image.hash));
        if attached.is_none() && !send.iter().any(|i| i.url == url) {
            send.push(NamedImage {
                name,
                bytes: image.bytes,
                url,
            });
        }
    }
    (links.join("\n"), send)
}

/// The text of the first link to `url`, such as an image that is still on
/// its way to the server.
fn linked_name(text: &str, url: &str) -> Option<String> {
    let end = text.find(&format!("]({url})"))?;
    let start = text[..end].rfind('[')? + 1;
    Some(text[start..end].to_string()).filter(|n| !n.is_empty() && !n.contains('\n'))
}
