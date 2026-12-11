/**
 * Map confirmed source points to the backend's downsampled preview.
 * A null result means that the preview cannot be matched to this run.
 */
export function previewPointProgress(preview, run) {
  if (!preview?.ok || preview.points.length < 2) return null;
  if (!run) return 0;

  const count = preview.count;
  if (!Number.isInteger(count) || count < 2 || run.pointsTotal !== count ||
      !Number.isFinite(run.pointsDone)) return null;

  // preview() samples source indices 0, step, 2*step, ...
  const step = Math.max(1, Math.floor(count / 600));
  const lastSample = preview.points.length - 1;
  if (lastSample !== Math.floor((count - 1) / step)) return null;
  const confirmedIndex = Math.max(0, Math.min(count - 1, Math.floor(run.pointsDone) - 1));
  return Math.min(1, confirmedIndex / (step * lastSample));
}
