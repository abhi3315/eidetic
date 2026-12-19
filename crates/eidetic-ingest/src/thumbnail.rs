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

/// Decode the photo at `path` upright: HEIC through the libheif hook (which
/// applies `irot` itself), DNG from its largest embedded JPEG preview, and
/// anything else through the `image` crate, then turned by its EXIF
/// Orientation. Bounded to 512 MB of allocation and 16384 px a side. The
/// one photo decoder thumbnails and reel renders share, so a render's
/// picture is upright exactly as the thumbnail is.
pub fn load_image_with_limits(path: &Path) -> Result<image::DynamicImage> {
    let mut img = apply_limits_and_decode(photo_reader(path)?, path)?;
    if let Some(transform) = exif_transform(path) {
        img.apply_orientation(transform);
    }
    Ok(img)
}

/// The size [`load_image_with_limits`] decodes `path` to, from the image
/// header (a DNG's whole embedded preview is read to reach its header).
pub fn upright_dimensions(path: &Path) -> Result<(u32, u32)> {
    let (w, h) = photo_reader(path)?
        .into_dimensions()
        .map_err(|source| Error::ImageDecode {
            path: path.to_path_buf(),
            source,
        })?;
    let turned = exif_transform(path).is_some_and(|t| {
        use image::metadata::Orientation::*;
        matches!(t, Rotate90 | Rotate270 | Rotate90FlipH | Rotate270FlipH)
    });
    Ok(if turned { (h, w) } else { (w, h) })
}

/// The reader [`load_image_with_limits`] decodes from: a DNG's largest
/// JPEG preview, else the file itself (its format named by its extension,
/// as `ImageReader::open` does), the format then guessed from the bytes.
fn photo_reader(path: &Path) -> Result<image::ImageReader<std::io::BufReader<Box<dyn ReadSeek>>>> {
    crate::ensure_heic_registered();
    let io = |source| Error::Io {
        path: path.to_path_buf(),
        source,
    };
    let reader = if eidetic_core::dng::is_dng_path(path) {
        let bytes = eidetic_core::dng::extract_largest_jpeg_preview(path).map_err(Error::Dng)?;
        let inner: Box<dyn ReadSeek> = Box::new(Cursor::new(bytes));
        image::ImageReader::new(std::io::BufReader::new(inner))
    } else {
        let inner: Box<dyn ReadSeek> = Box::new(std::fs::File::open(path).map_err(io)?);
        let mut reader = image::ImageReader::new(std::io::BufReader::new(inner));
        if let Ok(format) = image::ImageFormat::from_path(path) {
            reader.set_format(format);
        }
        reader
    };
    reader.with_guessed_format().map_err(io)
}

trait ReadSeek: Read + Seek {}
impl<T: Read + Seek> ReadSeek for T {}

/// The turn `path`'s EXIF Orientation asks for, None when it asks for none.
/// HEIC is skipped: libheif already applied its `irot`. Everything else
/// (JPEG, DNG preview, PNG with EXIF) carries the sensor's pixels.
fn exif_transform(path: &Path) -> Option<image::metadata::Orientation> {
    if eidetic_core::exif::is_heic_path(path) {
        return None;
    }
    let transform =
        image::metadata::Orientation::from_exif(eidetic_core::exif::read_orientation(path)?)?;
    (transform != image::metadata::Orientation::NoTransforms).then_some(transform)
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

    /// A HEIC larger than the medium thumbnail decodes at its own size, and
    /// its header says so.
    #[test]
    #[cfg(feature = "heic")]
    fn a_large_heic_decodes_at_full_size() {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let src = make_synthetic_heic(tmp.path(), 1600, 1200);
        let img = load_image_with_limits(&src).expect("decode synthetic HEIC");
        assert_eq!((img.width(), img.height()), (1600, 1200));
        assert_eq!(upright_dimensions(&src).expect("header"), (1600, 1200));
    }

    /// A minimal little-endian DNG: one IFD declaring `jpeg` as its JPEG
    /// preview, with EXIF Orientation `orientation`.
    fn dng_wrapping(jpeg: &[u8], (w, h): (u32, u32), orientation: u16) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(b"II");
        b.extend_from_slice(&42u16.to_le_bytes());
        b.extend_from_slice(&8u32.to_le_bytes());
        let entries: [(u16, u16, u32); 6] = [
            (256, 4, w),                      // ImageWidth
            (257, 4, h),                      // ImageLength
            (259, 3, 7),                      // Compression = JPEG
            (274, 3, u32::from(orientation)), // Orientation
            (513, 4, 8 + 2 + 6 * 12 + 4),     // JPEGInterchangeFormat
            (514, 4, jpeg.len() as u32),      // JPEGInterchangeFormatLength
        ];
        b.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        for (tag, typ, value) in entries {
            b.extend_from_slice(&tag.to_le_bytes());
            b.extend_from_slice(&typ.to_le_bytes());
            b.extend_from_slice(&1u32.to_le_bytes());
            b.extend_from_slice(&value.to_le_bytes());
        }
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(jpeg);
        b
    }

    /// A DNG decodes from its full embedded preview, turned upright by its
    /// Orientation, and its header size is the upright one.
    #[test]
    fn a_dng_decodes_its_preview_upright_at_full_size() {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let jpeg = std::fs::read(make_real_jpeg(tmp.path(), 1600, 1200)).expect("read jpeg");
        let src = tmp.path().join("raw.dng");
        std::fs::write(&src, dng_wrapping(&jpeg, (1600, 1200), 6)).expect("write dng");

        let img = load_image_with_limits(&src).expect("decode DNG preview");
        assert_eq!((img.width(), img.height()), (1200, 1600));
        assert_eq!(upright_dimensions(&src).expect("header"), (1200, 1600));
    }

    /// The header size follows the EXIF Orientation as the decode does, for
    /// each of the eight: 5 to 8 turn the picture a quarter, 1 to 4 do not.
    #[test]
    fn upright_dimensions_match_the_decode() {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let src = make_real_jpeg(tmp.path(), 320, 200);
        assert_eq!(upright_dimensions(&src).expect("header"), (320, 200));
        let img = load_image_with_limits(&src).expect("decode");
        assert_eq!((img.width(), img.height()), (320, 200));
        assert!(upright_dimensions(&tmp.path().join("missing.jpg")).is_err());

        let jpeg = std::fs::read(&src).expect("read jpeg");
        for orientation in 1..=8u16 {
            let tagged = tmp.path().join(format!("o{orientation}.dng"));
            std::fs::write(&tagged, dng_wrapping(&jpeg, (320, 200), orientation))
                .expect("write dng");
            let img = load_image_with_limits(&tagged).expect("decode");
            let header = upright_dimensions(&tagged).expect("header");
            assert_eq!(
                header,
                (img.width(), img.height()),
                "orientation {orientation}"
            );
            let turned = orientation >= 5;
            assert_eq!(
                header,
                if turned { (200, 320) } else { (320, 200) },
                "orientation {orientation}"
            );
        }
    }
}
