import { useEffect, useRef } from "react";
import uPlot from "uplot";
import "uplot/dist/uPlot.min.css";

interface Props {
  /** Unix seconds of values[0]. */
  start: number;
  /** Seconds between values. */
  step: number;
  values: Array<number | null>;
  color?: string;
  height?: number;
  /** Fix the y axis minimum at 0 (default) or fit it to the data. */
  zeroBased?: boolean;
  /** Fixed y maximum, e.g. 1 for ratios. */
  yMax?: number;
  label?: string;
}

/** Axis-less line chart; null values leave gaps. */
export function Sparkline({
  start,
  step,
  values,
  color = "#60a5fa",
  height = 38,
  zeroBased = true,
  yMax,
  label,
}: Props) {
  const host = useRef<HTMLDivElement>(null);
  const hasData = values.some((v) => v != null);

  useEffect(() => {
    const el = host.current;
    if (!el || !hasData) return;
    const xs = values.map((_, i) => start + i * step);
    const plot = new uPlot(
      {
        width: Math.max(el.clientWidth, 40),
        height,
        padding: [3, 0, 3, 0],
        legend: { show: false },
        cursor: { show: false },
        select: { show: false, left: 0, top: 0, width: 0, height: 0 },
        scales: {
          x: { time: false },
          y: {
            range: (_u, min, max) => {
              const hi = yMax ?? (max <= 0 ? 1 : max * 1.15);
              return [zeroBased ? 0 : Math.min(min, hi), hi];
            },
          },
        },
        axes: [{ show: false }, { show: false }],
        series: [
          {},
          {
            stroke: color,
            width: 1.5,
            fill: `${color}26`,
            spanGaps: false,
            points: { show: false },
          },
        ],
      },
      [xs, values],
      el,
    );
    const ro = new ResizeObserver(() => plot.setSize({ width: Math.max(el.clientWidth, 40), height }));
    ro.observe(el);
    return () => {
      ro.disconnect();
      plot.destroy();
    };
  }, [values, start, step, color, height, zeroBased, yMax, hasData]);

  if (!hasData) {
    return (
      <div className="spark spark-empty faint" style={{ height }}>
        no data
      </div>
    );
  }
  return <div ref={host} className="spark" style={{ height }} role="img" aria-label={label ?? "trend"} />;
}
