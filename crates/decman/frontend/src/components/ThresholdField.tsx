import { brand } from "../brand";

const PITCH = 20;
const CELL = 18;
const PILLAR_COLS = 5;
const PILLAR_ROWS = 13;
const PILLAR_GAP = 4;
const ROOF_ROWS = 2;
const GROUND_OVERHANG = 4 * PITCH;
const MARGIN = PITCH;
const COLS = 3 * PILLAR_COLS + 2 * PILLAR_GAP;
const FIELD_X = GROUND_OVERHANG + MARGIN;
const WIDTH = COLS * PITCH + 2 * FIELD_X;
const GROUND_Y = MARGIN + (ROOF_ROWS + PILLAR_ROWS) * PITCH + 6;
const HEIGHT = GROUND_Y + MARGIN + 10;
/** Two of the three members are in, which is enough for the structure to form. */
const LIT_PILLARS = 2;

const cells = [
  ...Array.from({ length: ROOF_ROWS * COLS }, (_, i) => ({
    col: i % COLS,
    row: Math.floor(i / COLS),
    lit: true,
  })),
  ...Array.from({ length: 3 * PILLAR_COLS * PILLAR_ROWS }, (_, i) => {
    const pillar = Math.floor(i / (PILLAR_COLS * PILLAR_ROWS));
    const cell = i % (PILLAR_COLS * PILLAR_ROWS);
    return {
      col: pillar * (PILLAR_COLS + PILLAR_GAP) + (cell % PILLAR_COLS),
      row: ROOF_ROWS + Math.floor(cell / PILLAR_COLS),
      lit: pillar < LIT_PILLARS,
    };
  }),
];

/**
 * The brand's threshold field, drawn for a green ground: three members, two of
 * them in place, holding up one structure. Its proportions are brand rules.
 */
export const ThresholdField = () => (
  <svg viewBox={`0 0 ${WIDTH} ${HEIGHT}`} width="100%" aria-hidden="true">
    {cells.map(({ col, row, lit }) => (
      <rect
        key={`${col}:${row}`}
        // The outline sits inside the cell.
        x={FIELD_X + col * PITCH + (lit ? 0 : 0.75)}
        y={MARGIN + row * PITCH + (lit ? 0 : 0.75)}
        width={lit ? CELL : CELL - 1.5}
        height={lit ? CELL : CELL - 1.5}
        fill={lit ? brand.lime : "none"}
        stroke={lit ? "none" : brand.band}
        strokeWidth={1.5}
      />
    ))}
    <line
      x1={MARGIN}
      x2={WIDTH - MARGIN}
      y1={GROUND_Y}
      y2={GROUND_Y}
      stroke={brand.band}
      strokeWidth={1.5}
    />
    {[0, WIDTH - 10].map((x) =>
      [0, HEIGHT - 10].map((y) => (
        <rect key={`${x}:${y}`} x={x} y={y} width={10} height={10} fill={brand.band} />
      )),
    )}
  </svg>
);
