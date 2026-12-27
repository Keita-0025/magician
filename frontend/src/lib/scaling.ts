const MIN_SERVINGS = 0.5;
const MAX_SERVINGS = 20;
const STEP_SERVINGS = 0.5;

const COOKING_FRACTIONS: ReadonlyArray<readonly [number, string]> = [
  [0.25, '1/4'],
  [1 / 3, '1/3'],
  [0.5, '1/2'],
  [2 / 3, '2/3'],
  [0.75, '3/4'],
];

const INTEGER_TOLERANCE = 0.02;
const FRACTION_TOLERANCE = 0.025;

export function clampServings(value: number): number {
  if (!Number.isFinite(value)) {
    return 1;
  }
  const bounded = Math.min(MAX_SERVINGS, Math.max(MIN_SERVINGS, value));
  return Math.round(bounded / STEP_SERVINGS) * STEP_SERVINGS;
}

export function scaleAmount(
  amount: number | null,
  baseServings: number,
  targetServings: number,
): number | null {
  if (amount === null || !Number.isFinite(amount)) {
    return null;
  }
  if (!Number.isFinite(baseServings) || baseServings <= 0) {
    return amount;
  }
  if (!Number.isFinite(targetServings) || targetServings <= 0) {
    return amount;
  }
  const scaled = (amount * targetServings) / baseServings;
  return Math.round(scaled * 10000) / 10000;
}

export function formatScaledAmount(value: number | null): string {
  if (value === null || !Number.isFinite(value)) {
    return '';
  }
  if (value <= 0) {
    return '0';
  }

  if (value < 0.05) {
    const roundedTwoDecimals = Math.max(0.01, Math.round(value * 100) / 100);
    return roundedTwoDecimals.toFixed(2).replace(/\.?0+$/, '');
  }

  const nearestInt = Math.round(value);
  if (nearestInt > 0 && Math.abs(value - nearestInt) < INTEGER_TOLERANCE) {
    return String(nearestInt);
  }

  const whole = Math.floor(value);
  const frac = value - whole;

  let bestLabel: string | null = null;
  let bestDiff = FRACTION_TOLERANCE;
  for (const [target, label] of COOKING_FRACTIONS) {
    const diff = Math.abs(frac - target);
    if (diff <= bestDiff) {
      bestDiff = diff;
      bestLabel = label;
    }
  }

  if (bestLabel !== null) {
    return whole > 0 ? `${whole}と${bestLabel}` : bestLabel;
  }

  const roundedOneDecimal = Math.round(value * 10) / 10;
  if (Number.isInteger(roundedOneDecimal)) {
    return String(roundedOneDecimal);
  }
  return roundedOneDecimal.toFixed(1).replace(/\.0$/, '');
}

export function formatServingsLabel(servings: number): string {
  const normalized = clampServings(servings);
  const text = Number.isInteger(normalized)
    ? String(normalized)
    : normalized.toFixed(1).replace(/\.0$/, '');
  return `${text}人前`;
}
