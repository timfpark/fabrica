import {
  DEFAULT_THROUGHPUT_VIEWBOX_HEIGHT as height,
  DEFAULT_THROUGHPUT_VIEWBOX_WIDTH as width,
} from "./throughputGeometry";
import styles from "./ThroughputBarChart.module.css";

export interface TrendPoint {
  readonly label: string;
  readonly tick: string;
  readonly value: number | null;
  readonly sparse: boolean;
  readonly partial: boolean;
}

export function ScorecardTrend({
  label,
  points,
  selected,
  onSelect,
}: {
  label: string;
  points: readonly TrendPoint[];
  selected: number;
  onSelect: (index: number) => void;
}) {
  const peak = Math.max(...points.map((point) => point.value ?? 0)) || 1;
  const step = width / points.length;
  const x = (index: number) => (index + 0.5) * step;
  const y = (value: number) => height - 6 - ((height - 12) * value) / peak;

  return (
    <div className={styles["chartWrap"]}>
      <div className={styles["plotGrid"]}>
        <div className={styles["yAxis"]}>
          <span>{Number(peak.toPrecision(3))}</span>
          <span>0</span>
        </div>
        <div className={styles["plotColumn"]}>
          <svg
            role="img"
            aria-label={label}
            className={styles["svg"]}
            viewBox={`0 0 ${width} ${height}`}
            preserveAspectRatio="none"
          >
            <line
              className={styles["gridLine"]}
              x1={0}
              x2={width}
              y1={y(0)}
              y2={y(0)}
            />
            <rect
              className={styles["slotHighlight"]}
              x={selected * step}
              width={step}
              height={height}
            />
            {points.map(({ value, sparse, partial }, index) => {
              const previous = points[index - 1];
              if (value === null) return null;
              return (
                <g key={index}>
                  {!sparse &&
                    !partial &&
                    previous &&
                    !previous.sparse &&
                    !previous.partial &&
                    previous.value !== null && (
                      <line
                        className={styles["trendLine"]}
                        x1={x(index - 1)}
                        y1={y(previous.value)}
                        x2={x(index)}
                        y2={y(value)}
                      />
                    )}
                  <circle
                    cx={x(index)}
                    cy={y(value)}
                    r={index === selected ? 4 : 2.5}
                    className={
                      sparse || partial
                        ? styles["isolatedPoint"]
                        : styles["trendPoint"]
                    }
                  />
                </g>
              );
            })}
            {points.map((point, index) => (
              <rect
                key={index}
                className={styles["hitTarget"]}
                x={index * step}
                width={step}
                height={height}
                onPointerEnter={() => onSelect(index)}
                onClick={() => onSelect(index)}
              >
                <title>{point.label}</title>
              </rect>
            ))}
          </svg>
          <div className={styles["xAxis"]}>
            <span>{points[0]?.tick}</span>
            <span>UTC</span>
            <span className={styles["xTickEnd"]}>{points.at(-1)?.tick}</span>
          </div>
        </div>
      </div>
      <input
        type="range"
        min={1}
        max={points.length}
        value={selected + 1}
        aria-label={`Inspect ${label}`}
        aria-valuetext={points[selected]?.label}
        onChange={(event) => onSelect(event.currentTarget.valueAsNumber - 1)}
      />
    </div>
  );
}
