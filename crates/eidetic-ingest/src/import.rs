use crate::{
    Error, Result, hash_file,
    store::{commit_staged, stage_file},
};
use eidetic_core::{AssetId, Paths, geocoder::Geocoder};
use eidetic_db::{AssetsRepo, InsertOutcome, NewAsset};
use std::path::{Path, PathBuf};
use tracing::{debug, info};
use walkdir::WalkDir;

#[derive(Debug)]
pub enum ImportOutcome {
    Imported(AssetId),
    Duplicate(AssetId),
    Skipped,
    Failed(Error),
}

pub async fn import_file(
    path: &Path,
    repo: &AssetsRepo,
    config: &Paths,
    geocoder: Option<&Geocoder>,
) -> ImportOutcome {
    match try_import_file(path, repo, config, geocoder).await {
        Ok(outcome) => outcome,
        Err(e) => ImportOutcome::Failed(e),
    }
}

async fn try_import_file(
    path: &Path,
    repo: &AssetsRepo,
    config: &Paths,
    geocoder: Option<&Geocoder>,
) -> Result<ImportOutcome> {
    // A cheap gate: 512 bytes off the source rejects documents and archives
    // before anything gets copied. It is not the answer we keep — these
    // bytes can still change under us — so the staged copy gets sniffed
    // again below.
    match crate::meta::detect_mime(path)? {
        Some(mime) if is_media(&mime) => {}
        _ => return Ok(ImportOutcome::Skipped),
    }

    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_lowercase());

    let original_filename = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "unknown".to_string());

    // Hash the source directly so we can short-circuit duplicates before
    // copying the file to staging. On a re-import of a synced photo dir
    // this avoids gigabytes of pointless I/O per duplicate. This digest is
    // good for that gate and nothing else: it describes the source as it was
    // a moment ago, which is not necessarily what we end up storing.
    let source_hash = hash_file(path)?;

    if let Some(existing_id) = repo.find_by_hash(&source_hash.to_string()).await? {
        return Ok(ImportOutcome::Duplicate(existing_id));
    }

    // Past the dedup gate. Stage a stable copy so EXIF, the CAS commit and
    // the `hash` column all describe the same bytes — `hash` here is the
    // digest of the copy itself, computed as it was written.
    let (stage, hash) = stage_file(path, &config.library_dir)?;
    let hash_hex = hash.to_string();

    // Sniff the staged copy, and let it decide. Once we accept that the
    // source can change between two reads, the type has to come from the
    // same bytes as the digest: `mime_type` picks EXIF over ffprobe, the
    // thumbnail strategy, and what every reader later believes this asset
    // is. If the source became unsupported media, drop the staged copy
    // without inserting an asset or committing a CAS file.
    let Some(mime_type) = crate::meta::detect_mime(stage.path())? else {
        return Ok(ImportOutcome::Skipped);
    };
    if !is_media(&mime_type) {
        return Ok(ImportOutcome::Skipped);
    }

    // The source changed between the gate and the copy: an editor saving in
    // place, or a sync client that was still writing when the walk reached
    // the file. The staged bytes are what would be stored, so they get their
    // own duplicate check — without it the commit lands a CAS file that the
    // insert then rejects as a duplicate, and nothing ever removes it.
    if hash != source_hash
        && let Some(existing_id) = repo.find_by_hash(&hash_hex).await?
    {
        return Ok(ImportOutcome::Duplicate(existing_id));
    }

    let file_size = std::fs::metadata(stage.path())
        .map_err(|source| Error::Io {
            path: stage.path().to_path_buf(),
            source,
        })?
        .len();

    let meta = read_metadata(stage.path(), &mime_type, path);

    let (storage_path, created) = commit_staged(stage, &hash, ext.as_deref(), &config.library_dir)?;

    let thumbnails_generated = make_thumbnails(
        &storage_path,
        &hash,
        &mime_type,
        &meta,
        &config.library_dir,
        path,
    )
    .await;

    let new_asset = new_asset(NewAssetParts {
        hash: hash_hex.clone(),
        original_filename,
        storage_path: storage_path.clone(),
        file_size,
        mime_type,
        meta,
        thumbnails_generated,
        geocoder,
    });

    // An insert error leaves a file we created in place on purpose: a
    // concurrent import of the same bytes and extension may have found it
    // at commit and be about to record it, and deleting it would leave that
    // row pointing at nothing. It is verified content under its own hash, so
    // the next import of it reuses it rather than tripping over it.
    match repo.insert_asset(new_asset).await? {
        InsertOutcome::Inserted(id) => {
            debug!(path = %path.display(), hash = %hash_hex, "imported");
            Ok(ImportOutcome::Imported(id))
        }
        InsertOutcome::Existing(id) => {
            // A concurrent import of the same bytes committed its row first.
            // If it stored them under another extension, the file this
            // import created is referenced by nothing and goes; a file this
            // import merely found, or the one the winning row points at,
            // stays. The winner's row is already committed and owns the
            // hash, so no later insert can come to reference ours.
            let winner = repo.fetch_by_id(id).await?.map(|a| a.storage_path);
            if created && winner.as_deref() != Some(storage_path.as_path()) {
                std::fs::remove_file(&storage_path).map_err(|source| Error::Io {
                    path: storage_path.clone(),
                    source,
                })?;
            }
            debug!(path = %path.display(), hash = %hash_hex, "duplicate");
            Ok(ImportOutcome::Duplicate(id))
        }
    }
}

/// What a file says about itself: EXIF for a photo, ffprobe for a video.
pub(crate) struct Metadata {
    exif: crate::meta::ExifData,
    video: Option<crate::video::VideoProbe>,
}

/// Read `path`'s metadata as `mime`. `shown` names the file in logs.
///
/// Videos get their metadata from ffprobe instead of EXIF (ADR-0011). A
/// probe failure downgrades to "imported without video metadata": the
/// bytes still land, and the thumbnail/embed backfills re-probe later.
pub(crate) fn read_metadata(path: &Path, mime: &str, shown: &Path) -> Metadata {
    let exif = if mime.starts_with("image/") {
        crate::meta::extract_exif(path)
    } else {
        crate::meta::ExifData::default()
    };
    let video = if mime.starts_with("video/") {
        match crate::video::probe(path) {
            Ok(Some(p)) => Some(p),
            Ok(None) => {
                warn_ffmpeg_missing_once();
                None
            }
            Err(e) => {
                tracing::warn!(
                    path = %shown.display(),
                    error = %e,
                    "ffprobe failed; importing video without metadata"
                );
                None
            }
        }
    } else {
        None
    };
    Metadata { exif, video }
}

/// Write both thumbnail sizes of `src` (named by `hash`) into
/// `library_dir`, and say whether they were made. A failure is logged and
/// left for `eidetic thumbnail` to retry. `shown` names the file in logs.
pub(crate) async fn make_thumbnails(
    src: &Path,
    hash: &eidetic_core::Sha256,
    mime: &str,
    meta: &Metadata,
    library_dir: &Path,
    shown: &Path,
) -> bool {
    let is_video = mime.starts_with("video/");
    let thumbnailable =
        mime.starts_with("image/") || (is_video && crate::video::ffmpeg().is_some());
    if !thumbnailable {
        if is_video {
            warn_ffmpeg_missing_once();
        }
        return false;
    }
    let (src, hash, lib) = (src.to_path_buf(), hash.clone(), library_dir.to_path_buf());
    let duration = meta.video.as_ref().and_then(|v| v.duration_secs);
    let result = tokio::task::spawn_blocking(move || {
        if is_video {
            crate::thumbnail::generate_video_thumbnails(&src, &hash, &lib, duration)
        } else {
            crate::thumbnail::generate_thumbnails(&src, &hash, &lib)
        }
    })
    .await
    .expect("thumbnail thread panicked");
    match result {
        Ok(()) => true,
        Err(e) => {
            tracing::info!(
                path = %shown.display(),
                error = %e,
                "thumbnail generation failed; asset stored without thumbnails (eidetic thumbnail will retry)"
            );
            false
        }
    }
}

/// Everything [`new_asset`] combines into one row.
pub(crate) struct NewAssetParts<'a> {
    pub hash: String,
    pub original_filename: String,
    pub storage_path: PathBuf,
    pub file_size: u64,
    pub mime_type: String,
    pub meta: Metadata,
    pub thumbnails_generated: bool,
    pub geocoder: Option<&'a Geocoder>,
}

/// The asset row for a file, with its place geocoded. Photos carry GPS in
/// EXIF, iPhone videos in the QuickTime location tag; either way the
/// coordinates geocode identically.
pub(crate) fn new_asset(parts: NewAssetParts<'_>) -> NewAsset {
    let NewAssetParts {
        hash,
        original_filename,
        storage_path,
        file_size,
        mime_type,
        meta: Metadata { exif, video },
        thumbnails_generated,
        geocoder,
    } = parts;
    let date_taken = exif
        .date_taken
        .or_else(|| video.as_ref().and_then(|v| v.date_taken));
    let latitude = exif
        .latitude
        .or_else(|| video.as_ref().and_then(|v| v.latitude));
    let longitude = exif
        .longitude
        .or_else(|| video.as_ref().and_then(|v| v.longitude));

    let place = match (geocoder, latitude, longitude) {
        (Some(g), Some(lat), Some(lon)) => g.lookup(lat, lon),
        _ => None,
    };

    NewAsset {
        hash,
        original_filename,
        storage_path,
        file_size,
        mime_type: Some(mime_type),
        date_taken,
        latitude,
        longitude,
        camera_make: exif
            .camera_make
            .or_else(|| video.as_ref().and_then(|v| v.camera_make.clone())),
        camera_model: exif
            .camera_model
            .or_else(|| video.as_ref().and_then(|v| v.camera_model.clone())),
        lens_make: exif.lens_make,
        lens_model: exif.lens_model,
        focal_length: exif.focal_length,
        focal_length_35mm: exif.focal_length_35mm,
        aperture: exif.aperture,
        shutter: exif.shutter,
        iso: exif.iso,
        orientation: exif.orientation,
        altitude: exif.altitude,
        gps_direction: exif.gps_direction,
        // A video's container tags are its EXIF.
        exif_raw: exif
            .raw
            .or_else(|| video.as_ref().and_then(|v| v.tags.clone())),
        country_code: place.as_ref().map(|p| p.country_code.clone()),
        country_name: place.as_ref().map(|p| p.country_name.clone()),
        admin1: place.as_ref().map(|p| p.admin1.clone()),
        place: place.as_ref().map(|p| p.place.clone()),
        place_distance_m: place.as_ref().map(|p| p.distance_m),
        thumbnails_generated,
        duration_secs: video.as_ref().and_then(|v| v.duration_secs),
        video_codec: video.as_ref().and_then(|v| v.video_codec.clone()),
        pixel_width: video.as_ref().and_then(|v| v.width),
        pixel_height: video.as_ref().and_then(|v| v.height),
    }
}

/// What [`import_referenced`] did with one file inside a root.
#[derive(Debug)]
pub enum RefOutcome {
    /// A new asset, referenced where it is.
    Imported(AssetId),
    /// The bytes were already in the library: the file is now one of that
    /// asset's locations.
    Linked(AssetId),
    /// Not a photo or video.
    Skipped,
}

/// Import the file `abs` (`rel` inside `root`) without copying it: hash it
/// in place, read-only; read its metadata and write its thumbnails into the
/// library exactly as a copy import does; and record it as a location of
/// its asset, a new referenced one or the one that already has its hash.
/// Nothing is written next to the file. A file that changes while it is
/// read is refused ([`Error::ChangedWhileReading`]) and its thumbnails are
/// removed.
pub async fn import_referenced(
    abs: &Path,
    root: &eidetic_db::Root,
    rel: &str,
    repo: &AssetsRepo,
    config: &Paths,
    geocoder: Option<&Geocoder>,
) -> Result<RefOutcome> {
    let Some(Hashed {
        hash,
        mime: mime_type,
        stamp: before,
    }) = hash_in_place(abs)?
    else {
        return Ok(RefOutcome::Skipped);
    };
    let location = eidetic_db::NewLocation {
        root: root.id,
        rel: rel.to_string(),
        size: before.0,
        mtime_ns: before.1,
    };
    let roots = repo.roots();
    let hash_hex = hash.to_string();
    if let Some(id) = repo.find_by_hash(&hash_hex).await? {
        unchanged_since(abs, before)?;
        roots.add_location(id, &location).await?;
        return Ok(RefOutcome::Linked(id));
    }

    let meta = read_metadata(abs, &mime_type, abs);
    let thumbnails_generated =
        make_thumbnails(abs, &hash, &mime_type, &meta, &config.library_dir, abs).await;
    if let Err(e) = unchanged_since(abs, before) {
        for size in [
            crate::thumbnail::ThumbSize::Small,
            crate::thumbnail::ThumbSize::Medium,
        ] {
            let _ = std::fs::remove_file(crate::thumbnail::thumbnail_path(
                &config.library_dir,
                &hash,
                size,
            ));
        }
        return Err(e);
    }

    let original_filename = abs
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "unknown".to_string());
    let asset = new_asset(NewAssetParts {
        hash: hash_hex,
        original_filename,
        storage_path: eidetic_db::roots::join_rel(&root.path, rel),
        file_size: before.0,
        mime_type,
        meta,
        thumbnails_generated,
        geocoder,
    });
    match repo.insert_referenced(asset, &location).await? {
        InsertOutcome::Inserted(id) => {
            debug!(path = %abs.display(), "referenced");
            Ok(RefOutcome::Imported(id))
        }
        // Another import recorded the same bytes first; this file is one of
        // its locations now.
        InsertOutcome::Existing(id) => Ok(RefOutcome::Linked(id)),
    }
}

/// A file hashed where it is.
struct Hashed {
    hash: eidetic_core::Sha256,
    mime: String,
    /// Its size and mtime before it was read.
    stamp: (u64, i64),
}

/// Hash the regular file `abs` in place, read-only, with its type and its
/// size and mtime from before the read; None when it is not a photo or
/// video. A path that is no longer a regular file (a link swapped in since
/// the walk saw it) is not read.
fn hash_in_place(abs: &Path) -> Result<Option<Hashed>> {
    let md = std::fs::symlink_metadata(abs).map_err(|source| Error::Io {
        path: abs.to_path_buf(),
        source,
    })?;
    if !md.file_type().is_file() {
        return Err(Error::ChangedWhileReading(abs.to_path_buf()));
    }
    let stamp = eidetic_core::roots::stamp(&md);
    let mime = match crate::meta::detect_mime(abs)? {
        Some(mime) if is_media(&mime) => mime,
        _ => return Ok(None),
    };
    let hash = hash_file(abs)?;
    Ok(Some(Hashed { hash, mime, stamp }))
}

/// Refuse `abs` when its size or mtime is no longer `before`.
pub(crate) fn unchanged_since(abs: &Path, before: (u64, i64)) -> Result<()> {
    let md = std::fs::symlink_metadata(abs).map_err(|source| Error::Io {
        path: abs.to_path_buf(),
        source,
    })?;
    if eidetic_core::roots::stamp(&md) != before {
        return Err(Error::ChangedWhileReading(abs.to_path_buf()));
    }
    Ok(())
}

/// What [`identify_in_place`] found a file to be.
#[derive(Debug)]
pub(crate) enum Identified {
    /// Its bytes are this asset's; `stamp` is its size and mtime as hashed.
    Known { id: AssetId, stamp: (u64, i64) },
    /// Bytes the library does not hold.
    Unknown,
    /// Not a photo or video.
    Skipped,
}

/// Which asset, if any, holds the bytes of the file `abs`, hashed in place
/// read-only. Nothing is recorded or written; a file that changes while it
/// is read is refused ([`Error::ChangedWhileReading`]).
pub(crate) async fn identify_in_place(abs: &Path, repo: &AssetsRepo) -> Result<Identified> {
    let Some(hashed) = hash_in_place(abs)? else {
        return Ok(Identified::Skipped);
    };
    let found = repo.find_by_hash(&hashed.hash.to_string()).await?;
    unchanged_since(abs, hashed.stamp)?;
    Ok(match found {
        Some(id) => Identified::Known {
            id,
            stamp: hashed.stamp,
        },
        None => Identified::Unknown,
    })
}

/// Photos and videos only — `infer` recognises a great deal more than that,
/// and everything else is somebody else's file.
fn is_media(mime: &str) -> bool {
    mime.starts_with("image/") || mime.starts_with("video/")
}

/// Missing ffmpeg is one situation, not one situation per file: warn once
/// per process, then stay quiet.
fn warn_ffmpeg_missing_once() {
    use std::sync::Once;
    static WARNED: Once = Once::new();
    WARNED.call_once(|| {
        tracing::warn!(
            "ffmpeg/ffprobe not found; videos import without metadata or thumbnails. \
             Install ffmpeg (or set EIDETIC_FFMPEG_PATH / EIDETIC_FFPROBE_PATH) and run \
             `eidetic thumbnail` + `eidetic embed` to backfill."
        );
    });
}

/// What one [`backfill_video_camera`] run did with each listed video.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CameraBackfill {
    /// Probed and stored, with a camera make.
    pub filled: u32,
    /// Probed and stored, but the container names no make.
    pub no_make: u32,
    /// The file is not there (a deleted file, or a library on a drive that
    /// is not mounted): skipped, and listed again next run.
    pub missing: u32,
    /// Referenced in place, and its original cannot be read now (its root
    /// is not available, the file changed since the last rescan, or no file
    /// is known): skipped, and listed again next run.
    pub offline: u32,
    /// ffprobe could not read the file: skipped, and listed again next run.
    pub unreadable: u32,
}

/// Re-probe every video in [`AssetsRepo::fetch_video_camera_backlog`] and
/// store its camera make, model and container tags. It only reads the files,
/// and each video is stored as soon as it is probed, so a run that stops
/// resumes where it left off. A video referenced in place is read where
/// its original is now ([`eidetic_db::RootsRepo::originals`]). `Ok(None)`
/// when ffprobe is not installed; a missing, offline or unreadable file is
/// counted, never an error.
pub async fn backfill_video_camera(repo: &AssetsRepo) -> Result<Option<CameraBackfill>> {
    if crate::video::ffprobe().is_none() {
        return Ok(None);
    }
    let mut counts = CameraBackfill::default();
    let backlog = repo.fetch_video_camera_backlog().await?;
    let ids: Vec<AssetId> = backlog.iter().map(|(id, _)| *id).collect();
    let roots = repo.roots();
    let originals = roots
        .originals(&ids, &roots.snapshot_for(&ids).await?)
        .await?;
    for (id, path) in backlog {
        let path = match originals.get(&id) {
            Some(eidetic_db::Original::Path(p)) => p.clone(),
            Some(eidetic_db::Original::Offline(_)) => {
                counts.offline += 1;
                continue;
            }
            None => path,
        };
        if !path.try_exists().unwrap_or(false) {
            counts.missing += 1;
            continue;
        }
        let probe_path = path.clone();
        let probed = tokio::task::spawn_blocking(move || crate::video::probe(&probe_path))
            .await
            .expect("probe thread panicked");
        let probe = match probed {
            Ok(Some(p)) => p,
            // ffprobe disappeared mid-run: count it with the unreadable.
            Ok(None) => {
                counts.unreadable += 1;
                continue;
            }
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "ffprobe failed; skipped");
                counts.unreadable += 1;
                continue;
            }
        };
        repo.update_video_probe(id, &(&probe).into()).await?;
        if probe.camera_make.is_some() {
            counts.filled += 1;
        } else {
            counts.no_make += 1;
        }
    }
    Ok(Some(counts))
}

pub struct ImportSummary {
    pub imported: u32,
    pub duplicates: u32,
    pub skipped: u32,
    pub failed: Vec<(PathBuf, Error)>,
}

pub async fn import_dir(
    dir: &Path,
    repo: &AssetsRepo,
    config: &Paths,
    geocoder: Option<&Geocoder>,
) -> Result<ImportSummary> {
    if !dir.is_dir() {
        return Err(Error::Io {
            path: dir.to_path_buf(),
            source: std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "path does not exist or is not a directory",
            ),
        });
    }

    info!(dir = %dir.display(), "starting import");

    let mut summary = ImportSummary {
        imported: 0,
        duplicates: 0,
        skipped: 0,
        failed: Vec::new(),
    };

    for entry in WalkDir::new(dir) {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                let path = e.path().unwrap_or(dir).to_path_buf();
                let io_err = e
                    .into_io_error()
                    .unwrap_or_else(|| std::io::Error::other("directory walk error"));
                summary.failed.push((
                    path.clone(),
                    Error::Io {
                        path,
                        source: io_err,
                    },
                ));
                continue;
            }
        };

        if !entry.file_type().is_file() {
            continue;
        }

        match import_file(entry.path(), repo, config, geocoder).await {
            ImportOutcome::Imported(_) => summary.imported += 1,
            ImportOutcome::Duplicate(_) => summary.duplicates += 1,
            ImportOutcome::Skipped => summary.skipped += 1,
            ImportOutcome::Failed(e) => {
                summary.failed.push((entry.path().to_path_buf(), e));
            }
        }
    }

    info!(
        imported = summary.imported,
        duplicates = summary.duplicates,
        skipped = summary.skipped,
        failed = summary.failed.len(),
        "import complete"
    );

    Ok(summary)
}
