import type { ASTNode } from "../parser/ast.js";
import { ParseError } from "../parser/parser.js";
import {
  compileDiceSampler,
  estimateAstAnalyzeRolls,
  runCompiledDiceTotal,
  type CompiledDiceSampler,
} from "../engine/pipeline.js";
import { MAX_EXPRESSION_DRAWS } from "../engine/roller.js";
import { seededRngWithDraws, type RngFn } from "../engine/random.js";
import type { Distribution } from "./distribution.js";

/** Default number of Monte-Carlo iterations. Exported so the analyze path can
 *  REPORT the exact sample count it used when it falls back to sampling
 *  (computeDistributionWithMethod surfaces this as `samples`). Keeping it the
 *  single source of truth means the reported count can never drift from the
 *  count actually run. (P-CORE-001) */
export const DEFAULT_MONTE_CARLO_SAMPLES = 100_000;

/** Per-sample roll budget shared with `computeDistributionWithMethod`. */
export const MAX_ANALYZE_DICE = 1_000;

const DEFAULT_SAMPLES = DEFAULT_MONTE_CARLO_SAMPLES;

function checkedFinite(value: number): number {
  if (!Number.isFinite(value)) {
    throw new ParseError("Arithmetic overflow", 0);
  }
  return value === 0 ? 0 : value;
}

type CompiledEvalNode =
  | { readonly type: "number"; readonly value: number }
  | { readonly type: "dice"; readonly spec: CompiledDiceSampler }
  | {
      readonly type: "binary";
      readonly op: "+" | "-" | "*" | "/";
      readonly left: CompiledEvalNode;
      readonly right: CompiledEvalNode;
    }
  | { readonly type: "unary_minus"; readonly operand: CompiledEvalNode };

function compileAstForTotal(node: ASTNode): CompiledEvalNode {
  switch (node.type) {
    case "number":
      return { type: "number", value: checkedFinite(node.value) };
    case "dice":
      return { type: "dice", spec: compileDiceSampler(node) };
    case "binary":
      return {
        type: "binary",
        op: node.op,
        left: compileAstForTotal(node.left),
        right: compileAstForTotal(node.right),
      };
    case "unary_minus":
      return { type: "unary_minus", operand: compileAstForTotal(node.operand) };
  }
}

function evalCompiledTotal(
  node: CompiledEvalNode,
  rng: RngFn,
  scratch: number[],
): number {
  switch (node.type) {
    case "number":
      return node.value;
    case "dice":
      return checkedFinite(runCompiledDiceTotal(node.spec, rng, scratch));
    case "binary": {
      const left = evalCompiledTotal(node.left, rng, scratch);
      const right = evalCompiledTotal(node.right, rng, scratch);
      switch (node.op) {
        case "+":
          return checkedFinite(left + right);
        case "-":
          return checkedFinite(left - right);
        case "*":
          return checkedFinite(left * right);
        case "/":
          if (right === 0) {
            throw new ParseError("Division by zero", 0);
          }
          return checkedFinite(Math.floor(left / right));
      }
      break;
    }
    case "unary_minus":
      return checkedFinite(-evalCompiledTotal(node.operand, rng, scratch));
  }
  return 0;
}

/** Monte Carlo simulation to estimate distribution.
 *
 *  COST CONTRACT (V1-001 / V1-002 / e56eeeb4): runs `samples` iterations over a
 *  pre-compiled numeric sampler that skips per-die object allocations,
 *  expression serialization, and display-only sorting while producing bit-for-bit
 *  identical totals and RNG draws as `evaluate(ast, rng)`. Both the static AST
 *  roll estimate AND a live RNG-draw counter (`samples × MAX_ANALYZE_DICE`, plus
 *  per-sample `MAX_EXPRESSION_DRAWS`) are enforced here. */
export function monteCarloDistribution(
  ast: ASTNode,
  samples: number = DEFAULT_SAMPLES,
): Distribution {
  const estimatedRolls = estimateAstAnalyzeRolls(ast);
  if (estimatedRolls > MAX_ANALYZE_DICE) {
    throw new ParseError(
      `Expression too complex to analyze: ${estimatedRolls} dice rolls per sample exceeds the ` +
        `analysis limit of ${MAX_ANALYZE_DICE}.`,
      0,
    );
  }

  const compiled = compileAstForTotal(ast);
  const counts = new Map<number, number>();
  const scratch: number[] = [];

  // F-AT-005: use ONE generator for the whole run so each sample is an
  // independent draw from a continuous high-quality stream.
  const { rng, takeDraws } = seededRngWithDraws(0x9e3779b9); // fixed seed → reproducible runs
  let sampleDraws = 0;
  const budgetedRng: RngFn = (min, max) => {
    if (++sampleDraws > MAX_EXPRESSION_DRAWS) {
      throw new ParseError(
        `Expression RNG draw limit of ${MAX_EXPRESSION_DRAWS} exceeded`,
        0,
      );
    }
    return rng(min, max);
  };
  const maxRolls = Math.max(1, samples) * MAX_ANALYZE_DICE;
  let totalRolls = 0;

  for (let i = 0; i < samples; i++) {
    sampleDraws = 0;
    const total = evalCompiledTotal(compiled, budgetedRng, scratch);
    totalRolls += takeDraws();
    if (totalRolls > maxRolls) {
      throw new ParseError(
        `Expression too complex to analyze: Monte Carlo roll budget (${maxRolls}) exceeded.`,
        0,
      );
    }
    counts.set(total, (counts.get(total) ?? 0) + 1);
  }

  // Convert counts to probabilities
  const dist: Distribution = new Map();
  for (const [value, count] of counts) {
    dist.set(value, count / samples);
  }

  return dist;
}
