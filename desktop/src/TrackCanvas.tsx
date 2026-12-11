import { memo, useCallback, useEffect, useRef } from "react";
import type { PreviewResult } from "./api";
import { IconField } from "./components/ui/icons";

interface Props {
  preview: PreviewResult | null;
  running: boolean;
  /** Preview position, or null when the preview cannot be matched to this run. */
  progress: number | null;
  finished?: boolean;
  failed?: boolean;
  className?: string;
}

interface Bounds {
  minLat: number;
  maxLat: number;
  minLon: number;
  maxLon: number;
}

const PATH_CHUNK_SIZE = 64;

interface Geometry {
  preview: PreviewResult;
  w: number;
  h: number;
  project: (lat: number, lon: number) => [number, number];
  points: [number, number][];
  chunks: Path2D[];
  routeSize: number;
}

interface Colors {
  accent: string;
  danger: string;
  bg: string;
  line: string;
  text: string;
}

function boundsOf(rings: [number, number][][]): Bounds | null {
  let minLat = Infinity;
  let maxLat = -Infinity;
  let minLon = Infinity;
  let maxLon = -Infinity;
  for (const ring of rings) {
    for (const [lat, lon] of ring) {
      if (lat < minLat) minLat = lat;
      if (lat > maxLat) maxLat = lat;
      if (lon < minLon) minLon = lon;
      if (lon > maxLon) maxLon = lon;
    }
  }
  return Number.isFinite(minLat) ? { minLat, maxLat, minLon, maxLon } : null;
}

function cssVar(name: string, fallback: string) {
  const v = getComputedStyle(document.documentElement)
    .getPropertyValue(name)
    .trim();
  return v || fallback;
}

function readColors(): Colors {
  return {
    accent: cssVar("--accent", "#087cfa"),
    danger: cssVar("--danger", "#d94a4a"),
    bg: cssVar("--track-bg", "#f1f3f6"),
    line: cssVar("--track-line", "rgba(18,24,38,0.2)"),
    text: cssVar("--text-3", "#9aa0ab"),
  };
}

function TrackCanvas({
  preview,
  running,
  progress,
  finished = false,
  failed = false,
  className,
}: Props) {
  const canvasRef = useRef<HTMLCanvasElement | null>(null);
  const wrapRef = useRef<HTMLDivElement | null>(null);
  const baseRef = useRef<HTMLCanvasElement | null>(null);
  const baseKeyRef = useRef<{ preview: PreviewResult; w: number; h: number; colors: Colors } | null>(null);
  const sizeRef = useRef({ w: 0, h: 0 });
  const geometryRef = useRef<Geometry | null>(null);
  const colorsRef = useRef<Colors | null>(null);
  const displayRef = useRef(progress ?? 0);
  const targetRef = useRef(progress ?? 0);
  const rafRef = useRef(0);
  const reducedRef = useRef(false);
  const lastTsRef = useRef(0);
  const hasProgress = progress !== null;

  const draw = useCallback(() => {
    const canvas = canvasRef.current;
    const wrap = wrapRef.current;
    if (!canvas || !wrap) return;

    // Self-heal the canvas size if the first preview arrives before layout.
    // Without this, a fast initial IPC response can leave the canvas blank
    // until the next resize event.
    if (sizeRef.current.w === 0 || sizeRef.current.h === 0) {
      const rect = wrap.getBoundingClientRect();
      if (rect.width === 0 || rect.height === 0) return;
      const dpr = Math.min(window.devicePixelRatio || 1, 2.5);
      const w = rect.width;
      const h = rect.height;
      sizeRef.current = { w, h };
      canvas.width = Math.round(w * dpr);
      canvas.height = Math.round(h * dpr);
      canvas.style.width = `${w}px`;
      canvas.style.height = `${h}px`;
      const initial = canvas.getContext("2d");
      if (initial) initial.setTransform(dpr, 0, 0, dpr, 0, 0);
      colorsRef.current = readColors();
    }

    const { w, h } = sizeRef.current;
    const ctx = canvas.getContext("2d");
    if (!ctx) return;

    if (!colorsRef.current) colorsRef.current = readColors();
    const c = colorsRef.current;

    ctx.clearRect(0, 0, w, h);
    ctx.lineJoin = "round";
    ctx.lineCap = "round";

    const p = preview;
    if (!p || !p.ok || p.points.length < 2) {
      if (baseRef.current && baseKeyRef.current) {
        const base = baseRef.current;
        base.getContext("2d")?.clearRect(0, 0, base.width, base.height);
        baseKeyRef.current = null;
      }
      return;
    }

    let geometry = geometryRef.current;
    if (!geometry || geometry.preview !== p || geometry.w !== w || geometry.h !== h) {
      const b = boundsOf([p.fence, p.points]);
      if (!b) return;
      const pad = Math.max(26, Math.min(w, h) * 0.14);
      const cos = Math.cos((((b.minLat + b.maxLat) / 2) * Math.PI) / 180);
      const spanLon = Math.max(1e-7, (b.maxLon - b.minLon) * cos);
      const spanLat = Math.max(1e-7, b.maxLat - b.minLat);
      const scale = Math.min((w - pad * 2) / spanLon, (h - pad * 2) / spanLat);
      const project = (lat: number, lon: number): [number, number] => [
        w / 2 + (lon - (b.minLon + b.maxLon) / 2) * cos * scale,
        h / 2 - (lat - (b.minLat + b.maxLat) / 2) * scale,
      ];
      const points = p.points.map(([lat, lon]) => project(lat, lon));
      // Cache fixed-size paths instead of rebuilding all completed segments
      // in JavaScript on every animation frame.
      const chunks: Path2D[] = [];
      for (let start = 0; start + PATH_CHUNK_SIZE < points.length; start += PATH_CHUNK_SIZE) {
        const path = new Path2D();
        path.moveTo(...points[start]);
        for (let i = start + 1; i <= start + PATH_CHUNK_SIZE; i++) {
          path.lineTo(...points[i]);
        }
        chunks.push(path);
      }
      geometry = { preview: p, w, h, project, points, chunks,
        routeSize: Math.hypot(spanLon * scale, spanLat * scale) };
      geometryRef.current = geometry;
    }
    const { project, points, chunks, routeSize } = geometry;

    // The fence and route preview only change with geometry, size or theme.
    // Keep them on a separate layer while progress is interpolated above it.
    const base = baseRef.current;
    const key = baseKeyRef.current;
    if (base && (!key || key.preview !== p || key.w !== w || key.h !== h || key.colors !== c)) {
      base.width = canvas.width;
      base.height = canvas.height;
      const bg = base.getContext("2d");
      if (bg) {
        const dpr = canvas.width / w;
        bg.setTransform(dpr, 0, 0, dpr, 0, 0);
        bg.lineJoin = "round";
        bg.lineCap = "round";
        if (p.fence.length >= 3) {
          bg.beginPath();
          p.fence.forEach(([lat, lon], i) => {
            const [x, y] = project(lat, lon);
            if (i === 0) bg.moveTo(x, y); else bg.lineTo(x, y);
          });
          bg.closePath();
          bg.strokeStyle = c.line;
          bg.lineWidth = 0.8;
          bg.setLineDash([3, 5]);
          bg.stroke();
          bg.setLineDash([]);
        }
        // Backend-supplied lane estimates are visual reference only.
        for (const lane of p.trackLanes ?? []) {
          if (lane.length < 2) continue;
          bg.beginPath();
          lane.forEach(([lat, lon], i) => {
            const [x, y] = project(lat, lon);
            if (i === 0) bg.moveTo(x, y); else bg.lineTo(x, y);
          });
          bg.closePath();
          bg.strokeStyle = c.line;
          bg.globalAlpha = 0.35;
          bg.lineWidth = 0.7;
          bg.stroke();
        }
        bg.globalAlpha = 1;
        const trace = (end: number) => {
          bg.beginPath();
          for (let i = 0; i < end; i++) {
            const [x, y] = points[i];
            if (i === 0) bg.moveTo(x, y); else bg.lineTo(x, y);
          }
        };
        // One generated lap provides a quiet neutral reference; the sampled
        // preview points remain unchanged for the progress layer.
        const [sx, sy] = points[0];
        let lapEnd = p.points.length;
        let departed = false;
        for (let i = 1; i < p.points.length; i++) {
          const [x, y] = points[i];
          const distance = Math.hypot(x - sx, y - sy);
          if (distance > routeSize * 0.3) departed = true;
          if (departed && distance < routeSize * 0.08) { lapEnd = i + 1; break; }
        }
        trace(lapEnd);
        bg.strokeStyle = c.text;
        bg.globalAlpha = 0.6;
        bg.lineWidth = 1.8;
        bg.stroke();
        trace(p.points.length);
        bg.globalAlpha = 0.12;
        bg.lineWidth = 0.7;
        bg.stroke();
        bg.globalAlpha = 1;
      }
      baseKeyRef.current = { preview: p, w, h, colors: c };
    }

    // Don't place a marker on a preview that cannot be matched to the run.
    if (!hasProgress) return;

    // ---------------------------------------------------------- progress route
    const frac = Math.max(0, Math.min(1, displayRef.current));
    const lastF = frac * (p.points.length - 1);
    const lastI = Math.floor(lastF);
    const progressColor = failed ? c.danger : c.accent;

    ctx.strokeStyle = progressColor;
    ctx.lineWidth = 2.25;
    const completeChunks = Math.floor(lastI / PATH_CHUNK_SIZE);
    for (let i = 0; i < completeChunks; i++) ctx.stroke(chunks[i]);
    const start = completeChunks * PATH_CHUNK_SIZE;
    ctx.beginPath();
    ctx.moveTo(...points[start]);
    for (let i = start + 1; i <= lastI; i++) ctx.lineTo(...points[i]);

    // Draw the partial segment even before the first whole point is reached.
    const [ax, ay] = points[lastI];
    const [bx, by] = points[Math.min(lastI + 1, points.length - 1)];
    const t = lastF - lastI;
    const px = ax + (bx - ax) * t;
    const py = ay + (by - ay) * t;
    ctx.lineTo(px, py);
    ctx.stroke();

    ctx.beginPath();
    ctx.arc(px, py, 6, 0, Math.PI * 2);
    ctx.fillStyle = c.bg;
    ctx.fill();
    ctx.strokeStyle = progressColor;
    ctx.lineWidth = 2.4;
    ctx.stroke();
    ctx.beginPath();
    ctx.arc(px, py, 2.3, 0, Math.PI * 2);
    ctx.fillStyle = progressColor;
    ctx.fill();
  }, [preview, finished, failed, hasProgress]);

  const startLoop = useCallback(() => {
    if (rafRef.current) return;
    lastTsRef.current = 0;
    const tick = (ts: number) => {
      const target = targetRef.current;
      const current = displayRef.current;
      const diff = target - current;
      if (Math.abs(diff) < 0.000001) {
        displayRef.current = target;
        draw();
        lastTsRef.current = ts;
        rafRef.current = 0;
        return;
      }
      const dt = lastTsRef.current ? Math.min(48, ts - lastTsRef.current) : 16;
      const factor = 1 - Math.exp(-dt / 220);
      displayRef.current = current + diff * factor;
      lastTsRef.current = ts;
      draw();
      rafRef.current = requestAnimationFrame(tick);
    };
    rafRef.current = requestAnimationFrame(tick);
  }, [draw]);

  // watch the theme attribute so a theme switch repaints the canvas
  useEffect(() => {
    const mo = new MutationObserver(() => {
      colorsRef.current = readColors();
      draw();
    });
    mo.observe(document.documentElement, {
      attributes: true,
      attributeFilter: ["data-prefers-color-scheme"],
    });
    return () => mo.disconnect();
  }, [draw]);

  // reduced motion: no interpolation, no pulse loop
  useEffect(() => {
    const mq = window.matchMedia("(prefers-reduced-motion: reduce)");
    const apply = () => {
      reducedRef.current = mq.matches;
      if (mq.matches) {
        cancelAnimationFrame(rafRef.current);
        rafRef.current = 0;
        displayRef.current = targetRef.current;
        draw();
      }
    };
    apply();
    mq.addEventListener("change", apply);
    return () => mq.removeEventListener("change", apply);
  }, [draw, startLoop]);

  // size management
  useEffect(() => {
    const wrap = wrapRef.current;
    const canvas = canvasRef.current;
    if (!wrap || !canvas) return;

    const resize = () => {
      const rect = wrap.getBoundingClientRect();
      if (rect.width === 0 || rect.height === 0) return;
      const dpr = Math.min(window.devicePixelRatio || 1, 2.5);
      const w = rect.width;
      const h = rect.height;
      sizeRef.current = { w, h };
      canvas.width = Math.round(w * dpr);
      canvas.height = Math.round(h * dpr);
      canvas.style.width = `${w}px`;
      canvas.style.height = `${h}px`;
      const ctx = canvas.getContext("2d");
      if (ctx) ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
      colorsRef.current = readColors();
      draw();
    };

    resize();
    const ro = new ResizeObserver(resize);
    ro.observe(wrap);
    return () => ro.disconnect();
  }, [draw]);

  useEffect(() => {
    if (progress === null) {
      cancelAnimationFrame(rafRef.current);
      rafRef.current = 0;
      displayRef.current = 0;
      targetRef.current = 0;
      draw();
      return;
    }
    targetRef.current = progress;
    if (reducedRef.current) {
      displayRef.current = progress;
      draw();
      return;
    }
    startLoop();
  }, [progress, startLoop, draw]);

  useEffect(() => {
    if (reducedRef.current) {
      draw();
      return;
    }
    startLoop();
  }, [running, startLoop, draw]);

  useEffect(() => {
    draw();
    // A second paint after layout settles covers the "preview beat layout"
    // race without introducing a React render on every frame.
    const t = window.setTimeout(() => draw(), 180);
    return () => window.clearTimeout(t);
  }, [preview, finished, failed, draw]);

  useEffect(() => {
    return () => {
      cancelAnimationFrame(rafRef.current);
      rafRef.current = 0;
    };
  }, [draw]);

  const empty = !preview || !preview.ok || preview.points.length < 2;

  return (
    <div
      ref={wrapRef}
      className={["track-canvas", className ?? ""].filter(Boolean).join(" ")}
    >
      <canvas ref={baseRef} className="track-base" aria-hidden="true" />
      <canvas
        ref={canvasRef}
        role="img"
        aria-label={
          empty
            ? "轨迹预览：暂无数据"
            : progress === null
              ? "轨迹预览，暂无法对应本次记录"
              : `轨迹预览，已显示 ${Math.round(progress * 100)}% 的预览路线`
        }
      />
      {empty && (
        <div className="track-empty">
          <span className="track-empty-icon">
            <IconField size={24} />
          </span>
          <span className="track-empty-title">
            {preview?.message || "轨迹预览暂不可用"}
          </span>
          <span className="track-empty-sub">
            场地和参数就绪后可查看预览
          </span>
        </div>
      )}
    </div>
  );
}

export default memo(TrackCanvas);
