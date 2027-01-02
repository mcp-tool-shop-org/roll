import { describe, it, expect, beforeEach, afterEach } from "vitest";
import { readFileSync } from "node:fs";
import { request as httpRequest, type Server, type AddressInfo } from "node:http";
import { fileURLToPath } from "node:url";
import { parse, ParseError } from "../src/parser/parser.js";
import { evaluate, MAX_EXPRESSION_DRAWS } from "../src/engine/roller.js";
import { MAX_REROLL_ROLLS } from "../src/engine/pipeline.js";
import {
  computeDistributionWithMethod,
  convolveN,
  type Distribution,
} from "../src/analyze/distribution.js";
import { computeStats } from "../src/analyze/stats.js";
import { BridgeHandler } from "../src/bridge/handler.js";
import { runHttp } from "../src/bridge/server.js";
import {
  MAX_JSONRPC_BATCH_SIZE,
  RPC_INVALID_PARAMS,
  RPC_INVALID_REQUEST,
  type JsonRpcResponse,
} from "../src/bridge/protocol.js";
import { dispatch, handleRequest } from "../src/mcp/server.js";
import { rollGameTable, MAX_TABLE_EVALUATIONS } from "../src/tables/engine.js";
import { analyzeCollection, MAX_ANALYSIS_ENTRIES } from "../src/tables/analyze.js";
import {
  MAX_COLLECTION_TABLES,
  MAX_TABLE_ENTRIES,
  MAX_ENTRY_CHAIN_LENGTH,
} from "../src/tables/validate.js";
import type { GameTableCollection } from "../src/tables/schema.js";

function totalMass(dist: Distribution): number {
  let sum = 0;
  for (const p of dist.values()) sum += p;
  return sum;
}

/** Naive brute-force keep/drop oracle for small dice pools to verify DP parity. */
function naiveKeepDrop(
  count: number,
  sides: number,
  selector: (sorted: number[]) => number[],
): Distribution {
  const out: Distribution = new Map();
  const rolls = new Array<number>(count);
  const stepP = 1 / sides;
  function dfs(depth: number, prob: number): void {
    if (depth === count) {
      const sorted = [...rolls].sort((a, b) => a - b);
      const sum = selector(sorted).reduce((a, b) => a + b, 0);
      out.set(sum, (out.get(sum) ?? 0) + prob);
      return;
    }
    for (let f = 1; f <= sides; f++) {
      rolls[depth] = f;
      dfs(depth + 1, prob * stepP);
    }
  }
  dfs(0, 1);
  return out;
}

/** Raw HTTP POST helper allowing spoofed Host / Origin / Content-Type headers. */
function rawPost(
  port: number,
  headers: Record<string, string>,
  body: string,
): Promise<{ status: number; body: string }> {
  return new Promise((resolve, reject) => {
    const req = httpRequest(
      {
        host: "127.0.0.1",
        port,
        path: "/rpc",
        method: "POST",
        headers: {
          "Content-Length": String(Buffer.byteLength(body)),
          ...headers,
        },
      },
      (res) => {
        const chunks: Buffer[] = [];
        res.on("data", (c: Buffer) => chunks.push(c));
        res.on("end", () => {
          resolve({
            status: res.statusCode ?? 0,
            body: Buffer.concat(chunks).toString("utf8"),
          });
        });
      },
    );
    req.on("error", reject);
    req.write(body);
    req.end();
  });
}

// ─── [1b515f46] Non-uniform dense convolution work guard ─────────────────────

describe("[1b515f46] Non-uniform dense convolution work guard", () => {
  it("abandons large non-uniform dense binary exponentiation to bounded Monte Carlo", () => {
    // 100d101min2 passes the single-die span check (finalSpan * s = 990,100 <= 1e7)
    // and trips the dense binary-exponentiation work guard (stepOps = 22.6M > 1e7),
    // exercising the exact abandonment path while keeping 100k MC fallback fast on
    // V8 coverage CI runners.
    const ast = parse("100d101min2");
    const start = performance.now();
    const res = computeDistributionWithMethod(ast);
    const elapsedMs = performance.now() - start;

    expect(res.method).toBe("monte-carlo");
    expect(res.samples).toBe(100_000);
    expect(totalMass(res.distribution)).toBeCloseTo(1, 6);
    const stats = computeStats(res.distribution);
    expect(stats.mean).toBeGreaterThan(4_900);
    expect(stats.mean).toBeLessThan(5_300);
    if (process.env.COVERAGE_LEG !== "true") {
      expect(elapsedMs).toBeLessThan(10_000);
    }
  });

  it("throws ExactTooLargeError inside convolveN when dense binary exponentiation work exceeds cap", () => {
    const nonUniform: Distribution = new Map();
    nonUniform.set(2, 2 / 101);
    for (let i = 3; i <= 101; i++) nonUniform.set(i, 1 / 101);
    const t0 = performance.now();
    expect(() => convolveN(nonUniform, 1000)).toThrow(/MAX_EXACT_STATES/);
    const limitMs = process.env.COVERAGE_LEG === "true" ? 5_000 : 500;
    expect(performance.now() - t0).toBeLessThan(limitMs);
  });
});

// ─── [084069a9] Exact polynomial DP for keep-drop analysis ───────────────────

describe("[084069a9] Exact polynomial conditional-binomial DP for keep/drop", () => {
  it("matches naive tuple enumeration exactly across kh, kl, dh, dl, and chained modifiers", () => {
    const cases: Array<{ expr: string; count: number; sides: number; sel: (s: number[]) => number[] }> = [
      { expr: "4d6kh3", count: 4, sides: 6, sel: (s) => s.slice(1) },
      { expr: "4d6kl2", count: 4, sides: 6, sel: (s) => s.slice(0, 2) },
      { expr: "4d6dh1dl1", count: 4, sides: 6, sel: (s) => s.slice(1, 3) },
      { expr: "4d6kh3kl1", count: 4, sides: 6, sel: (s) => s.slice(1, 2) },
    ];
    for (const c of cases) {
      const res = computeDistributionWithMethod(parse(c.expr));
      expect(res.method).toBe("exact");
      const expected = naiveKeepDrop(c.count, c.sides, c.sel);
      expect(res.distribution.size).toBe(expected.size);
      for (const [k, p] of expected) {
        expect(res.distribution.get(k)).toBeCloseTo(p, 11);
      }
      expect(totalMass(res.distribution)).toBeCloseTo(1, 11);
    }
  });

  it("computes 8d6kh3, 9d6kh3, and 5d20kh2 EXACTLY and rapidly without Monte Carlo fallback", () => {
    const start = performance.now();
    for (const expr of ["8d6kh3", "9d6kh3", "5d20kh2"]) {
      const res = computeDistributionWithMethod(parse(expr));
      expect(res.method).toBe("exact");
      expect(res.samples).toBeUndefined();
      expect(totalMass(res.distribution)).toBeCloseTo(1, 10);
    }
    const elapsedMs = performance.now() - start;
    if (process.env.COVERAGE_LEG !== "true") {
      expect(elapsedMs).toBeLessThan(250);
    }

    // Exact edge checks on 9d6kh3: P(sum = 3) = (1/6)^9; min=3, max=18
    const nine = computeDistributionWithMethod(parse("9d6kh3"));
    expect(nine.distribution.get(3)).toBeCloseTo(Math.pow(1 / 6, 9), 13);
    const stats9 = computeStats(nine.distribution);
    expect(stats9.min).toBe(3);
    expect(stats9.max).toBe(18);
    expect(stats9.mean).toBeCloseTo(15.77481192, 5);

    // Keep/drop edge cases: empty kept range, Fate dice, and success_count mode
    const empty = computeDistributionWithMethod(parse("4d6dh5"));
    expect(empty.method).toBe("exact");
    expect(empty.distribution.get(0)).toBe(1);

    const fate = computeDistributionWithMethod(parse("4dFkh2"));
    expect(fate.method).toBe("exact");
    expect(totalMass(fate.distribution)).toBeCloseTo(1, 11);

    const sc = computeDistributionWithMethod(parse("6d6kh3cs>=5cf<=1"));
    expect(sc.method).toBe("exact");
    expect(totalMass(sc.distribution)).toBeCloseTo(1, 11);
  });
});

// ─── [a50cedcb] HTTP bridge anti-CSRF & anti-DNS-rebinding guards ────────────

describe("[a50cedcb] HTTP bridge CSRF, Origin, Host, and Content-Type guards", () => {
  let server: Server;
  let port: number;
  const pingBody = JSON.stringify({ jsonrpc: "2.0", id: 1, method: "ping" });

  beforeEach(async () => {
    server = runHttp(0, "127.0.0.1", { info: () => {}, error: () => {} });
    await new Promise<void>((resolve) => server.once("listening", resolve));
    port = (server.address() as AddressInfo).port;
  });

  afterEach(async () => {
    await new Promise<void>((resolve) => server.close(() => resolve()));
  });

  it("accepts loopback Host + application/json (with no Origin or matching loopback Origin)", async () => {
    const r1 = await rawPost(
      port,
      { Host: `127.0.0.1:${port}`, "Content-Type": "application/json; charset=utf-8" },
      pingBody,
    );
    expect(r1.status).toBe(200);

    const r2 = await rawPost(
      port,
      {
        Host: `localhost:${port}`,
        Origin: `http://localhost:${port}`,
        "Sec-Fetch-Site": "same-origin",
        "Content-Type": "application/json",
      },
      pingBody,
    );
    expect(r2.status).toBe(200);
  });

  it("rejects cross-origin Origin, null Origin, wrong loopback port, and Sec-Fetch-Site: cross-site with 403", async () => {
    const badHeaders: Array<Record<string, string>> = [
      { Host: `127.0.0.1:${port}`, Origin: "https://evil.example", "Content-Type": "application/json" },
      { Host: `127.0.0.1:${port}`, Origin: "null", "Content-Type": "application/json" },
      { Host: `127.0.0.1:${port}`, Origin: "http://127.0.0.1:9999", "Content-Type": "application/json" },
      { Host: `127.0.0.1:${port}`, Origin: "not-a-url", "Content-Type": "application/json" },
      { Host: `127.0.0.1:${port}`, "Sec-Fetch-Site": "cross-site", "Content-Type": "application/json" },
    ];
    for (const headers of badHeaders) {
      const r = await rawPost(port, headers, pingBody);
      expect(r.status).toBe(403);
    }
  });

  it("rejects spoofed Host headers (DNS rebinding) with 403", async () => {
    const r1 = await rawPost(port, { Host: "evil.example", "Content-Type": "application/json" }, pingBody);
    expect(r1.status).toBe(403);
    const r2 = await rawPost(port, { Host: "127.0.0.1:9999", "Content-Type": "application/json" }, pingBody);
    expect(r2.status).toBe(403);
  });

  it("rejects simple-request Content-Types (text/plain, form-urlencoded, missing) with 415", async () => {
    for (const ct of ["text/plain", "application/x-www-form-urlencoded", "multipart/form-data"]) {
      const r = await rawPost(port, { Host: `127.0.0.1:${port}`, "Content-Type": ct }, pingBody);
      expect(r.status).toBe(415);
    }
    const missing = await rawPost(port, { Host: `127.0.0.1:${port}` }, pingBody);
    expect(missing.status).toBe(415);
  });
});

// ─── [62a59534] JSON-RPC batch array size caps ───────────────────────────────

describe("[62a59534] JSON-RPC batch array caps on bridge and MCP", () => {
  it("rejects oversized JSON-RPC batch arrays in BridgeHandler.handleRaw with RPC_INVALID_REQUEST", () => {
    const handler = new BridgeHandler({ info: () => {}, error: () => {} });
    const batch = Array.from({ length: MAX_JSONRPC_BATCH_SIZE + 1 }, (_, i) => ({
      jsonrpc: "2.0",
      id: i + 1,
      method: "ping",
    }));
    const res = handler.handleRaw(JSON.stringify(batch)) as JsonRpcResponse;
    expect(Array.isArray(res)).toBe(false);
    expect(res.error?.code).toBe(RPC_INVALID_REQUEST);
    expect(res.error?.message).toContain(String(MAX_JSONRPC_BATCH_SIZE));
  });

  it("rejects oversized JSON-RPC batch arrays in MCP dispatch with RPC_INVALID_REQUEST", () => {
    const batch = Array.from({ length: MAX_JSONRPC_BATCH_SIZE + 1 }, (_, i) => ({
      jsonrpc: "2.0",
      id: i + 1,
      method: "tools/list",
    }));
    const res = dispatch(JSON.stringify(batch)) as JsonRpcResponse;
    expect(Array.isArray(res)).toBe(false);
    expect(res.error?.code).toBe(RPC_INVALID_REQUEST);
    expect(res.error?.message).toContain(String(MAX_JSONRPC_BATCH_SIZE));
  });
});

// ─── [0efe5b3f] Stacked reroll & expression RNG draw budgets ─────────────────

describe("[0efe5b3f] Stacked reroll and expression draw budgets", () => {
  it("rejects all-face stacked reroll DoS immediately via fast pre-check", () => {
    let draws = 0;
    expect(() =>
      evaluate(parse("10000d6r<=6"), () => {
        draws++;
        return 1;
      }),
    ).toThrow(ParseError);
    expect(draws).toBe(10_000); // Stage 1 rolls only; 0 rerolls burned

    expect(() => evaluate(parse("200d6r<=6r<=6"))).toThrow(
      new RegExp(`Reroll limit of ${MAX_REROLL_ROLLS} exceeded`),
    );
  });

  it("caps stochastic stacked rerolls and reroll_once at MAX_REROLL_ROLLS", () => {
    let draws = 0;
    expect(() =>
      evaluate(parse("500d6r<6r<6r<6"), () => {
        draws++;
        return 1;
      }),
    ).toThrow(ParseError);
    expect(draws).toBe(500 + MAX_REROLL_ROLLS);

    expect(() =>
      evaluate(parse("6000d6ro<6ro<6"), () => 1),
    ).toThrow(ParseError);
  });

  it("enforces MAX_EXPRESSION_DRAWS across multi-group expressions", () => {
    const expr = Array.from({ length: 6 }, () => "10000d6").join("+");
    let draws = 0;
    expect(() =>
      evaluate(parse(expr), () => {
        draws++;
        return 3;
      }),
    ).toThrow(new RegExp(`Expression RNG draw limit of ${MAX_EXPRESSION_DRAWS} exceeded`));
    expect(draws).toBe(MAX_EXPRESSION_DRAWS);
  });
});

// ─── [0f78dae7] & [2dc707fa] Table chain fanout & quadratic analysis bounds ──

describe("[0f78dae7] & [2dc707fa] Table chain fanout and quadratic analysis DoS bounds", () => {
  it("caps table chain fanout across rollGameTable, bridge table_roll, and MCP roll_table", () => {
    // 8-level ternary chain DAG: without evaluation cap, triggers (3^9 - 1)/2 = 9,841 evaluations
    const tables = [];
    for (let i = 0; i < 8; i++) {
      tables.push({
        table: `t${i}`,
        kind: "loot" as const,
        entries: [
          {
            name: `node-${i}`,
            weight: 1,
            chain: i < 7 ? [`t${i + 1}`, `t${i + 1}`, `t${i + 1}`] : undefined,
          },
        ],
      });
    }
    const collection: GameTableCollection = { version: "2.0", tables };

    expect(() => rollGameTable(collection, "t0")).toThrow(ParseError);
    expect(() => rollGameTable(collection, "t0")).toThrow(
      new RegExp(`Table evaluation limit of ${MAX_TABLE_EVALUATIONS} exceeded`),
    );

    const handler = new BridgeHandler({ info: () => {}, error: () => {} });
    expect(handler.handle({ jsonrpc: "2.0", id: 1, method: "table_load", params: { collection } }).error).toBeUndefined();
    const bridgeRoll = handler.handle({ jsonrpc: "2.0", id: 2, method: "table_roll", params: { table: "t0" } });
    expect(bridgeRoll.error?.code).toBe(RPC_INVALID_PARAMS);

    const mcpRoll = handleRequest({
      jsonrpc: "2.0",
      id: 3,
      method: "tools/call",
      params: { name: "roll_table", arguments: { table_name: "t0", collection } },
    });
    const mcpResult = mcpRoll.result as { isError?: boolean; content: Array<{ text: string }> };
    expect(mcpResult.isError).toBe(true);
    expect(mcpResult.content[0]!.text).toMatch(/evaluation limit/i);
  });

  it("caps collection table count, entry count, and chain length at bridge and MCP boundaries", () => {
    const handler = new BridgeHandler({ info: () => {}, error: () => {} });

    const tooManyTables: GameTableCollection = {
      version: "2.0",
      tables: Array.from({ length: MAX_COLLECTION_TABLES + 1 }, (_, i) => ({
        table: `t${i}`,
        kind: "loot",
        entries: [{ name: "x", weight: 1 }],
      })),
    };
    const r1 = handler.handle({ jsonrpc: "2.0", id: 1, method: "table_load", params: { collection: tooManyTables } });
    expect(r1.error?.code).toBe(RPC_INVALID_PARAMS);

    const tooManyEntries: GameTableCollection = {
      version: "2.0",
      tables: [
        {
          table: "big",
          kind: "loot",
          entries: Array.from({ length: MAX_TABLE_ENTRIES + 1 }, (_, i) => ({
            name: `item-${i}`,
            weight: 1,
          })),
        },
      ],
    };
    const r2 = handler.handle({ jsonrpc: "2.0", id: 2, method: "table_load", params: { collection: tooManyEntries } });
    expect(r2.error?.code).toBe(RPC_INVALID_PARAMS);

    const tooLongChain: GameTableCollection = {
      version: "2.0",
      tables: [
        {
          table: "root",
          kind: "loot",
          entries: [{ name: "x", weight: 1, chain: Array(MAX_ENTRY_CHAIN_LENGTH + 1).fill("leaf") }],
        },
        { table: "leaf", kind: "loot", entries: [{ name: "y", weight: 1 }] },
      ],
    };
    const r3 = handleRequest({
      jsonrpc: "2.0",
      id: 3,
      method: "tools/call",
      params: { name: "roll_table", arguments: { table_name: "root", collection: tooLongChain } },
    });
    expect((r3.result as { isError?: boolean }).isError).toBe(true);
  });

  it("memoizes repeated child table analyses and bounds expanded analysis output at MAX_ANALYSIS_ENTRIES", () => {
    // 200 parent refs × 200 child entries = 40,000 expanded entries -> rejected fast at MAX_ANALYSIS_ENTRIES
    const quadraticCollection: GameTableCollection = {
      version: "2.0",
      tables: [
        {
          table: "parent",
          kind: "loot",
          entries: Array.from({ length: 200 }, (_, i) => ({
            name: `ref-${i}`,
            weight: 1,
            table: "child",
          })),
        },
        {
          table: "child",
          kind: "loot",
          entries: Array.from({ length: 200 }, (_, i) => ({
            name: `leaf-${i}`,
            weight: 1,
            roll: "2d6",
          })),
        },
      ],
    };

    const start = performance.now();
    expect(() => analyzeCollection(quadraticCollection, "parent")).toThrow(ParseError);
    expect(() => analyzeCollection(quadraticCollection, "parent")).toThrow(
      new RegExp(`maximum of ${MAX_ANALYSIS_ENTRIES}`),
    );
    expect(performance.now() - start).toBeLessThan(200);

    // Legitimate smaller repeated child ref deduplicates excluded entries cleanly
    const smallCollection: GameTableCollection = {
      version: "2.0",
      tables: [
        {
          table: "parent",
          kind: "loot",
          entries: [
            { name: "ref-a", weight: 1, table: "child" },
            { name: "ref-b", weight: 1, table: "child" },
          ],
        },
        {
          table: "child",
          kind: "loot",
          entries: [
            { name: "valid", weight: 1, roll: "1d6" },
            { name: "high-lvl", weight: 1, minLevel: 20 },
          ],
        },
      ],
    };
    const res = analyzeCollection(smallCollection, "parent", { level: 1 });
    expect(res.entries).toHaveLength(2);
    expect(res.excluded).toHaveLength(1); // deduplicated once per referenced child table
  });
});

// ─── [2a6fa444] DiceLab & index.astro WCAG 2.2 AA & 320px reflow checks ─────

describe("[2a6fa444] Roll Dice Lab accessibility and 320px reflow guards", () => {
  const diceLabSrc = readFileSync(
    fileURLToPath(new URL("../site/src/components/DiceLab.astro", import.meta.url)),
    "utf8",
  );
  const globalCssSrc = readFileSync(
    fileURLToPath(new URL("../site/src/styles/global.css", import.meta.url)),
    "utf8",
  );

  it("wires role=tabpanel with aria-labelledby, focusable CLI command bar, and Label-in-Name swap button", () => {
    expect(diceLabSrc).toContain('id="dl-console-body" role="tabpanel" aria-labelledby="dl-tab-analyze"');
    expect(diceLabSrc).toContain("consoleBody.setAttribute('aria-labelledby'");
    expect(diceLabSrc).toContain('id="dl-cli-cmd" class="dl-cli-cmd" tabindex="0"');
    expect(diceLabSrc).toContain('class="dl-svg-scroll" tabindex="0"');
    // Swap button accessible name matches visible text (no conflicting aria-label)
    expect(diceLabSrc).toContain("Swap A &amp; B");
    expect(diceLabSrc).not.toContain('aria-label="Swap expression A and expression B"');
  });

  it("meets WCAG 1.4.3/1.4.11 contrast tokens without opacity dimming and enforces 320px code-card reflow", () => {
    expect(diceLabSrc).not.toMatch(/\.dl-chart-card\.is-stale\s*\{[^}]*opacity:\s*0\.55/);
    expect(diceLabSrc).toContain("color: #9ba0aa;");
    expect(diceLabSrc).toContain("border-color: #767c8a;");
    expect(globalCssSrc).toContain("overflow-x: auto;");
    expect(globalCssSrc).toContain("min-width: 0;");
  });
});
