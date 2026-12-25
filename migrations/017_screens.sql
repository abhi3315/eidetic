-- The local screen's verdicts (docs/screen.md, ADR-0017): one row per asset
-- a vision model on this machine has looked at. Opt-in: only `eidetic
-- screen` writes this table, and an asset with no row is planned as it
-- always was. A signal the owner overrides, not a decision.
--
-- `flags` is a JSON array of flag slugs (eidetic_core::screen::Flag). Slugs
-- are never renamed; one this build does not know reads as private.
-- `reason` is the model's one line, shown only on this machine. `model` and
-- `digest` name the model that answered; a run under another digest
-- screens the asset again.

CREATE TABLE screens (
    asset_id     TEXT    NOT NULL PRIMARY KEY REFERENCES assets (id) ON DELETE CASCADE,
    score        INTEGER NOT NULL CHECK (score BETWEEN 1 AND 10),
    flags        TEXT    NOT NULL DEFAULT '[]',
    reason       TEXT    NOT NULL,
    model        TEXT    NOT NULL,
    digest       TEXT    NOT NULL,
    screened_at  TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);
