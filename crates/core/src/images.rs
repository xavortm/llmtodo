//! Images stored on the server and attached to issues (LLM-976).
//!
//! The server, the CLI and the app share these rules, so an image pasted in
//! the app gets the name, the size limit and the Markdown reference the
//! server would give it.

/// The path of a stored file on the server, before its hash.
pub const FILES_PATH: &str = "/v1/files/";

/// The biggest image, in bytes. A screenshot of a 6K screen fits.
pub const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;

/// The most bytes of images one new issue can bring. In base64 they still
/// fit in the 64 MiB body the server reads.
pub const MAX_IMAGES_BYTES: usize = 40 * 1024 * 1024;

/// The longest image name, in characters.
const MAX_IMAGE_NAME: usize = 120;

/// The image formats the server stores. SVG is not one: it can hold a
/// script, which a browser would run on the server's address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageType {
    Png,
    Jpeg,
    Gif,
    Webp,
}

impl ImageType {
    /// The format of `bytes`, from their first bytes. A file name or a
    /// caller's word does not count.
    pub fn of(bytes: &[u8]) -> Option<Self> {
        if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            Some(Self::Png)
        } else if bytes.starts_with(b"\xff\xd8\xff") {
            Some(Self::Jpeg)
        } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
            Some(Self::Gif)
        } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
            Some(Self::Webp)
        } else {
            None
        }
    }

    pub fn mime(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Gif => "image/gif",
            Self::Webp => "image/webp",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
            Self::Gif => "gif",
            Self::Webp => "webp",
        }
    }

    fn matches(self, extension: &str) -> bool {
        extension.eq_ignore_ascii_case(self.extension())
            || (self == Self::Jpeg && extension.eq_ignore_ascii_case("jpeg"))
    }
}

/// Why `size` bytes cannot be stored as one image, or `None` when they fit.
pub fn too_big(size: usize) -> Option<String> {
    (size > MAX_IMAGE_BYTES).then(|| {
        format!(
            "the image is {:.1} MB, and the limit is {} MB",
            size as f64 / (1024. * 1024.),
            MAX_IMAGE_BYTES / (1024 * 1024)
        )
    })
}

/// A free name for an image: `wanted` when no other image has it, else
/// `shot-2.png`, `shot-3.png` and so on. An image with no name of its own,
/// such as a screenshot from the clipboard, is `image-1.png`.
pub fn image_name(wanted: Option<&str>, format: ImageType, taken: impl Fn(&str) -> bool) -> String {
    let (stem, extension, first) = match wanted.map(clean).filter(|n| !n.is_empty()) {
        Some(name) => {
            let (stem, extension) = match name.rsplit_once('.') {
                Some((stem, ext)) if !stem.is_empty() && format.matches(ext) => {
                    (stem.to_string(), ext.to_string())
                }
                _ => (name, format.extension().to_string()),
            };
            let room = MAX_IMAGE_NAME - 10;
            let stem: String = stem.chars().take(room).collect();
            let plain = format!("{stem}.{extension}");
            if !taken(&plain) {
                return plain;
            }
            (stem, extension, 2)
        }
        None => ("image".to_string(), format.extension().to_string(), 1),
    };
    (first..)
        .map(|n| format!("{stem}-{n}.{extension}"))
        .find(|name| !taken(name))
        .expect("numbers do not run out")
}

/// The last part of a path, without the characters that would end or style
/// the text of a Markdown link.
fn clean(name: &str) -> String {
    let last = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let safe: String = last
        .chars()
        .map(|c| match c {
            '[' | ']' | '`' | '*' | '<' | '>' => '-',
            c if c.is_control() => '-',
            c => c,
        })
        .collect();
    safe.trim().to_string()
}

/// The address of a stored file, such as `/v1/files/0f3a…`.
pub fn file_url(hash: &str) -> String {
    format!("{FILES_PATH}{hash}")
}

/// The Markdown that names a stored image in a description, such as
/// `[image-1.png](/v1/files/0f3a…)`. It is a link, not an embedded image:
/// the image itself shows under the description.
pub fn image_reference(name: &str, hash: &str) -> String {
    format!("[{name}]({})", file_url(hash))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\nrest";

    fn free(_: &str) -> bool {
        false
    }

    #[test]
    fn the_bytes_decide_the_format() {
        assert_eq!(ImageType::of(PNG), Some(ImageType::Png));
        assert_eq!(ImageType::of(b"\xff\xd8\xff\xe0"), Some(ImageType::Jpeg));
        assert_eq!(ImageType::of(b"GIF89a.."), Some(ImageType::Gif));
        assert_eq!(
            ImageType::of(b"RIFF\0\0\0\0WEBPVP8 "),
            Some(ImageType::Webp)
        );
        assert_eq!(ImageType::of(b"RIFF\0\0\0\0WAVE"), None);
        assert_eq!(ImageType::of(b"<svg onload=\"x()\">"), None);
        assert_eq!(ImageType::of(b""), None);
    }

    #[test]
    fn a_clipboard_image_gets_the_next_number() {
        assert_eq!(image_name(None, ImageType::Png, free), "image-1.png");
        let taken = |n: &str| ["image-1.png", "image-2.png"].contains(&n);
        assert_eq!(image_name(None, ImageType::Png, taken), "image-3.png");
        // A blank name counts as none.
        assert_eq!(image_name(Some(" "), ImageType::Gif, free), "image-1.gif");
    }

    #[test]
    fn a_file_keeps_its_name_until_it_is_taken() {
        let name = |n: &str| image_name(Some(n), ImageType::Jpeg, free);
        assert_eq!(name("/tmp/Login page.JPEG"), "Login page.JPEG");
        assert_eq!(name("photo.jpg"), "photo.jpg");
        // The bytes are a JPEG, so the name says so.
        assert_eq!(name("photo.png"), "photo.png.jpg");
        assert_eq!(name(".jpg"), ".jpg.jpg");
        let taken = |n: &str| ["shot.png", "shot-2.png"].contains(&n);
        assert_eq!(
            image_name(Some("shot.png"), ImageType::Png, taken),
            "shot-3.png"
        );
        let long = image_name(Some(&"é".repeat(500)), ImageType::Png, free);
        assert!(long.chars().count() <= MAX_IMAGE_NAME && long.ends_with("é.png"));
    }

    #[test]
    fn a_name_cannot_break_its_reference() {
        let name = image_name(Some("a](x) [b*`\n.png"), ImageType::Png, free);
        assert_eq!(name, "a-(x) -b---.png");
        assert_eq!(
            image_reference(&name, "abc"),
            "[a-(x) -b---.png](/v1/files/abc)"
        );
    }

    #[test]
    fn the_size_limit_names_both_sizes() {
        assert_eq!(too_big(MAX_IMAGE_BYTES), None);
        assert_eq!(
            too_big(25 * 1024 * 1024).unwrap(),
            "the image is 25.0 MB, and the limit is 20 MB"
        );
    }
}
