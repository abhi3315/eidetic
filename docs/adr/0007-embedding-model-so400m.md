# ADR-0007: Default image embedding model = SigLIP 2 so400m/384 (1152-dim)

Date: 2026-07-23
Status: accepted (supersedes ADR-0004). The 2026-08-22 amendment kept `base` as the default; **the 2026-11-29 amendment makes so400m the default**, as this ADR first decided.

## Context

ADR-0004 chose SigLIP 2 **base** (768-dim), explicitly because base "is small enough for CPU inference at acceptable latency," and named So400m as the deliberate future upgrade "when we want quality." It also rejected `large` (1024-dim) as an "awkward middle ground."

Two of its own preconditions for the upgrade are now met:

1. **GPU available** (ADR-0006, verified ~8× on the card) — the CPU-latency reason for defaulting to base is gone. 16 GB VRAM is ample for a ~400M-param ViT.
2. **Vector store no longer dimension-constrained** (ADR-0005) — brute-force cosine over 1152-dim is trivially fast at personal scale; the wider column costs ~4.5 KB/asset.

External confirmation: Immich ships exactly `ViT-SO400M-16-SigLIP2-384__webli` for this same job, and `onnx-community` publishes so400m ONNX exports.

## Decision

*(Reversed 2026-08-22, when the eval this section calls for ran and `base` stayed the default; restored 2026-11-29. See both amendments at the bottom.)*

Default the image embedding model to **SigLIP 2 so400m/384**, producing **1152-dim** L2-normalised embeddings.

- Model: `onnx-community/siglip2-so400m-patch14-384-ONNX` (or patch16-512 if the eval favours it), loaded via `ort` per ADR-0003/0006.
- Keep `base` selectable via `EIDETIC_MODEL` for CPU-only machines and macOS.
- **Decide the exact variant with data:** run base vs so400m through the existing `eidetic eval` COCO harness (R@1/5/10, MRR) on the GPU and pick on the measured retrieval delta — do not assume.

## Consequences

**Good:**

- Meaningfully better retrieval quality than base (SigLIP 2 scales with size) — the whole point of search quality.
- Executes ADR-0004's own documented migration path — no new architecture, just activation.
- Matches Immich's production choice for the same use case.

**Bad / accepted:**

- 1152-dim widens the embeddings table (~4.5 KB/asset vs 3 KB). Immaterial at personal scale.
- Re-embedding the library on the switch is unavoidable; the separate embeddings table (ADR-0005) makes running two dims side-by-side during the swap easy.
- so400m is CPU-slow — hence `base` stays available for CPU/macOS.
- SigLIP 2 has a known family-wide weakness on fine-grained attribute queries; going larger doesn't fix it. Out of scope for v0.

## Alternatives considered

- **Stay on base (ADR-0004).** Rejected: its only justification was CPU latency, now moot with the GPU.
- **SigLIP 2 large (1024-dim).** Rejected again, consistent with ADR-0004: smaller quality gain than so400m at similar GPU inference cost.
- **jina-clip-v2 / EVA-CLIP.** Viable and multilingual, but heavier and more DIY for a clean ONNX export. so400m is the lower-risk, socially-proven pick. Revisit if the eval disappoints.

## References

- ADR-0004 (supersedes it) — already named so400m as the upgrade path.
- SigLIP 2: https://huggingface.co/blog/siglip2
- so400m ONNX export: https://huggingface.co/onnx-community/siglip2-so400m-patch14-384-ONNX
- Immich model list: https://huggingface.co/immich-app/ViT-SO400M-16-SigLIP2-384__webli

## Amendment: the eval ran — `base` stays the default (2026-08-22)

The measurement this ADR required before flipping any default now exists.
`eidetic eval` on the first 1000 images of the COCO Karpathy test split
(5001 captions, text→image retrieval, both models on the CUDA EP):

| metric | base 256px/768d | so400m 384px/1152d | gain |
|---|---|---|---|
| Recall@1  | 68.61% | 70.53% | +1.9 pts |
| Recall@5  | 89.80% | 91.10% | +1.3 pts |
| Recall@10 | 94.54% | 95.20% | +0.7 pts |
| MRR       | 0.7802 | 0.7953 | +0.015 |

(Absolute numbers run higher than the paper's full-5K figures because a 1K
gallery has 5× fewer distractors; the *relative* comparison is the decision
input, and both models saw the identical subset.)

**Decision: `base` remains the default.** A ~2-point Recall@1 gain does not
pay for a 4.2 GB model download (vs 1.4 GB), ~3.5× the per-image compute, a
1.5× wider vector (storage + scan cost on every search), and a mandatory
full-library re-embed on switch. so400m stays exactly what it is today: the
`EIDETIC_MODEL=so400m` opt-in for someone who wants the last two points and
accepts the cost.

## Second amendment: so400m becomes the default (2026-11-29)

The owner decided this. They run Eidetic on a 16 GB RTX 5070 Ti and accept the costs the first amendment weighed: a 4.3 GiB download, about 3.5x the per-image compute, wider vectors, and one full re-embed when switching. They asked for the model that gives the best results on that GPU. Two things changed since August.

**Orientation detection measured better.** Sideways and upside-down detection (`eidetic-ml::orientation`, #78, #91) was calibrated on 119 real clips (the 92-video trip library plus 27 iPhone 4K HLG clips). Across them, 10 are sideways and 1 is upside down; all but one of the sideways clips, and the upside-down one, are in the trip library.

| | sideways clips | upright clips, maximum | upside-down clip | upright, maximum |
|---|---|---|---|---|
| base | +0.0008 … +0.0121 | +0.0049 | +0.022 | +0.0031 |
| so400m | +0.0041 … +0.0247 | +0.0034 | +0.043 | −0.0085 |

On sideways, `base` overlaps: 4 upright clips score above its weakest sideways clip, and a person found a sideways clip it cannot separate. `so400m` separates both kinds (#93).

**The larger models were measured too, and lost.** These are the same 1000-image COCO Karpathy subset and harness as above, on CUDA:

| model | R@1 | R@5 | R@10 | MRR | GPU memory |
|---|---|---|---|---|---|
| base 256 | 68.55% | 89.78% | 94.56% | 0.7799 | 2.1 GB |
| **so400m/14 384** | **70.53%** | **91.08%** | **95.20%** | **0.7953** | **6.4 GB** |
| so400m/16 512 | 70.87% | 91.24% | 95.36% | 0.7981 | not measured |
| giant-opt/16 384 | 70.49% | 90.66% | 94.80% | 0.7927 | 9.5 GB |

GPU memory is what the process held on the CUDA EP with both towers loaded (fp32 weights: base 1.5 GB, so400m 4.6 GB, giant-opt 7.5 GB). Re-run on ORT 1.29 with the pinned revisions, base and so400m land within 0.06 points of the first amendment's numbers.

- **giant-opt** is no better than so400m, for about 1.5x the GPU memory and several times the compute per image.
- **so400m/16-512** gains 0.3 points of R@1. One standard error over 5001 queries is about 0.65 points, so that is noise; it is slower, and its orientation thresholds would need measuring again.
- Neither was added.

**Decision:** `so400m` (patch14-384) is the default, and `base` stays available with `EIDETIC_MODEL=base` for CPU-only machines.

An existing library re-embeds once with `eidetic embed`. Until then, search names the missing model instead of returning nothing (ADR-0013). Orientation scores are then re-scored with the new embeddings, and `--backfill-sideways` covers moments embedded before the scores existed.

**What else moved with the default.** Similarity thresholds that compare two stored embeddings are now per model too (`eidetic_ml::Similarity`):
- **Repeats in the reel planner:** so400m uses 0.946 between two photos and 0.91 for a pair with a video frame in it. On the trip library each flags as many pairs as base's 0.92 did: 330 photo pairs, 251 of them the same pairs, and 2176 pairs with a frame. so400m scores frames lower than base and photos higher, so a single value would have dropped video repeat detection to about a quarter of base's.
- **Duplicates (`eidetic dupes`):** no so400m value separates re-exports from burst shots taken seconds apart, which so400m scores up to 0.995. Its thresholds (photos 0.995, videos 0.985) flag no burst, and they find 5 of base's 18 photo pairs and 2 of its 10 video pairs. File identity needs a perceptual hash, not a semantic model.

Before loading the model, search, reel planning, MCP search and `dupes` now check that the library holds embeddings from it, so a library not yet re-embedded gets the "run `eidetic embed`" message instead of a 4.3 GiB download. In the web UI, search answers 409 with that message.
