use std::collections::HashMap;
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};

use image::codecs::gif::GifDecoder;
use image::imageops::FilterType;
use image::{AnimationDecoder, DynamicImage, GenericImageView};
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

const MAX_DISPLAY_W: f32 = 340.0;
const MAX_DISPLAY_H: f32 = 320.0;
const MAX_STATIC_DECODE_DIM: u32 = 720;
const MAX_GIF_DECODE_DIM: u32 = 440;
const MAX_GIF_FRAMES: usize = 200;

pub enum CachedMedia {
    Static {
        image: Image,
        display_w: f32,
        display_h: f32,
    },
    Animated {
        frames: Vec<(Image, u32)>,
        total_ms: u64,
        display_w: f32,
        display_h: f32,
    },
    Failed,
}

impl CachedMedia {
    pub fn frame_at(&self, elapsed_ms: u64) -> Option<(Image, f32, f32, bool)> {
        match self {
            CachedMedia::Static {
                image,
                display_w,
                display_h,
            } => Some((image.clone(), *display_w, *display_h, false)),
            CachedMedia::Animated {
                frames,
                total_ms,
                display_w,
                display_h,
            } => {
                if frames.is_empty() {
                    return None;
                }
                let t = if *total_ms == 0 {
                    0
                } else {
                    elapsed_ms % *total_ms
                };
                let mut acc = 0u64;
                for (img, delay) in frames {
                    acc += *delay as u64;
                    if t < acc {
                        return Some((img.clone(), *display_w, *display_h, frames.len() > 1));
                    }
                }
                Some((
                    frames[0].0.clone(),
                    *display_w,
                    *display_h,
                    frames.len() > 1,
                ))
            }
            CachedMedia::Failed => None,
        }
    }
}

#[derive(Default)]
pub struct MediaCache {
    entries: HashMap<String, CachedMedia>,
}

impl MediaCache {
    pub fn get_or_load(&mut self, path: &str) -> &CachedMedia {
        if !self.entries.contains_key(path) {
            let loaded = decode_media(Path::new(path));
            self.entries.insert(path.to_string(), loaded);
        }
        self.entries.get(path).unwrap()
    }
}

fn fit_display_size(w: u32, h: u32) -> (f32, f32) {
    if w == 0 || h == 0 {
        return (200.0, 150.0);
    }
    let wf = w as f32;
    let hf = h as f32;
    let scale = (MAX_DISPLAY_W / wf).min(MAX_DISPLAY_H / hf).min(1.0);
    ((wf * scale).max(64.0), (hf * scale).max(48.0))
}

fn rgba_to_slint_image(rgba: &image::RgbaImage) -> Image {
    let (w, h) = rgba.dimensions();
    let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(rgba.as_raw(), w, h);
    Image::from_rgba8(buf)
}

fn decode_media(path: &Path) -> CachedMedia {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    if ext == "gif" {
        if let Some(anim) = decode_gif(path) {
            return anim;
        }
    }

    match image::open(path) {
        Ok(img) => {
            let (orig_w, orig_h) = img.dimensions();
            let (display_w, display_h) = fit_display_size(orig_w, orig_h);
            let resized = if orig_w > MAX_STATIC_DECODE_DIM || orig_h > MAX_STATIC_DECODE_DIM {
                img.resize(MAX_STATIC_DECODE_DIM, MAX_STATIC_DECODE_DIM, FilterType::Triangle)
            } else {
                img
            };
            let rgba = resized.to_rgba8();
            CachedMedia::Static {
                image: rgba_to_slint_image(&rgba),
                display_w,
                display_h,
            }
        }
        Err(_) => CachedMedia::Failed,
    }
}

fn decode_gif(path: &Path) -> Option<CachedMedia> {
    let file = File::open(path).ok()?;
    let decoder = GifDecoder::new(BufReader::new(file)).ok()?;
    let raw_frames = decoder.into_frames().take(MAX_GIF_FRAMES);

    let mut frames = Vec::new();
    let mut total_ms: u64 = 0;
    let mut orig_dims = (0u32, 0u32);

    for frame_res in raw_frames {
        let Ok(frame) = frame_res else { break };
        let (num, den) = frame.delay().numer_denom_ms();
        let delay_ms = if den == 0 {
            80
        } else {
            (num / den).clamp(30, 2000)
        };
        let buf = frame.into_buffer();
        if orig_dims.0 == 0 {
            orig_dims = buf.dimensions();
        }
        let (fw, fh) = buf.dimensions();
        let slint_img = if fw > MAX_GIF_DECODE_DIM || fh > MAX_GIF_DECODE_DIM {
            let dyn_img = DynamicImage::ImageRgba8(buf).resize(
                MAX_GIF_DECODE_DIM,
                MAX_GIF_DECODE_DIM,
                FilterType::Triangle,
            );
            rgba_to_slint_image(&dyn_img.to_rgba8())
        } else {
            rgba_to_slint_image(&buf)
        };
        total_ms += delay_ms as u64;
        frames.push((slint_img, delay_ms));
    }

    if frames.is_empty() {
        return None;
    }

    let (display_w, display_h) = fit_display_size(orig_dims.0, orig_dims.1);
    if frames.len() == 1 {
        Some(CachedMedia::Static {
            image: frames.remove(0).0,
            display_w,
            display_h,
        })
    } else {
        Some(CachedMedia::Animated {
            frames,
            total_ms,
            display_w,
            display_h,
        })
    }
}

/// Attempts to read an image from the OS clipboard and save it as a PNG so it can be sent inline.
pub fn save_clipboard_image(media_dir: &Path) -> Option<PathBuf> {
    let _ = std::fs::create_dir_all(media_dir);
    let ts = chrono::Utc::now().format("%Y%m%d-%H%M%S-%3f");
    let out_path = media_dir.join(format!("image-{}.png", ts));

    #[cfg(target_os = "linux")]
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        use std::process::{Command, Stdio};
        if let Ok(out) = Command::new("wl-paste")
            .args(["--no-newline", "--type", "image/png"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        {
            if out.status.success() && out.stdout.starts_with(b"\x89PNG\r\n\x1a\n") {
                if std::fs::write(&out_path, &out.stdout).is_ok() {
                    return Some(out_path);
                }
            }
        }
    }

    let mut cb = arboard::Clipboard::new().ok()?;
    let img = cb.get_image().ok()?;
    let rgba = image::RgbaImage::from_raw(img.width as u32, img.height as u32, img.bytes.into_owned())?;
    rgba.save(&out_path).ok()?;
    Some(out_path)
}
