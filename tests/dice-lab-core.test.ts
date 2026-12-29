import { describe, it, expect } from 'vitest';
import {
  evaluateSingle,
  evaluateCompare,
  buildHistogramBuckets,
  buildCliCommand,
  parseSeedInput,
} from '../site/src/lib/dice-lab-core.mjs';

describe('dice-lab-core', () => {
  it('computes exact 4d6kh3 distribution and deterministic seeded roll', () => {
    const res = evaluateSingle('4d6kh3', 42);
    expect(res.ok).toBe(true);
    if (!res.ok) return;
    expect(res.honesty.isExact).toBe(true);
    expect(res.data.stats.min).toBe(3);
    expect(res.data.stats.max).toBe(18);
    expect(res.data.stats.mean).toBeCloseTo(12.2446, 3);
    expect(res.data.stats.stddev).toBeCloseTo(2.8468, 3);
    expect(res.data.breakeven65).toBe(11);
    const repeat = evaluateSingle('4d6kh3', 42);
    expect(repeat.ok && repeat.data.rollResult.total).toBe(res.data.rollResult.total);
  });

  it('never silently falls back on invalid or empty expressions', () => {
    const empty = evaluateSingle('   ');
    expect(empty.ok).toBe(false);
    const invalid = evaluateSingle('4d6??bad');
    expect(invalid.ok).toBe(false);
    if (!invalid.ok) {
      expect(invalid.error.length).toBeGreaterThan(0);
    }
  });

  it('compares two builds with exact win/tie/loss and unions A + B histogram domains', () => {
    const cmp = evaluateCompare('2d6+5', '1d12+6', 7);
    expect(cmp.ok).toBe(true);
    if (!cmp.ok) return;
    expect(cmp.honesty.isExact).toBe(true);
    expect(cmp.comparison.pAGreater + cmp.comparison.pEqual + cmp.comparison.pBGreater).toBeCloseTo(1, 6);
    expect(cmp.meanMargin).toBeCloseTo(-0.5, 4);

    // Ensure disjoint domains union cleanly without dropping B-only outcomes
    const wide = evaluateCompare('1d4', '1d4+100', 7);
    expect(wide.ok).toBe(true);
    if (!wide.ok) return;
    const buckets = buildHistogramBuckets(wide.a.distribution, wide.b.distribution, 44);
    const sumA = buckets.reduce((acc, b) => acc + b.pA, 0);
    const sumB = buckets.reduce((acc, b) => acc + b.pB, 0);
    expect(sumA).toBeCloseTo(1, 6);
    expect(sumB).toBeCloseTo(1, 6);
  });

  it('reports field-specific compare errors without masking either side', () => {
    const badBoth = evaluateCompare('badA', 'badB');
    expect(badBoth.ok).toBe(false);
    if (!badBoth.ok) {
      expect(badBoth.errorA).toBeTruthy();
      expect(badBoth.errorB).toBeTruthy();
    }
  });

  it('validates seed inputs and formats CLI commands accurately', () => {
    expect(parseSeedInput('')).toEqual({ valid: true });
    expect(parseSeedInput('42')).toEqual({ valid: true, seed: 42 });
    expect(parseSeedInput('-3')).toEqual({ valid: true, seed: -3 });
    expect(parseSeedInput('abc').valid).toBe(false);

    expect(buildCliCommand('analyze', '4d6kh3', '')).toBe('npx @mcptoolshop/roll "4d6kh3" --analyze');
    expect(buildCliCommand('analyze', '4d6kh3', '', -3)).toBe('npx @mcptoolshop/roll "4d6kh3" --analyze --seed=-3');
    expect(buildCliCommand('compare', '2d6+5', '1d12+6')).toBe('npx @mcptoolshop/roll --compare "2d6+5" "1d12+6"');
  });
});
