import { describe, it, expect } from "vitest";
import fc from "fast-check";
import {
  parse,
  ParseError,
  tokenize,
  LexerError,
  evaluate,
  seededRng,
  roll,
  analyze,
  BridgeHandler,
  validateGameTables,
  rollGameTable,
  analyzeTable,
  type GameTableCollection,
} from "../src/index.js";
import { buildExpressionForTest } from "../src/engine/roller.js";
import type { DiceNode } from "../src/parser/ast.js";

const COMPARE_OPS = ["=", ">", ">=", "<", "<="] as const;

const arbCompare = fc
  .tuple(fc.constantFrom(...COMPARE_OPS), fc.integer({ min: 0, max: 25 }))
  .map(([op, v]) => `${op}${v}`);

const arbModifier = fc.oneof(
  fc.integer({ min: 1, max: 6 }).map((n) => `kh${n}`),
  fc.integer({ min: 1, max: 6 }).map((n) => `kl${n}`),
  fc.integer({ min: 1, max: 4 }).map((n) => `dh${n}`),
  fc.integer({ min: 1, max: 4 }).map((n) => `dl${n}`),
  fc.option(arbCompare, { nil: undefined }).map((c) => `!${c ?? ""}`),
  fc.option(arbCompare, { nil: undefined }).map((c) => `!!${c ?? ""}`),
  fc.option(arbCompare, { nil: undefined }).map((c) => `!p${c ?? ""}`),
  fc.option(arbCompare, { nil: undefined }).map((c) => `r${c ?? ""}`),
  fc.option(arbCompare, { nil: undefined }).map((c) => `ro${c ?? ""}`),
  fc.integer({ min: 1, max: 10 }).map((n) => `min${n}`),
  fc.integer({ min: 1, max: 20 }).map((n) => `max${n}`),
  arbCompare.map((c) => `cs${c}`),
  arbCompare.map((c) => `cf${c}`),
  fc.constant("cs"),
  fc.constant("cf"),
  fc.constant("sa"),
  fc.constant("sd"),
);

function joinModifiers(mods: string[]): string {
  let out = "";
  for (const mod of mods) {
    // Bare `!` or `!!` followed immediately by `!`, `!!`, or `!p` fuses across
    // the token boundary (e.g., `!` + `!p` -> `!!p` -> LexerError on `'p'`).
    if (out.endsWith("!") && mod.startsWith("!")) {
      out += " ";
    }
    out += mod;
  }
  return out;
}

const arbDiceAtom = fc
  .tuple(
    fc.integer({ min: 1, max: 6 }),
    fc.oneof(
      fc.integer({ min: 1, max: 20 }).map(String),
      fc.constant("%"),
      fc.constant("F"),
    ),
    fc.array(arbModifier, { minLength: 0, maxLength: 3 }),
  )
  .map(([count, sides, mods]) => `${count}d${sides}${joinModifiers(mods)}`);

const arbExpr = fc.letrec((tie) => ({
  atom: fc.oneof(
    fc.integer({ min: 0, max: 100 }).map(String),
    arbDiceAtom,
    tie("expr").map((e: string) => `(${e})`),
    tie("atom").map((a: string) => `-${a}`),
  ),
  expr: fc.oneof(
    { arbitrary: tie("atom"), weight: 3 },
    {
      arbitrary: fc
        .tuple(
          tie("atom"),
          fc.constantFrom("+", "-", "*", "/"),
          tie("atom"),
        )
        .map(([l, op, r]) => `${l}${op}${r}`),
      weight: 2,
    },
  ),
})).expr;

const arbDiceChars = fc.string({
  unit: fc.constantFrom(
    ..."0123456789dDfF%+-*/()!p<> =khlmrrocsa\t".split(""),
  ),
  minLength: 0,
  maxLength: 64,
});

describe("Property-based fuzzing (fast-check)", () => {
  it("tokenize and parse handle arbitrary strings without unexpected crashes", () => {
    fc.assert(
      fc.property(fc.string({ maxLength: 1500 }), (input) => {
        try {
          const tokens = tokenize(input);
          expect(tokens.length).toBeGreaterThanOrEqual(1);
          expect(tokens[tokens.length - 1]!.type).toBe("EOF");
        } catch (err) {
          expect(err).toBeInstanceOf(LexerError);
        }

        try {
          const ast = parse(input);
          const result = evaluate(ast, seededRng(1));
          expect(Number.isFinite(result.total)).toBe(true);
        } catch (err) {
          expect(err instanceof ParseError || err instanceof LexerError).toBe(true);
        }
      }),
      { numRuns: 300 },
    );
  });

  it("dice-like random ASCII strings never hang or return NaN/Infinity", () => {
    fc.assert(
      fc.property(arbDiceChars, fc.integer({ min: -1_000_000, max: 1_000_000 }), (input, seed) => {
        try {
          const result = roll(input, seededRng(seed));
          expect(Number.isFinite(result.total)).toBe(true);
          for (const g of result.groups) {
            expect(Number.isFinite(g.total)).toBe(true);
          }
        } catch (err) {
          expect(err instanceof ParseError || err instanceof LexerError).toBe(true);
        }
      }),
      { numRuns: 400 },
    );
  });

  it("generated valid dice expressions evaluate deterministically and round-trip AST specs", () => {
    fc.assert(
      fc.property(arbExpr, fc.integer({ min: 0, max: 1_000_000 }), (expr, seed) => {
        const ast = parse(expr);

        const walkDice = (node: ReturnType<typeof parse>): void => {
          if (node.type === "dice") {
            const serialized = buildExpressionForTest(node as DiceNode);
            const reparsed = parse(serialized);
            expect(reparsed.type).toBe("dice");
          } else if (node.type === "binary") {
            walkDice(node.left);
            walkDice(node.right);
          } else if (node.type === "unary_minus") {
            walkDice(node.operand);
          }
        };
        walkDice(ast);

        try {
          const r1 = evaluate(ast, seededRng(seed));
          const r2 = evaluate(ast, seededRng(seed));
          expect(r1.total).toBe(r2.total);
          expect(Number.isFinite(r1.total)).toBe(true);
        } catch (err) {
          expect(err).toBeInstanceOf(ParseError);
        }
      }),
      { numRuns: 200 },
    );
  });

  it("analyze produces finite stats and consistent probability identities on generated expressions", () => {
    fc.assert(
      fc.property(
        fc.oneof(
          arbDiceAtom,
          fc
            .tuple(
              fc.integer({ min: 1, max: 4 }),
              fc.integer({ min: 1, max: 12 }),
              fc.constantFrom("+", "-", "*"),
              fc.integer({ min: -10, max: 10 }),
            )
            .map(([n, s, op, c]) => `${n}d${s}${op}(${c})`),
        ),
        fc.integer({ min: -20, max: 50 }),
        (expr, target) => {
          try {
            const report = analyze(expr);
            expect(["exact", "monte-carlo"]).toContain(report.method);
            expect(Number.isFinite(report.stats.min)).toBe(true);
            expect(Number.isFinite(report.stats.max)).toBe(true);
            expect(Number.isFinite(report.stats.mean)).toBe(true);
            expect(Number.isFinite(report.stats.median)).toBe(true);
            expect(Number.isFinite(report.stats.stddev)).toBe(true);
            expect(Number.isFinite(report.stats.entropy)).toBe(true);
            expect(report.stats.min).toBeLessThanOrEqual(report.stats.max);
            expect(report.stats.stddev).toBeGreaterThanOrEqual(0);
            expect(report.stats.entropy).toBeGreaterThanOrEqual(0);

            let mass = 0;
            for (const [val, prob] of report.distribution) {
              expect(Number.isFinite(val)).toBe(true);
              expect(Number.isFinite(prob)).toBe(true);
              expect(prob).toBeGreaterThanOrEqual(0);
              mass += prob;
            }
            expect(mass).toBeGreaterThan(0);
            expect(mass).toBeLessThanOrEqual(1.0001);

            const pGe = report.probabilityAtLeast(target);
            const pLe = report.probabilityAtMost(target);
            const pEq = report.probabilityExactly(target);
            expect(pGe + pLe - pEq).toBeCloseTo(mass, 6);
            expect(report.probabilityInRange(target, target)).toBeCloseTo(pEq, 10);
          } catch (err) {
            expect(err).toBeInstanceOf(ParseError);
          }
        },
      ),
      { numRuns: 50 },
    );
  });

  it("rejects overflow / indeterminate arithmetic instead of producing NaN or Infinity", () => {
    const huge = "9".repeat(310);
    expect(() => roll(`${huge}-${huge}`, seededRng(1))).toThrow(ParseError);
    expect(() => roll(`(${huge})/(${huge})`, seededRng(1))).toThrow(ParseError);
    expect(() => roll(`1d6min${huge}`, seededRng(1))).toThrow(ParseError);
    expect(() => analyze(`${huge}-${huge}`)).toThrow(ParseError);
    expect(() => analyze(`1d6min${huge}`)).toThrow(ParseError);
  });

  it("tokenizes and evaluates chained modifier keywords without word-boundary rejection", () => {
    for (const expr of ["1d20cscf", "4d6khsa", "2d6rsa"]) {
      const r = roll(expr, seededRng(42));
      expect(Number.isFinite(r.total)).toBe(true);
      const a = analyze(expr);
      expect(Number.isFinite(a.stats.mean)).toBe(true);
    }
  });

  it("BridgeHandler.handleRaw never throws or leaks INTERNAL_ERROR on fuzzed payloads", () => {
    const handler = new BridgeHandler(() => {});
    fc.assert(
      fc.property(
        fc.oneof(
          fc.string({ maxLength: 256 }),
          fc.record({
            jsonrpc: fc.constant("2.0" as const),
            id: fc.oneof(fc.integer(), fc.string(), fc.constant(null)),
            method: fc.constantFrom("roll", "roll_batch", "analyze", "at_least", "at_most", "exactly", "between", "at_most_for", "compare", "seed", "table_load", "table_roll", "table_analyze", "unknown"),
            params: fc.anything(),
          }).map((obj) => JSON.stringify(obj)),
        ),
        (raw) => {
          const response = handler.handleRaw(raw);
          const list = Array.isArray(response) ? response : [response];
          for (const item of list) {
            expect(item.jsonrpc).toBe("2.0");
            if (item.error) {
              expect(item.error.code).not.toBe(-32603);
            }
          }
        },
      ),
      { numRuns: 200 },
    );
  });

  it("game table validation, rolling, and analysis handle arbitrary weights safely", () => {
    fc.assert(
      fc.property(
        fc.array(
          fc.record({
            name: fc.string({ minLength: 1, maxLength: 20 }),
            weight: fc.oneof(
              fc.double({ min: -10, max: 100, noNaN: false }),
              fc.constant(Number.POSITIVE_INFINITY),
              fc.constant(Number.NaN),
            ),
            roll: fc.option(fc.constantFrom("1d6", "2d6+1", "bad_expr"), { nil: undefined }),
          }),
          { minLength: 1, maxLength: 5 },
        ),
        (entries) => {
          const collection: GameTableCollection = {
            version: "2.0",
            tables: [{ table: "loot", kind: "loot", entries }],
          };
          const errors = validateGameTables(collection);
          expect(Array.isArray(errors)).toBe(true);
          try {
            const rolled = rollGameTable(collection, "loot", {}, seededRng(7));
            expect(rolled.length).toBeGreaterThanOrEqual(1);
          } catch (err) {
            expect(err).toBeInstanceOf(Error);
          }
          try {
            const analysis = analyzeTable(collection.tables[0]!, {}, collection);
            for (const entry of analysis.entries) {
              expect(Number.isFinite(entry.probability)).toBe(true);
            }
          } catch (err) {
            expect(err).toBeInstanceOf(Error);
          }
        },
      ),
      { numRuns: 100 },
    );
  });
});
