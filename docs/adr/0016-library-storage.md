# ADR-0016: Library storage: copy into the library, or reference originals in place

Date: 2026-12-19
Status: accepted in direction (owner, 2026-12-19: "Eidetic should have some option when we want to use
originals only instead of the copy… yes write the ADR and queue the ticket"). The details below are settled
by the implementation PR, which updates this record where it chose differently.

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
   It is stored with its absolute path and its exclude globs (`--exclude <glob>`, repeatable). Re-running
   import on a root (or `eidetic rescan`) brings it up to date.

2. **Identity stays the content hash.** A referenced file is hashed in place, read-only. The `assets.hash`
   UNIQUE rule is kept: the same bytes at two paths (inside one root, across roots, or a copy plus a
   reference) are one asset with several *locations*. Each location records its root, its path relative to
   the root, its size and mtime when it was hashed, and when it was last seen.

3. **`assets.storage_path` keeps its meaning: the file to read now.** It is a CAS copy for copy-mode assets,
   and a present location for referenced ones. Rescans keep it pointing at a present location. Readers keep
   opening `storage_path` and do not need to learn about locations, so the change stays in ingest, the
   database and the commands that manage files. Which mode an asset is in is stored, not inferred from the
   path.

4. **Rescan, not a watcher.** `eidetic rescan [root]` walks the roots:
   - A path whose size and mtime match its location is trusted without re-hashing. A changed one is
     re-hashed.
   - A new path is imported.
   - A vanished path is looked up by hash among the new paths, so a file that moved or was renamed is
     re-linked to the same asset, with its embeddings, faces and project references intact.
   - A file edited in place (same path, new hash) becomes the new content's asset. The old asset loses that
     location.
   - An asset with no present location is *offline*. It is reported, kept, and never deleted by a rescan.
   - A root whose directory is missing (an unplugged disk) is *unavailable*. Rescan changes nothing about it
     and says so.

5. **Offline is visible, never fatal.** Search and the viewer still list offline assets, from their
   thumbnails, which stay in `library_dir`, and mark them offline. Reels never pick an offline asset, and say
   how many they skipped. Opening an offline original (raw route, WebDAV, render) fails with a clear "offline:
   <root> is not mounted" error.

6. **Eidetic never deletes or rewrites a referenced original.** `rm` on a referenced asset removes its rows
   and its derived files and says the original was left in place. `verify` reports a referenced file whose
   bytes changed as CHANGED, not CORRUPT. It reports a missing one as OFFLINE, or under its unavailable root.
   Its orphan scan stays inside `library_dir`'s shards and never walks a root.

7. **`library_dir` stays Eidetic's own directory.** It holds copy-mode originals and the derived trees for
   every asset. It must not be inside a root, and a root must not be inside it. Both are refused with a
   message naming the paths. With only referenced assets, `library_dir` holds just derived files: a few GB,
   and it can live on a faster disk than the originals.

8. **An existing copy library can switch without re-embedding.** A follow-up command (`eidetic relink
   <dir>`) adds a reference location for every file under `<dir>` whose hash matches a copied asset. With an
   explicit flag, it then deletes the CAS copy, but only after re-hashing the reference and confirming it
   still holds the asset's bytes. Asset ids, embeddings, faces, persons and reel projects all survive. A reel
   project whose slot names a deleted CAS path is resolved again from its asset id.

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
