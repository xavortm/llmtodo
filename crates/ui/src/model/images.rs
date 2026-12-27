//! Pasted images before they reach the server (LLM-976): reading them,
//! naming them and linking them in a description.

use std::path::Path;
use std::sync::Arc;

use llmtodo_api_types::Attachment;
use llmtodo_core::images::{self, ImageType};
use sha2::Digest as _;

/// An image from the clipboard, before it has a name in the description.
#[derive(Clone, Debug)]
pub struct NewImage {
    /// The name of the file it was copied from. A screenshot has none.
    pub name: Option<String>,
    pub bytes: Arc<Vec<u8>>,
    pub format: ImageType,
}

/// What a paste of images holds.
#[derive(Clone, Debug)]
pub enum Pasted {
    Images(Vec<NewImage>),
    /// The clipboard holds an image the app cannot store, and why.
    Refused(String),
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
const EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "gif", "webp", "tif", "tiff", "bmp"];

/// True for a file a paste takes as an image, by its extension.
pub fn is_image_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| EXTENSIONS.iter().any(|x| x.eq_ignore_ascii_case(e)))
}

/// Reads a copied image file.
pub fn read_file(path: &Path) -> Result<NewImage, String> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let failed = |e: std::io::Error| format!("Could not read {name}: {e}");
    let size = std::fs::metadata(path).map_err(failed)?.len();
    // The size first, so a huge file is not read whole.
    if let Some(why) = images::too_big(usize::try_from(size).unwrap_or(usize::MAX)) {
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
    Ok(NewImage {
        name,
        bytes: Arc::new(bytes),
        format,
    })
}

/// Names `images` for a description that holds `text` and an issue that
/// holds the images `held`. Returns the Markdown to insert, one link per
/// line, and the images to send. One the issue already holds keeps its name
/// and is not sent again.
pub fn place(images: Vec<NewImage>, text: &str, held: &[Attachment]) -> (String, Vec<NamedImage>) {
    let mut links: Vec<String> = Vec::new();
    let mut send: Vec<NamedImage> = Vec::new();
    for image in images {
        let hash: String = sha2::Sha256::digest(image.bytes.as_slice())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let url = images::file_url(&hash);
        let attached = held
            .iter()
            .find(|a| a.url == url)
            .and_then(|a| a.title.clone());
        let known = attached
            .clone()
            .or_else(|| send.iter().find(|i| i.url == url).map(|i| i.name.clone()))
            .or_else(|| linked_name(text, &url));
        let name = known.unwrap_or_else(|| {
            images::image_name(image.name.as_deref(), image.format, |name| {
                held.iter().any(|a| a.title.as_deref() == Some(name))
                    || send.iter().any(|i| i.name == name)
                    || text.contains(&format!("[{name}]("))
            })
        });
        links.push(images::image_reference(&name, &hash));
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
