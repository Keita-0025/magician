import { describe, expect, it } from 'vitest';
import {
  clampServings,
  formatScaledAmount,
  formatServingsLabel,
  scaleAmount,
} from './scaling';

describe('clampServings', () => {
  it('clamps to [0.5, 20] and snaps to 0.5 steps', () => {
    expect(clampServings(0)).toBe(0.5);
    expect(clampServings(-3)).toBe(0.5);
    expect(clampServings(0.5)).toBe(0.5);
    expect(clampServings(1.24)).toBe(1);
    expect(clampServings(1.26)).toBe(1.5);
    expect(clampServings(2.5)).toBe(2.5);
    expect(clampServings(25)).toBe(20);
  });

  it('handles non-finite values safely', () => {
    expect(clampServings(Number.NaN)).toBe(1);
    expect(clampServings(Number.POSITIVE_INFINITY)).toBe(1);
  });
});

describe('scaleAmount', () => {
  it('scales numeric ingredient amounts proportionally', () => {
    expect(scaleAmount(300, 2, 4)).toBe(600);
    expect(scaleAmount(300, 2, 1)).toBe(150);
    expect(scaleAmount(1, 2, 1)).toBe(0.5);
    expect(scaleAmount(1, 3, 1)).toBeCloseTo(0.3333, 4);
  });

  it('returns null for null amounts and guards invalid servings', () => {
    expect(scaleAmount(null, 2, 4)).toBeNull();
    expect(scaleAmount(100, 0, 4)).toBe(100);
    expect(scaleAmount(100, 2, 0)).toBe(100);
  });
});

describe('formatScaledAmount', () => {
  it('formats common kitchen fractions cleanly', () => {
    expect(formatScaledAmount(0.25)).toBe('1/4');
    expect(formatScaledAmount(0.33)).toBe('1/3');
    expect(formatScaledAmount(1 / 3)).toBe('1/3');
    expect(formatScaledAmount(0.5)).toBe('1/2');
    expect(formatScaledAmount(0.67)).toBe('2/3');
    expect(formatScaledAmount(2 / 3)).toBe('2/3');
    expect(formatScaledAmount(0.75)).toBe('3/4');
  });

  it('formats mixed fractions and integers cleanly', () => {
    expect(formatScaledAmount(1.5)).toBe('1と1/2');
    expect(formatScaledAmount(2.25)).toBe('2と1/4');
    expect(formatScaledAmount(2)).toBe('2');
    expect(formatScaledAmount(1.995)).toBe('2');
  });

  it('rounds other decimals to 1 decimal place without trailing .0', () => {
    expect(formatScaledAmount(1.2)).toBe('1.2');
    expect(formatScaledAmount(1.84)).toBe('1.8');
    expect(formatScaledAmount(3.04)).toBe('3');
    expect(formatScaledAmount(null)).toBe('');
    expect(formatScaledAmount(0)).toBe('0');
  });

  it('never rounds tiny positive amounts down to "0"', () => {
    expect(formatScaledAmount(0.03125)).toBe('0.03');
    expect(formatScaledAmount(0.004)).toBe('0.01');
    expect(formatScaledAmount(0.01)).toBe('0.01');
    expect(formatScaledAmount(0.049)).toBe('0.05');
    expect(formatScaledAmount(0.05)).toBe('0.1');
  });
});

describe('formatServingsLabel', () => {
  it('formats whole and half servings in Japanese', () => {
    expect(formatServingsLabel(2)).toBe('2人前');
    expect(formatServingsLabel(1.5)).toBe('1.5人前');
  });
});
