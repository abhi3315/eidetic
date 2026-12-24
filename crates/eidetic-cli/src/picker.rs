//! The reel page's view of a project file (`eidetic serve --reel`): what
//! the server shows of it, the exact swap it saves and the preview it
//! renders, all through the reel code `reel edit` runs. The server hands
//! these hooks the file's bytes; only the hooks write, and only to the one
//! project path, fixed here at startup, and to the preview render beside
//! the `output` the project names when it is rendered.

use crate::project::{self, EditOp, ReelProject};
use crate::reel;
use eidetic_core::Config;
use eidetic_server::{ReelError, ReelHooks, ReelView, RenderDone, SlotView, SwapDone, SwapRequest};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The hooks that let the server's reel page show, edit and render the
/// project at `path` (absolute) with the library `config` names.
pub fn hooks(path: PathBuf, config: Config) -> ReelHooks {
    let path = Arc::new(path);
    let config = Arc::new(config);
    let view = {
        let path = Arc::clone(&path);
        Arc::new(move |bytes: &[u8]| {
            ReelProject::parse(&path, bytes)
                .map(|p| view(&p))
                .map_err(|e| format!("{e:#}"))
        })
    };
    let swap = {
        let (path, config) = (Arc::clone(&path), Arc::clone(&config));
        Arc::new(move |bytes: Vec<u8>, req: SwapRequest| {
            let (path, config) = (Arc::clone(&path), Arc::clone(&config));
            Box::pin(async move { swap(&path, &config, bytes, req).await })
                as eidetic_server::BoxFuture<_>
        })
    };
    let render = Arc::new(move |bytes: Vec<u8>| {
        let (path, config) = (Arc::clone(&path), Arc::clone(&config));
        Box::pin(async move {
            render(&path, &config, &bytes)
                .await
                .map_err(|e| format!("{e:#}"))
        }) as eidetic_server::BoxFuture<_>
    });
    ReelHooks { view, swap, render }
}

/// What the page shows of `proj`.
fn view(proj: &ReelProject) -> ReelView {
    let slots = proj
        .slots
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let n = i + 1;
            let reel_at = reel::total_secs(&proj.slots[..i]);
            SlotView {
                asset: s.asset,
                filename: s.filename.clone(),
                video: s.kind == reel::SlotKind::Video,
                start: s.start,
                duration: s.duration,
                rotate: s.rotate,
                pinned: s.pinned,
                effect: proj
                    .effects
                    .iter()
                    .find(|u| (u.first..=u.last).contains(&n))
                    .map(|u| u.effect.kind().to_string()),
                reel_at,
                music_at: proj.audio.as_ref().map(|_| proj.audio_start + reel_at),
                moment: reel::MomentRef::of_slot(s).at,
            }
        })
        .collect();
    ReelView {
        prompt: proj.prompt.clone(),
        scope: proj.scope.to_string(),
        filters: proj.scope.filters(None, None),
        audio: proj
            .audio
            .as_ref()
            .and_then(|a| a.file_name())
            .map(|n| n.to_string_lossy().into_owned()),
        slots,
    }
}

/// `reel edit --dry-run --swap N <asset>@<start>` (or `@<start>`, a slip,
/// without an asset) on the project `bytes` hold, saved to `path` unless
/// the file there no longer holds those bytes.
async fn swap(
    path: &Path,
    config: &Config,
    bytes: Vec<u8>,
    req: SwapRequest,
) -> Result<SwapDone, ReelError> {
    let refused = |e: anyhow::Error| ReelError::Refused(format!("{e:#}"));
    let mut proj = ReelProject::parse_adopted(path, &bytes).map_err(refused)?;
    let op = EditOp::Swap {
        slot: req.slot,
        query: None,
        asset: req.asset.map(|a| a.to_string()),
        start: req.start,
    };
    let embed = project::siglip(config.paths.models_cache.clone());
    let notes = project::edit_for_save(&mut proj, &[op], config, &embed)
        .await
        .map_err(refused)?;
    let line = match proj.slots.get(req.slot.wrapping_sub(1)) {
        Some(s) => format!("slot {}: {}", req.slot, s.describe()),
        None => format!("slot {}", req.slot),
    };
    let path = path.to_path_buf();
    let saved = tokio::task::spawn_blocking(move || {
        let now = project::read_bounded(&path, project::MAX_PROJECT_BYTES, "reel project file")
            .map_err(refused)?;
        if now != bytes {
            return Err(ReelError::Stale(format!(
                "{} changed on disk while the swap ran; nothing was saved. Reload the page.",
                path.display()
            )));
        }
        proj.save(&path).map_err(refused)
    })
    .await
    .map_err(|e| ReelError::Refused(format!("the save stopped unexpectedly: {e}")))??;
    Ok(SwapDone { notes, line, saved })
}

/// The half-resolution preview the MCP `render` tool writes with
/// `preview: true` for the project `bytes` hold, beside its output
/// (`reel.mp4` → `reel.preview.mp4`), tagged with the project's id. A project with no id is refused: a preview
/// tagged with an id the file does not record would not count as its own.
async fn render(path: &Path, config: &Config, bytes: &[u8]) -> anyhow::Result<RenderDone> {
    let mut proj = ReelProject::parse(path, bytes)?;
    anyhow::ensure!(
        proj.id.is_some(),
        "{p} has no project id yet (it was planned before Eidetic tracked its renders), so \
         nothing was rendered. Save a swap on this page, which records one, or run `eidetic \
         reel edit {p} --dry-run`, then render again",
        p = path.display()
    );
    proj.output = std::path::absolute(&proj.output).unwrap_or_else(|_| proj.output.clone());
    reel::Engine::Auto
        .resolve(&proj.effects)?
        .check_installed(&config.paths.cache_dir)?;
    let target = proj.render_target(true);
    let repo = eidetic_db::AssetsRepo::new(eidetic_db::connect(config).await?);
    let notes =
        project::render_project(&proj, &target, &config.paths, &repo, reel::Engine::Auto).await?;
    Ok(RenderDone {
        path: target.path,
        notes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::tests::{
        Clip, clip, clips, config, cut, photo_of, real_tempdir, turned_video,
    };
    use crate::reel::Slot;
    use eidetic_core::AssetId;
    use std::collections::BTreeMap;

    /// A library holding OLD.MOV (20 s), IMG_2201.MOV (10 s) and the photo
    /// still.png, and a project of four slots saved at `trip.eidetic.json`
    /// with its output beside it: OLD.MOV from 1 s for 4 s, the photo
    /// pinned, the photo, and OLD.MOV again for 4 s.
    struct Library {
        _guard: tempfile::TempDir,
        root: PathBuf,
        config: Config,
        ids: Vec<AssetId>,
        project: PathBuf,
    }

    async fn library() -> Library {
        let (guard, root) = real_tempdir();
        let config = config(&root);
        let ids = clips(
            &config,
            &[
                clip("0dd", "a/OLD.MOV", 20.0),
                clip("a1b2c3d4", "b/IMG_2201.MOV", 10.0),
                Clip {
                    video: false,
                    ..clip("0a", "c/still.png", 0.0)
                },
            ],
        )
        .await;
        let still = config.paths.library_dir.join("c/still.png");
        std::fs::create_dir_all(still.parent().unwrap()).unwrap();
        image::RgbImage::from_fn(96, 64, |x, y| image::Rgb([x as u8 * 2, y as u8 * 3, 120]))
            .save(&still)
            .unwrap();
        let photo = || Slot {
            source: still.clone(),
            ..photo_of(ids[2])
        };
        let mut p = cut(vec![
            turned_video(ids[0], 4.0),
            Slot {
                pinned: true,
                ..photo()
            },
            photo(),
            turned_video(ids[0], 4.0),
        ]);
        p.output = root.join("trip.mp4");
        let project = root.join("trip.eidetic.json");
        p.save(&project).unwrap();
        Library {
            _guard: guard,
            root,
            config,
            ids,
            project,
        }
    }

    fn request(slot: usize, asset: Option<AssetId>, start: Option<f64>) -> SwapRequest {
        SwapRequest { slot, asset, start }
    }

    /// Every file under `root` but the library database and the cache, with
    /// its bytes.
    fn tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut files = BTreeMap::new();
        let mut dirs = vec![root.to_path_buf()];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                if name.starts_with("eidetic.db") || path == root.join("cache") {
                    continue;
                }
                if path.is_dir() {
                    dirs.push(path);
                } else {
                    files.insert(path.clone(), std::fs::read(&path).unwrap());
                }
            }
        }
        files
    }

    /// What `reel edit --dry-run --swap 4 IMG_2201@2.5` saves to `path`,
    /// short of printing and rendering.
    async fn reel_edit_swap(config: &Config, path: &Path) {
        let op = project::cli_swap(4, "IMG_2201@2.5", config).await.unwrap();
        let mut proj = ReelProject::load(path).unwrap();
        let embed = project::siglip(config.paths.models_cache.clone());
        project::edit_for_save(&mut proj, &[op], config, &embed)
            .await
            .unwrap();
        proj.save(path).unwrap();
    }

    fn without_modified(path: &Path) -> serde_json::Value {
        let mut v: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        v.as_object_mut().unwrap().remove("modified");
        v
    }

    /// The page's swap saves exactly what `reel edit --dry-run --swap 4
    /// IMG_2201@2.5` saves.
    #[tokio::test]
    async fn the_pages_swap_saves_what_reel_edit_saves() {
        let lib = library().await;
        let (a, b) = (
            lib.root.join("a.eidetic.json"),
            lib.root.join("b.eidetic.json"),
        );
        std::fs::copy(&lib.project, &a).unwrap();
        std::fs::copy(&lib.project, &b).unwrap();

        let hooks = hooks(a.clone(), lib.config.clone());
        let done = (hooks.swap)(
            std::fs::read(&a).unwrap(),
            request(4, Some(lib.ids[1]), Some(2.5)),
        )
        .await
        .unwrap();
        assert!(
            done.line.starts_with(&format!(
                "slot 4: IMG_2201.MOV (asset {}) [from 0:02.5, 4.0s]",
                lib.ids[1]
            )),
            "{}",
            done.line
        );
        assert_eq!(done.saved, std::fs::read(&a).unwrap(), "what was written");

        reel_edit_swap(&lib.config, &b).await;
        assert_eq!(without_modified(&a), without_modified(&b));
        let saved = ReelProject::load(&a).unwrap();
        assert_eq!(saved.slots[3].asset, lib.ids[1]);
        assert_eq!((saved.slots[3].start, saved.slots[3].duration), (2.5, 4.0));
    }

    /// One HTTP/1.1 request to the server at `addr`; a form is posted as the
    /// page's script posts it, with the Origin of the page. Returns the
    /// status, the response head and the body.
    async fn http(
        addr: std::net::SocketAddr,
        method: &str,
        path: &str,
        form: Option<&str>,
    ) -> (u16, String, String) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
        if let Some(body) = form {
            req.push_str(&format!(
                "Origin: http://{addr}\r\nContent-Type: application/x-www-form-urlencoded\r\n\
                 Content-Length: {}\r\n",
                body.len()
            ));
        }
        req.push_str("\r\n");
        req.push_str(form.unwrap_or(""));
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut out = Vec::new();
        stream.read_to_end(&mut out).await.unwrap();
        let out = String::from_utf8_lossy(&out).into_owned();
        let (head, body) = out.split_once("\r\n\r\n").expect("a full response");
        let status = head.split(' ').nth(1).unwrap().parse().unwrap();
        (status, head.to_string(), body.to_string())
    }

    /// The version token a page carries.
    fn page_version(html: &str) -> String {
        let at = html
            .find("data-version=\"")
            .expect("the page has a version")
            + 14;
        html[at..at + 64].to_string()
    }

    /// Through the server the page talks to, over HTTP: a refused POST
    /// answers with the edit's refusal and leaves the file byte-identical,
    /// and an exact swap saves what `reel edit --dry-run --swap 4
    /// IMG_2201@2.5` saves.
    #[tokio::test]
    async fn a_post_from_the_page_saves_what_reel_edit_saves() {
        let lib = library().await;
        let b = lib.root.join("b.eidetic.json");
        std::fs::copy(&lib.project, &b).unwrap();
        let pool = eidetic_db::connect(&lib.config).await.unwrap();
        let router = eidetic_server::test_router_with_reel(
            eidetic_db::AssetsRepo::new(pool.clone()),
            eidetic_db::FacesRepo::new(pool),
            lib.config.paths.library_dir.clone(),
            "",
            eidetic_server::ReelDeps {
                project: lib.project.clone(),
                hooks: hooks(lib.project.clone(), lib.config.clone()),
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(eidetic_server::serve_test_router(listener, router));

        let (status, _, page) = http(addr, "GET", "/reel", None).await;
        assert_eq!(status, 200, "{page}");
        // The fixture's slots were saved without filenames: the page names
        // them from the library.
        assert!(page.contains("4. OLD.MOV"), "{page}");
        let version = page_version(&page);

        let before = std::fs::read(&lib.project).unwrap();
        for (slot, form, want) in [
            (
                4,
                format!("version={version}&asset={}&start=7", lib.ids[1]),
                "swap 4: in-point 7 s plus slot 4's 4.0 s runs past the end of IMG_2201.MOV \
                 (10.0 s); the latest in-point is 6.0 s",
            ),
            (
                2,
                format!("version={version}&asset={}", lib.ids[1]),
                "slot 2 is pinned; unpin it first if you really want to swap it",
            ),
        ] {
            let path = format!("/reel/slots/{slot}/swap");
            let (status, _, body) = http(addr, "POST", &path, Some(&form)).await;
            assert_eq!((status, body.as_str()), (422, want));
            assert_eq!(std::fs::read(&lib.project).unwrap(), before, "{slot}");
        }

        let form = format!("version={version}&asset={}&start=2.5", lib.ids[1]);
        let (status, head, body) = http(addr, "POST", "/reel/slots/4/swap", Some(&form)).await;
        assert_eq!(status, 200, "{body}");
        assert!(
            body.starts_with(&format!(
                "Saved. slot 4: IMG_2201.MOV (asset {}) [from 0:02.5, 4.0s]",
                lib.ids[1]
            )),
            "{body}"
        );
        // The reply carries the saved file's version, which a fresh page
        // carries too.
        let (_, _, page) = http(addr, "GET", "/reel", None).await;
        let saved = page_version(&page);
        assert_ne!(saved, version);
        assert!(
            head.to_ascii_lowercase()
                .contains(&format!("x-project-version: {saved}")),
            "{head}"
        );
        // The page that loaded before the save is now stale.
        let (status, _, _) = http(addr, "POST", "/reel/slots/1/swap", Some(&form)).await;
        assert_eq!(status, 409);
        server.abort();

        reel_edit_swap(&lib.config, &b).await;
        assert_eq!(without_modified(&lib.project), without_modified(&b));
    }

    /// A photo slot whose project names a copy since dropped for its
    /// original in a root (`eidetic relink --drop-copies`), with no
    /// thumbnail to show, gets its frame from the original; with that root
    /// unplugged the frame is offline (503), as `/raw` would be.
    #[tokio::test]
    async fn a_frame_of_a_dropped_copy_reads_its_original() {
        let (_guard, root) = real_tempdir();
        let config = config(&root);
        let photo = root.join("incoming/a.jpg");
        std::fs::create_dir_all(photo.parent().unwrap()).unwrap();
        image::RgbImage::from_fn(96, 64, |x, y| image::Rgb([x as u8 * 2, y as u8 * 3, 90]))
            .save(&photo)
            .unwrap();
        let pool = eidetic_db::connect(&config).await.unwrap();
        let repo = eidetic_db::AssetsRepo::new(pool.clone());
        eidetic_ingest::import_dir(photo.parent().unwrap(), &repo, &config.paths, None)
            .await
            .unwrap();
        let hash = eidetic_ingest::hash_file(&photo).unwrap();
        let id = repo.find_by_hash(&hash.to_string()).await.unwrap().unwrap();
        let copy = repo.fetch_by_id(id).await.unwrap().unwrap().storage_path;

        let originals = root.join("originals");
        std::fs::create_dir_all(&originals).unwrap();
        std::fs::copy(&photo, originals.join("a.jpg")).unwrap();
        let target = eidetic_ingest::relink_target(&originals, &config, &repo.roots())
            .await
            .unwrap();
        eidetic_ingest::relink(&target, &repo).await.unwrap();
        let dropped =
            eidetic_ingest::drop_copies(&target, &repo, &config.paths.library_dir, false, |_| {
                std::ops::ControlFlow::Continue(())
            })
            .await
            .unwrap();
        assert_eq!(dropped.dropped, 1);
        assert!(!copy.exists());
        std::fs::remove_file(eidetic_ingest::thumbnail::thumbnail_path(
            &config.paths.library_dir,
            &hash,
            eidetic_ingest::thumbnail::ThumbSize::Medium,
        ))
        .unwrap();

        let mut p = cut(vec![Slot {
            source: copy.clone(),
            ..photo_of(id)
        }]);
        p.output = root.join("trip.mp4");
        let project = root.join("trip.eidetic.json");
        p.save(&project).unwrap();
        let router = eidetic_server::test_router_with_reel(
            repo,
            eidetic_db::FacesRepo::new(pool),
            config.paths.library_dir.clone(),
            "",
            eidetic_server::ReelDeps {
                project: project.clone(),
                hooks: hooks(project, config.clone()),
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(eidetic_server::serve_test_router(listener, router));

        let (status, _, page) = http(addr, "GET", "/reel", None).await;
        assert_eq!(status, 200, "{page}");
        let at = page
            .find("/reel/slots/1/frame?")
            .expect("the page shows slot 1");
        let url = &page[at..at + page[at..].find('"').unwrap()];
        let (status, head, body) = http(addr, "GET", &url.replace("&amp;", "&"), None).await;
        assert_eq!(status, 200, "{body}");
        assert!(
            head.to_ascii_lowercase()
                .contains("content-type: image/jpeg"),
            "{head}"
        );

        std::fs::rename(&originals, root.join("unplugged")).unwrap();
        let (status, _, body) = http(addr, "GET", &url.replace("&amp;", "&"), None).await;
        assert_eq!(status, 503, "{body}");
        assert!(body.starts_with("offline:"), "{body}");
        server.abort();
    }

    /// A project planned before ids existed gets no preview, and nothing
    /// is written for it.
    #[tokio::test]
    async fn a_preview_of_a_project_without_an_id_is_refused() {
        let lib = library().await;
        let mut v: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&lib.project).unwrap()).unwrap();
        v.as_object_mut().unwrap().remove("id");
        std::fs::write(&lib.project, serde_json::to_vec(&v).unwrap()).unwrap();
        let before = tree(&lib.root);
        let hooks = hooks(lib.project.clone(), lib.config.clone());
        let err = (hooks.render)(std::fs::read(&lib.project).unwrap())
            .await
            .unwrap_err();
        assert!(err.contains("has no project id yet"), "{err}");
        assert!(err.contains("--dry-run"), "{err}");
        assert_eq!(tree(&lib.root), before);
    }

    /// A swap the edit refuses saves nothing, and says why as `reel edit`
    /// would.
    #[tokio::test]
    async fn refused_swaps_leave_the_file_byte_identical() {
        let lib = library().await;
        let hooks = hooks(lib.project.clone(), lib.config.clone());
        let before = std::fs::read(&lib.project).unwrap();
        for (req, want) in [
            (
                request(4, Some(lib.ids[1]), Some(7.0)),
                "swap 4: in-point 7 s plus slot 4's 4.0 s runs past the end of IMG_2201.MOV \
                 (10.0 s); the latest in-point is 6.0 s",
            ),
            (
                request(2, Some(lib.ids[1]), Some(1.0)),
                "slot 2 is pinned; unpin it first if you really want to swap it",
            ),
            (
                request(9, None, Some(1.0)),
                "no slot 9; the cut list has 4 slot(s)",
            ),
            (
                request(3, None, Some(1.0)),
                "swap 3: slot 3 is a photo; it has no in-point to move",
            ),
        ] {
            match (hooks.swap)(before.clone(), req.clone()).await {
                Err(ReelError::Refused(why)) => assert!(why.contains(want), "{req:?}: {why}"),
                other => panic!("{req:?}: {:?}", other.map(|d| d.line)),
            }
            assert_eq!(std::fs::read(&lib.project).unwrap(), before, "{req:?}");
        }
    }

    /// A project rewritten on disk after its bytes were read is not
    /// overwritten.
    #[tokio::test]
    async fn a_swap_on_a_file_changed_meanwhile_is_stale() {
        let lib = library().await;
        let hooks = hooks(lib.project.clone(), lib.config.clone());
        let read = std::fs::read(&lib.project).unwrap();
        let mut rewritten = read.clone();
        rewritten.extend_from_slice(b"\n");
        std::fs::write(&lib.project, &rewritten).unwrap();
        match (hooks.swap)(read, request(1, None, Some(3.0))).await {
            Err(ReelError::Stale(why)) => assert!(why.contains("nothing was saved"), "{why}"),
            other => panic!("{:?}", other.map(|d| d.line)),
        }
        assert_eq!(std::fs::read(&lib.project).unwrap(), rewritten);
    }

    /// A swap writes the project file and nothing else beside it or in the
    /// library; a refused one writes nothing.
    #[tokio::test]
    async fn a_swap_writes_only_the_project_file() {
        let lib = library().await;
        let hooks = hooks(lib.project.clone(), lib.config.clone());
        let before = tree(&lib.root);
        let bytes = std::fs::read(&lib.project).unwrap();
        (hooks.swap)(bytes.clone(), request(3, Some(lib.ids[1]), Some(1.0)))
            .await
            .unwrap();
        let after = tree(&lib.root);
        let changed: Vec<&PathBuf> = after
            .iter()
            .filter(|(p, b)| before.get(*p) != Some(*b))
            .map(|(p, _)| p)
            .collect();
        assert_eq!(changed, vec![&lib.project]);
        assert_eq!(after.len(), before.len(), "no file added or removed");

        let bytes = std::fs::read(&lib.project).unwrap();
        let _ = (hooks.swap)(bytes, request(1, Some(lib.ids[1]), Some(9.0))).await;
        assert_eq!(tree(&lib.root), after, "a refusal writes nothing");
    }

    /// The view the page shows: slot by slot, where each starts in the reel
    /// and in the music, and the effect over it.
    #[test]
    fn the_view_reads_the_slots_as_the_cut_list_does() {
        let a = AssetId::new();
        let mut p = cut(vec![turned_video(a, 4.0), photo_of(a)]);
        p.audio = Some(PathBuf::from("/music/song.mp3"));
        p.audio_start = 30.0;
        p.scope = project::Scope {
            place: Some("Goa".into()),
            ..Default::default()
        };
        p.effects = vec![eidetic_render::effects::EffectUse {
            effect: eidetic_render::effects::Effect::new(
                eidetic_render::effects::EffectKind::Title,
                serde_json::json!({"text": "Goa"}),
            )
            .unwrap(),
            first: 2,
            last: 2,
            seed: 0,
        }];
        let v = view(&p);
        // The picker searches within the project's scope.
        assert_eq!(v.scope, "place matching \"Goa\"");
        assert_eq!(v.filters.place.as_deref(), Some("Goa"));
        assert_eq!(v.audio.as_deref(), Some("song.mp3"));
        assert_eq!(v.slots.len(), 2);
        let (s1, s2) = (&v.slots[0], &v.slots[1]);
        assert!(s1.video && !s2.video);
        assert_eq!((s1.start, s1.duration, s1.rotate), (1.0, 4.0, 90));
        assert_eq!(
            (s1.reel_at, s1.music_at, s1.moment),
            (0.0, Some(30.0), Some(3.0))
        );
        assert_eq!(
            (s2.reel_at, s2.music_at, s2.moment),
            (4.0, Some(34.0), None)
        );
        assert_eq!(
            (s1.effect.as_deref(), s2.effect.as_deref()),
            (None, Some("title"))
        );
    }

    /// The page's preview is the project's render at preview settings,
    /// beside the output, and writes nothing else there.
    #[tokio::test]
    async fn the_preview_renders_beside_the_output() {
        if eidetic_ingest::video::ffmpeg().is_none() {
            eprintln!("skipping: ffmpeg not installed");
            return;
        }
        let lib = library().await;
        // Photos only: the videos of the fixture have no files.
        let mut p = ReelProject::load(&lib.project).unwrap();
        p.slots.retain(|s| s.kind != reel::SlotKind::Video);
        p.width = 128;
        p.height = 72;
        p.save(&lib.project).unwrap();
        let before = tree(&lib.root);

        let hooks = hooks(lib.project.clone(), lib.config.clone());
        let done = (hooks.render)(std::fs::read(&lib.project).unwrap())
            .await
            .unwrap();
        let preview = lib.root.join("trip.preview.mp4");
        assert_eq!(done.path, preview);
        let probe = eidetic_ingest::video::probe(&preview).unwrap().unwrap();
        assert_eq!((probe.width, probe.height), (Some(64), Some(36)));

        let mut after = tree(&lib.root);
        assert!(after.remove(&preview).is_some());
        assert_eq!(after, before, "only the preview was written");
    }
}
