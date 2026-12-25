//! Video probing and frame extraction by shelling out to ffmpeg (ADR-0011).
//!
//! ffmpeg/ffprobe are *runtime-optional*: when the binaries are missing,
//! [`ffmpeg`]/[`ffprobe`] return `None` and callers skip video work with a
//! warning instead of failing. No Cargo feature — the build never changes.
//!
//! Everything here shapes three features at once: the probed duration and
//! dimensions land on the asset row, extracted frames feed both thumbnails
//! and per-frame SigLIP embeddings, and the frame timestamps are the cut
//! points reel generation uses later.

use crate::subprocess::{self, Budget};
use crate::{Error, Result};
use chrono::{DateTime, Utc};
use image::DynamicImage;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

// Deadlines for every ffmpeg/ffprobe run here. They exist to catch wedged
// decoders and stalled disks, not as performance targets, so they sit far
// past plausible real speeds. Budgets scale with the media's duration.
const VERSION_DEADLINE: Duration = Duration::from_secs(30);
const PROBE_DEADLINE: Duration = Duration::from_secs(30);
const FRAME_DEADLINE: Duration = Duration::from_secs(30);
/// Decoder threads for a single-frame grab. One frame needs few threads, and
/// each decoder thread holds its own frames, tens of MB each at 4K 10-bit;
/// left to itself ffmpeg starts one per core, up to 16.
const FRAME_DECODE_THREADS: &str = "2";
/// Audio decode at as slow as 0.5x realtime.
const AUDIO: Budget = Budget::new(Duration::from_secs(120), 2.0);
/// A software H.264 transcode at as slow as ~0.033x realtime.
const PLAYBACK: Budget = Budget::new(Duration::from_secs(600), 30.0);
/// A full decode through the scene filter.
const SCENES: Budget = Budget::new(Duration::from_secs(300), 20.0);

/// Most samples reserved up front for an audio decode (128 MiB of f32), so
/// a lying duration header can't force a huge allocation.
const RESERVE_CAP_SAMPLES: usize = 1 << 25;

/// Everything worth keeping from one `ffprobe` run.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct VideoProbe {
    pub duration_secs: Option<f64>,
    pub video_codec: Option<String>,
    /// Display dimensions: coded width/height with any 90-degree display
    /// rotation already applied, so portrait phone videos report portrait.
    pub width: Option<i64>,
    pub height: Option<i64>,
    /// From the container's `creation_time` tag — the video analogue of
    /// EXIF DateTimeOriginal.
    pub date_taken: Option<DateTime<Utc>>,
    /// From the QuickTime ISO 6709 location tag iPhones write.
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,
    /// Average frame rate of the video stream, e.g. 29.97. The OTIO export
    /// expresses clip ranges at each source's real rate.
    pub frame_rate: Option<f64>,
    /// Clockwise display rotation from the stream's displaymatrix (0, 90,
    /// 180 or 270); None without a video stream. ffmpeg applies it on
    /// decode, so it describes the container, not the pixels: a phone
    /// recording with orientation lock can still hold sideways content at 0.
    pub rotation_cw: Option<u16>,
    /// The video stream is HDR: a PQ (`smpte2084`) or HLG (`arib-std-b67`)
    /// transfer, which every iPhone since the 12 records by default. Decoded
    /// as-is it looks washed out and grey; see [`hdr_to_sdr`].
    pub hdr: bool,
    /// The video stream's colour matrix as ffprobe names it (`bt709`,
    /// `bt470bg`, `smpte170m`, ...); `None` when the file does not say.
    pub color_space: Option<String>,
    /// The recording device's make and model from the container tags (see
    /// [`MAKE_KEYS`], [`MODEL_KEYS`]), trimmed; `None` when no key holds one.
    pub camera_make: Option<String>,
    pub camera_model: Option<String>,
    /// Every `format.tags` entry as a flat object of strings, the shape a
    /// photo's EXIF is stored in; `None` when the container has no tags.
    pub tags: Option<serde_json::Value>,
}

impl From<&VideoProbe> for eidetic_db::VideoMeta {
    fn from(p: &VideoProbe) -> Self {
        Self {
            duration_secs: p.duration_secs,
            video_codec: p.video_codec.clone(),
            pixel_width: p.width,
            pixel_height: p.height,
            camera_make: p.camera_make.clone(),
            camera_model: p.camera_model.clone(),
            raw: p.tags.clone(),
        }
    }
}

/// Container tags naming the device's make, most specific first: iPhone
/// (`com.apple.quicktime.make`), Android since 11 (`com.android.manufacturer`),
/// and the QuickTime user-data atom `©mak` that cameras write, which ffmpeg's
/// mov demuxer names `make`.
pub const MAKE_KEYS: [&str; 4] = [
    "com.apple.quicktime.make",
    "com.android.manufacturer",
    "make",
    "manufacturer",
];
/// Container tags naming the device's model, in the order of [`MAKE_KEYS`]
/// (`©mod` is ffmpeg's `model`).
pub const MODEL_KEYS: [&str; 3] = ["com.apple.quicktime.model", "com.android.model", "model"];
/// Container tags naming the software that wrote the file: iOS's version on
/// an iPhone, the `©swr` atom, and ffmpeg's `encoder` (where many apps also
/// put their own name).
pub const SOFTWARE_KEYS: [&str; 3] = ["com.apple.quicktime.software", "software", "encoder"];

/// The first of `keys` whose value in `tags` is a non-empty string, trimmed.
pub fn first_tag<'a>(tags: &'a serde_json::Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .filter_map(|k| tags.get(*k)?.as_str())
        .map(str::trim)
        .find(|v| !v.is_empty())
}

/// The filter chain that tone-maps an HDR picture to SDR BT.709: linearise,
/// convert BT.2020 primaries, compress highlights with Hable (it keeps a
/// sunset's colour where Mobius and Reinhard clip it; compared on real iPhone
/// HLG footage), then encode BT.709 limited range. It first declares the
/// input BT.2020, which HLG and PQ video is in practice: a file that tags
/// only its transfer otherwise fails zscale outright ("no path between
/// colorspaces"), and zscale's own input overrides don't apply to a tag
/// that is missing.
/// It ends in BT.709 YUV but leaves the pixel format to the caller's last
/// step (a delivery format, or RGB for a PNG frame).
const HDR_TO_SDR: &str = "setparams=color_primaries=bt2020:colorspace=bt2020nc,\
                          zscale=t=linear:npl=100,format=gbrpf32le,zscale=p=bt709,\
                          tonemap=hable:desat=0,zscale=t=bt709:m=bt709:r=tv";

/// The filter that makes `probe`'s source SDR, or `None` when it already is.
/// Also `None` when this ffmpeg lacks `zscale` (built without libzimg): the
/// picture then stays washed out, logged once, rather than failing.
pub fn hdr_to_sdr(probe: &VideoProbe) -> Option<&'static str> {
    static ZSCALE: OnceLock<bool> = OnceLock::new();
    if !probe.hdr {
        return None;
    }
    let available = *ZSCALE.get_or_init(|| {
        let found = has_filter("zscale");
        if !found {
            tracing::warn!("ffmpeg has no zscale filter (libzimg): HDR video will look washed out");
        }
        found
    });
    available.then_some(HDR_TO_SDR)
}

/// Whether this ffmpeg has filter `name` (`ffmpeg -filters`). Callers keep
/// the answer: it is one ffmpeg run.
fn has_filter(name: &str) -> bool {
    ffmpeg().is_some_and(|ffmpeg| {
        subprocess::run(
            Command::new(ffmpeg).args(["-hide_banner", "-filters"]),
            ffmpeg,
            VERSION_DEADLINE,
        )
        .is_ok_and(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .any(|l| l.split_whitespace().nth(1) == Some(name))
        })
    })
}

/// [`hdr_to_sdr`] for the video at `path`, probing it: `None` for an SDR
/// source, a file that won't probe, or no ffprobe. Probe once per video and
/// pass the result to every [`extract_frame`] of it.
pub fn sdr_filter(path: &Path) -> Option<&'static str> {
    probe(path).ok().flatten().as_ref().and_then(hdr_to_sdr)
}

/// Locate a binary: `$env_var` override first, then trust `PATH`.
///
/// The PATH probe actually executes `<name> -version` once — a name that
/// resolves but can't run (broken install) is treated as absent.
fn resolve(env_var: &str, name: &str) -> Option<PathBuf> {
    if let Ok(v) = std::env::var(env_var) {
        let p = PathBuf::from(v);
        return p.exists().then_some(p);
    }
    match subprocess::run(
        Command::new(name).arg("-version"),
        Path::new(name),
        VERSION_DEADLINE,
    ) {
        Ok(_) => Some(PathBuf::from(name)),
        Err(e @ Error::SubprocessTimeout { .. }) => {
            // The answer is cached for the process, so say why it is absent.
            tracing::warn!(
                "{name} -version took over {VERSION_DEADLINE:?}; treating {name} as \
                 unavailable for this process: {e}"
            );
            None
        }
        Err(_) => None,
    }
}

/// Path to ffprobe, or `None` if unavailable. Resolved once per process.
pub fn ffprobe() -> Option<&'static Path> {
    static FFPROBE: OnceLock<Option<PathBuf>> = OnceLock::new();
    FFPROBE
        .get_or_init(|| resolve("EIDETIC_FFPROBE_PATH", "ffprobe"))
        .as_deref()
}

/// Path to ffmpeg, or `None` if unavailable. Resolved once per process.
pub fn ffmpeg() -> Option<&'static Path> {
    static FFMPEG: OnceLock<Option<PathBuf>> = OnceLock::new();
    FFMPEG
        .get_or_init(|| resolve("EIDETIC_FFMPEG_PATH", "ffmpeg"))
        .as_deref()
}

/// Probe a video file. `Ok(None)` when ffprobe is not installed; `Err` only
/// when ffprobe ran and failed (corrupt file, not a video, ...).
pub fn probe(path: &Path) -> Result<Option<VideoProbe>> {
    let Some(ffprobe) = ffprobe() else {
        return Ok(None);
    };
    let out = subprocess::run(
        Command::new(ffprobe)
            .args([
                "-v",
                "error",
                "-print_format",
                "json",
                "-show_format",
                "-show_streams",
            ])
            .arg(path),
        path,
        PROBE_DEADLINE,
    )?;
    Ok(Some(parse_probe(&probe_json(path, &out.stdout)?)))
}

fn probe_json(path: &Path, stdout: &[u8]) -> Result<serde_json::Value> {
    serde_json::from_slice(stdout).map_err(|e| Error::VideoProbe {
        path: path.to_path_buf(),
        detail: format!("unparseable ffprobe JSON: {e}"),
    })
}

/// The duration that sizes a full-decode deadline, from a [`probe`] of the
/// file: `None` when it can't be read, so the budget assumes a long file. A
/// probe that timed out is returned as the error: a file whose header won't
/// parse in that time is wedged, and decoding it would wedge too.
fn deadline_duration(probed: Result<Option<VideoProbe>>) -> Result<Option<f64>> {
    match probed {
        Ok(p) => Ok(p.and_then(|p| p.duration_secs)),
        Err(e @ Error::SubprocessTimeout { .. }) => Err(e),
        Err(_) => Ok(None),
    }
}

/// Pull the fields we keep out of ffprobe's JSON. Split from [`probe`] so it
/// is testable without running ffprobe.
fn parse_probe(json: &serde_json::Value) -> VideoProbe {
    let format = &json["format"];
    let tags = &format["tags"];

    let duration_secs = parse_duration(json);

    // First stream whose codec_type is "video" — audio-only containers have
    // none, and then codec/width/height stay None.
    let video_stream = json["streams"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|s| s["codec_type"].as_str() == Some("video"));

    let hdr = video_stream.is_some_and(|s| {
        matches!(
            s["color_transfer"].as_str(),
            Some("smpte2084" | "arib-std-b67")
        )
    });
    let color_space = video_stream
        .and_then(|s| s["color_space"].as_str())
        .filter(|c| !c.is_empty() && *c != "unknown")
        .map(str::to_string);
    let (video_codec, width, height, frame_rate, rotation_cw) = match video_stream {
        Some(s) => {
            let rotation = stream_rotation(s);
            let rotated = rotation % 180 != 0;
            let (w, h) = (s["width"].as_i64(), s["height"].as_i64());
            (
                s["codec_name"].as_str().map(str::to_string),
                if rotated { h } else { w },
                if rotated { w } else { h },
                s["avg_frame_rate"]
                    .as_str()
                    .or_else(|| s["r_frame_rate"].as_str())
                    .and_then(parse_rational)
                    .filter(|r| *r > 0.0),
                // displaymatrix angles are counter-clockwise.
                Some(((360 - rotation) % 360) as u16),
            )
        }
        None => (None, None, None, None, None),
    };

    let date_taken = tags["creation_time"]
        .as_str()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc));

    let (latitude, longitude) = tags["com.apple.quicktime.location.ISO6709"]
        .as_str()
        .or_else(|| tags["location"].as_str())
        .and_then(parse_iso6709)
        .map_or((None, None), |(la, lo)| (Some(la), Some(lo)));

    let camera_make = first_tag(tags, &MAKE_KEYS).map(str::to_string);
    let camera_model = first_tag(tags, &MODEL_KEYS).map(str::to_string);
    let tags = tags.as_object().filter(|t| !t.is_empty()).map(|t| {
        let flat: serde_json::Map<String, serde_json::Value> = t
            .iter()
            .map(|(k, v)| {
                let text = v.as_str().map_or_else(|| v.to_string(), str::to_string);
                (k.clone(), serde_json::Value::String(text))
            })
            .collect();
        serde_json::Value::Object(flat)
    });

    VideoProbe {
        duration_secs,
        video_codec,
        width,
        height,
        date_taken,
        latitude,
        longitude,
        frame_rate,
        rotation_cw,
        hdr,
        color_space,
        camera_make,
        camera_model,
        tags,
    }
}

/// Parse ffprobe's rational rate strings: `"30000/1001"` or `"25"`.
/// `"0/0"` (streams with no rate) yields None via the caller's filter.
fn parse_rational(s: &str) -> Option<f64> {
    match s.split_once('/') {
        Some((n, d)) => {
            let (n, d) = (n.parse::<f64>().ok()?, d.parse::<f64>().ok()?);
            (d != 0.0).then(|| n / d)
        }
        None => s.parse().ok(),
    }
}

/// A stream's display rotation in degrees, from the displaymatrix side data.
/// 0 when absent. ffprobe reports e.g. -90 for typical portrait phone video.
fn stream_rotation(stream: &serde_json::Value) -> i64 {
    stream["side_data_list"]
        .as_array()
        .into_iter()
        .flatten()
        .find_map(|sd| sd["rotation"].as_i64())
        .unwrap_or(0)
        .rem_euclid(360)
}

/// Parse an ISO 6709 point string like `+28.6139+077.2090+216.000/` into
/// `(lat, lon)`. Altitude and the trailing CRS are ignored.
fn parse_iso6709(s: &str) -> Option<(f64, f64)> {
    let s = s.trim_end_matches('/');
    // Latitude and longitude each start with a mandatory sign; split on the
    // sign positions after the first character.
    let signs: Vec<usize> = s
        .char_indices()
        .skip(1)
        .filter(|(_, c)| *c == '+' || *c == '-')
        .map(|(i, _)| i)
        .collect();
    let lon_start = *signs.first()?;
    let lon_end = signs.get(1).copied().unwrap_or(s.len());
    let lat: f64 = s[..lon_start].parse().ok()?;
    let lon: f64 = s[lon_start..lon_end].parse().ok()?;
    (lat.abs() <= 90.0 && lon.abs() <= 180.0).then_some((lat, lon))
}

/// Decode one frame at `ts_secs` into a [`DynamicImage`].
///
/// ffmpeg applies the display rotation during decode, so the frame comes out
/// upright — the same convention `load_oriented_image` gives photos.
/// `Ok(None)` when ffmpeg is not installed. A run past its deadline is
/// [`Error::SubprocessTimeout`], so a caller sampling many frames of one
/// file can stop instead of waiting out the deadline again per frame.
///
/// `sdr` is an optional `-vf` chain: the source's [`sdr_filter`], so an HDR
/// source comes out as SDR, possibly followed by a scale.
///
/// The decoder runs on [`FRAME_DECODE_THREADS`] threads, so callers that grab
/// frames in parallel hold a bounded number of frames per grab. ffmpeg's HEVC
/// and H.264 decoders give the same frame whatever the thread count.
pub fn extract_frame(path: &Path, ts_secs: f64, sdr: Option<&str>) -> Result<Option<DynamicImage>> {
    let Some(ffmpeg) = ffmpeg() else {
        return Ok(None);
    };
    let frame_err = |detail: String| Error::FrameExtract {
        path: path.to_path_buf(),
        ts_secs,
        detail,
    };
    let mut cmd = Command::new(ffmpeg);
    // `-threads` before `-i` is the decoder's option.
    cmd.args(["-v", "error", "-threads", FRAME_DECODE_THREADS])
        .args(["-ss", &format!("{ts_secs:.3}")])
        .arg("-i")
        .arg(path);
    if let Some(sdr) = sdr {
        cmd.args(["-vf", sdr]);
    }
    let out = subprocess::run(
        cmd.args(["-frames:v", "1", "-f", "image2pipe", "-vcodec", "png", "-"]),
        path,
        FRAME_DEADLINE,
    )
    // Keep the timestamp in the message: callers log it per frame.
    .map_err(|e| match e {
        Error::SubprocessFailed { .. } => frame_err(e.to_string()),
        other => other,
    })?;
    if out.stdout.is_empty() {
        return Err(frame_err(subprocess::stderr_tail(&out.stderr)));
    }
    let img = image::load_from_memory(&out.stdout).map_err(|source| Error::ImageDecode {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(Some(img))
}

/// Produce a browser-playable MP4 copy of `src` at `dest` (goals-v0.5.md).
///
/// When the video codec is already browser-safe (`codec_is_safe`) only the
/// container is the problem (MKV/AVI), so the video stream is *remuxed*
/// (`-c:v copy`, near-instant). Otherwise it is re-encoded to H.264. Audio
/// is normalised to AAC either way — a remuxed MP4 with PCM audio would
/// play silently. `+faststart` moves the index up front so playback starts
/// before the file finishes downloading.
///
/// A re-encoded HDR source is tone-mapped to SDR ([`hdr_to_sdr`]): browsers
/// show 8-bit H.264 as SDR, so an untouched HLG or PQ picture looks grey.
///
/// Writes to a temp name in `dest`'s directory and renames, so a killed
/// transcode never leaves a half-written file where the server would find
/// it. `Ok(None)` when ffmpeg is not installed.
pub fn transcode_to_playback(src: &Path, dest: &Path, codec_is_safe: bool) -> Result<Option<()>> {
    let Some(ffmpeg) = ffmpeg() else {
        return Ok(None);
    };
    let probed = probe(src);
    let hdr = match &probed {
        Ok(Some(p)) => hdr_to_sdr(p),
        _ => None,
    };
    let duration = deadline_duration(probed)?;
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|source| Error::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    let tmp = dest.with_extension("mp4.part");

    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-y", "-v", "error"]).arg("-i").arg(src);
    if codec_is_safe {
        cmd.args(["-c:v", "copy"]);
    } else {
        if let Some(sdr) = hdr {
            cmd.args(["-vf", sdr]);
        }
        cmd.args([
            "-c:v", "libx264", "-preset", "fast", "-crf", "23", "-pix_fmt", "yuv420p",
        ]);
    }
    // `-f mp4` because the temp name ends in `.part`, which ffmpeg can't
    // infer a muxer from.
    cmd.args([
        "-c:a",
        "aac",
        "-b:a",
        "128k",
        "-movflags",
        "+faststart",
        "-f",
        "mp4",
    ]);
    if let Err(e) = subprocess::run(cmd.arg(&tmp), src, PLAYBACK.deadline(duration)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    std::fs::rename(&tmp, dest).map_err(|source| Error::Io {
        path: dest.to_path_buf(),
        source,
    })?;
    Ok(Some(()))
}

/// Does this file carry an audio stream at all, and how long is it?
///
/// Header-only ffprobe, so it costs nothing next to a decode. Split out
/// because "no audio" and "audio we failed to decode" need opposite
/// treatment and ffmpeg's exit status alone cannot tell them apart. The
/// duration sizes the decode's deadline. `Ok(None)` when ffprobe is missing.
fn probe_audio(path: &Path) -> Result<Option<(bool, Option<f64>)>> {
    let Some(ffprobe) = ffprobe() else {
        return Ok(None);
    };
    let out = subprocess::run(
        Command::new(ffprobe)
            .args([
                "-v",
                "error",
                "-select_streams",
                "a",
                "-show_entries",
                "stream=codec_type:format=duration",
                "-print_format",
                "json",
            ])
            .arg(path),
        path,
        PROBE_DEADLINE,
    )?;
    let json = probe_json(path, &out.stdout)?;
    Ok(Some((parse_has_audio(&json), parse_duration(&json))))
}

/// ffprobe prints `format.duration` as a decimal string.
fn parse_duration(json: &serde_json::Value) -> Option<f64> {
    json["format"]["duration"]
        .as_str()
        .and_then(|s| s.parse().ok())
}

/// Pull the audio-stream verdict out of ffprobe's JSON. Split from
/// [`probe_audio`] so it is testable without running ffprobe.
fn parse_has_audio(json: &serde_json::Value) -> bool {
    json["streams"]
        .as_array()
        .is_some_and(|streams| !streams.is_empty())
}

/// Decode a video's audio track to 16 kHz mono f32 PCM — whisper's input
/// format. `Ok(Some(vec![]))` for a video with no (or empty) audio stream;
/// `Ok(None)` when ffmpeg is missing.
pub fn extract_audio_pcm(path: &Path) -> Result<Option<Vec<f32>>> {
    extract_audio_pcm_at(path, 16_000)
}

/// [`extract_audio_pcm`] at another sample rate — Beat This wants 22.05 kHz,
/// and upsampling the 16 kHz decode would leave its top mel bands empty.
pub fn extract_audio_pcm_at(path: &Path, sample_rate: u32) -> Result<Option<Vec<f32>>> {
    let Some(ffmpeg) = ffmpeg() else {
        return Ok(None);
    };

    // Settle "is there audio here?" before decoding. Deciding it afterwards
    // from ffmpeg's exit status is what made a corrupt or unsupported file
    // indistinguishable from a genuinely silent one: both exit non-zero with
    // nothing on stdout, and the caller stored the failure as a completed
    // zero-segment transcript that no later run would ever retry.
    // Without ffprobe there is no way to make that distinction, so fall
    // through and let a no-audio file fail: it stays pending and retries,
    // which is the recoverable direction to be wrong in.
    let duration = match probe_audio(path)? {
        Some((false, _)) => return Ok(Some(Vec::new())),
        Some((true, duration)) => duration,
        None => None,
    };

    // Saturating casts: NaN or negative durations reserve nothing.
    let reserve = duration.map_or(0, |d| (d * f64::from(sample_rate)).ceil() as usize);
    let reserve = reserve.min(RESERVE_CAP_SAMPLES);
    // Past the probe, any non-zero exit is a real decode failure: it must
    // surface so the asset stays pending and a later run can retry it.
    let out = subprocess::run_with(
        Command::new(ffmpeg)
            .args(["-v", "error", "-i"])
            .arg(path)
            .args(["-vn", "-f", "f32le", "-ac", "1", "-ar"])
            .arg(sample_rate.to_string())
            .arg("-"),
        path,
        AUDIO.deadline(duration),
        move |stdout| read_f32le(stdout, reserve),
    )?;
    Ok(Some(out.stdout))
}

/// Decode a little-endian f32 stream straight into one sample buffer, never
/// holding the bytes as well. A trailing partial sample is dropped.
fn read_f32le(mut r: impl Read, reserve: usize) -> io::Result<Vec<f32>> {
    let mut pcm = Vec::new();
    // Only a size hint: a failed reservation just means the Vec grows.
    let _ = pcm.try_reserve_exact(reserve);
    let mut buf = vec![0u8; 64 * 1024];
    // Bytes of a sample split across two reads, kept at the buffer's front.
    let mut carry = 0;
    loop {
        let n = match r.read(&mut buf[carry..]) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        let filled = carry + n;
        let whole = filled - filled % 4;
        pcm.extend(
            buf[..whole]
                .chunks_exact(4)
                .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])),
        );
        buf.copy_within(whole..filled, 0);
        carry = filled - whole;
    }
    Ok(pcm)
}

/// Cheap voice-activity proxy: is there enough energy to be worth running
/// speech recognition? Filters out silent tracks so whisper never sees them
/// (it hallucinates text on silence).
pub fn has_audible_content(pcm: &[f32]) -> bool {
    if pcm.len() < 16_000 {
        return false; // under a second of audio
    }
    let rms = (pcm.iter().map(|s| s * s).sum::<f32>() / pcm.len() as f32).sqrt();
    rms > 0.01
}

/// Scene-change threshold for ffmpeg's `scene` score. 0.3 catches soft cuts
/// (matches PySceneDetect's default sensitivity); hard cuts score far above.
const SCENE_THRESHOLD: f64 = 0.3;

/// Whether scene detection can decode on an NVIDIA GPU: this ffmpeg has
/// `scale_cuda` (a CUDA build) and a CUDA device actually opens, tried once
/// on a tiny synthetic frame (milliseconds; fails fast without a GPU).
fn gpu_decode() -> bool {
    static GPU: OnceLock<bool> = OnceLock::new();
    *GPU.get_or_init(|| {
        has_filter("scale_cuda")
            && ffmpeg().is_some_and(|ffmpeg| {
                subprocess::run(
                    Command::new(ffmpeg)
                        .args(["-v", "error", "-init_hw_device", "cuda=gpu"])
                        .args(["-filter_hw_device", "gpu", "-f", "lavfi"])
                        .args(["-i", "nullsrc=s=256x144", "-frames:v", "1"])
                        .args(["-vf", "hwupload,scale_cuda=w=128:h=-2", "-f", "null", "-"]),
                    ffmpeg,
                    VERSION_DEADLINE,
                )
                .is_ok()
            })
    })
}

/// Detect scene-change timestamps with ffmpeg's scene filter.
///
/// This is a full decode of the video — the one expensive pass, on the GPU
/// when one is usable — so callers persist the result (`video_scenes`) and
/// every later consumer reads it back. A single-shot video returns an empty
/// Vec, which is a real answer, not a failure. `Ok(None)` when ffmpeg is
/// missing.
///
/// On the GPU a 4K60 iPhone clip took 17s and 2.5 CPU-seconds instead of
/// 68s and 900. A file NVDEC cannot take (ProRes, 4:4:4 H.264, frames under
/// its minimum size) fails at filter setup in milliseconds and falls back to
/// the CPU for that file only. A GPU run past its deadline stops GPU tries
/// for the process, since a hung driver would make every later video wait
/// out its deadline too; that file reports the timeout.
pub fn detect_scenes(path: &Path) -> Result<Option<Vec<f64>>> {
    static GPU_HUNG: AtomicBool = AtomicBool::new(false);
    if ffmpeg().is_none() {
        return Ok(None);
    }
    let deadline = SCENES.deadline(deadline_duration(probe(path))?);
    if gpu_decode() && !GPU_HUNG.load(Ordering::Relaxed) {
        match scene_cuts(path, deadline, true) {
            Ok(scenes) => return Ok(Some(scenes)),
            Err(e @ Error::SubprocessTimeout { .. }) => {
                GPU_HUNG.store(true, Ordering::Relaxed);
                return Err(e);
            }
            Err(e) => tracing::info!(
                path = %path.display(),
                "GPU can't decode this video, detecting scenes on the CPU: {e}"
            ),
        }
    }
    scene_cuts(path, deadline, false).map(Some)
}

/// One scene-detection run of `path`, on the GPU or not. The GPU run decodes
/// on NVDEC and shrinks each frame to 480px wide before it comes back; on
/// real media its cut list matched the full-size CPU one (40 clips
/// identical; on 8 multi-shot reels it missed one cut in 4, each a frame or
/// two from a neighbour but one, which moved a shot's sample by 0.2s).
fn scene_cuts(path: &Path, deadline: Duration, gpu: bool) -> Result<Vec<f64>> {
    let ffmpeg = ffmpeg().expect("callers checked for ffmpeg");
    let select = format!("select='gt(scene,{SCENE_THRESHOLD})',showinfo");
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-hide_banner", "-v", "info"]);
    let vf = if gpu {
        cmd.args(["-hwaccel", "cuda", "-hwaccel_output_format", "cuda"]);
        format!("scale_cuda=w=480:h=-2:format=nv12,hwdownload,format=nv12,{select}")
    } else {
        select
    };
    let out = subprocess::run(
        cmd.arg("-i")
            .arg(path)
            .args(["-vf", &vf, "-f", "null", "-"]),
        path,
        deadline,
    )?;
    // The result is stored for good, so a log the runner had to cut must
    // fail rather than save a partial cut list.
    if out.stderr_truncated {
        return Err(Error::Io {
            path: path.to_path_buf(),
            source: io::Error::other(format!(
                "ffmpeg's scene log outgrew {} MiB, so its cut list would be incomplete",
                subprocess::STDERR_CAP_BYTES >> 20
            )),
        });
    }
    // showinfo logs one line per selected frame; pts_time is the timestamp.
    // The runner only returns once stderr reached EOF, so this is complete.
    let stderr = String::from_utf8_lossy(&out.stderr);
    let mut scenes: Vec<f64> = stderr
        .lines()
        .filter_map(|line| {
            let idx = line.find("pts_time:")?;
            line[idx + "pts_time:".len()..]
                .split_whitespace()
                .next()?
                .parse()
                .ok()
        })
        .collect();
    scenes.sort_by(f64::total_cmp);
    scenes.dedup();
    Ok(scenes)
}

/// The shots scene boundaries split `[0, d)` into: `[0, s1), [s1, s2), …,
/// [sn, d)`. Degenerate slivers under half a second are noise from rapid cuts
/// and are dropped.
fn shots(d: f64, scenes: &[f64]) -> Vec<(f64, f64)> {
    let mut bounds = Vec::with_capacity(scenes.len() + 2);
    bounds.push(0.0);
    bounds.extend(scenes.iter().copied().filter(|s| *s > 0.0 && *s < d));
    bounds.push(d);
    bounds
        .windows(2)
        .map(|w| (w[0], w[1]))
        .filter(|(a, b)| b - a >= 0.5)
        .collect()
}

/// The faces pass's sample timestamps: one sample per scene, capped and
/// duration-scaled (goals-v0.5.md #3).
///
/// Scene boundaries split `[0, duration)` into shots; each shot contributes
/// its midpoint. When there are more shots than the cap allows, the longest
/// shots win (length is the cheap proxy for "this is where the content is").
/// With no detected scenes — single-shot video, or detection unavailable —
/// falls back to the faces pass's even sampler (at most 5 frames).
pub fn face_sample_timestamps(duration_secs: Option<f64>, scenes: &[f64]) -> Vec<f64> {
    let Some(d) = duration_secs.filter(|d| *d > 0.0) else {
        return face_even_timestamps(duration_secs);
    };
    if scenes.is_empty() {
        return face_even_timestamps(duration_secs);
    }

    let mut shots = shots(d, scenes);
    if shots.is_empty() {
        return face_even_timestamps(duration_secs);
    }

    // Cap scales with duration: a 10s clip keeps ~5, a long video up to 24.
    let cap = ((d / 5.0).round() as usize).clamp(5, 24);
    if shots.len() > cap {
        shots.sort_by(|a, b| (b.1 - b.0).total_cmp(&(a.1 - a.0)));
        shots.truncate(cap);
    }

    let mut ts: Vec<f64> = shots.iter().map(|(a, b)| (a + b) / 2.0).collect();
    ts.sort_by(f64::total_cmp);
    ts
}

/// The timestamp the single representative thumbnail frame is taken at:
/// 10% in, but at least half a second (skipping fade-from-black openings),
/// and never past the end.
pub fn thumbnail_ts(duration_secs: Option<f64>) -> f64 {
    match duration_secs {
        Some(d) if d > 0.0 => (d * 0.1).max(0.5).min(d * 0.9),
        _ => 0.0,
    }
}

/// The faces pass's sample points for a single-shot video: evenly spaced
/// across the middle 80%, one per ~2s, at most 5 (ADR-0011); a zero/unknown
/// duration falls back to a single t=0 frame.
fn face_even_timestamps(duration_secs: Option<f64>) -> Vec<f64> {
    let Some(d) = duration_secs.filter(|d| *d > 0.0) else {
        return vec![0.0];
    };
    even_spread(d, face_even_count(d))
}

fn face_even_count(d: f64) -> usize {
    ((d / 2.0).round() as usize).clamp(1, 5)
}

/// `count` points evenly spaced from 10% to 90% of `d` (the margins skip
/// fade-ins and fade-outs); a single point sits at the middle.
pub(crate) fn even_spread(d: f64, count: usize) -> Vec<f64> {
    if count == 1 {
        return vec![d * 0.5];
    }
    (0..count)
        .map(|i| d * (0.1 + 0.8 * i as f64 / (count - 1) as f64))
        .collect()
}

/// Seconds between the embed pass's samples.
const EMBED_SPACING_SECS: f64 = 3.0;
/// The most frames the embed pass samples from one video.
const EMBED_MAX_FRAMES: usize = 60;

/// The fewest frames the embed pass gives a single-shot video of `d`
/// seconds: the first sampler's count (one per ~2 s, at most 5), so no short
/// clip lost samples when density rose. Part of `FRAME_SAMPLING` 2, and
/// separate from the faces pass's count so a faces change leaves it alone.
fn embed_single_shot_floor(d: f64) -> usize {
    ((d / 2.0).round() as usize).clamp(1, 5)
}

/// The embed pass's sample timestamps (ADR-0011): about one frame every
/// [`EMBED_SPACING_SECS`], at most [`EMBED_MAX_FRAMES`], so search can find a
/// moment inside a long single-shot clip.
///
/// A single-shot video (at most one shot of at least half a second, whatever
/// cuts were detected around it) is sampled evenly between 10% and 90% of
/// its duration, never fewer frames than the first sampler took
/// ([`embed_single_shot_floor`]). With scenes, each shot wants one sample per
/// [`EMBED_SPACING_SECS`] (at least one) placed at the centres of equal bins,
/// so every sample stays half a bin away from a cut. When the wants exceed
/// the cap, every shot keeps one and the rest go to the shot with the longest
/// stretch per sample, so a longer shot never gets fewer samples than a
/// shorter one; with more shots than the cap, the longest shots win one
/// each. A rapid-cut montage therefore samples once per shot, up to the cap.
///
/// Any change to the output must bump `eidetic_db::FRAME_SAMPLING`, which is
/// how already-embedded videos are known to need re-sampling.
pub fn embed_sample_timestamps(duration_secs: Option<f64>, scenes: &[f64]) -> Vec<f64> {
    let Some(d) = duration_secs.filter(|d| *d > 0.0) else {
        return vec![0.0];
    };
    let mut shots = shots(d, scenes);
    if shots.len() <= 1 {
        let dense = (0.8 * d / EMBED_SPACING_SECS).round() as usize + 1;
        return even_spread(
            d,
            embed_single_shot_floor(d).max(dense).min(EMBED_MAX_FRAMES),
        );
    }

    if shots.len() > EMBED_MAX_FRAMES {
        shots.sort_by(|a, b| (b.1 - b.0).total_cmp(&(a.1 - a.0)));
        shots.truncate(EMBED_MAX_FRAMES);
    }
    let len = |(a, b): (f64, f64)| b - a;
    let wants: Vec<usize> = shots
        .iter()
        .map(|s| ((len(*s) / EMBED_SPACING_SECS).round() as usize).max(1))
        .collect();
    let mut counts = vec![1usize; shots.len()];
    for _ in shots.len()..EMBED_MAX_FRAMES {
        // The shot whose samples are furthest apart, among those still short
        // of their want; ties go to the earlier shot.
        let next =
            (0..shots.len())
                .filter(|&i| counts[i] < wants[i])
                .fold(None::<usize>, |best, i| match best {
                    Some(b)
                        if len(shots[b]) / counts[b] as f64 >= len(shots[i]) / counts[i] as f64 =>
                    {
                        Some(b)
                    }
                    _ => Some(i),
                });
        let Some(i) = next else { break };
        counts[i] += 1;
    }

    let mut ts: Vec<f64> = shots
        .iter()
        .zip(&counts)
        .flat_map(|(&(a, b), &n)| (0..n).map(move |k| a + (k as f64 + 0.5) * (b - a) / n as f64))
        .collect();
    ts.sort_by(f64::total_cmp);
    ts
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE_DEADLINE: Duration = Duration::from_secs(60);

    /// Yields its bytes a few at a time, so samples straddle reads.
    struct Trickle(Vec<u8>, usize);

    impl Read for Trickle {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = buf.len().min(3).min(self.0.len() - self.1);
            buf[..n].copy_from_slice(&self.0[self.1..self.1 + n]);
            self.1 += n;
            Ok(n)
        }
    }

    #[test]
    fn read_f32le_reassembles_samples_split_across_reads() {
        let samples = [0.5f32, -1.25, 3.0, f32::MIN_POSITIVE, 7.75];
        let mut bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        bytes.push(0xAB); // a trailing partial sample is dropped
        let pcm = read_f32le(Trickle(bytes, 0), 2).unwrap();
        assert_eq!(pcm, samples);
    }

    /// Audio extraction keeps "no audio stream" (empty) apart from "decode
    /// failed" (error), and decodes a real track. Skips without ffmpeg.
    #[test]
    fn audio_extraction_separates_silence_from_failure() {
        let (Some(_), Some(ffmpeg_bin)) = (ffprobe(), ffmpeg()) else {
            eprintln!("skipping: ffmpeg/ffprobe not installed");
            return;
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let synth = |name: &str, source: &str| {
            let path = dir.path().join(name);
            subprocess::run(
                Command::new(ffmpeg_bin)
                    .args(["-v", "error", "-f", "lavfi", "-i", source])
                    .arg(&path),
                &path,
                FIXTURE_DEADLINE,
            )
            .expect("ffmpeg synthesises the fixture");
            path
        };

        let silent = synth("silent.mp4", "testsrc=duration=1:size=64x48:rate=10");
        let pcm = extract_audio_pcm(&silent).unwrap().expect("ffmpeg present");
        assert!(pcm.is_empty(), "no audio stream decodes to nothing");

        let sine = synth("sine.wav", "sine=frequency=440:duration=1");
        let (has_audio, duration) = probe_audio(&sine).unwrap().expect("ffprobe present");
        assert!(has_audio);
        let d = duration.expect("ffprobe reports the duration");
        assert!((d - 1.0).abs() < 0.05, "duration ~1s, got {d}");
        let pcm = extract_audio_pcm(&sine).unwrap().expect("ffmpeg present");
        assert!(pcm.len().abs_diff(16_000) < 200, "{} samples", pcm.len());
        assert!(has_audible_content(&pcm));

        let bad = dir.path().join("bad.mp4");
        std::fs::write(&bad, b"not a video").unwrap();
        assert!(extract_audio_pcm(&bad).is_err(), "corrupt is not silent");

        // An audio stream ffprobe can see but no decoder exists for: the
        // failure comes from the decode itself, not from the probe.
        let undecodable = dir.path().join("undecodable.wav");
        std::fs::write(&undecodable, wav_with_format_tag(0xBEEF)).unwrap();
        let (has_audio, _) = probe_audio(&undecodable)
            .expect("ffprobe reads the WAV header")
            .expect("ffprobe present");
        assert!(has_audio, "the header declares an audio stream");
        let err = extract_audio_pcm(&undecodable).unwrap_err();
        assert!(
            matches!(&err, Error::SubprocessFailed { program, .. } if program == "ffmpeg"),
            "{err}"
        );
    }

    /// A mono 16 kHz WAV whose `fmt ` chunk names codec `tag`, with a
    /// little sample data.
    fn wav_with_format_tag(tag: u16) -> Vec<u8> {
        let data = [0u8; 3200];
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&tag.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // channels
        wav.extend_from_slice(&16_000u32.to_le_bytes()); // sample rate
        wav.extend_from_slice(&32_000u32.to_le_bytes()); // byte rate
        wav.extend_from_slice(&2u16.to_le_bytes()); // block align
        wav.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(data.len() as u32).to_le_bytes());
        wav.extend_from_slice(&data);
        wav
    }

    #[test]
    fn only_a_timed_out_probe_stops_a_full_decode() {
        let path = PathBuf::from("/media/clip.mp4");
        let timeout = Error::SubprocessTimeout {
            program: "ffprobe".into(),
            subject: path.clone(),
            elapsed: PROBE_DEADLINE,
            deadline: PROBE_DEADLINE,
            stderr_tail: String::new(),
        };
        assert!(matches!(
            deadline_duration(Err(timeout)),
            Err(Error::SubprocessTimeout { .. })
        ));

        let unreadable = Error::VideoProbe {
            path,
            detail: "unparseable ffprobe JSON".into(),
        };
        assert_eq!(deadline_duration(Err(unreadable)).unwrap(), None);
        assert_eq!(deadline_duration(Ok(None)).unwrap(), None);
        let probed = VideoProbe {
            duration_secs: Some(12.5),
            ..VideoProbe::default()
        };
        assert_eq!(deadline_duration(Ok(Some(probed))).unwrap(), Some(12.5));
    }

    /// Scene detection finds a hard cut and nothing in a single shot. Its
    /// result is stored for good, so a lost or cut scene log would silently
    /// degrade every video. Skips without ffmpeg.
    #[test]
    fn detect_scenes_finds_a_hard_cut_and_nothing_in_one_shot() {
        let Some(ffmpeg_bin) = ffmpeg() else {
            eprintln!("skipping: ffmpeg not installed");
            return;
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let synth = |name: &str, source: &str| {
            let path = dir.path().join(name);
            subprocess::run(
                Command::new(ffmpeg_bin)
                    .args(["-v", "error", "-f", "lavfi", "-i", source])
                    .args(["-pix_fmt", "yuv420p"])
                    .arg(&path),
                &path,
                FIXTURE_DEADLINE,
            )
            .expect("ffmpeg synthesises the fixture");
            path
        };

        // 256x144: NVDEC refuses frames under its minimum size (64px high
        // for H.264), which would test only the CPU fallback.
        let cut = synth(
            "cut.mp4",
            "color=c=black:s=256x144:d=1:r=10[a];\
             color=c=white:s=256x144:d=1:r=10[b];\
             [a][b]concat=n=2:v=1:a=0",
        );
        let scenes = detect_scenes(&cut).unwrap().expect("ffmpeg present");
        assert_eq!(scenes.len(), 1, "{scenes:?}");
        assert!((scenes[0] - 1.0).abs() < 0.15, "cut at ~1s: {scenes:?}");

        let still = synth("still.mp4", "color=c=gray:s=256x144:d=2:r=10");
        let scenes = detect_scenes(&still).unwrap().expect("ffmpeg present");
        assert!(scenes.is_empty(), "{scenes:?}");

        // Each path on its own: where a GPU is usable its run must succeed
        // and agree with the CPU's, not just fall back to it.
        let deadline = Duration::from_secs(60);
        let cpu = scene_cuts(&cut, deadline, false).unwrap();
        assert_eq!(cpu, scenes_of(&cut), "detect_scenes returned the CPU cuts");
        if gpu_decode() {
            assert_eq!(scene_cuts(&cut, deadline, true).unwrap(), cpu);
            assert!(scene_cuts(&still, deadline, true).unwrap().is_empty());
        } else {
            eprintln!("no usable GPU: only the CPU path was tested");
        }
    }

    fn scenes_of(path: &Path) -> Vec<f64> {
        detect_scenes(path).unwrap().expect("ffmpeg present")
    }

    #[test]
    fn iso6709_parses_iphone_location_tag() {
        assert_eq!(
            parse_iso6709("+28.6139+077.2090+216.000/"),
            Some((28.6139, 77.2090))
        );
        assert_eq!(
            parse_iso6709("-33.8688+151.2093/"),
            Some((-33.8688, 151.2093))
        );
        assert_eq!(
            parse_iso6709("+28.6139-077.2090/"),
            Some((28.6139, -77.2090))
        );
    }

    #[test]
    fn iso6709_rejects_garbage() {
        assert_eq!(parse_iso6709(""), None);
        assert_eq!(parse_iso6709("28.6"), None);
        assert_eq!(
            parse_iso6709("+99.0+200.0/"),
            None,
            "out-of-range coordinates"
        );
    }

    #[test]
    fn probe_parse_reads_the_video_stream_not_the_audio() {
        let json: serde_json::Value = serde_json::json!({
            "streams": [
                {"codec_type": "audio", "codec_name": "aac"},
                {"codec_type": "video", "codec_name": "h264", "width": 1920, "height": 1080}
            ],
            "format": {"duration": "12.500000", "tags": {"creation_time": "2026-01-02T03:04:05.000000Z"}}
        });
        let p = parse_probe(&json);
        assert_eq!(p.video_codec.as_deref(), Some("h264"));
        assert_eq!((p.width, p.height), (Some(1920), Some(1080)));
        assert_eq!(p.duration_secs, Some(12.5));
        assert_eq!(
            p.date_taken.unwrap().to_rfc3339(),
            "2026-01-02T03:04:05+00:00"
        );
    }

    #[test]
    fn probe_parse_swaps_dimensions_for_rotated_video() {
        let json: serde_json::Value = serde_json::json!({
            "streams": [{
                "codec_type": "video", "codec_name": "hevc",
                "width": 1920, "height": 1080,
                "side_data_list": [{"side_data_type": "Display Matrix", "rotation": -90}]
            }],
            "format": {"duration": "3.0"}
        });
        let p = parse_probe(&json);
        assert_eq!(
            (p.width, p.height),
            (Some(1080), Some(1920)),
            "portrait after rotation"
        );
        assert_eq!(
            p.rotation_cw,
            Some(90),
            "-90 counter-clockwise = 90 clockwise"
        );
    }

    #[test]
    fn probe_parse_handles_audio_only_container() {
        let json: serde_json::Value = serde_json::json!({
            "streams": [{"codec_type": "audio", "codec_name": "aac"}],
            "format": {"duration": "3.0"}
        });
        let p = parse_probe(&json);
        assert_eq!(p.video_codec, None);
        assert_eq!((p.width, p.height), (None, None));
        assert_eq!(p.duration_secs, Some(3.0));
    }

    fn probe_with_tags(tags: serde_json::Value) -> VideoProbe {
        parse_probe(&serde_json::json!({"streams": [], "format": {"tags": tags}}))
    }

    #[test]
    fn probe_parse_reads_an_iphone_make_and_model() {
        let p = probe_with_tags(serde_json::json!({
            "major_brand": "qt  ",
            "com.apple.quicktime.make": "Apple",
            "com.apple.quicktime.model": "iPhone 15 Pro",
            "com.apple.quicktime.software": "17.4.1",
            "make": "ignored: the QuickTime key comes first",
        }));
        assert_eq!(p.camera_make.as_deref(), Some("Apple"));
        assert_eq!(p.camera_model.as_deref(), Some("iPhone 15 Pro"));
        let tags = p.tags.expect("tags kept");
        assert_eq!(tags["com.apple.quicktime.software"], "17.4.1");
        assert_eq!(tags["major_brand"], "qt  ", "values are kept untrimmed");
    }

    #[test]
    fn probe_parse_reads_android_keys() {
        let p = probe_with_tags(serde_json::json!({
            "com.android.version": "14",
            "com.android.manufacturer": "Google",
            "com.android.model": "Pixel 8",
        }));
        assert_eq!(p.camera_make.as_deref(), Some("Google"));
        assert_eq!(p.camera_model.as_deref(), Some("Pixel 8"));
    }

    #[test]
    fn probe_parse_reads_the_mov_user_data_atoms_and_skips_blanks() {
        // A camera's ©mak/©mod as ffmpeg names them; a blank Apple key does
        // not hide them.
        let p = probe_with_tags(serde_json::json!({
            "com.apple.quicktime.make": "  ",
            "make": " Canon ",
            "model": "Canon EOS R6",
            "encoder": "Lavf61.7.100",
        }));
        assert_eq!(p.camera_make.as_deref(), Some("Canon"));
        assert_eq!(p.camera_model.as_deref(), Some("Canon EOS R6"));
    }

    #[test]
    fn probe_parse_without_tags_keeps_nothing() {
        let p = parse_probe(&serde_json::json!({"streams": [], "format": {}}));
        assert_eq!((p.camera_make, p.camera_model, p.tags), (None, None, None));
        let empty = probe_with_tags(serde_json::json!({}));
        assert_eq!(empty.tags, None, "an empty tag object is no tags");
        let numeric = probe_with_tags(serde_json::json!({"track": 3}));
        assert_eq!(
            numeric.tags.unwrap()["track"],
            "3",
            "every value is stored as a string"
        );
    }

    #[test]
    fn parse_has_audio_separates_silence_from_a_real_track() {
        // `-select_streams a` returns only audio streams, so an empty array
        // is the genuine no-audio case — the only one allowed to be stored
        // as a completed zero-segment transcript.
        let none: serde_json::Value = serde_json::json!({ "streams": [] });
        assert!(!parse_has_audio(&none), "no audio stream");

        let some: serde_json::Value = serde_json::json!({
            "streams": [{"codec_type": "audio"}]
        });
        assert!(parse_has_audio(&some), "one audio stream");
    }

    #[test]
    fn thumbnail_ts_skips_the_opening_but_stays_in_bounds() {
        assert_eq!(thumbnail_ts(Some(100.0)), 10.0);
        assert_eq!(
            thumbnail_ts(Some(1.0)),
            0.5,
            "0.5s floor still inside a 1s clip"
        );
        assert_eq!(thumbnail_ts(Some(10.0)), 1.0);
        assert_eq!(thumbnail_ts(None), 0.0);
    }

    #[test]
    fn face_even_timestamps_scale_with_duration_and_cap_at_five() {
        assert_eq!(face_even_timestamps(Some(1.0)), vec![0.5]);
        assert_eq!(face_even_timestamps(Some(4.0)).len(), 2);
        assert_eq!(face_even_timestamps(Some(60.0)).len(), 5);
        let ts = face_even_timestamps(Some(10.0));
        assert_eq!(ts.len(), 5);
        assert!(
            (ts[0] - 1.0).abs() < 1e-9 && (ts[4] - 9.0).abs() < 1e-9,
            "middle 80%: {ts:?}"
        );
        assert_eq!(face_even_timestamps(None), vec![0.0]);
    }

    #[test]
    fn probe_parse_flags_pq_and_hlg_as_hdr() {
        let with = |transfer: &str| {
            parse_probe(&serde_json::json!({
                "streams": [{"codec_type": "video", "color_transfer": transfer}],
                "format": {}
            }))
            .hdr
        };
        assert!(with("arib-std-b67"), "HLG, every recent iPhone");
        assert!(with("smpte2084"), "PQ, HDR10");
        assert!(!with("bt709"));
        assert!(!parse_probe(&serde_json::json!({"streams": [], "format": {}})).hdr);
    }

    /// Frames for thumbnails, embeddings and faces come out of an HLG clip
    /// tone-mapped: a green that reads (44, 147, 75) as SDR is about
    /// (0, 149, 58) once mapped from BT.2020. That holds for a clip that tags
    /// only its transfer too, which made zscale fail outright before the
    /// chain declared BT.2020. Skips without ffmpeg/zscale.
    #[test]
    fn extract_frame_tone_maps_hdr() {
        let (Some(_), Some(ffmpeg_bin)) = (ffprobe(), ffmpeg()) else {
            eprintln!("skipping: ffmpeg/ffprobe not installed");
            return;
        };
        let dir = tempfile::tempdir().expect("tempdir");
        for (name, tags) in [
            (
                "tagged",
                "color_trc=arib-std-b67:color_primaries=bt2020:colorspace=bt2020nc",
            ),
            ("transfer only", "color_trc=arib-std-b67"),
        ] {
            let clip = dir.path().join(format!("{}.mp4", name.replace(' ', "_")));
            subprocess::run(
                Command::new(ffmpeg_bin)
                    .args(["-v", "error", "-f", "lavfi"])
                    .args(["-i", "color=c=0x30A050:s=64x48:r=10:d=1"])
                    .args(["-vf", &format!("setparams={tags}")])
                    .args(["-pix_fmt", "yuv420p10le"])
                    .arg(&clip),
                &clip,
                FIXTURE_DEADLINE,
            )
            .expect("ffmpeg synthesises the clip");
            let p = probe(&clip).expect("probe").expect("ffprobe present");
            assert!(p.hdr, "{name}");
            if hdr_to_sdr(&p).is_none() {
                eprintln!("skipping: ffmpeg has no zscale");
                return;
            }
            let frame = extract_frame(&clip, 0.5, hdr_to_sdr(&p))
                .unwrap_or_else(|e| panic!("{name}: {e}"))
                .expect("ffmpeg present")
                .to_rgb8();
            let [r, g, _] = frame.get_pixel(32, 24).0;
            assert!(r < 25 && g > 110, "{name}: not tone-mapped: r={r} g={g}");
        }
    }

    /// Real-ffmpeg round trip on a synthesised clip. Skips (with a note)
    /// where ffmpeg isn't installed; CI installs it so the skip never hides
    /// a regression there.
    #[test]
    fn probe_and_extract_roundtrip_on_a_generated_clip() {
        let (Some(_), Some(ffmpeg_bin)) = (ffprobe(), ffmpeg()) else {
            eprintln!("skipping: ffmpeg/ffprobe not installed");
            return;
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let clip = dir.path().join("test.mp4");
        subprocess::run(
            Command::new(ffmpeg_bin)
                .args([
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc=duration=2:size=64x48:rate=10",
                ])
                .args(["-pix_fmt", "yuv420p"])
                .arg(&clip),
            &clip,
            FIXTURE_DEADLINE,
        )
        .expect("ffmpeg synthesises the clip");

        let p = probe(&clip).expect("probe").expect("ffprobe present");
        assert_eq!(p.video_codec.as_deref(), Some("h264"));
        assert_eq!((p.width, p.height), (Some(64), Some(48)));
        let d = p.duration_secs.expect("duration");
        assert!((d - 2.0).abs() < 0.2, "duration ~2s, got {d}");

        let frame = extract_frame(&clip, 1.0, None)
            .expect("extract")
            .expect("ffmpeg present");
        assert_eq!((frame.width(), frame.height()), (64, 48));

        // A corrupt file must error, not panic or hang.
        let bad = dir.path().join("bad.mp4");
        std::fs::write(&bad, b"not a video").unwrap();
        assert!(probe(&bad).is_err());
        assert!(extract_frame(&bad, 0.0, None).is_err());
    }

    #[test]
    fn audible_content_gate() {
        assert!(!has_audible_content(&[]), "empty");
        assert!(!has_audible_content(&vec![0.0f32; 32_000]), "silence");
        assert!(!has_audible_content(&vec![0.5f32; 8_000]), "under a second");
        let loudish: Vec<f32> = (0..32_000).map(|i| (i as f32 * 0.1).sin() * 0.3).collect();
        assert!(has_audible_content(&loudish));
    }

    #[test]
    fn face_sampling_takes_shot_midpoints() {
        // 10s video, cuts at 4 and 7: shots [0,4) [4,7) [7,10) -> midpoints.
        let ts = face_sample_timestamps(Some(10.0), &[4.0, 7.0]);
        assert_eq!(ts, vec![2.0, 5.5, 8.5]);
    }

    #[test]
    fn face_sampling_falls_back_without_scenes() {
        assert_eq!(
            face_sample_timestamps(Some(10.0), &[]),
            face_even_timestamps(Some(10.0)),
            "single-shot video uses the even sampler"
        );
        assert_eq!(face_sample_timestamps(None, &[1.0]), vec![0.0]);
    }

    #[test]
    fn face_sampling_caps_by_longest_shots() {
        // 20 rapid cuts every 0.6s in a 12s video -> cap is max(5, 12/5)=5;
        // survivors are shots, all >= 0.5s, count capped.
        let scenes: Vec<f64> = (1..20).map(|i| i as f64 * 0.6).collect();
        let ts = face_sample_timestamps(Some(12.0), &scenes);
        assert!(ts.len() <= 5, "capped: {ts:?}");
        assert!(ts.windows(2).all(|w| w[0] < w[1]), "sorted: {ts:?}");
    }

    #[test]
    fn face_sampling_drops_sub_half_second_slivers() {
        // Cut at 0.2s: the [0, 0.2) sliver is noise; the rest samples fine.
        let ts = face_sample_timestamps(Some(10.0), &[0.2]);
        assert_eq!(ts, vec![5.1], "midpoint of [0.2, 10)");
    }

    fn assert_close(got: &[f64], want: &[f64]) {
        assert_eq!(got.len(), want.len(), "{got:?} vs {want:?}");
        for (g, w) in got.iter().zip(want) {
            assert!((g - w).abs() < 1e-9, "{got:?} vs {want:?}");
        }
    }

    /// The faces pass keeps its sparse sampling: at most 5 frames for a
    /// single-shot video, however long.
    #[test]
    fn face_sampling_stays_sparse_on_long_single_shots() {
        assert_close(
            &face_sample_timestamps(Some(240.0), &[]),
            &[24.0, 72.0, 120.0, 168.0, 216.0],
        );
        assert_close(
            &face_sample_timestamps(Some(30.0), &[]),
            &[3.0, 9.0, 15.0, 21.0, 27.0],
        );
    }

    /// The samples each shot `[a, b)` holds.
    fn per_shot(ts: &[f64], shots: &[(f64, f64)]) -> Vec<usize> {
        shots
            .iter()
            .map(|&(a, b)| ts.iter().filter(|t| **t >= a && **t < b).count())
            .collect()
    }

    /// Shot bounds from cut points, as `shots` builds them (no slivers in
    /// these fixtures).
    fn shot_bounds(d: f64, cuts: &[f64]) -> Vec<(f64, f64)> {
        let mut b = vec![0.0];
        b.extend_from_slice(cuts);
        b.push(d);
        b.windows(2).map(|w| (w[0], w[1])).collect()
    }

    #[test]
    fn embed_sampling_spaces_a_long_single_shot_about_three_seconds_apart() {
        let ts = embed_sample_timestamps(Some(240.0), &[]);
        assert!(ts.len() <= 60 && ts.len() >= 50, "{} samples", ts.len());
        assert!(
            ts[0] >= 24.0 - 1e-9 && ts[ts.len() - 1] <= 216.0 + 1e-9,
            "margins: {ts:?}"
        );
        for w in ts.windows(2) {
            let gap = w[1] - w[0];
            assert!((gap - 3.0).abs() <= 0.5, "gap {gap} in {ts:?}");
        }
        // Ten minutes still stops at the cap.
        assert_eq!(embed_sample_timestamps(Some(600.0), &[]).len(), 60);
    }

    #[test]
    fn embed_sampling_keeps_short_clips_at_least_as_dense_as_before() {
        assert_close(&embed_sample_timestamps(Some(4.0), &[]), &[0.4, 3.6]);
        let n = embed_sample_timestamps(Some(30.0), &[]).len();
        assert!((9..=10).contains(&n), "30s clip: {n} samples");
        for d in [0.5, 1.0, 2.0, 3.0, 4.0, 7.0, 10.0, 12.0, 20.0, 60.0] {
            assert!(
                embed_sample_timestamps(Some(d), &[]).len()
                    >= face_sample_timestamps(Some(d), &[]).len(),
                "{d}s"
            );
        }
        assert_eq!(embed_sample_timestamps(None, &[1.0]), vec![0.0]);
        assert_eq!(embed_sample_timestamps(Some(0.0), &[]), vec![0.0]);
    }

    #[test]
    fn embed_sampling_gives_every_real_shot_a_sample() {
        let cuts = [1.0, 1.6, 10.0, 25.0];
        let ts = embed_sample_timestamps(Some(30.0), &cuts);
        let counts = per_shot(&ts, &shot_bounds(30.0, &cuts));
        assert!(counts.iter().all(|n| *n >= 1), "{counts:?} from {ts:?}");
        // [1.6, 10) wants 3 and [10, 25) wants 5: denser than one per shot.
        assert_eq!(counts, vec![1, 1, 3, 5, 2], "{ts:?}");
    }

    /// A cut that leaves one real shot (a sliver under half a second beside
    /// it, or a cut outside the clip) samples like a single shot, keeping the
    /// 10%/90% margins that skip fades.
    #[test]
    fn embed_sampling_treats_one_surviving_shot_as_a_single_shot() {
        let single = embed_sample_timestamps(Some(240.0), &[]);
        for cuts in [&[0.2][..], &[239.8], &[0.0, 240.0, 300.0]] {
            assert_close(&embed_sample_timestamps(Some(240.0), cuts), &single);
        }
        assert_close(
            &embed_sample_timestamps(Some(10.0), &[0.2]),
            &embed_sample_timestamps(Some(10.0), &[]),
        );
    }

    #[test]
    fn embed_sampling_keeps_the_sixty_longest_of_many_shots() {
        // 100 shots of distinct lengths, longest not grouped together.
        let lens: Vec<f64> = (0..100)
            .map(|i| 0.6 + ((i * 37) % 100) as f64 * 0.01)
            .collect();
        let mut cuts = Vec::new();
        let mut t = 0.0;
        for l in &lens[..99] {
            t += l;
            cuts.push(t);
        }
        let d = t + lens[99];
        let ts = embed_sample_timestamps(Some(d), &cuts);
        assert_eq!(ts.len(), 60);
        let counts = per_shot(&ts, &shot_bounds(d, &cuts));
        let mut by_len: Vec<usize> = (0..100).collect();
        by_len.sort_by(|a, b| lens[*b].total_cmp(&lens[*a]));
        for (rank, i) in by_len.iter().enumerate() {
            let want = usize::from(rank < 60);
            assert_eq!(counts[*i], want, "shot {i} (rank {rank})");
        }
    }

    #[test]
    fn embed_sampling_shares_the_cap_by_shot_length() {
        let cuts = [
            5.0, 20.0, 60.0, 70.0, 150.0, 300.0, 310.0, 400.0, 450.0, 590.0,
        ];
        let shots = shot_bounds(600.0, &cuts);
        let ts = embed_sample_timestamps(Some(600.0), &cuts);
        assert_eq!(ts.len(), 60, "the cap binds: {ts:?}");
        // Lengths 5, 15, 40, 10, 80, 150, 10, 90, 50, 140, 10 want 200 in
        // all. Each keeps one and the 49 spare go by length per sample, so
        // the counts follow the lengths rather than piling onto one shot.
        assert_eq!(
            per_shot(&ts, &shots),
            vec![1, 2, 4, 1, 8, 14, 1, 9, 5, 14, 1],
            "{ts:?}"
        );
        assert!(ts.windows(2).all(|w| w[0] < w[1]), "sorted: {ts:?}");
    }

    /// Pins the embed sampler's output. Changing it means already-embedded
    /// videos were sampled differently: bump `eidetic_db::FRAME_SAMPLING`
    /// with the change so `eidetic embed` re-samples them.
    #[test]
    fn embed_sampler_is_frame_sampling_v2() {
        let bump = "the embed sampler changed: bump eidetic_db::FRAME_SAMPLING \
                    and update these pins";
        assert_eq!(eidetic_db::FRAME_SAMPLING, 2, "{bump}");
        let want_30: Vec<f64> = (1..=9).map(|k| 3.0 * k as f64).collect();
        let pins: [(f64, &[f64], &[f64]); 5] = [
            (4.0, &[], &[0.4, 3.6]),
            // The single-shot floor decides here, not the 3 s spacing.
            (10.0, &[], &[1.0, 3.0, 5.0, 7.0, 9.0]),
            (30.0, &[], &want_30),
            (10.0, &[4.0, 7.0], &[2.0, 5.5, 8.5]),
            (12.0, &[6.0], &[1.5, 4.5, 7.5, 10.5]),
        ];
        for (d, scenes, want) in pins {
            let got = embed_sample_timestamps(Some(d), scenes);
            assert_eq!(got.len(), want.len(), "{bump}: {d}s {scenes:?} -> {got:?}");
            for (g, w) in got.iter().zip(want) {
                assert!((g - w).abs() < 1e-9, "{bump}: {d}s {scenes:?} -> {got:?}");
            }
        }
        let long = embed_sample_timestamps(Some(240.0), &[]);
        assert_eq!(long.len(), 60, "{bump}");
        assert!(
            (long[0] - 24.0).abs() < 1e-9 && (long[59] - 216.0).abs() < 1e-9,
            "{bump}"
        );
        // Multi-shot with the 60-frame cap binding (the shots want 200).
        let cuts = [
            5.0, 20.0, 60.0, 70.0, 150.0, 300.0, 310.0, 400.0, 450.0, 590.0,
        ];
        let capped = embed_sample_timestamps(Some(600.0), &cuts);
        assert_eq!(capped.len(), 60, "{bump}: {capped:?}");
        assert_close(&capped[..7], &[2.5, 8.75, 16.25, 25.0, 35.0, 45.0, 55.0]);
        assert_close(&capped[58..], &[585.0, 595.0]);
    }

    /// Playback transcode paths: an unsafe codec re-encodes to H.264; a safe
    /// codec in an unsafe container remuxes (stream copy). Skips where
    /// ffmpeg is missing; CI installs it.
    #[test]
    fn transcode_reencodes_hevc_and_remuxes_mkv() {
        let Some(ffmpeg_bin) = ffmpeg() else {
            eprintln!("skipping: ffmpeg not installed");
            return;
        };
        let dir = tempfile::tempdir().expect("tempdir");

        // HEVC source (skip quietly if this ffmpeg lacks libx265).
        let hevc = dir.path().join("clip_hevc.mp4");
        let made_hevc = subprocess::run(
            Command::new(ffmpeg_bin)
                .args([
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc=duration=1:size=64x48:rate=10",
                ])
                .args(["-c:v", "libx265", "-tag:v", "hvc1", "-pix_fmt", "yuv420p"])
                .arg(&hevc),
            &hevc,
            FIXTURE_DEADLINE,
        )
        .is_ok();
        if made_hevc {
            let out = dir.path().join("play_hevc.mp4");
            transcode_to_playback(&hevc, &out, false)
                .expect("transcode")
                .expect("ffmpeg present");
            let p = probe(&out).expect("probe output").expect("ffprobe present");
            assert_eq!(
                p.video_codec.as_deref(),
                Some("h264"),
                "re-encoded to H.264"
            );
        } else {
            eprintln!("skipping HEVC half: no libx265 in this ffmpeg");
        }

        // H.264 in MKV: container is the only problem, so remux.
        let h264 = dir.path().join("clip.mp4");
        subprocess::run(
            Command::new(ffmpeg_bin)
                .args([
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc=duration=1:size=64x48:rate=10",
                ])
                .args(["-pix_fmt", "yuv420p"])
                .arg(&h264),
            &h264,
            FIXTURE_DEADLINE,
        )
        .expect("ffmpeg synthesises the H.264 clip");
        let mkv = dir.path().join("clip.mkv");
        subprocess::run(
            Command::new(ffmpeg_bin)
                .args(["-v", "error"])
                .arg("-i")
                .arg(&h264)
                .args(["-c", "copy"])
                .arg(&mkv),
            &h264,
            FIXTURE_DEADLINE,
        )
        .expect("ffmpeg remuxes to MKV");
        let out = dir.path().join("play_mkv.mp4");
        transcode_to_playback(&mkv, &out, true)
            .expect("remux")
            .expect("ffmpeg present");
        let p = probe(&out).expect("probe output").expect("ffprobe present");
        assert_eq!(p.video_codec.as_deref(), Some("h264"), "stream-copied");

        // No half-written .part file survives either path.
        assert!(!dir.path().join("play_mkv.mp4.part").exists());
    }
}
