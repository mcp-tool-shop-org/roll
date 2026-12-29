import type {
  RollResult,
  Distribution,
  DistributionStats,
  DistributionMethod,
  ModelledCaps,
  DistributionComparison,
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

export declare const SINGLE_PRESETS: DicePreset[];
export declare const COMPARE_PRESETS: ComparePreset[];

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

export declare function describeHonesty(
  a: Pick<AnalyzedExpression, 'method' | 'samples' | 'caps'>,
  b?: Pick<AnalyzedExpression, 'method' | 'samples' | 'caps'>,
): HonestyStatus;

export declare function parseSeedInput(raw: string): {
  valid: boolean;
  seed?: number;
  error?: string;
};

export declare function evaluateSingle(
  expression: string,
  seed?: number,
): SingleEvalResult;

export declare function evaluateCompare(
  exprA: string,
  exprB: string,
  seed?: number,
): CompareEvalResult;

export declare function rerollExpression(
  expression: string,
  seed?: number,
): RollResult;

export declare function buildHistogramBuckets(
  distA: Distribution,
  distB?: Distribution | null,
  maxBuckets?: number,
): HistogramBucket[];

export declare function buildCliCommand(
  mode: 'analyze' | 'compare',
  exprA: string,
  exprB: string,
  seed?: number,
): string;
