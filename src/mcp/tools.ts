/** MCP tool definitions for the Roll dice engine. */

/**
 * Behavior hints (MCP tool annotations) advertised by `tools/list`. All four
 * booleans are declared EXPLICITLY on every tool — no defaults, no omissions —
 * so a client sees each tool's true contract. Values are behavior-accurate,
 * audited against each handler AND its helpers (not boilerplate):
 *
 *  - `readOnlyHint`    — `true` ⇔ the handler performs ZERO subprocess,
 *    file-write/delete, or network calls; it only computes in memory. Every
 *    roll tool is pure computation (a dice roll modifies no environment), so
 *    all six are read-only.
 *  - `destructiveHint` — whether the tool may perform destructive updates.
 *    A read-only tool destroys nothing, so this is `false` for all six.
 *  - `idempotentHint`  — `true` ⇔ repeating a call with the same arguments
 *    yields the same result. The randomized rollers (`roll_dice` with no seed,
 *    `roll_table`) draw fresh crypto RNG on every call, so their output VARIES
 *    → `false`. The analysis/query tools are deterministic (exact math, or a
 *    FIXED-seed Monte-Carlo fallback) → `true`.
 *  - `openWorldHint`   — whether the tool interacts with an open world of
 *    external entities. These tools touch only local dice math and the
 *    caller-supplied table collection — a closed domain → `false`.
 */
export interface McpToolAnnotations {
  readOnlyHint: boolean;
  destructiveHint: boolean;
  idempotentHint: boolean;
  openWorldHint: boolean;
}

export interface McpToolDefinition {
  name: string;
  description: string;
  inputSchema: {
    type: "object";
    properties: Record<string, unknown>;
    required?: string[];
  };
  /**
   * The four MCP boolean hints, REQUIRED (all explicit) so a new tool cannot be
   * registered without declaring its true read-only/destructive/idempotent/
   * open-world contract. Emitted verbatim by the server's `tools/list`.
   */
  annotations: McpToolAnnotations;
}

export const TOOLS: McpToolDefinition[] = [
  {
    name: "roll_dice",
    description:
      "Roll a dice expression using full RPG notation. Supports: NdM, keep/drop (kh/kl/dh/dl), exploding (!), compounding (!!), penetrating (!p), reroll (r/ro), min/max, success counting (cs>=N), failure counting (cf<=N), sorting (sa/sd). Returns individual die results and total.",
    inputSchema: {
      type: "object",
      properties: {
        expression: {
          type: "string",
          description: "Dice expression (e.g., '4d6kh3+5', '8d6cs>=5', '2d6r<2!!')",
        },
        times: {
          type: "number",
          description: "Number of times to roll (default: 1)",
        },
        seed: {
          type: "number",
          description: "Optional seed for deterministic results",
        },
      },
      required: ["expression"],
    },
    annotations: {
      // Pure in-memory computation — no subprocess, file, or network I/O.
      readOnlyHint: true,
      destructiveHint: false,
      // An unseeded roll draws fresh crypto RNG, so the result varies per call.
      idempotentHint: false,
      openWorldHint: false,
    },
  },
  {
    name: "analyze_dice",
    description:
      "Compute the probability distribution and statistics for a dice expression. Returns mean, median, mode, std dev, percentiles, entropy, the full distribution, and a `method` field (\"exact\" for a closed-form result — with `caps` naming `maxExplosions` / `maxRerolls` whenever those engine loop caps bound the distribution — or \"monte-carlo\" with a `samples` count when the expression is too complex for exact analysis and was sampled). Optionally computes P(result >= target), P(result <= target), P(result == target), and P(lo <= result <= hi) so you get the whole query family in one call.",
    inputSchema: {
      type: "object",
      properties: {
        expression: {
          type: "string",
          description: "Dice expression to analyze",
        },
        at_least: {
          type: "number",
          description: "Optional target — returns P(result >= target)",
        },
        at_most: {
          type: "number",
          description: "Optional target — adds query.atMost = P(result <= target)",
        },
        exactly: {
          type: "number",
          description: "Optional target — adds query.exactly = P(result == target)",
        },
        between: {
          type: "array",
          description: "Optional [lo, hi] — adds query.between = P(lo <= result <= hi), inclusive",
        },
        at_most_for: {
          type: "number",
          description: "Optional probability — adds query.atMostFor = { p, target } where target is smallest T with P(result <= T) >= p",
        },
      },
      required: ["expression"],
    },
    annotations: {
      // Pure in-memory computation — no subprocess, file, or network I/O.
      readOnlyHint: true,
      destructiveHint: false,
      // Deterministic: exact closed-form math, or a FIXED-seed Monte-Carlo
      // fallback — identical arguments always yield an identical distribution.
      idempotentHint: true,
      openWorldHint: false,
    },
  },
  {
    name: "compare_dice",
    description:
      "Compare two dice expressions side by side. Returns statistics for both (mean, median, mode, std dev, range, entropy) PLUS a `versus` verdict: P(A>B), P(tie), P(B>A), and the mean margin (A - B) — the win-probability head-to-head.",
    inputSchema: {
      type: "object",
      properties: {
        expression_a: {
          type: "string",
          description: "First dice expression",
        },
        expression_b: {
          type: "string",
          description: "Second dice expression",
        },
      },
      required: ["expression_a", "expression_b"],
    },
    annotations: {
      // Pure in-memory computation — no subprocess, file, or network I/O.
      readOnlyHint: true,
      destructiveHint: false,
      // Deterministic: both distributions come from the same exact/fixed-seed
      // analysis path, so repeat calls with the same pair match exactly.
      idempotentHint: true,
      openWorldHint: false,
    },
  },
  {
    name: "analyze_table",
    description:
      "Analyze a game table for a given context: returns each ELIGIBLE entry's real selection probability (matching the engine's weighted rolls), the value mean + full value distribution of any roll/quantity dice, and the EXCLUDED entries with the reason each was filtered out (level gate / condition). The headline tool for AI-driven balance work — see the odds of every drop without rolling.",
    inputSchema: {
      type: "object",
      properties: {
        table_name: {
          type: "string",
          description: "Name of the table to analyze",
        },
        collection: {
          type: "object",
          description: "GameTableCollection JSON with version and tables array",
        },
        context: {
          type: "object",
          description: "Optional context: {level?, tags?, variables?, triggerRoll?, triggerNat?}",
        },
      },
      required: ["table_name", "collection"],
    },
    annotations: {
      // Pure in-memory computation — no subprocess, file, or network I/O; the
      // table collection is supplied in the arguments, not fetched.
      readOnlyHint: true,
      destructiveHint: false,
      // Deterministic: weighted-probability math + fixed-seed value
      // distributions — no live RNG, so repeat calls match.
      idempotentHint: true,
      openWorldHint: false,
    },
  },
  {
    name: "roll_table",
    description:
      "Roll on a game table (loot, encounter, critical, fumble, reward, status, event). Supports weighted selection, conditions, level filtering, nested tables, chains, and dice expressions for quantity/roll/duration.",
    inputSchema: {
      type: "object",
      properties: {
        table_name: {
          type: "string",
          description: "Name of the table to roll on",
        },
        collection: {
          type: "object",
          description: "GameTableCollection JSON with version and tables array",
        },
        context: {
          type: "object",
          description: "Optional context: {level?, tags?, variables?, triggerRoll?, triggerNat?}",
        },
        count: {
          type: "number",
          description: "Number of rolls (default: 1)",
        },
      },
      required: ["table_name", "collection"],
    },
    annotations: {
      // Pure in-memory computation — no subprocess, file, or network I/O; the
      // table collection is supplied in the arguments, not fetched.
      readOnlyHint: true,
      destructiveHint: false,
      // Weighted selection draws fresh crypto RNG (no seed parameter exists),
      // so each roll can differ — not idempotent.
      idempotentHint: false,
      openWorldHint: false,
    },
  },
  {
    name: "query_table",
    description:
      "Inspect a game table definition. Returns the table's entries, conditions, and metadata without rolling.",
    inputSchema: {
      type: "object",
      properties: {
        table_name: {
          type: "string",
          description: "Name of the table to inspect",
        },
        collection: {
          type: "object",
          description: "GameTableCollection JSON",
        },
      },
      required: ["table_name", "collection"],
    },
    annotations: {
      // Pure in-memory computation — no subprocess, file, or network I/O; the
      // table collection is supplied in the arguments, not fetched.
      readOnlyHint: true,
      destructiveHint: false,
      // Pure lookup: returns the stored table definition unchanged, so
      // identical arguments always yield the identical table.
      idempotentHint: true,
      openWorldHint: false,
    },
  },
];
