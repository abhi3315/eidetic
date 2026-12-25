//! `eidetic relink` (ADR-0016 §8): a library imported by copy gains a
//! location for every file under a directory that holds an asset's bytes,
//! and `--drop-copies` switches those assets to their originals, deleting
//! each copy only after re-hashing the original.

mod common;

use common::{dump, jpeg, library, tree};
use eidetic_core::{AssetId, Config};
use eidetic_db::{AssetsRepo, FacesRepo, NewLocation, Original};
use eidetic_ingest::{
    DropStep, RelinkTarget, RootHow, drop_copies, import_dir, relink, relink_target,
};
use sqlx::SqlitePool;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

/// A copy library of `incoming/<name>` for each name, with an embedding
/// for every asset and a face on the first.
struct Copied {
    _tmp: tempfile::TempDir,
    base: PathBuf,
    config: Config,
    repo: AssetsRepo,
    pool: SqlitePool,
    /// Each name's asset.
    ids: Vec<(String, AssetId)>,
}

async fn copied(names: &[&str]) -> Copied {
    let tmp = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(tmp.path()).unwrap();
    let (config, repo, pool) = library(&base).await;
    for (i, name) in names.iter().enumerate() {
        jpeg(&base.join("incoming").join(name), 10 + i as u8);
    }
    let summary = import_dir(&base.join("incoming"), &repo, &config.paths, None)
        .await
        .unwrap();
    assert_eq!(summary.imported as usize, names.len());
    let mut ids = Vec::new();
    for name in names {
        let id = common::asset_of(&repo, &base.join("incoming").join(name)).await;
        repo.store_embedding(id, &[0.25; 8], "m").await.unwrap();
        ids.push((name.to_string(), id));
    }
    let face = eidetic_db::NewFace {
        asset_id: ids[0].1,
        bbox: (1.0, 1.0, 10.0, 10.0),
        landmarks: [(2.0, 2.0); 5],
        score: 0.9,
        embedding: vec![0.0; 512],
        ts_secs: None,
    };
    FacesRepo::new(pool.clone())
        .record_detection(ids[0].1, &[face], "test-detector", "test-embedder")
        .await
        .unwrap();
    Copied {
        _tmp: tmp,
        base,
        config,
        repo,
        pool,
        ids,
    }
}

impl Copied {
    /// Copy `incoming/<name>` to `originals/<rel>`, keeping its bytes.
    fn place(&self, name: &str, rel: &str) -> PathBuf {
        let to = self.base.join("originals").join(rel);
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::copy(self.base.join("incoming").join(name), &to).unwrap();
        to
    }

    fn id(&self, name: &str) -> AssetId {
        self.ids.iter().find(|(n, _)| n == name).unwrap().1
    }

    async fn target(&self, dir: &Path) -> RelinkTarget {
        relink_target(dir, &self.config, &self.repo.roots())
            .await
            .unwrap()
    }

    async fn detail(&self, name: &str) -> eidetic_db::AssetDetail {
        self.repo.fetch_by_id(self.id(name)).await.unwrap().unwrap()
    }

    /// Drop the copies under `target`, stopping after `stop_after` steps;
    /// returns each step's kind with its asset.
    async fn drop(
        &self,
        target: &RelinkTarget,
        dry_run: bool,
        stop_after: Option<usize>,
    ) -> (eidetic_ingest::DropSummary, Vec<(&'static str, AssetId)>) {
        let mut steps = Vec::new();
        let summary = drop_copies(
            target,
            &self.repo,
            &self.config.paths.library_dir,
            dry_run,
            |step| {
                steps.push(match step {
                    DropStep::Dropped { asset, .. } => ("dropped", *asset),
                    DropStep::WouldDrop { asset, .. } => ("would drop", *asset),
                    DropStep::Kept { asset, .. } => ("kept", *asset),
                    DropStep::WouldKeep { asset, .. } => ("would keep", *asset),
                    DropStep::Failed { asset, .. } => ("failed", *asset),
                    DropStep::Outside { asset, .. } => ("outside", *asset),
                });
                if stop_after.is_some_and(|n| steps.len() >= n) {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            },
        )
        .await
        .unwrap();
        (summary, steps)
    }
}

/// Embeddings and faces, as text, for "nothing derived changed" checks.
async fn derived(pool: &SqlitePool) -> (Vec<String>, Vec<String>) {
    let rows = |sql: &'static str| async move {
        sqlx::query_as::<_, (String,)>(sql)
            .fetch_all(pool)
            .await
            .unwrap()
            .into_iter()
            .map(|(r,)| r)
            .collect::<Vec<_>>()
    };
    (
        rows("SELECT asset_id || hex(vector) || quote(model_id) FROM embeddings ORDER BY 1").await,
        rows("SELECT id || asset_id || bbox_x FROM faces ORDER BY 1").await,
    )
}

/// Where `id`'s original is read now.
async fn original(repo: &AssetsRepo, id: AssetId) -> PathBuf {
    let roots = repo.roots();
    let snapshot = roots.snapshot().await.unwrap();
    match roots.originals(&[id], &snapshot).await.unwrap().remove(&id) {
        Some(Original::Path(p)) => p,
        other => panic!("asset {id} cannot be read: {other:?}"),
    }
}

/// Every asset can be read and its file holds its bytes; a copy asset
/// still has its copy, and a referenced one reads a file in a root.
async fn assert_whole(lib: &Copied) {
    for (name, id) in &lib.ids {
        let d = lib.repo.fetch_by_id(*id).await.unwrap().unwrap();
        let path = original(&lib.repo, *id).await;
        assert_eq!(
            eidetic_ingest::hash_file(&path).unwrap(),
            d.hash,
            "{name} reads {}",
            path.display()
        );
        if d.referenced {
            assert!(
                path.starts_with(lib.base.join("originals")),
                "{name} reads {}",
                path.display()
            );
        } else {
            assert!(
                d.storage_path.starts_with(&lib.config.paths.library_dir)
                    && d.storage_path.is_file(),
                "{name} lost its copy"
            );
            assert_eq!(path, d.storage_path);
        }
    }
}

#[tokio::test]
async fn relink_links_matching_files_and_imports_nothing() {
    let lib = copied(&["a.jpg", "b.jpg", "c.jpg", "d.jpg"]).await;
    lib.place("a.jpg", "a.jpg");
    lib.place("b.jpg", "2024/trip/b.jpg");
    lib.place("c.jpg", "c (copy) 100%_.jpg");
    jpeg(&lib.base.join("originals/new.jpg"), 99);
    std::fs::write(lib.base.join("originals/notes.txt"), b"not media").unwrap();
    let originals = lib.base.join("originals");
    let files = tree(&originals);
    let (assets_before, _) = dump(&lib.pool).await;
    let derived_before = derived(&lib.pool).await;

    let target = lib.target(&originals).await;
    assert_eq!(target.how, RootHow::New);
    assert_eq!(target.root.path, originals);
    let s = relink(&target, &lib.repo).await.unwrap();
    assert_eq!(s.linked, 3);
    assert_eq!(s.already, 0);
    assert_eq!(s.no_match, ["new.jpg"]);
    assert_eq!(s.skipped, 1);
    assert!(s.failed.is_empty() && s.changed.is_empty(), "{s:?}");

    // Nothing imported, no asset changed, nothing derived changed, and
    // nothing under the directory was written.
    let (assets, locations) = dump(&lib.pool).await;
    assert_eq!(assets, assets_before);
    assert_eq!(derived(&lib.pool).await, derived_before);
    assert_eq!(tree(&originals), files);
    let mut rels: Vec<String> = common::locations(&lib.pool)
        .await
        .into_iter()
        .map(|(rel, asset, missing)| {
            assert!(!missing);
            format!("{rel} {asset}")
        })
        .collect();
    rels.sort();
    let mut want = vec![
        format!("2024/trip/b.jpg {}", lib.id("b.jpg")),
        format!("a.jpg {}", lib.id("a.jpg")),
        format!("c (copy) 100%_.jpg {}", lib.id("c.jpg")),
    ];
    want.sort();
    assert_eq!(rels, want);
    for name in ["a.jpg", "b.jpg", "c.jpg", "d.jpg"] {
        let d = lib.detail(name).await;
        assert!(!d.referenced, "{name} switched mode");
        assert_eq!(original(&lib.repo, d.id).await, d.storage_path);
    }

    // A second run hashes nothing already linked and changes nothing.
    let again = relink(&lib.target(&originals).await, &lib.repo)
        .await
        .unwrap();
    assert_eq!((again.linked, again.already), (0, 3));
    assert_eq!(again.no_match, ["new.jpg"]);
    assert_eq!(dump(&lib.pool).await, (assets, locations));
    assert_eq!(lib.target(&originals).await.how, RootHow::Existing);
}

#[tokio::test]
async fn relink_inside_a_root_walks_only_that_part_and_overlaps_are_refused() {
    let lib = copied(&["a.jpg", "b.jpg", "c.jpg"]).await;
    lib.place("a.jpg", "x/a.jpg");
    lib.place("b.jpg", "y/b.jpg");
    lib.place("c.jpg", "x2/c.jpg");
    let originals = lib.base.join("originals");
    // Registers the root without linking anything.
    lib.target(&originals).await;

    let target = lib.target(&originals.join("x")).await;
    assert_eq!((target.how, target.under.as_str()), (RootHow::Inside, "x"));
    let s = relink(&target, &lib.repo).await.unwrap();
    assert_eq!(s.linked, 1);
    let rels: Vec<String> = common::locations(&lib.pool)
        .await
        .into_iter()
        .map(|(rel, ..)| rel)
        .collect();
    assert_eq!(rels, ["x/a.jpg"]);

    // With every file linked, dropping under x switches only x's asset.
    let whole = lib.target(&originals).await;
    assert_eq!(relink(&whole, &lib.repo).await.unwrap().linked, 2);
    let (s, steps) = lib.drop(&target, false, None).await;
    assert_eq!(steps, [("dropped", lib.id("a.jpg"))]);
    assert_eq!(s.dropped, 1);
    for name in ["b.jpg", "c.jpg"] {
        let d = lib.detail(name).await;
        assert!(!d.referenced && d.storage_path.is_file(), "{name} switched");
    }

    // A folder the root's excludes leave out is refused.
    eidetic_ingest::register_root(
        &originals,
        eidetic_db::ExcludeChange::Add(vec![eidetic_core::roots::Pattern::parse("y").unwrap()]),
        &lib.config,
        &lib.repo.roots(),
    )
    .await
    .unwrap();
    let err = relink_target(&originals.join("y"), &lib.config, &lib.repo.roots())
        .await
        .unwrap_err();
    assert!(
        matches!(err, eidetic_ingest::Error::Excluded { .. }),
        "{err}"
    );

    for dir in [lib.base.clone(), lib.config.paths.library_dir.clone()] {
        let err = relink_target(&dir, &lib.config, &lib.repo.roots())
            .await
            .unwrap_err();
        assert!(
            matches!(err, eidetic_ingest::Error::RootRefused { .. }),
            "{}: {err}",
            dir.display()
        );
    }
    assert_eq!(lib.repo.roots().list_roots().await.unwrap().len(), 1);

    // An empty root (an unmounted mount point) is refused.
    for entry in std::fs::read_dir(&originals).unwrap() {
        std::fs::remove_dir_all(entry.unwrap().path()).unwrap();
    }
    let err = relink_target(&originals, &lib.config, &lib.repo.roots())
        .await
        .unwrap_err();
    assert!(
        matches!(err, eidetic_ingest::Error::RootUnavailable { .. }),
        "{err}"
    );
}

/// Overwrite `path` with other bytes of the same length, keeping its mtime:
/// the edit only re-hashing catches.
fn swap_bytes_keep_stamp(path: &Path) {
    let mtime = std::fs::metadata(path).unwrap().modified().unwrap();
    let mut bytes = std::fs::read(path).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0xff;
    std::fs::write(path, &bytes).unwrap();
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
}

#[tokio::test]
async fn drop_copies_deletes_a_copy_only_after_rehashing_its_original() {
    let lib = copied(&["a.jpg", "b.jpg", "c.jpg"]).await;
    lib.place("a.jpg", "a.jpg");
    lib.place("b.jpg", "b.jpg");
    lib.place("b.jpg", "z/b-again.jpg");
    lib.place("c.jpg", "c.jpg");
    let originals = lib.base.join("originals");
    let target = lib.target(&originals).await;
    assert_eq!(relink(&target, &lib.repo).await.unwrap().linked, 4);
    let copies = copies_of(&lib).await;
    let derived_before = derived(&lib.pool).await;

    // A dry run hashes, switches and deletes nothing, and counts the bytes.
    let before = dump(&lib.pool).await;
    let (dry, steps) = lib.drop(&target, true, None).await;
    assert_eq!(
        steps,
        [
            ("would drop", lib.id("a.jpg")),
            ("would drop", lib.id("b.jpg")),
            ("would drop", lib.id("c.jpg")),
        ]
    );
    assert_eq!((dry.dropped, dry.kept, dry.failed), (3, 0, 0));
    assert_eq!(dry.freed, copies.iter().map(|(.., n)| n).sum::<u64>());
    assert_eq!(dump(&lib.pool).await, before);
    assert!(copies.iter().all(|(_, p, _)| p.is_file()));

    // b's first location and c's only one now hold other bytes that keep
    // the size and mtime they were linked at.
    swap_bytes_keep_stamp(&originals.join("b.jpg"));
    swap_bytes_keep_stamp(&originals.join("c.jpg"));
    let (s, steps) = lib.drop(&target, false, None).await;
    assert_eq!(
        steps,
        [
            ("dropped", lib.id("a.jpg")),
            ("dropped", lib.id("b.jpg")),
            ("kept", lib.id("c.jpg")),
        ]
    );
    assert_eq!((s.dropped, s.kept, s.failed, s.outside), (2, 1, 0, 0));
    let a_b: u64 = copies
        .iter()
        .filter(|(n, ..)| n != "c.jpg")
        .map(|(.., n)| n)
        .sum();
    assert_eq!(s.freed, a_b);
    assert!(!s.interrupted);

    let a = lib.detail("a.jpg").await;
    assert!(a.referenced);
    assert_eq!(a.storage_path, originals.join("a.jpg"));
    let b = lib.detail("b.jpg").await;
    assert!(b.referenced);
    assert_eq!(
        original(&lib.repo, b.id).await,
        originals.join("z/b-again.jpg")
    );
    let c = lib.detail("c.jpg").await;
    assert!(!c.referenced, "c's copy is kept");
    for (name, path, _) in &copies {
        assert_eq!(path.is_file(), name == "c.jpg", "{name}");
    }
    // The locations holding other bytes are gone.
    let rels: Vec<String> = common::locations(&lib.pool)
        .await
        .into_iter()
        .map(|(rel, ..)| rel)
        .collect();
    assert_eq!(rels, ["a.jpg", "z/b-again.jpg"]);
    // Thumbnails, embeddings and faces stay.
    for d in [&a, &b] {
        for size in [
            eidetic_ingest::thumbnail::ThumbSize::Small,
            eidetic_ingest::thumbnail::ThumbSize::Medium,
        ] {
            let thumb = eidetic_ingest::thumbnail::thumbnail_path(
                &lib.config.paths.library_dir,
                &d.hash,
                size,
            );
            assert!(thumb.is_file(), "{}", thumb.display());
        }
    }
    assert_eq!(derived(&lib.pool).await, derived_before);
    assert_whole(&lib).await;

    // A second run has nothing left to drop: c lost its only location
    // here, so it is not looked at again.
    let (again, steps) = lib.drop(&target, false, None).await;
    assert!(steps.is_empty(), "{steps:?}");
    assert_eq!(
        (again.dropped, again.kept, again.failed, again.outside),
        (0, 0, 0, 0),
        "{again:?}"
    );
}

/// Set `path`'s mtime to `secs` after the epoch.
fn set_mtime(path: &Path, secs: u64) {
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs))
        .unwrap();
}

#[tokio::test]
async fn a_second_relink_leaves_edited_paths_to_rescan() {
    let lib = copied(&["a.jpg", "b.jpg", "c.jpg", "d.jpg"]).await;
    for name in ["a.jpg", "b.jpg", "c.jpg", "d.jpg"] {
        lib.place(name, name);
    }
    let originals = lib.base.join("originals");
    let target = lib.target(&originals).await;
    assert_eq!(relink(&target, &lib.repo).await.unwrap().linked, 4);

    // a now holds b's bytes and b bytes the library does not hold; c is
    // touched (same bytes, new mtime) and d's location is marked missing.
    std::fs::copy(lib.base.join("incoming/b.jpg"), originals.join("a.jpg")).unwrap();
    set_mtime(&originals.join("a.jpg"), 1_000_000);
    jpeg(&originals.join("b.jpg"), 99);
    set_mtime(&originals.join("b.jpg"), 1_000_000);
    set_mtime(&originals.join("c.jpg"), 2_000_000);
    sqlx::query("UPDATE asset_locations SET missing_since = 1 WHERE rel_path = 'd.jpg'")
        .execute(&lib.pool)
        .await
        .unwrap();

    let s = relink(&lib.target(&originals).await, &lib.repo)
        .await
        .unwrap();
    let mut changed = s.changed.clone();
    changed.sort();
    assert_eq!(changed, ["a.jpg", "b.jpg"]);
    assert_eq!((s.linked, s.already, s.skipped), (0, 2, 2), "{s:?}");
    assert!(s.no_match.is_empty() && s.failed.is_empty(), "{s:?}");

    // The edited paths still name their old assets, for rescan to follow;
    // d is no longer missing; c's stamp is the new one.
    let mut rels: Vec<String> = common::locations(&lib.pool)
        .await
        .into_iter()
        .map(|(rel, asset, missing)| format!("{rel} {asset} {missing}"))
        .collect();
    rels.sort();
    let want: Vec<String> = ["a.jpg", "b.jpg", "c.jpg", "d.jpg"]
        .iter()
        .map(|n| format!("{n} {} false", lib.id(n)))
        .collect();
    assert_eq!(rels, want);
    let (mtime,): (i64,) =
        sqlx::query_as("SELECT mtime_ns FROM asset_locations WHERE rel_path = 'c.jpg'")
            .fetch_one(&lib.pool)
            .await
            .unwrap();
    assert_eq!(mtime, 2_000_000 * 1_000_000_000);
}

/// A copy whose stored path is outside the library directory stays with
/// its asset; a copy that is its original itself (a hard link) is not
/// deleted after the switch.
#[tokio::test]
async fn drop_copies_never_deletes_an_original() {
    let lib = copied(&["a.jpg", "b.jpg"]).await;
    lib.place("a.jpg", "a.jpg");
    let originals = lib.base.join("originals");
    let a_copy = lib.detail("a.jpg").await.storage_path;
    let outside = lib.base.join("incoming/a.jpg");
    sqlx::query("UPDATE assets SET storage_path = ? WHERE storage_path = ?")
        .bind(outside.to_string_lossy().as_ref())
        .bind(a_copy.to_string_lossy().as_ref())
        .execute(&lib.pool)
        .await
        .unwrap();
    let b_copy = lib.detail("b.jpg").await.storage_path;
    #[cfg(unix)]
    std::fs::hard_link(&b_copy, originals.join("b.jpg")).unwrap();
    let target = lib.target(&originals).await;
    relink(&target, &lib.repo).await.unwrap();

    let (s, steps) = lib.drop(&target, false, None).await;
    let mut want = vec![("outside", lib.id("a.jpg"))];
    if cfg!(unix) {
        want.push(("dropped", lib.id("b.jpg")));
    }
    assert_eq!(steps, want);
    assert_eq!(s.outside, 1);
    assert!(!lib.detail("a.jpg").await.referenced);
    assert!(outside.is_file() && a_copy.is_file());
    if cfg!(unix) {
        assert_eq!(s.freed, 0);
        let b = lib.detail("b.jpg").await;
        assert!(b.referenced);
        assert!(b_copy.is_file(), "the original's other name was deleted");
        assert_eq!(
            eidetic_ingest::hash_file(&original(&lib.repo, b.id).await).unwrap(),
            b.hash
        );
    }
}

/// Each asset's copy in the library, with its length.
async fn copies_of(lib: &Copied) -> Vec<(String, PathBuf, u64)> {
    let mut out = Vec::new();
    for (name, id) in &lib.ids {
        let d = lib.repo.fetch_by_id(*id).await.unwrap().unwrap();
        let len = std::fs::metadata(&d.storage_path).unwrap().len();
        out.push((name.clone(), d.storage_path, len));
    }
    out
}

#[tokio::test]
async fn an_interrupted_drop_leaves_every_asset_readable() {
    let lib = copied(&["a.jpg", "b.jpg", "c.jpg", "d.jpg"]).await;
    for name in ["a.jpg", "b.jpg", "c.jpg", "d.jpg"] {
        lib.place(name, name);
    }
    let originals = lib.base.join("originals");
    let target = lib.target(&originals).await;
    assert_eq!(relink(&target, &lib.repo).await.unwrap().linked, 4);
    let copies = copies_of(&lib).await;

    // Stopped after the second asset.
    let (s, steps) = lib.drop(&target, false, Some(2)).await;
    assert_eq!(
        steps,
        [("dropped", lib.id("a.jpg")), ("dropped", lib.id("b.jpg"))]
    );
    assert!(s.interrupted);
    assert_eq!(s.dropped, 2);
    assert!(lib.detail("a.jpg").await.referenced && lib.detail("b.jpg").await.referenced);
    assert!(!lib.detail("c.jpg").await.referenced && !lib.detail("d.jpg").await.referenced);
    assert_whole(&lib).await;

    // c's original can no longer be read as a file; d is switched as a run
    // that stopped between committing and deleting leaves it.
    std::fs::remove_file(originals.join("c.jpg")).unwrap();
    std::fs::create_dir(originals.join("c.jpg")).unwrap();
    let d = lib.detail("d.jpg").await;
    let md = std::fs::metadata(originals.join("d.jpg")).unwrap();
    let stamp = eidetic_core::roots::stamp(&md);
    let switched = lib
        .repo
        .roots()
        .switch_to_reference(
            d.id,
            &NewLocation {
                root: target.root.id,
                rel: "d.jpg".into(),
                size: stamp.0,
                mtime_ns: stamp.1,
            },
            &originals.join("d.jpg"),
        )
        .await
        .unwrap();
    assert!(switched);
    assert!(d.storage_path.is_file(), "d's copy is left behind");
    assert_whole(&lib).await;

    // The next run deletes d's leftover after re-hashing, and keeps c.
    let (s, steps) = lib.drop(&target, false, None).await;
    assert_eq!(
        steps,
        [("failed", lib.id("c.jpg")), ("dropped", lib.id("d.jpg"))]
    );
    assert_eq!((s.dropped, s.failed, s.kept), (1, 1, 0), "{s:?}");
    let d_len = copies.iter().find(|(n, ..)| n == "d.jpg").unwrap().2;
    assert_eq!(s.freed, d_len);
    assert!(!d.storage_path.exists());
    let c = lib.detail("c.jpg").await;
    assert!(!c.referenced && c.storage_path.is_file());
    assert_whole(&lib).await;
}
