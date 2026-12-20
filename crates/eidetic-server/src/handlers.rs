use crate::{AppState, ServerError};
use axum::extract::{Path, Query, State};
use axum::response::Html;
use serde::Deserialize;
use uuid::Uuid;

#[derive(Deserialize)]
pub(crate) struct SearchQuery {
    pub q: Option<String>,
    pub limit: Option<u32>,
}

#[derive(serde::Deserialize)]
pub(crate) struct IndexQuery {
    page: Option<u32>,
}

pub(crate) async fn index(
    State(state): State<AppState>,
    Query(q): Query<IndexQuery>,
) -> Result<Html<String>, ServerError> {
    use crate::views::{GridTile, asset_grid, layout, page_nav, search_form};
    use maud::html;

    const PER_PAGE: u32 = 48;
    let page = q.page.unwrap_or(1).max(1);
    let total = state
        .repo
        .count_assets()
        .await
        .map_err(ServerError::DbFailed)?;
    let pages = ((total as u32).div_ceil(PER_PAGE)).max(1);
    let page = page.min(pages);

    let recent = state
        .repo
        .fetch_recent(PER_PAGE, (page - 1) * PER_PAGE)
        .await
        .map_err(ServerError::DbFailed)?;

    let ids: Vec<_> = recent.iter().map(|r| r.id).collect();
    let offline = offline_among(&state, &ids).await?;
    let tiles: Vec<GridTile> = recent
        .into_iter()
        .map(|r| GridTile {
            offline: offline.contains_key(&r.id),
            id: r.id,
            hash: r.hash,
            alt: r.original_filename,
            score: None,
            mime_type: r.mime_type,
            thumbnails_generated: r.thumbnails_generated,
            file_size: r.file_size,
        })
        .collect();

    let body = html! {
        (search_form(""))
        h2 { "Library (" (total) " assets)" }
        (asset_grid(&tiles))
        (page_nav(page, pages))
    };

    Ok(Html(layout("Home", body).into_string()))
}

pub(crate) async fn search(
    State(state): State<AppState>,
    Query(q): Query<SearchQuery>,
) -> Result<axum::response::Response, ServerError> {
    use crate::views::{GridTile, asset_grid, layout, search_form};
    use axum::http::StatusCode;
    use axum::response::{Html, IntoResponse, Redirect};
    use maud::html;

    let query_text = match q.q.as_deref().map(str::trim) {
        Some(s) if !s.is_empty() => s.to_string(),
        _ => return Ok(Redirect::to("/").into_response()),
    };
    let limit = q.limit.unwrap_or(24).min(60);
    let query_vec = embed_query(&state, &query_text).await?;

    let results = state
        .repo
        .search(
            &query_text,
            &query_vec,
            state.model_id,
            limit,
            &eidetic_db::SearchFilters::default(),
        )
        .await
        .map_err(ServerError::DbFailed)?;

    let ids: Vec<_> = results.iter().map(|r| r.id).collect();
    let offline = offline_among(&state, &ids).await?;
    let tiles: Vec<GridTile> = results
        .into_iter()
        .map(|r| {
            // Search results are always embedded, which means mime is image/*.
            // Use empty string as a safe default if it's somehow None; the
            // grid will fall through to the placeholder branch.
            let mime_type = r.mime_type.unwrap_or_default();
            GridTile {
                id: r.id,
                hash: r.hash,
                alt: query_text.clone(),
                score: Some(r.score),
                mime_type,
                thumbnails_generated: r.thumbnails_generated,
                file_size: r.file_size,
                offline: offline.contains_key(&r.id),
            }
        })
        .collect();

    let body = html! {
        (search_form(&query_text))
        h2 { "Results for " (query_text) " (" (tiles.len()) ")" }
        (asset_grid(&tiles))
    };

    Ok((
        StatusCode::OK,
        Html(layout(&query_text, body).into_string()),
    )
        .into_response())
}

/// `text` embedded by the server's one embedder worker.
pub(crate) async fn embed_query(state: &AppState, text: &str) -> Result<Vec<f32>, ServerError> {
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    state
        .embed_tx
        .send((text.to_string(), reply_tx))
        .await
        .map_err(|_| {
            ServerError::EmbedFailed(eidetic_ml::Error::Inference(
                "embedder worker dropped".into(),
            ))
        })?;
    reply_rx
        .await
        .map_err(|_| {
            ServerError::EmbedFailed(eidetic_ml::Error::Inference(
                "embedder reply dropped".into(),
            ))
        })?
        .map_err(ServerError::EmbedFailed)
}

/// Where to read each of `ids`' originals now: a copy's stored path (no
/// root is probed), else a present location whose file still matches what
/// was hashed, else why it is offline. Ids that do not exist are left out.
pub(crate) async fn originals_of(
    state: &AppState,
    ids: &[eidetic_core::AssetId],
) -> Result<std::collections::HashMap<eidetic_core::AssetId, eidetic_db::Original>, ServerError> {
    let roots = state.repo.roots();
    let snapshot = roots
        .snapshot_for(ids)
        .await
        .map_err(ServerError::DbFailed)?;
    roots
        .originals(ids, &snapshot)
        .await
        .map_err(ServerError::DbFailed)
}

/// Where to read asset `id`'s original now ([`originals_of`]). An offline
/// original is [`ServerError::Offline`].
pub(crate) async fn original(
    state: &AppState,
    id: eidetic_core::AssetId,
) -> Result<std::path::PathBuf, ServerError> {
    match originals_of(state, &[id]).await?.remove(&id) {
        Some(eidetic_db::Original::Path(path)) => Ok(path),
        Some(eidetic_db::Original::Offline(offline)) => {
            Err(ServerError::Offline(offline.to_string()))
        }
        None => Err(ServerError::NotFound(format!("asset {id}"))),
    }
}

/// The referenced assets among `ids` whose originals are offline, judged
/// from the database alone; only their roots are probed.
pub(crate) async fn offline_among(
    state: &AppState,
    ids: &[eidetic_core::AssetId],
) -> Result<std::collections::HashMap<eidetic_core::AssetId, eidetic_db::Offline>, ServerError> {
    let roots = state.repo.roots();
    let snapshot = roots
        .snapshot_for(ids)
        .await
        .map_err(ServerError::DbFailed)?;
    roots
        .offline(ids, &snapshot)
        .await
        .map_err(ServerError::DbFailed)
}

/// Where a video's `<video>` source is, by the codec policy: the original
/// when a browser can play it, the transcoded copy when one exists, else
/// None (the page explains how to make one). None for anything not a video.
pub(crate) fn video_src(detail: &eidetic_db::AssetDetail) -> Option<String> {
    let mime = detail.mime_type.as_deref()?;
    if !mime.starts_with("video/") {
        return None;
    }
    if eidetic_core::playback::is_browser_playable(detail.video_codec.as_deref(), mime) {
        Some(format!("/assets/{}/raw", detail.id))
    } else if detail.playback_path.is_some() {
        Some(format!("/assets/{}/play", detail.id))
    } else {
        None
    }
}

#[derive(serde::Deserialize)]
pub(crate) struct DetailQuery {
    /// Seek offset in seconds — set by person-page deep links into the
    /// moment a face appears. Becomes a media fragment on the video source.
    t: Option<f64>,
}

pub(crate) async fn asset_detail(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    axum::extract::Query(query): axum::extract::Query<DetailQuery>,
) -> Result<Html<String>, ServerError> {
    use crate::views::{DetailView, detail_page, layout};
    use eidetic_core::AssetId;
    use maud::html;

    let asset_id = AssetId::from(id);
    let detail = state
        .repo
        .fetch_by_id(asset_id)
        .await
        .map_err(ServerError::DbFailed)?
        .ok_or_else(|| ServerError::NotFound(format!("asset {id}")))?;

    // Media fragment: browsers start playback at the offset natively.
    let video_src =
        video_src(&detail).map(
            |base| match query.t.filter(|t| t.is_finite() && *t >= 0.0) {
                Some(t) => format!("{base}#t={t:.1}"),
                None => base,
            },
        );

    let view = DetailView {
        id: detail.id,
        hash: detail.hash,
        original_filename: detail.original_filename.clone(),
        mime_type: detail.mime_type,
        video_src,
        video_codec: detail.video_codec,
        file_size: detail.file_size,
        imported_at: detail.imported_at,
        date_taken: detail.date_taken,
        latitude: detail.latitude,
        longitude: detail.longitude,
        camera_make: detail.camera_make,
        camera_model: detail.camera_model,
        lens_model: detail.lens_model,
        focal_length: detail.focal_length,
        focal_length_35mm: detail.focal_length_35mm,
        aperture: detail.aperture,
        shutter: detail.shutter,
        iso: detail.iso,
        altitude: detail.altitude,
        country_name: detail.country_name,
        admin1: detail.admin1,
        place: detail.place,
        place_distance_m: detail.place_distance_m,
        thumbnails_generated: detail.thumbnails_generated,
    };

    let people: Vec<crate::views::PersonChip> = state
        .faces
        .fetch_faces_for_asset(asset_id)
        .await
        .map_err(ServerError::DbFailed)?
        .into_iter()
        .map(|f| crate::views::PersonChip {
            face_id: f.face_id,
            person_id: f.person_id,
            name: f.person_name,
        })
        .collect();

    // The rule `/raw` follows, file check included, so the notice and the
    // player agree.
    let original = originals_of(&state, &[asset_id]).await?.remove(&asset_id);
    let title = detail.original_filename;
    let body = html! {
        @if let Some(eidetic_db::Original::Offline(offline)) = &original {
            (offline_notice(offline))
        }
        (detail_page(&view, &people))
    };
    Ok(Html(layout(&title, body).into_string()))
}

/// What a page shows in place of an original that cannot be opened now.
pub(crate) fn offline_notice(offline: &eidetic_db::Offline) -> maud::Markup {
    maud::html! {
        p class="offline-notice" {
            "The original cannot be opened now (" (offline.to_string()) "). Thumbnails and \
             metadata are kept."
        }
    }
}

pub(crate) async fn asset_raw(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    req: axum::extract::Request,
) -> Result<axum::response::Response, ServerError> {
    use axum::http::header;
    use eidetic_core::AssetId;
    use tower::ServiceExt;
    use tower_http::services::ServeFile;

    let asset_id = AssetId::from(id);
    let detail = state
        .repo
        .fetch_by_id(asset_id)
        .await
        .map_err(ServerError::DbFailed)?
        .ok_or_else(|| ServerError::NotFound(format!("asset {id}")))?;

    // ServeFile handles Range requests (206/416, Content-Range,
    // Accept-Ranges) — required for <video> seeking; Safari refuses to play
    // without it. The stored mime beats extension guessing, so pass it
    // explicitly.
    let mime: mime::Mime = detail
        .mime_type
        .as_deref()
        .and_then(|m| m.parse().ok())
        .unwrap_or(mime::APPLICATION_OCTET_STREAM);

    let path = original(&state, asset_id).await?;
    let response = match ServeFile::new_with_mime(&path, &mime).oneshot(req).await {
        Ok(response) => response,
        // ServeFile's error type is Infallible: I/O problems come back as
        // error *responses* (404 for a missing file), not as Err.
        Err(infallible) => match infallible {},
    };
    let mut response = response.map(axum::body::Body::new);

    // Backslash-escape any quotes in the filename for the legacy
    // Content-Disposition form. Personal use; the cleaner RFC 6266
    // filename* with UTF-8 encoding can come later.
    let safe_filename = detail.original_filename.replace('"', "\\\"");
    let disposition = format!("inline; filename=\"{safe_filename}\"");
    if let Ok(value) = disposition.parse() {
        response
            .headers_mut()
            .insert(header::CONTENT_DISPOSITION, value);
    }

    Ok(response)
}

pub(crate) async fn persons_index(
    State(state): State<AppState>,
) -> Result<Html<String>, ServerError> {
    use crate::views::{PersonTile, layout, persons_page};

    let persons = state
        .faces
        .list_persons()
        .await
        .map_err(ServerError::DbFailed)?;

    let tiles: Vec<PersonTile> = persons
        .into_iter()
        // list_persons only returns people with faces, so cover_face is
        // always present; a raced-away person is simply skipped.
        .filter_map(|p| {
            p.cover_face.map(|cover| PersonTile {
                id: p.id,
                cover_face: cover,
                name: p.name,
                face_count: p.face_count,
            })
        })
        .collect();

    Ok(Html(layout("People", persons_page(&tiles)).into_string()))
}

pub(crate) async fn person_detail(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Html<String>, ServerError> {
    use crate::views::{FaceCrop, layout, person_page};
    use eidetic_core::PersonId;

    let person_id = PersonId::from(id);
    let person = state
        .faces
        .fetch_person(person_id)
        .await
        .map_err(ServerError::DbFailed)?
        .ok_or_else(|| ServerError::NotFound(format!("person {id}")))?;

    let crops: Vec<FaceCrop> = state
        .faces
        .fetch_faces_for_person(person_id)
        .await
        .map_err(ServerError::DbFailed)?
        .into_iter()
        .map(|f| FaceCrop {
            face_id: f.face_id,
            asset_id: f.asset_id,
            ts_secs: f.ts_secs,
        })
        .collect();

    let title = person.name.clone().unwrap_or_else(|| "(unnamed)".into());
    Ok(Html(
        layout(&title, person_page(&person, &crops)).into_string(),
    ))
}

pub(crate) async fn face_crop(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<axum::response::Response, ServerError> {
    use eidetic_core::FaceId;

    let face_id = FaceId::from(id);
    let cache_dir = state.library_dir.join(".faces");
    let cache_path = cache_dir.join(format!("{face_id}.jpg"));

    // Serve the cached crop if a previous request already rendered it.
    // Crops are 112x112 JPEGs, small enough to read whole.
    if let Ok(bytes) = tokio::fs::read(&cache_path).await {
        return Ok(jpeg_crop_response(bytes));
    }

    let face = state
        .faces
        .fetch_face(face_id)
        .await
        .map_err(ServerError::DbFailed)?
        .ok_or_else(|| ServerError::NotFound(format!("face {id}")))?;
    let face = eidetic_db::PersonFace {
        storage_path: original(&state, face.asset_id).await?,
        ..face
    };

    // Decode + align is CPU-bound (the original can be a 50 MP photo), so it
    // must not run on the async worker threads.
    let bytes = tokio::task::spawn_blocking(move || render_face_crop(&face))
        .await
        .map_err(|e| ServerError::CropFailed(format!("crop thread panicked: {e}")))??;

    // Cache on disk: write to a temp name, then rename, so a concurrent
    // request can never read a half-written file.
    //
    // The temp name must be unique per *request*, not per process: two
    // concurrent cold requests for the same face would otherwise pick the
    // same path, and the second writer would keep writing into the inode the
    // first one had already renamed into place — publishing a truncated JPEG
    // that the read-first cache then serves forever.
    tokio::fs::create_dir_all(&cache_dir)
        .await
        .map_err(ServerError::Io)?;
    let tmp_path = cache_dir.join(format!("{face_id}.jpg.tmp-{}", Uuid::new_v4()));
    if tokio::fs::write(&tmp_path, &bytes).await.is_ok() {
        let _ = tokio::fs::rename(&tmp_path, &cache_path).await;
    }

    Ok(jpeg_crop_response(bytes))
}

fn jpeg_crop_response(bytes: Vec<u8>) -> axum::response::Response {
    use axum::http::{StatusCode, header};

    axum::response::Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "image/jpeg")
        .header(header::CACHE_CONTROL, "public, max-age=31536000, immutable")
        .body(axum::body::Body::from(bytes))
        .expect("static headers should build")
}

/// Decode the original image, align the face to 112x112, JPEG-encode it.
///
/// Runs on a blocking thread. When the stored landmarks are degenerate
/// (`align_face` returns `None`), falls back to a plain bbox crop resized to
/// the same 112x112 so the tile still shows *something*.
fn render_face_crop(face: &eidetic_db::PersonFace) -> Result<Vec<u8>, ServerError> {
    // A video face's coordinates are in the frame it was detected in, so
    // re-extract exactly that frame; photo faces decode the original.
    let img = match face.ts_secs {
        Some(ts) => eidetic_ingest::video::extract_frame(
            &face.storage_path,
            ts,
            eidetic_ingest::video::sdr_filter(&face.storage_path),
        )
        .map_err(|e| ServerError::CropFailed(format!("{}: {e}", face.storage_path.display())))?
        .ok_or_else(|| {
            ServerError::CropFailed("ffmpeg is required to crop faces out of videos".to_string())
        })?,
        None => eidetic_ml::image_io::load_oriented_image(&face.storage_path).map_err(|e| {
            ServerError::CropFailed(format!("{}: {e}", face.storage_path.display()))
        })?,
    };

    let landmarks = eidetic_ml::Landmarks::from_template_order(face.landmarks);
    let crop = eidetic_ml::face::align_face(&img, &landmarks)
        .unwrap_or_else(|| bbox_fallback_crop(&img, face.bbox));

    let mut bytes = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut std::io::Cursor::new(&mut bytes), 85)
        .encode_image(&crop)
        .map_err(|e| ServerError::CropFailed(format!("jpeg encode: {e}")))?;
    Ok(bytes)
}

/// Crop the detector's bbox (clamped to image bounds) and resize to 112x112.
/// Only used when the landmarks can't drive a similarity transform.
fn bbox_fallback_crop(
    img: &image::DynamicImage,
    (x, y, w, h): (f32, f32, f32, f32),
) -> image::RgbImage {
    let (iw, ih) = (img.width(), img.height());
    let x0 = (x.max(0.0) as u32).min(iw.saturating_sub(1));
    let y0 = (y.max(0.0) as u32).min(ih.saturating_sub(1));
    let cw = (w.max(1.0) as u32).min(iw - x0).max(1);
    let ch = (h.max(1.0) as u32).min(ih - y0).max(1);
    let cropped = img.crop_imm(x0, y0, cw, ch).to_rgb8();
    image::imageops::resize(
        &cropped,
        eidetic_ml::face::ALIGNED_SIZE,
        eidetic_ml::face::ALIGNED_SIZE,
        image::imageops::FilterType::Triangle,
    )
}

/// Serve the browser-playable transcode copy (goals-v0.5.md #1). Always MP4;
/// ServeFile supplies the Range semantics `<video>` seeking needs. 404 when
/// no copy has been generated (`eidetic transcode` makes them).
pub(crate) async fn asset_play(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    req: axum::extract::Request,
) -> Result<axum::response::Response, ServerError> {
    use eidetic_core::AssetId;
    use tower::ServiceExt;
    use tower_http::services::ServeFile;

    let detail = state
        .repo
        .fetch_by_id(AssetId::from(id))
        .await
        .map_err(ServerError::DbFailed)?
        .ok_or_else(|| ServerError::NotFound(format!("asset {id}")))?;
    let playback = detail
        .playback_path
        .ok_or_else(|| ServerError::NotFound(format!("no playback copy for asset {id}")))?;

    let response = match ServeFile::new_with_mime(&playback, &mime::APPLICATION_OCTET_STREAM)
        .oneshot(req)
        .await
    {
        Ok(response) => response,
        Err(infallible) => match infallible {},
    };
    let mut response = response.map(axum::body::Body::new);
    response.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("video/mp4"),
    );
    Ok(response)
}

pub(crate) async fn thumb(
    State(state): State<AppState>,
    Path((size, hash)): Path<(String, String)>,
) -> Result<axum::response::Response, ServerError> {
    use axum::body::Body;
    use axum::http::{StatusCode, header};
    use axum::response::Response;
    use tokio_util::io::ReaderStream;

    use eidetic_ingest::thumbnail::{ThumbSize, thumbnail_path};

    // Validate size letter.
    let thumb_size = match size.as_str() {
        "s" => ThumbSize::Small,
        "m" => ThumbSize::Medium,
        _ => return Err(ServerError::NotFound(format!("thumbnail size {size:?}"))),
    };
    // Validate hash shape: 64 lowercase hex chars only.
    let digest = eidetic_core::Sha256::from_hex(&hash)
        .filter(|_| !hash.bytes().any(|b| b.is_ascii_uppercase()))
        .ok_or_else(|| ServerError::NotFound(format!("hash {hash:?}")))?;

    let path = thumbnail_path(&state.library_dir, &digest, thumb_size);

    let file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(ServerError::NotFound(format!("thumbnail {size}/{hash}")));
        }
        Err(e) => return Err(ServerError::Io(e)),
    };

    let stream = ReaderStream::new(file);
    let body = Body::from_stream(stream);

    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "image/jpeg")
        .header(header::CACHE_CONTROL, "public, max-age=31536000, immutable")
        .body(body)
        .expect("static headers should build"))
}

#[cfg(test)]
mod tests {
    use super::bbox_fallback_crop;
    use eidetic_ml::Landmarks;

    #[test]
    fn landmarks_reconstruction_inverts_template_order() {
        let original = Landmarks {
            right_eye: (1.0, 2.0),
            left_eye: (3.0, 4.0),
            nose: (5.0, 6.0),
            right_mouth: (7.0, 8.0),
            left_mouth: (9.0, 10.0),
        };
        let rebuilt = Landmarks::from_template_order(original.as_template_order());
        assert_eq!(rebuilt, original);
    }

    /// The full write path: `as_template_order()` goes into the DB columns,
    /// `fetch_face` reads them back, and the reconstruction must land on the
    /// original anatomical fields. Guards against a silent eye/mouth swap,
    /// which a similarity transform cannot represent — crops would come out
    /// scale-collapsed with no error anywhere.
    #[tokio::test]
    async fn landmarks_round_trip_through_the_database() {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let config = eidetic_core::Config {
            database_path: tmp.path().join("eidetic.db"),
            paths: eidetic_core::Paths {
                library_dir: tmp.path().join("library"),
                models_cache: tmp.path().join("models"),
                cache_dir: tmp.path().join("cache"),
            },
        };
        let pool = eidetic_db::connect(&config).await.expect("connect");
        let assets = eidetic_db::AssetsRepo::new(pool.clone());
        let faces = eidetic_db::FacesRepo::new(pool);

        let asset_id = match assets
            .insert_asset(eidetic_db::NewAsset {
                hash: "ab".repeat(32),
                original_filename: "img.jpg".into(),
                storage_path: std::path::PathBuf::from("/lib/img.jpg"),
                file_size: 4096,
                mime_type: Some("image/jpeg".into()),
                date_taken: None,
                latitude: None,
                longitude: None,
                camera_make: None,
                camera_model: None,
                lens_make: None,
                lens_model: None,
                focal_length: None,
                focal_length_35mm: None,
                aperture: None,
                shutter: None,
                iso: None,
                orientation: None,
                altitude: None,
                gps_direction: None,
                exif_raw: None,
                country_code: None,
                country_name: None,
                admin1: None,
                place: None,
                place_distance_m: None,
                thumbnails_generated: false,
                duration_secs: None,
                video_codec: None,
                pixel_width: None,
                pixel_height: None,
            })
            .await
            .expect("insert")
        {
            eidetic_db::InsertOutcome::Inserted(id) | eidetic_db::InsertOutcome::Existing(id) => id,
        };

        // Asymmetric values so any slot swap is caught.
        let original = Landmarks {
            right_eye: (101.0, 51.0),
            left_eye: (149.5, 52.5),
            nose: (125.0, 80.25),
            right_mouth: (106.75, 110.0),
            left_mouth: (144.0, 111.5),
        };

        let ids = faces
            .record_detection(
                asset_id,
                &[eidetic_db::NewFace {
                    asset_id,
                    bbox: (90.0, 30.0, 80.0, 100.0),
                    // Exactly what the CLI face-scan write site stores.
                    landmarks: original.as_template_order(),
                    score: 0.9,
                    embedding: vec![1.0, 0.0],
                    ts_secs: None,
                }],
                "yunet-2023mar",
                "auraface-v1",
            )
            .await
            .expect("record");

        let stored = faces
            .fetch_face(ids[0])
            .await
            .expect("fetch")
            .expect("exists");
        let rebuilt = Landmarks::from_template_order(stored.landmarks);
        assert_eq!(
            rebuilt, original,
            "Landmarks -> DB -> Landmarks must be the identity"
        );
    }

    #[test]
    fn bbox_fallback_clamps_out_of_bounds_boxes() {
        let img = image::DynamicImage::new_rgb8(100, 80);
        // Box hangs off every edge; must still produce a 112x112 crop.
        let crop = bbox_fallback_crop(&img, (-20.0, -10.0, 500.0, 400.0));
        assert_eq!(crop.width(), 112);
        assert_eq!(crop.height(), 112);

        // Degenerate box collapses to at least one pixel.
        let crop = bbox_fallback_crop(&img, (99.5, 79.5, 0.0, 0.0));
        assert_eq!(crop.width(), 112);
        assert_eq!(crop.height(), 112);
    }
}
