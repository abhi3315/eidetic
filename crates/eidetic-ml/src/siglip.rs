use crate::{Error, Result};
use ort::session::Session;
use ort::value::Tensor;
use std::path::Path;
use tokenizers::Tokenizer;

#[cfg(target_os = "macos")]
use ort::ep::{CoreML, coreml::ComputeUnits};

#[cfg(all(feature = "cuda", not(target_os = "macos")))]
use ort::ep::CUDA;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// User did not set `EIDETIC_ACCELERATOR`. Platform default is CPU
    /// everywhere. CoreML is wired up but does not deliver acceleration
    /// on the current ort 2.0-rc + onnx-community SigLIP 2 combo (measured
    /// 2.4× slower than CPU on M1 Pro). Future ort releases or different
    /// ONNX exports may change this; flip the default back to CoreML on
    /// macOS once that's true.
    Default,
    /// Explicitly requested CoreML. Errors on non-macOS.
    CoreML,
    /// Explicitly requested CUDA (NVIDIA GPU). Errors on macOS and when the
    /// binary was built without the `cuda` feature. Requires an ONNX Runtime
    /// >= 1.27 CUDA build at runtime — see ADR-0006.
    Cuda,
    /// Explicitly requested CPU. Always valid.
    Cpu,
}

/// Parse the `EIDETIC_ACCELERATOR` env var. Unknown non-empty values are
/// rejected so a typo (`metal`, `gpu`, etc.) fails loudly rather than
/// quietly selecting CPU.
fn parse_accelerator(raw: Option<&str>) -> Result<Mode> {
    match raw {
        None => Ok(Mode::Default),
        Some("coreml") => Ok(Mode::CoreML),
        Some("cuda") => Ok(Mode::Cuda),
        Some("cpu") => Ok(Mode::Cpu),
        Some(other) => Err(Error::ModelLoad(format!(
            "Unknown EIDETIC_ACCELERATOR={other:?}; valid values: coreml, cuda, cpu"
        ))),
    }
}

const TOKENIZER_FILE: &str = "tokenizer.json";
const SEQ_LEN: usize = 64;
const PAD_TOKEN_ID: i64 = 1;

#[derive(Debug)]
struct ModelVariant {
    /// Stable identity written into every row this variant produces:
    /// `<variant>@<revision>`.
    ///
    /// Deliberately not the HuggingFace repo path: a repo can be renamed or
    /// re-exported, and rows already on disk have to keep meaning what they
    /// meant. The revision suffix is what makes the id name one exact
    /// artifact set. Bump `revision` and the id changes with it, which
    /// requeues every row for `eidetic embed` instead of letting vectors
    /// from two exports rank against each other.
    id: &'static str,
    repo: &'static str,
    /// Immutable HuggingFace commit that every file below is fetched from.
    ///
    /// Never `main`: a branch moves, so the same id could silently name a
    /// different export on the next fresh download. Verified against
    /// `https://huggingface.co/api/models/<repo>/revision/main` (ADR-0013).
    revision: &'static str,
    vision_model: &'static str,
    text_model: &'static str,
    /// Optional companion file holding the text model's external weights.
    /// Some HF exports split a large `.onnx` into a tiny graph header plus a
    /// big `.onnx_data` file; ort loads it transparently if both files sit
    /// in the same directory, but we still need to download it explicitly.
    text_model_data: Option<&'static str>,
    image_size: u32,
    embed_dim: usize,
    /// How close two of this model's embeddings must be to count as the
    /// same picture or the same scene ([`Similarity`]).
    similarity: Similarity,
}

/// Cosine thresholds for comparing two stored embeddings of one model. They
/// differ by model: so400m reads burst shots seconds apart as near-identical
/// (up to 0.995) where base keeps them below 0.985.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Similarity {
    /// Two photos read as the same scene for reel planning (a repeat).
    pub near_duplicate_photos: f32,
    /// A pair with a video frame in it reads as the same scene: frames
    /// compare differently from photos (so400m scores them lower than base,
    /// photos higher).
    pub near_duplicate_frames: f32,
    /// Two photos are a duplicate (`eidetic dupes`): the same picture.
    pub photo_duplicate: f32,
    /// Two videos are a duplicate, on their mean best-frame match.
    pub video_duplicate: f32,
}

impl Similarity {
    /// base's thresholds, also used for a model never measured (`large`).
    pub const BASE: Similarity = Similarity {
        near_duplicate_photos: 0.92,
        near_duplicate_frames: 0.92,
        photo_duplicate: 0.985,
        video_duplicate: 0.97,
    };
}

/// [`Similarity`] for `model_id` (base's for an unknown id).
pub fn similarity(model_id: &str) -> Similarity {
    [&SIGLIP2_BASE_256, &SIGLIP2_LARGE_384, &SIGLIP2_SO400M_384]
        .iter()
        .find(|v| v.id == model_id)
        .map_or(Similarity::BASE, |v| v.similarity)
}

const SIGLIP2_BASE_256: ModelVariant = ModelVariant {
    id: "siglip2-base-patch16-256@d1114256522a37ffa257a0a58017348ab0058db2",
    repo: "onnx-community/siglip2-base-patch16-256-ONNX",
    revision: "d1114256522a37ffa257a0a58017348ab0058db2",
    vision_model: "onnx/vision_model.onnx",
    text_model: "onnx/text_model.onnx",
    text_model_data: None,
    image_size: 256,
    embed_dim: 768,
    similarity: Similarity::BASE,
};

const SIGLIP2_LARGE_384: ModelVariant = ModelVariant {
    id: "siglip2-large-patch16-384@257daa8df5100fdd0add12f4c2187aebf0beb409",
    repo: "onnx-community/siglip2-large-patch16-384-ONNX",
    revision: "257daa8df5100fdd0add12f4c2187aebf0beb409",
    vision_model: "onnx/vision_model.onnx",
    text_model: "onnx/text_model.onnx",
    text_model_data: Some("onnx/text_model.onnx_data"),
    image_size: 384,
    embed_dim: 1024,
    similarity: Similarity::BASE,
};

/// The default (ADR-0007, second amendment). Same shape as `large` — the
/// text model keeps its weights in an external `.onnx_data` companion — but
/// 400M params and a 1152-dim embedding. Immich ships this variant for the
/// same text-to-image job. ADR-0007 required the switch be
/// justified by measured recall from `eidetic eval`, not assumed.
const SIGLIP2_SO400M_384: ModelVariant = ModelVariant {
    id: "siglip2-so400m-patch14-384@8ecf3f2bbb135bec33f4bb721c11479bf6a8a254",
    repo: "onnx-community/siglip2-so400m-patch14-384-ONNX",
    revision: "8ecf3f2bbb135bec33f4bb721c11479bf6a8a254",
    vision_model: "onnx/vision_model.onnx",
    text_model: "onnx/text_model.onnx",
    text_model_data: Some("onnx/text_model.onnx_data"),
    image_size: 384,
    embed_dim: 1152,
    // Measured on the 325-asset trip library against base's verdicts. The
    // near-duplicate values flag as many pairs as base's 0.92 did: 330 photo
    // pairs (251 of them the same pairs); 2176 pairs with a frame (1778
    // between two clips' frames, 398 photo against frame), where so400m
    // scores lower, so its value is lower. For duplicates no value separates: burst
    // shots score up to 0.9949, above 13 of base's 18 duplicate pairs, so
    // these are the lowest values with no burst flagged; they keep 5 of 18
    // photo and 2 of 10 video pairs. File identity is a job for a perceptual
    // hash, not a semantic model.
    similarity: Similarity {
        near_duplicate_photos: 0.946,
        near_duplicate_frames: 0.91,
        photo_duplicate: 0.995,
        video_duplicate: 0.985,
    },
};

/// Resolve the `EIDETIC_MODEL` value to a variant.
///
/// Unknown values are rejected rather than silently falling back to `base`:
/// a typo would otherwise produce a whole library of embeddings at the wrong
/// dimension, which only surfaces much later as empty search results.
fn variant_for(raw: Option<&str>) -> Result<&'static ModelVariant> {
    match raw {
        Some("base") => Ok(&SIGLIP2_BASE_256),
        Some("large") => Ok(&SIGLIP2_LARGE_384),
        None | Some("so400m") => Ok(&SIGLIP2_SO400M_384),
        Some(other) => Err(Error::ModelLoad(format!(
            "Unknown EIDETIC_MODEL={other:?}; valid values: base, large, so400m"
        ))),
    }
}

fn current_variant() -> Result<&'static ModelVariant> {
    variant_for(std::env::var("EIDETIC_MODEL").ok().as_deref())
}

/// Identity and width of the variant `EIDETIC_MODEL` currently selects,
/// without loading the model.
///
/// Callers need this *before* deciding whether there is work to do, so it
/// must not touch the model: asking a loaded embedder would mean paying a
/// multi-GiB download only to discover there is nothing to embed.
///
/// The id is the authority on "which model produced this row"; the width is
/// carried alongside it because ranking still has to reject vectors it cannot
/// compare, and two different models can share a width.
pub fn active_model() -> Result<(&'static str, usize)> {
    let v = current_variant()?;
    Ok((v.id, v.embed_dim))
}

/// Side of the square input the variant `EIDETIC_MODEL` selects takes, in
/// pixels, without loading the model: the size to build a [`ModelInput`] at.
pub fn active_input_size() -> Result<u32> {
    Ok(current_variant()?.image_size)
}

/// A picture squashed to the model's square input, the only resize the
/// embedder does. Building one is the costly part of preprocessing a large
/// picture, and needs no model, so it can run on any thread.
pub struct ModelInput(image::DynamicImage);

impl ModelInput {
    /// `img` resized to `size` x `size` with Lanczos3, keeping its colour
    /// type ([`active_input_size`] gives `size`).
    pub fn new(img: &image::DynamicImage, size: u32) -> Self {
        Self(img.resize_exact(size, size, image::imageops::FilterType::Lanczos3))
    }

    /// The squashed picture.
    pub fn image(&self) -> &image::DynamicImage {
        &self.0
    }
}

/// Produces L2-normalised embeddings for images and text. Variant selected
/// via `EIDETIC_MODEL`: `so400m` (default, 1152-dim, best quality), `large`
/// (1024-dim), or `base` (768-dim, about 3.5x cheaper per image: the CPU
/// option).
pub struct SiglipEmbedder {
    vision_session: Session,
    text_session: Session,
    tokenizer: Tokenizer,
    variant: &'static ModelVariant,
    /// [`crate::orientation`]'s sideways and upside-down prompt directions,
    /// embedded on first use.
    orientation_directions: Option<(Vec<f32>, Vec<f32>)>,
}

impl SiglipEmbedder {
    /// Load the active SigLIP 2 variant from `models_dir`.
    ///
    /// Downloads vision/text ONNX files and the tokenizer from HuggingFace
    /// on first call, all from the variant's pinned revision. The large and
    /// so400m variants additionally pull a `.onnx_data` companion holding
    /// external weights.
    pub fn load(models_dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(models_dir)
            .map_err(|e| Error::ModelLoad(format!("cannot create models dir: {e}")))?;

        let variant = current_variant()?;
        let fetch = |file| download_pinned(models_dir, variant.repo, variant.revision, file);
        let vision_path = fetch(variant.vision_model)?;
        // Pre-download the external-data companion (if any) so it sits
        // beside text_model.onnx in the snapshot dir before ort opens it.
        if let Some(data_file) = variant.text_model_data {
            fetch(data_file)?;
        }
        let text_path = fetch(variant.text_model)?;
        let tokenizer_path = fetch(TOKENIZER_FILE)?;

        let mode = parse_accelerator(std::env::var("EIDETIC_ACCELERATOR").ok().as_deref())?;
        if matches!(mode, Mode::CoreML) {
            tracing::warn!(
                "EIDETIC_ACCELERATOR=coreml is set, but CoreML is measured slower than CPU \
                 on SigLIP 2 (CoreML 265 ms/img vs CPU 148 ms/img; end-to-end 2.36x slower). \
                 See README \"Why CoreML is opt-in\" — unset the variable to use CPU."
            );
        }
        let coreml_cache_dir = models_dir.join("coreml-cache");

        let vision_session = build_session(&vision_path, mode, &coreml_cache_dir)?;
        let text_session = build_session(&text_path, mode, &coreml_cache_dir)?;

        let tokenizer = Tokenizer::from_file(&tokenizer_path)
            .map_err(|e| Error::Tokenize(format!("load tokenizer: {e}")))?;

        Ok(Self {
            vision_session,
            text_session,
            tokenizer,
            variant,
            orientation_directions: None,
        })
    }

    pub fn dim(&self) -> usize {
        self.variant.embed_dim
    }

    /// Identity of the artifact set this embedder loaded: the `model_id`
    /// its vectors are stored and searched under.
    pub fn model_id(&self) -> &'static str {
        self.variant.id
    }

    /// Compute an L2-normalised embedding for the image at `path`.
    ///
    /// Synchronous; inference is CPU/GPU-bound. Callers running inside a
    /// Tokio runtime should invoke this on a blocking thread (see the
    /// `embed` command in `eidetic-cli` for the mpsc-worker pattern).
    pub fn embed(&mut self, path: &Path) -> Result<Vec<f32>> {
        let img = crate::image_io::load_oriented_image(path)?;
        self.embed_image(&img)
    }

    /// Embed an already-decoded image — the entry point for video frames,
    /// which arrive from ffmpeg as pixels rather than files (ADR-0011).
    pub fn embed_image(&mut self, img: &image::DynamicImage) -> Result<Vec<f32>> {
        self.embed_input(&ModelInput::new(img, self.variant.image_size))
    }

    /// Embed a picture already squashed to this model's input size. Gives
    /// the same vector as [`Self::embed_image`] on the full-size picture.
    pub fn embed_input(&mut self, input: &ModelInput) -> Result<Vec<f32>> {
        self.check_input(input)?;
        let image_size = self.variant.image_size;
        let pixels = input_pixels(input);
        let shape = [1usize, 3, image_size as usize, image_size as usize];
        let tensor = Tensor::<f32>::from_array((shape, pixels))
            .map_err(|e| Error::Inference(format!("create tensor: {e}")))?;

        let outputs = self
            .vision_session
            .run(ort::inputs!["pixel_values" => tensor])
            .map_err(|e: ort::Error| Error::Inference(e.to_string()))?;

        let (_shape, data) = outputs["pooler_output"]
            .try_extract_tensor::<f32>()
            .map_err(|e| Error::Inference(e.to_string()))?;

        let mut vec: Vec<f32> = data.to_vec();
        l2_normalize(&mut vec);
        Ok(vec)
    }

    /// How sideways `img` looks as it is and turned a quarter either way,
    /// and how much more upside down it looks than turned 180° (see
    /// [`crate::orientation`]). `as_is` is `img`'s own embedding, which every
    /// caller has already computed, so this costs three vision passes.
    /// None when the active model is not one the thresholds were calibrated
    /// for ([`crate::orientation::calibration`]): its scores would mean nothing.
    pub fn sideways_scores(
        &mut self,
        img: &image::DynamicImage,
        as_is: &[f32],
    ) -> Result<Option<crate::orientation::SidewaysScores>> {
        if !crate::orientation::calibrated(self.variant.id) {
            return Ok(None);
        }
        // Squash to the model's square input once and turn that: the same
        // pixels as turning first, give or take rounding, without three
        // full-size copies of a 12-48 MP photo.
        let input = ModelInput::new(img, self.variant.image_size);
        self.sideways_scores_input(&input, as_is)
    }

    /// [`Self::sideways_scores`] for a picture already squashed to this
    /// model's input size: the same scores.
    pub fn sideways_scores_input(
        &mut self,
        input: &ModelInput,
        as_is: &[f32],
    ) -> Result<Option<crate::orientation::SidewaysScores>> {
        use crate::orientation as o;
        if !o::calibrated(self.variant.id) {
            return Ok(None);
        }
        self.check_input(input)?;
        if self.orientation_directions.is_none() {
            let embed_all = |e: &mut Self, prompts: &[&str]| -> Result<Vec<Vec<f32>>> {
                prompts.iter().map(|p| e.embed_text(p)).collect()
            };
            let sideways = embed_all(self, &o::SIDEWAYS_PROMPTS)?;
            let upside_down = embed_all(self, &o::UPSIDE_DOWN_PROMPTS)?;
            let upright = embed_all(self, &o::UPRIGHT_PROMPTS)?;
            self.orientation_directions = Some((
                o::direction(&sideways, &upright),
                o::direction(&upside_down, &upright),
            ));
        }
        let small = &input.0;
        let cw = self.embed_image(&small.rotate90())?;
        let ccw = self.embed_image(&small.rotate270())?;
        let half = self.embed_image(&small.rotate180())?;
        let (side, down) = self
            .orientation_directions
            .as_ref()
            .expect("the directions were embedded just above");
        Ok(Some(o::SidewaysScores {
            as_is: o::dot(as_is, side),
            cw: o::dot(&cw, side),
            ccw: o::dot(&ccw, side),
            upside_down: o::dot(as_is, down) - o::dot(&half, down),
        }))
    }

    /// Refuse an input built for another variant's size.
    fn check_input(&self, input: &ModelInput) -> Result<()> {
        let size = self.variant.image_size;
        if input.0.width() == size && input.0.height() == size {
            Ok(())
        } else {
            Err(Error::Inference(format!(
                "input is {}x{}, but this model takes {size}x{size}",
                input.0.width(),
                input.0.height()
            )))
        }
    }

    pub fn embed_text(&mut self, text: &str) -> Result<Vec<f32>> {
        let ids = tokenize(&self.tokenizer, text)?;

        let seq_shape = [1usize, SEQ_LEN];
        let ids_tensor = Tensor::<i64>::from_array((seq_shape, ids))
            .map_err(|e| Error::Inference(format!("create ids tensor: {e}")))?;

        let outputs = self
            .text_session
            .run(ort::inputs!["input_ids" => ids_tensor])
            .map_err(|e: ort::Error| Error::Inference(e.to_string()))?;

        let (_shape, data) = outputs["pooler_output"]
            .try_extract_tensor::<f32>()
            .map_err(|e| Error::Inference(e.to_string()))?;

        let mut vec: Vec<f32> = data.to_vec();
        l2_normalize(&mut vec);
        Ok(vec)
    }
}

/// Fetch one file from a HuggingFace repo's `main` branch into the local
/// model cache.
///
/// Shared with the face stack (ADR-0010) and whisper so every pipeline uses
/// one download and caching path. SigLIP does not come through here: its
/// files must come from a pinned commit (see [`download_pinned`]).
pub(crate) fn download(
    models_dir: &Path,
    repo: &str,
    filename: &str,
) -> Result<std::path::PathBuf> {
    fetch_revision(models_dir, repo, "main", filename)
}

/// Fetch one file from an immutable `revision` (a full commit hash).
///
/// hf-hub files a download under `snapshots/<commit>/` but only finds it
/// again through a `refs/<revision>` pointer, so a file an older build pulled
/// from `main` would be downloaded again even when `main` was this exact
/// commit. The snapshot directory *is* the commit, so a file already there is
/// the pinned artifact and is used as-is. Anything else, including whatever
/// `main` points at today, is fetched by commit.
fn download_pinned(
    models_dir: &Path,
    repo: &str,
    revision: &str,
    filename: &str,
) -> Result<std::path::PathBuf> {
    let cached = pinned_snapshot_path(models_dir, repo, revision, filename);
    if cached.is_file() {
        return Ok(cached);
    }
    fetch_revision(models_dir, repo, revision, filename)
}

/// Where hf-hub keeps `filename` from commit `revision` of model `repo`.
fn pinned_snapshot_path(
    models_dir: &Path,
    repo: &str,
    revision: &str,
    filename: &str,
) -> std::path::PathBuf {
    models_dir
        .join(format!("models--{}", repo.replace('/', "--")))
        .join("snapshots")
        .join(revision)
        .join(filename)
}

fn fetch_revision(
    models_dir: &Path,
    repo: &str,
    revision: &str,
    filename: &str,
) -> Result<std::path::PathBuf> {
    use hf_hub::api::sync::ApiBuilder;
    use hf_hub::{Repo, RepoType};

    tracing::info!("Loading {filename} from {repo}@{revision}…");

    let api = ApiBuilder::new()
        .with_cache_dir(models_dir.to_path_buf())
        .build()
        .map_err(|e| Error::ModelDownload(e.to_string()))?;

    let path = api
        .repo(Repo::with_revision(
            repo.to_string(),
            RepoType::Model,
            revision.to_string(),
        ))
        .get(filename)
        .map_err(|e| Error::ModelDownload(format!("{filename}: {e}")))?;

    Ok(path)
}

/// Build a session using whichever accelerator `EIDETIC_ACCELERATOR` selects.
///
/// The face models (ADR-0010) go through here so they inherit the same CPU /
/// CUDA / CoreML handling as SigLIP, including the fail-loudly behaviour when
/// an explicitly requested provider cannot be registered.
pub(crate) fn session_for_current_accelerator(
    model_path: &Path,
    models_dir: &Path,
) -> Result<Session> {
    let mode = parse_accelerator(std::env::var("EIDETIC_ACCELERATOR").ok().as_deref())?;
    build_session(model_path, mode, &models_dir.join("coreml-cache"))
}

/// Build an ort `Session` from a model file, registering the execution
/// provider implied by `mode`. CoreML is only registered on macOS; on
/// other targets, `Mode::Default` and `Mode::Cpu` both fall through to
/// the CPU EP, and `Mode::CoreML` errors. `coreml_cache_dir` is where ort
/// stores the compiled CoreML model so subsequent loads skip recompile.
fn build_session(model_path: &Path, mode: Mode, coreml_cache_dir: &Path) -> Result<Session> {
    // A cuda build loads ONNX Runtime dynamically (ort/load-dynamic). With
    // ORT_DYLIB_PATH unset, ort falls back to its download-binaries path and
    // silently fetches a CPU-only runtime from the network at first use —
    // observed as a mysterious multi-minute stall. Refuse loudly instead.
    #[cfg(feature = "cuda")]
    if std::env::var_os("ORT_DYLIB_PATH").is_none() {
        return Err(Error::ModelLoad(
            "this binary was built with --features cuda, which loads ONNX Runtime \
             dynamically: set ORT_DYLIB_PATH=/path/to/libonnxruntime.so from a CUDA \
             build (>= 1.27 for Blackwell GPUs) and put its lib dir plus cuDNN 9 on \
             LD_LIBRARY_PATH. See ADR-0006."
                .into(),
        ));
    }

    let mut builder =
        Session::builder().map_err(|e: ort::Error| Error::ModelLoad(e.to_string()))?;

    #[cfg(target_os = "macos")]
    {
        match mode {
            Mode::Cuda => {
                return Err(Error::ModelLoad(
                    "EIDETIC_ACCELERATOR=cuda requested on macOS host (CUDA is non-macOS only)"
                        .into(),
                ));
            }
            Mode::CoreML => {
                std::fs::create_dir_all(coreml_cache_dir).map_err(|e| {
                    Error::ModelLoad(format!(
                        "cannot create CoreML cache dir {}: {e}",
                        coreml_cache_dir.display()
                    ))
                })?;
                tracing::info!(
                    accelerator = "coreml",
                    model = %model_path.display(),
                    cache = %coreml_cache_dir.display(),
                    "registering CoreML EP (NeuralNetwork, ComputeUnits::All)"
                );
                builder = builder
                    .with_execution_providers([CoreML::default()
                        .with_compute_units(ComputeUnits::All)
                        .with_model_cache_dir(coreml_cache_dir.display().to_string())
                        .build()])
                    .map_err(|e| Error::ModelLoad(e.to_string()))?;
            }
            Mode::Default | Mode::Cpu => {
                tracing::info!(
                    accelerator = "cpu",
                    model = %model_path.display(),
                    "using CPU EP"
                );
            }
        }
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = coreml_cache_dir;
        match mode {
            Mode::CoreML => {
                return Err(Error::ModelLoad(
                    "EIDETIC_ACCELERATOR=coreml requested on non-macOS host".into(),
                ));
            }
            Mode::Cuda => {
                #[cfg(feature = "cuda")]
                {
                    tracing::info!(
                        accelerator = "cuda",
                        model = %model_path.display(),
                        "registering CUDA EP (device 0)"
                    );
                    // error_on_failure: the user explicitly asked for CUDA, so
                    // a registration failure (missing cuDNN, wrong ORT build,
                    // no kernels for this GPU) must be an error, not ort's
                    // default silent fall-back to CPU. Same fail-loudly rule
                    // as parse_accelerator and EIDETIC_MODEL.
                    builder = builder
                        .with_execution_providers([CUDA::default().build().error_on_failure()])
                        .map_err(|e| Error::ModelLoad(e.to_string()))?;
                }
                #[cfg(not(feature = "cuda"))]
                {
                    return Err(Error::ModelLoad(
                        "EIDETIC_ACCELERATOR=cuda requested but this binary was built without \
                         the `cuda` feature (rebuild with --features cuda)"
                            .into(),
                    ));
                }
            }
            Mode::Default | Mode::Cpu => {
                // ort always builds in the CPU EP; nothing to register.
                tracing::info!(
                    accelerator = "cpu",
                    model = %model_path.display(),
                    "using CPU EP"
                );
            }
        }
    }

    builder
        .commit_from_file(model_path)
        .map_err(|e| Error::ModelLoad(format!("{}: {e}", model_path.display())))
}

/// The model's pixel tensor for `input`: 8-bit RGB in CHW layout, each value
/// normalised to [-1.0, 1.0] as SigLIP 2 expects, (pixel / 255.0 - 0.5) / 0.5.
fn input_pixels(input: &ModelInput) -> Vec<f32> {
    let rgb = input.0.to_rgb8();
    let raw = rgb.as_raw(); // contiguous HWC, length 3*w*h
    let plane = rgb.width() as usize * rgb.height() as usize;
    debug_assert_eq!(raw.len(), 3 * plane);
    let mut chw = vec![0.0f32; 3 * plane];
    for i in 0..plane {
        let r = raw[3 * i] as f32;
        let g = raw[3 * i + 1] as f32;
        let b = raw[3 * i + 2] as f32;
        chw[i] = (r / 255.0 - 0.5) / 0.5;
        chw[plane + i] = (g / 255.0 - 0.5) / 0.5;
        chw[2 * plane + i] = (b / 255.0 - 0.5) / 0.5;
    }
    chw
}

fn tokenize(tokenizer: &Tokenizer, text: &str) -> Result<Vec<i64>> {
    let encoding = tokenizer
        .encode(text, true)
        .map_err(|e| Error::Tokenize(e.to_string()))?;

    let mut ids: Vec<i64> = encoding.get_ids().iter().map(|&x| x as i64).collect();

    // Truncate then pad to exactly SEQ_LEN tokens. SigLIP's text encoder is
    // bidirectional and does not consume an attention mask.
    ids.truncate(SEQ_LEN);
    ids.resize(SEQ_LEN, PAD_TOKEN_ID);

    Ok(ids)
}

fn l2_normalize(v: &mut [f32]) {
    let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 1e-8 {
        v.iter_mut().for_each(|x| *x /= norm);
    }
}

#[cfg(test)]
mod tests {
    /// Each calibrated model has its own similarity thresholds; an id
    /// never measured (or a typo) compares at base's.
    #[test]
    fn similarity_thresholds_follow_the_model_id() {
        assert_eq!(similarity(SIGLIP2_BASE_256.id), Similarity::BASE);
        let so400m = similarity(SIGLIP2_SO400M_384.id);
        assert_eq!(so400m.near_duplicate_photos, 0.946);
        assert_eq!(so400m.near_duplicate_frames, 0.91);
        assert_eq!(so400m.photo_duplicate, 0.995);
        assert_eq!(similarity(SIGLIP2_LARGE_384.id), Similarity::BASE);
        assert_eq!(similarity("not-a-model"), Similarity::BASE);
    }

    /// A model revision bump must come with new orientation thresholds; an
    /// id typo would silently switch detection off.
    #[test]
    fn orientation_calibrations_name_real_models() {
        use crate::orientation::{BASE_MODEL, SO400M_MODEL, calibrated};
        assert_eq!(BASE_MODEL, SIGLIP2_BASE_256.id);
        assert_eq!(SO400M_MODEL, SIGLIP2_SO400M_384.id);
        assert!(calibrated(SIGLIP2_BASE_256.id) && calibrated(SIGLIP2_SO400M_384.id));
        assert!(!calibrated(SIGLIP2_LARGE_384.id));
    }

    use super::*;

    #[cfg(feature = "heic")]
    fn make_synthetic_heic(dir: &std::path::Path, w: u32, h: u32) -> std::path::PathBuf {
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
    fn l2_normalize_zero_vector_unchanged() {
        let mut v = vec![0.0f32; 768];
        l2_normalize(&mut v);
        assert!(v.iter().all(|&x| x == 0.0));
    }

    // Note: tokenize() requires a real tokenizer file and is tested end-to-end
    // by the #[ignore] integration test below (image_embedding_is_768_dim_and_normalized).

    /// The model's tensor for a [`ModelInput`] equals resizing the full
    /// picture straight to 8-bit RGB and laying it out pixel by pixel, bit
    /// for bit, whatever the source's colour type or shape.
    #[test]
    fn preprocess_image_chw_layout_matches_naive() {
        use image::{DynamicImage, ImageBuffer, Rgb, Rgba};

        let (w, h) = (13u32, 9u32);
        let rgb8 = ImageBuffer::from_fn(w, h, |x, y| {
            Rgb([(x * 17) as u8, (y * 23) as u8, ((x + y) * 11) as u8])
        });
        let rgba8 = ImageBuffer::from_fn(w, h, |x, y| {
            Rgba([
                (x * 19) as u8,
                (y * 7) as u8,
                (x * y) as u8,
                (200 + x) as u8,
            ])
        });
        let rgb16 = ImageBuffer::from_fn(w, h, |x, y| {
            Rgb([
                (x * 4099) as u16,
                (y * 7001) as u16,
                ((x + y) * 2503) as u16,
            ])
        });
        let sources = [
            DynamicImage::ImageRgb8(rgb8.clone()),
            DynamicImage::ImageRgba8(rgba8),
            DynamicImage::ImageRgb16(rgb16),
            // Already square and at the input size: resized all the same.
            DynamicImage::ImageRgb8(ImageBuffer::from_fn(6, 6, |x, y| *rgb8.get_pixel(x, y))),
        ];
        for img in &sources {
            for size in [4u32, 6] {
                // The formula before the resize moved into ModelInput.
                let s = size as usize;
                let rgb = img
                    .resize_exact(size, size, image::imageops::FilterType::Lanczos3)
                    .into_rgb8();
                let mut naive = vec![0.0f32; 3 * s * s];
                for y in 0..s {
                    for x in 0..s {
                        let pixel = rgb.get_pixel(x as u32, y as u32);
                        for c in 0..3usize {
                            naive[c * s * s + y * s + x] = (pixel.0[c] as f32 / 255.0 - 0.5) / 0.5;
                        }
                    }
                }
                let got = input_pixels(&ModelInput::new(img, size));
                assert_eq!(got, naive, "{:?} at {size}", img.color());
            }
        }
    }

    #[test]
    fn l2_normalize_arbitrary_vector() {
        let mut v = vec![1.0f32, 2.0, 2.0];
        l2_normalize(&mut v);
        let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((norm - 1.0).abs() < 1e-6);
        // Original: [1, 2, 2], magnitude = 3.0, normalized = [1/3, 2/3, 2/3]
        assert!((v[0] - 1.0 / 3.0).abs() < 1e-6);
        assert!((v[1] - 2.0 / 3.0).abs() < 1e-6);
    }

    #[test]
    fn parse_accelerator_happy_paths() {
        assert_eq!(parse_accelerator(None).unwrap(), Mode::Default);
        assert_eq!(parse_accelerator(Some("coreml")).unwrap(), Mode::CoreML);
        assert_eq!(parse_accelerator(Some("cuda")).unwrap(), Mode::Cuda);
        assert_eq!(parse_accelerator(Some("cpu")).unwrap(), Mode::Cpu);
    }

    #[test]
    fn parse_accelerator_unknown_value_errors() {
        let err = parse_accelerator(Some("metal")).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("metal"),
            "expected error to mention the bad value, got: {msg}"
        );
        assert!(
            msg.contains("coreml"),
            "expected error to list valid values, got: {msg}"
        );
        assert!(
            msg.contains("cuda"),
            "expected error to list valid values, got: {msg}"
        );
        assert!(
            msg.contains("cpu"),
            "expected error to list valid values, got: {msg}"
        );
    }

    #[test]
    fn variant_for_known_values() {
        assert_eq!(
            variant_for(None).unwrap().embed_dim,
            1152,
            "so400m is the default"
        );
        assert_eq!(variant_for(Some("base")).unwrap().embed_dim, 768);
        assert_eq!(variant_for(Some("large")).unwrap().embed_dim, 1024);
        assert_eq!(variant_for(Some("so400m")).unwrap().embed_dim, 1152);
    }

    #[test]
    fn variant_for_so400m_pulls_external_text_weights() {
        // The text model ships its weights in a companion file; forgetting to
        // download it makes ort fail at session load.
        let v = variant_for(Some("so400m")).unwrap();
        assert_eq!(v.text_model_data, Some("onnx/text_model.onnx_data"));
        assert_eq!(v.image_size, 384);
    }

    const VARIANTS: [&ModelVariant; 3] =
        [&SIGLIP2_BASE_256, &SIGLIP2_LARGE_384, &SIGLIP2_SO400M_384];

    #[test]
    fn every_variant_pins_the_verified_upstream_commit() {
        // Commits read from huggingface.co/api/models/<repo>/revision/main
        // (ADR-0013). Changing one is a deliberate model change that must go
        // through this test and the ADR, never a quiet edit.
        let expected = [
            (
                "onnx-community/siglip2-base-patch16-256-ONNX",
                "d1114256522a37ffa257a0a58017348ab0058db2",
            ),
            (
                "onnx-community/siglip2-large-patch16-384-ONNX",
                "257daa8df5100fdd0add12f4c2187aebf0beb409",
            ),
            (
                "onnx-community/siglip2-so400m-patch14-384-ONNX",
                "8ecf3f2bbb135bec33f4bb721c11479bf6a8a254",
            ),
        ];
        for (v, (repo, rev)) in VARIANTS.iter().zip(expected) {
            assert_eq!(v.repo, repo);
            assert_eq!(v.revision, rev);
            // A full commit hash, not a branch or tag that can move.
            assert_eq!(v.revision.len(), 40, "{}: not a full commit", v.repo);
            assert!(v.revision.bytes().all(|b| b.is_ascii_hexdigit()));
        }
    }

    #[test]
    fn model_id_names_the_pinned_artifact_set() {
        for v in VARIANTS {
            let (name, rev) = v.id.split_once('@').expect("id is <variant>@<revision>");
            assert_eq!(rev, v.revision, "{}: id must move with the revision", v.id);
            // Rows from before pinning carry the bare name (migration 009);
            // they must not count as produced by the pinned set.
            assert_ne!(v.id, name);
        }
        let ids: std::collections::HashSet<_> = VARIANTS.iter().map(|v| v.id).collect();
        assert_eq!(ids.len(), VARIANTS.len(), "ids must be distinct");
        assert_eq!(
            variant_for(None).unwrap().id,
            "siglip2-so400m-patch14-384@8ecf3f2bbb135bec33f4bb721c11479bf6a8a254",
            "the default (ADR-0007): changing it re-embeds every library"
        );
    }

    #[test]
    fn pinned_download_uses_the_commit_snapshot_and_ignores_others() {
        // Offline: seed an hf-hub-shaped cache and check routing without
        // touching the network. Every required file under the pinned commit
        // is served as-is; a file under any other snapshot (what `main`
        // resolved to for an older build) is not the pinned path.
        let tmp = tempfile::tempdir().expect("tmpdir");
        let v = &SIGLIP2_SO400M_384;
        let root = tmp
            .path()
            .join("models--onnx-community--siglip2-so400m-patch14-384-ONNX");
        let files = [
            v.vision_model,
            v.text_model,
            v.text_model_data.expect("so400m has external text weights"),
            TOKENIZER_FILE,
        ];
        for f in files {
            let pinned = root.join("snapshots").join(v.revision).join(f);
            std::fs::create_dir_all(pinned.parent().expect("has parent")).expect("mkdir");
            std::fs::write(&pinned, b"pinned").expect("write");
            let got = download_pinned(tmp.path(), v.repo, v.revision, f).expect("cached");
            assert_eq!(got, pinned);
        }

        let other = root
            .join("snapshots")
            .join("0".repeat(40))
            .join(TOKENIZER_FILE);
        std::fs::create_dir_all(other.parent().expect("has parent")).expect("mkdir");
        std::fs::write(&other, b"main").expect("write");
        let resolved = pinned_snapshot_path(tmp.path(), v.repo, v.revision, TOKENIZER_FILE);
        assert_ne!(resolved, other);
        assert_eq!(std::fs::read(resolved).expect("read"), b"pinned");
    }

    #[test]
    fn variant_for_unknown_value_errors() {
        // A silent fallback would embed the whole library at the wrong
        // dimension before anyone noticed.
        let err = variant_for(Some("so400")).unwrap_err().to_string();
        assert!(err.contains("so400"), "should echo the bad value: {err}");
        assert!(err.contains("so400m"), "should list valid values: {err}");
    }

    #[test]
    fn parse_accelerator_empty_string_is_unknown() {
        // Empty string is "set but empty"; treat as a typo, not as unset.
        let err = parse_accelerator(Some("")).unwrap_err();
        assert!(err.to_string().contains("Unknown EIDETIC_ACCELERATOR"));
    }

    #[test]
    #[cfg(feature = "heic")]
    fn preprocess_image_accepts_heic_source() {
        crate::ensure_heic_registered();
        let tmp = tempfile::tempdir().expect("tmpdir");
        let src = make_synthetic_heic(tmp.path(), 64, 64);

        let img = crate::image_io::load_oriented_image(&src).expect("decode HEIC");
        let pixels = input_pixels(&ModelInput::new(&img, 224));
        assert_eq!(pixels.len(), 3 * 224 * 224);
    }

    #[test]
    #[ignore = "requires SigLIP 2 ONNX model; set EIDETIC_MODELS_CACHE and EIDETIC_TEST_IMAGE"]
    fn image_embedding_has_the_model_width_and_is_normalized() {
        let models_dir = std::env::var("EIDETIC_MODELS_CACHE")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| {
                std::path::PathBuf::from(std::env::var("HOME").unwrap())
                    .join(".cache/eidetic/models")
            });

        let mut embedder = SiglipEmbedder::load(&models_dir).expect("load embedder");

        let test_image = std::env::var("EIDETIC_TEST_IMAGE")
            .map(std::path::PathBuf::from)
            .expect("set EIDETIC_TEST_IMAGE=/path/to/any.jpg");

        let emb = embedder.embed(&test_image).expect("embed image");
        assert_eq!(emb.len(), embedder.dim());
        let dot: f32 = emb.iter().map(|x| x * x).sum();
        assert!((dot - 1.0).abs() < 1e-4, "not normalized: dot={dot}");
    }
}
