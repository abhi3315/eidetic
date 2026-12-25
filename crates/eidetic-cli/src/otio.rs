//! OpenTimelineIO export (goals-v0.7.md phase 3; the v0.8 "rough cut +
//! human polish" handoff).
//!
//! Plain JSON emitted with serde_json — the crates.io `opentimelineio`
//! crate is an empty placeholder and the OTIO core schema is small and
//! stable, so we write it directly. The shape matches what the reference
//! Python library (0.17) serializes: `Clip.2` with a `DEFAULT_MEDIA`
//! external reference, ranges as `RationalTime` at each source's real
//! frame rate. One video track of cuts, one audio track with the music.
//! Cuts only, by design: OTIO importers drop effects anyway, and dissolves
//! are precisely the polish the user will do in the editor (Kdenlive
//! 25.04+, Resolve 18.5+ both open this natively).

use crate::project::{ProjectId, ReelProject};
use crate::reel::{Slot, SlotKind};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// Photos and audio have no intrinsic rate; the reel's own 30fps applies.
const TIMELINE_FPS: f64 = 30.0;

/// The timeline metadata key holding the id of the project it was exported
/// from, which lets a later export prove the file is its own.
const PROJECT_KEY: &str = "eidetic_project";

/// An OTIO export big enough to need more is not one this pipeline wrote.
const MAX_BYTES: u64 = 32 << 20;

/// Where the export of a render at `output` goes: `reel.mp4` → `reel.otio`.
pub fn path_for(output: &Path) -> PathBuf {
    output.with_extension("otio")
}

/// Whether the file at `path` is an OTIO timeline whose metadata carries
/// `id`. Anything unreadable or unparseable is not.
pub(crate) fn carries(path: &Path, id: ProjectId) -> bool {
    crate::project::read_bounded(path, MAX_BYTES, "OTIO timeline")
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .is_some_and(|v| v["metadata"][PROJECT_KEY] == id.to_string().as_str())
}

/// Write `project` as a `.otio` file at `path`.
pub fn export(project: &ReelProject, path: &Path) -> Result<()> {
    write(path, &timeline(project)?)
}

/// Replace `path` with an exported timeline, atomically: a failed write
/// leaves any earlier file whole, and a link at `path` is replaced, not
/// written through.
pub fn write(path: &Path, timeline: &[u8]) -> Result<()> {
    crate::project::write_atomically(path, timeline, ".eidetic-otio-", "OTIO timeline", true)
}

/// `project` as OTIO JSON. Probes every video slot with ffprobe.
pub fn timeline(project: &ReelProject) -> Result<Vec<u8>> {
    let clips: Vec<Value> = project.slots.iter().map(clip).collect();
    let mut tracks = vec![track("Video", "V1", clips)];
    if let Some(audio) = &project.audio {
        let music = json!({
            "OTIO_SCHEMA": "Clip.2",
            "metadata": {},
            "name": stem(audio),
            "source_range": time_range(project.audio_start, project.total_secs(), TIMELINE_FPS),
            "effects": [],
            "markers": [],
            "enabled": true,
            "media_references": {
                "DEFAULT_MEDIA": external_reference(audio, None, TIMELINE_FPS),
            },
            "active_media_reference_key": "DEFAULT_MEDIA",
        });
        tracks.push(track("Audio", "A1", vec![music]));
    }

    let mut metadata = json!({ "generator": concat!("eidetic ", env!("CARGO_PKG_VERSION")) });
    // No standard OTIO grade; name the look so a colourist can match it.
    if !project.look.is_natural() {
        metadata["eidetic"]["look"] = json!(project.look);
    }
    // OTIO has no titles either; list them so they can be rebuilt.
    if !project.effects.is_empty() {
        // As the project file stores them: version and seed included, so
        // an effect can be redrawn exactly.
        metadata["eidetic"]["effects"] = json!(project.effects);
    }
    if let Some(id) = project.id {
        metadata[PROJECT_KEY] = json!(id);
    }
    let timeline = json!({
        "OTIO_SCHEMA": "Timeline.1",
        "metadata": metadata,
        "name": project.prompt,
        "global_start_time": null,
        "tracks": {
            "OTIO_SCHEMA": "Stack.1",
            "metadata": {},
            "name": "tracks",
            "source_range": null,
            "effects": [],
            "markers": [],
            "enabled": true,
            "children": tracks,
        },
    });

    serde_json::to_vec_pretty(&timeline).context("serialize OTIO timeline")
}

fn clip(slot: &Slot) -> Value {
    // A video clip's ranges are expressed at the source's real frame rate
    // so the editor lands on exact frames; photos have no rate of their
    // own and use the timeline's.
    let (rate, available) = match slot.kind {
        SlotKind::Video => match eidetic_ingest::video::probe(&slot.source) {
            Ok(Some(p)) => (p.frame_rate.unwrap_or(TIMELINE_FPS), p.duration_secs),
            _ => (TIMELINE_FPS, None),
        },
        SlotKind::Photo | SlotKind::PhotoScenic => (TIMELINE_FPS, None),
    };
    // OTIO has no standard rotation effect; record the turn so a human (or
    // a conform script) can re-apply it in the editor.
    let metadata = match slot.rotate {
        0 => json!({}),
        deg => json!({ "eidetic": { "rotate_cw_degrees": deg } }),
    };
    json!({
        "OTIO_SCHEMA": "Clip.2",
        "metadata": metadata,
        // The original's name where known: the source is named by its hash.
        "name": stem(slot.filename.as_deref().map_or(slot.source.as_path(), Path::new)),
        "source_range": time_range(slot.start, slot.duration, rate),
        "effects": [],
        "markers": [],
        "enabled": true,
        "media_references": {
            "DEFAULT_MEDIA": external_reference(&slot.source, available, rate),
        },
        "active_media_reference_key": "DEFAULT_MEDIA",
    })
}

fn track(kind: &str, name: &str, children: Vec<Value>) -> Value {
    json!({
        "OTIO_SCHEMA": "Track.1",
        "metadata": {},
        "name": name,
        "source_range": null,
        "effects": [],
        "markers": [],
        "enabled": true,
        "children": children,
        "kind": kind,
    })
}

fn external_reference(path: &Path, duration_secs: Option<f64>, rate: f64) -> Value {
    json!({
        "OTIO_SCHEMA": "ExternalReference.1",
        "metadata": {},
        "name": "",
        "available_range": duration_secs.map(|d| time_range(0.0, d, rate)),
        "available_image_bounds": null,
        "target_url": file_url(path),
    })
}

fn time_range(start_secs: f64, duration_secs: f64, rate: f64) -> Value {
    json!({
        "OTIO_SCHEMA": "TimeRange.1",
        "start_time": rational_time(start_secs, rate),
        "duration": rational_time(duration_secs, rate),
    })
}

fn rational_time(secs: f64, rate: f64) -> Value {
    json!({
        "OTIO_SCHEMA": "RationalTime.1",
        "rate": rate,
        "value": (secs * rate).round(),
    })
}

fn stem(path: &Path) -> String {
    path.file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// A file:// URL with the handful of characters that break URL parsing
/// percent-encoded. Library paths are content-hashed hex so this is
/// belt-and-braces for user-supplied audio paths.
fn file_url(path: &Path) -> String {
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut url = String::from("file://");
    for c in abs.display().to_string().chars() {
        match c {
            '%' => url.push_str("%25"),
            ' ' => url.push_str("%20"),
            '#' => url.push_str("%23"),
            '?' => url.push_str("%3F"),
            _ => url.push(c),
        }
    }
    url
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reel::Transition;
    use eidetic_core::AssetId;
    use std::path::PathBuf;

    fn project() -> ReelProject {
        ReelProject::new(
            "sunset at the beach".into(),
            (1080, 1920),
            "auto".into(),
            Some(PathBuf::from("/music/my track.m4a")),
            None,
            Path::new("/out/reel.mp4"),
            vec![
                Slot {
                    asset: AssetId::new(),
                    source: PathBuf::from("/lib/ab/cd/abcd.mp4"),
                    kind: SlotKind::Video,
                    start: 3.0,
                    duration: 2.0,
                    focus_x: None,
                    rotate: 0,
                    sideways: None,
                    score: 0.4,
                    pinned: false,
                    transition_in: Transition::Cut,
                    motion: None,
                    geometry: None,
                    near_duplicates: None,
                    filename: Some("IMG_2201.MOV".into()),
                    origin: None,
                    exposure: None,
                    screen: None,
                },
                Slot {
                    asset: AssetId::new(),
                    source: PathBuf::from("/lib/.thumbs/m/ee/ff/eeff.jpg"),
                    kind: SlotKind::Photo,
                    start: 0.0,
                    duration: 1.5,
                    focus_x: None,
                    rotate: 0,
                    sideways: None,
                    score: 0.3,
                    pinned: false,
                    transition_in: Transition::Cut,
                    motion: None,
                    geometry: None,
                    near_duplicates: None,
                    filename: None,
                    origin: None,
                    exposure: None,
                    screen: None,
                },
            ],
        )
    }

    #[test]
    fn writes_a_two_track_timeline() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reel.otio");
        export(&project(), &path).unwrap();
        let v: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();

        assert_eq!(v["OTIO_SCHEMA"], "Timeline.1");
        assert_eq!(v["name"], "sunset at the beach");
        let tracks = v["tracks"]["children"].as_array().unwrap();
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0]["kind"], "Video");
        assert_eq!(tracks[1]["kind"], "Audio");

        let clips = tracks[0]["children"].as_array().unwrap();
        assert_eq!(clips.len(), 2);
        // Probe fails on the fake path, so the video falls back to 30fps:
        // 3s in = frame 90, 2s = 60 frames.
        assert_eq!(clips[0]["source_range"]["start_time"]["value"], 90.0);
        assert_eq!(clips[0]["source_range"]["duration"]["value"], 60.0);
        assert_eq!(
            clips[0]["media_references"]["DEFAULT_MEDIA"]["target_url"],
            "file:///lib/ab/cd/abcd.mp4"
        );
        // A clip is named after its original where the name is known, and
        // after its source file otherwise.
        assert_eq!(clips[0]["name"], "IMG_2201");
        assert_eq!(clips[1]["name"], "eeff");

        // The photo holds 1.5s = 45 frames from frame 0.
        assert_eq!(clips[1]["source_range"]["start_time"]["value"], 0.0);
        assert_eq!(clips[1]["source_range"]["duration"]["value"], 45.0);

        // Audio: one clip covering the 3.5s cut, spaces percent-encoded.
        let music = &tracks[1]["children"][0];
        assert_eq!(music["source_range"]["duration"]["value"], 105.0);
        assert_eq!(
            music["media_references"]["DEFAULT_MEDIA"]["target_url"],
            "file:///music/my%20track.m4a"
        );
    }

    #[test]
    fn the_timeline_names_its_project() {
        let p = project();
        let v: Value = serde_json::from_slice(&timeline(&p).unwrap()).unwrap();
        assert_eq!(v["metadata"][PROJECT_KEY], json!(p.id.unwrap().to_string()));
        assert!(v["metadata"]["generator"].is_string());

        let legacy = ReelProject {
            id: None,
            ..project()
        };
        let v: Value = serde_json::from_slice(&timeline(&legacy).unwrap()).unwrap();
        assert!(v["metadata"].get(PROJECT_KEY).is_none(), "{v}");
        assert!(v["metadata"].get("eidetic").is_none(), "{v}");
    }

    #[test]
    fn the_timeline_lists_the_effects_it_cannot_carry() {
        let mut p = project();
        p.look = crate::reel::Look::Warm;
        p.effects = vec![eidetic_render::effects::EffectUse {
            effect: eidetic_render::effects::Effect::new(
                eidetic_render::effects::EffectKind::Title,
                json!({"text": "Beach"}),
            )
            .unwrap(),
            first: 1,
            last: 2,
            seed: 7,
        }];
        let v: Value = serde_json::from_slice(&timeline(&p).unwrap()).unwrap();
        let eidetic = &v["metadata"]["eidetic"];
        assert_eq!(eidetic["look"], "warm");
        assert_eq!(
            eidetic["effects"],
            json!([{"effect": "title", "version": 1, "first": 1, "last": 2, "seed": 7,
                    "params": {"text": "Beach", "position": "centre", "accent": "#ffd166"}}])
        );
        // Cuts are unchanged.
        assert_eq!(
            v["tracks"]["children"][0]["children"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
    }

    #[cfg(unix)]
    #[test]
    fn export_replaces_links_and_files_like_a_plain_write_would_create() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim.txt");
        std::fs::write(&victim, b"keep me").unwrap();
        let path = dir.path().join("reel.otio");
        std::os::unix::fs::symlink(&victim, &path).unwrap();

        export(&project(), &path).unwrap();
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep me");
        assert!(!std::fs::symlink_metadata(&path).unwrap().is_symlink());

        // Same mode as a file std::fs::write creates under this umask.
        let plain = dir.path().join("plain");
        std::fs::write(&plain, b"").unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), mode(&plain));
    }

    /// A directory at the destination makes the final rename fail after the
    /// temp file was fully written: nothing is left beside it.
    #[test]
    fn a_failed_export_leaves_no_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let blocked = dir.path().join("reel.otio");
        std::fs::create_dir(&blocked).unwrap();
        let err = export(&project(), &blocked).unwrap_err();
        assert!(format!("{err:#}").contains("reel.otio"), "{err:#}");
        assert!(blocked.is_dir());
        let left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, vec![std::ffi::OsString::from("reel.otio")]);
    }
}
