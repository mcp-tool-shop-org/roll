import { describe, it, expect } from "vitest";
import { TOOLS, type McpToolDefinition } from "../src/mcp/tools.js";
import { handleRequest } from "../src/mcp/server.js";

// We test the MCP server by simulating the request/response cycle.
// Import the server module's handler logic indirectly through the bridge handler
// and tool definitions, since the MCP server is a thin stdio wrapper.

describe("MCP tool definitions", () => {
  it("exports exactly 6 tools", () => {
    // 6th tool: analyze_table (FT-INT-002 / FT-ANA-001 — table analysis on the wire).
    expect(TOOLS).toHaveLength(6);
  });

  it("all tools have required fields", () => {
    for (const tool of TOOLS) {
      expect(tool.name).toBeTruthy();
      expect(tool.description).toBeTruthy();
      expect(tool.inputSchema.type).toBe("object");
      expect(tool.inputSchema.properties).toBeDefined();
    }
  });

  it("roll_dice tool has expression required", () => {
    const tool = TOOLS.find((t) => t.name === "roll_dice")!;
    expect(tool.inputSchema.required).toContain("expression");
  });

  it("analyze_dice tool has expression required", () => {
    const tool = TOOLS.find((t) => t.name === "analyze_dice")!;
    expect(tool.inputSchema.required).toContain("expression");
  });

  it("compare_dice tool has both expressions required", () => {
    const tool = TOOLS.find((t) => t.name === "compare_dice")!;
    expect(tool.inputSchema.required).toContain("expression_a");
    expect(tool.inputSchema.required).toContain("expression_b");
  });

  it("roll_table tool has table_name and collection required", () => {
    const tool = TOOLS.find((t) => t.name === "roll_table")!;
    expect(tool.inputSchema.required).toContain("table_name");
    expect(tool.inputSchema.required).toContain("collection");
  });

  it("query_table tool has table_name and collection required", () => {
    const tool = TOOLS.find((t) => t.name === "query_table")!;
    expect(tool.inputSchema.required).toContain("table_name");
    expect(tool.inputSchema.required).toContain("collection");
  });

  it("tool names are unique", () => {
    const names = TOOLS.map((t) => t.name);
    expect(new Set(names).size).toBe(names.length);
  });

  it("all tool names follow snake_case convention", () => {
    for (const tool of TOOLS) {
      expect(tool.name).toMatch(/^[a-z][a-z0-9_]*$/);
    }
  });
});

// ─── MCP server integration (simulated stdio) ───────────────────────────────

describe("MCP server protocol", () => {
  // We can't easily test stdio in vitest, but we CAN test that the server
  // module builds and exports correctly by testing its core logic through
  // the bridge handler which shares the same engine.
  // The real integration test is the bash pipe below.

  it("tool descriptions mention key V2 features", () => {
    const rollTool = TOOLS.find((t) => t.name === "roll_dice")!;
    expect(rollTool.description).toContain("success counting");
    expect(rollTool.description).toContain("compounding");
    expect(rollTool.description).toContain("penetrating");
    expect(rollTool.description).toContain("reroll");
  });

  it("analyze tool mentions probability distribution", () => {
    const tool = TOOLS.find((t) => t.name === "analyze_dice")!;
    expect(tool.description).toContain("probability distribution");
  });
});

// ─── Tool annotations: 4 explicit boolean hints on 100% of tools ─────────────

/** The four MCP boolean annotation hints every tool must declare explicitly. */
const HINT_KEYS = [
  "readOnlyHint",
  "destructiveHint",
  "idempotentHint",
  "openWorldHint",
] as const;

/**
 * Behavior-accurate expected hints, audited against each handler in
 * `src/mcp/server.ts` (handleToolCall) and the engine/analyze/table helpers it
 * calls:
 *  - readOnlyHint:    all `true` — no handler spawns a subprocess, writes/deletes
 *                     a file, or makes a network call; every tool is pure in-memory
 *                     computation (a dice roll modifies no environment).
 *  - destructiveHint: all `false` — a read-only tool destroys nothing.
 *  - idempotentHint:  `false` for the randomized rollers (`roll_dice` unseeded and
 *                     `roll_table` draw fresh crypto RNG → output varies per call);
 *                     `true` for the deterministic analysis/query tools (exact math
 *                     or a FIXED-seed Monte-Carlo fallback, and a pure table lookup).
 *  - openWorldHint:   all `false` — closed domain (local dice math + the
 *                     caller-supplied table collection; nothing is fetched).
 */
const EXPECTED_HINTS: Record<
  string,
  Record<(typeof HINT_KEYS)[number], boolean>
> = {
  roll_dice: { readOnlyHint: true, destructiveHint: false, idempotentHint: false, openWorldHint: false },
  analyze_dice: { readOnlyHint: true, destructiveHint: false, idempotentHint: true, openWorldHint: false },
  compare_dice: { readOnlyHint: true, destructiveHint: false, idempotentHint: true, openWorldHint: false },
  analyze_table: { readOnlyHint: true, destructiveHint: false, idempotentHint: true, openWorldHint: false },
  roll_table: { readOnlyHint: true, destructiveHint: false, idempotentHint: false, openWorldHint: false },
  query_table: { readOnlyHint: true, destructiveHint: false, idempotentHint: true, openWorldHint: false },
};

/** Pull the tool list emitted over the wire by the MCP `tools/list` method. */
function listedTools(): McpToolDefinition[] {
  const res = handleRequest({ jsonrpc: "2.0", id: 1, method: "tools/list" });
  return (res.result as { tools: McpToolDefinition[] }).tools;
}

describe("MCP tool annotations (4 explicit boolean hints)", () => {
  it("every registered tool declares all four hints as explicit booleans — and nothing else", () => {
    for (const tool of TOOLS) {
      expect(tool.annotations, `${tool.name} is missing annotations`).toBeDefined();
      for (const key of HINT_KEYS) {
        expect(
          typeof tool.annotations[key],
          `${tool.name}.annotations.${key} must be an explicit boolean`,
        ).toBe("boolean");
      }
      // Exactly the four hint keys: no stray extras, none missing.
      expect(Object.keys(tool.annotations).sort()).toEqual([...HINT_KEYS].sort());
    }
  });

  it("tools/list emits all four boolean hints on 100% of registered tools", () => {
    const tools = listedTools();
    // The wire must advertise the same set of tools as the source array.
    expect(tools.map((t) => t.name).sort()).toEqual(TOOLS.map((t) => t.name).sort());

    const withAllFour = tools.filter(
      (t) =>
        t.annotations !== undefined &&
        HINT_KEYS.every((k) => typeof t.annotations[k] === "boolean"),
    );
    // 100% coverage — every emitted tool carries all four explicit booleans.
    expect(withAllFour).toHaveLength(tools.length);
  });

  it("emitted hint values are behavior-accurate per tool (randomized rolls are NOT idempotent)", () => {
    const tools = listedTools();
    for (const tool of tools) {
      const expected = EXPECTED_HINTS[tool.name];
      expect(expected, `unexpected tool "${tool.name}" — add its audited hints`).toBeDefined();
      expect(tool.annotations).toEqual(expected);
    }

    // The audit's headline invariants, asserted directly so a regression that
    // flips a randomized roller to "idempotent" (the Caution trap) fails here.
    const byName = (n: string) => tools.find((t) => t.name === n)!;
    expect(byName("roll_dice").annotations.idempotentHint).toBe(false);
    expect(byName("roll_table").annotations.idempotentHint).toBe(false);
    expect(byName("analyze_dice").annotations.idempotentHint).toBe(true);
    expect(byName("compare_dice").annotations.idempotentHint).toBe(true);
    expect(byName("analyze_table").annotations.idempotentHint).toBe(true);
    expect(byName("query_table").annotations.idempotentHint).toBe(true);
  });

  it("read-only tools are never marked destructive, and none claim an open world", () => {
    for (const tool of TOOLS) {
      if (tool.annotations.readOnlyHint) {
        expect(tool.annotations.destructiveHint, `${tool.name} is read-only yet destructive`).toBe(false);
      }
      expect(tool.annotations.openWorldHint, `${tool.name} should be a closed domain`).toBe(false);
    }
  });
});
