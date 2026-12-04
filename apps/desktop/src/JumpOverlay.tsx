import { useEffect, useState } from "react";
import { isTauri } from "./bridge";

interface JumpFxPayload {
  color: string;
  startX: number;
  startY: number;
  targetRect: [number, number, number, number];
  viewportWidth: number;
  viewportHeight: number;
}

export function computeArcPath(
  sx: number,
  sy: number,
  tx: number,
  ty: number
): string {
  const mx = (sx + tx) / 2;
  const dy = Math.abs(ty - sy);
  const cy = Math.min(sy, ty) - Math.max(40, Math.min(140, dy * 0.25));
  return `M ${sx.toFixed(1)} ${sy.toFixed(1)} Q ${mx.toFixed(1)} ${cy.toFixed(1)} ${tx.toFixed(1)} ${ty.toFixed(1)}`;
}

export function JumpOverlay() {
  const [fx, setFx] = useState<(JumpFxPayload & { key: number }) | null>(null);

  useEffect(() => {
    if (!isTauri()) return;
    let unlisten: (() => void) | undefined;
    let clearTimer: number | undefined;

    import("@tauri-apps/api/event")
      .then(({ listen }) =>
        listen<JumpFxPayload>("island:jump-fx", (ev) => {
          window.clearTimeout(clearTimer);
          setFx({ ...ev.payload, key: Date.now() });
          clearTimer = window.setTimeout(() => setFx(null), 1020);
        })
      )
      .then((fn) => {
        unlisten = fn;
      });

    return () => {
      window.clearTimeout(clearTimer);
      unlisten?.();
    };
  }, []);

  if (!fx) {
    return null;
  }

  const [l, t, r, b] = fx.targetRect;
  const rw = Math.max(24, r - l);
  const rh = Math.max(24, b - t);
  const cx = l + rw / 2;
  const cy = t + rh / 2;
  const pathD = computeArcPath(fx.startX, fx.startY, cx, cy);

  return (
    <div
      key={fx.key}
      style={{
        position: "fixed",
        inset: 0,
        pointerEvents: "none",
        background: "transparent",
        overflow: "hidden",
      }}
    >
      <style>{`
        @keyframes jumpDotFly {
          0%   { offset-distance: 0%;   opacity: 0;   transform: scale(0.6); }
          12%  { opacity: 1; transform: scale(1.15); }
          85%  { opacity: 1; transform: scale(1.0); }
          100% { offset-distance: 100%; opacity: 0;   transform: scale(0.5); }
        }
        @keyframes jumpRingGlow {
          0%   { opacity: 0; stroke-width: 5px; }
          45%  { opacity: 0; }
          62%  { opacity: 0.92; stroke-width: 3.5px; }
          100% { opacity: 0; stroke-width: 1.5px; }
        }
      `}</style>
      <svg
        width={fx.viewportWidth}
        height={fx.viewportHeight}
        viewBox={`0 0 ${fx.viewportWidth} ${fx.viewportHeight}`}
        style={{ position: "absolute", inset: 0, width: "100%", height: "100%" }}
      >
        <rect
          x={l + 2}
          y={t + 2}
          width={Math.max(0, rw - 4)}
          height={Math.max(0, rh - 4)}
          rx={12}
          ry={12}
          fill="none"
          stroke={fx.color}
          style={{
            filter: `drop-shadow(0 0 10px ${fx.color})`,
            animation: "jumpRingGlow 980ms cubic-bezier(.22,1,.36,1) both",
          }}
        />
      </svg>
      <div
        style={{
          position: "absolute",
          left: 0,
          top: 0,
          width: 14,
          height: 14,
          borderRadius: "50%",
          background: fx.color,
          boxShadow: `0 0 14px ${fx.color}, 0 0 4px #ffffff`,
          offsetPath: `path("${pathD}")`,
          animation: "jumpDotFly 500ms cubic-bezier(.25,.9,.35,1) both",
        }}
      />
    </div>
  );
}
