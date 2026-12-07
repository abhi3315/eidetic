-- Which sampler chose a video's embedded frames (ADR-0011).
--
-- Phone clips are one long continuous shot, so the first sampler (version 1:
-- at most 5 frames for a single-shot video, at most 24 by scene) left one
-- frame every 16-100 s and search could not find a moment inside them.
-- Version 2 samples about one frame every 3 s, at most 60 per video.
--
-- `sampling` is the version that wrote the row; NULL means the row predates
-- this migration and so came from version 1. A video whose frames for the
-- active model carry an older version than eidetic-db's FRAME_SAMPLING is
-- pending again: `eidetic embed` re-samples it once and `eidetic stats`
-- counts it until then. Its old frames stay searchable meanwhile. Nothing
-- is re-sampled here, since that needs the model, ffmpeg and the originals.
ALTER TABLE frame_embeddings ADD COLUMN sampling INTEGER;

-- The backlog asks "does this video have a current frame from this model?".
-- The vector blob sits before `sampling` in each row, so without an index
-- that question reads every frame's overflow pages. This index answers it
-- (and every `model_id = ?` lookup) on its own, replacing 009's index on
-- `model_id` alone.
DROP INDEX frame_embeddings_model_idx;
CREATE INDEX frame_embeddings_model_idx ON frame_embeddings (model_id, sampling);
