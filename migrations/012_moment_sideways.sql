-- Per-moment "content lies on its side" scores for video frames
-- (eidetic-ml::orientation).
--
-- Phones filming with orientation lock on record clips whose metadata says
-- upright while the picture lies on its side. At embed time each sampled
-- frame is scored as it is (`sideways_as_is`), turned 90° clockwise
-- (`sideways_cw`) and turned 90° counter-clockwise (`sideways_ccw`) against
-- fixed SigLIP prompts; planning averages a clip's frames and turns the clip
-- when turning lowers the score enough. The scores belong to the frame's
-- `model_id`: they are compared only with thresholds calibrated for it.
--
-- All three are NULL together, meaning "not scored": rows from before this
-- migration, and frames embedded by a model the thresholds are not
-- calibrated for. Nothing is backfilled here; that needs the model, ffmpeg
-- and the originals (`eidetic embed --backfill-sideways`). Photos get no
-- scores: a single frame proved unreliable.
ALTER TABLE frame_embeddings ADD COLUMN sideways_as_is REAL;
ALTER TABLE frame_embeddings ADD COLUMN sideways_cw REAL;
ALTER TABLE frame_embeddings ADD COLUMN sideways_ccw REAL;
