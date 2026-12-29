import {
  roll,
  analyze,
  compareDistributions,
  seededRng,
  type RollResult,
  type Distribution,
  type DistributionStats,
  type DistributionMethod,
  type ModelledCaps,
  type DistributionComparison,
} from '../../../src/index.js';

export interface DicePreset {
  expr: string;
  label: string;
}

export interface ComparePreset {
  exprA: string;
  exprB: string;
  label: string;
}

export const SINGLE_PRESETS: DicePreset[] = [
  { expr: '4d6kh3', label: 'Ability Score' },
  { expr: '2d20kh1+5', label: 'Advantage +5' },
  { expr: '2d20kl1+5', label: 'Disadvantage +5' },
  { expr: '2d6r<2', label: 'Reroll <2' },
  { expr: '1d6!', label: 'Exploding' },
  { expr: '8d6cs>=5', label: 'Success Pool' },
  { expr: '4dF', label: 'Fate / Fudge' },
  { expr: '2d6+3', label: 'Classic 2d6+3' },
];

export const COMPARE_PRESETS: ComparePreset[] = [
  { exprA: '2d6+5', exprB: '1d12+6', label: 'Greatsword vs Greataxe' },
  { exprA: '4d6kh3', exprB: '3d6', label: '4d6kh3 vs 3d6' },
  { exprA: '2d20kh1+5', exprB: '1d20+9', label: 'Advantage +5 vs Flat +9' },
  { exprA: '1d8!', exprB: '2d6', label: 'Exploding d8 vs 2d6' },
];

export interface AnalyzedExpression {
  expression: string;
  distribution: Distribution;
  stats: DistributionStats;
  method: DistributionMethod;
  samples?: number;
  caps?: ModelledCaps;
  rollResult: RollResult;
  breakeven65: number;
  probabilityAtLeast: (target: number) => number;
  probabilityAtMost: (x: number) => number;
  probabilityExactly: (x: number) => number;
}

export interface HonestyStatus {
  isExact: boolean;
  label: string;
  detail: string;
}

export type SingleEvalResult =
  | {
      ok: true;
      data: AnalyzedExpression;
      honesty: HonestyStatus;
      defaultDc: number;
    }
  | {
      ok: false;
      error: string;
    };

export type CompareEvalResult =
  | {
      ok: true;
      a: AnalyzedExpression;
      b: AnalyzedExpression;
      comparison: DistributionComparison;
      meanMargin: number;
      honesty: HonestyStatus;
      defaultDc: number;
    }
  | {
      ok: false;
      errorA?: string;
      errorB?: string;
    };

export interface HistogramBucket {
  index: number;
  lo: number;
  hi: number;
  isBinned: boolean;
  label: string;
  pA: number;
  pB: number;
  atLeastA: number;
  atLeastB: number;
}

function formatError(err: unknown): string {
  if (err instanceof Error && err.message) return err.message;
  return 'Invalid dice notation. Try expressions like 4d6kh3, 2d20kh1+5, 2d6r<2, 1d6!, or 8d6cs>=5.';
}

function formatCapsNote(caps?: ModelledCaps): string {
  if (!caps) return '';
  const parts: string[] = [];
  if (caps.maxExplosions !== undefined) parts.push(`explosion cap ${caps.maxExplosions}`);
  if (caps.maxRerolls !== undefined) parts.push(`reroll cap ${caps.maxRerolls}`);
  return parts.length > 0 ? ` (${parts.join(', ')})` : '';
}

export function describeHonesty(
  a: Pick<AnalyzedExpression, 'method' | 'samples' | 'caps'>,
  b?: Pick<AnalyzedExpression, 'method' | 'samples' | 'caps'>,
): HonestyStatus {
  const items = b ? [a, b] : [a];
  const anyMc = items.some((x) => x.method === 'monte-carlo');
  if (anyMc) {
    const sampleCounts = items
      .filter((x) => x.method === 'monte-carlo' && x.samples !== undefined)
      .map((x) => x.samples!);
    const minSamples = sampleCounts.length > 0 ? Math.min(...sampleCounts) : 100000;
    const formatted = minSamples >= 1000 ? `${Math.round(minSamples / 1000)}k` : String(minSamples);
    return {
      isExact: false,
      label: `Monte Carlo · ${formatted} samples`,
      detail: b
        ? 'At least one expression exceeded exact state bounds and used Monte Carlo estimation.'
        : 'Expression exceeded exact state bounds and used Monte Carlo estimation.',
    };
  }

  const capNotes = items.map((x) => formatCapsNote(x.caps)).filter(Boolean);
  const capSummary = capNotes.length > 0 ? ` · capped${capNotes[0]}` : '';
  return {
    isExact: true,
    label: `Exact · Closed-form${capSummary}`,
    detail:
      capNotes.length > 0
        ? `Exact distribution for engine pipeline${capNotes[0]}.`
        : 'Exact closed-form distribution via convolution / enumeration.',
  };
}

export function parseSeedInput(raw: string): { valid: boolean; seed?: number; error?: string } {
  const trimmed = raw.trim();
  if (!trimmed) return { valid: true };
  if (!/^-?\d+$/.test(trimmed)) {
    return { valid: false, error: 'Seed must be a whole integer (e.g. 42).' };
  }
  const n = Number(trimmed);
  if (!Number.isSafeInteger(n)) {
    return { valid: false, error: 'Seed is outside safe integer bounds.' };
  }
  return { valid: true, seed: n };
}

function runOne(expression: string, seed?: number): AnalyzedExpression {
  const cleaned = expression.trim();
  if (!cleaned) {
    throw new Error('Enter a dice expression such as 4d6kh3, 2d20kh1+5, or 8d6cs>=5.');
  }
  const analyzed = analyze(cleaned);
  const rng = seed !== undefined ? seededRng(seed) : undefined;
  const rollResult = roll(cleaned, rng);
  const breakeven65 = analyzed.targetForProbability(0.65, 'atLeast');
  return {
    expression: cleaned,
    distribution: analyzed.distribution,
    stats: analyzed.stats,
    method: analyzed.method,
    samples: analyzed.samples,
    caps: analyzed.caps,
    rollResult,
    breakeven65,
    probabilityAtLeast: analyzed.probabilityAtLeast,
    probabilityAtMost: analyzed.probabilityAtMost,
    probabilityExactly: analyzed.probabilityExactly,
  };
}

export function evaluateSingle(expression: string, seed?: number): SingleEvalResult {
  try {
    const data = runOne(expression, seed);
    const honesty = describeHonesty(data);
    const defaultDc = Math.max(data.stats.min, Math.min(data.stats.max, Math.round(data.stats.mean)));
    return { ok: true, data, honesty, defaultDc };
  } catch (err) {
    return { ok: false, error: formatError(err) };
  }
}

export function evaluateCompare(
  exprA: string,
  exprB: string,
  seed?: number,
): CompareEvalResult {
  let a: AnalyzedExpression | undefined;
  let b: AnalyzedExpression | undefined;
  let errorA: string | undefined;
  let errorB: string | undefined;

  try {
    a = runOne(exprA, seed);
  } catch (err) {
    errorA = formatError(err);
  }

  try {
    // Use seed + 1 for B so deterministic comparisons of identical formulas don't force ties
    b = runOne(exprB, seed !== undefined ? seed + 1 : undefined);
  } catch (err) {
    errorB = formatError(err);
  }

  if (!a || !b) {
    return { ok: false, errorA, errorB };
  }

  const comparison = compareDistributions(a.distribution, b.distribution);
  const meanMargin = a.stats.mean - b.stats.mean;
  const honesty = describeHonesty(a, b);
  const minVal = Math.min(a.stats.min, b.stats.min);
  const maxVal = Math.max(a.stats.max, b.stats.max);
  const midMean = Math.round((a.stats.mean + b.stats.mean) / 2);
  const defaultDc = Math.max(minVal, Math.min(maxVal, midMean));

  return { ok: true, a, b, comparison, meanMargin, honesty, defaultDc };
}

export function rerollExpression(expression: string, seed?: number): RollResult {
  const rng = seed !== undefined ? seededRng(seed) : undefined;
  return roll(expression.trim(), rng);
}

function survivalAt(dist: Distribution, threshold: number): number {
  let total = 0;
  for (const [v, p] of dist) {
    if (v >= threshold) total += p;
  }
  return total;
}

/**
 * Build histogram bars over the exact UNION of A and B domains.
 * When the combined support exceeds `maxBuckets`, groups contiguous integer
 * ranges into equal-width bins while summing exact probability mass so zero
 * tail or B-only outcomes are ever silently dropped.
 */
export function buildHistogramBuckets(
  distA: Distribution,
  distB: Distribution | null = null,
  maxBuckets = 44,
): HistogramBucket[] {
  const keySet = new Set<number>();
  for (const k of distA.keys()) keySet.add(k);
  if (distB) {
    for (const k of distB.keys()) keySet.add(k);
  }
  const sorted = [...keySet].sort((x, y) => x - y);
  if (sorted.length === 0) return [];

  const minVal = sorted[0]!;
  const maxVal = sorted[sorted.length - 1]!;
  const span = maxVal - minVal + 1;

  if (sorted.length <= maxBuckets && span <= maxBuckets) {
    const dense: number[] = [];
    for (let v = minVal; v <= maxVal; v++) dense.push(v);
    return dense.map((v, index) => ({
      index,
      lo: v,
      hi: v,
      isBinned: false,
      label: String(v),
      pA: distA.get(v) ?? 0,
      pB: distB ? (distB.get(v) ?? 0) : 0,
      atLeastA: survivalAt(distA, v),
      atLeastB: distB ? survivalAt(distB, v) : 0,
    }));
  }

  // Contiguous range binning preserving 100% of probability mass across A and B
  const width = Math.max(1, Math.ceil(span / maxBuckets));
  const buckets: HistogramBucket[] = [];
  let idx = 0;
  for (let lo = minVal; lo <= maxVal; lo += width) {
    const hi = Math.min(maxVal, lo + width - 1);
    let pA = 0;
    let pB = 0;
    for (const [v, p] of distA) {
      if (v >= lo && v <= hi) pA += p;
    }
    if (distB) {
      for (const [v, p] of distB) {
        if (v >= lo && v <= hi) pB += p;
      }
    }
    buckets.push({
      index: idx++,
      lo,
      hi,
      isBinned: hi > lo,
      label: hi > lo ? `${lo}–${hi}` : String(lo),
      pA,
      pB,
      atLeastA: survivalAt(distA, lo),
      atLeastB: distB ? survivalAt(distB, lo) : 0,
    });
  }
  return buckets;
}

export function buildCliCommand(
  mode: 'analyze' | 'compare',
  exprA: string,
  exprB: string,
  seed?: number,
): string {
  const safeA = exprA.trim().replace(/"/g, '\\"');
  const safeB = exprB.trim().replace(/"/g, '\\"');
  const seedFlag = seed !== undefined ? (seed < 0 ? ` --seed=${seed}` : ` --seed ${seed}`) : '';
  if (mode === 'compare') {
    return `npx @mcptoolshop/roll --compare "${safeA}" "${safeB}"`;
  }
  return `npx @mcptoolshop/roll "${safeA}" --analyze${seedFlag}`;
}
