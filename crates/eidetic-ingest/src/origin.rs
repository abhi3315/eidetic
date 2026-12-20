//! Whose footage an asset is: shot on the owner's own camera, received from
//! someone else (a messenger forward, a download, an app export), or not
//! known. Reels place received footage after every other usable shot.
//!
//! [`classify`] is the whole rule, pure, worked out from facts the library
//! already stores (filename, camera make, software tag, short side), so it
//! is never stored itself and a better rule needs no re-import; [`judge`]
//! gathers those facts for a stored asset. The rule, its order and its
//! patterns are documented in `docs/footage-source.md`.

use serde::{Deserialize, Serialize};
use std::fmt;

/// The shortest side, in pixels, at which a camera-pattern filename counts
/// as camera footage: every phone records at least 1080p by default, and a
/// messenger forward of that name is recompressed smaller.
pub const CAMERA_SHORT_SIDE: u32 = 1080;
/// The longest short side a received picture usually has: WhatsApp and most
/// messengers send video at 480p-720p and photos at 1600 px on the long side
/// or less.
pub const SMALL_SHORT_SIDE: u32 = 720;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    Camera,
    Received,
    Unknown,
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Origin::Camera => "camera",
            Origin::Received => "received",
            Origin::Unknown => "unknown",
        })
    }
}

/// The fact a [`Verdict`] rests on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Evidence {
    /// The file names the camera that made it.
    CameraMake(String),
    /// A camera's file naming at a camera's resolution.
    CameraFilename {
        short_side: u32,
    },
    /// A messenger's file naming; the app's name.
    MessengerFilename(&'static str),
    /// A bare UUID as the name, which apps give the files they save.
    UuidFilename,
    /// The software tag names a messenger or an editing app.
    EditorSoftware(String),
    /// A short side of [`SMALL_SHORT_SIDE`] px or less.
    SmallPicture(u32),
    Nothing,
}

impl fmt::Display for Evidence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Evidence::CameraMake(make) => write!(f, "make {make}"),
            Evidence::CameraFilename { short_side } => {
                write!(f, "camera filename at {short_side} px")
            }
            Evidence::MessengerFilename(app) => write!(f, "{app} filename"),
            Evidence::UuidFilename => f.write_str("UUID filename"),
            Evidence::EditorSoftware(software) => write!(f, "software {software}"),
            Evidence::SmallPicture(px) => write!(f, "short side {px} px"),
            Evidence::Nothing => f.write_str("no camera make or telling name"),
        }
    }
}

/// What [`classify`] reads.
#[derive(Debug, Clone, Copy, Default)]
pub struct Facts<'a> {
    /// The name the file was imported under.
    pub filename: &'a str,
    pub make: Option<&'a str>,
    /// See [`software`].
    pub software: Option<&'a str>,
    /// The picture's shorter side in pixels, when known.
    pub short_side: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    pub origin: Origin,
    pub evidence: Evidence,
}

impl Verdict {
    fn new(origin: Origin, evidence: Evidence) -> Self {
        Self { origin, evidence }
    }
}

/// Software tags that name a messenger or an editing app, matched as
/// lowercase substrings. ffmpeg's own `Lavf` is not one: every remux and
/// every file ffmpeg writes carries it.
const EDITOR_SOFTWARE: [&str; 11] = [
    "whatsapp",
    "telegram",
    "signal",
    "messenger",
    "instagram",
    "snapchat",
    "facebook",
    "inshot",
    "capcut",
    "kinemaster",
    "picsart",
];

/// Whose footage an asset is. The first rule that matches decides:
///
/// 1. a camera make → camera (an own photo edited in an app keeps its make);
/// 2. a messenger's filename → received;
/// 3. a UUID filename → received;
/// 4. a software tag naming a messenger or editor → received;
/// 5. a camera filename with a short side of [`CAMERA_SHORT_SIDE`] or more →
///    camera;
/// 6. a short side of [`SMALL_SHORT_SIDE`] or less → received;
/// 7. otherwise unknown (a camera filename of unknown or in-between size
///    included).
pub fn classify(f: &Facts) -> Verdict {
    if let Some(make) = f.make.map(str::trim).filter(|m| !m.is_empty()) {
        return Verdict::new(Origin::Camera, Evidence::CameraMake(tag_text(make)));
    }
    let stem = stem(f.filename).to_ascii_lowercase();
    if let Some(app) = messenger(&stem) {
        return Verdict::new(Origin::Received, Evidence::MessengerFilename(app));
    }
    if is_uuid(&stem) {
        return Verdict::new(Origin::Received, Evidence::UuidFilename);
    }
    if let Some(software) = f.software.map(str::trim).filter(|s| {
        let s = s.to_ascii_lowercase();
        EDITOR_SOFTWARE.iter().any(|e| s.contains(e))
    }) {
        return Verdict::new(
            Origin::Received,
            Evidence::EditorSoftware(tag_text(software)),
        );
    }
    match f.short_side {
        Some(short_side) if short_side >= CAMERA_SHORT_SIDE && is_camera_name(&stem) => {
            Verdict::new(Origin::Camera, Evidence::CameraFilename { short_side })
        }
        Some(px) if px <= SMALL_SHORT_SIDE => {
            Verdict::new(Origin::Received, Evidence::SmallPicture(px))
        }
        _ => Verdict::new(Origin::Unknown, Evidence::Nothing),
    }
}

/// [`classify`] for an asset as the library stores it. A video's short side
/// is its stored display size. A photo's is read from its original's header
/// (photos store no size), and only when it has no camera make, which would
/// decide alone; a header that cannot be read, or an original that is
/// offline, is no evidence.
pub fn judge(row: &eidetic_db::OriginRow) -> Verdict {
    let make = row.camera_make.as_deref().filter(|m| !m.trim().is_empty());
    let is_video = row
        .mime_type
        .as_deref()
        .is_some_and(|m| m.starts_with("video/"));
    let short_side = if is_video {
        row.pixel_width
            .zip(row.pixel_height)
            .and_then(|(w, h)| u32::try_from(w.min(h)).ok())
            .filter(|&s| s > 0)
    } else if make.is_some() {
        None
    } else {
        row.storage_path
            .as_deref()
            .and_then(|p| crate::thumbnail::upright_dimensions(p).ok())
            .map(|(w, h)| w.min(h))
    };
    classify(&Facts {
        filename: &row.original_filename,
        make,
        software: row.exif_raw.as_ref().and_then(software),
        short_side,
    })
}

/// The software tag in a stored `exif_raw`: a photo's EXIF `Software` (its
/// quotes stripped), else a video's container tag
/// ([`crate::video::SOFTWARE_KEYS`]).
pub fn software(raw: &serde_json::Value) -> Option<&str> {
    let photo = raw
        .get("Software")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().trim_matches('"').trim())
        .filter(|s| !s.is_empty());
    photo.or_else(|| crate::video::first_tag(raw, &crate::video::SOFTWARE_KEYS))
}

/// The longest tag text evidence keeps, in characters.
const MAX_TAG_CHARS: usize = 64;

/// A file's tag text as evidence shows it in cut lists, project files and
/// MCP output: whoever made the file wrote it, so control characters
/// (terminal escapes) are dropped and the length is capped.
fn tag_text(tag: &str) -> String {
    tag.chars()
        .filter(|c| !c.is_control())
        .take(MAX_TAG_CHARS)
        .collect()
}

fn stem(filename: &str) -> &str {
    match filename.rsplit_once('.') {
        Some((stem, _)) if !stem.is_empty() => stem,
        _ => filename,
    }
}

/// The messenger whose naming `stem` (lowercase) follows.
fn messenger(stem: &str) -> Option<&'static str> {
    // IMG-20240101-WA0001, VID-20240101-WA0001.
    let wa_counter = stem.match_indices("-wa").any(|(i, _)| {
        let rest = &stem.as_bytes()[i + 3..];
        rest.len() >= 4 && rest[..4].iter().all(u8::is_ascii_digit)
    });
    if wa_counter || stem.contains("whatsapp") {
        return Some("WhatsApp");
    }
    if stem.starts_with("signal-") {
        return Some("Signal");
    }
    // photo_2024-01-01_10-00-00, video_2024-01-01_10-00-00.
    let telegram_dated = ["photo_", "video_"].iter().any(|p| {
        stem.strip_prefix(p)
            .is_some_and(|rest| is_iso_date(rest) && rest.as_bytes().get(10) == Some(&b'_'))
    });
    if telegram_dated || stem.contains("telegram") {
        return Some("Telegram");
    }
    if stem.starts_with("received_") {
        return Some("Messenger");
    }
    if stem.starts_with("fb_img_") {
        return Some("Facebook");
    }
    if stem.starts_with("snapchat-") {
        return Some("Snapchat");
    }
    None
}

/// `rest` starts with a `YYYY-MM-DD` date.
fn is_iso_date(rest: &str) -> bool {
    let b = rest.as_bytes();
    b.len() >= 10
        && b[..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[7] == b'-'
        && b[8..10].iter().all(u8::is_ascii_digit)
}

/// `stem` is a UUID (8-4-4-4-12 hex digits), alone or followed by `_` and a
/// suffix, as iOS names a derived copy.
fn is_uuid(stem: &str) -> bool {
    let b = stem.as_bytes();
    if b.len() < 36 || (b.len() > 36 && b[36] != b'_') {
        return false;
    }
    b[..36].iter().enumerate().all(|(i, c)| match i {
        8 | 13 | 18 | 23 => *c == b'-',
        _ => c.is_ascii_hexdigit(),
    })
}

/// `stem` (lowercase) follows a camera's own naming. Each pattern is
/// anchored at the start of the name.
fn is_camera_name(stem: &str) -> bool {
    let digits =
        |s: &str, n: usize| s.len() >= n && s.as_bytes()[..n].iter().all(u8::is_ascii_digit);
    let leads_with_digit = |s: &str| digits(s, 1);
    // IMG_1234, IMG_E1234 (an iPhone edit), IMG_20240101_120000 (Android).
    if let Some(rest) = stem.strip_prefix("img_") {
        let rest = rest
            .strip_prefix(|c: char| c.is_ascii_alphabetic())
            .unwrap_or(rest);
        return leads_with_digit(rest);
    }
    // VID_20240101_120000, PXL_20240101_120000000.
    for prefix in ["vid_", "pxl_"] {
        if let Some(rest) = stem.strip_prefix(prefix) {
            return digits(rest, 8) && rest.as_bytes().get(8) == Some(&b'_');
        }
    }
    // DSC1234, DSC_1234, DSCF1234.
    if let Some(rest) = stem.strip_prefix("dsc") {
        let rest = rest
            .strip_prefix('_')
            .or_else(|| rest.strip_prefix('f'))
            .unwrap_or(rest);
        return leads_with_digit(rest);
    }
    // MVI_1234 (Canon), DJI_0001, GOPR0001, GX010001, GH010001 (GoPro).
    for prefix in ["mvi_", "dji_", "gopr", "gx", "gh"] {
        if let Some(rest) = stem.strip_prefix(prefix) {
            return leads_with_digit(rest);
        }
    }
    // 20240101_120000 (Samsung).
    digits(stem, 8) && stem.as_bytes().get(8) == Some(&b'_') && digits(&stem[9..], 6)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn verdict(filename: &str, short_side: Option<u32>) -> Verdict {
        classify(&Facts {
            filename,
            short_side,
            ..Facts::default()
        })
    }

    fn received(evidence: Evidence) -> Verdict {
        Verdict::new(Origin::Received, evidence)
    }

    #[test]
    fn a_make_wins_over_everything() {
        let v = classify(&Facts {
            filename: "IMG-20240101-WA0001.jpg",
            make: Some(" Apple "),
            software: Some("WhatsApp"),
            short_side: Some(480),
        });
        assert_eq!(
            v,
            Verdict::new(Origin::Camera, Evidence::CameraMake("Apple".into()))
        );
        assert_eq!(v.evidence.to_string(), "make Apple");
    }

    /// A crafted tag cannot put a terminal escape or a long text into the
    /// evidence.
    #[test]
    fn tag_evidence_drops_control_characters_and_is_capped() {
        let v = classify(&Facts {
            filename: "clip.mp4",
            make: Some("Ap\u{1b}]0;title\u{7}ple"),
            ..Facts::default()
        });
        assert_eq!(v.evidence, Evidence::CameraMake("Ap]0;titleple".into()));
        let long = format!("WhatsApp\n{}", "x".repeat(200));
        let v = classify(&Facts {
            filename: "clip.mp4",
            software: Some(long.as_str()),
            ..Facts::default()
        });
        let Evidence::EditorSoftware(s) = &v.evidence else {
            panic!("{v:?}");
        };
        assert_eq!(s.chars().count(), MAX_TAG_CHARS);
        assert!(s.starts_with("WhatsAppxxx"), "{s}");
    }

    #[test]
    fn a_blank_make_is_no_make() {
        let v = classify(&Facts {
            filename: "holiday.jpg",
            make: Some("  "),
            ..Facts::default()
        });
        assert_eq!(v, Verdict::new(Origin::Unknown, Evidence::Nothing));
    }

    #[test]
    fn each_messenger_filename_is_received() {
        for (name, app) in [
            ("IMG-20240101-WA0001.jpg", "WhatsApp"),
            ("VID-20240101-WA0012.mp4", "WhatsApp"),
            ("WhatsApp Image 2024-01-01 at 10.00.00.jpeg", "WhatsApp"),
            ("signal-2024-01-01-100000.jpg", "Signal"),
            ("photo_2024-01-01_10-00-00.jpg", "Telegram"),
            ("video_2024-01-01_10-00-00.mp4", "Telegram"),
            ("Telegram Video.mp4", "Telegram"),
            ("received_1234567890.jpeg", "Messenger"),
            ("FB_IMG_1704067200000.jpg", "Facebook"),
            ("Snapchat-123456789.mp4", "Snapchat"),
        ] {
            // A large size does not save a messenger's name.
            assert_eq!(
                verdict(name, Some(3024)),
                received(Evidence::MessengerFilename(app)),
                "{name}"
            );
        }
        assert_eq!(
            Evidence::MessengerFilename("WhatsApp").to_string(),
            "WhatsApp filename"
        );
    }

    #[test]
    fn names_close_to_a_messenger_pattern_are_not_one() {
        for name in [
            "swan-wake.jpg",        // -wa without a counter
            "photo_holiday.jpg",    // photo_ without a date
            "video_2024-01-01.mp4", // date without the trailing _
            "my-signal-tower.jpg",  // signal- not at the start
        ] {
            assert_eq!(
                verdict(name, None),
                Verdict::new(Origin::Unknown, Evidence::Nothing),
                "{name}"
            );
        }
    }

    #[test]
    fn a_uuid_filename_is_received_and_a_hash_is_not() {
        for name in [
            "3f2504e0-4f89-11d3-9a0c-0305e82c3301.mp4",
            "3F2504E0-4F89-11D3-9A0C-0305E82C3301.JPG",
            "3f2504e0-4f89-11d3-9a0c-0305e82c3301_1_105_c.jpeg",
        ] {
            assert_eq!(
                verdict(name, Some(2160)),
                received(Evidence::UuidFilename),
                "{name}"
            );
        }
        let sha = "a".repeat(64) + ".jpg";
        assert_eq!(verdict(&sha, None).origin, Origin::Unknown, "a 64-hex hash");
        assert_eq!(
            verdict("3f2504e0-4f89-11d3-9a0c-0305e82c3301x.jpg", None).origin,
            Origin::Unknown,
            "a UUID run into more text"
        );
    }

    #[test]
    fn each_editor_or_messenger_software_is_received() {
        for software in EDITOR_SOFTWARE {
            let tag = format!("{} 2.1", software.to_ascii_uppercase());
            let v = classify(&Facts {
                filename: "IMG_1234.MOV",
                software: Some(&tag),
                short_side: Some(1080),
                ..Facts::default()
            });
            assert_eq!(v, received(Evidence::EditorSoftware(tag.clone())), "{tag}");
        }
    }

    #[test]
    fn ffmpeg_and_phone_software_are_not_editors() {
        for software in ["Lavf61.7.100", "17.4.1", "Adobe Lightroom"] {
            let v = classify(&Facts {
                filename: "IMG_1234.MOV",
                software: Some(software),
                short_side: Some(1080),
                ..Facts::default()
            });
            assert_eq!(
                v,
                Verdict::new(
                    Origin::Camera,
                    Evidence::CameraFilename { short_side: 1080 }
                ),
                "{software}"
            );
        }
    }

    #[test]
    fn camera_filenames_at_1080_or_more_are_camera() {
        for name in [
            "IMG_1234.HEIC",
            "IMG_E1234.JPG",
            "IMG_20240101_120000.jpg",
            "VID_20240101_120000.mp4",
            "PXL_20240101_120000123.mp4",
            "DSC01234.ARW",
            "DSC_1234.NEF",
            "DSCF1234.RAF",
            "MVI_1234.MOV",
            "DJI_0001.MP4",
            "GOPR0001.MP4",
            "GX010001.MP4",
            "GH010001.MP4",
            "20240101_120000.mp4",
        ] {
            assert_eq!(
                verdict(name, Some(1080)),
                Verdict::new(
                    Origin::Camera,
                    Evidence::CameraFilename { short_side: 1080 }
                ),
                "{name}"
            );
        }
        assert_eq!(
            Evidence::CameraFilename { short_side: 1080 }.to_string(),
            "camera filename at 1080 px"
        );
    }

    #[test]
    fn camera_patterns_are_anchored() {
        for name in [
            "IMG-1234.jpg",         // dash, not underscore
            "IMG_ABCD.jpg",         // no counter
            "copy of IMG_1234.jpg", // not at the start
            "VID_2024_x.mp4",       // short date
            "20240101-120000.mp4",  // dash between date and time
            "GHOST.mp4",            // gh without digits
        ] {
            assert_eq!(verdict(name, Some(2160)).origin, Origin::Unknown, "{name}");
        }
    }

    #[test]
    fn a_camera_filename_at_720_is_received() {
        assert_eq!(
            verdict("IMG_1234.MOV", Some(720)),
            received(Evidence::SmallPicture(720))
        );
    }

    #[test]
    fn a_camera_filename_of_unknown_or_middling_size_is_unknown() {
        for size in [None, Some(900), Some(1079)] {
            assert_eq!(
                verdict("IMG_1234.MOV", size),
                Verdict::new(Origin::Unknown, Evidence::Nothing),
                "{size:?}"
            );
        }
    }

    #[test]
    fn a_small_picture_with_a_plain_name_is_received() {
        let v = verdict("beach.mp4", Some(480));
        assert_eq!(v, received(Evidence::SmallPicture(480)));
        assert_eq!(v.evidence.to_string(), "short side 480 px");
    }

    #[test]
    fn nothing_telling_is_unknown() {
        for (name, size) in [
            ("beach.mp4", Some(1080)),
            ("beach.mp4", Some(721)),
            ("x", None),
        ] {
            assert_eq!(
                verdict(name, size),
                Verdict::new(Origin::Unknown, Evidence::Nothing),
                "{name} {size:?}"
            );
        }
    }

    fn row(filename: &str, mime: &str, path: &std::path::Path) -> eidetic_db::OriginRow {
        eidetic_db::OriginRow {
            original_filename: filename.into(),
            mime_type: Some(mime.into()),
            storage_path: Some(path.to_path_buf()),
            camera_make: None,
            exif_raw: None,
            pixel_width: None,
            pixel_height: None,
        }
    }

    #[test]
    fn judge_reads_a_video_size_from_the_row_and_a_photo_size_from_its_header() {
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("gone.mov");
        let video = eidetic_db::OriginRow {
            pixel_width: Some(1920),
            pixel_height: Some(1080),
            ..row("IMG_0001.MOV", "video/quicktime", &gone)
        };
        assert_eq!(
            judge(&video).evidence,
            Evidence::CameraFilename { short_side: 1080 }
        );
        let png = dir.path().join("p.png");
        image::RgbImage::new(640, 480).save(&png).unwrap();
        assert_eq!(
            judge(&row("IMG_0002.PNG", "image/png", &png)),
            received(Evidence::SmallPicture(480))
        );
        // A make decides alone: the (missing) original is never read.
        let made = eidetic_db::OriginRow {
            camera_make: Some("Apple".into()),
            ..row("x.jpg", "image/jpeg", &gone)
        };
        assert_eq!(judge(&made).origin, Origin::Camera);
        // An unreadable original is no evidence, nor is an offline one.
        assert_eq!(
            judge(&row("IMG_0003.JPG", "image/jpeg", &gone)),
            Verdict::new(Origin::Unknown, Evidence::Nothing)
        );
        let offline = eidetic_db::OriginRow {
            storage_path: None,
            ..row("IMG_0002.PNG", "image/png", &png)
        };
        assert_eq!(
            judge(&offline),
            Verdict::new(Origin::Unknown, Evidence::Nothing)
        );
        let tagged = eidetic_db::OriginRow {
            exif_raw: Some(serde_json::json!({"encoder": "CapCut"})),
            ..row("clip.mp4", "video/mp4", &gone)
        };
        assert_eq!(
            judge(&tagged),
            received(Evidence::EditorSoftware("CapCut".into()))
        );
    }

    #[test]
    fn software_prefers_the_photo_tag_then_the_video_keys_in_order() {
        let photo = serde_json::json!({"Software": "\"Instagram\"", "encoder": "Lavf"});
        assert_eq!(software(&photo), Some("Instagram"), "quotes stripped");
        let iphone = serde_json::json!({
            "encoder": "Lavf61.7.100",
            "software": "x",
            "com.apple.quicktime.software": "17.4.1",
        });
        assert_eq!(software(&iphone), Some("17.4.1"));
        let atom = serde_json::json!({"software": "CapCut", "encoder": "Lavf"});
        assert_eq!(software(&atom), Some("CapCut"));
        let ffmpeg = serde_json::json!({"encoder": "Lavf61.7.100", "Software": "\"\""});
        assert_eq!(
            software(&ffmpeg),
            Some("Lavf61.7.100"),
            "a blank photo tag is skipped"
        );
        assert_eq!(software(&serde_json::json!({})), None);
    }
}
