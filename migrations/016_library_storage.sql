-- Library storage modes (ADR-0016): copy into the library, or reference
-- originals in place.
--
-- A *root* is a directory registered by `eidetic import --in-place`. Its
-- `path` is canonical and absolute; `excludes` is a JSON array of glob
-- strings (eidetic_core::roots::Pattern). Nothing is ever written inside a
-- root.
--
-- An *asset location* is one file inside a root holding an asset's bytes:
-- its path relative to the root ('/'-separated), and its size and mtime as
-- of the last time it was hashed. `last_seen` is the last rescan that found
-- it. `missing_since` is NULL while the file was seen at the last rescan of
-- its root, and the time a rescan first missed it otherwise; such a row is
-- kept so a returning file or disk brings the asset back.
--
-- A location is *present* only when it is not missing, its root is
-- available now (checked live, never stored), and its asset is in reference
-- mode. A copy asset reads its CAS copy, so locations never make it
-- offline; a copy asset may still gain locations (an in-place file with the
-- same bytes), which lets a later relink switch it to reference mode.
--
-- Existing assets become `copy` with no locations, exactly as before.

CREATE TABLE roots (
    id        TEXT PRIMARY KEY NOT NULL,
    path      TEXT NOT NULL UNIQUE,
    excludes  TEXT NOT NULL DEFAULT '[]',
    added_at  TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE TABLE asset_locations (
    root_id        TEXT    NOT NULL REFERENCES roots (id) ON DELETE CASCADE,
    rel_path       TEXT    NOT NULL,
    asset_id       TEXT    NOT NULL REFERENCES assets (id) ON DELETE CASCADE,
    size           INTEGER NOT NULL,
    mtime_ns       INTEGER NOT NULL,
    last_seen      TEXT    NOT NULL,
    missing_since  TEXT,
    PRIMARY KEY (root_id, rel_path)
);

CREATE INDEX asset_locations_asset_idx ON asset_locations (asset_id);

ALTER TABLE assets ADD COLUMN storage_mode TEXT NOT NULL DEFAULT 'copy'
    CHECK (storage_mode IN ('copy', 'reference'));
