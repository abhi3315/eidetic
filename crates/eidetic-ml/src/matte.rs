//! Person matte: which pixels of a frame are a person.
//!
//! The model is `u2net_human_seg` (U-2-Net, Xuebin Qin et al., Apache-2.0)
//! as rembg publishes it (Daniel Gatis, MIT), pinned by URL, byte length and
//! SHA-256 and fetched through [`crate::pinned`]. Sessions come from the same
//! builder as the other models, so `EIDETIC_ACCELERATOR` picks the provider.
//!
//! Pre- and post-processing follow rembg's `sessions/u2net_human_seg.py`
//! and `sessions/base.py` (`normalize`): the frame is resized to 320x320
//! (Lanczos3), divided by its own maximum, normalised with the ImageNet mean
//! and std, and fed as NCHW f32; the first output (`[1, 1, 320, 320]`,
//! already a sigmoid) is min-max normalised, scaled to 0..255, truncated to
//! u8 and resized back to the frame's size (Lanczos3).

use crate::pinned::{self, Artifact, Fetch};
use crate::{Error, Result};
use image::{GrayImage, RgbImage, imageops::FilterType};
use ort::session::Session;
use ort::value::Tensor;
use std::path::{Path, PathBuf};

/// The rembg release the model is fetched from; the cache is keyed by it.
const RELEASE: &str = "v0.0.0";

pub(crate) const MODEL: Artifact = Artifact {
    name: "u2net_human_seg.onnx",
    url: "https://github.com/danielgatis/rembg/releases/download/v0.0.0/u2net_human_seg.onnx",
    sha256: "01eb6a29a5c4d8edb30b56adad9bb3a2a0535338e480724a213e0acfd2d1c73c",
    bytes: 175_997_641,
};

/// The model's square input side.
const SIDE: u32 = 320;
const MEAN: [f32; 3] = [0.485, 0.456, 0.406];
const STD: [f32; 3] = [0.229, 0.224, 0.225];

/// Where the verified model lives under the models cache.
pub fn model_path(models_dir: &Path) -> PathBuf {
    models_dir.join("rembg").join(RELEASE).join(MODEL.name)
}

/// The loaded person-matte model. Synchronous, like the other models:
/// callers inside a Tokio runtime drive it from a blocking worker.
pub struct PersonMatte {
    session: Session,
    input: String,
}

impl PersonMatte {
    /// Verify (and with [`Fetch::Download`], fetch) the model, then build
    /// its session.
    pub fn load(models_dir: &Path, fetch: Fetch) -> Result<Self> {
        let path = model_path(models_dir);
        let dir = path.parent().expect("the model path has a directory");
        let path = pinned::ensure(
            dir,
            &MODEL,
            fetch,
            "person-matte model",
            "add a text-behind-subject or subject-pop effect (or render one)",
        )?;
        let session = crate::siglip::session_for_current_accelerator(&path, models_dir)?;
        let input = session
            .inputs()
            .first()
            .map(|i| i.name().to_string())
            .ok_or_else(|| Error::ModelLoad("the person-matte model has no input".into()))?;
        Ok(Self { session, input })
    }

    /// The matte of `frame`: one 0..255 value per pixel, at the frame's size
    /// (255 = person).
    pub fn matte(&mut self, frame: &RgbImage) -> Result<GrayImage> {
        let (w, h) = frame.dimensions();
        if w == 0 || h == 0 {
            return Err(Error::Inference("cannot matte an empty frame".into()));
        }
        let tensor =
            Tensor::<f32>::from_array(([1usize, 3, SIDE as usize, SIDE as usize], input(frame)))
                .map_err(|e| Error::Inference(format!("create matte tensor: {e}")))?;
        let outputs = self
            .session
            .run(ort::inputs![self.input.as_str() => tensor])
            .map_err(|e: ort::Error| Error::Inference(e.to_string()))?;
        let (_name, value) = outputs
            .iter()
            .next()
            .ok_or_else(|| Error::Inference("the person-matte model produced no output".into()))?;
        let (_shape, data) = value
            .try_extract_tensor::<f32>()
            .map_err(|e| Error::Inference(e.to_string()))?;
        let plane = (SIDE * SIDE) as usize;
        if data.len() < plane {
            return Err(Error::Inference(format!(
                "the person-matte model produced {} values; expected at least {plane}",
                data.len()
            )));
        }
        let small = mask(&data[..plane]);
        Ok(image::imageops::resize(&small, w, h, FilterType::Lanczos3))
    }
}

/// The model's input for `frame`: NCHW f32 at 320x320.
fn input(frame: &RgbImage) -> Vec<f32> {
    let small = image::imageops::resize(frame, SIDE, SIDE, FilterType::Lanczos3);
    // rembg divides by the image's own maximum (guarded against black).
    let max = f32::from(small.pixels().flat_map(|p| p.0).max().unwrap_or(0)) / 255.0;
    let max = max.max(1e-6);
    let plane = (SIDE * SIDE) as usize;
    let mut out = vec![0f32; 3 * plane];
    for (i, p) in small.pixels().enumerate() {
        for c in 0..3 {
            let v = f32::from(p.0[c]) / 255.0 / max;
            out[c * plane + i] = (v - MEAN[c]) / STD[c];
        }
    }
    out
}

/// The model's 320x320 output as a mask: min-max normalised, scaled to
/// 0..255 and truncated, as rembg does. A flat output is all zeros.
fn mask(pred: &[f32]) -> GrayImage {
    let (lo, hi) = pred
        .iter()
        .fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), &v| {
            (lo.min(v), hi.max(v))
        });
    let span = hi - lo;
    let bytes = pred
        .iter()
        .map(|&v| {
            if span > 0.0 && span.is_finite() {
                (((v - lo) / span) * 255.0).clamp(0.0, 255.0) as u8
            } else {
                0
            }
        })
        .collect();
    GrayImage::from_raw(SIDE, SIDE, bytes).expect("320x320 values make a 320x320 mask")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_model_is_pinned_to_the_rembg_release() {
        pinned::tests::assert_pinned(&MODEL);
        assert_eq!(MODEL.bytes, 175_997_641);
        assert_eq!(
            MODEL.sha256,
            "01eb6a29a5c4d8edb30b56adad9bb3a2a0535338e480724a213e0acfd2d1c73c"
        );
        assert_eq!(
            MODEL.url,
            "https://github.com/danielgatis/rembg/releases/download/v0.0.0/u2net_human_seg.onnx"
        );
        assert!(
            MODEL
                .url
                .starts_with("https://github.com/danielgatis/rembg/releases/download/v0.0.0/")
        );
    }

    #[test]
    fn the_cache_is_keyed_by_the_release() {
        assert_eq!(
            model_path(Path::new("/m")),
            Path::new("/m/rembg/v0.0.0/u2net_human_seg.onnx")
        );
    }

    #[test]
    fn cached_only_without_the_model_says_not_cached_and_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let err = PersonMatte::load(dir.path(), Fetch::CachedOnly)
            .err()
            .expect("no model")
            .to_string();
        assert!(err.contains("not cached"), "{err}");
        assert!(err.contains("person-matte model"), "{err}");
        assert!(err.contains("(this file is ~176 MB)"), "{err}");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_corrupt_cached_model_fails_its_digest_check() {
        let dir = tempfile::tempdir().unwrap();
        let path = model_path(dir.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"not an onnx file").unwrap();
        let err = PersonMatte::load(dir.path(), Fetch::CachedOnly)
            .err()
            .expect("corrupt model")
            .to_string();
        assert!(err.contains("digest check"), "{err}");
    }

    #[test]
    fn the_input_is_nchw_scaled_by_the_frame_max_and_normalised() {
        // A flat mid-grey frame: max is the value itself, so every pixel
        // becomes 1.0 before the mean and std.
        let frame = RgbImage::from_pixel(64, 48, image::Rgb([100, 100, 100]));
        let x = input(&frame);
        let plane = (SIDE * SIDE) as usize;
        assert_eq!(x.len(), 3 * plane);
        for c in 0..3 {
            let want = (1.0 - MEAN[c]) / STD[c];
            assert!((x[c * plane] - want).abs() < 1e-4, "{c}: {}", x[c * plane]);
            assert!((x[c * plane + plane - 1] - want).abs() < 1e-4);
        }
        // A black frame does not divide by zero.
        let x = input(&RgbImage::new(8, 8));
        assert!(x.iter().all(|v| v.is_finite()));
    }

    #[test]
    fn the_output_is_min_max_normalised_and_flat_output_is_empty() {
        let mut pred = vec![0.2f32; (SIDE * SIDE) as usize];
        pred[0] = 0.9;
        pred[1] = 0.55;
        let m = mask(&pred);
        assert_eq!(m.get_pixel(0, 0).0[0], 255);
        assert_eq!(m.get_pixel(1, 0).0[0], 127);
        assert_eq!(m.get_pixel(2, 0).0[0], 0);
        let flat = mask(&vec![0.5f32; (SIDE * SIDE) as usize]);
        assert!(flat.pixels().all(|p| p.0[0] == 0));
    }
}
