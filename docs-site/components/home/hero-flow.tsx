"use client";

import {
  motion,
  useMotionValue,
  useReducedMotion,
  useSpring,
  useTransform,
} from "motion/react";
import { useEffect } from "react";
import { EASE_OUT } from "@/components/home/motion-primitives";

const CX = 230;
const HW = 170;
const HH = 85;
const T = 10;

const LAYERS = {
  cloud: 120,
  ring: 240,
  local: 360,
} as const;

function top(cy: number, hw = HW, hh = HH, cx = CX) {
  return `M${cx - hw} ${cy} L${cx} ${cy - hh} L${cx + hw} ${cy} L${cx} ${cy + hh} Z`;
}

function side(cy: number, hw = HW, hh = HH, cx = CX, t = T) {
  return `M${cx - hw} ${cy} L${cx - hw} ${cy + t} L${cx} ${cy + hh + t} L${cx + hw} ${cy + t} L${cx + hw} ${cy}`;
}

/** Small isometric box, used for buckets on the cloud plane and files on the local plane. */
function IsoBox({
  x,
  y,
  w,
  h,
  stroke,
  fill = "#0d0b12",
}: {
  x: number;
  y: number;
  w: number;
  h: number;
  stroke: string;
  fill?: string;
}) {
  const hw = w / 2;
  const hh = w / 4;
  return (
    <g>
      <path
        d={`M${x - hw} ${y} L${x - hw} ${y - h} L${x} ${y - h - hh} L${x + hw} ${y - h} L${x + hw} ${y} L${x} ${y + hh} Z`}
        fill={fill}
        stroke={stroke}
        strokeWidth="1"
      />
      <path
        d={`M${x - hw} ${y - h} L${x} ${y - h + hh} L${x + hw} ${y - h} M${x} ${y - h + hh} L${x} ${y + hh}`}
        stroke={stroke}
        strokeWidth="1"
        fill="none"
      />
    </g>
  );
}

/** Isometric grid lines clipped to a plane. */
function PlaneGrid({ cy, id }: { cy: number; id: string }) {
  const lines: string[] = [];
  for (let i = 1; i < 6; i++) {
    const f = i / 6;
    // lines parallel to the top-left → bottom-right edge
    const ax = CX - HW + HW * f;
    const ay = cy - HH * f;
    lines.push(`M${ax} ${ay} L${ax + HW} ${ay + HH}`);
    // lines parallel to the bottom-left → top-right edge
    const bx = CX - HW + HW * f;
    const by = cy + HH * f;
    lines.push(`M${bx} ${by} L${bx + HW} ${by - HH}`);
  }
  return (
    <g clipPath={`url(#${id})`}>
      <path d={lines.join(" ")} stroke="#ffffff" strokeOpacity="0.045" strokeWidth="1" />
    </g>
  );
}

const PACKET_LANES = [
  { x: 175, dir: "up" as const, delay: 0, dur: 3.4 },
  { x: 230, dir: "down" as const, delay: 1.2, dur: 3.8 },
  { x: 285, dir: "up" as const, delay: 0.6, dur: 3.1 },
  { x: 205, dir: "up" as const, delay: 2.1, dur: 3.6 },
  { x: 258, dir: "down" as const, delay: 2.8, dur: 4.1 },
];

/**
 * Hero visual: three stacked isometric planes — the local disk, supaS3's
 * 64 MiB streaming ring, and the cloud buckets — with data packets crossing
 * between them. Layers drift with the pointer at different depths.
 */
export function HeroFlow({
  labels,
}: {
  labels: { cloud: string; cloudSub: string; ring: string; ringSub: string; local: string; localSub: string };
}) {
  const reduce = useReducedMotion();
  const px = useMotionValue(0);
  const py = useMotionValue(0);
  const sx = useSpring(px, { stiffness: 60, damping: 18, mass: 0.6 });
  const sy = useSpring(py, { stiffness: 60, damping: 18, mass: 0.6 });

  const cloudX = useTransform(sx, (v) => v * 16);
  const cloudY = useTransform(sy, (v) => v * 10);
  const ringX = useTransform(sx, (v) => v * 8);
  const ringY = useTransform(sy, (v) => v * 5);
  const localX = useTransform(sx, (v) => v * 2);
  const localY = useTransform(sy, (v) => v * 1.5);

  useEffect(() => {
    if (reduce) return;
    const fine = window.matchMedia("(pointer: fine)").matches;
    if (!fine) return;
    const onMove = (e: PointerEvent) => {
      px.set(e.clientX / window.innerWidth - 0.5);
      py.set(e.clientY / window.innerHeight - 0.5);
    };
    window.addEventListener("pointermove", onMove, { passive: true });
    return () => window.removeEventListener("pointermove", onMove);
  }, [reduce, px, py]);

  const enter = (i: number) => ({
    initial: { opacity: 0, y: 24 },
    animate: { opacity: 1, y: 0 },
    transition: { duration: 1.2, ease: EASE_OUT, delay: 0.35 + i * 0.14 },
  });

  const labelRows = [
    { cy: LAYERS.cloud, title: labels.cloud, sub: labels.cloudSub, accent: false },
    { cy: LAYERS.ring, title: labels.ring, sub: labels.ringSub, accent: true },
    { cy: LAYERS.local, title: labels.local, sub: labels.localSub, accent: false },
  ];

  return (
    <svg
      viewBox="0 0 560 480"
      fill="none"
      role="img"
      aria-label={`${labels.local} → ${labels.ring} → ${labels.cloud}`}
      className="h-auto w-full overflow-visible"
    >
      <defs>
        {(["cloud", "ring", "local"] as const).map((k) => (
          <clipPath key={k} id={`s3-plane-${k}`}>
            <path d={top(LAYERS[k])} />
          </clipPath>
        ))}
        <radialGradient id="s3-ring-glow" cx="50%" cy="50%" r="50%">
          <stop offset="0%" stopColor="#f97316" stopOpacity="0.42" />
          <stop offset="55%" stopColor="#f97316" stopOpacity="0.08" />
          <stop offset="100%" stopColor="#f97316" stopOpacity="0" />
        </radialGradient>
        <linearGradient id="s3-ring-top" x1="0" y1="0" x2="1" y2="1">
          <stop offset="0%" stopColor="#1c120c" />
          <stop offset="100%" stopColor="#0c0a10" />
        </linearGradient>
        <linearGradient id="s3-lane" x1="0" y1="0" x2="0" y2="1">
          <stop offset="0%" stopColor="#f97316" stopOpacity="0" />
          <stop offset="50%" stopColor="#f97316" stopOpacity="0.35" />
          <stop offset="100%" stopColor="#f97316" stopOpacity="0" />
        </linearGradient>
      </defs>

      {/* Ambient glow under the ring */}
      <ellipse cx={CX} cy={LAYERS.ring + 6} rx="250" ry="150" fill="url(#s3-ring-glow)" />

      {/* LOCAL plane (front, bottom) */}
      <motion.g style={{ x: localX, y: localY }}>
      <motion.g {...enter(2)}>
        <path d={side(LAYERS.local)} stroke="#2a2735" strokeWidth="1" fill="#09080d" />
        <path d={top(LAYERS.local)} fill="#0b0a10" stroke="#34303f" strokeWidth="1" />
        <PlaneGrid cy={LAYERS.local} id="s3-plane-local" />
        <IsoBox x={150} y={LAYERS.local + 6} w={34} h={10} stroke="#3a3647" />
        <IsoBox x={192} y={LAYERS.local + 26} w={34} h={14} stroke="#3a3647" />
        <IsoBox x={270} y={LAYERS.local + 22} w={34} h={8} stroke="#3a3647" />
        <IsoBox x={310} y={LAYERS.local + 2} w={34} h={12} stroke="#3a3647" />
      </motion.g>
      </motion.g>

      {/* Packet lanes (drawn between planes so they read as crossing the stack) */}
      <g>
        {PACKET_LANES.map((lane) => (
          <line
            key={`lane-${lane.x}`}
            x1={lane.x}
            y1={LAYERS.local}
            x2={lane.x}
            y2={LAYERS.cloud}
            stroke="url(#s3-lane)"
            strokeWidth="1"
            strokeDasharray="2 5"
          />
        ))}
        {!reduce
          ? PACKET_LANES.map((lane, i) => {
              const from = lane.dir === "up" ? LAYERS.local : LAYERS.cloud;
              const to = lane.dir === "up" ? LAYERS.cloud : LAYERS.local;
              const color = lane.dir === "up" ? "#fb923c" : "#f4f4f5";
              return (
                <g key={`pk-${i}`}>
                  <rect x={-2.5} y={-5} width="5" height="10" rx="1.5" fill={color} opacity="0">
                    <animateMotion
                      dur={`${lane.dur}s`}
                      begin={`${lane.delay}s`}
                      repeatCount="indefinite"
                      path={`M${lane.x} ${from} L${lane.x} ${to}`}
                      keyPoints="0;1"
                      keyTimes="0;1"
                      calcMode="spline"
                      keySplines="0.45 0 0.2 1"
                    />
                    <animate
                      attributeName="opacity"
                      values="0;1;1;0"
                      keyTimes="0;0.15;0.8;1"
                      dur={`${lane.dur}s`}
                      begin={`${lane.delay}s`}
                      repeatCount="indefinite"
                    />
                  </rect>
                </g>
              );
            })
          : null}
      </g>

      {/* RING plane (middle) */}
      <motion.g style={{ x: ringX, y: ringY }}>
      <motion.g {...enter(1)}>
        <path d={side(LAYERS.ring)} stroke="#7c2d12" strokeWidth="1" fill="#120c0a" />
        <path d={top(LAYERS.ring)} fill="url(#s3-ring-top)" stroke="#f97316" strokeWidth="1.3" />
        <PlaneGrid cy={LAYERS.ring} id="s3-plane-ring" />
        <ellipse
          cx={CX}
          cy={LAYERS.ring}
          rx="104"
          ry="52"
          stroke="#f97316"
          strokeOpacity="0.9"
          strokeWidth="1.4"
          strokeDasharray="10 7"
          className="s3-ring-spin"
        />
        <ellipse cx={CX} cy={LAYERS.ring} rx="70" ry="35" stroke="#fdba74" strokeOpacity="0.35" strokeWidth="1" />
        <ellipse cx={CX} cy={LAYERS.ring} rx="34" ry="17" fill="#f97316" fillOpacity="0.14" stroke="#fb923c" strokeOpacity="0.6" />
      </motion.g>
      </motion.g>

      {/* CLOUD plane (back, top) */}
      <motion.g style={{ x: cloudX, y: cloudY }}>
      <motion.g {...enter(0)}>
        <path d={side(LAYERS.cloud)} stroke="#2a2735" strokeWidth="1" fill="#09080d" />
        <path d={top(LAYERS.cloud)} fill="#0b0a10" stroke="#3a3647" strokeWidth="1" />
        <PlaneGrid cy={LAYERS.cloud} id="s3-plane-cloud" />
        <IsoBox x={160} y={LAYERS.cloud + 4} w={44} h={22} stroke="#4a4458" />
        <IsoBox x={230} y={LAYERS.cloud + 30} w={44} h={28} stroke="#f97316" fill="#140d0a" />
        <IsoBox x={300} y={LAYERS.cloud + 4} w={44} h={18} stroke="#4a4458" />
      </motion.g>
      </motion.g>

      {/* Leader labels */}
      {labelRows.map((row, i) => (
        <motion.g
          key={row.title}
          initial={{ opacity: 0, x: -8 }}
          animate={{ opacity: 1, x: 0 }}
          transition={{ duration: 0.9, ease: EASE_OUT, delay: 0.9 + i * 0.12 }}
        >
          <line
            x1={CX + HW + 6}
            y1={row.cy}
            x2={CX + HW + 26}
            y2={row.cy}
            stroke={row.accent ? "#f97316" : "#52525b"}
            strokeWidth="1"
          />
          <circle cx={CX + HW + 4} cy={row.cy} r="2" fill={row.accent ? "#f97316" : "#71717a"} />
          <text
            x={CX + HW + 32}
            y={row.cy - 3}
            className="s3-flow-title"
            fill={row.accent ? "#fb923c" : "#e4e4e7"}
            fontSize="11"
            letterSpacing="1.4"
            style={{ fontFamily: "var(--font-geist-mono), ui-monospace, monospace" }}
          >
            {row.title}
          </text>
          <text
            x={CX + HW + 32}
            y={row.cy + 12}
            className="s3-flow-sub"
            fill="#71717a"
            fontSize="10"
            letterSpacing="0.6"
            style={{ fontFamily: "var(--font-geist-mono), ui-monospace, monospace" }}
          >
            {row.sub}
          </text>
        </motion.g>
      ))}
    </svg>
  );
}
