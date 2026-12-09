//! Images enter a session frozen. A message stores an image by path and the
//! request reads it when sent, so a screenshot the model took to
//! `/tmp/scr.png` and later overwrote would change the history under it: the
//! prompt cache breaks there, and the model is shown a picture it never saw.
//! Here every image is copied once, as it enters the history, under its
//! content hash in `$BP_HOME/images` — scaled down first to what a vision
//! model looks at, since every later request carries it again in full.

use async_trait::async_trait;
use bp_core::hooks::{Hooks, ToolCallView};
use bp_core::ToolOutput;
use bp_types::{Message, Part};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::ImageFormat;
use sha2::{Digest, Sha256};
use std::io::Cursor;
use std::path::{Path, PathBuf};

/// The longest edge kept: what the vision models resize to themselves, so
/// pixels past it are bytes on every request for nothing.
pub const MAX_EDGE: u32 = 1568;

/// The frozen copy of the image at `path`: its path and mime type. `None` when
/// the file cannot be read or stored, and the caller keeps the original.
pub fn freeze(dir: &Path, path: &str, mime: &str) -> Option<(String, String)> {
    if Path::new(path).starts_with(dir) {
        return Some((path.to_string(), mime.to_string()));
    }
    let bytes = std::fs::read(path).ok()?;
    let bytes = scaled(&bytes, mime).unwrap_or(bytes);
    let ext = match mime {
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => "png",
    };
    let dest = dir.join(format!("{:x}.{ext}", Sha256::digest(&bytes)));
    if !dest.exists() {
        std::fs::create_dir_all(dir).ok()?;
        let tmp = dir.join(format!(".{}.{}", std::process::id(), dest.file_name()?.to_string_lossy()));
        std::fs::write(&tmp, &bytes).ok()?;
        std::fs::rename(&tmp, &dest).ok()?;
    }
    Some((dest.to_string_lossy().into_owned(), mime.to_string()))
}

/// The image re-encoded with its long edge at [`MAX_EDGE`], in its own format —
/// a screenshot stays a PNG, its text sharp. `None` when it is no larger than
/// that, is in a format not decoded here (gif, webp), or would not shrink.
fn scaled(bytes: &[u8], mime: &str) -> Option<Vec<u8>> {
    let format = match mime {
        "image/png" => ImageFormat::Png,
        "image/jpeg" => ImageFormat::Jpeg,
        _ => return None,
    };
    let img = image::load_from_memory_with_format(bytes, format).ok()?;
    if img.width().max(img.height()) <= MAX_EDGE {
        return None;
    }
    let img = img.resize(MAX_EDGE, MAX_EDGE, FilterType::Lanczos3);
    let mut out = Cursor::new(Vec::new());
    match format {
        ImageFormat::Jpeg => JpegEncoder::new_with_quality(&mut out, 85).encode_image(&img.to_rgb8()),
        _ => img.write_to(&mut out, ImageFormat::Png),
    }
    .ok()?;
    let out = out.into_inner();
    (out.len() < bytes.len()).then_some(out)
}

/// Freezes the images of user messages and of tool results (`read` on a
/// screenshot) before they join the history.
pub struct FrozenImages {
    pub dir: PathBuf,
}

impl FrozenImages {
    async fn freeze(&self, path: &str, mime: &str) -> Option<(String, String)> {
        let (dir, path, mime) = (self.dir.clone(), path.to_string(), mime.to_string());
        tokio::task::spawn_blocking(move || freeze(&dir, &path, &mime)).await.ok().flatten()
    }
}

#[async_trait]
impl Hooks for FrozenImages {
    async fn on_user_message(&self, m: &mut Message) {
        for p in &mut m.parts {
            if let Part::Image { path, mime } = p {
                if let Some((fp, fm)) = self.freeze(path, mime).await {
                    (*path, *mime) = (fp, fm);
                }
            }
        }
    }

    async fn after_tool(&self, _call: &ToolCallView<'_>, out: &mut ToolOutput) {
        for (path, mime) in &mut out.images {
            if let Some((fp, fm)) = self.freeze(path, mime).await {
                (*path, *mime) = (fp, fm);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(w: u32, h: u32) -> Vec<u8> {
        let img = image::RgbImage::from_fn(w, h, |x, y| image::Rgb([(x % 256) as u8, (y % 256) as u8, 128]));
        let mut out = std::io::Cursor::new(Vec::new());
        img.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    #[test]
    fn a_large_screenshot_is_scaled_to_the_long_edge() {
        let t = tempfile::tempdir().unwrap();
        let (src, store) = (t.path().join("scr.png"), t.path().join("images"));
        std::fs::write(&src, png(3000, 1000)).unwrap();
        let (path, mime) = freeze(&store, src.to_str().unwrap(), "image/png").unwrap();
        assert_eq!(mime, "image/png");
        assert!(Path::new(&path).starts_with(&store));
        let img = image::open(&path).unwrap();
        assert_eq!((img.width(), img.height()), (MAX_EDGE, 523));
    }

    #[test]
    fn a_small_image_keeps_its_bytes_and_the_copy_outlives_the_original() {
        let t = tempfile::tempdir().unwrap();
        let (src, store) = (t.path().join("scr.png"), t.path().join("images"));
        let bytes = png(40, 30);
        std::fs::write(&src, &bytes).unwrap();
        let (path, _) = freeze(&store, src.to_str().unwrap(), "image/png").unwrap();
        // The model takes the next screenshot to the same name.
        std::fs::write(&src, png(50, 50)).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        // The same picture lands on the same file.
        std::fs::write(&src, &bytes).unwrap();
        assert_eq!(freeze(&store, src.to_str().unwrap(), "image/png").unwrap().0, path);
        // An image already frozen is left where it is.
        assert_eq!(freeze(&store, &path, "image/png").unwrap().0, path);
    }

    #[test]
    fn a_format_it_cannot_decode_is_copied_as_it_is() {
        let t = tempfile::tempdir().unwrap();
        let (src, store) = (t.path().join("a.gif"), t.path().join("images"));
        std::fs::write(&src, b"GIF89a-not-really").unwrap();
        let (path, mime) = freeze(&store, src.to_str().unwrap(), "image/gif").unwrap();
        assert_eq!(mime, "image/gif");
        assert!(path.ends_with(".gif"));
        assert_eq!(std::fs::read(&path).unwrap(), b"GIF89a-not-really");
    }

    #[test]
    fn a_missing_file_is_left_to_the_caller() {
        let t = tempfile::tempdir().unwrap();
        assert!(freeze(&t.path().join("images"), "/nonexistent/x.png", "image/png").is_none());
    }

    #[tokio::test]
    async fn a_pasted_image_is_frozen_before_it_joins_the_history() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("paste.png");
        std::fs::write(&src, png(10, 10)).unwrap();
        let hook = FrozenImages { dir: t.path().join("images") };
        let mut m = Message::user("look");
        m.parts.push(Part::Image { path: src.to_str().unwrap().into(), mime: "image/png".into() });
        hook.on_user_message(&mut m).await;
        let Part::Image { path, .. } = &m.parts[1] else { panic!("image kept") };
        assert!(Path::new(path).starts_with(t.path().join("images")));
    }
}
