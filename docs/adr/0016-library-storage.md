# ADR-0016: Library storage: copy into the library, or reference originals in place

Date: 2026-12-19
Status: accepted (in direction 2026-12-19, owner: "Eidetic should have some option when we want to use
originals only instead of the copy… yes write the ADR and queue the ticket"; details settled by the v1-20
implementation, which updated decisions 1 and 3-7 below in place; decision 8 implemented by v1-21
(`eidetic relink`), which updated it in place).

## Context

`eidetic import` always copies. `store::stage_file` copies each file into a staging file inside
`library_dir`, hashing the bytes as they are written, and `store::commit_staged` renames it to
`<library_dir>/<hh>/<hh>/<sha256>.<ext>`. `assets.storage_path` points at that copy, and every reader opens
`storage_path`: the embedder, faces, thumbnails, transcoding, reels, the server, WebDAV and MCP. Derived
files live beside the copies in `<library_dir>/.thumbs`, `.playback` and `.faces`. `rm` deletes the stored
original with the rest. `verify` re-hashes every original and reports any shard file no row claims.

Copying was the safe first choice. Eidetic owns its bytes, nothing outside can change them, the hash in the
database always describes the file on disk, and a camera card can be wiped after import.

It costs a second copy of everything. The owner's full iCloud export (2026-12-18) is 317 GB of zips. The
library built from it is 304 GB more on the same disk, with every file renamed to its hash. File names
only exist in the database, and another tool can only read the hashed tree, without the names. That
includes Immich, which the owner is considering as the browsing UI (Eidetic's viewer stays minimal,
goals.md). The owner wants an option to keep only the originals.

## Decision

1. **Two storage modes, chosen per import: `copy` (today's, and still the default) and `reference`.**
   `eidetic import --in-place <dir>` registers `<dir>` as a *root* and records its files where they are.
   Nothing is copied or moved, and nothing is ever written inside a root. A root is a directory, not a file.
   It is stored canonical and absolute (table `roots`), with its exclude globs (`--exclude <glob>`,
   repeatable). Excludes are additive: each import adds its patterns to the stored ones, and
   `--replace-excludes` replaces them (with none, clears them). A pattern matches whole path components with
   `*` and `?`, ASCII case-insensitively; without a `/` it matches a file or directory name anywhere, with a
   `/` it is anchored at the root; there is no `**`, and a path is excluded when it or any ancestor matches.
   Re-running import on a root (or `eidetic rescan`) brings it up to date: import is "register, then
   rescan". Symbolic links and special files inside a root are never followed or recorded, and a file name
   that is not UTF-8 is reported as failed.

2. **Identity stays the content hash.** A referenced file is hashed in place, read-only. The `assets.hash`
   UNIQUE rule is kept: the same bytes at two paths (inside one root, across roots, or a copy plus a
   reference) are one asset with several *locations*. Each location records its root, its path relative to
   the root, its size and mtime when it was hashed, and when it was last seen.

3. **`assets.storage_path` is the file to read, but the edges that open a file resolve it from the
   database.** It is a CAS copy for copy-mode assets, and the last known location for referenced ones;
   rescans (and verify) keep it pointing at a present location when there is one. Which mode an asset is in
   is stored (`assets.storage_mode`, `copy` | `reference`), not inferred from the path. Locations live in
   `asset_locations` (asset, root, '/'-separated path relative to the root, size and mtime as hashed, last
   seen, missing since; keyed by root and path; deleted with their asset).

   A location is *present* when it is not marked missing, its root is available now (probed live: the
   directory exists and holds at least one entry; a probe that does not answer within 5 s counts as
   missing), and its asset is in reference mode. A copy asset reads its CAS copy and is never offline, even
   when it also has a location on an unplugged disk: that is the shape a later relink builds on. Where a
   file is opened (the server's raw, WebDAV, face-crop and reel slot-frame routes, renders, edits, OTIO
   exports, the planner and the background passes), `RootsRepo::originals` also checks the file itself: a regular file, reached
   without a symbolic link, with the size and mtime it was hashed at. So an edited file is never read under
   the old asset's id, even before a rescan (except a same-size edit that kept its mtime, which only verify
   catches). Search hits carry the asset's hash, so thumbnails are found whatever the original is named.

4. **Rescan, not a watcher.** `eidetic rescan [root]` walks the roots:
   - A path whose size and mtime match its location is trusted without re-hashing. A changed one is
     re-hashed.
   - A new path is imported.
   - A vanished path is looked up by hash among the new paths, so a file that moved or was renamed is
     re-linked to the same asset, with its embeddings, faces and project references intact.
   - A file edited in place (same path, new hash) becomes the new content's asset. The old asset loses that
     location.
   - An asset with no present location is *offline*, including one with no location at all (the old asset
     of a file edited in place). This one rule (`RootsRepo::offline_ids`) is what `stats`, `verify`, MCP
     `library_stats` and the planner count; a rescan's per-root count applies it to the assets located in
     the root or whose locations the pass changed. An offline asset is reported, kept, and never deleted by
     a rescan.
   - A root whose directory is missing (an unplugged disk), or empty (an unmounted mount point), is
     *unavailable*. Rescan changes nothing about it and says so once.

   What the pass did not see is decided only against this pass, never by reading other roots. Of the
   root's paths not seen (outside directories it could not read, whose locations are left alone): an
   excluded one is deleted (*dropped*); one whose asset gained a new path in this pass *moved* (one move per
   new path; more vanished paths of that asset are *gone*); one whose asset still has another path the pass
   kept is *gone*; any other is marked missing, so a file or disk that comes back brings it back (a seen
   path clears the mark). Each file is committed as it is handled. The summary per root counts trusted,
   re-hashed, imported, linked, moved, edited, gone, dropped, missing, offline, skipped and failed. An
   unchanged root of 3,000 files rescans in 0.015 s (release build) with nothing hashed.

5. **Offline is visible, never fatal.** Search and the viewer still list offline assets, from their
   thumbnails, which stay in `library_dir`, and mark them offline. Reels never pick an offline asset (the
   planner and edit swaps leave them out of the search, and drop a hit whose file changed since the last
   rescan), and say how many they left out. Opening an offline original (raw route, WebDAV, a face crop not
   cached yet, a reel slot's frame, a render) fails with a clear `offline: <root> is not available (not
   mounted?); mount it and run eidetic rescan` error (503 from the server; the reel and slot pages show it
   where the frame would be, and a photo slot with a thumbnail keeps showing the thumbnail);
   an edit keeps an offline slot with a note and refuses only an op that must read its footage (a video
   retime, a cutout check); OTIO exports keep its last path with a note. `/play` keeps serving the browser
   transcode, which lives in `library_dir` and never reads the original. Background passes (thumbnail,
   faces, transcode, transcribe, embed and its backfills) hold offline and no-location assets back with a
   count, not as failures. MCP `preview_sheet` cannot show files inside a root yet (its privacy guard admits
   only `library_dir`) and says so naming the root.

6. **Eidetic never deletes or rewrites a referenced original.** `rm` on a referenced asset removes its rows
   and its derived files and says the original was left in place, naming the files and how to keep the
   next rescan from importing them again (move them out, or add an exclude). It never deletes a file inside
   a root whatever the asset's mode, and deletes a copy asset's original only when it resolves inside
   `library_dir`. `verify` reports a referenced file whose bytes changed as CHANGED, not CORRUPT, and drops
   that location from the database, so the next rescan imports the new bytes as a new asset: this is how
   "marks the asset" is done, and it is the one remedy for a same-size edit that kept its mtime. It writes
   only the database, never a root. It reports a missing (or no longer regular, or unreadable) file as
   OFFLINE and marks that location missing, as a rescan does, until a rescan sees the file again (verify
   never clears a mark; a marked file it finds back is reported). It reports a referenced asset with no
   location as OFFLINE without opening anything, and each unavailable root once with how many files it
   holds. Its offline total is per asset, from the same rule as `stats` (§4). A disk unplugged during a
   verify leaves the files it checked after that marked missing until the next rescan. It exits 1 on CORRUPT, MISSING or CHANGED; OFFLINE and UNAVAILABLE alone
   exit 0, since an unplugged disk is a normal state. Its orphan scan stays inside `library_dir`'s shards
   and never walks a root.

7. **`library_dir` stays Eidetic's own directory.** It holds copy-mode originals and the derived trees for
   every asset. It must not be inside a root, and a root must not be inside it; nor may a root contain the
   cache directory (render work dirs), the models directory or the database, and roots do not nest. All are
   refused with a message naming both paths. With only referenced assets, `library_dir` holds just derived
   files: a few GB, and it can live on a faster disk than the originals.

8. **An existing copy library can switch without re-embedding.** `eidetic relink <dir>` works in the root
   `<dir>` is, or is inside (then only that folder is walked), or registers `<dir>` as a new root under
   decision 7's overlap rules; a folder the root's excludes leave out, and an unavailable root, are refused.
   It walks with rescan's rules and adds a location for every file whose hash matches an asset already in the
   library. It is additive: nothing is imported (a file matching nothing is listed, and a later rescan of the
   root imports it unless excluded), no asset changes mode, and what the walk did not see is left alone. A
   known path whose size and mtime are unchanged is not hashed again, so a second run changes nothing; one
   whose bytes changed is left to rescan.

   With `--drop-copies` it then handles each asset linked under `<dir>` in turn: verify, commit, unlink. Its
   locations there are re-hashed until one holds its bytes (a regular file, reached without a symbolic link,
   with the same size and mtime before and after the read); a location holding other bytes is dropped as it
   is found, as verify drops a CHANGED one. Only with a confirmed location is the switch committed (the
   location refreshed and the asset set to `reference` reading it, in one transaction), and only after that
   are its CAS files deleted, never one that resolves outside `library_dir`. With none confirmed the copy
   stays and is reported. So an interrupted run (Ctrl-C stops between assets) leaves each asset either a whole
   copy or a reference with a confirmed location. A CAS file left beside a referenced asset (a run stopped
   between commit and unlink) is reported LEFTOVER by verify and deleted by the next run after the same
   re-hash. `--dry-run` hashes, switches and deletes nothing: it reports each asset by whether a location
   still has the size and mtime it was linked at, and the bytes that would be freed (its link step still runs
   and records locations). There is no way back to copy mode short of importing the files again.

   Asset ids, embeddings, faces, persons, thumbnails and playback copies all survive (the derived files live
   beside the CAS, not in it). A reel project whose slot names a deleted CAS path is resolved again from its
   asset id when it is edited, rendered or exported. The reel page's frames read the original found the same
   way, and MCP `preview_sheet`, which cannot show files inside a root yet, names that root for such a slot.

## Consequences

- The owner can keep one copy of the iCloud export on disk, under its real names. Eidetic and Immich (as an
  external library) can read the same folder.
- What `copy` guaranteed, `reference` only checks: a referenced file can change or vanish between rescans.
  Readers already open files that may fail, and a hash mismatch found later (by verify, or by a rescan of a
  changed size or mtime) marks the asset rather than corrupting it. Size plus mtime is a heuristic. A
  same-size edit that preserves mtime is only caught by `verify`.
- Excluding files is the importer's job in both modes. For the iCloud export, hidden and deleted items are
  dropped before they reach a root (they are never extracted), as they were never imported in copy mode.
- The schema gains roots and locations tables and a storage mode on assets. Copy-mode libraries migrate with
  no behaviour change: every existing asset is `copy`, with no locations.

## Alternatives considered

- **Reference only (drop copying).** That breaks the camera-card workflow, and every existing library would
  have to migrate. Both modes are cheap to keep, because readers only see `storage_path`.
- **Hard links or reflinks instead of copies.** They need the library and the originals on one filesystem
  that supports them. The owner's library is NTFS over FUSE on an external disk. They don't fix the names
  either.
- **A file watcher.** That means a daemon, and roots on removable disks. Explicit rescans fit a CLI-first
  tool (goals.md). A watcher can be added on top of rescan later.
- **Derived files inside each root (`<root>/.eidetic`).** That writes into the user's folders, and those
  folders are shared with other tools, synced, or on read-only media.
