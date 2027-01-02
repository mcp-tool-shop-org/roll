import type { ASTNode, ComparePoint, DiceModifier, DiceNode, DiceSides } from "../parser/ast.js";
import { ParseError } from "../parser/parser.js";
import type { RngFn } from "./random.js";

// ─── Types ───────────────────────────────────────────────────────────────────

export interface PipelineDie {
  value: number;
  kept: boolean;
  exploded: boolean;
  rerolledFrom?: number;
  critical?: "success" | "failure";
}

export interface PipelineResult {
  dice: PipelineDie[];
  total: number;
  resultMode: "sum" | "success_count";
}

// ─── Constants ───────────────────────────────────────────────────────────────

export const MAX_EXPLOSIONS = 100;
export const MAX_REROLLS = 100;
/**
 * Hard cap on the total reroll draws performed inside `stageReroll` for a
 * single dice group (mirrors `MAX_EXPLOSION_ROLLS = 10_000` on Stage 4).
 * Prevents stacked reroll modifiers (e.g. `10000d6r<=6r<=6...`) from executing
 * millions of synchronous RNG draws.
 */
export const MAX_REROLL_ROLLS = 10_000;
/**
 * Hard cap on the total bonus rolls performed inside `stageExplode` for a
 * single dice group (mirrors `MAX_DICE_COUNT = 10_000` on Stage 1). A single
 * modifier on ≤100 dice does at most `100 × 100 = 10_000` bonus rolls, so normal
 * and exact-analyzed exploding pools never reach this limit; stacked explosion
 * modifiers (`2d3!<=4!!>=1`, `1d6!>=1!>=1!>=1`) that would otherwise amplify by
 * `(MAX_EXPLOSIONS + 1)^k = 101^k` throw a clean `ParseError` instead of
 * running unbounded work.
 */
export const MAX_EXPLOSION_ROLLS = 10_000;

const ROLL_ESTIMATE_CLAMP = 1e15;

// ─── Utilities ───────────────────────────────────────────────────────────────

export function resolveSides(sides: DiceSides): number {
  if (sides === "%") return 100;
  if (sides === "F") return 3;
  return sides;
}

export function rollSingleDie(sides: DiceSides, rng: RngFn): number {
  if (sides === "F") return rng(0, 2) - 1;
  const max = sides === "%" ? 100 : sides;
  return rng(1, max);
}

export function matchesCompare(value: number, cp: ComparePoint): boolean {
  switch (cp.operator) {
    case "=":
      return value === cp.value;
    case ">":
      return value > cp.value;
    case ">=":
      return value >= cp.value;
    case "<":
      return value < cp.value;
    case "<=":
      return value <= cp.value;
  }
}

function getExplosionThreshold(
  mod: DiceModifier,
  maxSide: number,
): ComparePoint {
  if (mod.compare) return mod.compare;
  return { operator: ">=", value: maxSide };
}

function getModsByKind(
  mods: DiceModifier[],
  ...kinds: DiceModifier["kind"][]
): DiceModifier[] {
  return mods.filter((m) => kinds.includes(m.kind));
}

/**
 * Count how many raw faces of a die (`-1..1` for Fate, `1..s` otherwise) match
 * `cp` in O(1) time without allocating a face array (safe even at `s = 1_000_000`).
 */
export function countMatchingFaces(sides: DiceSides, cp: ComparePoint): number {
  if (sides === "F") {
    let m = 0;
    for (const f of [-1, 0, 1]) {
      if (matchesCompare(f, cp)) m++;
    }
    return m;
  }
  const s = sides === "%" ? 100 : sides;
  const v = cp.value;
  switch (cp.operator) {
    case "=":
      return v >= 1 && v <= s ? 1 : 0;
    case ">":
      return Math.max(0, Math.min(s, s - v));
    case ">=":
      return Math.max(0, Math.min(s, s - v + 1));
    case "<":
      return Math.max(0, Math.min(s, v - 1));
    case "<=":
      return Math.max(0, Math.min(s, v));
  }
}

function canMatchOutOfRange(
  cp: ComparePoint,
  s: number,
  canBelowOne: boolean,
  canExceedMaxSide: boolean,
): boolean {
  if (
    canBelowOne &&
    (cp.operator === "<" ||
      cp.operator === "<=" ||
      (cp.operator === "=" && cp.value < 1))
  ) {
    return true;
  }
  if (
    canExceedMaxSide &&
    (cp.operator === ">" ||
      cp.operator === ">=" ||
      (cp.operator === "=" && cp.value > s))
  ) {
    return true;
  }
  return false;
}

/**
 * Estimate per-evaluation RNG roll counts (`expectedRolls` upper bound and
 * `maxRolls` worst case) for a single `DiceNode`, accounting for Stage 2
 * rerolls and Stage 4 stacked explosions (`explode` -> `compound` -> `penetrate`
 * in exact `stageExplode` order, where each active `explode`/`penetrate`
 * multiplies `dice.length` by up to `1 + MAX_EXPLOSIONS = 101`).
 */
export function estimateDiceNodeRolls(node: DiceNode): {
  expectedRolls: number;
  maxRolls: number;
  explosionModCount: number;
} {
  if (node.count <= 0) {
    return { expectedRolls: 0, maxRolls: 0, explosionModCount: 0 };
  }

  const s = resolveSides(node.sides);
  let expectedRolls = node.count;
  let maxRolls = node.count;
  let seenReroll = false;

  for (const mod of getModsByKind(node.modifiers, "reroll")) {
    if (!mod.compare) continue;
    const m = countMatchingFaces(node.sides, mod.compare);
    if (m <= 0) continue;
    const q = m / s;
    maxRolls = Math.min(ROLL_ESTIMATE_CLAMP, maxRolls + node.count * MAX_REROLLS);
    if (q >= 1) {
      expectedRolls = Math.min(
        ROLL_ESTIMATE_CLAMP,
        expectedRolls + node.count * MAX_REROLLS,
      );
    } else {
      const pEntry = seenReroll ? 1 : q;
      const extra = node.count * pEntry * ((1 - Math.pow(q, MAX_REROLLS)) / (1 - q));
      expectedRolls = Math.min(ROLL_ESTIMATE_CLAMP, expectedRolls + extra);
    }
    seenReroll = true;
  }

  for (const mod of getModsByKind(node.modifiers, "reroll_once")) {
    if (!mod.compare) continue;
    const m = countMatchingFaces(node.sides, mod.compare);
    if (m <= 0) continue;
    const q = m / s;
    const pEntry = seenReroll ? 1 : q;
    maxRolls = Math.min(ROLL_ESTIMATE_CLAMP, maxRolls + node.count);
    expectedRolls = Math.min(ROLL_ESTIMATE_CLAMP, expectedRolls + node.count * pEntry);
    seenReroll = true;
  }

  if (node.sides === "F") {
    return { expectedRolls, maxRolls, explosionModCount: 0 };
  }

  const explodeMods = getModsByKind(node.modifiers, "explode");
  const compoundMods = getModsByKind(node.modifiers, "compound");
  const penetrateMods = getModsByKind(node.modifiers, "penetrate");
  const explosionModCount =
    explodeMods.length + compoundMods.length + penetrateMods.length;

  if (explosionModCount === 0) {
    return { expectedRolls, maxRolls, explosionModCount: 0 };
  }

  const hasPreClamp =
    seenReroll ||
    node.modifiers.some((m) => m.kind === "min" || m.kind === "max");
  let canExceedMaxSide = node.modifiers.some(
    (m) => m.kind === "min" && (m.value ?? 0) > s,
  );
  const canBelowOne = node.modifiers.some(
    (m) => m.kind === "max" && (m.value ?? 1) < 1,
  );

  let expDice = node.count;
  let maxDice = node.count;
  let stage4Exp = 0;
  let stage4Max = 0;

  for (const mod of explodeMods) {
    const cp = getExplosionThreshold(mod, s);
    const m = countMatchingFaces(node.sides, cp);
    const outMatch = canMatchOutOfRange(cp, s, canBelowOne, canExceedMaxSide);
    if (m > 0) {
      const q = m / s;
      const chainExp =
        q >= 1 ? MAX_EXPLOSIONS : (1 - Math.pow(q, MAX_EXPLOSIONS)) / (1 - q);
      const p0 = hasPreClamp || outMatch ? 1 : q;
      const bonusExpPerDie = p0 * chainExp;
      stage4Exp = Math.min(ROLL_ESTIMATE_CLAMP, stage4Exp + expDice * bonusExpPerDie);
      expDice = Math.min(ROLL_ESTIMATE_CLAMP, expDice * (1 + bonusExpPerDie));
      stage4Max = Math.min(ROLL_ESTIMATE_CLAMP, stage4Max + maxDice * MAX_EXPLOSIONS);
      maxDice = Math.min(ROLL_ESTIMATE_CLAMP, maxDice * (1 + MAX_EXPLOSIONS));
    } else if (outMatch) {
      stage4Exp = Math.min(ROLL_ESTIMATE_CLAMP, stage4Exp + expDice);
      expDice = Math.min(ROLL_ESTIMATE_CLAMP, expDice * 2);
      stage4Max = Math.min(ROLL_ESTIMATE_CLAMP, stage4Max + maxDice);
      maxDice = Math.min(ROLL_ESTIMATE_CLAMP, maxDice * 2);
    }
  }

  for (const mod of compoundMods) {
    const cp = getExplosionThreshold(mod, s);
    const m = countMatchingFaces(node.sides, cp);
    const outMatch = canMatchOutOfRange(cp, s, canBelowOne, canExceedMaxSide);
    if (m > 0) {
      const q = m / s;
      const chainExp =
        q >= 1 ? MAX_EXPLOSIONS : (1 - Math.pow(q, MAX_EXPLOSIONS)) / (1 - q);
      const p0 = hasPreClamp || outMatch ? 1 : q;
      const bonusExpPerDie = p0 * chainExp;
      stage4Exp = Math.min(ROLL_ESTIMATE_CLAMP, stage4Exp + expDice * bonusExpPerDie);
      stage4Max = Math.min(ROLL_ESTIMATE_CLAMP, stage4Max + maxDice * MAX_EXPLOSIONS);
      canExceedMaxSide = true;
    } else if (outMatch) {
      stage4Exp = Math.min(ROLL_ESTIMATE_CLAMP, stage4Exp + expDice);
      stage4Max = Math.min(ROLL_ESTIMATE_CLAMP, stage4Max + maxDice);
      canExceedMaxSide = true;
    }
  }

  for (const mod of penetrateMods) {
    const cp = getExplosionThreshold(mod, s);
    const m = countMatchingFaces(node.sides, cp);
    const outMatch = canMatchOutOfRange(cp, s, canBelowOne, canExceedMaxSide);
    if (m > 0) {
      const q = m / s;
      const chainExp =
        q >= 1 ? MAX_EXPLOSIONS : (1 - Math.pow(q, MAX_EXPLOSIONS)) / (1 - q);
      const p0 = hasPreClamp || outMatch ? 1 : q;
      const bonusExpPerDie = p0 * chainExp;
      stage4Exp = Math.min(ROLL_ESTIMATE_CLAMP, stage4Exp + expDice * bonusExpPerDie);
      expDice = Math.min(ROLL_ESTIMATE_CLAMP, expDice * (1 + bonusExpPerDie));
      stage4Max = Math.min(ROLL_ESTIMATE_CLAMP, stage4Max + maxDice * MAX_EXPLOSIONS);
      maxDice = Math.min(ROLL_ESTIMATE_CLAMP, maxDice * (1 + MAX_EXPLOSIONS));
    } else if (outMatch) {
      stage4Exp = Math.min(ROLL_ESTIMATE_CLAMP, stage4Exp + expDice);
      expDice = Math.min(ROLL_ESTIMATE_CLAMP, expDice * 2);
      stage4Max = Math.min(ROLL_ESTIMATE_CLAMP, stage4Max + maxDice);
      maxDice = Math.min(ROLL_ESTIMATE_CLAMP, maxDice * 2);
    }
  }

  expectedRolls = Math.min(ROLL_ESTIMATE_CLAMP, expectedRolls + stage4Exp);
  maxRolls = Math.min(ROLL_ESTIMATE_CLAMP, maxRolls + stage4Max);
  return { expectedRolls, maxRolls, explosionModCount };
}

/**
 * Estimate per-sample roll cost across an AST for `analyze()` / Monte Carlo.
 * Uses worst-case `101^k` amplification when explosion modifiers are stacked on
 * one node (`explosionModCount >= 2`), and expected rolls per sample otherwise.
 */
export function estimateAstAnalyzeRolls(node: ASTNode): number {
  switch (node.type) {
    case "number":
      return 0;
    case "dice": {
      const { expectedRolls, maxRolls, explosionModCount } =
        estimateDiceNodeRolls(node);
      const cost = explosionModCount >= 2 ? maxRolls : Math.ceil(expectedRolls);
      return Math.min(ROLL_ESTIMATE_CLAMP, cost);
    }
    case "binary":
      return Math.min(
        ROLL_ESTIMATE_CLAMP,
        estimateAstAnalyzeRolls(node.left) + estimateAstAnalyzeRolls(node.right),
      );
    case "unary_minus":
      return estimateAstAnalyzeRolls(node.operand);
  }
}

// ─── Stage 1: Roll ───────────────────────────────────────────────────────────

export function stageRoll(
  count: number,
  sides: DiceSides,
  rng: RngFn,
): PipelineDie[] {
  const dice: PipelineDie[] = [];
  for (let i = 0; i < count; i++) {
    dice.push({
      value: rollSingleDie(sides, rng),
      kept: true,
      exploded: false,
    });
  }
  return dice;
}

// ─── Stage 2: Reroll ─────────────────────────────────────────────────────────

export function stageReroll(
  dice: PipelineDie[],
  mods: DiceModifier[],
  sides: DiceSides,
  rng: RngFn,
): void {
  const rerollMods = getModsByKind(mods, "reroll");
  const rerollOnceMods = getModsByKind(mods, "reroll_once");

  if (rerollMods.length === 0 && rerollOnceMods.length === 0) return;

  // Fast pre-check when unlimited reroll modifiers match every raw face:
  // reject guaranteed >MAX_REROLL_ROLLS blow-ups in O(mods) before burning RNG.
  const maxSide = resolveSides(sides);
  let keptCount = 0;
  for (const die of dice) {
    if (die.kept) keptCount++;
  }
  if (keptCount > 0 && rerollMods.length > 0) {
    let guaranteedRerolls = 0;
    for (const mod of rerollMods) {
      if (!mod.compare) continue;
      if (countMatchingFaces(sides, mod.compare) === maxSide) {
        guaranteedRerolls += keptCount * MAX_REROLLS;
        if (guaranteedRerolls > MAX_REROLL_ROLLS) {
          throw new ParseError(
            `Reroll limit of ${MAX_REROLL_ROLLS} exceeded`,
            0,
          );
        }
      }
    }
  }

  let totalRerolls = 0;

  // Unlimited reroll: keep rerolling while any compare matches (capped)
  for (const mod of rerollMods) {
    if (!mod.compare) continue;
    for (const die of dice) {
      if (!die.kept) continue;
      let iterations = 0;
      while (matchesCompare(die.value, mod.compare) && iterations < MAX_REROLLS) {
        if (totalRerolls >= MAX_REROLL_ROLLS) {
          throw new ParseError(
            `Reroll limit of ${MAX_REROLL_ROLLS} exceeded`,
            0,
          );
        }
        totalRerolls++;
        die.rerolledFrom = die.rerolledFrom ?? die.value;
        die.value = rollSingleDie(sides, rng);
        iterations++;
      }
    }
  }

  // Reroll once: reroll matching dice exactly once
  for (const mod of rerollOnceMods) {
    if (!mod.compare) continue;
    for (const die of dice) {
      if (!die.kept) continue;
      if (matchesCompare(die.value, mod.compare)) {
        if (totalRerolls >= MAX_REROLL_ROLLS) {
          throw new ParseError(
            `Reroll limit of ${MAX_REROLL_ROLLS} exceeded`,
            0,
          );
        }
        totalRerolls++;
        die.rerolledFrom = die.value;
        die.value = rollSingleDie(sides, rng);
      }
    }
  }
}

// ─── Stage 3: Min/Max Clamping ───────────────────────────────────────────────

export function stageMinMax(dice: PipelineDie[], mods: DiceModifier[]): void {
  const minMods = getModsByKind(mods, "min");
  const maxMods = getModsByKind(mods, "max");

  for (const mod of minMods) {
    const floor = mod.value!;
    if (!Number.isFinite(floor)) {
      throw new ParseError("Arithmetic overflow", 0);
    }
    for (const die of dice) {
      if (die.kept && die.value < floor) {
        die.value = floor;
      }
    }
  }

  for (const mod of maxMods) {
    const ceiling = mod.value!;
    if (!Number.isFinite(ceiling)) {
      throw new ParseError("Arithmetic overflow", 0);
    }
    for (const die of dice) {
      if (die.kept && die.value > ceiling) {
        die.value = ceiling;
      }
    }
  }
}

// ─── Stage 4: Explode / Compound / Penetrate ─────────────────────────────────

export function stageExplode(
  dice: PipelineDie[],
  mods: DiceModifier[],
  sides: DiceSides,
  rng: RngFn,
): void {
  const isFate = sides === "F";
  if (isFate) return; // Fate dice never explode

  const explodeMods = getModsByKind(mods, "explode");
  const compoundMods = getModsByKind(mods, "compound");
  const penetrateMods = getModsByKind(mods, "penetrate");
  if (
    explodeMods.length === 0 &&
    compoundMods.length === 0 &&
    penetrateMods.length === 0
  ) {
    return;
  }

  const maxSide = resolveSides(sides);

  // Fast pre-check when all raw faces match: reject guaranteed >MAX_EXPLOSION_ROLLS
  // blow-ups (e.g. `2d3!<=4!!>=1`, `1d6!>=1!>=1!>=1`) in O(mods) before drawing
  // thousands of CSPRNG samples. A single modifier on <=100 dice can do at most
  // `dice.length * MAX_EXPLOSIONS <= MAX_EXPLOSION_ROLLS` bonus rolls, so skip
  // the spread allocation and scan in that common case.
  const totalExplodeMods =
    explodeMods.length + compoundMods.length + penetrateMods.length;
  if (
    totalExplodeMods > 1 ||
    dice.length * MAX_EXPLOSIONS > MAX_EXPLOSION_ROLLS
  ) {
    let exactInitial = true;
    let guaranteedRawDice = 0;
    let guaranteedBonus = 0;
    for (const mod of [...explodeMods, ...compoundMods, ...penetrateMods]) {
      const threshold = getExplosionThreshold(mod, maxSide);
      if (countMatchingFaces(sides, threshold) !== maxSide) {
        break;
      }
      if (exactInitial) {
        let matchingInitial = 0;
        let inRangeKept = 0;
        for (const d of dice) {
          if (!d.kept) continue;
          if (matchesCompare(d.value, threshold)) matchingInitial++;
          if (d.value >= 1 && d.value <= maxSide) inRangeKept++;
        }
        guaranteedBonus += matchingInitial * MAX_EXPLOSIONS;
        if (guaranteedBonus > MAX_EXPLOSION_ROLLS) {
          throw new ParseError(
            `Explosion roll limit of ${MAX_EXPLOSION_ROLLS} exceeded`,
            0,
          );
        }
        if (mod.kind === "compound") break;
        guaranteedRawDice = matchingInitial * MAX_EXPLOSIONS + inRangeKept;
        exactInitial = false;
      } else {
        guaranteedBonus += guaranteedRawDice * MAX_EXPLOSIONS;
        if (guaranteedBonus > MAX_EXPLOSION_ROLLS) {
          throw new ParseError(
            `Explosion roll limit of ${MAX_EXPLOSION_ROLLS} exceeded`,
            0,
          );
        }
        if (mod.kind === "compound") break;
        guaranteedRawDice += guaranteedRawDice * MAX_EXPLOSIONS;
      }
    }
  }

  let totalExplosions = 0;

  // Standard exploding: add new dice
  for (const mod of explodeMods) {
    const threshold = getExplosionThreshold(mod, maxSide);
    const originalCount = dice.length;
    for (let i = 0; i < originalCount; i++) {
      // i < originalCount <= dice.length (the array only grows via push), so
      // dice[i] is always in-bounds and defined.
      const die = dice[i]!;
      if (!die.kept) continue;
      let current = die.value;
      let explosions = 0;
      while (matchesCompare(current, threshold) && explosions < MAX_EXPLOSIONS) {
        if (totalExplosions >= MAX_EXPLOSION_ROLLS) {
          throw new ParseError(
            `Explosion roll limit of ${MAX_EXPLOSION_ROLLS} exceeded`,
            0,
          );
        }
        totalExplosions++;
        const newValue = rollSingleDie(sides, rng);
        dice.push({ value: newValue, kept: true, exploded: true });
        current = newValue;
        explosions++;
      }
    }
  }

  // Compounding: sum into same die
  for (const mod of compoundMods) {
    const threshold = getExplosionThreshold(mod, maxSide);
    for (const die of dice) {
      if (!die.kept) continue;
      let current = die.value;
      let explosions = 0;
      while (matchesCompare(current, threshold) && explosions < MAX_EXPLOSIONS) {
        if (totalExplosions >= MAX_EXPLOSION_ROLLS) {
          throw new ParseError(
            `Explosion roll limit of ${MAX_EXPLOSION_ROLLS} exceeded`,
            0,
          );
        }
        totalExplosions++;
        const newValue = rollSingleDie(sides, rng);
        die.value += newValue;
        die.exploded = true;
        current = newValue;
        explosions++;
      }
    }
  }

  // Penetrating: add new dice but each explosion gets -1
  for (const mod of penetrateMods) {
    const threshold = getExplosionThreshold(mod, maxSide);
    const originalCount = dice.length;
    for (let i = 0; i < originalCount; i++) {
      // i < originalCount <= dice.length (the array only grows via push), so
      // dice[i] is always in-bounds and defined.
      const die = dice[i]!;
      if (!die.kept) continue;
      let current = die.value;
      let explosions = 0;
      while (matchesCompare(current, threshold) && explosions < MAX_EXPLOSIONS) {
        if (totalExplosions >= MAX_EXPLOSION_ROLLS) {
          throw new ParseError(
            `Explosion roll limit of ${MAX_EXPLOSION_ROLLS} exceeded`,
            0,
          );
        }
        totalExplosions++;
        const rawValue = rollSingleDie(sides, rng);
        const penValue = Math.max(1, rawValue - 1);
        dice.push({ value: penValue, kept: true, exploded: true });
        current = rawValue; // threshold check uses raw value
        explosions++;
      }
    }
  }
}

// ─── Stage 5: Keep/Drop ──────────────────────────────────────────────────────

export function stageKeepDrop(
  dice: PipelineDie[],
  mods: DiceModifier[],
): void {
  const keepDropMods = getModsByKind(mods, "kh", "kl", "dh", "dl");

  for (const mod of keepDropMods) {
    const n = mod.value ?? 1;
    const keptDice = dice.filter((d) => d.kept);
    const sorted = [...keptDice].sort((a, b) => a.value - b.value);

    switch (mod.kind) {
      case "kh": {
        const threshold = sorted.length - n;
        let dropped = 0;
        for (const d of sorted) {
          if (dropped < threshold) {
            d.kept = false;
            dropped++;
          }
        }
        break;
      }
      case "kl": {
        let kept = 0;
        for (const d of sorted) {
          if (kept < n) {
            kept++;
          } else {
            d.kept = false;
          }
        }
        break;
      }
      case "dh": {
        let dropped = 0;
        for (let i = sorted.length - 1; i >= 0 && dropped < n; i--) {
          // i is bounded to [0, sorted.length), so sorted[i] is defined.
          sorted[i]!.kept = false;
          dropped++;
        }
        break;
      }
      case "dl": {
        let dropped = 0;
        for (let i = 0; i < sorted.length && dropped < n; i++) {
          // i < sorted.length, so sorted[i] is defined.
          sorted[i]!.kept = false;
          dropped++;
        }
        break;
      }
    }
  }
}

// ─── Stage 6: Sort ───────────────────────────────────────────────────────────

export function stageSort(dice: PipelineDie[], mods: DiceModifier[]): void {
  const sortMod = mods.find(
    (m) => m.kind === "sort_asc" || m.kind === "sort_desc",
  );
  if (!sortMod) return;

  // Sort the kept dice in-place. Dropped dice stay at end.
  const kept = dice.filter((d) => d.kept);
  const dropped = dice.filter((d) => !d.kept);

  if (sortMod.kind === "sort_asc") {
    kept.sort((a, b) => a.value - b.value);
  } else {
    kept.sort((a, b) => b.value - a.value);
  }

  // Rebuild the array in-place
  dice.length = 0;
  dice.push(...kept, ...dropped);
}

// ─── Stage 7: Critical Mark ──────────────────────────────────────────────────

export function stageCriticalMark(
  dice: PipelineDie[],
  mods: DiceModifier[],
): void {
  const csCountMods = getModsByKind(mods, "cs_count");
  const cfCountMods = getModsByKind(mods, "cf_count");
  const csMarkMods = getModsByKind(mods, "cs_mark");
  const cfMarkMods = getModsByKind(mods, "cf_mark");

  const allCsMods = [...csCountMods, ...csMarkMods];
  const allCfMods = [...cfCountMods, ...cfMarkMods];
  if (allCsMods.length === 0 && allCfMods.length === 0) return;

  for (const die of dice) {
    if (!die.kept) continue;

    for (const mod of allCsMods) {
      if (mod.compare && matchesCompare(die.value, mod.compare)) {
        die.critical = "success";
      }
    }

    for (const mod of allCfMods) {
      if (mod.compare && matchesCompare(die.value, mod.compare)) {
        die.critical = "failure";
      }
    }
  }
}

// ─── Stage 8: Total ──────────────────────────────────────────────────────────

export function stageTotal(
  dice: PipelineDie[],
  resultMode: "sum" | "success_count",
  mods: DiceModifier[],
): number {
  if (resultMode === "sum") {
    let sum = 0;
    for (const d of dice) {
      if (d.kept) sum += d.value;
    }
    return sum;
  }

  const keptDice = dice.filter((d) => d.kept);

  // Success counting mode
  const csCountMods = getModsByKind(mods, "cs_count");
  const cfCountMods = getModsByKind(mods, "cf_count");

  let count = 0;
  for (const die of keptDice) {
    for (const mod of csCountMods) {
      if (mod.compare && matchesCompare(die.value, mod.compare)) {
        count++;
        break; // One success per die max
      }
    }
    for (const mod of cfCountMods) {
      if (mod.compare && matchesCompare(die.value, mod.compare)) {
        count--;
        break; // One failure per die max
      }
    }
  }

  return count;
}

// ─── Orchestrator ────────────────────────────────────────────────────────────

export function runPipeline(
  count: number,
  sides: DiceSides,
  modifiers: DiceModifier[],
  rng: RngFn,
  resultMode: "sum" | "success_count" = "sum",
): PipelineResult {
  // Stage 1: Roll
  const dice = stageRoll(count, sides, rng);

  if (modifiers.length > 0) {
    // Stage 2: Reroll
    stageReroll(dice, modifiers, sides, rng);

    // Stage 3: Min/Max
    stageMinMax(dice, modifiers);

    // Stage 4: Explode / Compound / Penetrate
    stageExplode(dice, modifiers, sides, rng);

    // Stage 5: Keep/Drop
    stageKeepDrop(dice, modifiers);

    // Stage 6: Sort
    stageSort(dice, modifiers);

    // Stage 7: Critical Mark
    stageCriticalMark(dice, modifiers);
  }

  // Stage 8: Total
  const total = stageTotal(dice, resultMode, modifiers);

  return { dice, total, resultMode };
}

// ─── Allocation-Free Scalar Total Pipeline (Monte Carlo Fast Path) ──────────

/** Pre-partitioned modifiers for a single `DiceNode`, compiled once before a
 *  Monte Carlo sampling loop so per-sample execution skips modifier filtering,
 *  object allocation, expression string building, sorting, and crit marking
 *  while preserving bit-for-bit identical RNG draw order and totals (e56eeeb4). */
export interface CompiledDiceSampler {
  readonly count: number;
  readonly sides: DiceSides;
  readonly maxSide: number;
  readonly isFate: boolean;
  readonly resultMode: "sum" | "success_count";
  readonly rerollMods: readonly DiceModifier[];
  readonly rerollOnceMods: readonly DiceModifier[];
  readonly minFloor: number | null;
  readonly maxCeiling: number | null;
  readonly explodeMods: readonly DiceModifier[];
  readonly compoundMods: readonly DiceModifier[];
  readonly penetrateMods: readonly DiceModifier[];
  readonly keepDropMods: readonly DiceModifier[];
  readonly csCountMods: readonly DiceModifier[];
  readonly cfCountMods: readonly DiceModifier[];
  readonly simpleScalarSum: boolean;
  readonly guaranteedRerollOverflow: boolean;
}

export function compileDiceSampler(node: DiceNode): CompiledDiceSampler {
  const mods = node.modifiers;
  const maxSide = resolveSides(node.sides);
  const isFate = node.sides === "F";
  const resultMode = node.resultMode ?? "sum";

  const rerollMods = getModsByKind(mods, "reroll");
  const rerollOnceMods = getModsByKind(mods, "reroll_once");
  const minMods = getModsByKind(mods, "min");
  const maxMods = getModsByKind(mods, "max");
  const explodeMods = isFate ? [] : getModsByKind(mods, "explode");
  const compoundMods = isFate ? [] : getModsByKind(mods, "compound");
  const penetrateMods = isFate ? [] : getModsByKind(mods, "penetrate");
  const keepDropMods = getModsByKind(mods, "kh", "kl", "dh", "dl");
  const csCountMods = getModsByKind(mods, "cs_count");
  const cfCountMods = getModsByKind(mods, "cf_count");

  let minFloor: number | null = null;
  for (const mod of minMods) {
    const floor = mod.value!;
    if (!Number.isFinite(floor)) {
      throw new ParseError("Arithmetic overflow", 0);
    }
    if (minFloor === null || floor > minFloor) minFloor = floor;
  }

  let maxCeiling: number | null = null;
  for (const mod of maxMods) {
    const ceiling = mod.value!;
    if (!Number.isFinite(ceiling)) {
      throw new ParseError("Arithmetic overflow", 0);
    }
    if (maxCeiling === null || ceiling < maxCeiling) maxCeiling = ceiling;
  }

  let guaranteedRerollOverflow = false;
  if (node.count > 0 && rerollMods.length > 0) {
    let guaranteedRerolls = 0;
    for (const mod of rerollMods) {
      if (!mod.compare) continue;
      if (countMatchingFaces(node.sides, mod.compare) === maxSide) {
        guaranteedRerolls += node.count * MAX_REROLLS;
        if (guaranteedRerolls > MAX_REROLL_ROLLS) {
          guaranteedRerollOverflow = true;
          break;
        }
      }
    }
  }

  const simpleScalarSum =
    resultMode === "sum" &&
    rerollMods.length === 0 &&
    rerollOnceMods.length === 0 &&
    explodeMods.length === 0 &&
    compoundMods.length === 0 &&
    penetrateMods.length === 0 &&
    keepDropMods.length === 0;

  return {
    count: node.count,
    sides: node.sides,
    maxSide,
    isFate,
    resultMode,
    rerollMods,
    rerollOnceMods,
    minFloor,
    maxCeiling,
    explodeMods,
    compoundMods,
    penetrateMods,
    keepDropMods,
    csCountMods,
    cfCountMods,
    simpleScalarSum,
    guaranteedRerollOverflow,
  };
}

/** Execute a compiled dice sampler using a caller-owned flat numeric scratch
 *  array (`scratch`) so zero per-die objects are allocated across samples.
 *  Identical RNG draw sequence and total to `runPipeline(...).total`. */
export function runCompiledDiceTotal(
  spec: CompiledDiceSampler,
  rng: RngFn,
  scratch: number[],
): number {
  const { count, sides, maxSide, isFate, minFloor, maxCeiling } = spec;

  // Fast scalar path: zero buffer writes when no reroll/explode/keep-drop/success-count.
  // Covers e.g. `500d1000`, `500d1000sa`, `500d1000min2`, `4dF` in pure scalar arithmetic.
  if (spec.simpleScalarSum) {
    let sum = 0;
    if (minFloor === null && maxCeiling === null) {
      if (isFate) {
        for (let i = 0; i < count; i++) sum += rng(0, 2) - 1;
      } else {
        for (let i = 0; i < count; i++) sum += rng(1, maxSide);
      }
    } else {
      for (let i = 0; i < count; i++) {
        let v = isFate ? rng(0, 2) - 1 : rng(1, maxSide);
        if (minFloor !== null && v < minFloor) v = minFloor;
        if (maxCeiling !== null && v > maxCeiling) v = maxCeiling;
        sum += v;
      }
    }
    return sum;
  }

  // Stage 1: Roll into flat numeric scratch buffer
  scratch.length = count;
  if (isFate) {
    for (let i = 0; i < count; i++) scratch[i] = rng(0, 2) - 1;
  } else {
    for (let i = 0; i < count; i++) scratch[i] = rng(1, maxSide);
  }

  // Stage 2: Reroll
  if (spec.rerollMods.length > 0 || spec.rerollOnceMods.length > 0) {
    if (spec.guaranteedRerollOverflow) {
      throw new ParseError(`Reroll limit of ${MAX_REROLL_ROLLS} exceeded`, 0);
    }
    let totalRerolls = 0;
    for (let m = 0; m < spec.rerollMods.length; m++) {
      const cp = spec.rerollMods[m]!.compare;
      if (!cp) continue;
      for (let i = 0; i < scratch.length; i++) {
        let v = scratch[i]!;
        let iterations = 0;
        while (matchesCompare(v, cp) && iterations < MAX_REROLLS) {
          if (totalRerolls >= MAX_REROLL_ROLLS) {
            throw new ParseError(`Reroll limit of ${MAX_REROLL_ROLLS} exceeded`, 0);
          }
          totalRerolls++;
          v = isFate ? rng(0, 2) - 1 : rng(1, maxSide);
          iterations++;
        }
        scratch[i] = v;
      }
    }
    for (let m = 0; m < spec.rerollOnceMods.length; m++) {
      const cp = spec.rerollOnceMods[m]!.compare;
      if (!cp) continue;
      for (let i = 0; i < scratch.length; i++) {
        if (matchesCompare(scratch[i]!, cp)) {
          if (totalRerolls >= MAX_REROLL_ROLLS) {
            throw new ParseError(`Reroll limit of ${MAX_REROLL_ROLLS} exceeded`, 0);
          }
          totalRerolls++;
          scratch[i] = isFate ? rng(0, 2) - 1 : rng(1, maxSide);
        }
      }
    }
  }

  // Stage 3: Min/Max Clamping (note: runPipeline applies all minMods then all maxMods,
  // so minFloor is checked before maxCeiling — exact same semantics even when min > max).
  if (minFloor !== null) {
    for (let i = 0; i < scratch.length; i++) {
      if (scratch[i]! < minFloor) scratch[i] = minFloor;
    }
  }
  if (maxCeiling !== null) {
    for (let i = 0; i < scratch.length; i++) {
      if (scratch[i]! > maxCeiling) scratch[i] = maxCeiling;
    }
  }

  // Stage 4: Explode / Compound / Penetrate
  const totalExplodeMods =
    spec.explodeMods.length + spec.compoundMods.length + spec.penetrateMods.length;
  if (totalExplodeMods > 0) {
    if (totalExplodeMods > 1 || scratch.length * MAX_EXPLOSIONS > MAX_EXPLOSION_ROLLS) {
      let exactInitial = true;
      let guaranteedRawDice = 0;
      let guaranteedBonus = 0;
      const allExp = [...spec.explodeMods, ...spec.compoundMods, ...spec.penetrateMods];
      for (let m = 0; m < allExp.length; m++) {
        const mod = allExp[m]!;
        const threshold = getExplosionThreshold(mod, maxSide);
        if (countMatchingFaces(sides, threshold) !== maxSide) break;
        if (exactInitial) {
          let matchingInitial = 0;
          let inRangeKept = 0;
          for (let i = 0; i < scratch.length; i++) {
            const v = scratch[i]!;
            if (matchesCompare(v, threshold)) matchingInitial++;
            if (v >= 1 && v <= maxSide) inRangeKept++;
          }
          guaranteedBonus += matchingInitial * MAX_EXPLOSIONS;
          if (guaranteedBonus > MAX_EXPLOSION_ROLLS) {
            throw new ParseError(`Explosion roll limit of ${MAX_EXPLOSION_ROLLS} exceeded`, 0);
          }
          if (mod.kind === "compound") break;
          guaranteedRawDice = matchingInitial * MAX_EXPLOSIONS + inRangeKept;
          exactInitial = false;
        } else {
          guaranteedBonus += guaranteedRawDice * MAX_EXPLOSIONS;
          if (guaranteedBonus > MAX_EXPLOSION_ROLLS) {
            throw new ParseError(`Explosion roll limit of ${MAX_EXPLOSION_ROLLS} exceeded`, 0);
          }
          if (mod.kind === "compound") break;
          guaranteedRawDice += guaranteedRawDice * MAX_EXPLOSIONS;
        }
      }
    }

    let totalExplosions = 0;
    for (let m = 0; m < spec.explodeMods.length; m++) {
      const threshold = getExplosionThreshold(spec.explodeMods[m]!, maxSide);
      const originalCount = scratch.length;
      for (let i = 0; i < originalCount; i++) {
        let current = scratch[i]!;
        let explosions = 0;
        while (matchesCompare(current, threshold) && explosions < MAX_EXPLOSIONS) {
          if (totalExplosions >= MAX_EXPLOSION_ROLLS) {
            throw new ParseError(`Explosion roll limit of ${MAX_EXPLOSION_ROLLS} exceeded`, 0);
          }
          totalExplosions++;
          const newValue = rng(1, maxSide);
          scratch.push(newValue);
          current = newValue;
          explosions++;
        }
      }
    }
    for (let m = 0; m < spec.compoundMods.length; m++) {
      const threshold = getExplosionThreshold(spec.compoundMods[m]!, maxSide);
      for (let i = 0; i < scratch.length; i++) {
        let current = scratch[i]!;
        let sumVal = current;
        let explosions = 0;
        while (matchesCompare(current, threshold) && explosions < MAX_EXPLOSIONS) {
          if (totalExplosions >= MAX_EXPLOSION_ROLLS) {
            throw new ParseError(`Explosion roll limit of ${MAX_EXPLOSION_ROLLS} exceeded`, 0);
          }
          totalExplosions++;
          const newValue = rng(1, maxSide);
          sumVal += newValue;
          current = newValue;
          explosions++;
        }
        scratch[i] = sumVal;
      }
    }
    for (let m = 0; m < spec.penetrateMods.length; m++) {
      const threshold = getExplosionThreshold(spec.penetrateMods[m]!, maxSide);
      const originalCount = scratch.length;
      for (let i = 0; i < originalCount; i++) {
        let current = scratch[i]!;
        let explosions = 0;
        while (matchesCompare(current, threshold) && explosions < MAX_EXPLOSIONS) {
          if (totalExplosions >= MAX_EXPLOSION_ROLLS) {
            throw new ParseError(`Explosion roll limit of ${MAX_EXPLOSION_ROLLS} exceeded`, 0);
          }
          totalExplosions++;
          const rawValue = rng(1, maxSide);
          scratch.push(Math.max(1, rawValue - 1));
          current = rawValue;
          explosions++;
        }
      }
    }
  }

  // Stage 5: Keep/Drop — sort flat numbers ascending ONCE, then adjust [lo, hi) window.
  let lo = 0;
  let hi = scratch.length;
  if (spec.keepDropMods.length > 0 && hi > 0) {
    scratch.sort((a, b) => a - b);
    for (let m = 0; m < spec.keepDropMods.length; m++) {
      const mod = spec.keepDropMods[m]!;
      const n = mod.value ?? 1;
      const len = hi - lo;
      if (len <= 0) break;
      switch (mod.kind) {
        case "kh": {
          const drop = Math.max(0, len - n);
          lo += Math.min(len, drop);
          break;
        }
        case "kl": {
          hi = lo + Math.min(len, Math.max(0, n));
          break;
        }
        case "dh": {
          hi -= Math.min(len, Math.max(0, n));
          break;
        }
        case "dl": {
          lo += Math.min(len, Math.max(0, n));
          break;
        }
      }
    }
  }

  // Stages 6 & 7 (sort & critical mark) are display-only and never affect total.

  // Stage 8: Total
  if (spec.resultMode === "sum") {
    let sum = 0;
    for (let i = lo; i < hi; i++) sum += scratch[i]!;
    return sum;
  }

  let net = 0;
  for (let i = lo; i < hi; i++) {
    const v = scratch[i]!;
    for (let m = 0; m < spec.csCountMods.length; m++) {
      const cp = spec.csCountMods[m]!.compare;
      if (cp && matchesCompare(v, cp)) {
        net++;
        break;
      }
    }
    for (let m = 0; m < spec.cfCountMods.length; m++) {
      const cp = spec.cfCountMods[m]!.compare;
      if (cp && matchesCompare(v, cp)) {
        net--;
        break;
      }
    }
  }
  return net;
}
