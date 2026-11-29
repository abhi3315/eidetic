use crate::{Error, Result};
use eidetic_core::Sha256;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use std::io::{Cursor, Read, Seek};
use std::path::{Path, PathBuf};

/// JPEG quality used for all sizes.
///
/// 85 is the classic photo-thumbnail value: visually indistinguishable
/// from quality 95 at human distances, ~30% smaller. The personal-use
/// trade-off favours bytes saved.
const JPEG_QUALITY: u8 = 85;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThumbSize {
    /// 256px longest edge. Grid previews, search-result strips.
    Small,
    /// 1024px longest edge. Single-photo card view.
    Medium,
}

impl ThumbSize {
    /// Stable for the lifetime of the data. Adding a new size adds a new
    /// letter, never renames an existing one.
    pub fn dir_segment(self) -> &'static str {
        match self {
            ThumbSize::Small => "s",
            ThumbSize::Medium => "m",
        }
    }

    pub fn longest_edge(self) -> u32 {
        match self {
            ThumbSize::Small => 256,
            ThumbSize::Medium => 1024,
        }
    }
}

pub fn thumbnail_path(library_dir: &Path, hash: &Sha256, size: ThumbSize) -> PathBuf {
    let hex = hash.to_string();
    library_dir
        .join(".thumbs")
        .join(size.dir_segment())
        .join(&hex[..2])
        .join(&hex[2..4])
        .join(format!("{hex}.jpg"))
}

/// Generate both 256px and 1024px JPEG thumbnails for `src`.
///
/// Synchronous and CPU-bound. Call inside `tokio::task::spawn_blocking`.
/// On partial failure, files already written are left on disk for a
/// future run to overwrite.
pub fn generate_thumbnails(src: &Path, hash: &Sha256, library_dir: &Path) -> Result<()> {
    let img = load_image_with_limits(src)?;
    generate_thumbnails_from_image(&img, hash, library_dir)
}

/// Generate both thumbnail sizes for a video by extracting one representative
/// frame (10% in — see [`crate::video::thumbnail_ts`]) and feeding it through
/// the same resize/encode loop as photos, so `.thumbs/` stays uniform.
///
/// Errors when ffmpeg is missing — callers gate on [`crate::video::ffmpeg`]
/// first so they can warn once instead of once per file.
pub fn generate_video_thumbnails(
    src: &Path,
    hash: &Sha256,
    library_dir: &Path,
    duration_secs: Option<f64>,
) -> Result<()> {
    let ts = crate::video::thumbnail_ts(duration_secs);
    let frame =
        crate::video::extract_frame(src, ts, crate::video::sdr_filter(src))?.ok_or_else(|| {
            Error::FrameExtract {
                path: src.to_path_buf(),
                ts_secs: ts,
                detail: "ffmpeg is not installed".to_string(),
            }
        })?;
    generate_thumbnails_from_image(&frame, hash, library_dir)
}

/// The shared resize/encode half of thumbnail generation: photos arrive via
/// [`generate_thumbnails`]'s decoder, video frames via ffmpeg.
pub fn generate_thumbnails_from_image(
    img: &image::DynamicImage,
    hash: &Sha256,
    library_dir: &Path,
) -> Result<()> {
    for size in [ThumbSize::Small, ThumbSize::Medium] {
        let dest = thumbnail_path(library_dir, hash, size);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|source| Error::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }

        let edge = size.longest_edge();
        // Only downscale. If the source already fits inside the bounding box
        // on both axes, write the original dimensions. Upscaling makes files
        // larger for no quality gain.
        let resized = if img.width() <= edge && img.height() <= edge {
            img.clone()
        } else {
            img.resize(edge, edge, FilterType::Lanczos3)
        };

        let rgb = resized.to_rgb8();

        let mut bytes: Vec<u8> = Vec::new();
        let encoder = JpegEncoder::new_with_quality(&mut bytes, JPEG_QUALITY);
        rgb.write_with_encoder(encoder)
            .map_err(|source| Error::JpegEncode {
                path: dest.clone(),
                source,
            })?;

        std::fs::write(&dest, &bytes).map_err(|source| Error::Io { path: dest, source })?;
    }

    Ok(())
}

fn load_image_with_limits(path: &Path) -> Result<image::DynamicImage> {
    crate::ensure_heic_registered();

    let mut img = if eidetic_core::dng::is_dng_path(path) {
        let bytes = eidetic_core::dng::extract_largest_jpeg_preview(path).map_err(Error::Dng)?;
        let reader = image::ImageReader::new(Cursor::new(bytes))
            .with_guessed_format()
            .map_err(|source| Error::Io {
                path: path.to_path_buf(),
                source,
            })?;
        apply_limits_and_decode(reader, path)?
    } else {
        let reader = image::ImageReader::open(path).map_err(|source| Error::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let reader = reader.with_guessed_format().map_err(|source| Error::Io {
            path: path.to_path_buf(),
            source,
        })?;
        apply_limits_and_decode(reader, path)?
    };

    // HEIC went through libheif which applied the irot transform already.
    // Everything else (JPEG, DNG preview, PNG with EXIF, etc.) carries raw
    // sensor-orientation pixels + an EXIF Orientation tag; rotate to match.
    if !eidetic_core::exif::is_heic_path(path)
        && let Some(orient) = eidetic_core::exif::read_orientation(path)
        && let Some(transform) = image::metadata::Orientation::from_exif(orient)
        && transform != image::metadata::Orientation::NoTransforms
    {
        img.apply_orientation(transform);
    }

    Ok(img)
}

fn apply_limits_and_decode<R: Read + Seek + std::io::BufRead>(
    mut reader: image::ImageReader<R>,
    path: &Path,
) -> Result<image::DynamicImage> {
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(512 * 1024 * 1024);
    limits.max_image_width = Some(16384);
    limits.max_image_height = Some(16384);
    reader.limits(limits);
    reader.decode().map_err(|source| Error::ImageDecode {
        path: path.to_path_buf(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use eidetic_core::Sha256;
    use image::{ImageBuffer, ImageFormat, Rgb};
    use std::path::PathBuf;

    fn fixture_hash() -> Sha256 {
        Sha256::from_hex("aabbccddeeff00112233445566778899aabbccddeeff00112233445566778899")
            .expect("test hash is valid 64-char hex")
    }

    fn make_real_jpeg(dir: &Path, w: u32, h: u32) -> PathBuf {
        let img: ImageBuffer<Rgb<u8>, Vec<u8>> = ImageBuffer::from_fn(w, h, |x, y| {
            Rgb([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8])
        });
        let path = dir.join("src.jpg");
        img.save_with_format(&path, ImageFormat::Jpeg)
            .expect("write fixture jpeg");
        path
    }

    #[cfg(feature = "heic")]
    fn make_synthetic_heic(dir: &Path, w: u32, h: u32) -> PathBuf {
        use libheif_rs::{
            Channel, ColorSpace, CompressionFormat, EncoderQuality, HeifContext, Image, LibHeif,
            RgbChroma,
        };

        let lib_heif = LibHeif::new();
        let mut encoder = lib_heif
            .encoder_for_format(CompressionFormat::Hevc)
            .expect("HEVC encoder available (needs x265)");
        encoder
            .set_quality(EncoderQuality::LossLess)
            .expect("set quality");

        // 24 bits-per-pixel = 3 channels * 8 bits, matching libheif-rs's own
        // write_test.rs.
        let mut image = Image::new(w, h, ColorSpace::Rgb(RgbChroma::Rgb)).expect("new heif image");
        image
            .create_plane(Channel::Interleaved, w, h, 24)
            .expect("create plane");

        let planes = image.planes_mut();
        let plane = planes.interleaved.expect("interleaved plane");
        let stride = plane.stride;
        for y in 0..h {
            let row = stride * y as usize;
            for x in 0..w {
                let i = row + (x as usize) * 3;
                plane.data[i] = (x % 256) as u8;
                plane.data[i + 1] = (y % 256) as u8;
                plane.data[i + 2] = ((x + y) % 256) as u8;
            }
        }

        let mut ctx = HeifContext::new().expect("new context");
        ctx.encode_image(&image, &mut encoder, None)
            .expect("encode HEIC");
        let bytes = ctx.write_to_bytes().expect("write to bytes");

        let path = dir.join("src.heic");
        std::fs::write(&path, &bytes).expect("write heic fixture");
        path
    }

    #[test]
    fn thumbnail_path_derivation() {
        let hash = fixture_hash();
        let lib = PathBuf::from("/library");
        let small = thumbnail_path(&lib, &hash, ThumbSize::Small);
        let medium = thumbnail_path(&lib, &hash, ThumbSize::Medium);

        assert_eq!(
            small,
            PathBuf::from(
                "/library/.thumbs/s/aa/bb/aabbccddeeff00112233445566778899aabbccddeeff00112233445566778899.jpg"
            )
        );
        assert_eq!(
            medium,
            PathBuf::from(
                "/library/.thumbs/m/aa/bb/aabbccddeeff00112233445566778899aabbccddeeff00112233445566778899.jpg"
            )
        );
    }

    #[test]
    fn generate_writes_both_sizes() {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let src = make_real_jpeg(tmp.path(), 800, 600);
        // Nested path also covers create_dir_all behaviour for a fresh library.
        let library = tmp.path().join("deeply").join("nested").join("library");
        let hash = fixture_hash();

        generate_thumbnails(&src, &hash, &library).expect("generate");

        let small = thumbnail_path(&library, &hash, ThumbSize::Small);
        let medium = thumbnail_path(&library, &hash, ThumbSize::Medium);
        assert!(small.exists(), "small thumbnail missing at {small:?}");
        assert!(medium.exists(), "medium thumbnail missing at {medium:?}");

        let s_img = image::ImageReader::open(&small).unwrap().decode().unwrap();
        let m_img = image::ImageReader::open(&medium).unwrap().decode().unwrap();
        assert_eq!(s_img.width(), 256);
        assert_eq!(s_img.height(), 192);
        assert_eq!(m_img.width(), 800);
        assert_eq!(m_img.height(), 600);
    }

    #[test]
    fn generate_fails_on_corrupt_input() {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let src = tmp.path().join("corrupt.jpg");
        std::fs::write(&src, [0xFF, 0xD8, 0xFF, 0xE0]).unwrap();
        let library = tmp.path().join("library");
        let hash = fixture_hash();

        let result = generate_thumbnails(&src, &hash, &library);
        assert!(
            result.is_err(),
            "expected Err on corrupt input, got {result:?}"
        );
    }

    #[test]
    #[cfg(feature = "heic")]
    fn generate_writes_thumbnails_from_heic_source() {
        crate::ensure_heic_registered();
        let tmp = tempfile::tempdir().expect("tmpdir");
        let src = make_synthetic_heic(tmp.path(), 64, 64);
        let library = tmp.path().join("library");
        let hash = fixture_hash();

        generate_thumbnails(&src, &hash, &library).expect("generate from HEIC");

        let small = thumbnail_path(&library, &hash, ThumbSize::Small);
        let medium = thumbnail_path(&library, &hash, ThumbSize::Medium);
        assert!(small.exists(), "small thumbnail missing at {small:?}");
        assert!(medium.exists(), "medium thumbnail missing at {medium:?}");
    }

    #[test]
    #[cfg(feature = "heic")]
    fn heic_decode_returns_dynamic_image_with_correct_dimensions() {
        crate::ensure_heic_registered();
        let tmp = tempfile::tempdir().expect("tmpdir");
        let src = make_synthetic_heic(tmp.path(), 64, 32);

        let img = load_image_with_limits(&src).expect("decode synthetic HEIC");
        assert_eq!(img.width(), 64);
        assert_eq!(img.height(), 32);
    }
}
