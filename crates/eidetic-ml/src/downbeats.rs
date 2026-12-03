//! Beat and downbeat inference with Beat This! (goals-v0.9.md phase 2).
//!
//! The model is Beat This! (Foscarin, Schlüter & Widmer, ISMIR 2024), run
//! through the `beat-this` crate (danigb/beat-this-rs, MIT), which ports the
//! mel front end, chunked inference and peak picking. That crate is generic
//! over a `Runtime`/`Model` pair; its own ort backend is not used because
//! enabling it forces `ort/load-dynamic` + `coreml` on the whole build.
//! [`OrtModel`] below implements the trait over the workspace ort instead,
//! so sessions come from the same builder (and `EIDETIC_ACCELERATOR`
//! handling) as SigLIP and the face models.
//!
//! Two ONNX files are needed: the mel-spectrogram front end and the small
//! beat model. Both are pinned to one immutable upstream commit and to
//! their SHA-256, and fetched and verified through [`crate::pinned`].

use crate::pinned::{self, Artifact};
use crate::{Error, Result};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub use crate::pinned::Fetch;

/// Human-readable identity of the beat model, recorded in grid provenance.
pub const MODEL_NAME: &str = "beat_this_small";
/// The beat-this-rs commit both artifacts are fetched from.
pub const REVISION: &str = "089b509247e6fdcec666511c0dcf0d5f39c21e73";
/// Sample rate the mel model expects. Feed PCM at exactly this rate.
pub const SAMPLE_RATE: u32 = 22_050;

const MEL: Artifact = Artifact {
    name: "mel_spectrogram.onnx",
    url: "https://raw.githubusercontent.com/danigb/beat-this-rs/089b509247e6fdcec666511c0dcf0d5f39c21e73/models/mel_spectrogram.onnx",
    sha256: "fdd59e65c515331308e4c8841edf99972deca646bdf6197744c2a5b7755e3de9",
    bytes: 270_742,
};

const BEAT: Artifact = Artifact {
    name: "beat_this_small.onnx",
    url: "https://raw.githubusercontent.com/danigb/beat-this-rs/089b509247e6fdcec666511c0dcf0d5f39c21e73/models/beat_this_small.onnx",
    sha256: "a5f8d39d989f31859454ba27afe61c5317ca95e4d9373e6853e5361b8937172f",
    bytes: 10_555_592,
};

/// SHA-256 of the beat model every accepted load has verified.
pub const BEAT_MODEL_SHA256: &str = BEAT.sha256;

/// Where the model files live under the models cache. Keyed by revision so
/// a future pin never reads files verified against an older one.
pub fn cache_dir(models_dir: &Path) -> PathBuf {
    models_dir.join("beat-this").join(REVISION)
}

/// How to fetch the beat models when they are missing or corrupt.
const REFETCH: &str = "set EIDETIC_BEAT_TRACKER=beat-this";

/// Model output, in seconds. Downbeats are a subset of beat times (the
/// upstream decoder snaps them to the nearest beat).
#[derive(Debug, Clone)]
pub struct Downbeats {
    pub beats: Vec<f64>,
    pub downbeats: Vec<f64>,
}

pub struct BeatThisTracker {
    inner: beat_this::BeatThis<OrtModel>,
}

impl BeatThisTracker {
    /// Verify (and with [`Fetch::Download`], fetch) both model files, then
    /// build their ort sessions.
    pub fn load(models_dir: &Path, fetch: Fetch) -> Result<Self> {
        let dir = cache_dir(models_dir);
        let mel = pinned::ensure(&dir, &MEL, fetch, "Beat This model", REFETCH)?;
        let beat = pinned::ensure(&dir, &BEAT, fetch, "Beat This model", REFETCH)?;
        let mel = OrtModel(crate::siglip::session_for_current_accelerator(
            &mel, models_dir,
        )?);
        let beat = OrtModel(crate::siglip::session_for_current_accelerator(
            &beat, models_dir,
        )?);
        Ok(Self {
            inner: beat_this::BeatThis::from_models(mel, beat),
        })
    }

    /// Run the full pipeline on mono PCM at [`SAMPLE_RATE`]. Under a second
    /// of audio yields no beats rather than a degenerate model call.
    pub fn analyze(&mut self, pcm: &[f32]) -> Result<Downbeats> {
        if pcm.len() < SAMPLE_RATE as usize {
            return Ok(Downbeats {
                beats: Vec::new(),
                downbeats: Vec::new(),
            });
        }
        // The upstream decoder indexes model outputs by the shapes it
        // expects; a model that answers differently would panic inside it.
        // Surface that as an inference error the caller can fall back from.
        let analysis = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.inner.analyze_audio(pcm, SAMPLE_RATE)
        }))
        .map_err(|_| Error::Inference("Beat This pipeline panicked on model output".into()))?
        .map_err(|e| Error::Inference(format!("Beat This: {e:#}")))?;
        Ok(Downbeats {
            beats: analysis.beats.iter().map(|&t| t as f64).collect(),
            downbeats: analysis.downbeats.iter().map(|&t| t as f64).collect(),
        })
    }
}

/// `beat_this::Model` over a workspace-ort session. Adapted from the
/// upstream `runtime/ort.rs` (MIT), minus its forced CoreML registration.
struct OrtModel(ort::session::Session);

impl beat_this::Model for OrtModel {
    fn run(
        &mut self,
        inputs: &[(&str, &beat_this::Tensor)],
    ) -> anyhow::Result<HashMap<String, beat_this::Tensor>> {
        use ort::value::{DynValue, Value};
        // ort::Error is generic over a non-Send recovery type, so it is
        // flattened to its message rather than converted with `?`.
        let err = |e: ort::Error| anyhow::anyhow!(e.to_string());
        let values = inputs
            .iter()
            .map(|(name, t)| {
                let array = ndarray::ArrayD::from_shape_vec(t.shape.clone(), t.data.clone())?;
                let value: DynValue = Value::from_array(array).map_err(err)?.into_dyn();
                Ok((name.to_string(), value))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let refs: Vec<(&str, &DynValue)> = values.iter().map(|(n, v)| (n.as_str(), v)).collect();
        let outputs = self.0.run(refs).map_err(err)?;
        let mut result = HashMap::new();
        for (name, value) in outputs.iter() {
            let (shape, data) = value.try_extract_tensor::<f32>().map_err(err)?;
            let shape = shape
                .iter()
                .map(|&d| usize::try_from(d))
                .collect::<std::result::Result<Vec<_>, _>>()?;
            result.insert(
                name.to_string(),
                beat_this::Tensor {
                    shape,
                    data: data.to_vec(),
                },
            );
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_only_never_downloads_a_missing_model() {
        let dir = tempfile::tempdir().unwrap();
        let err = pinned::ensure(
            dir.path(),
            &MEL,
            Fetch::CachedOnly,
            "Beat This model",
            REFETCH,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("not cached"), "{err}");
        assert!(err.contains("EIDETIC_BEAT_TRACKER=beat-this once"), "{err}");
        assert!(err.contains("(this file is ~1 MB)"), "{err}");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn cached_only_refuses_a_corrupt_model() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(MEL.name), b"not an onnx file").unwrap();
        let err = pinned::ensure(
            dir.path(),
            &MEL,
            Fetch::CachedOnly,
            "Beat This model",
            REFETCH,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("digest check"), "{err}");
        assert!(
            err.contains("EIDETIC_BEAT_TRACKER=beat-this to re-fetch"),
            "{err}"
        );
    }

    #[test]
    fn urls_are_pinned_to_an_immutable_commit() {
        for a in [&MEL, &BEAT] {
            crate::pinned::tests::assert_pinned(a);
            assert_eq!(
                a.url,
                format!(
                    "https://raw.githubusercontent.com/danigb/beat-this-rs/{REVISION}/models/{}",
                    a.name
                )
            );
        }
    }
}
