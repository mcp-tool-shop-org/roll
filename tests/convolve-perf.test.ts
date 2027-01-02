import { describe, it, expect } from "vitest";
import { parse } from "../src/parser/parser.js";
import {
  compareDistributions,
  compareDistributionsSummary,
  computeDistributionWithMethod,
  convolve,
  convolveN,
  type Distribution,
} from "../src/analyze/distribution.js";
import { computeStats } from "../src/analyze/stats.js";
import { monteCarloDistribution } from "../src/analyze/montecarlo.js";
import { evaluate } from "../src/engine/roller.js";
import { seededRng } from "../src/engine/random.js";
import { makeVersus } from "../src/bridge/handler.js";

/** Naive reference Map convolution for exact parity checks on small/medium pools. */
function referenceConvolve(a: Distribution, b: Distribution): Distribution {
  const out: Distribution = new Map();
  for (const [va, pa] of a) {
    if (pa <= 0) continue;
    for (const [vb, pb] of b) {
      if (pb <= 0) continue;
      out.set(va + vb, (out.get(va + vb) ?? 0) + (pa * pb || Number.MIN_VALUE));
    }
  }
  return out;
}

function referenceConvolveN(single: Distribution, n: number): Distribution {
  let dist: Distribution = new Map([[0, 1]]);
  for (let i = 0; i < n; i++) {
    dist = referenceConvolve(dist, single);
  }
  return dist;
}

function totalMass(dist: Distribution): number {
  let sum = 0;
  for (const p of dist.values()) sum += p;
  return sum;
}

describe("dense convolution & binary exponentiation (430a6dc6)", () => {
  it("200d100 exact analysis completes fast with exact mean, stddev, range, and unit mass", () => {
    const ast = parse("200d100");
    const start = performance.now();
    const res = computeDistributionWithMethod(ast);
    const elapsedMs = performance.now() - start;

    expect(res.method).toBe("exact");
    expect(res.samples).toBeUndefined();
    expect(res.distribution.size).toBe(200 * 99 + 1);
    expect(totalMass(res.distribution)).toBeCloseTo(1, 10);

    const stats = computeStats(res.distribution);
    // Exact mean = 200 * 50.5 = 10100; variance = 200 * (100^2 - 1) / 12 = 166650
    expect(stats.min).toBe(200);
    expect(stats.max).toBe(20000);
    expect(stats.mean).toBeCloseTo(10100, 8);
    expect(stats.stddev).toBeCloseTo(Math.sqrt(200 * (100 * 100 - 1) / 12), 8);

    // Pre-fix sequential Map convolution took ~9,900ms; dense path runs in milliseconds.
    if (process.env.COVERAGE_LEG !== "true") {
      expect(elapsedMs).toBeLessThan(250);
    }
  });

  it("matches naive reference convolution exactly on small and medium pools", () => {
    const cases: Array<{ single: Distribution; n: number }> = [
      // Uniform 1d6, 3d6
      { single: new Map([[1, 1 / 6], [2, 1 / 6], [3, 1 / 6], [4, 1 / 6], [5, 1 / 6], [6, 1 / 6]]), n: 1 },
      { single: new Map([[1, 1 / 6], [2, 1 / 6], [3, 1 / 6], [4, 1 / 6], [5, 1 / 6], [6, 1 / 6]]), n: 3 },
      // Uniform 10d10
      {
        single: new Map(Array.from({ length: 10 }, (_, i) => [i + 1, 0.1])),
        n: 10,
      },
      // Asymmetric / non-uniform die (tests binary exponentiation + squareDense)
      { single: new Map([[1, 0.05], [2, 0.15], [3, 0.5], [4, 0.2], [5, 0.1]]), n: 7 },
      // Negative/offset outcomes (Fate-like non-uniform)
      { single: new Map([[-2, 0.2], [0, 0.5], [3, 0.3]]), n: 6 },
    ];

    for (const { single, n } of cases) {
      const actual = convolveN(single, n);
      const expected = referenceConvolveN(single, n);
      expect(actual.size).toBe(expected.size);
      for (const [k, p] of expected) {
        expect(actual.get(k)).toBeCloseTo(p, 12);
      }
      expect(totalMass(actual)).toBeCloseTo(1, 12);
    }
  });

  it("handles 2d20+5 and negative modifiers identically via exact analyzer", () => {
    const plus = computeDistributionWithMethod(parse("2d20+5"));
    expect(plus.method).toBe("exact");
    const plusStats = computeStats(plus.distribution);
    expect(plusStats.min).toBe(7);
    expect(plusStats.max).toBe(45);
    expect(plusStats.mean).toBeCloseTo(26, 10);
    expect(totalMass(plus.distribution)).toBeCloseTo(1, 12);

    const minus = computeDistributionWithMethod(parse("3d6-10"));
    expect(minus.method).toBe("exact");
    const minusStats = computeStats(minus.distribution);
    expect(minusStats.min).toBe(-7);
    expect(minusStats.max).toBe(8);
    expect(minusStats.mean).toBeCloseTo(0.5, 10);
    expect(totalMass(minus.distribution)).toBeCloseTo(1, 12);
  });

  it("convolveN handles edge cases: n=0, n=1, empty, single-point, sparse, and negative outcomes", () => {
    const d6 = new Map([[1, 1 / 6], [2, 1 / 6], [3, 1 / 6], [4, 1 / 6], [5, 1 / 6], [6, 1 / 6]]);

    // n = 0 -> point mass at 0
    const zero = convolveN(d6, 0);
    expect(zero.size).toBe(1);
    expect(zero.get(0)).toBe(1);

    // n = 1 -> copy of single (filtering <=0)
    const withZeroProb = new Map([[-0, 0.5], [1, 0.5], [2, 0]]);
    const one = convolveN(withZeroProb, 1);
    expect(one.size).toBe(2);
    expect(one.get(0)).toBe(0.5);
    expect(one.get(1)).toBe(0.5);

    // empty distribution
    expect(convolveN(new Map(), 5).size).toBe(0);
    expect(convolve(new Map(), d6).size).toBe(0);

    // single-point distribution
    const point = convolveN(new Map([[-3, 1]]), 4);
    expect(point.size).toBe(1);
    expect(point.get(-12)).toBe(1);

    // single-point with zero prob
    expect(convolveN(new Map([[5, 0]]), 4).size).toBe(0);

    // sparse outcomes (span >> size * 4 -> triggers Map binary exponentiation path)
    const sparse = new Map([[-10000, 0.25], [0, 0.5], [10000, 0.25]]);
    const sparse3 = convolveN(sparse, 3);
    const sparse3Ref = referenceConvolveN(sparse, 3);
    expect(sparse3.size).toBe(sparse3Ref.size);
    for (const [k, p] of sparse3Ref) {
      expect(sparse3.get(k)).toBeCloseTo(p, 12);
    }
    expect(totalMass(sparse3)).toBeCloseTo(1, 12);
  });

  it("convolve handles dense, negative, and sparse/non-integer distributions accurately", () => {
    const a = new Map([[-2, 0.4], [1, 0.6]]);
    const b = new Map([[0, 0.5], [3, 0.5]]);
    const res = convolve(a, b);
    expect(res.get(-2)).toBeCloseTo(0.2, 12);
    expect(res.get(1)).toBeCloseTo(0.5, 12);
    expect(res.get(4)).toBeCloseTo(0.3, 12);
    expect(totalMass(res)).toBeCloseTo(1, 12);

    // Non-integer keys fall back cleanly to Map convolution
    const fracA = new Map([[0.5, 0.5], [1.5, 0.5]]);
    const fracB = new Map([[0.5, 1]]);
    const fracRes = convolve(fracA, fracB);
    expect(fracRes.get(1)).toBeCloseTo(0.5, 12);
    expect(fracRes.get(2)).toBeCloseTo(0.5, 12);
  });

  it("non-uniform large pool (50d20r=1) uses binary exponentiation fast and accurately", () => {
    const res = computeDistributionWithMethod(parse("50d20r=1"));
    expect(res.method).toBe("exact");
    expect(res.caps?.maxRerolls).toBe(100);
    expect(totalMass(res.distribution)).toBeCloseTo(1, 10);
    const stats = computeStats(res.distribution);
    // Reroll 1 on d20 -> mean per die ≈ (2+20)/2 = 11 -> 50 * 11 = 550
    expect(stats.mean).toBeCloseTo(550, 4);
    expect(stats.min).toBe(50);
    expect(stats.max).toBe(1000);
  });
});

describe("sorted-sweep comparison summary (e52a07cf) & compiled numeric Monte Carlo (e56eeeb4)", () => {
  it("compareDistributionsSummary matches compareDistributions across diverse distributions and handles >10M support pairs (e52a07cf)", () => {
    const pairs: Array<[Distribution, Distribution]> = [
      [
        new Map([[1, 0.25], [2, 0.5], [3, 0.25]]),
        new Map([[1, 0.5], [2, 0.25], [4, 0.25]]),
      ],
      [
        new Map([[-5, 0.3], [0, 0.4], [10, 0.3]]),
        new Map([[-5, 0.2], [0, 0.2], [5, 0.6]]),
      ],
      [
        computeDistributionWithMethod(parse("3d6+2")).distribution,
        computeDistributionWithMethod(parse("2d10")).distribution,
      ],
    ];

    for (const [a, b] of pairs) {
      const ref = compareDistributions(a, b);
      const fast = compareDistributionsSummary(a, b);
      expect(fast.pAGreater).toBeCloseTo(ref.pAGreater, 12);
      expect(fast.pEqual).toBeCloseTo(ref.pEqual, 12);
      expect(fast.pBGreater).toBeCloseTo(ref.pBGreater, 12);
      expect(fast.marginMean).toBeCloseTo(computeStats(ref.margin).mean, 12);
    }

    // 50d100 has support size 4,951 -> support product 24.5M > 10M convolution limit.
    // makeVersus must succeed cleanly without hitting convolution caps.
    const dist50 = computeDistributionWithMethod(parse("50d100")).distribution;
    expect(dist50.size).toBe(50 * 99 + 1);
    const versus = makeVersus(dist50, dist50);
    expect(versus.pAGreater).toBeCloseTo(versus.pBGreater, 12);
    expect(versus.pAGreater + versus.pEqual + versus.pBGreater).toBeCloseTo(1, 12);
    expect(versus.pEqual).toBeGreaterThan(0);
    expect(versus.marginMean).toBeCloseTo(0, 10);
  });

  it("compiled numeric Monte Carlo matches evaluate(ast, rng).total bit-for-bit across all modifier families (e56eeeb4)", () => {
    const expressions = [
      "4d6",
      "20d100sa",
      "10d20sd",
      "4d6r=1",
      "4d6ro<=2",
      "4d6min2max5",
      "4d6!",
      "4d6!!",
      "4d6!p",
      "4d6kh3",
      "4d6kl2",
      "5d6dh1dl1",
      "6d10cs>=8cf=1",
      "4dF+2",
      "(3d6+2)*2-1d4",
    ];

    const samples = 250;
    for (const expr of expressions) {
      const ast = parse(expr);
      const fast = monteCarloDistribution(ast, samples);

      const rng = seededRng(0x9e3779b9);
      const refCounts = new Map<number, number>();
      for (let i = 0; i < samples; i++) {
        const total = evaluate(ast, rng).total;
        refCounts.set(total, (refCounts.get(total) ?? 0) + 1);
      }

      expect(fast.size, expr).toBe(refCounts.size);
      for (const [val, count] of refCounts) {
        expect(fast.get(val), `${expr} @ ${val}`).toBe(count / samples);
      }
    }
  });
});
