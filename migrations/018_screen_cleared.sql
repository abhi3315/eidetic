-- The owner's word on a verdict (docs/screen.md, "Overriding it"): 1 when
-- the owner looked at the asset and the screen's mark is wrong
-- (`eidetic screen --clear`). A cleared verdict reads as no verdict at all,
-- and `eidetic screen` never screens the asset again, under any digest.
-- `eidetic screen --recheck` sets it back to 0 and blanks `digest`, so the
-- earlier verdict applies again and the next run screens the asset again.
-- Only those two commands write it; MCP cannot. Existing verdicts are kept
-- and apply as before.

ALTER TABLE screens ADD COLUMN cleared INTEGER NOT NULL DEFAULT 0
    CHECK (cleared IN (0, 1));
