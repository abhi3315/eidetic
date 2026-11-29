-- Per-photo orientation scores (eidetic-ml::orientation), the photo
-- counterpart of migrations 012 and 013 on frame_embeddings.
--
-- Phones record photos whose picture lies on its side while their EXIF says
-- upright, just as with video. One frame was too noisy to judge with the
-- base model, but so400m separates them: on the 233-photo trip library its
-- 12 highest-scoring photos were all sideways. Each photo is scored as it is,
-- turned a quarter either way and turned 180° against fixed SigLIP prompts,
-- for models with photo thresholds only.
--
-- All four are NULL together, meaning "not scored": rows from before this
-- migration, photos embedded by a model without photo thresholds, and any
-- row whose embedding was replaced (the scores belong to the vector).
-- `eidetic embed --backfill-sideways` scores existing photos.
ALTER TABLE embeddings ADD COLUMN sideways_as_is REAL;
ALTER TABLE embeddings ADD COLUMN sideways_cw REAL;
ALTER TABLE embeddings ADD COLUMN sideways_ccw REAL;
ALTER TABLE embeddings ADD COLUMN upside_down REAL;
