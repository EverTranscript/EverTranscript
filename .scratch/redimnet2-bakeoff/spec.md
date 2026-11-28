# ReDimNet2 checkpoint bake-off

Status: done

Does a larger upstream ReDimNet2 checkpoint beat the shipped B3 speaker embedding
by enough to replace it? Confirmed by Frank in a grilling session, 2026-11-28.
Written down before any candidate result was read.

## Candidates

- **Shipped:** `b3-vox2-lm` (`redimnet2-b3/1`, sha `dcecdce7…`).
- **Eligible:** `b4-vox2-lm`, `b5-vox2-lm`.
- **Reference only:** `b6-vox2-lm`. Measured as a ceiling, never adopted.
- Upstream PalabraAI/redimnet2 `v1.0.0` checkpoints only, exported by
  `scripts/export-redimnet2.py`. Fine-tunes and third-party exports are out of scope.

## Export gate

Each export reaches cosine > 0.9999 against PyTorch at 3 s and at 6 s, or it is not measured.

## Evaluation protocol

1. **DER.** AMI Mix-Headset, BUT's `only_words` references, no collar, overlap
   scored (`scripts/der/score.sh`). One inference per meeting, with the merge-threshold
   sweep in the `rttm` example (`EVERTRANSCRIPT_RTTM_SWEEP`), 0.10 to 0.90 by 0.05.
   - **Selection on dev only:** each model's threshold is the one with the lowest dev DER.
   - **Test once:** each model is read on test at its dev-selected threshold, and at
     no other point for the decision. The held-out split stays BUT's `test` list (16 meetings).
2. **Recognition.** `scripts/der/recognition.py test IB4001,IB4002` excluded as
   the README says, with `DER_MODELS` pointing at the model's folder. For a winner, the
   match point is chosen on dev from three predeclared points, 0.62/0.08, 0.70/0.08
   and 0.80/0.00, then confirmed once on test.
3. **Cost.** Diarize time against B3, summed over the 16 test meetings on this
   M5 (`rttm`'s own timing line). The ratio is taken to carry over to the M1 baseline.
   That line times `observe` (segmentation and embedding inference) plus one production
   clustering pass at `MERGE_THRESHOLD` and `assemble`. It excludes the sweep's extra passes,
   which run after it is printed, and model load, which comes before the timer. Model load is
   timed separately per model, so a bigger file's load cost is not left out.

## Adoption bar (all must hold)

- Test DER at the dev-selected threshold is **at least 2.0 points lower** than B3's (24.6%).
- At its selected match point, its **share of returning people recognized ≥ B3's**,
  and its **share of impostor scores above the floor ≤ B3's**. A tie counts as no worse.
- Diarize time **≤ 2× B3's**.
- `b6-vox2-lm` is ineligible, whatever it scores.

## Outcomes

- **No winner:** record the table in DECISIONS.md, upload nothing, keep B3.
- **A winner:** a new HF repo named after its weights (the current repo stays frozen), a new
  registry entry and `VoiceprintId`, migration by the Q227 lazy re-embed, and the match point
  re-selected as above.

## Result (2026-11-28)

No winner: keep B3, upload nothing (DECISIONS Q360). Test DER at each dev-locked threshold (0.60 for all):
B3 24.6, B4 24.5, B5 24.6, B6 24.1 (reference). Recognition is 100% recognized with 0% impostors for every model at the locked
0.62/0.08. Time against B3 including model load: B4 1.29×, B5 1.88×, B6 2.37×.
