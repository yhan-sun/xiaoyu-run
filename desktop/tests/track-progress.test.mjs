import test from "node:test";
import assert from "node:assert/strict";
import { previewPointProgress } from "../src/track-progress.mjs";

const preview = (count) => {
  const step = Math.max(1, Math.floor(count / 600));
  return { ok: true, count, points: Array.from({ length: Math.ceil(count / step) }, () => [0, 0]) };
};

test("the preview follows confirmed source points rather than distance", () => {
  const p = preview(690);
  assert.equal(previewPointProgress(p, null), 0);
  assert.equal(previewPointProgress(p, { pointsTotal: 690, pointsDone: 1 }), 0);
  assert.equal(previewPointProgress(p, { pointsTotal: 690, pointsDone: 346 }), 345 / 689);
  assert.equal(previewPointProgress(p, { pointsTotal: 690, pointsDone: 690 }), 1);
});

test("maps sampled source indices and clamps the unsampled tail", () => {
  const p = preview(1202);
  assert.equal(previewPointProgress(p, { pointsTotal: 1202, pointsDone: 601 }), 0.5);
  assert.equal(previewPointProgress(p, { pointsTotal: 1202, pointsDone: 1202 }), 1);
  assert.equal(previewPointProgress(p, { pointsTotal: 1202, pointsDone: -1 }), 0);
});

test("does not claim correspondence when the preview cannot match the run", () => {
  assert.equal(previewPointProgress(preview(690), { pointsTotal: 691, pointsDone: 300 }), null);
  assert.equal(previewPointProgress({ ...preview(1202), points: [[0, 0], [1, 1]] }, { pointsTotal: 1202, pointsDone: 300 }), null);
  assert.equal(previewPointProgress(preview(690), { pointsTotal: 690, pointsDone: NaN }), null);
});
