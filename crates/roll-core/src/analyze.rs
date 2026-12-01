//! Exact probability distribution analyzer, order-statistic DP, and Monte Carlo fallback (`Roll 3.0 §5`).
//!
//! `"Exact"` in Roll 3.0 means exact for the bounded `roll-core` engine pipeline as built
//! (`crates/roll-core/src/eval.rs`), including its per-die `MAX_REROLLS = 100` and
//! `MAX_EXPLOSIONS = 100` loop caps, and is never an unlabelled approximation.

use alloc::collections::btree_map::Entry;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::num::NonZeroU64;
use rand_chacha::ChaCha12Rng;
use rand_core::{Rng, SeedableRng};

use crate::ast::{
    BinaryOp, ClampBounds, CompareOp, ComparePoint, DiceSides, DiceSpec, ExplosionRule,
    ExplosionVariant, Expr, KeepDropOp, MAX_EXPLOSIONS, MAX_REROLLS, MAX_TOTAL_DRAWS, ResultMode,
};
use crate::error::{ReceiptVerifyError, RollError};
use crate::eval::{
    EvalScratch, checked_div_floor, evaluate_total_with_source, evaluate_with_source,
    pool_die_delta,
};
use crate::math::{canon_f64, log2_f64, powi_u32, sqrt_f64};
use crate::rng::DrawSource;
use crate::support::{DrawContext, Tri};

/// Maximum sum of base dice counts across an AST accepted by [`analyze`] and [`compare`] (`§5.3`).
pub const MAX_ANALYZE_DICE: u32 = 1_000;

/// AST-wide exact transition budget across all nodes in a single [`analyze`] main pass (`§5.2`, `§5.3`),
/// per-divisor transition cap in the `§5.4` divisor pre-pass, and per-pair support-product / margin cap
/// `|A| * |B| <= MAX_EXACT_STATES` in general binary convolutions and [`compare`].
///
/// ### Exact-budget rule (`MAX_EXACT_STATES = 10_000_000`, `MAX_EXACT_LIVE_STATES = 3_000_000`)
/// A single `ExactBudget` is threaded through `try_exact` across the entire AST and checked
/// **before** every allocation and inner loop:
/// 1. **Cumulative transitions (`<= MAX_EXACT_STATES = 10_000_000`):** monotonically sums
///    executed transitions across every node in the AST (`1` unit per `Accum::Dense` / DP step;
///    `1` unit per `FLAT_CONTIGUOUS_PAIRS_PER_STATE = 16` flat contiguous FMA pairs;
///    `SPARSE_TRANSITION_WEIGHT = 10` units per `BTreeMap` lookup/insert). Unexecuted steps
///    that fail the pre-check do not advance the counter, preserving unspent budget for
///    sibling error-isolation checks (`§5.4` item 3).
/// 2. **Live retained state slots (`<= MAX_EXACT_LIVE_STATES = 3_000_000 <= MAX_EXACT_STATES`):**
///    tracks simultaneously live state slots across all active stack frames, operand
///    distributions, `convolve_n` power tables, `order_statistic_dp` buckets, and active
///    accumulators (`1` slot per `16`-byte `Vec`/dense entry; `SPARSE_STATE_SLOTS = 4` slots
///    per `BTreeMap` entry; `explosion_chain_sum_pmf` additionally caps `finished.len()` at
///    `MAX_EXPLOSION_FINISHED_STATES = 250_000`). Aborted subtrees restore the caller's
///    live-state baseline when their temporaries drop.
/// 3. **Divisor check (`§5.4`):** before the main `try_exact` pass begins, `precheck_divisors`
///    decides every `BinaryOp::DivFloor` division with a support-only pass and, where that is not
///    enough, overflow-tolerant exact rounds in which every item has a budget of its own (caps
///    `1 << 16`, `1 << 20`, then `MAX_EXACT_STATES`), so neither sibling order nor main-budget
///    exhaustion can hide a reachable zero.
pub const MAX_EXACT_STATES: usize = 10_000_000;

/// Maximum simultaneously retained state slots across all active stack frames and buffers
/// during an exact [`analyze`] pass (`3_000_000 <= MAX_EXACT_STATES`, `< 48 MiB` peak heap).
pub const MAX_EXACT_LIVE_STATES: usize = 3_000_000;

/// Raw `u64` draw headroom reserved below [`MAX_TOTAL_DRAWS`] (`2,100,000`) for 64-bit Lemire
/// multiplication-rejection retries before [`analyze`] may certify a distribution as
/// [`AnalysisMethod::Exact`] (`80,000` raw draws, matching `crates/roll-core/src/ast.rs:40-54`).
///
/// At `expr_max_die_rolls(expr) == MAX_TOTAL_DRAWS`, even a single Lemire rejection retry (`2^64 mod s != 0`)
/// pushes `eval.rs` over `MAX_TOTAL_DRAWS` into `Err(RollError::DrawBudgetExceeded)` — an outcome not
/// modelled by independent per-die convolution. Requiring `expr_max_die_rolls(expr) <= MAX_EXACT_DIE_ROLLS`
/// (`2_020_000`) guarantees at least `80_000` retry draws of headroom (for `s <= 1,000,000`, per-draw
/// retry probability is `(2^64 mod s) / 2^64 <= 997,870 / 2^64 < 5.42e-14`, so across `2,100,000`
/// raw draws `P(> 80,000 retries)` is `~10^-913,759 < 10^-913,000`).
pub const EXACT_DRAW_RETRY_MARGIN: u64 = 80_000;

/// Maximum worst-case `roll_single_die` invocations (`2,020_000 = MAX_TOTAL_DRAWS - EXACT_DRAW_RETRY_MARGIN`)
/// permitted for [`analyze`] to label a distribution [`AnalysisMethod::Exact`].
pub const MAX_EXACT_DIE_ROLLS: u64 = (MAX_TOTAL_DRAWS as u64) - EXACT_DRAW_RETRY_MARGIN;

/// Live-state slot weight of one `BTreeMap<i64, f64>` entry (`~40–48` bytes vs `16`-byte `Vec` slot).
const SPARSE_STATE_SLOTS: usize = 4;

/// Transition weight of one `BTreeMap<i64, f64>` probe (`O(log N)` tree walk vs `O(1)` slice index).
const SPARSE_TRANSITION_WEIGHT: u128 = 10;

/// Flat contiguous slice FMA pairs (`dest[j] += pa * pb`) per transition unit in `convolve_contiguous`
/// and `subtract_contiguous` (`~20–35×` faster per pair than `Accum::Dense` / `BTreeMap` transitions).
const FLAT_CONTIGUOUS_PAIRS_PER_STATE: u128 = 16;

/// Maximum distinct finished totals retained by `explosion_chain_sum_pmf` before aborting to Monte Carlo.
const MAX_EXPLOSION_FINISHED_STATES: usize = 250_000;

/// Work ceiling of one [`analyze`] call, in work units (`§5.3`).
///
/// The cost model below (this ceiling, [`EXACT_TRANSITION_WORK`], every
/// `MC_WORK_PER_*` weight and the counting rules) is **normative**, spec `§5.3.1`: the TypeScript
/// port must reproduce the same refusals and sample counts. The calibration figures below are a
/// note, not part of the contract.
///
/// ### Work units and calibration
/// One work unit is a quarter of a nanosecond of release-build time on the reference machine
/// (Intel Core Ultra 9 285K, `x86_64-pc-windows-msvc`, `rustc 1.98.1`). The weights below were fitted
/// to per-sample `monte_carlo_distribution` timings of 95 input shapes, taking for each shape the
/// slowest of three differently linked release binaries (the same source runs tight loops up to
/// 3x slower in one code layout than another). Against that slowest-of-three envelope, charged work
/// was within a factor of about 3 of measured time and never below about 0.9 times it. On a single
/// build the spread is wider: an independent tester measured about 5.8x over sampled runs (7.9x
/// counting one refusal). No run to this ceiling took more than about 0.93 s on that machine. These
/// figures are a calibration note only.
///
/// The ceiling covers the exact phase and the Monte Carlo phase together: exact transitions are
/// charged at [`EXACT_TRANSITION_WORK`] each, and the sampler gets what is left. Each side of
/// [`compare`] gets this same ceiling, less that side's own exact work.
///
/// ### Per-sample charge
/// After `completed` samples the sampler has charged
/// `MC_WORK_PER_DRAW * draws + completed * (MC_WORK_PER_SAMPLE + fixed(expr))`, where `draws` counts
/// every RNG word taken and `fixed(expr)` sums [`MC_WORK_PER_NODE`] per AST node and, per dice
/// group of `n` dice (`s` faces):
/// - [`MC_WORK_PER_GROUP`];
/// - `n` times: [`MC_WORK_PER_REROLL_SCAN`] per `r`, [`MC_WORK_PER_REROLL_ONCE_SCAN`] per `ro`,
///   [`MC_WORK_PER_CLAMPED_DIE`] with a clamp, [`MC_WORK_PER_EXPLODING_DIE`] with an explosion;
/// - [`MC_WORK_PER_UNPREDICTABLE_TEST`] per die with an explosion and
///   [`MC_WORK_PER_UNPREDICTABLE_REROLL`] per die per `r`/`ro`, each weighted by `4 m (s - m) / s^2`
///   for the `m` faces its compare point matches (an even split costs a branch miss per test);
/// - [`MC_WORK_PER_CHILD`] per expected exploded child, `n * m / (s - m)`, capped at
///   `n * MAX_EXPLOSIONS`;
/// - per keep/drop modifier over a pool of `len` dice of which `kept` are still kept:
///   [`MC_WORK_PER_KEEP_OP`] (plus [`MC_WORK_PER_LARGE_SORT`] when `kept > 20`),
///   [`MC_WORK_PER_COLLECTED_DIE`] per pool die (plus [`MC_WORK_PER_RECOLLECTED_DIE`] after the
///   first modifier), [`MC_WORK_PER_SORT_STEP`] per `kept * ilog2(max(min(kept, distinct), 2))`
///   (plus [`MC_WORK_PER_WIDE_SORT_STEP`] when the die has more than 16 distinct values), and
///   [`MC_WORK_PER_MIXED_DIE`] per `4 * kept' * (len - kept') / len` for the `kept'` left after it;
/// - [`MC_WORK_PER_POOL_TEST`] per pool die per `cs`/`cf` compare point.
pub const MAX_ANALYSIS_WORK: u64 = 3_710_000_000;

/// Work charged per exact transition against [`MAX_ANALYSIS_WORK`] (`§5.3`).
pub const EXACT_TRANSITION_WORK: u64 = 40;

/// Minimum Monte Carlo samples behind any default [`analyze`] or [`compare`] result (`§5.3`,
/// Director 2026-11-14). Below it the call returns [`RollError::AnalysisTooExpensive`];
/// [`analyze_with_min_samples`] and [`compare_with_min_samples`] lower it explicitly.
pub const MIN_MONTE_CARLO_SAMPLES: u32 = 10_000;

/// Monte Carlo work per sample (result tally and expression walk entry).
const MC_WORK_PER_SAMPLE: u64 = 628;
/// Monte Carlo work per AST node visited.
const MC_WORK_PER_NODE: u64 = 54;
/// Monte Carlo work per dice group (scratch reset and stage dispatch).
const MC_WORK_PER_GROUP: u64 = 23;
/// Monte Carlo work per RNG draw (Lemire mapping, push and final sum).
const MC_WORK_PER_DRAW: u64 = 38;
/// Monte Carlo work per die per `r` modifier scan.
const MC_WORK_PER_REROLL_SCAN: u64 = 5;
/// Monte Carlo work per die per `ro` modifier scan.
const MC_WORK_PER_REROLL_ONCE_SCAN: u64 = 3;
/// Monte Carlo work per clamped die.
const MC_WORK_PER_CLAMPED_DIE: u64 = 36;
/// Monte Carlo work per exploding initial die.
const MC_WORK_PER_EXPLODING_DIE: u64 = 15;
/// Monte Carlo work per die per explosion test at `4 m (s - m) / s^2 == 1`.
const MC_WORK_PER_UNPREDICTABLE_TEST: u64 = 28;
/// Monte Carlo work per die per reroll test at `4 m (s - m) / s^2 == 1`.
const MC_WORK_PER_UNPREDICTABLE_REROLL: u64 = 6;
/// Monte Carlo work per expected exploded child die beyond its draw.
const MC_WORK_PER_CHILD: u64 = 1;
/// Monte Carlo work per keep/drop modifier.
const MC_WORK_PER_KEEP_OP: u64 = 124;
/// Monte Carlo work per keep/drop modifier sorting more than 20 dice (the sort's scratch buffer).
const MC_WORK_PER_LARGE_SORT: u64 = 8_800;
/// Monte Carlo work per die collected for one keep/drop modifier.
const MC_WORK_PER_COLLECTED_DIE: u64 = 3;
/// Monte Carlo work per die collected again for each keep/drop modifier after the first.
const MC_WORK_PER_RECOLLECTED_DIE: u64 = 9;
/// Monte Carlo work per keep/drop sort step (`kept * ilog2(max(min(kept, distinct), 2))`).
const MC_WORK_PER_SORT_STEP: u64 = 3;
/// Extra Monte Carlo work per sort step when a die has more than 16 distinct values.
const MC_WORK_PER_WIDE_SORT_STEP: u64 = 13;
/// Monte Carlo work per die of a kept/dropped mixture (`4 * kept * (len - kept) / len`).
const MC_WORK_PER_MIXED_DIE: u64 = 18;
/// Monte Carlo work per die per pool `cs`/`cf` compare point.
const MC_WORK_PER_POOL_TEST: u64 = 23;

/// Default trial count for [`AnalysisMethod::MonteCarlo`] (`§5.3`).
pub const DEFAULT_MONTE_CARLO_SAMPLES: u32 = 100_000;

/// Fixed 32-byte `ChaCha12Rng` key used by the deterministic Monte Carlo fallback (`§5.3`).
pub const MONTE_CARLO_DEFAULT_SEED: &[u8; 32] = b"roll.v3.montecarlo.default.seed!";

/// Threshold on `(max_key - min_key + 1)` below which flat dense array accumulation is used
/// instead of `BTreeMap` (`1_048_576 = 2^20` entries = `16 MiB`; both produce bit-for-bit
/// identical sorted `(i64, f64)` entries, covering `1d1000 * 1d1000` at span `1_000_000`).
const MAX_DENSE_SPAN: u128 = 1_048_576;

#[inline]
fn neumaier_add(sum: &mut f64, comp: &mut f64, val: f64) {
    let t = *sum + val;
    if sum.abs() >= val.abs() {
        *comp += (*sum - t) + val;
    } else {
        *comp += (val - t) + *sum;
    }
    *sum = t;
}

#[inline]
fn neumaier_sum_entries(slice: &[(i64, f64)]) -> f64 {
    let mut sum = 0.0_f64;
    let mut comp = 0.0_f64;
    for &(_, p) in slice {
        neumaier_add(&mut sum, &mut comp, p);
    }
    (sum + comp).max(0.0)
}

#[inline]
fn normalize_if_singleton(entries: &mut [(i64, f64)]) {
    if entries.len() == 1 {
        entries[0].1 = 1.0;
    }
}

/// Discrete integer probability distribution (`Roll 3.0 §1.2`, `§5.4`).
///
/// Entries are strictly ascending by `i64` outcome value. An integer is present in
/// `entries` iff at least one valid execution path reaches it with positive rational
/// probability, even when its IEEE-754 `f64` probability underflows to `0.0`.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Distribution {
    entries: Vec<(i64, f64)>,
}

/// Engine loop caps exercised by an [`AnalysisMethod::Exact`] distribution (`§5.3`).
///
/// Only caps actually reachable on the analyzed expression are populated (`Some(100)`).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ModelledCaps {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_explosions: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_rerolls: Option<u32>,
}

impl ModelledCaps {
    fn merge_from(&mut self, other: Self) {
        if other.max_explosions.is_some() {
            self.max_explosions = other.max_explosions;
        }
        if other.max_rerolls.is_some() {
            self.max_rerolls = other.max_rerolls;
        }
    }

    const fn into_option(self) -> Option<Self> {
        if self.max_explosions.is_some() || self.max_rerolls.is_some() {
            Some(self)
        } else {
            None
        }
    }
}

/// Provenance tag reporting whether a distribution is closed-form exact or sampled (`§5.3`).
#[derive(Copy, Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AnalysisMethod {
    Exact {
        #[serde(skip_serializing_if = "Option::is_none")]
        caps: Option<ModelledCaps>,
    },
    /// A sampled estimate from `samples` engine evaluations.
    ///
    /// Each probability is a count divided by `samples`. The distribution's `min`, `max` and
    /// percentiles are **observed** values: outcomes rarer than about `3 / samples` are likely
    /// missing, so the true range can be wider than the reported one.
    MonteCarlo {
        samples: u32,
        /// Worst-case 95% half-width of any single probability, `1.96 * sqrt(0.25 / samples)`
        /// (the maximum over `p` of `1.96 * sqrt(p * (1 - p) / samples)`): `0.0098` at the
        /// `MIN_MONTE_CARLO_SAMPLES` floor and `0.0031` at `DEFAULT_MONTE_CARLO_SAMPLES`. For
        /// [`compare`] it uses the smaller side's `samples`.
        ci95_half_width: f64,
        /// Whether the support pass (`crate::support::overflow_possible`) found a reachable `i64`
        /// arithmetic operation it could not rule out overflowing (`§5.4` covers only a zero
        /// divisor, never this): `samples` sampled trials may then include some that error with
        /// [`crate::error::RollError::ArithmeticOverflow`] instead of contributing to the
        /// distribution, however rare the overflowing face combination is. Omitted from the wire
        /// form when `false` (`§5.3`).
        #[serde(default, skip_serializing_if = "core::ops::Not::not")]
        overflow_possible: bool,
    },
}

impl AnalysisMethod {
    /// The Monte Carlo tag for `samples` completed trials, with its worst-case 95% half-width and
    /// `overflow_possible: false`.
    pub fn monte_carlo(samples: u32) -> Self {
        Self::monte_carlo_with_overflow(samples, false)
    }

    /// [`Self::monte_carlo`], additionally flagging whether the support pass could not rule out a
    /// reachable `i64` arithmetic overflow (`crate::support::overflow_possible`).
    pub fn monte_carlo_with_overflow(samples: u32, overflow_possible: bool) -> Self {
        Self::MonteCarlo {
            samples,
            ci95_half_width: canon_f64(1.96 * sqrt_f64(0.25 / f64::from(samples.max(1)))),
            overflow_possible,
        }
    }
}

/// Summary statistics over a [`Distribution`] (`§1.2`).
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct DistributionStats {
    #[serde(with = "crate::codec::i64_str")]
    pub min: i64,
    #[serde(with = "crate::codec::i64_str")]
    pub max: i64,
    pub mean: f64,
    #[serde(with = "crate::codec::i64_str")]
    pub median: i64,
    #[serde(with = "crate::codec::i64_str")]
    pub mode: i64,
    pub stddev: f64,
    pub percentiles: BTreeMap<u8, i64>,
    pub entropy: f64,
}

/// Direction for [`Distribution::target_for_probability`] (`§1.2`).
#[derive(Copy, Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetDirection {
    AtLeast,
    AtMost,
}

/// Complete output of [`analyze`] (`§1.2`).
#[derive(Clone, Debug, PartialEq)]
pub struct AnalysisReport {
    pub distribution: Distribution,
    pub stats: DistributionStats,
    pub method: AnalysisMethod,
}

/// Head-to-head comparison report produced by [`compare`] (`§1.2`, `§5.3`).
#[derive(Clone, Debug, PartialEq)]
pub struct ComparisonReport {
    pub left: AnalysisReport,
    pub right: AnalysisReport,
    pub p_left_greater: f64,
    pub p_equal: f64,
    pub p_right_greater: f64,
    pub mean_margin: f64,
    pub margin: Option<Distribution>,
    pub method: AnalysisMethod,
}

/// Result of exact prefix-tape brute-force enumeration over `eval.rs` (`§9.3`).
#[derive(Clone, Debug, PartialEq)]
pub struct PrefixOracleResult {
    pub distribution: Distribution,
    pub tail_mass: f64,
    pub leaves: usize,
}

impl Distribution {
    /// Constructs a point-mass distribution `{(value, 1.0)}`.
    pub fn point(value: i64) -> Self {
        Self {
            entries: vec![(value, 1.0)],
        }
    }

    /// Borrows the ascending `(outcome, probability)` entries slice.
    pub fn entries(&self) -> &[(i64, f64)] {
        &self.entries
    }

    /// Number of reachable integer outcomes in the support.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if the distribution has no entries.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Returns `true` iff `target` is a reachable outcome of the distribution (`§5.4`),
    /// even when its `f64` probability underflowed to `0.0`.
    pub fn is_reachable(&self, target: i64) -> bool {
        self.entries
            .binary_search_by_key(&target, |&(v, _)| v)
            .is_ok()
    }

    /// Computes $P(X \ge \text{target})$.
    pub fn prob_at_least(&self, target: i64) -> f64 {
        let start = self.entries.partition_point(|&(v, _)| v < target);
        canon_f64(neumaier_sum_entries(&self.entries[start..]))
    }

    /// Computes $P(X \le \text{target})$.
    pub fn prob_at_most(&self, target: i64) -> f64 {
        let end = self.entries.partition_point(|&(v, _)| v <= target);
        canon_f64(neumaier_sum_entries(&self.entries[..end]))
    }

    /// Returns $P(X = \text{target})$, or `0.0` if `target` is outside the support.
    pub fn prob_exactly(&self, target: i64) -> f64 {
        match self.entries.binary_search_by_key(&target, |&(v, _)| v) {
            Ok(idx) => canon_f64(self.entries[idx].1),
            Err(_) => 0.0,
        }
    }

    /// Computes $P(\text{lo} \le X \le \text{hi})$. Returns `0.0` when `lo > hi`.
    pub fn prob_in_range(&self, lo: i64, hi: i64) -> f64 {
        if lo > hi {
            return 0.0;
        }
        let start = self.entries.partition_point(|&(v, _)| v < lo);
        let end = self.entries.partition_point(|&(v, _)| v <= hi);
        canon_f64(neumaier_sum_entries(&self.entries[start..end]))
    }

    /// Cumulative distribution function $v \mapsto P(X \le v)$ in ascending support order.
    pub fn cdf(&self) -> Vec<(i64, f64)> {
        let mut out = Vec::with_capacity(self.entries.len());
        let mut cumulative = 0.0_f64;
        let mut comp = 0.0_f64;
        for &(v, p) in &self.entries {
            neumaier_add(&mut cumulative, &mut comp, p);
            out.push((v, canon_f64((cumulative + comp).max(0.0))));
        }
        out
    }

    /// Survival (complementary CDF) function $v \mapsto P(X \ge v)$ in ascending support order.
    pub fn survival(&self) -> Vec<(i64, f64)> {
        let total = neumaier_sum_entries(&self.entries);
        let mut out = Vec::with_capacity(self.entries.len());
        let mut below = 0.0_f64;
        let mut below_comp = 0.0_f64;
        for &(v, p) in &self.entries {
            let surv = (total - (below + below_comp)).max(0.0);
            out.push((v, canon_f64(surv)));
            neumaier_add(&mut below, &mut below_comp, p);
        }
        out
    }

    /// Break-even target solver (`§1.2`, `§9.2`):
    /// - `TargetDirection::AtLeast`: largest reachable `T` satisfying $P(X \ge T) \ge p$.
    /// - `TargetDirection::AtMost`: smallest reachable `T` satisfying $P(X \le T) \ge p$.
    ///
    /// Requires finite `p` in `(0.0, 1.0]`; returns [`RollError::InvalidProbability`] otherwise.
    pub fn target_for_probability(&self, p: f64, dir: TargetDirection) -> Result<i64, RollError> {
        if !p.is_finite() || p <= 0.0 || p > 1.0 {
            return Err(RollError::InvalidProbability {
                given: format!("{p}"),
            });
        }
        if self.entries.is_empty() {
            return Ok(0);
        }

        // Every outcome in `self.entries` has strictly positive rational probability (`§5.4`),
        // so `P(X <= T) >= 1` iff `T` is the true maximum and `P(X >= T) >= 1` iff `T` is the true minimum.
        if p == 1.0 {
            return Ok(match dir {
                TargetDirection::AtMost => self.entries[self.entries.len() - 1].0,
                TargetDirection::AtLeast => self.entries[0].0,
            });
        }

        // Guard against floating-point sum ~`1.0 - 1e-16` while remaining strictly > 0.0
        // even for tiny positive `p < 1e-12` so underflowed `0.0` tail entries never false-match.
        let threshold = (p - 1e-12).max(p * 0.5);

        match dir {
            TargetDirection::AtMost => {
                let mut cumulative = 0.0_f64;
                let mut comp = 0.0_f64;
                for &(v, prob) in &self.entries {
                    neumaier_add(&mut cumulative, &mut comp, prob);
                    if cumulative + comp >= threshold {
                        return Ok(v);
                    }
                }
                let fallback = self
                    .entries
                    .iter()
                    .rev()
                    .find(|&&(_, prob)| prob > 0.0)
                    .unwrap_or_else(|| self.entries.last().expect("non-empty"))
                    .0;
                Ok(fallback)
            }
            TargetDirection::AtLeast => {
                let mut answer = self.entries[0].0;
                let total = neumaier_sum_entries(&self.entries);
                let mut below = 0.0_f64;
                let mut below_comp = 0.0_f64;
                for &(v, prob) in &self.entries {
                    let survival = total - (below + below_comp);
                    if survival >= threshold {
                        answer = v;
                    }
                    neumaier_add(&mut below, &mut below_comp, prob);
                }
                Ok(answer)
            }
        }
    }

    /// Computes [`DistributionStats`] over this distribution.
    pub fn stats(&self) -> DistributionStats {
        compute_stats(self)
    }
}

/// Relative tolerance of the mode tie-break ([`compute_stats`]).
pub const MODE_TIE_RELATIVE_TOLERANCE: f64 = 1e-12;

/// The mode: the **smallest** outcome whose probability is within [`MODE_TIE_RELATIVE_TOLERANCE`]
/// (relative) of the largest probability, so a near-tie that differs only by summation rounding
/// (`(1d6)*(1d6)`: `6` and `12` both `1/9`) always resolves to the same outcome.
fn mode_of(dist: &Distribution, needs_norm: bool, inv_norm: f64, max_prob: f64) -> i64 {
    let threshold = max_prob - max_prob * MODE_TIE_RELATIVE_TOLERANCE;
    dist.entries
        .iter()
        .find(|&&(_, raw_p)| {
            let p = if needs_norm { raw_p * inv_norm } else { raw_p };
            p >= threshold
        })
        .map_or(dist.entries[0].0, |&(v, _)| v)
}

/// Computes summary statistics (`min`, `max`, `mean`, `median`, `mode`, `stddev`, `percentiles`, `entropy`).
pub fn compute_stats(dist: &Distribution) -> DistributionStats {
    if dist.entries.is_empty() {
        return DistributionStats {
            min: 0,
            max: 0,
            mean: 0.0,
            median: 0,
            mode: 0,
            stddev: 0.0,
            percentiles: BTreeMap::new(),
            entropy: 0.0,
        };
    }

    let mass_sum = neumaier_sum_entries(&dist.entries);
    // A mass sum below about 5.56e-309 makes `1.0 / mass_sum` infinite: then work on the raw
    // probabilities (the mode's relative tolerance does not depend on the scale).
    let needs_norm =
        (mass_sum - 1.0).abs() > 1e-12 && mass_sum > 0.0 && (1.0 / mass_sum).is_finite();
    let inv_norm = if needs_norm { 1.0 / mass_sum } else { 1.0 };

    let min = dist.entries[0].0;
    let max = dist.entries[dist.entries.len() - 1].0;

    let mut mean_sum = 0.0_f64;
    let mut mean_comp = 0.0_f64;
    let mut max_prob = 0.0_f64;

    for &(v, raw_p) in &dist.entries {
        let p = if needs_norm { raw_p * inv_norm } else { raw_p };
        neumaier_add(&mut mean_sum, &mut mean_comp, (v as f64) * p);
        max_prob = max_prob.max(p);
    }
    let mean = canon_f64(mean_sum + mean_comp);
    let mode = mode_of(dist, needs_norm, inv_norm, max_prob);

    let mut var_sum = 0.0_f64;
    let mut var_comp = 0.0_f64;
    let mut ent_sum = 0.0_f64;
    let mut ent_comp = 0.0_f64;
    for &(v, raw_p) in &dist.entries {
        let p = if needs_norm { raw_p * inv_norm } else { raw_p };
        let diff = (v as f64) - mean;
        neumaier_add(&mut var_sum, &mut var_comp, p * (diff * diff));
        if p > 0.0 {
            neumaier_add(&mut ent_sum, &mut ent_comp, -(p * log2_f64(p)));
        }
    }
    let stddev = canon_f64(sqrt_f64((var_sum + var_comp).max(0.0)));
    let entropy = canon_f64((ent_sum + ent_comp).max(0.0));

    const PERCENTILE_KEYS: [u8; 6] = [10, 25, 50, 75, 90, 95];
    let mut percentiles = BTreeMap::new();
    let mut cumulative = 0.0_f64;
    let mut cum_comp = 0.0_f64;
    let mut pct_idx = 0usize;

    let last_positive_value = dist
        .entries
        .iter()
        .rev()
        .find(|&&(_, raw_p)| raw_p > 0.0)
        .map_or(max, |&(v, _)| v);

    for &(v, raw_p) in &dist.entries {
        let p = if needs_norm { raw_p * inv_norm } else { raw_p };
        neumaier_add(&mut cumulative, &mut cum_comp, p);
        let cur = cumulative + cum_comp;
        while pct_idx < PERCENTILE_KEYS.len() {
            let key = PERCENTILE_KEYS[pct_idx];
            let target = f64::from(key) / 100.0;
            if cur >= target - 1e-15 {
                percentiles.insert(key, v);
                pct_idx += 1;
            } else {
                break;
            }
        }
    }

    for key in PERCENTILE_KEYS {
        percentiles.entry(key).or_insert(last_positive_value);
    }

    let median = percentiles.get(&50).copied().unwrap_or(last_positive_value);

    DistributionStats {
        min,
        max,
        mean,
        median,
        mode,
        stddev,
        percentiles,
        entropy,
    }
}

/// Result of the exact phase of one analysis: a finished exact report, or the facts the
/// sampling phase needs.
pub(crate) enum ExactPhase {
    Done(AnalysisReport),
    NeedsSampling {
        /// Work already charged against [`MAX_ANALYSIS_WORK`] by exact transitions.
        exact_work: u64,
        /// Divisions whose zero could be neither proven nor ruled out (`precheck_divisors`).
        unchecked_divisors: u32,
    },
}

pub(crate) fn exact_phase(expr: &Expr) -> Result<ExactPhase, RollError> {
    let total_dice = u64::from(expr.total_base_dice());
    if total_dice > u64::from(MAX_ANALYZE_DICE) {
        return Err(RollError::AnalysisBudgetExceeded {
            total_dice,
            max: u64::from(MAX_ANALYZE_DICE),
        });
    }

    // §5.4: decide every division's reachable zero before spending the main exact budget.
    let draws = DrawContext::new(expr);
    let divisors = precheck_divisors(expr, &draws)?;

    let mut budget = ExactBudget::new();
    match try_exact(expr, &mut budget, Some(&draws), None) {
        Ok((distribution, caps)) if expr_max_die_rolls(expr) <= MAX_EXACT_DIE_ROLLS => {
            let stats = compute_stats(&distribution);
            Ok(ExactPhase::Done(AnalysisReport {
                distribution,
                stats,
                method: AnalysisMethod::Exact {
                    caps: caps.into_option(),
                },
            }))
        }
        // §5.4 item 6: a zero the engine may reach would win over any other error.
        Err(ExactAbort::Error(err))
            if err == RollError::DivisionByZero || !divisors.zero_undecided =>
        {
            Err(err)
        }
        Ok(_) | Err(ExactAbort::TooLarge | ExactAbort::Unsupported | ExactAbort::Error(_)) => {
            let transitions = divisors.transitions.saturating_add(budget.transitions) as u64;
            Ok(ExactPhase::NeedsSampling {
                exact_work: transitions.saturating_mul(EXACT_TRANSITION_WORK),
                unchecked_divisors: divisors.unchecked,
            })
        }
    }
}

fn sampling_phase(
    expr: &Expr,
    ceiling: u64,
    min_samples: u32,
    unchecked_divisors: u32,
) -> Result<AnalysisReport, RollError> {
    if unchecked_divisors > 0 {
        return Err(RollError::DivisorUnchecked {
            divisors: unchecked_divisors,
        });
    }
    let (distribution, samples) = monte_carlo_fallback(expr, ceiling, min_samples)?;
    let stats = compute_stats(&distribution);
    Ok(AnalysisReport {
        distribution,
        stats,
        method: AnalysisMethod::monte_carlo_with_overflow(
            samples,
            crate::support::overflow_possible(expr),
        ),
    })
}

/// Analyzes `expr` and returns its exact probability distribution (with any exercised engine caps)
/// or a deterministic Monte Carlo distribution of at least [`MIN_MONTE_CARLO_SAMPLES`] samples
/// (`Roll 3.0 §5`).
///
/// Returns [`RollError::AnalysisTooExpensive`] when fewer than [`MIN_MONTE_CARLO_SAMPLES`] samples
/// fit [`MAX_ANALYSIS_WORK`], and [`RollError::DivisorUnchecked`] when a sampled result would rest on
/// a division whose zero could not be checked (`§5.4`).
pub fn analyze(expr: &Expr) -> Result<AnalysisReport, RollError> {
    analyze_with_min_samples(expr, MIN_MONTE_CARLO_SAMPLES)
}

/// [`analyze`] with an explicit Monte Carlo sample floor (`1..=DEFAULT_MONTE_CARLO_SAMPLES`;
/// values outside are clamped). This is the only way to obtain a sampled result with fewer than
/// [`MIN_MONTE_CARLO_SAMPLES`] samples; the caller must then rely on `samples` and
/// `ci95_half_width` in [`AnalysisMethod::MonteCarlo`].
pub fn analyze_with_min_samples(
    expr: &Expr,
    min_samples: u32,
) -> Result<AnalysisReport, RollError> {
    match exact_phase(expr)? {
        ExactPhase::Done(report) => Ok(report),
        ExactPhase::NeedsSampling {
            exact_work,
            unchecked_divisors,
        } => sampling_phase(
            expr,
            MAX_ANALYSIS_WORK.saturating_sub(exact_work),
            min_samples,
            unchecked_divisors,
        ),
    }
}

/// Compares two independent expressions `left` ($A$) and `right` ($B$) head-to-head (`§5.3`).
///
/// Computes exact `A - B` margin distribution when `|A| * |B|` and its accumulator stay within
/// the exact budget, and falls back to an $O(|A| + |B|)$ symmetric two-pointer linear scan
/// (`margin: None`) when `A - B` exceeds the budget (such as `compare("100d100", "100d100")`).
///
/// ### Each side under `analyze`'s own ceiling
/// Both sides run their exact phase first. A side that needs sampling is then sampled exactly as
/// [`analyze`] would sample it: under [`MAX_ANALYSIS_WORK`] less that side's own exact work, with
/// the same floor. So `compare` is two `analyze` calls, and an expression `analyze` refuses is
/// refused here too. Errors are reported in this order: left exact phase, right exact phase,
/// [`RollError::DivisorUnchecked`] (summed over the sides that need sampling, before any sample
/// is drawn), left sampling, right sampling. Both sides sample from the same seed, so their
/// sampling errors are not independent.
pub fn compare(left: &Expr, right: &Expr) -> Result<ComparisonReport, RollError> {
    compare_with_min_samples(left, right, MIN_MONTE_CARLO_SAMPLES)
}

/// [`compare`] with an explicit Monte Carlo sample floor, as in [`analyze_with_min_samples`].
pub fn compare_with_min_samples(
    left: &Expr,
    right: &Expr,
    min_samples: u32,
) -> Result<ComparisonReport, RollError> {
    let left_phase = exact_phase(left)?;
    let right_phase = exact_phase(right)?;

    // §5.4 item 4: unchecked divisors on either side refuse before any sample is drawn, and the
    // count is the sum over the sides that need sampling.
    let mut unchecked = 0_u32;
    for phase in [&left_phase, &right_phase] {
        if let ExactPhase::NeedsSampling {
            unchecked_divisors, ..
        } = phase
        {
            unchecked = unchecked.saturating_add(*unchecked_divisors);
        }
    }
    if unchecked > 0 {
        return Err(RollError::DivisorUnchecked {
            divisors: unchecked,
        });
    }
    // Each sampled side gets exactly what `analyze` would give it: `MAX_ANALYSIS_WORK` minus that
    // side's own exact work. So `compare` is two `analyze` calls, and an expression `analyze`
    // refuses is refused here too.
    let finish = |expr: &Expr, phase: ExactPhase| match phase {
        ExactPhase::Done(report) => Ok(report),
        ExactPhase::NeedsSampling { exact_work, .. } => sampling_phase(
            expr,
            MAX_ANALYSIS_WORK.saturating_sub(exact_work),
            min_samples,
            0,
        ),
    };
    let left_report = finish(left, left_phase)?;
    let right_report = finish(right, right_phase)?;

    let method = match (left_report.method, right_report.method) {
        (AnalysisMethod::Exact { caps: lc }, AnalysisMethod::Exact { caps: rc }) => {
            let mut merged = ModelledCaps::default();
            if let Some(c) = lc {
                merged.merge_from(c);
            }
            if let Some(c) = rc {
                merged.merge_from(c);
            }
            AnalysisMethod::Exact {
                caps: merged.into_option(),
            }
        }
        (
            AnalysisMethod::MonteCarlo {
                samples: sl,
                overflow_possible: ol,
                ..
            },
            AnalysisMethod::MonteCarlo {
                samples: sr,
                overflow_possible: or,
                ..
            },
        ) => AnalysisMethod::monte_carlo_with_overflow(sl.min(sr), ol || or),
        (
            AnalysisMethod::MonteCarlo {
                samples,
                overflow_possible,
                ..
            },
            _,
        )
        | (
            _,
            AnalysisMethod::MonteCarlo {
                samples,
                overflow_possible,
                ..
            },
        ) => AnalysisMethod::monte_carlo_with_overflow(samples, overflow_possible),
    };

    let a = &left_report.distribution;
    let b = &right_report.distribution;

    // Verify `A - B` cannot overflow `i64` on either the convolution or two-pointer path.
    if let (Some(&(a_min, _)), Some(&(a_max, _)), Some(&(b_min, _)), Some(&(b_max, _))) = (
        a.entries.first(),
        a.entries.last(),
        b.entries.first(),
        b.entries.last(),
    ) {
        a_min
            .checked_sub(b_max)
            .ok_or(RollError::ArithmeticOverflow)?;
        a_max
            .checked_sub(b_min)
            .ok_or(RollError::ArithmeticOverflow)?;
    }

    let mut margin_budget = ExactBudget::with_initial_live(a.len().saturating_add(b.len()));
    match subtract_distributions(a, b, &mut margin_budget) {
        Ok(margin_dist) => {
            let mut p_left_greater = 0.0_f64;
            let mut lg_comp = 0.0_f64;
            let mut p_equal = 0.0_f64;
            let mut eq_comp = 0.0_f64;
            let mut p_right_greater = 0.0_f64;
            let mut rg_comp = 0.0_f64;
            for &(v, p) in &margin_dist.entries {
                if v > 0 {
                    neumaier_add(&mut p_left_greater, &mut lg_comp, p);
                } else if v < 0 {
                    neumaier_add(&mut p_right_greater, &mut rg_comp, p);
                } else {
                    neumaier_add(&mut p_equal, &mut eq_comp, p);
                }
            }
            let mean_margin = canon_f64(left_report.stats.mean - right_report.stats.mean);
            Ok(ComparisonReport {
                left: left_report,
                right: right_report,
                p_left_greater: canon_f64((p_left_greater + lg_comp).max(0.0)),
                p_equal: canon_f64((p_equal + eq_comp).max(0.0)),
                p_right_greater: canon_f64((p_right_greater + rg_comp).max(0.0)),
                mean_margin,
                margin: Some(margin_dist),
                method,
            })
        }
        Err(ExactAbort::Error(err)) => Err(err),
        Err(ExactAbort::TooLarge | ExactAbort::Unsupported) => {
            let (p_left_greater, p_equal, p_right_greater) = two_pointer_compare(a, b);
            let mean_margin = canon_f64(left_report.stats.mean - right_report.stats.mean);
            Ok(ComparisonReport {
                left: left_report,
                right: right_report,
                p_left_greater,
                p_equal,
                p_right_greater,
                mean_margin,
                margin: None,
                method,
            })
        }
    }
}

fn two_pointer_compare(a: &Distribution, b: &Distribution) -> (f64, f64, f64) {
    let a_slice = &a.entries;
    let b_slice = &b.entries;

    let mut p_left_greater = 0.0_f64;
    let mut lg_comp = 0.0_f64;
    let mut p_equal = 0.0_f64;
    let mut eq_comp = 0.0_f64;
    let mut j = 0usize;
    let mut b_less_mass = 0.0_f64;
    let mut b_less_comp = 0.0_f64;
    for &(va, pa) in a_slice {
        while j < b_slice.len() && b_slice[j].0 < va {
            neumaier_add(&mut b_less_mass, &mut b_less_comp, b_slice[j].1);
            j += 1;
        }
        neumaier_add(
            &mut p_left_greater,
            &mut lg_comp,
            pa * (b_less_mass + b_less_comp).max(0.0),
        );
        if j < b_slice.len() && b_slice[j].0 == va {
            neumaier_add(&mut p_equal, &mut eq_comp, pa * b_slice[j].1);
        }
    }

    // Symmetric scan of `B` against `A` so `compare(X, X)` yields bit-identical win probabilities.
    let mut p_right_greater = 0.0_f64;
    let mut rg_comp = 0.0_f64;
    let mut i = 0usize;
    let mut a_less_mass = 0.0_f64;
    let mut a_less_comp = 0.0_f64;
    for &(vb, pb) in b_slice {
        while i < a_slice.len() && a_slice[i].0 < vb {
            neumaier_add(&mut a_less_mass, &mut a_less_comp, a_slice[i].1);
            i += 1;
        }
        neumaier_add(
            &mut p_right_greater,
            &mut rg_comp,
            pb * (a_less_mass + a_less_comp).max(0.0),
        );
    }

    (
        canon_f64((p_left_greater + lg_comp).max(0.0)),
        canon_f64((p_equal + eq_comp).max(0.0)),
        canon_f64((p_right_greater + rg_comp).max(0.0)),
    )
}

// ─── Internal AST-wide exact budget & accumulators ───────────────────────────

#[derive(Debug)]
enum ExactAbort {
    TooLarge,
    Unsupported,
    Error(RollError),
}

/// AST-wide cumulative transition and live-state budget threaded through `try_exact`.
struct ExactBudget {
    transitions: usize,
    max_transitions: usize,
    live_states: usize,
    /// Overflow-tolerant mode (`§5.4` exact rounds): paths that raise an error are dropped.
    tolerant: bool,
}

impl ExactBudget {
    const fn new() -> Self {
        Self {
            transitions: 0,
            max_transitions: MAX_EXACT_STATES,
            live_states: 0,
            tolerant: false,
        }
    }

    const fn tolerant_with_cap(max_transitions: usize) -> Self {
        Self {
            transitions: 0,
            max_transitions,
            live_states: 0,
            tolerant: true,
        }
    }

    const fn with_initial_live(live_states: usize) -> Self {
        Self {
            transitions: 0,
            max_transitions: MAX_EXACT_STATES,
            live_states,
            tolerant: false,
        }
    }

    /// Charges `work` elementary transitions before executing a loop or initialization.
    /// Leaves `self.transitions` unchanged if `self.transitions + work > self.max_transitions`.
    #[inline]
    fn charge_transitions(&mut self, work: u128) -> Result<(), ExactAbort> {
        let rem = self.max_transitions.saturating_sub(self.transitions) as u128;
        if work > rem {
            return Err(ExactAbort::TooLarge);
        }
        self.transitions += work as usize;
        Ok(())
    }

    /// Reserves `slots` live state slots before allocating heap storage.
    #[inline]
    fn reserve_live(&mut self, slots: usize) -> Result<(), ExactAbort> {
        if slots > MAX_EXACT_LIVE_STATES.saturating_sub(self.live_states) {
            return Err(ExactAbort::TooLarge);
        }
        self.live_states += slots;
        Ok(())
    }

    /// Releases `slots` previously reserved live state slots after dropping storage.
    #[inline]
    fn release_live(&mut self, slots: usize) {
        debug_assert!(
            self.live_states >= slots,
            "released {slots} slots with only {} live",
            self.live_states
        );
        self.live_states = self.live_states.saturating_sub(slots);
    }
}

/// Exact-transition caps of the `§5.4` exact rounds (phase 2 of [`precheck_divisors`]).
const DIVISOR_ROUND_CAPS: [usize; 3] = [1 << 16, 1 << 20, MAX_EXACT_STATES];

/// Outcome of [`precheck_divisors`] when it finds no engine-reachable zero divisor.
struct DivisorCheck {
    /// Divisors whose zero could be neither proven nor ruled out.
    unchecked: u32,
    /// Whether one of them has a zero divisor and is undecided only in whether the engine reaches
    /// it: another error may then not be the engine's answer, since the zero would win.
    zero_undecided: bool,
    /// Exact transitions spent in phase 2.
    transitions: usize,
}

/// What an item of the exact rounds asks.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Want {
    /// Its exact success support (a divisor's zero, an operand's non-zero value).
    Support,
    /// Only whether it can succeed: for `l op r`, the supports of `l` and `r` and one pair the
    /// operator does not fail on ([`any_success`]), which avoids the full `l op r` support.
    Succeeds,
}

/// Exact success supports of items (divisors, undecided operands) by overflow-tolerant exact
/// rounds: every item gets every round of [`DIVISOR_ROUND_CAPS`], each on its own budget, so no
/// other item can change its answer except by the shortcuts in [`ExactRounds::run`].
struct ExactRounds {
    /// `(class, want, slots)`: structurally equal subtrees share one class ([`RoundMemo`]).
    pending: Vec<(usize, Want, Vec<usize>)>,
}

/// What a memo lookup found for a node.
enum MemoHit<'m> {
    TooLarge,
    Support(&'m Distribution),
}

/// State the rounds share across both phases of one [`precheck_divisors`] call.
///
/// Every node of the checked expression gets a structural class once, bottom-up (hash-consing:
/// equal subtrees get equal classes, at most one class per node), and every lookup goes through
/// it, so a copy of a subtree is found wherever it sits, inside an item or not.
///
/// The stored supports share one store of at most [`MAX_EXACT_LIVE_STATES`] entries: what is
/// stored first is reused, and a class decided after the store is full keeps only its facts
/// (whether it has a success value, a zero, a non-zero value), so it is not evaluated again.
struct RoundMemo<'a> {
    /// One representative subtree per class.
    reps: Vec<&'a Expr>,
    /// The class of every node of the checked expression, by address.
    class_of: BTreeMap<usize, usize>,
    /// Classes by structural key, for hash-consing.
    keys: BTreeMap<ClassKey, usize>,
    /// Known supports, per class.
    dists: BTreeMap<usize, Distribution>,
    /// Entries stored in `dists`, counted once per class, at most [`MAX_EXACT_LIVE_STATES`].
    stored: usize,
    /// Classes that did not fit the current round's cap.
    too_large: BTreeSet<usize>,
    /// Classes with no success value.
    never: BTreeSet<usize>,
    /// Classes known to have a success value.
    nonempty: BTreeSet<usize>,
    /// For a class whose real support was computed: whether it holds `0`, and a non-zero value.
    support_facts: BTreeMap<usize, (bool, bool)>,
    /// `(class, want)` pairs that failed every round: not run again in the other phase.
    exhausted: BTreeSet<(usize, Want)>,
}

/// Structural key of a node, over its children's classes.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum ClassKey {
    Number(i64),
    Dice(String),
    Neg(usize),
    Binary(u8, usize, usize),
}

impl<'a> RoundMemo<'a> {
    /// A memo with every node of `expr` assigned its class.
    fn new(expr: &'a Expr) -> Self {
        let mut memo = Self {
            reps: Vec::new(),
            class_of: BTreeMap::new(),
            keys: BTreeMap::new(),
            dists: BTreeMap::new(),
            stored: 0,
            too_large: BTreeSet::new(),
            never: BTreeSet::new(),
            nonempty: BTreeSet::new(),
            support_facts: BTreeMap::new(),
            exhausted: BTreeSet::new(),
        };
        memo.intern(expr);
        memo
    }

    /// Assigns a class to every node of `root` not yet classed, children first (no recursion,
    /// so a 499-operator spine does not grow the native stack), and returns `root`'s class.
    fn intern(&mut self, root: &'a Expr) -> usize {
        let addr = |e: &Expr| core::ptr::from_ref(e) as usize;
        let mut stack: Vec<(&'a Expr, bool)> = alloc::vec![(root, false)];
        while let Some((e, children_done)) = stack.pop() {
            if self.class_of.contains_key(&addr(e)) {
                continue;
            }
            if !children_done {
                stack.push((e, true));
                match e {
                    Expr::Number(_) | Expr::Dice(_) => {}
                    Expr::UnaryNeg(inner) => stack.push((inner, false)),
                    Expr::Binary { left, right, .. } => {
                        stack.push((right, false));
                        stack.push((left, false));
                    }
                }
                continue;
            }
            let key = match e {
                Expr::Number(v) => ClassKey::Number(*v),
                Expr::Dice(spec) => ClassKey::Dice(spec.to_canonical_string()),
                Expr::UnaryNeg(inner) => ClassKey::Neg(self.class_of[&addr(inner)]),
                Expr::Binary { op, left, right } => ClassKey::Binary(
                    *op as u8,
                    self.class_of[&addr(left)],
                    self.class_of[&addr(right)],
                ),
            };
            let next = self.reps.len();
            let c = *self.keys.entry(key).or_insert(next);
            if c == next {
                self.reps.push(e);
            }
            self.class_of.insert(addr(e), c);
        }
        self.class_of[&addr(root)]
    }

    /// The class of `e`, a node of the checked expression (or classed now if it is not one).
    fn class(&mut self, e: &'a Expr) -> usize {
        self.intern(e)
    }

    fn lookup(&self, e: &Expr) -> Option<MemoHit<'_>> {
        let c = *self.class_of.get(&(core::ptr::from_ref(e) as usize))?;
        if self.too_large.contains(&c) {
            return Some(MemoHit::TooLarge);
        }
        self.dists.get(&c).map(MemoHit::Support)
    }

    /// Whether `expr` or one of its subtrees belongs to a class with no success value.
    fn contains_never(&self, expr: &Expr) -> bool {
        if self.never.is_empty() {
            return false;
        }
        let mut stack = alloc::vec![expr];
        while let Some(e) = stack.pop() {
            if self
                .class_of
                .get(&(core::ptr::from_ref(e) as usize))
                .is_some_and(|c| self.never.contains(c))
            {
                return true;
            }
            match e {
                Expr::Number(_) | Expr::Dice(_) => {}
                Expr::UnaryNeg(inner) => stack.push(inner),
                Expr::Binary { left, right, .. } => {
                    stack.push(left);
                    stack.push(right);
                }
            }
        }
        false
    }

    /// Records what an evaluation of class `c` showed.
    fn learn(&mut self, c: usize, dist: &Distribution, real: bool) {
        if dist.is_empty() {
            self.never.insert(c);
        } else {
            self.nonempty.insert(c);
        }
        if real {
            let zero = dist.is_reachable(0);
            let nonzero = dist.entries.iter().any(|&(v, _)| v != 0);
            self.support_facts.insert(c, (zero, nonzero));
        }
    }

    /// A stand-in support that answers what is asked of class `c` with `want`, from what is
    /// already known about it, without its stored support.
    fn known_answer(&self, c: usize, want: Want) -> Option<Distribution> {
        if self.never.contains(&c) {
            return Some(empty_distribution());
        }
        match want {
            Want::Succeeds => self.nonempty.contains(&c).then(|| stand_in(true)),
            Want::Support => self.support_facts.get(&c).map(|&(zero, nonzero)| {
                let mut entries = Vec::new();
                if zero {
                    entries.push((0, 1.0));
                }
                if nonzero {
                    entries.push((1, 1.0));
                }
                Distribution { entries }
            }),
        }
    }
}

fn node_count(expr: &Expr) -> usize {
    let mut n = 0;
    let mut stack = alloc::vec![expr];
    while let Some(e) = stack.pop() {
        n += 1;
        match e {
            Expr::Number(_) | Expr::Dice(_) => {}
            Expr::UnaryNeg(inner) => stack.push(inner),
            Expr::Binary { left, right, .. } => {
                stack.push(left);
                stack.push(right);
            }
        }
    }
    n
}

/// Whether some `a` in `l` and `b` in `r` make `a op b` succeed (no overflow, no zero divisor):
/// a binary search in `r` per value of `l`.
fn any_success(op: BinaryOp, l: &Distribution, r: &Distribution) -> bool {
    let (min, max) = (i128::from(i64::MIN), i128::from(i64::MAX));
    let has_in = |lo: i128, hi: i128| -> bool {
        let idx = r.entries.partition_point(|&(v, _)| i128::from(v) < lo);
        idx < r.entries.len() && i128::from(r.entries[idx].0) <= hi
    };
    let floor = |a: i128, b: i128| -> i128 {
        let q = a / b;
        if a % b != 0 && ((a < 0) != (b < 0)) {
            q - 1
        } else {
            q
        }
    };
    let ceil = |a: i128, b: i128| -> i128 { -floor(-a, b) };
    l.entries.iter().any(|&(a, _)| {
        let a = i128::from(a);
        match op {
            BinaryOp::Add => has_in(min - a, max - a),
            BinaryOp::Sub => has_in(a - max, a - min),
            BinaryOp::Mul if a == 0 => !r.entries.is_empty(),
            BinaryOp::Mul if a > 0 => has_in(ceil(min, a), floor(max, a)),
            BinaryOp::Mul => has_in(ceil(max, a), floor(min, a)),
            BinaryOp::DivFloor => has_in(1, max) || has_in(min, -2) || (a != min && has_in(-1, -1)),
        }
    })
}

fn empty_distribution() -> Distribution {
    Distribution {
        entries: Vec::new(),
    }
}

/// A stand-in support for a `Succeeds` answer: empty exactly when the item cannot succeed.
fn stand_in(succeeds: bool) -> Distribution {
    if succeeds {
        Distribution::point(0)
    } else {
        empty_distribution()
    }
}

impl ExactRounds {
    const fn new() -> Self {
        Self {
            pending: Vec::new(),
        }
    }

    /// Adds `item` (asking `want`) for `slot`, merging structurally equal subtrees.
    fn add<'a>(&mut self, memo: &mut RoundMemo<'a>, item: &'a Expr, want: Want, slot: usize) {
        let c = memo.class(item);
        match self
            .pending
            .iter_mut()
            .find(|(k, w, _)| *w == want && *k == c)
        {
            Some((_, _, slots)) => slots.push(slot),
            None => self.pending.push((c, want, alloc::vec![slot])),
        }
    }

    /// One item under `budget`: its support (`Support`), or a stand-in support that is empty
    /// exactly when it cannot succeed (`Succeeds`). The flag is whether the result is the real
    /// support (and may be stored for reuse).
    ///
    /// For `Succeeds` on `l op r`, when `l` does not fit the cap, `r` is still evaluated on a
    /// budget of the same cap: if `r` has no success value, neither has the item. So one
    /// `Succeeds` item spends at most twice the round's cap.
    ///
    /// A child (`l` or `r`) computed here that is not already in `memo` (no memo hit) is learned
    /// into it exactly as [`run`](Self::run) learns a top-level item's result: its class is
    /// marked `never` when it has no success value (so a sibling item containing it is decided
    /// without evaluating it again) or `nonempty` otherwise, and its support is stored in
    /// `memo.dists`, under the same [`MAX_EXACT_LIVE_STATES`] cap, when it still fits. This makes
    /// what is learned about a child the same whether it is reached as a top-level item or only
    /// as an operand of one, so the order items are added in (which children end up as items of
    /// their own) cannot change what the rounds decide.
    fn evaluate<'a>(
        item: &'a Expr,
        want: Want,
        budget: &mut ExactBudget,
        memo: &mut RoundMemo<'a>,
    ) -> Result<(Distribution, bool), ExactAbort> {
        fn known<'a>(
            e: &'a Expr,
            budget: &mut ExactBudget,
            memo: &mut RoundMemo<'a>,
        ) -> ExactNodeResult {
            match memo.lookup(e) {
                Some(MemoHit::TooLarge) => Err(ExactAbort::TooLarge),
                Some(MemoHit::Support(d)) => {
                    let d = d.clone();
                    budget.charge_transitions(d.len().max(1) as u128)?;
                    budget.reserve_live(d.len())?;
                    Ok((d, ModelledCaps::default()))
                }
                None => {
                    let (dist, caps) = try_exact(e, budget, None, Some(memo))?;
                    let c = memo.class(e);
                    memo.learn(c, &dist, true);
                    if memo.stored.saturating_add(dist.len()) <= MAX_EXACT_LIVE_STATES {
                        memo.stored += dist.len();
                        memo.dists.insert(c, dist.clone());
                    }
                    Ok((dist, caps))
                }
            }
        }
        match (want, item) {
            (Want::Succeeds, Expr::Binary { op, left, right }) => match known(left, budget, memo) {
                Ok((l, _)) if l.is_empty() => Ok((l, false)),
                Ok((l, _)) => {
                    let (r, _) = known(right, budget, memo)?;
                    budget.charge_transitions(l.len() as u128)?;
                    Ok((stand_in(any_success(*op, &l, &r)), false))
                }
                Err(ExactAbort::TooLarge) => {
                    let mut right_budget = ExactBudget::tolerant_with_cap(budget.max_transitions);
                    let r = known(right, &mut right_budget, memo);
                    budget.transitions =
                        budget.transitions.saturating_add(right_budget.transitions);
                    match r {
                        Ok((r, _)) if r.is_empty() => Ok((r, false)),
                        _ => Err(ExactAbort::TooLarge),
                    }
                }
                Err(other) => Err(other),
            },
            _ => try_exact(item, budget, None, Some(memo)).map(|(d, _)| (d, true)),
        }
    }

    /// Runs the rounds. `decide` gets each item's support (for `Succeeds`, a stand-in that is
    /// empty exactly when the item cannot succeed) and its slots, and returns `true` to stop at
    /// once (a zero the engine reaches is the answer, whatever is still pending).
    ///
    /// Items run smallest first (node count, then canonical form), so a subtree that is itself an
    /// item is done before the items that contain it, in an order that does not depend on how
    /// the expression's terms are ordered. `memo` is shared by both phases of the check and
    /// keyed by the structural class of every node ([`RoundMemo`]):
    /// - an item whose class already has a stored support, or was decided after the store was
    ///   full (its facts), is decided from it, and an item whose `(class, want)` failed every
    ///   round is not run again;
    /// - a subtree with no success value: an item containing it has none either (every operand
    ///   must succeed), so it is decided empty without being evaluated, before each round and
    ///   after the last;
    /// - a subtree that did not fit this round's cap is treated as too large inside the item too,
    ///   so its work is not redone;
    /// - a subtree whose support is stored is reused (charged its length and its live slots); the
    ///   store is shared and holds at most [`MAX_EXACT_LIVE_STATES`] entries, first come, first
    ///   served, so what a sibling stored first can change what another item reuses.
    ///
    /// Each shortcut is sound. They keep the left spine of one expensive operand, whose prefixes
    /// are separate items, from paying for that operand once per prefix.
    fn run<'a>(
        self,
        memo: &mut RoundMemo<'a>,
        transitions: &mut usize,
        mut decide: impl FnMut(&Distribution, &[usize]) -> bool,
    ) -> bool {
        let empty = empty_distribution();
        let mut pending: Vec<(usize, String, usize, Want, Vec<usize>)> = self
            .pending
            .into_iter()
            .map(|(c, w, slots)| {
                let e = memo.reps[c];
                (node_count(e), e.to_canonical_string(), c, w, slots)
            })
            .collect();
        pending.sort_by(|a, b| (a.0, &a.1, a.3).cmp(&(b.0, &b.1, b.3)));
        let mut unresolved = Vec::new();
        for cap in DIVISOR_ROUND_CAPS {
            if pending.is_empty() {
                break;
            }
            memo.too_large.clear();
            let mut retry = Vec::new();
            for (size, key, c, want, slots) in pending {
                let item = memo.reps[c];
                if memo.exhausted.contains(&(c, want)) {
                    unresolved.push((c, slots));
                    continue;
                }
                if let Some(d) = memo.dists.get(&c) {
                    let stop = match want {
                        Want::Support => decide(d, &slots),
                        Want::Succeeds => decide(&stand_in(!d.is_empty()), &slots),
                    };
                    if stop {
                        return true;
                    }
                    continue;
                }
                // Decided earlier (in either phase) but not stored: not evaluated again.
                if let Some(known) = memo.known_answer(c, want) {
                    if decide(&known, &slots) {
                        return true;
                    }
                    continue;
                }
                if memo.contains_never(item) {
                    memo.never.insert(c);
                    if decide(&empty, &slots) {
                        return true;
                    }
                    continue;
                }
                let mut budget = ExactBudget::tolerant_with_cap(cap);
                let res = Self::evaluate(item, want, &mut budget, memo);
                *transitions = transitions.saturating_add(budget.transitions);
                match res {
                    Ok((dist, real)) => {
                        memo.learn(c, &dist, real);
                        let stop = decide(&dist, &slots);
                        if real && memo.stored.saturating_add(dist.len()) <= MAX_EXACT_LIVE_STATES {
                            memo.stored += dist.len();
                            memo.dists.insert(c, dist);
                        }
                        if stop {
                            return true;
                        }
                    }
                    Err(ExactAbort::TooLarge) => {
                        memo.too_large.insert(c);
                        retry.push((size, key, c, want, slots));
                    }
                    Err(ExactAbort::Unsupported | ExactAbort::Error(_)) => {}
                }
            }
            pending = retry;
        }
        memo.too_large.clear();
        for (_, _, c, want, slots) in pending {
            memo.exhausted.insert((c, want));
            unresolved.push((c, slots));
        }
        for (c, slots) in unresolved {
            if memo.contains_never(memo.reps[c]) {
                memo.never.insert(c);
                if decide(&empty, &slots) {
                    return true;
                }
            }
        }
        false
    }
}

/// The `§5.4` divisor check, run before the main exact pass.
///
/// ### Rule
/// A `DivFloor` node raises `DivisionByZero` in the engine exactly when evaluation reaches the
/// division with both operands evaluated successfully and the divisor equal to `0` (`eval.rs`
/// evaluates the left operand, then the right, then applies the operator, and stops at the first
/// error). The check classifies every division by two three-valued facts, `reached` and `zero`:
/// 1. **Support pass** (`crate::support::walk`): the set of values each subexpression can produce
///    without an error, held as a subset (`must`) and a superset (`may`) of interval sets, walked in
///    engine order. `zero` is `Yes` when `0` is in the divisor's `must` set and `No` when it is not in
///    its `may` set; `reached` is `Yes` when everything the engine evaluates before the division,
///    and the dividend, has a known success value, `No` when one of them can never succeed (or the
///    fewest draws up to it exceed `MAX_TOTAL_DRAWS`), and otherwise names the earlier operands
///    whose success is undecided.
/// 2. **Exact rounds**, overflow-tolerant (a path that raises an error is dropped, so a result is
///    the exact set of success values):
///    - every divisor still `zero == Maybe` (and not `reached == No`), to decide `zero`;
///    - then every undecided earlier operand of a division with `zero == Yes`, to decide whether
///      it can succeed (an empty success set is `No`).
///
///    Every node gets a structural class ([`RoundMemo`]), and every item (a class and what is
///    asked of it) gets every round, each on its own budget ([`DIVISOR_ROUND_CAPS`]). Both phases
///    share the memo, so an item is run at most once; its supports are one shared store of at
///    most [`MAX_EXACT_LIVE_STATES`] entries, so a sibling that fills it can change what another
///    item reuses.
/// 3. Any division with `reached == Yes` and `zero == Yes` returns
///    `Err(RollError::DivisionByZero)`. A division with `reached == No` or `zero == No` cannot raise
///    it. Every other division is counted as **unchecked**: an exact main pass still decides it,
///    but a Monte Carlo fallback is refused with [`RollError::DivisorUnchecked`] rather than left
///    to whether a sample happens to hit the zero.
///
/// A division counts as `reached == Yes` only when the engine can reach it within the draw budget
/// (`crate::support::NodeDraws::error_reachable`, the rule the main pass applies to every error),
/// and as `No` when every evaluation has exceeded `MAX_TOTAL_DRAWS` by then.
///
/// ### Order and bound
/// Each division's facts depend only on the expression. They do not depend on which copy of a
/// repeated subtree comes first, but they can depend on how its terms are grouped and on which
/// siblings fill the shared store first; then the answer is `DivisorUnchecked` (spec `§5.4` item
/// 3 lists the known cases).
///
/// Bounds:
/// - the support pass costs at most `O(nodes * 128^2 * log2(count))` interval operations;
/// - the rounds cost at most `2^16 + 2^20 + MAX_EXACT_STATES` transitions per divisor item and
///   twice that per `Succeeds` item (whose right operand may get a cap of its own), over both
///   phases, so at most `2 * D * (2^16 + 2^20 + MAX_EXACT_STATES)` for `D` distinct items
///   (pending divisors plus undecided operands); `D` is at most two per binary node, and the
///   1,000-byte input caps those at 499; most items fail a round at its first charge, before any
///   work, and only items that fit a cap do the work they are charged;
/// - one item runs at a time, with at most [`MAX_EXACT_LIVE_STATES`] live slots per budget (memo
///   hits are reserved like any other operand), plus the memo's at most
///   [`MAX_EXACT_LIVE_STATES`] stored entries.
fn precheck_divisors(expr: &Expr, draws: &DrawContext) -> Result<DivisorCheck, RollError> {
    let mut check = DivisorCheck {
        unchecked: 0,
        zero_undecided: false,
        transitions: 0,
    };
    if !expr_contains_div(expr) {
        return Ok(check);
    }

    let mut records = Vec::new();
    crate::support::walk(expr, &mut records);
    // Whether the engine can reach each division within the draw budget (the main pass's rule).
    let fits: Vec<Tri> = records
        .iter()
        .map(|r| {
            draws
                .get(r.node)
                .map_or(Tri::Maybe, |d| d.error_reachable())
        })
        .collect();
    // How many undecided operands of each record are shown to succeed (`cond_yes[i]`), and
    // whether one is shown never to (`blocked[i]`).
    let mut cond_yes: Vec<usize> = alloc::vec![0; records.len()];
    let mut blocked: Vec<bool> = alloc::vec![false; records.len()];
    let reached =
        |i: usize, records: &[crate::support::DivisorRecord<'_>], cy: &[usize], bl: &[bool]| {
            let r = &records[i];
            if r.reached == Tri::No || bl[i] || fits[i] == Tri::No {
                Tri::No
            } else if fits[i] == Tri::Maybe || cy[i] < r.conds.len() {
                Tri::Maybe
            } else {
                Tri::Yes
            }
        };
    if (0..records.len()).any(|i| {
        records[i].zero == Tri::Yes && reached(i, &records, &cond_yes, &blocked) == Tri::Yes
    }) {
        return Err(RollError::DivisionByZero);
    }

    // Phase 2a: divisors whose zero is undecided. Both phases share one memo, so an item that
    // both phases ask about is evaluated once.
    let mut memo = RoundMemo::new(expr);
    let mut rounds = ExactRounds::new();
    for (idx, rec) in records.iter().enumerate() {
        if rec.zero == Tri::Maybe && rec.reached != Tri::No {
            rounds.add(&mut memo, rec.divisor, Want::Support, idx);
        }
    }
    let mut zeros: Vec<(usize, Tri)> = Vec::new();
    let found = rounds.run(&mut memo, &mut check.transitions, |dist, idxs| {
        let zero = if dist.is_reachable(0) {
            Tri::Yes
        } else {
            Tri::No
        };
        for &i in idxs {
            zeros.push((i, zero));
        }
        zero == Tri::Yes
            && idxs
                .iter()
                .any(|&i| reached(i, &records, &cond_yes, &blocked) == Tri::Yes)
    });
    if found {
        return Err(RollError::DivisionByZero);
    }
    for (i, zero) in zeros {
        records[i].zero = zero;
    }

    // Phase 2b: the undecided earlier operands of divisions with a reachable zero.
    let mut rounds = ExactRounds::new();
    // Slot -> (record, whether the operand must succeed with a non-zero value).
    let mut cond_of: Vec<(usize, bool)> = Vec::new();
    for (idx, rec) in records.iter().enumerate() {
        if rec.zero == Tri::Yes && rec.reached == Tri::Maybe {
            for &(c, nonzero) in &rec.conds {
                rounds.add(
                    &mut memo,
                    c,
                    if nonzero {
                        Want::Support
                    } else {
                        Want::Succeeds
                    },
                    cond_of.len(),
                );
                cond_of.push((idx, nonzero));
            }
        }
    }
    let found = rounds.run(&mut memo, &mut check.transitions, |dist, slots| {
        for &s in slots {
            let (i, nonzero) = cond_of[s];
            let ok = if nonzero {
                dist.entries.iter().any(|&(v, _)| v != 0)
            } else {
                !dist.is_empty()
            };
            if ok {
                cond_yes[i] += 1;
            } else {
                blocked[i] = true;
            }
        }
        slots
            .iter()
            .any(|&s| reached(cond_of[s].0, &records, &cond_yes, &blocked) == Tri::Yes)
    });
    if found {
        return Err(RollError::DivisionByZero);
    }

    for i in 0..records.len() {
        match (reached(i, &records, &cond_yes, &blocked), records[i].zero) {
            (Tri::Yes, Tri::Yes) => return Err(RollError::DivisionByZero),
            (Tri::No, _) | (_, Tri::No) => {}
            (_, zero) => {
                check.unchecked = check.unchecked.saturating_add(1);
                // §5.4 item 6: any divisor that may be `0` (`zero` is not `No` here) could win.
                check.zero_undecided |= zero != Tri::No;
            }
        }
    }
    Ok(check)
}

enum Accum {
    Dense {
        min_key: i64,
        slots: Vec<(bool, f64)>,
    },
    Sparse(BTreeMap<i64, f64>),
}

impl Accum {
    fn with_bounds(
        min_key: i64,
        max_key: i64,
        budget: &mut ExactBudget,
    ) -> Result<Self, ExactAbort> {
        if min_key <= max_key {
            let span = (i128::from(max_key) - i128::from(min_key) + 1) as u128;
            if span <= MAX_DENSE_SPAN {
                let len = span as usize;
                budget.charge_transitions(span)?;
                budget.reserve_live(len)?;
                return Ok(Self::Dense {
                    min_key,
                    slots: vec![(false, 0.0_f64); len],
                });
            }
        }
        Ok(Self::Sparse(BTreeMap::new()))
    }

    const fn is_sparse(&self) -> bool {
        matches!(self, Self::Sparse(_))
    }

    #[inline]
    fn add(&mut self, key: i64, prob: f64, budget: &mut ExactBudget) -> Result<(), ExactAbort> {
        self.add_capped(key, prob, usize::MAX, budget)
    }

    #[inline]
    fn add_capped(
        &mut self,
        key: i64,
        prob: f64,
        max_sparse_len: usize,
        budget: &mut ExactBudget,
    ) -> Result<(), ExactAbort> {
        match self {
            Self::Dense { min_key, slots } => {
                let idx = (i128::from(key) - i128::from(*min_key)) as usize;
                let slot = &mut slots[idx];
                slot.0 = true;
                slot.1 += prob;
                Ok(())
            }
            Self::Sparse(map) => {
                let cur_len = map.len();
                match map.entry(key) {
                    Entry::Occupied(mut occ) => {
                        *occ.get_mut() += prob;
                        Ok(())
                    }
                    Entry::Vacant(vac) => {
                        if cur_len >= max_sparse_len {
                            return Err(ExactAbort::TooLarge);
                        }
                        budget.reserve_live(SPARSE_STATE_SLOTS)?;
                        vac.insert(prob);
                        Ok(())
                    }
                }
            }
        }
    }

    /// Converts an intermediate partial-probability accumulator into sorted `(value, prob)` entries
    /// without normalizing singletons (`order_statistic_dp` and explosion chains hold partial mass `< 1.0`).
    fn into_entries(self, budget: &mut ExactBudget) -> Result<Vec<(i64, f64)>, ExactAbort> {
        match self {
            Self::Dense { min_key, slots } => {
                let slots_len = slots.len();
                let reached_count = slots.iter().filter(|&&(reached, _)| reached).count();
                budget.reserve_live(reached_count)?;
                let mut vec_out = Vec::with_capacity(reached_count);
                for (idx, (reached, p)) in slots.into_iter().enumerate() {
                    if reached {
                        let key = (i128::from(min_key) + (idx as i128)) as i64;
                        vec_out.push((key, canon_f64(p)));
                    }
                }
                budget.release_live(slots_len);
                Ok(vec_out)
            }
            Self::Sparse(map) => {
                let map_len = map.len();
                budget.reserve_live(map_len)?;
                let mut vec_out = Vec::with_capacity(map_len);
                for (k, p) in map {
                    vec_out.push((k, canon_f64(p)));
                }
                budget.release_live(map_len * SPARSE_STATE_SLOTS);
                Ok(vec_out)
            }
        }
    }

    fn into_distribution(self, budget: &mut ExactBudget) -> Result<Distribution, ExactAbort> {
        let mut entries = self.into_entries(budget)?;
        normalize_if_singleton(&mut entries);
        Ok(Distribution { entries })
    }
}

fn expr_contains_div(mut expr: &Expr) -> bool {
    loop {
        match expr {
            Expr::Number(_) | Expr::Dice(_) => return false,
            Expr::UnaryNeg(inner) => expr = inner,
            Expr::Binary { op, left, right } => {
                if *op == BinaryOp::DivFloor || expr_contains_div(right) {
                    return true;
                }
                expr = left;
            }
        }
    }
}

type ExactNodeResult = Result<(Distribution, ModelledCaps), ExactAbort>;

enum ExactCont<'a> {
    FinishNeg {
        node: &'a Expr,
        live_base: usize,
    },
    BinaryAfterFirst {
        op: BinaryOp,
        right_first: bool,
        left: &'a Expr,
        node: &'a Expr,
        second: &'a Expr,
        live_base: usize,
    },
    BinaryAfterSecond {
        op: BinaryOp,
        right_first: bool,
        left: &'a Expr,
        node: &'a Expr,
        first_res: ExactNodeResult,
        live_base: usize,
    },
}

#[inline]
fn finish_node_frame(
    res: ExactNodeResult,
    live_base: usize,
    budget: &mut ExactBudget,
) -> ExactNodeResult {
    match res {
        Ok((dist, caps)) => {
            debug_assert_eq!(
                budget.live_states,
                live_base + dist.len(),
                "live-state accounting mismatch on Ok"
            );
            Ok((dist, caps))
        }
        Err(abort) => {
            budget.live_states = live_base;
            Err(abort)
        }
    }
}

/// Whether an error found in the right operand is one the engine can raise: `eval.rs` evaluates
/// the left operand first and stops at its first error, so the right operand's error is reachable
/// only when the left operand can succeed: always, when its exact distribution exists (no path
/// errors), and otherwise when the support pass shows a success value. The draw budget is checked
/// where the error is raised ([`crate::support::NodeDraws::error_reachable`]), with everything the
/// engine evaluates before that point. When neither can show a success the error is not reported
/// here: the node aborts as too large, and the Monte Carlo fallback evaluates the engine itself.
fn right_error_reachable(left_exact: bool, left: &Expr) -> bool {
    left_exact || crate::support::can_succeed(left) == Tri::Yes
}

/// An error that `node` raises itself (its own operator or dice group), reported only when the
/// engine can reach it within the draw budget; otherwise the node aborts as too large.
/// `draws` is absent outside the main pass, where errors are reported as found.
fn node_error(node: &Expr, err: RollError, draws: Option<&DrawContext>) -> ExactAbort {
    match draws.and_then(|d| d.get(node)) {
        Some(nd) if nd.error_reachable() != Tri::Yes => ExactAbort::TooLarge,
        _ => ExactAbort::Error(err),
    }
}

/// `a op b` over every pair of entries, dropping the pairs that raise an error (the
/// overflow-tolerant mode's fallback when the exact operator would report one).
fn tolerant_pairwise(
    op: BinaryOp,
    a: &Distribution,
    b: &Distribution,
    budget: &mut ExactBudget,
) -> Result<Distribution, ExactAbort> {
    let pairs = (a.len() as u128) * (b.len() as u128);
    if pairs > (MAX_EXACT_STATES as u128) {
        return Err(ExactAbort::TooLarge);
    }
    let (al, ah) = (
        i128::from(a.entries[0].0),
        i128::from(a.entries[a.len() - 1].0),
    );
    let (bl, bh) = (
        i128::from(b.entries[0].0),
        i128::from(b.entries[b.len() - 1].0),
    );
    let (lo, hi) = match op {
        BinaryOp::Add => (al + bl, ah + bh),
        BinaryOp::Sub => (al - bh, ah - bl),
        BinaryOp::Mul => {
            let k = [al * bl, al * bh, ah * bl, ah * bh];
            (
                k.iter().copied().min().unwrap_or(0),
                k.iter().copied().max().unwrap_or(0),
            )
        }
        // `|floor(x / y)| <= |x|` for `|y| >= 1`.
        BinaryOp::DivFloor => {
            let m = al.abs().max(ah.abs());
            (-m, m)
        }
    };
    let (lo, hi) = (lo.max(i128::from(i64::MIN)), hi.min(i128::from(i64::MAX)));
    if lo > hi {
        // Every pair overflows on the same side.
        return Ok(empty_distribution());
    }
    let (lo, hi) = (lo as i64, hi as i64);
    let mut acc = Accum::with_bounds(lo, hi, budget)?;
    let cost = if acc.is_sparse() {
        pairs.saturating_mul(SPARSE_TRANSITION_WEIGHT)
    } else {
        pairs
    };
    budget.charge_transitions(cost)?;
    for &(va, pa) in &a.entries {
        for &(vb, pb) in &b.entries {
            let v = match op {
                BinaryOp::Add => va.checked_add(vb),
                BinaryOp::Sub => va.checked_sub(vb),
                BinaryOp::Mul => va.checked_mul(vb),
                BinaryOp::DivFloor => checked_div_floor(va, vb).ok(),
            };
            if let Some(v) = v {
                acc.add(v, pa * pb, budget)?;
            }
        }
    }
    acc.into_distribution(budget)
}

/// `-x` over every entry, dropping `i64::MIN` (whose negation overflows).
fn negate_tolerant(
    dist: &Distribution,
    budget: &mut ExactBudget,
) -> Result<Distribution, ExactAbort> {
    let len = dist.entries.len();
    budget.charge_transitions(len as u128)?;
    let keep: Vec<(i64, f64)> = dist
        .entries
        .iter()
        .rev()
        .filter_map(|&(v, p)| v.checked_neg().map(|n| (n, p)))
        .collect();
    budget.reserve_live(keep.len())?;
    let mut out = keep;
    normalize_if_singleton(&mut out);
    Ok(Distribution { entries: out })
}

#[allow(clippy::too_many_arguments)]
fn combine_binary_exact(
    op: BinaryOp,
    right_first: bool,
    left: &Expr,
    node: &Expr,
    first_res: ExactNodeResult,
    second_res: ExactNodeResult,
    budget: &mut ExactBudget,
    draws: Option<&DrawContext>,
) -> ExactNodeResult {
    if let Err(ExactAbort::Error(err)) = second_res {
        // With `right_first` the second operand evaluated is the left one, whose errors the
        // engine always reaches first.
        let reachable = right_first || right_error_reachable(first_res.is_ok(), left);
        drop(first_res);
        return Err(if reachable {
            ExactAbort::Error(err)
        } else {
            ExactAbort::TooLarge
        });
    }
    let (left_res, right_res) = if right_first {
        (second_res, first_res)
    } else {
        (first_res, second_res)
    };
    let (left_dist, left_caps) = match left_res {
        Ok(ok) => ok,
        Err(abort) => {
            drop(right_res);
            return Err(abort);
        }
    };
    let (right_dist, right_caps) = match right_res {
        Ok(ok) => ok,
        Err(abort) => {
            drop(left_dist);
            return Err(abort);
        }
    };

    let l_len = left_dist.len();
    let r_len = right_dist.len();
    let out_res = if left_dist.is_empty() || right_dist.is_empty() {
        // Overflow-tolerant mode only: an operand with no success value.
        Ok(Distribution {
            entries: Vec::new(),
        })
    } else {
        let live_before = budget.live_states;
        match eval_binary_distributions(op, &left_dist, &right_dist, budget) {
            Err(ExactAbort::Error(_)) if budget.tolerant => {
                budget.live_states = live_before;
                tolerant_pairwise(op, &left_dist, &right_dist, budget)
            }
            Err(ExactAbort::Error(err)) => Err(node_error(node, err, draws)),
            other => other,
        }
    };
    drop(left_dist);
    drop(right_dist);
    budget.release_live(l_len + r_len);

    let out = out_res?;
    let mut caps = left_caps;
    caps.merge_from(right_caps);
    Ok((out, caps))
}

/// Evaluates `expr` iteratively using an explicit heap continuation stack so neither nested
/// factors (`MAX_NESTING_DEPTH = 64`) nor 499-operator left-associative chains can grow the
/// native call stack in unoptimized debug builds.
///
/// In the main pass, `draws` holds the draw facts of `expr`'s nodes, and an error a node raises
/// is reported only when the engine can reach it within the draw budget. With
/// `budget.tolerant` (the `§5.4` rounds), no error is ever reported: every path that raises one
/// is dropped, so the result is the exact set of success values (with sub-probabilities), and
/// may be empty; `memo` then holds the supports the rounds already know ([`ExactRounds::run`]).
fn try_exact(
    expr: &Expr,
    budget: &mut ExactBudget,
    draws: Option<&DrawContext>,
    memo: Option<&RoundMemo<'_>>,
) -> ExactNodeResult {
    let mut stack: Vec<ExactCont<'_>> = Vec::new();
    let mut cur_expr: Option<&Expr> = Some(expr);
    let mut last_res: Option<ExactNodeResult> = None;

    loop {
        if let Some(node) = cur_expr.take() {
            let live_base = budget.live_states;
            if let Some(m) = memo
                && !core::ptr::eq(node, expr)
            {
                match m.lookup(node) {
                    Some(MemoHit::TooLarge) => {
                        last_res = Some(Err(ExactAbort::TooLarge));
                        continue;
                    }
                    Some(MemoHit::Support(d)) => {
                        let res = budget
                            .charge_transitions(d.len().max(1) as u128)
                            .and_then(|()| budget.reserve_live(d.len()))
                            .map(|()| (d.clone(), ModelledCaps::default()));
                        last_res = Some(finish_node_frame(res, live_base, budget));
                        continue;
                    }
                    None => {}
                }
            }
            match node {
                Expr::Number(v) => {
                    let res = budget
                        .charge_transitions(1)
                        .and_then(|()| budget.reserve_live(1))
                        .map(|()| (Distribution::point(*v), ModelledCaps::default()));
                    last_res = Some(finish_node_frame(res, live_base, budget));
                }
                Expr::Dice(spec) => {
                    let res = match try_exact_dice(spec, budget) {
                        Err(ExactAbort::Error(_)) if budget.tolerant => {
                            Err(ExactAbort::Unsupported)
                        }
                        Err(ExactAbort::Error(err)) => Err(node_error(node, err, draws)),
                        other => other,
                    };
                    last_res = Some(finish_node_frame(res, live_base, budget));
                }
                Expr::UnaryNeg(operand) => {
                    stack.push(ExactCont::FinishNeg { node, live_base });
                    cur_expr = Some(operand);
                }
                Expr::Binary { op, left, right } => {
                    // §5.4 Divide-by-zero & AST-wide budget interaction:
                    // - Evaluate `right` BEFORE `left` whenever `*op == BinaryOp::DivFloor`
                    //   (giving the divisor first claim on the budget and failing immediately on
                    //   `is_reachable(0)`), or on `+`/`-`/`*` when `right` contains a division and
                    //   `left` does not.
                    // - On division-free left-associative spines (`52 × (3163*d3162+d3162)`),
                    //   evaluate `left` before `right` so right-hand leaves are not stacked.
                    // - Isolate `TooLarge` / `Unsupported` across siblings so deterministic errors
                    //   in the other child still propagate when budget remains.
                    let right_first = *op == BinaryOp::DivFloor
                        || (expr_contains_div(right) && !expr_contains_div(left));
                    let (first, second) = if right_first {
                        (right.as_ref(), left.as_ref())
                    } else {
                        (left.as_ref(), right.as_ref())
                    };
                    stack.push(ExactCont::BinaryAfterFirst {
                        op: *op,
                        right_first,
                        left: left.as_ref(),
                        node,
                        second,
                        live_base,
                    });
                    cur_expr = Some(first);
                }
            }
        } else {
            let child_res = last_res.take().expect("ascending requires child result");
            match stack.pop() {
                None => return child_res,
                Some(ExactCont::FinishNeg { node, live_base }) => {
                    let res = match child_res {
                        Ok((inner, caps)) => {
                            let neg_res = if budget.tolerant {
                                negate_tolerant(&inner, budget)
                            } else {
                                negate_distribution(&inner, budget).map_err(|e| match e {
                                    ExactAbort::Error(err) => node_error(node, err, draws),
                                    other => other,
                                })
                            };
                            let inner_len = inner.len();
                            drop(inner);
                            budget.release_live(inner_len);
                            neg_res.map(|negated| (negated, caps))
                        }
                        Err(abort) => Err(abort),
                    };
                    last_res = Some(finish_node_frame(res, live_base, budget));
                }
                Some(ExactCont::BinaryAfterFirst {
                    op,
                    right_first,
                    left,
                    node,
                    second,
                    live_base,
                }) => match child_res {
                    // Overflow-tolerant mode: an operand with no success value leaves none.
                    Ok((dist, caps)) if budget.tolerant && dist.is_empty() => {
                        last_res = Some(finish_node_frame(Ok((dist, caps)), live_base, budget));
                    }
                    // A left operand evaluated first: its errors are the engine's first errors.
                    // A right operand evaluated first: its error stands only if the left operand
                    // can succeed; otherwise the left operand is evaluated, and its error wins.
                    Err(ExactAbort::Error(err))
                        if !right_first || right_error_reachable(false, left) =>
                    {
                        last_res = Some(finish_node_frame(
                            Err(ExactAbort::Error(err)),
                            live_base,
                            budget,
                        ));
                    }
                    Ok((r_dist, _))
                        if !budget.tolerant
                            && right_first
                            && op == BinaryOp::DivFloor
                            && r_dist.is_reachable(0)
                            && right_error_reachable(false, left)
                            && draws
                                .and_then(|d| d.get(node))
                                .is_none_or(|nd| nd.error_reachable() == Tri::Yes) =>
                    {
                        drop(r_dist);
                        last_res = Some(finish_node_frame(
                            Err(ExactAbort::Error(RollError::DivisionByZero)),
                            live_base,
                            budget,
                        ));
                    }
                    first_res => {
                        let first_res = match first_res {
                            // The child frame already restored the live-state baseline.
                            Err(ExactAbort::Error(_)) => Err(ExactAbort::TooLarge),
                            other => other,
                        };
                        stack.push(ExactCont::BinaryAfterSecond {
                            op,
                            right_first,
                            left,
                            node,
                            first_res,
                            live_base,
                        });
                        cur_expr = Some(second);
                    }
                },
                Some(ExactCont::BinaryAfterSecond {
                    op,
                    right_first,
                    left,
                    node,
                    first_res,
                    live_base,
                }) => {
                    let res = combine_binary_exact(
                        op,
                        right_first,
                        left,
                        node,
                        first_res,
                        child_res,
                        budget,
                        draws,
                    );
                    last_res = Some(finish_node_frame(res, live_base, budget));
                }
            }
        }
    }
}

fn eval_binary_distributions(
    op: BinaryOp,
    left: &Distribution,
    right: &Distribution,
    budget: &mut ExactBudget,
) -> Result<Distribution, ExactAbort> {
    if right.len() == 1 {
        let rv = right.entries[0].0;
        let r_mass = right.entries[0].1;
        let out = match op {
            BinaryOp::Add => shift_distribution_weighted(left, rv, r_mass, budget)?,
            BinaryOp::Sub => {
                // `va - rv` directly so `rv == i64::MIN` works whenever `va < 0`!
                subtract_scalar_weighted(left, rv, r_mass, budget)?
            }
            BinaryOp::Mul => scale_distribution_weighted(left, rv, r_mass, budget)?,
            BinaryOp::DivFloor => divide_distribution_weighted(left, rv, r_mass, budget)?,
        };
        return Ok(out);
    }

    if left.len() == 1 {
        let lv = left.entries[0].0;
        let l_mass = left.entries[0].1;
        let out = match op {
            BinaryOp::Add => shift_distribution_weighted(right, lv, l_mass, budget)?,
            BinaryOp::Sub => subtract_from_scalar_weighted(lv, l_mass, right, budget)?,
            BinaryOp::Mul => scale_distribution_weighted(right, lv, l_mass, budget)?,
            BinaryOp::DivFloor => divide_distributions(left, right, budget)?,
        };
        return Ok(out);
    }

    match op {
        BinaryOp::Add => convolve(left, right, budget),
        BinaryOp::Sub => subtract_distributions(left, right, budget),
        BinaryOp::Mul => multiply_distributions(left, right, budget),
        BinaryOp::DivFloor => divide_distributions(left, right, budget),
    }
}

// ─── §5.1 Single-die PMF composition in pipeline stage order ─────────────────

const fn side_count(sides: DiceSides) -> usize {
    match sides {
        DiceSides::Standard(n) => n.get() as usize,
        DiceSides::Percentile => 100,
        DiceSides::Fate => 3,
    }
}

#[inline]
const fn apply_clamp_value(mut v: i64, clamp: ClampBounds) -> i64 {
    if let Some(lo) = clamp.min
        && v < lo
    {
        v = lo;
    }
    if let Some(hi) = clamp.max
        && v > hi
    {
        v = hi;
    }
    v
}

/// Composes Stage 1 (base uniform die) -> Stage 2 (`reroll_unlimited` with `MAX_REROLLS = 100`
/// residual + `reroll_once`) -> Stage 3 (`min`/`max` clamp).
fn single_die_pre_explode(
    spec: &DiceSpec,
    caps: &mut ModelledCaps,
    budget: &mut ExactBudget,
) -> Result<Distribution, ExactAbort> {
    if let Some(clamp) = spec.clamp
        && let (Some(lo), Some(hi)) = (clamp.min, clamp.max)
        && lo > hi
    {
        return Err(ExactAbort::Error(RollError::InvalidClampBounds {
            min: lo,
            max: hi,
            byte_offset: 0,
        }));
    }

    let s = side_count(spec.sides);
    if s > MAX_EXACT_STATES {
        return Err(ExactAbort::TooLarge);
    }

    // Exact integer face-counting fast path for clamped dice without Stage 2 rerolls:
    // avoids summing `1.0 / s` `O(s)` times in `f64` and runs in `O(post-clamp support)`.
    if spec.reroll_unlimited.is_empty()
        && spec.reroll_once.is_empty()
        && let Some(clamp) = spec.clamp
    {
        let raw_min = spec.sides.min_face();
        let raw_max = spec.sides.max_face();
        let v_min = apply_clamp_value(raw_min, clamp);
        let v_max = apply_clamp_value(raw_max, clamp);
        if v_min == v_max {
            budget.charge_transitions(1)?;
            budget.reserve_live(1)?;
            return Ok(Distribution::point(v_min));
        }

        let out_len = (v_max - v_min + 1) as usize;
        budget.charge_transitions(out_len as u128)?;
        budget.reserve_live(out_len)?;

        let s_f64 = s as f64;
        let low_count = (v_min - raw_min + 1) as u64;
        let high_count = (raw_max - v_max + 1) as u64;
        let p_one = canon_f64(1.0 / s_f64);

        let mut out = Vec::with_capacity(out_len);
        out.push((v_min, canon_f64((low_count as f64) / s_f64)));
        for v in (v_min + 1)..v_max {
            out.push((v, p_one));
        }
        out.push((v_max, canon_f64((high_count as f64) / s_f64)));
        return Ok(Distribution { entries: out });
    }

    let reroll_passes = 1_u128
        .saturating_add(spec.reroll_unlimited.len() as u128)
        .saturating_add(spec.reroll_once.len() as u128)
        .saturating_add(u128::from(spec.clamp.is_some()));
    budget.charge_transitions(reroll_passes.saturating_mul(s as u128))?;
    budget.reserve_live(s)?;

    // Stage 1: Uniform base faces in ascending order. Every base face stays reachable
    // throughout Stage 2a and Stage 2b (even when a residual probability underflows `f64`).
    let mut base_entries: Vec<(i64, f64)> = match spec.sides {
        DiceSides::Fate => {
            let p = 1.0 / 3.0;
            vec![(-1, p), (0, p), (1, p)]
        }
        DiceSides::Standard(_) | DiceSides::Percentile => {
            let p = 1.0 / (s as f64);
            (1..=s).map(|f| (f as i64, p)).collect()
        }
    };

    // Stage 2a: Unlimited rerolls (`MAX_REROLLS = 100` per modifier per die).
    for &cp in &spec.reroll_unlimited {
        let mut match_count = 0usize;
        let mut p_match_sum = 0.0_f64;
        let mut p_match_comp = 0.0_f64;
        for &(face, p) in &base_entries {
            if cp.matches(face) {
                match_count += 1;
                neumaier_add(&mut p_match_sum, &mut p_match_comp, p);
            }
        }
        if match_count == 0 {
            continue;
        }
        let p_match = (p_match_sum + p_match_comp).max(0.0);

        // Because every base face is reachable entering each Stage 2a modifier and `match_count > 0`,
        // rolling matching faces `MAX_REROLLS` times in a row is reachable in `eval.rs`.
        caps.max_rerolls = Some(MAX_REROLLS);

        if match_count == s {
            // Every face matches (e.g. `1d6r>=1`): all 100 rerolls match and the 100th fresh
            // uniform draw stands across all `s` faces.
            let total_mass = neumaier_sum_entries(&base_entries);
            let uniform = total_mass / (s as f64);
            for entry in &mut base_entries {
                entry.1 = canon_f64(uniform);
            }
        } else {
            let keep_count = s - match_count;
            let q = (match_count as f64) / (s as f64);
            let q_cap = powi_u32(q, MAX_REROLLS);
            let share_keep = (p_match * (1.0 - q_cap)) / (keep_count as f64);
            let residual_match = canon_f64((p_match * q_cap) / (match_count as f64));

            for entry in &mut base_entries {
                if cp.matches(entry.0) {
                    // Reachable residual outcome stays in the support even if `residual_match == 0.0`.
                    entry.1 = residual_match;
                } else {
                    entry.1 = canon_f64(entry.1 + share_keep);
                }
            }
        }
    }

    // Stage 2b: Reroll once.
    for &cp in &spec.reroll_once {
        let mut match_count = 0usize;
        let mut p_match_sum = 0.0_f64;
        let mut p_match_comp = 0.0_f64;
        for &(face, p) in &base_entries {
            if cp.matches(face) {
                match_count += 1;
                neumaier_add(&mut p_match_sum, &mut p_match_comp, p);
            }
        }
        if match_count == 0 {
            continue;
        }
        let p_match = (p_match_sum + p_match_comp).max(0.0);

        let reroll_share = p_match / (s as f64);
        for entry in &mut base_entries {
            let base_kept = if cp.matches(entry.0) { 0.0 } else { entry.1 };
            entry.1 = canon_f64(base_kept + reroll_share);
        }
    }

    // Stage 3: Clamp over already-sorted `base_entries` using Neumaier compensated run-length summation.
    if let Some(clamp) = spec.clamp {
        let first_v = apply_clamp_value(base_entries[0].0, clamp);
        let last_v = apply_clamp_value(base_entries[base_entries.len() - 1].0, clamp);
        if first_v == last_v {
            drop(base_entries);
            budget.release_live(s);
            budget.reserve_live(1)?;
            return Ok(Distribution::point(first_v));
        }

        // Count distinct clamped values in sorted `base_entries` before allocating `clamped`.
        let mut distinct = 1usize;
        let mut prev_clamped = first_v;
        for &(raw_v, _) in &base_entries[1..] {
            let cv = apply_clamp_value(raw_v, clamp);
            if cv != prev_clamped {
                distinct += 1;
                prev_clamped = cv;
            }
        }

        budget.reserve_live(distinct)?;
        let mut clamped = Vec::with_capacity(distinct);
        let mut cur_v = first_v;
        let mut cur_sum = 0.0_f64;
        let mut cur_comp = 0.0_f64;
        for (raw_v, p) in base_entries {
            let cv = apply_clamp_value(raw_v, clamp);
            if cv == cur_v {
                neumaier_add(&mut cur_sum, &mut cur_comp, p);
            } else {
                clamped.push((cur_v, canon_f64((cur_sum + cur_comp).max(0.0))));
                cur_v = cv;
                cur_sum = p;
                cur_comp = 0.0;
            }
        }
        clamped.push((cur_v, canon_f64((cur_sum + cur_comp).max(0.0))));
        budget.release_live(s);
        normalize_if_singleton(&mut clamped);
        Ok(Distribution { entries: clamped })
    } else {
        normalize_if_singleton(&mut base_entries);
        Ok(Distribution {
            entries: base_entries,
        })
    }
}

/// Stage 4 single-chain sum expansion (`Standard`, `Compound`, `Penetrate`) up to `MAX_EXPLOSIONS = 100`.
fn explosion_chain_sum_pmf(
    initial_dist: &Distribution,
    s: usize,
    rule: ExplosionRule,
    caps: &mut ModelledCaps,
    budget: &mut ExactBudget,
) -> Result<Distribution, ExactAbort> {
    let live_base = budget.live_states;
    let res = explosion_chain_sum_pmf_inner(initial_dist, s, rule, caps, budget);
    if res.is_err() {
        budget.live_states = live_base;
    }
    res
}

fn explosion_chain_sum_pmf_inner(
    initial_dist: &Distribution,
    s: usize,
    rule: ExplosionRule,
    caps: &mut ModelledCaps,
    budget: &mut ExactBudget,
) -> Result<Distribution, ExactAbort> {
    let is_penetrate = rule.variant == ExplosionVariant::Penetrate;
    budget.charge_transitions(s as u128)?;

    // Tight `i128` span bound for `finished` so small/medium exploding dice (`1d6!`, `5d9!!>2kl2`)
    // use dense `O(1)` storage while huge dice (`1d1000000!`) fall back to capped sparse storage.
    let min_0 = i128::from(initial_dist.entries[0].0);
    let max_0 = i128::from(initial_dist.entries[initial_dist.len() - 1].0);
    let init_explodes = initial_dist
        .entries
        .iter()
        .any(|&(raw_face, _)| rule.threshold.matches(raw_face));
    let raw_explodes = (1..=s).any(|f| rule.threshold.matches(f as i64));
    let max_bonus = if is_penetrate {
        (s as i128 - 1).max(1)
    } else {
        s as i128
    };
    let max_chain = if !init_explodes {
        max_0
    } else if !raw_explodes {
        max_0 + max_bonus
    } else {
        max_0 + i128::from(MAX_EXPLOSIONS) * max_bonus
    };

    let mut finished = if max_chain >= min_0
        && ((max_chain - min_0 + 1) as u128) <= MAX_DENSE_SPAN
        && let (Ok(lo_i64), Ok(hi_i64)) = (i64::try_from(min_0), i64::try_from(max_chain))
    {
        Accum::with_bounds(lo_i64, hi_i64, budget)?
    } else {
        Accum::Sparse(BTreeMap::new())
    };

    budget.reserve_live(s + 1)?;
    let p_raw = 1.0 / (s as f64);
    let raw_faces: Vec<(i64, f64)> = (1..=s).map(|f| (f as i64, p_raw)).collect();
    let mut accumulated: Vec<(i64, f64)> = vec![(0, 1.0)];

    for depth in 0..=MAX_EXPLOSIONS {
        let step_faces: &[(i64, f64)] = if depth == 0 {
            &initial_dist.entries
        } else {
            &raw_faces
        };

        let min_eff = if is_penetrate && depth > 0 {
            (step_faces[0].0 - 1).max(1)
        } else {
            step_faces[0].0
        };
        let max_eff = if is_penetrate && depth > 0 {
            (step_faces[step_faces.len() - 1].0 - 1).max(1)
        } else {
            step_faces[step_faces.len() - 1].0
        };
        let min_next = accumulated[0]
            .0
            .checked_add(min_eff)
            .ok_or(ExactAbort::Error(RollError::ArithmeticOverflow))?;
        let max_next = accumulated[accumulated.len() - 1]
            .0
            .checked_add(max_eff)
            .ok_or(ExactAbort::Error(RollError::ArithmeticOverflow))?;

        let exploding_faces = if depth == MAX_EXPLOSIONS {
            0usize
        } else {
            step_faces
                .iter()
                .filter(|&&(raw_face, _)| rule.threshold.matches(raw_face))
                .count()
        };
        let finishing_faces = step_faces.len() - exploding_faces;

        // Pre-allocation bound check: at `depth == 0`, `accumulated == [(0, 1.0)]` and `step_faces`
        // has strictly distinct keys, so `finishing_faces` distinct keys would be inserted.
        if depth == 0 && finished.is_sparse() && finishing_faces > MAX_EXPLOSION_FINISHED_STATES {
            return Err(ExactAbort::TooLarge);
        }

        let mut next_acc = if exploding_faces > 0 {
            Some(Accum::with_bounds(min_next, max_next, budget)?)
        } else {
            None
        };

        let acc_len = accumulated.len() as u128;
        let finish_weight = if finished.is_sparse() {
            SPARSE_TRANSITION_WEIGHT
        } else {
            1
        };
        let finish_cost = acc_len
            .saturating_mul(finishing_faces as u128)
            .saturating_mul(finish_weight);
        let next_weight = if next_acc.as_ref().is_some_and(Accum::is_sparse) {
            SPARSE_TRANSITION_WEIGHT
        } else {
            1
        };
        let next_cost = acc_len
            .saturating_mul(exploding_faces as u128)
            .saturating_mul(next_weight);
        budget.charge_transitions(finish_cost.saturating_add(next_cost))?;

        for &(acc_sum, acc_prob) in &accumulated {
            for &(raw_face, p_face) in step_faces {
                let effective = if is_penetrate && depth > 0 {
                    (raw_face - 1).max(1)
                } else {
                    raw_face
                };
                let total = acc_sum
                    .checked_add(effective)
                    .ok_or(ExactAbort::Error(RollError::ArithmeticOverflow))?;
                let prod = acc_prob * p_face;

                // Threshold comparison uses the unadjusted raw face (`eval.rs:277,293`).
                let explodes = rule.threshold.matches(raw_face);
                if !explodes || depth == MAX_EXPLOSIONS {
                    if explodes {
                        caps.max_explosions = Some(MAX_EXPLOSIONS);
                    }
                    finished.add_capped(total, prod, MAX_EXPLOSION_FINISHED_STATES, budget)?;
                } else if let Some(ref mut acc) = next_acc {
                    acc.add(total, prod, budget)?;
                }
            }
        }

        let old_acc_len = accumulated.len();
        drop(accumulated);
        budget.release_live(old_acc_len);

        match next_acc {
            Some(acc) => {
                accumulated = acc.into_entries(budget)?;
                if accumulated.is_empty() {
                    break;
                }
            }
            None => {
                accumulated = Vec::new();
                break;
            }
        }
    }

    let rem_acc_len = accumulated.len();
    drop(accumulated);
    drop(raw_faces);
    budget.release_live(s + rem_acc_len);

    finished.into_distribution(budget)
}

/// Stage 4 single-chain net-success expansion for exploding pools (`Standard` / `Penetrate` with empty `keep_drop`).
fn explosion_chain_pool_pmf(
    initial_dist: &Distribution,
    s: usize,
    rule: ExplosionRule,
    cs: &[ComparePoint],
    cf: &[ComparePoint],
    caps: &mut ModelledCaps,
    budget: &mut ExactBudget,
) -> Result<Distribution, ExactAbort> {
    let live_base = budget.live_states;
    let res = explosion_chain_pool_pmf_inner(initial_dist, s, rule, cs, cf, caps, budget);
    if res.is_err() {
        budget.live_states = live_base;
    }
    res
}

fn explosion_chain_pool_pmf_inner(
    initial_dist: &Distribution,
    s: usize,
    rule: ExplosionRule,
    cs: &[ComparePoint],
    cf: &[ComparePoint],
    caps: &mut ModelledCaps,
    budget: &mut ExactBudget,
) -> Result<Distribution, ExactAbort> {
    let is_penetrate = rule.variant == ExplosionVariant::Penetrate;
    budget.charge_transitions(s as u128)?;
    budget.reserve_live(s + 1)?;

    let p_raw = 1.0 / (s as f64);
    let raw_faces: Vec<(i64, f64)> = (1..=s).map(|f| (f as i64, p_raw)).collect();

    let bound = i64::from(MAX_EXPLOSIONS) + 1;
    let mut finished = Accum::with_bounds(-bound, bound, budget)?;
    let mut accumulated: Vec<(i64, f64)> = vec![(0, 1.0)];

    for depth in 0..=MAX_EXPLOSIONS {
        let step_faces: &[(i64, f64)] = if depth == 0 {
            &initial_dist.entries
        } else {
            &raw_faces
        };

        let step_work = (accumulated.len() as u128) * (step_faces.len() as u128);
        budget.charge_transitions(step_work)?;

        let depth_bound = i64::from(depth) + 1;
        let mut next_acc = Accum::with_bounds(-depth_bound, depth_bound, budget)?;

        for &(acc_net, acc_prob) in &accumulated {
            for &(raw_face, p_face) in step_faces {
                let effective = if is_penetrate && depth > 0 {
                    (raw_face - 1).max(1)
                } else {
                    raw_face
                };
                let delta = i64::from(pool_die_delta(effective, cs, cf));
                let next_net = acc_net + delta;
                let prod = acc_prob * p_face;

                let explodes = rule.threshold.matches(raw_face);
                if !explodes || depth == MAX_EXPLOSIONS {
                    if explodes {
                        caps.max_explosions = Some(MAX_EXPLOSIONS);
                    }
                    finished.add(next_net, prod, budget)?;
                } else {
                    next_acc.add(next_net, prod, budget)?;
                }
            }
        }

        let old_acc_len = accumulated.len();
        drop(accumulated);
        budget.release_live(old_acc_len);

        accumulated = next_acc.into_entries(budget)?;
        if accumulated.is_empty() {
            break;
        }
    }

    let rem_acc_len = accumulated.len();
    drop(accumulated);
    drop(raw_faces);
    budget.release_live(s + rem_acc_len);

    finished.into_distribution(budget)
}

fn try_exact_dice(
    spec: &DiceSpec,
    budget: &mut ExactBudget,
) -> Result<(Distribution, ModelledCaps), ExactAbort> {
    let count = spec.count.get() as usize;
    let mut node_caps = ModelledCaps::default();
    let pre_explode = single_die_pre_explode(spec, &mut node_caps, budget)?;

    // Determine effective single-die distribution after Stage 4, or handle multi-die explosion chains.
    let single_die_for_group = match spec.explode {
        None => pre_explode,
        Some(rule) => {
            if spec.sides == DiceSides::Fate {
                return Err(ExactAbort::Unsupported);
            }
            let s = side_count(spec.sides);
            match rule.variant {
                ExplosionVariant::Compound => {
                    // Compound (`!!`) sums bonus rolls into the same die (`eval.rs:302-320`),
                    // leaving exactly `count` i.i.d. dice drawn from `D_compound` before keep/drop and sum/pool!
                    let comp =
                        explosion_chain_sum_pmf(&pre_explode, s, rule, &mut node_caps, budget)?;
                    let pre_len = pre_explode.len();
                    drop(pre_explode);
                    budget.release_live(pre_len);
                    comp
                }
                ExplosionVariant::Standard | ExplosionVariant::Penetrate => {
                    if !spec.keep_drop.is_empty() {
                        // Variable-size multiset of dice before keep/drop (`4d6!kh3`): fall back to MC (`§5.1`).
                        return Err(ExactAbort::Unsupported);
                    }
                    let chain_pmf = match &spec.mode {
                        ResultMode::Sum { .. } => {
                            explosion_chain_sum_pmf(&pre_explode, s, rule, &mut node_caps, budget)?
                        }
                        ResultMode::Pool { cs, cf } => explosion_chain_pool_pmf(
                            &pre_explode,
                            s,
                            rule,
                            cs,
                            cf,
                            &mut node_caps,
                            budget,
                        )?,
                    };
                    let pre_len = pre_explode.len();
                    drop(pre_explode);
                    budget.release_live(pre_len);

                    let total_dist = convolve_n(&chain_pmf, count, budget)?;
                    let chain_len = chain_pmf.len();
                    drop(chain_pmf);
                    budget.release_live(chain_len);
                    return Ok((total_dist, node_caps));
                }
            }
        }
    };

    // Stage 5 (Keep / Drop) + Stage 8 (Sum / Pool) over `count` i.i.d. dice drawn from `single_die_for_group`.
    if !spec.keep_drop.is_empty() {
        let (l, r) = reduce_keep_drop_interval(count, &spec.keep_drop);
        if l == r {
            let single_len = single_die_for_group.len();
            drop(single_die_for_group);
            budget.release_live(single_len);
            budget.reserve_live(1)?;
            return Ok((Distribution::point(0), node_caps));
        }
        if l > 0 || r < count {
            let dp_dist =
                order_statistic_dp(&single_die_for_group, count, l, r, &spec.mode, budget)?;
            let single_len = single_die_for_group.len();
            drop(single_die_for_group);
            budget.release_live(single_len);
            return Ok((dp_dist, node_caps));
        }
        // `l == 0 && r == count`: all `count` dice are kept; fall through to fast `convolve_n`.
    }

    let per_die_contribution = match &spec.mode {
        ResultMode::Sum { .. } => single_die_for_group,
        ResultMode::Pool { cs, cf } => {
            budget.charge_transitions(single_die_for_group.len() as u128)?;
            let mut pool_acc = Accum::with_bounds(-1, 1, budget)?;
            for &(v, p) in &single_die_for_group.entries {
                let delta = i64::from(pool_die_delta(v, cs, cf));
                pool_acc.add(delta, p, budget)?;
            }
            let pool_dist = pool_acc.into_distribution(budget)?;
            let single_len = single_die_for_group.len();
            drop(single_die_for_group);
            budget.release_live(single_len);
            pool_dist
        }
    };

    let group_dist = convolve_n(&per_die_contribution, count, budget)?;
    let contrib_len = per_die_contribution.len();
    drop(per_die_contribution);
    budget.release_live(contrib_len);
    Ok((group_dist, node_caps))
}

// ─── §5.2 Order-statistic dynamic programming for keep/drop ──────────────────

/// Reduces any sequence of `KeepDropOp` modifiers on `count` sorted dice $X_{(0)} \le \dots \le X_{(N-1)}$
/// to a single half-open rank interval `[l, r)` (`0 <= l <= r <= count`, `§5.2`).
pub fn reduce_keep_drop_interval(count: usize, ops: &[KeepDropOp]) -> (usize, usize) {
    let mut l = 0usize;
    let mut r = count;
    for &op in ops {
        let len = r - l;
        match op {
            KeepDropOp::KeepHighest(k) => {
                let keep = (k as usize).min(len);
                l = r - keep;
            }
            KeepDropOp::KeepLowest(k) => {
                let keep = (k as usize).min(len);
                r = l + keep;
            }
            KeepDropOp::DropHighest(k) => {
                let drop = (k as usize).min(len);
                r -= drop;
            }
            KeepDropOp::DropLowest(k) => {
                let drop = (k as usize).min(len);
                l += drop;
            }
        }
    }
    (l, r)
}

/// Division-free multinomial order-statistic DP (`§5.2`) over `[l, r)` of `n` i.i.d. dice.
fn order_statistic_dp(
    single: &Distribution,
    n: usize,
    l: usize,
    r: usize,
    mode: &ResultMode,
    budget: &mut ExactBudget,
) -> Result<Distribution, ExactAbort> {
    let live_base = budget.live_states;
    let res = order_statistic_dp_inner(single, n, l, r, mode, budget);
    if res.is_err() {
        budget.live_states = live_base;
    }
    res
}

fn order_statistic_dp_inner(
    single: &Distribution,
    n: usize,
    l: usize,
    r: usize,
    mode: &ResultMode,
    budget: &mut ExactBudget,
) -> Result<Distribution, ExactAbort> {
    if l == r {
        budget.charge_transitions(1)?;
        budget.reserve_live(1)?;
        return Ok(Distribution::point(0));
    }

    let faces = &single.entries;
    let m = faces.len();
    debug_assert!(m >= 1);

    let vals_slots = m.div_ceil(2);
    budget.charge_transitions(m as u128)?;
    budget.reserve_live(vals_slots)?;
    let vals: Vec<i64> = match mode {
        ResultMode::Sum { .. } => faces.iter().map(|&(v, _)| v).collect(),
        ResultMode::Pool { cs, cf } => faces
            .iter()
            .map(|&(v, _)| i64::from(pool_die_delta(v, cs, cf)))
            .collect(),
    };

    let min_val = vals.iter().copied().min().unwrap_or(0);
    let max_val = vals.iter().copied().max().unwrap_or(0);
    let kept_total = (r - l) as i64;
    let bound_a = kept_total
        .checked_mul(min_val)
        .ok_or(ExactAbort::Error(RollError::ArithmeticOverflow))?;
    let bound_b = kept_total
        .checked_mul(max_val)
        .ok_or(ExactAbort::Error(RollError::ArithmeticOverflow))?;
    let global_min_sum = bound_a.min(bound_b);
    let global_max_sum = bound_a.max(bound_b);

    let dp_header_slots = n + 1;
    budget.charge_transitions(dp_header_slots as u128)?;
    budget.reserve_live(dp_header_slots + 1)?;
    let mut dp: Vec<Vec<(i64, f64)>> = vec![Vec::new(); n + 1];
    dp[0].push((0, 1.0));
    let mut dp_states = 1usize;

    let mut min_seen = vals[0];
    let mut max_seen = vals[0];

    for (face_idx, &(_v_i, p_i)) in faces.iter().enumerate() {
        let val_i = vals[face_idx];
        min_seen = min_seen.min(val_i);
        max_seen = max_seen.max(val_i);
        let is_last_face = face_idx + 1 == m;

        if is_last_face {
            // On the final face `m - 1`, all remaining `c = n - j` dice must land on `v_{m-1}` to reach `dp[n]`.
            let mut last_work: u128 = 0;
            for (j, bucket) in dp.iter().enumerate() {
                if !bucket.is_empty() {
                    last_work = last_work
                        .saturating_add(bucket.len() as u128)
                        .saturating_add((n - j) as u128);
                }
            }
            let mut final_acc = Accum::with_bounds(global_min_sum, global_max_sum, budget)?;
            let weight = if final_acc.is_sparse() {
                SPARSE_TRANSITION_WEIGHT
            } else {
                1
            };
            budget.charge_transitions(last_work.saturating_mul(weight))?;

            for (j, bucket) in dp.iter().enumerate() {
                if bucket.is_empty() {
                    continue;
                }
                let c = n - j;
                let mut w = 1.0_f64;
                for step_c in 1..=c {
                    w *= ((j + step_c) as f64) * p_i / (step_c as f64);
                }
                let overlap_lo = j.max(l);
                let overlap_hi = n.min(r);
                let k_kept = overlap_hi.saturating_sub(overlap_lo) as i64;
                let delta_sum = k_kept
                    .checked_mul(val_i)
                    .ok_or(ExactAbort::Error(RollError::ArithmeticOverflow))?;

                for &(s, prob) in bucket {
                    let next_sum = s
                        .checked_add(delta_sum)
                        .ok_or(ExactAbort::Error(RollError::ArithmeticOverflow))?;
                    final_acc.add(next_sum, prob * w, budget)?;
                }
            }

            drop(dp);
            drop(vals);
            budget.release_live(dp_states + dp_header_slots + vals_slots);
            return final_acc.into_distribution(budget);
        }

        // §5.2 Cost guard: charge inner transitions `sum_{j=0}^N |dp[j]| * (N - j + 1)` BEFORE step `i`.
        let mut step_transitions: u128 = 0;
        for (j, bucket) in dp.iter().enumerate() {
            if !bucket.is_empty() {
                step_transitions =
                    step_transitions.saturating_add((bucket.len() as u128) * ((n - j + 1) as u128));
            }
        }
        budget.charge_transitions(step_transitions)?;

        budget.reserve_live(dp_header_slots)?;
        let mut next_acc: Vec<Option<Accum>> = (0..=n).map(|_| None).collect();

        for (j, bucket) in dp.iter().enumerate() {
            if bucket.is_empty() {
                continue;
            }
            let max_c = n - j;
            let mut w = 1.0_f64;

            for c in 0..=max_c {
                if c > 0 {
                    // Telescoping multinomial factor `binom(j + c, c) * p_i^c`:
                    // divides only by the exact small integer `c` (never by a tail probability sum!).
                    w *= ((j + c) as f64) * p_i / (c as f64);
                }
                let next_j = j + c;
                let overlap_lo = j.max(l);
                let overlap_hi = next_j.min(r);
                let k_kept = overlap_hi.saturating_sub(overlap_lo) as i64;
                let delta_sum = k_kept
                    .checked_mul(val_i)
                    .ok_or(ExactAbort::Error(RollError::ArithmeticOverflow))?;

                if next_acc[next_j].is_none() {
                    let kept_so_far = next_j.min(r).saturating_sub(l) as i64;
                    let lo_a = kept_so_far.saturating_mul(min_seen);
                    let hi_a = kept_so_far.saturating_mul(max_seen);
                    next_acc[next_j] = Some(Accum::with_bounds(
                        lo_a.min(hi_a).min(0),
                        lo_a.max(hi_a).max(0),
                        budget,
                    )?);
                }
                let target_acc = next_acc[next_j].as_mut().expect("initialized");
                if target_acc.is_sparse() {
                    budget.charge_transitions(
                        (bucket.len() as u128) * (SPARSE_TRANSITION_WEIGHT - 1),
                    )?;
                }

                for &(s, prob) in bucket {
                    let next_sum = s
                        .checked_add(delta_sum)
                        .ok_or(ExactAbort::Error(RollError::ArithmeticOverflow))?;
                    target_acc.add(next_sum, prob * w, budget)?;
                }
            }
        }

        drop(dp);
        budget.release_live(dp_states);

        let mut next_dp_states = 0usize;
        let mut next_dp = Vec::with_capacity(n + 1);
        for slot in next_acc {
            let entries = match slot {
                Some(acc) => acc.into_entries(budget)?,
                None => Vec::new(),
            };
            next_dp_states = next_dp_states.saturating_add(entries.len());
            next_dp.push(entries);
        }
        budget.release_live(dp_header_slots);

        dp = next_dp;
        dp_states = next_dp_states;
    }

    let mut entries = dp.pop().unwrap_or_default();
    let returned_len = entries.len();
    drop(dp);
    drop(vals);
    budget.release_live(dp_states.saturating_sub(returned_len) + dp_header_slots + vals_slots);
    normalize_if_singleton(&mut entries);
    Ok(Distribution { entries })
}

// ─── §5.3 Distribution algebra & Monte Carlo fallback ────────────────────────

fn negate_distribution(
    dist: &Distribution,
    budget: &mut ExactBudget,
) -> Result<Distribution, ExactAbort> {
    let len = dist.entries.len();
    budget.charge_transitions(len as u128)?;
    budget.reserve_live(len)?;
    let mut out = Vec::with_capacity(len);
    for &(v, p) in dist.entries.iter().rev() {
        let neg_v = v
            .checked_neg()
            .ok_or(ExactAbort::Error(RollError::ArithmeticOverflow))?;
        out.push((neg_v, p));
    }
    normalize_if_singleton(&mut out);
    Ok(Distribution { entries: out })
}

fn shift_distribution_weighted(
    dist: &Distribution,
    offset: i64,
    weight: f64,
    budget: &mut ExactBudget,
) -> Result<Distribution, ExactAbort> {
    let len = dist.entries.len();
    budget.charge_transitions(len as u128)?;
    budget.reserve_live(len)?;
    let mut out = Vec::with_capacity(len);
    for &(v, p) in &dist.entries {
        let shifted = v
            .checked_add(offset)
            .ok_or(ExactAbort::Error(RollError::ArithmeticOverflow))?;
        out.push((shifted, canon_f64(p * weight)));
    }
    normalize_if_singleton(&mut out);
    Ok(Distribution { entries: out })
}

fn subtract_scalar_weighted(
    dist: &Distribution,
    subtrahend: i64,
    weight: f64,
    budget: &mut ExactBudget,
) -> Result<Distribution, ExactAbort> {
    let len = dist.entries.len();
    budget.charge_transitions(len as u128)?;
    budget.reserve_live(len)?;
    let mut out = Vec::with_capacity(len);
    for &(v, p) in &dist.entries {
        let diff = v
            .checked_sub(subtrahend)
            .ok_or(ExactAbort::Error(RollError::ArithmeticOverflow))?;
        out.push((diff, canon_f64(p * weight)));
    }
    normalize_if_singleton(&mut out);
    Ok(Distribution { entries: out })
}

fn subtract_from_scalar_weighted(
    minuend: i64,
    weight: f64,
    right: &Distribution,
    budget: &mut ExactBudget,
) -> Result<Distribution, ExactAbort> {
    let len = right.entries.len();
    budget.charge_transitions(len as u128)?;
    budget.reserve_live(len)?;
    let mut out = Vec::with_capacity(len);
    for &(rv, rp) in right.entries.iter().rev() {
        let diff = minuend
            .checked_sub(rv)
            .ok_or(ExactAbort::Error(RollError::ArithmeticOverflow))?;
        out.push((diff, canon_f64(weight * rp)));
    }
    normalize_if_singleton(&mut out);
    Ok(Distribution { entries: out })
}

fn scale_distribution_weighted(
    dist: &Distribution,
    factor: i64,
    weight: f64,
    budget: &mut ExactBudget,
) -> Result<Distribution, ExactAbort> {
    if factor == 0 {
        budget.charge_transitions(1)?;
        budget.reserve_live(1)?;
        return Ok(Distribution::point(0));
    }
    let len = dist.entries.len();
    budget.charge_transitions(len as u128)?;
    budget.reserve_live(len)?;
    let mut out = Vec::with_capacity(len);
    if factor > 0 {
        for &(v, p) in &dist.entries {
            let scaled = v
                .checked_mul(factor)
                .ok_or(ExactAbort::Error(RollError::ArithmeticOverflow))?;
            out.push((scaled, canon_f64(p * weight)));
        }
    } else {
        for &(v, p) in dist.entries.iter().rev() {
            let scaled = v
                .checked_mul(factor)
                .ok_or(ExactAbort::Error(RollError::ArithmeticOverflow))?;
            out.push((scaled, canon_f64(p * weight)));
        }
    }
    normalize_if_singleton(&mut out);
    Ok(Distribution { entries: out })
}

fn divide_distribution_weighted(
    dist: &Distribution,
    divisor: i64,
    weight: f64,
    budget: &mut ExactBudget,
) -> Result<Distribution, ExactAbort> {
    if divisor == 0 {
        return Err(ExactAbort::Error(RollError::DivisionByZero));
    }
    let first_q = checked_div_floor(dist.entries[0].0, divisor).map_err(ExactAbort::Error)?;
    let last_q = checked_div_floor(dist.entries[dist.entries.len() - 1].0, divisor)
        .map_err(ExactAbort::Error)?;
    let mut acc = Accum::with_bounds(first_q.min(last_q), first_q.max(last_q), budget)?;
    let cost = (dist.entries.len() as u128)
        * if acc.is_sparse() {
            SPARSE_TRANSITION_WEIGHT
        } else {
            1
        };
    budget.charge_transitions(cost)?;
    for &(v, p) in &dist.entries {
        let q = checked_div_floor(v, divisor).map_err(ExactAbort::Error)?;
        acc.add(q, p * weight, budget)?;
    }
    acc.into_distribution(budget)
}

#[inline]
fn is_contiguous(dist: &Distribution) -> bool {
    let len = dist.len();
    if len == 0 {
        return false;
    }
    let first = i128::from(dist.entries[0].0);
    let last = i128::from(dist.entries[len - 1].0);
    last - first == (len - 1) as i128
}

/// Flat contiguous convolution for gap-free distributions (`100%` slot density across `min_sum..=max_sum`,
/// charging `ceil(pairs / FLAT_CONTIGUOUS_PAIRS_PER_STATE) + out_len` and accumulating in the exact
/// same `(i = 0..a.len(), j = 0..b.len())` order as `Accum::Dense` for bit-identical IEEE-754 sums).
fn convolve_contiguous(
    a: &Distribution,
    b: &Distribution,
    min_sum: i64,
    budget: &mut ExactBudget,
) -> Result<Distribution, ExactAbort> {
    let a_len = a.len();
    let b_len = b.len();
    let out_len = a_len + b_len - 1;
    let pairs = (a_len as u128) * (b_len as u128);
    let work = pairs
        .div_ceil(FLAT_CONTIGUOUS_PAIRS_PER_STATE)
        .saturating_add(out_len as u128);
    budget.charge_transitions(work)?;

    let b_slots = b_len.div_ceil(2);
    let out_slots = out_len.div_ceil(2);
    let peak_slots = out_slots
        .checked_add(b_slots.max(out_len))
        .ok_or(ExactAbort::TooLarge)?;
    budget.reserve_live(peak_slots)?;

    let b_probs: Vec<f64> = b.entries.iter().map(|&(_, p)| p).collect();
    let mut out_probs: Vec<f64> = vec![0.0_f64; out_len];

    for (i, &(_, pa)) in a.entries.iter().enumerate() {
        let dest = &mut out_probs[i..i + b_len];
        for (slot, &pb) in dest.iter_mut().zip(b_probs.iter()) {
            *slot += pa * pb;
        }
    }
    drop(b_probs);

    let mut entries = Vec::with_capacity(out_len);
    for (idx, p) in out_probs.into_iter().enumerate() {
        let key = (i128::from(min_sum) + (idx as i128)) as i64;
        entries.push((key, canon_f64(p)));
    }
    budget.release_live(peak_slots - out_len);
    normalize_if_singleton(&mut entries);
    Ok(Distribution { entries })
}

fn subtract_contiguous(
    a: &Distribution,
    b: &Distribution,
    min_diff: i64,
    budget: &mut ExactBudget,
) -> Result<Distribution, ExactAbort> {
    let a_len = a.len();
    let b_len = b.len();
    let out_len = a_len + b_len - 1;
    let pairs = (a_len as u128) * (b_len as u128);
    let work = pairs
        .div_ceil(FLAT_CONTIGUOUS_PAIRS_PER_STATE)
        .saturating_add(out_len as u128);
    budget.charge_transitions(work)?;

    let b_slots = b_len.div_ceil(2);
    let out_slots = out_len.div_ceil(2);
    let peak_slots = out_slots
        .checked_add(b_slots.max(out_len))
        .ok_or(ExactAbort::TooLarge)?;
    budget.reserve_live(peak_slots)?;

    let b_rev_probs: Vec<f64> = b.entries.iter().rev().map(|&(_, p)| p).collect();
    let mut out_probs: Vec<f64> = vec![0.0_f64; out_len];

    for (i, &(_, pa)) in a.entries.iter().enumerate() {
        let dest = &mut out_probs[i..i + b_len];
        for (slot, &pb) in dest.iter_mut().zip(b_rev_probs.iter()) {
            *slot += pa * pb;
        }
    }
    drop(b_rev_probs);

    let mut entries = Vec::with_capacity(out_len);
    for (idx, p) in out_probs.into_iter().enumerate() {
        let key = (i128::from(min_diff) + (idx as i128)) as i64;
        entries.push((key, canon_f64(p)));
    }
    budget.release_live(peak_slots - out_len);
    normalize_if_singleton(&mut entries);
    Ok(Distribution { entries })
}

fn convolve(
    a: &Distribution,
    b: &Distribution,
    budget: &mut ExactBudget,
) -> Result<Distribution, ExactAbort> {
    let a_len = a.len() as u128;
    let b_len = b.len() as u128;
    let pairs = a_len * b_len;
    let both_contiguous = is_contiguous(a) && is_contiguous(b);
    let max_pairs = if both_contiguous {
        (MAX_EXACT_STATES as u128) * FLAT_CONTIGUOUS_PAIRS_PER_STATE
    } else {
        MAX_EXACT_STATES as u128
    };
    if a_len + b_len - 1 > (MAX_EXACT_STATES as u128) || pairs > max_pairs {
        return Err(ExactAbort::TooLarge);
    }

    let min_sum = a.entries[0]
        .0
        .checked_add(b.entries[0].0)
        .ok_or(ExactAbort::Error(RollError::ArithmeticOverflow))?;
    let max_sum = a.entries[a.len() - 1]
        .0
        .checked_add(b.entries[b.len() - 1].0)
        .ok_or(ExactAbort::Error(RollError::ArithmeticOverflow))?;

    if both_contiguous {
        return convolve_contiguous(a, b, min_sum, budget);
    }

    let mut acc = Accum::with_bounds(min_sum, max_sum, budget)?;
    let cost = if acc.is_sparse() {
        pairs.saturating_mul(SPARSE_TRANSITION_WEIGHT)
    } else {
        pairs
    };
    budget.charge_transitions(cost)?;

    for &(va, pa) in &a.entries {
        for &(vb, pb) in &b.entries {
            acc.add(va + vb, pa * pb, budget)?;
        }
    }
    acc.into_distribution(budget)
}

fn subtract_distributions(
    a: &Distribution,
    b: &Distribution,
    budget: &mut ExactBudget,
) -> Result<Distribution, ExactAbort> {
    let a_len = a.len() as u128;
    let b_len = b.len() as u128;
    let pairs = a_len * b_len;
    if a_len + b_len - 1 > (MAX_EXACT_STATES as u128) || pairs > (MAX_EXACT_STATES as u128) {
        return Err(ExactAbort::TooLarge);
    }

    let min_diff = a.entries[0]
        .0
        .checked_sub(b.entries[b.len() - 1].0)
        .ok_or(ExactAbort::Error(RollError::ArithmeticOverflow))?;
    let max_diff = a.entries[a.len() - 1]
        .0
        .checked_sub(b.entries[0].0)
        .ok_or(ExactAbort::Error(RollError::ArithmeticOverflow))?;

    if is_contiguous(a) && is_contiguous(b) {
        return subtract_contiguous(a, b, min_diff, budget);
    }

    let mut acc = Accum::with_bounds(min_diff, max_diff, budget)?;
    let cost = if acc.is_sparse() {
        pairs.saturating_mul(SPARSE_TRANSITION_WEIGHT)
    } else {
        pairs
    };
    budget.charge_transitions(cost)?;

    for &(va, pa) in &a.entries {
        for &(vb, pb) in &b.entries {
            acc.add(va - vb, pa * pb, budget)?;
        }
    }
    acc.into_distribution(budget)
}

fn is_uniform_contiguous(single: &Distribution) -> bool {
    let s = single.len();
    if s < 2 {
        return false;
    }
    let first_v = single.entries[0].0;
    let last_v = single.entries[s - 1].0;
    if i128::from(last_v) - i128::from(first_v) != (s - 1) as i128 {
        return false;
    }
    let p_bits = single.entries[0].1.to_bits();
    if single.entries[0].1 <= 0.0 {
        return false;
    }
    single.entries[1..]
        .iter()
        .all(|&(_, p)| p.to_bits() == p_bits)
}

/// Subtraction-free block `suffix + prefix` windowed convolution for `count` i.i.d. uniform
/// contiguous dice (`O(count^2 * s)` total transitions vs `O(count^2 * s^2)` pairwise convolution,
/// with zero floating-point subtractions so extreme tails never suffer cancellation).
fn convolve_n_uniform_contiguous(
    single: &Distribution,
    count: usize,
    budget: &mut ExactBudget,
) -> Result<Distribution, ExactAbort> {
    let s = single.len();
    let count_i64 = count as i64;
    let min_total = single.entries[0]
        .0
        .checked_mul(count_i64)
        .ok_or(ExactAbort::Error(RollError::ArithmeticOverflow))?;
    let _max_total = single.entries[s - 1]
        .0
        .checked_mul(count_i64)
        .ok_or(ExactAbort::Error(RollError::ArithmeticOverflow))?;

    let s_minus_1 = (s - 1) as u128;
    let count_u128 = count as u128;
    // Preserve §5.3 pairwise support-product guard (`|D_{count-1}| * |D_1| <= MAX_EXACT_STATES`,
    // e.g. `12d1000` has `10,990 * 1,000 = 10,990,000 > MAX_EXACT_STATES` -> Monte Carlo).
    let prev_len_u128 = (count_u128 - 1) * s_minus_1 + 1;
    if prev_len_u128 * (s as u128) > (MAX_EXACT_STATES as u128) {
        return Err(ExactAbort::TooLarge);
    }
    let final_len_u128 = count_u128 * s_minus_1 + 1;
    if final_len_u128 > (MAX_EXACT_LIVE_STATES as u128) {
        return Err(ExactAbort::TooLarge);
    }
    let final_len = final_len_u128 as usize;

    // Exact transition count across steps `2..=count`: `sum_{k=2}^count (k * (s - 1) + 1)`.
    let steps = count_u128 - 1;
    let total_transitions = s_minus_1 * ((count_u128 + 2) * steps / 2) + steps;
    budget.charge_transitions(total_transitions)?;

    // Peak storage holds `curr`, `prefix`, `suffix`, and `next` (`4 * final_len` `f64`s = `2 * final_len` slots),
    // and then `curr` (`final_len / 2` slots) + `entries` (`final_len` slots) <= `2 * final_len` slots.
    let peak_slots = final_len.checked_mul(2).ok_or(ExactAbort::TooLarge)?;
    budget.reserve_live(peak_slots)?;

    let s_f64 = s as f64;
    let p_init = canon_f64(1.0 / s_f64);
    let mut curr: Vec<f64> = Vec::with_capacity(final_len);
    curr.resize(s, p_init);
    let mut prefix: Vec<f64> = vec![0.0; final_len];
    let mut suffix: Vec<f64> = vec![0.0; final_len];
    let mut next: Vec<f64> = Vec::with_capacity(final_len);

    for _ in 2..=count {
        let l = curr.len();
        let out_len = l + s - 1;

        let mut block_start = 0usize;
        while block_start < l {
            let block_end = (block_start + s).min(l);
            let mut acc = 0.0_f64;
            for i in block_start..block_end {
                acc += curr[i];
                prefix[i] = acc;
            }
            let mut rev_acc = 0.0_f64;
            for i in (block_start..block_end).rev() {
                rev_acc += curr[i];
                suffix[i] = rev_acc;
            }
            block_start = block_end;
        }

        next.clear();
        for out_idx in 0..out_len {
            let a = out_idx.saturating_sub(s - 1);
            let b = out_idx.min(l - 1);
            let sum_window = if a / s < b / s {
                suffix[a] + prefix[b]
            } else if a % s == 0 {
                prefix[b]
            } else {
                suffix[a]
            };
            // Divide by the exact integer `s_f64` instead of multiplying by `fl(1.0 / s_f64)`
            // so `1/3`-ULP rounding in `1.0 / 6.0` never compounds systematically across 500 steps.
            next.push(canon_f64(sum_window / s_f64));
        }

        core::mem::swap(&mut curr, &mut next);
    }

    drop(prefix);
    drop(suffix);
    drop(next);

    let mut entries = Vec::with_capacity(final_len);
    for (idx, prob) in curr.into_iter().enumerate() {
        entries.push((min_total + (idx as i64), prob));
    }
    budget.release_live(peak_slots - final_len);
    normalize_if_singleton(&mut entries);
    Ok(Distribution { entries })
}

/// Convolves `single` `count` times (`§5.3`).
fn convolve_n(
    single: &Distribution,
    count: usize,
    budget: &mut ExactBudget,
) -> Result<Distribution, ExactAbort> {
    let live_base = budget.live_states;
    let res = convolve_n_inner(single, count, budget);
    if res.is_err() {
        budget.live_states = live_base;
    }
    res
}

fn convolve_n_inner(
    single: &Distribution,
    count: usize,
    budget: &mut ExactBudget,
) -> Result<Distribution, ExactAbort> {
    if count == 0 {
        budget.charge_transitions(1)?;
        budget.reserve_live(1)?;
        return Ok(Distribution::point(0));
    }
    if single.len() == 1 {
        let v = single.entries[0]
            .0
            .checked_mul(count as i64)
            .ok_or(ExactAbort::Error(RollError::ArithmeticOverflow))?;
        budget.charge_transitions(1)?;
        budget.reserve_live(1)?;
        return Ok(Distribution::point(v));
    }
    if count == 1 {
        budget.charge_transitions(single.len() as u128)?;
        budget.reserve_live(single.len())?;
        return Ok(single.clone());
    }

    if count > 2 && is_uniform_contiguous(single) {
        return convolve_n_uniform_contiguous(single, count, budget);
    }

    budget.charge_transitions(single.len() as u128)?;
    budget.reserve_live(single.len())?;
    let mut powers: Vec<(usize, Distribution)> = vec![(1, single.clone())];

    let single_contiguous = is_contiguous(single);
    let max_step_pairs = if single_contiguous {
        (MAX_EXACT_STATES as u128) * FLAT_CONTIGUOUS_PAIRS_PER_STATE
    } else {
        MAX_EXACT_STATES as u128
    };

    loop {
        let &(step_n, ref last_dist) = powers.last().expect("non-empty");
        let Some(next_n) = step_n.checked_mul(2) else {
            break;
        };
        if next_n > count {
            break;
        };
        let len_u128 = last_dist.len() as u128;
        if len_u128 * len_u128 > max_step_pairs || 2 * len_u128 - 1 > (MAX_EXACT_STATES as u128) {
            break;
        }
        let squared = convolve(last_dist, last_dist, budget)?;
        powers.push((next_n, squared));
    }

    let top_n = powers.last().expect("non-empty").0;
    if top_n == count {
        let (_, acc) = powers.pop().expect("non-empty");
        let rem_states: usize = powers.iter().map(|(_, d)| d.len()).sum();
        drop(powers);
        budget.release_live(rem_states);
        return Ok(acc);
    }

    let top_len = powers.last().expect("non-empty").1.len();
    budget.charge_transitions(top_len as u128)?;
    budget.reserve_live(top_len)?;
    let mut acc = powers.last().expect("non-empty").1.clone();
    let mut remaining = count - top_n;

    while remaining > 0 {
        let mut chosen_idx: Option<usize> = None;
        for (idx, &(chunk_n, ref chunk_dist)) in powers.iter().enumerate().rev() {
            if chunk_n <= remaining {
                let prod = (acc.len() as u128) * (chunk_dist.len() as u128);
                let sum_support = (acc.len() as u128) + (chunk_dist.len() as u128) - 1;
                if prod <= max_step_pairs && sum_support <= (MAX_EXACT_STATES as u128) {
                    chosen_idx = Some(idx);
                    break;
                }
            }
        }

        let Some(idx) = chosen_idx else {
            return Err(ExactAbort::TooLarge);
        };
        let next_acc = convolve(&acc, &powers[idx].1, budget)?;
        let old_len = acc.len();
        drop(acc);
        budget.release_live(old_len);
        acc = next_acc;
        remaining -= powers[idx].0;
    }

    let powers_states: usize = powers.iter().map(|(_, d)| d.len()).sum();
    drop(powers);
    budget.release_live(powers_states);

    Ok(acc)
}

fn multiply_distributions(
    a: &Distribution,
    b: &Distribution,
    budget: &mut ExactBudget,
) -> Result<Distribution, ExactAbort> {
    let pairs = (a.len() as u128) * (b.len() as u128);
    if pairs > (MAX_EXACT_STATES as u128) {
        return Err(ExactAbort::TooLarge);
    }

    let a_first = a.entries[0].0;
    let a_last = a.entries[a.len() - 1].0;
    let b_first = b.entries[0].0;
    let b_last = b.entries[b.len() - 1].0;
    let corners = [
        a_first
            .checked_mul(b_first)
            .ok_or(ExactAbort::Error(RollError::ArithmeticOverflow))?,
        a_first
            .checked_mul(b_last)
            .ok_or(ExactAbort::Error(RollError::ArithmeticOverflow))?,
        a_last
            .checked_mul(b_first)
            .ok_or(ExactAbort::Error(RollError::ArithmeticOverflow))?,
        a_last
            .checked_mul(b_last)
            .ok_or(ExactAbort::Error(RollError::ArithmeticOverflow))?,
    ];
    let min_prod = corners.iter().copied().min().unwrap_or(0);
    let max_prod = corners.iter().copied().max().unwrap_or(0);

    let mut acc = Accum::with_bounds(min_prod, max_prod, budget)?;
    let cost = if acc.is_sparse() {
        pairs.saturating_mul(SPARSE_TRANSITION_WEIGHT)
    } else {
        pairs
    };
    budget.charge_transitions(cost)?;

    for &(va, pa) in &a.entries {
        for &(vb, pb) in &b.entries {
            acc.add(va * vb, pa * pb, budget)?;
        }
    }
    acc.into_distribution(budget)
}

fn divide_distributions(
    a: &Distribution,
    b: &Distribution,
    budget: &mut ExactBudget,
) -> Result<Distribution, ExactAbort> {
    if b.is_reachable(0) {
        return Err(ExactAbort::Error(RollError::DivisionByZero));
    }

    // Check extremal numerator/denominator corners so deterministic `i64::MIN / -1` overflow
    // surfaces and bounded quotients can use `Accum::Dense`.
    let a_extremes = [a.entries[0].0, a.entries[a.len() - 1].0];
    let neg_end = b.entries.partition_point(|&(vb, _)| vb < 0);
    let mut b_extremes = Vec::with_capacity(4);
    if neg_end > 0 {
        b_extremes.push(b.entries[0].0);
        if neg_end > 1 {
            b_extremes.push(b.entries[neg_end - 1].0);
        }
    }
    if neg_end < b.entries.len() {
        b_extremes.push(b.entries[neg_end].0);
        if neg_end + 1 < b.entries.len() {
            b_extremes.push(b.entries[b.entries.len() - 1].0);
        }
    }

    let mut min_q = i64::MAX;
    let mut max_q = i64::MIN;
    for &va in &a_extremes {
        for &vb in &b_extremes {
            let q = checked_div_floor(va, vb).map_err(ExactAbort::Error)?;
            min_q = min_q.min(q);
            max_q = max_q.max(q);
        }
    }

    let pairs = (a.len() as u128) * (b.len() as u128);
    if pairs > (MAX_EXACT_STATES as u128) {
        return Err(ExactAbort::TooLarge);
    }

    let mut acc = Accum::with_bounds(min_q, max_q, budget)?;
    let cost = if acc.is_sparse() {
        pairs.saturating_mul(SPARSE_TRANSITION_WEIGHT)
    } else {
        pairs
    };
    budget.charge_transitions(cost)?;

    for &(va, pa) in &a.entries {
        for &(vb, pb) in &b.entries {
            let q = checked_div_floor(va, vb).map_err(ExactAbort::Error)?;
            acc.add(q, pa * pb, budget)?;
        }
    }
    acc.into_distribution(budget)
}

struct StreamDrawSource {
    rng: ChaCha12Rng,
    draws: u64,
}

impl DrawSource for StreamDrawSource {
    #[inline]
    fn next_u64_word(&mut self) -> Result<u64, RollError> {
        self.draws += 1;
        Ok(self.rng.next_u64())
    }
}

fn count_matching_range(lo: i64, hi: i64, cp: ComparePoint) -> u64 {
    if lo > hi {
        return 0;
    }
    match cp.op {
        CompareOp::Eq => u64::from(cp.value >= lo && cp.value <= hi),
        CompareOp::Gt => {
            let start = cp.value.saturating_add(1).max(lo);
            if start <= hi {
                (hi - start + 1) as u64
            } else {
                0
            }
        }
        CompareOp::Gte => {
            let start = cp.value.max(lo);
            if start <= hi {
                (hi - start + 1) as u64
            } else {
                0
            }
        }
        CompareOp::Lt => {
            let end = cp.value.saturating_sub(1).min(hi);
            if lo <= end { (end - lo + 1) as u64 } else { 0 }
        }
        CompareOp::Lte => {
            let end = cp.value.min(hi);
            if lo <= end { (end - lo + 1) as u64 } else { 0 }
        }
    }
}

#[inline]
fn count_matching_faces(sides: DiceSides, cp: ComparePoint) -> u64 {
    count_matching_range(sides.min_face(), sides.max_face(), cp)
}

/// Exact maximum `roll_single_die` invocations reachable by `expr` in `eval.rs` (excluding
/// Lemire 64-bit rejection retries). If this exceeds `MAX_TOTAL_DRAWS`, `eval.rs` has a
/// reachable `DrawBudgetExceeded` path that independent per-die convolution does not model.
pub(crate) fn expr_max_die_rolls(expr: &Expr) -> u64 {
    match expr {
        Expr::Number(_) => 0,
        Expr::UnaryNeg(inner) => expr_max_die_rolls(inner),
        Expr::Binary { left, right, .. } => {
            expr_max_die_rolls(left).saturating_add(expr_max_die_rolls(right))
        }
        Expr::Dice(spec) => group_max_die_rolls(spec),
    }
}

/// Maximum `roll_single_die` invocations of one evaluation of the dice group `spec`.
pub(crate) fn group_max_die_rolls(spec: &DiceSpec) -> u64 {
    let mut per_die: u64 = 1;
    for &cp in &spec.reroll_unlimited {
        if count_matching_faces(spec.sides, cp) > 0 {
            per_die = per_die.saturating_add(u64::from(MAX_REROLLS));
        }
    }
    for &cp in &spec.reroll_once {
        if count_matching_faces(spec.sides, cp) > 0 {
            per_die = per_die.saturating_add(1);
        }
    }
    if let Some(rule) = spec.explode {
        let raw_min = spec.sides.min_face();
        let raw_max = spec.sides.max_face();
        let (post_min, post_max) = match spec.clamp {
            Some(clamp) => (
                apply_clamp_value(raw_min, clamp),
                apply_clamp_value(raw_max, clamp),
            ),
            None => (raw_min, raw_max),
        };
        if count_matching_range(post_min, post_max, rule.threshold) > 0 {
            if count_matching_faces(spec.sides, rule.threshold) > 0 {
                per_die = per_die.saturating_add(u64::from(MAX_EXPLOSIONS));
            } else {
                per_die = per_die.saturating_add(1);
            }
        }
    }
    u64::from(spec.count.get()).saturating_mul(per_die)
}

/// Static per-sample Monte Carlo work and the RNG draws every sample is certain to make (`§5.3`).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
struct SampleCost {
    /// Work charged per sample on top of [`MC_WORK_PER_DRAW`] per draw actually taken.
    fixed: u64,
    /// Draws every evaluation takes whatever the faces (a lower bound on `source.draws` per sample).
    certain_draws: u64,
}

/// Number of distinct values a die in a keep/drop pool can hold, which bounds the depth of the
/// sort's partitioning (`eval.rs` sorts kept indices by value; equal values cost no extra levels).
fn pool_distinct_values(spec: &DiceSpec) -> u64 {
    let s = side_count(spec.sides) as u64;
    let (raw_min, raw_max) = (spec.sides.min_face(), spec.sides.max_face());
    let (lo, hi) = match spec.clamp {
        Some(c) => (apply_clamp_value(raw_min, c), apply_clamp_value(raw_max, c)),
        None => (raw_min, raw_max),
    };
    let clamped = (hi - lo) as u64 + 1;
    match spec.explode {
        None => clamped,
        Some(rule) if rule.variant == ExplosionVariant::Compound => {
            s.saturating_mul(u64::from(MAX_EXPLOSIONS) + 1)
        }
        Some(_) => clamped.max(s),
    }
}

/// Expected pool length after Stage 4 (`count` plus expected exploded children, capped).
fn expected_pool_len(spec: &DiceSpec) -> u64 {
    let base = u64::from(spec.count.get());
    match spec.explode {
        Some(rule) if rule.variant != ExplosionVariant::Compound => {
            let s = side_count(spec.sides) as u64;
            let m = count_matching_faces(spec.sides, rule.threshold);
            let max_len = base.saturating_mul(u64::from(MAX_EXPLOSIONS) + 1);
            if m >= s {
                max_len
            } else {
                base.saturating_add(base.saturating_mul(m) / (s - m))
                    .min(max_len)
            }
        }
        _ => base,
    }
}

/// Draws one die of `spec` takes in every evaluation: Stage 1, every `r` that matches every face
/// (exactly `MAX_REROLLS` draws), every `ro` that matches every face (one draw), and the explosion
/// draws forced when every post-clamp value (and every raw face) matches.
pub(crate) fn certain_draws_per_die(spec: &DiceSpec) -> u64 {
    let s = side_count(spec.sides) as u64;
    let mut draws: u64 = 1;
    for &cp in &spec.reroll_unlimited {
        if count_matching_faces(spec.sides, cp) == s {
            draws = draws.saturating_add(u64::from(MAX_REROLLS));
        }
    }
    for &cp in &spec.reroll_once {
        if count_matching_faces(spec.sides, cp) == s {
            draws = draws.saturating_add(1);
        }
    }
    if let Some(rule) = spec.explode {
        let (raw_min, raw_max) = (spec.sides.min_face(), spec.sides.max_face());
        let (lo, hi) = match spec.clamp {
            Some(c) => (apply_clamp_value(raw_min, c), apply_clamp_value(raw_max, c)),
            None => (raw_min, raw_max),
        };
        if count_matching_range(lo, hi, rule.threshold) == (hi - lo) as u64 + 1 {
            draws =
                draws.saturating_add(if count_matching_faces(spec.sides, rule.threshold) == s {
                    u64::from(MAX_EXPLOSIONS)
                } else {
                    1
                });
        }
    }
    draws
}

/// `n * 4 m (s - m) / s^2`: dice times the chance that one test of this compare point splits evenly
/// (`1` at `m = s / 2`, `0` when it matches every face or none).
fn unpredictable_tests(n: u64, s: u64, m: u64) -> u64 {
    n.saturating_mul(4)
        .saturating_mul(m)
        .saturating_mul(s - m.min(s))
        / s.saturating_mul(s).max(1)
}

fn dice_sample_cost(spec: &DiceSpec) -> SampleCost {
    let n = u64::from(spec.count.get());
    let s = side_count(spec.sides) as u64;
    let (cs_len, cf_len) = match &spec.mode {
        ResultMode::Pool { cs, cf } => (cs.len() as u64, cf.len() as u64),
        ResultMode::Sum { .. } => (0, 0),
    };
    let per_die = MC_WORK_PER_REROLL_SCAN
        .saturating_mul(spec.reroll_unlimited.len() as u64)
        .saturating_add(MC_WORK_PER_REROLL_ONCE_SCAN.saturating_mul(spec.reroll_once.len() as u64))
        .saturating_add(if spec.clamp.is_some() {
            MC_WORK_PER_CLAMPED_DIE
        } else {
            0
        })
        .saturating_add(if spec.explode.is_some() {
            MC_WORK_PER_EXPLODING_DIE
        } else {
            0
        });
    let pool_len = expected_pool_len(spec);
    let mut fixed = MC_WORK_PER_GROUP
        .saturating_add(n.saturating_mul(per_die))
        .saturating_add(MC_WORK_PER_CHILD.saturating_mul(pool_len.saturating_sub(n)));
    for &cp in spec.reroll_unlimited.iter().chain(&spec.reroll_once) {
        let m = count_matching_faces(spec.sides, cp);
        fixed = fixed.saturating_add(
            MC_WORK_PER_UNPREDICTABLE_REROLL.saturating_mul(unpredictable_tests(n, s, m)),
        );
    }
    if let Some(rule) = spec.explode {
        let m = count_matching_faces(spec.sides, rule.threshold);
        fixed = fixed.saturating_add(
            MC_WORK_PER_UNPREDICTABLE_TEST.saturating_mul(unpredictable_tests(n, s, m)),
        );
    }

    let distinct = pool_distinct_values(spec);
    let mut kept = pool_len;
    for (op_idx, &op) in spec.keep_drop.iter().enumerate() {
        let depth = u64::from(kept.min(distinct).max(2).ilog2());
        let steps = kept.saturating_mul(depth);
        let collected = if op_idx == 0 {
            MC_WORK_PER_COLLECTED_DIE
        } else {
            MC_WORK_PER_COLLECTED_DIE + MC_WORK_PER_RECOLLECTED_DIE
        };
        fixed = fixed
            .saturating_add(MC_WORK_PER_KEEP_OP)
            .saturating_add(if kept > 20 { MC_WORK_PER_LARGE_SORT } else { 0 })
            .saturating_add(collected.saturating_mul(pool_len))
            .saturating_add(MC_WORK_PER_SORT_STEP.saturating_mul(steps))
            .saturating_add(if distinct > 16 {
                MC_WORK_PER_WIDE_SORT_STEP.saturating_mul(steps)
            } else {
                0
            });
        kept = match op {
            KeepDropOp::KeepHighest(k) | KeepDropOp::KeepLowest(k) => kept.min(u64::from(k)),
            KeepDropOp::DropHighest(k) | KeepDropOp::DropLowest(k) => {
                kept.saturating_sub(u64::from(k))
            }
        };
        let mixed = 4_u64
            .saturating_mul(kept)
            .saturating_mul(pool_len - kept.min(pool_len))
            / pool_len.max(1);
        fixed = fixed.saturating_add(MC_WORK_PER_MIXED_DIE.saturating_mul(mixed));
    }
    fixed = fixed.saturating_add(
        MC_WORK_PER_POOL_TEST.saturating_mul(pool_len.saturating_mul(cs_len + cf_len)),
    );
    SampleCost {
        fixed,
        certain_draws: n.saturating_mul(certain_draws_per_die(spec)),
    }
}

/// Static Monte Carlo cost of one sample of `expr` (`§5.3`), summed over every AST node. Left
/// spines are walked iteratively; recursion follows right and unary operands only.
fn sample_cost(expr: &Expr) -> SampleCost {
    let mut total = SampleCost::default();
    let mut cur = expr;
    loop {
        total.fixed = total.fixed.saturating_add(MC_WORK_PER_NODE);
        match cur {
            Expr::Number(_) => break,
            Expr::Dice(spec) => {
                let c = dice_sample_cost(spec);
                total.fixed = total.fixed.saturating_add(c.fixed);
                total.certain_draws = total.certain_draws.saturating_add(c.certain_draws);
                break;
            }
            Expr::UnaryNeg(inner) => cur = inner,
            Expr::Binary { left, right, .. } => {
                let c = sample_cost(right);
                total.fixed = total.fixed.saturating_add(c.fixed);
                total.certain_draws = total.certain_draws.saturating_add(c.certain_draws);
                cur = left;
            }
        }
    }
    total
}

/// Deterministic Monte Carlo sampler under a work ceiling and a sample floor (`§5.3`).
///
/// After `completed` samples the charged work is
/// `MC_WORK_PER_DRAW * source.draws + completed * (MC_WORK_PER_SAMPLE + sample_cost(expr).fixed)`,
/// and sampling stops at the first sample boundary where it reaches `ceiling` (or at
/// [`DEFAULT_MONTE_CARLO_SAMPLES`]). An evaluation error on any sample is returned at once.
///
/// If fewer than `min_samples` samples fit, the result is
/// `Err(RollError::AnalysisTooExpensive { samples_affordable, min_samples })` with the exact count.
/// One shortcut: after the first sample, if the floor is out of reach even when every later sample
/// costs only its static work and certain draws (`lower_bound`), that is
/// `work + (min_samples - 2) * lower_bound >= ceiling`, sampling stops there, and
/// `samples_affordable` is the upper bound `1 + ceil((ceiling - work) / lower_bound)` (capped at
/// `min_samples - 1`). The first sample always runs, so an error every evaluation raises is still
/// returned as that error.
fn monte_carlo_fallback(
    expr: &Expr,
    ceiling: u64,
    min_samples: u32,
) -> Result<(Distribution, u32), RollError> {
    let mut source = StreamDrawSource {
        rng: ChaCha12Rng::from_seed(*MONTE_CARLO_DEFAULT_SEED),
        draws: 0,
    };
    let mut scratch = EvalScratch::new();
    let mut counts = BTreeMap::<i64, u32>::new();
    let cost = sample_cost(expr);
    let per_sample = MC_WORK_PER_SAMPLE.saturating_add(cost.fixed);
    let lower_bound = per_sample
        .saturating_add(MC_WORK_PER_DRAW.saturating_mul(cost.certain_draws))
        .max(1);
    let min_samples = min_samples.clamp(1, DEFAULT_MONTE_CARLO_SAMPLES);
    let mut completed: u32 = 0;

    while completed < DEFAULT_MONTE_CARLO_SAMPLES {
        let total = evaluate_total_with_source(expr, &mut source, &mut scratch)?;
        *counts.entry(total).or_insert(0) += 1;
        completed += 1;

        let work = MC_WORK_PER_DRAW
            .saturating_mul(source.draws)
            .saturating_add(u64::from(completed).saturating_mul(per_sample));
        if work >= ceiling {
            break;
        }
        if completed == 1 && min_samples > 1 {
            // Every later sample costs at least `lower_bound`, so the floor is out of reach when
            // `work + (min_samples - 2) * lower_bound >= ceiling`.
            let still_needed = u64::from(min_samples - 2);
            if work.saturating_add(still_needed.saturating_mul(lower_bound)) >= ceiling {
                let upper = 1_u64.saturating_add((ceiling - work).div_ceil(lower_bound));
                return Err(RollError::AnalysisTooExpensive {
                    samples_affordable: upper.min(u64::from(min_samples - 1)) as u32,
                    min_samples,
                });
            }
        }
    }

    if completed < min_samples {
        return Err(RollError::AnalysisTooExpensive {
            samples_affordable: completed,
            min_samples,
        });
    }
    let denom = f64::from(completed);
    let mut entries: Vec<(i64, f64)> = counts
        .into_iter()
        .map(|(v, c)| (v, canon_f64(f64::from(c) / denom)))
        .collect();
    normalize_if_singleton(&mut entries);
    Ok((Distribution { entries }, completed))
}

/// Estimates the distribution of `expr` via `samples` trials on the continuous
/// `ChaCha12Rng::from_seed(*MONTE_CARLO_DEFAULT_SEED)` stream (`§5.3`).
///
/// Any evaluation error on a trial (including [`RollError::DrawBudgetExceeded`],
/// [`RollError::DivisionByZero`], or [`RollError::ArithmeticOverflow`]) aborts immediately
/// on that sample and is surfaced directly to the caller without retrying remaining samples.
pub fn monte_carlo_distribution(expr: &Expr, samples: u32) -> Result<Distribution, RollError> {
    let mut source = StreamDrawSource {
        rng: ChaCha12Rng::from_seed(*MONTE_CARLO_DEFAULT_SEED),
        draws: 0,
    };
    let mut scratch = EvalScratch::new();
    let mut counts = BTreeMap::<i64, u32>::new();

    for _ in 0..samples {
        let total = evaluate_total_with_source(expr, &mut source, &mut scratch)?;
        *counts.entry(total).or_insert(0) += 1;
    }

    let denom = f64::from(samples);
    let mut entries: Vec<(i64, f64)> = counts
        .into_iter()
        .map(|(v, c)| (v, canon_f64(f64::from(c) / denom)))
        .collect();
    normalize_if_singleton(&mut entries);
    Ok(Distribution { entries })
}

// ─── §9.3 Black-box prefix-tape brute-force oracle over `eval.rs` ────────────

/// Computes a deterministic 64-bit Lemire witness word `w` for `(span, k)` (`0 <= k < span.get()`)
/// such that `DrawSource::sample_lemire_u64(span)` returns `k` in a single word with zero retries.
pub fn lemire_witness_word(span: NonZeroU64, k: u64) -> u64 {
    assert!(k < span.get(), "offset k must be < span");
    let s = u128::from(span.get());
    let num = ((u128::from(k) + 1) << 64) - 1;
    (num / s) as u64
}

struct OracleTapeSource<'a> {
    words: &'a [u64],
    cursor: usize,
    last_span: Option<NonZeroU64>,
    exhausted_span: Option<NonZeroU64>,
}

impl DrawSource for OracleTapeSource<'_> {
    #[inline]
    fn on_sample_span(&mut self, span: NonZeroU64) {
        self.last_span = Some(span);
    }

    fn next_u64_word(&mut self) -> Result<u64, RollError> {
        if let Some(&word) = self.words.get(self.cursor) {
            self.cursor += 1;
            Ok(word)
        } else {
            self.exhausted_span = self.last_span;
            Err(RollError::ReceiptInvalid(
                ReceiptVerifyError::DrawTapeUnderflow {
                    needed_at_index: self.cursor,
                },
            ))
        }
    }
}

/// Brute-force prefix-tape oracle (`§9.3`) driving the real `eval::evaluate_with_source`
/// over uniform face branches (`0..span`) via Lemire witness words, with zero knowledge
/// of modifier stages.
///
/// Branches terminate into `tail_mass` only when `tape.len() >= max_draws` or
/// `branch_prob < min_branch_prob` (`0.0` explores the entire finite/capped execution tree).
pub fn run_prefix_tape_oracle(
    expr: &Expr,
    max_draws: usize,
    min_branch_prob: f64,
) -> Result<PrefixOracleResult, RollError> {
    struct State {
        outcomes: BTreeMap<i64, f64>,
        tail_mass: f64,
        leaves: usize,
        tape: Vec<u64>,
    }

    fn walk(
        expr: &Expr,
        prob: f64,
        max_draws: usize,
        min_branch_prob: f64,
        st: &mut State,
    ) -> Result<(), RollError> {
        let requested_span = {
            let mut src = OracleTapeSource {
                words: &st.tape,
                cursor: 0,
                last_span: None,
                exhausted_span: None,
            };
            match evaluate_with_source(expr, &mut src) {
                Ok(outcome) => {
                    assert_eq!(
                        src.cursor,
                        st.tape.len(),
                        "prefix-tape leaf must consume exact prefix"
                    );
                    *st.outcomes.entry(outcome.total).or_insert(0.0) += prob;
                    st.leaves += 1;
                    return Ok(());
                }
                Err(RollError::ReceiptInvalid(ReceiptVerifyError::DrawTapeUnderflow {
                    ..
                })) => src.exhausted_span.expect("span recorded on underflow"),
                Err(real_err) => return Err(real_err),
            }
        };

        if st.tape.len() >= max_draws || (min_branch_prob > 0.0 && prob < min_branch_prob) {
            st.tail_mass += prob;
            return Ok(());
        }

        let s = requested_span.get();
        let step_prob = prob / (s as f64);
        for k in 0..s {
            let word = lemire_witness_word(requested_span, k);
            st.tape.push(word);
            walk(expr, step_prob, max_draws, min_branch_prob, st)?;
            st.tape.pop();
        }
        Ok(())
    }

    let mut st = State {
        outcomes: BTreeMap::new(),
        tail_mass: 0.0,
        leaves: 0,
        tape: Vec::new(),
    };
    walk(expr, 1.0, max_draws, min_branch_prob, &mut st)?;

    Ok(PrefixOracleResult {
        distribution: Distribution {
            entries: st
                .outcomes
                .into_iter()
                .map(|(k, p)| (k, canon_f64(p)))
                .collect(),
        },
        tail_mass: canon_f64(st.tail_mass),
        leaves: st.leaves,
    })
}

#[cfg(test)]
mod tests {
    use alloc::boxed::Box;
    use alloc::vec::Vec;
    use core::num::NonZeroU32;
    use rand_chacha::ChaCha12Rng;
    use rand_core::{Rng, SeedableRng};

    use crate::ast::{
        BinaryOp, ClampBounds, CompareOp, ComparePoint, DiceSides, DiceSpec, ExplosionRule,
        ExplosionVariant, Expr, KeepDropOp, ResultMode, SortOrder,
    };
    use crate::error::RollError;
    use crate::eval::{EvalScratch, evaluate_total_with_source, evaluate_with_source};
    use crate::parser::parse;
    use crate::rng::{DrawSource, RollRng};

    /// Recording `DrawSource` beginning with adversarial Lemire rejection-retry boundary words
    /// (`0`, `1`, `u64::MAX`, `u64::MAX - 1`, `0x8000_0000_0000_0000`, ...) followed by a
    /// deterministic `ChaCha12Rng` stream so every retry branch in `sample_lemire_u64` is exercised.
    struct AdversarialRetrySource {
        prefix: &'static [u64],
        cursor: usize,
        fallback: ChaCha12Rng,
        draws: Vec<u64>,
    }

    impl AdversarialRetrySource {
        fn new(prefix: &'static [u64], seed: [u8; 32]) -> Self {
            Self {
                prefix,
                cursor: 0,
                fallback: ChaCha12Rng::from_seed(seed),
                draws: Vec::new(),
            }
        }
    }

    impl DrawSource for AdversarialRetrySource {
        fn next_u64_word(&mut self) -> Result<u64, RollError> {
            let word = if let Some(&w) = self.prefix.get(self.cursor) {
                self.cursor += 1;
                w
            } else {
                self.fallback.next_u64()
            };
            self.draws.push(word);
            Ok(word)
        }
    }

    fn gen_random_compare_point(rng: &mut ChaCha12Rng, lo: i64, hi: i64) -> ComparePoint {
        let op = match rng.next_u32() % 5 {
            0 => CompareOp::Eq,
            1 => CompareOp::Gt,
            2 => CompareOp::Gte,
            3 => CompareOp::Lt,
            _ => CompareOp::Lte,
        };
        let span = (hi - lo + 1) as u64;
        let value = lo + ((rng.next_u64() % span) as i64);
        ComparePoint { op, value }
    }

    fn gen_random_dice_spec(rng: &mut ChaCha12Rng) -> DiceSpec {
        let count = NonZeroU32::new(1 + (rng.next_u32() % 6)).expect("non-zero");
        let sides = match rng.next_u32() % 5 {
            0 => DiceSides::Fate,
            1 => DiceSides::Percentile,
            _ => {
                let s = 1 + (rng.next_u32() % 20);
                DiceSides::Standard(NonZeroU32::new(s).expect("non-zero"))
            }
        };
        let (lo, hi) = (sides.min_face() - 1, sides.max_face() + 1);

        let r_len = (rng.next_u32() % 3) as usize;
        let reroll_unlimited = (0..r_len)
            .map(|_| gen_random_compare_point(rng, lo, hi))
            .collect();

        let ro_len = (rng.next_u32() % 3) as usize;
        let reroll_once = (0..ro_len)
            .map(|_| gen_random_compare_point(rng, lo, hi))
            .collect();

        let clamp = match rng.next_u32() % 4 {
            0 => None,
            1 => Some(ClampBounds {
                min: Some(lo + ((rng.next_u32() % 6) as i64)),
                max: None,
            }),
            2 => Some(ClampBounds {
                min: None,
                max: Some(hi - ((rng.next_u32() % 6) as i64)),
            }),
            _ => {
                let a = lo + ((rng.next_u32() % 6) as i64);
                let b = a + ((rng.next_u32() % 6) as i64);
                Some(ClampBounds {
                    min: Some(a),
                    max: Some(b),
                })
            }
        };

        let explode = if sides == DiceSides::Fate || (rng.next_u32() & 1) == 0 {
            None
        } else {
            let variant = match rng.next_u32() % 3 {
                0 => ExplosionVariant::Standard,
                1 => ExplosionVariant::Compound,
                _ => ExplosionVariant::Penetrate,
            };
            let threshold = gen_random_compare_point(rng, 1, sides.max_face() + 1);
            Some(ExplosionRule { variant, threshold })
        };

        let kd_len = (rng.next_u32() % 3) as usize;
        let keep_drop = (0..kd_len)
            .map(|_| {
                let k = rng.next_u32() % 8;
                match rng.next_u32() % 4 {
                    0 => KeepDropOp::KeepHighest(k),
                    1 => KeepDropOp::KeepLowest(k),
                    2 => KeepDropOp::DropHighest(k),
                    _ => KeepDropOp::DropLowest(k),
                }
            })
            .collect();

        let mode = if (rng.next_u32() & 1) == 0 {
            ResultMode::Sum {
                crit_success_max: (rng.next_u32() & 1) != 0,
                crit_failure_min: (rng.next_u32() & 2) != 0,
            }
        } else {
            let cs_len = 1 + (rng.next_u32() % 2) as usize;
            let cf_len = (rng.next_u32() % 2) as usize;
            ResultMode::Pool {
                cs: (0..cs_len)
                    .map(|_| gen_random_compare_point(rng, lo, hi))
                    .collect(),
                cf: (0..cf_len)
                    .map(|_| gen_random_compare_point(rng, lo, hi))
                    .collect(),
            }
        };

        let sort = match rng.next_u32() % 3 {
            0 => None,
            1 => Some(SortOrder::Asc),
            _ => Some(SortOrder::Desc),
        };

        DiceSpec {
            count,
            sides,
            reroll_unlimited,
            reroll_once,
            clamp,
            explode,
            keep_drop,
            mode,
            sort,
        }
    }

    fn gen_random_expr(rng: &mut ChaCha12Rng, depth: u32) -> Expr {
        if depth == 0 {
            return if (rng.next_u32() & 3) == 0 {
                let v = (rng.next_u64() % 41) as i64 - 20;
                Expr::Number(v)
            } else {
                Expr::Dice(gen_random_dice_spec(rng))
            };
        }
        match rng.next_u32() % 6 {
            0 => Expr::UnaryNeg(Box::new(gen_random_expr(rng, depth - 1))),
            1..=4 => {
                let op = match rng.next_u32() % 4 {
                    0 => BinaryOp::Add,
                    1 => BinaryOp::Sub,
                    2 => BinaryOp::Mul,
                    _ => BinaryOp::DivFloor,
                };
                Expr::Binary {
                    op,
                    left: Box::new(gen_random_expr(rng, depth - 1)),
                    right: Box::new(gen_random_expr(rng, depth - 1)),
                }
            }
            _ => Expr::Dice(gen_random_dice_spec(rng)),
        }
    }

    #[test]
    fn evaluate_total_with_source_matches_evaluate_with_source_on_totals_errors_and_draws() {
        const CURATED: &[&str] = &[
            "0",
            "42",
            "-9223372036854775808",
            "-(-9223372036854775808)",
            "1d1",
            "1d6",
            "3d20",
            "2d%",
            "4dF",
            "-(2d6-7)",
            "1d6r=7",
            "3d4r<2",
            "2d6r=1r=2",
            "1d6r>=1",
            "2dFr=-1",
            "2d6ro=1",
            "2d6ro<=2ro=3",
            "3dFro<0",
            "2d6min2",
            "2d6max5",
            "4d8min3max6",
            "2dFmin0max1",
            "1d4max3!",
            "1d4max3!>=3",
            "1d6min7!>=7",
            "2d6!",
            "2d6!!",
            "2d6!p",
            "1d6!>=1",
            "1d6!!>=1",
            "1d6!p>=1",
            "1d1!p=1",
            "2d6min6!p>=5",
            "4d6kh3",
            "4d6kl1",
            "4d6dh1",
            "4d6dl1",
            "5d6dl1dh1kh2",
            "4d6kh0",
            "6d2dl2kh2",
            "4d6!kh3",
            "4d6!!kh3",
            "4d6!pkh3",
            "4d6sa",
            "4d6kh3sd",
            "5d10cs>=8cf<=1",
            "5d10cs>=5cf<=6",
            "5d10cs>8cf<3",
            "4d6!cs>=5cf<=1",
            "4d6!pcs>=5cf<=1",
            "4d6!!kh2cs>=6cf<=2",
            "3d4r=1dh1cs>=3cf<=1",
            "2d20cscf",
            "3dFcscf",
            "(2d6-8)/3",
            "(2d6-8)/-3",
            "(2d3ro=1-4)*(1dF)+(5d2kh3)/2",
            // Short-circuiting runtime errors (verify `right` consumes zero draws when `left` fails):
            "1d6/0+3d6",
            "1d6/(1d2-1)+3d6",
            "(-9223372036854775808)/-1+2d6",
            "(1d2+9223372036854775806)+3d6",
            "(1d2+9223372036854775805)*2+3d6",
            "1d2!!>=1+9223372036854775800",
        ];

        const RETRY_PREFIX: &[u64] = &[
            0,
            1,
            u64::MAX,
            u64::MAX - 1,
            u64::MAX - 2,
            0x8000_0000_0000_0000,
            0xFFFF_FFFF_FFFF_FFFE,
            123_456_789,
            0,
            0,
            u64::MAX,
        ];

        // Reuse one `EvalScratch` across the entire differential suite to stress buffer clearing.
        let mut shared_scratch = EvalScratch::new();
        let mut total_runs = 0usize;
        let mut error_runs = 0usize;

        for (expr_idx, &expr_str) in CURATED.iter().enumerate() {
            let expr = parse(expr_str).expect("valid curated expression");

            for seed_idx in 0..128u64 {
                let mut seed = [0u8; 32];
                seed[..8].copy_from_slice(&(expr_idx as u64).to_le_bytes());
                seed[8..16].copy_from_slice(&seed_idx.to_le_bytes());

                let mut rng_full = RollRng::from_raw_seed(seed);
                let mut rng_total = RollRng::from_raw_seed(seed);

                let full_res = evaluate_with_source(&expr, &mut rng_full).map(|o| o.total);
                let total_res =
                    evaluate_total_with_source(&expr, &mut rng_total, &mut shared_scratch);

                assert_eq!(
                    total_res, full_res,
                    "result mismatch on '{expr_str}' seed={seed_idx}"
                );
                assert_eq!(
                    rng_total.draws(),
                    rng_full.draws(),
                    "draw sequence mismatch on '{expr_str}' seed={seed_idx}"
                );
                if total_res.is_err() {
                    error_runs += 1;
                }
                total_runs += 1;
            }

            // Adversarial Lemire rejection-retry tape check:
            let retry_seed = [expr_idx as u8; 32];
            let mut src_full = AdversarialRetrySource::new(RETRY_PREFIX, retry_seed);
            let mut src_total = AdversarialRetrySource::new(RETRY_PREFIX, retry_seed);
            let full_retry = evaluate_with_source(&expr, &mut src_full).map(|o| o.total);
            let total_retry =
                evaluate_total_with_source(&expr, &mut src_total, &mut shared_scratch);
            assert_eq!(
                total_retry, full_retry,
                "retry-tape result mismatch on '{expr_str}'"
            );
            assert_eq!(
                src_total.draws, src_full.draws,
                "retry-tape draws mismatch on '{expr_str}'"
            );
            if total_retry.is_err() {
                error_runs += 1;
            }
            total_runs += 1;
        }

        // Randomly generated multi-stage ASTs × deterministic seeds:
        let mut ast_gen = ChaCha12Rng::from_seed(*b"roll.v3.diff_test.ast_generator!");
        for ast_idx in 0..250u64 {
            let expr = gen_random_expr(&mut ast_gen, 2);
            for seed_idx in 0..64u64 {
                let mut seed = [0xA5u8; 32];
                seed[..8].copy_from_slice(&ast_idx.to_le_bytes());
                seed[8..16].copy_from_slice(&seed_idx.to_le_bytes());

                let mut rng_full = RollRng::from_raw_seed(seed);
                let mut rng_total = RollRng::from_raw_seed(seed);

                let full_res = evaluate_with_source(&expr, &mut rng_full).map(|o| o.total);
                let total_res =
                    evaluate_total_with_source(&expr, &mut rng_total, &mut shared_scratch);

                assert_eq!(
                    total_res,
                    full_res,
                    "random AST #{ast_idx} ({}) mismatch on seed {seed_idx}",
                    expr.to_canonical_string()
                );
                assert_eq!(
                    rng_total.draws(),
                    rng_full.draws(),
                    "random AST #{ast_idx} ({}) draw mismatch on seed {seed_idx}",
                    expr.to_canonical_string()
                );
                if total_res.is_err() {
                    error_runs += 1;
                }
                total_runs += 1;
            }
        }

        assert_eq!(total_runs, CURATED.len() * 129 + 250 * 64);
        assert!(
            error_runs > 500,
            "expected error paths exercised, got {error_runs}"
        );
    }

    /// The overflow-tolerant exact pass (the `§5.4` rounds) against the engine: on generated
    /// expressions with overflow-prone constants and divisions, its support is exactly the set of
    /// values some execution of `eval.rs` returns without an error (found by walking every tape of
    /// single-word faces).
    #[test]
    fn tolerant_exact_support_is_the_engines_success_set() {
        use super::{
            ExactBudget, MAX_EXACT_STATES, OracleTapeSource, lemire_witness_word, try_exact,
        };
        use crate::error::ReceiptVerifyError;
        use alloc::collections::BTreeSet;
        use alloc::format;
        use alloc::string::String;

        /// Every success value, or `None` past `max_leaves` executions.
        fn successes(expr: &Expr, max_leaves: usize) -> Option<BTreeSet<i64>> {
            fn walk(
                expr: &Expr,
                tape: &mut Vec<u64>,
                out: &mut BTreeSet<i64>,
                leaves: &mut usize,
            ) -> bool {
                let mut src = OracleTapeSource {
                    words: tape,
                    cursor: 0,
                    last_span: None,
                    exhausted_span: None,
                };
                let span = match evaluate_with_source(expr, &mut src) {
                    Ok(o) => {
                        out.insert(o.total);
                        *leaves += 1;
                        return true;
                    }
                    Err(RollError::ReceiptInvalid(ReceiptVerifyError::DrawTapeUnderflow {
                        ..
                    })) => src.exhausted_span.expect("span recorded"),
                    Err(_) => {
                        *leaves += 1;
                        return true;
                    }
                };
                for k in 0..span.get() {
                    if *leaves > 4_096 {
                        return false;
                    }
                    tape.push(lemire_witness_word(span, k));
                    let ok = walk(expr, tape, out, leaves);
                    tape.pop();
                    if !ok {
                        return false;
                    }
                }
                true
            }
            let mut out = BTreeSet::new();
            let mut leaves = 0;
            (walk(expr, &mut Vec::new(), &mut out, &mut leaves) && leaves <= max_leaves)
                .then_some(out)
        }

        struct Lcg(u64);
        impl Lcg {
            fn next(&mut self, n: u64) -> u64 {
                self.0 = self
                    .0
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                (self.0 >> 33) % n
            }
        }
        const LEAVES: [&str; 10] = [
            "1d4",
            "(1d4-2)",
            "(1d3-1)",
            "4611686018427387904",
            "9223372036854775807",
            "3037000500",
            "(-9223372036854775807-1)",
            "(1d2*4611686018427387904)",
            "2",
            "(1d6-3)",
        ];
        fn term(r: &mut Lcg, depth: u32) -> String {
            if depth == 0 || r.next(3) == 0 {
                return String::from(LEAVES[r.next(LEAVES.len() as u64) as usize]);
            }
            match r.next(5) {
                0 => format!("-({})", term(r, depth - 1)),
                k => format!(
                    "({}{}{})",
                    term(r, depth - 1),
                    ["+", "-", "*", "/"][(k - 1) as usize],
                    term(r, depth - 1)
                ),
            }
        }
        let mut rng = Lcg(20_261_114);
        let (mut compared, mut with_errors, mut memo_hits) = (0, 0, 0);
        for _ in 0..1_500 {
            let src = term(&mut rng, 4);
            let Ok(expr) = parse(&src) else { continue };
            let Some(want) = successes(&expr, 4_096) else {
                continue;
            };
            let mut budget = ExactBudget::tolerant_with_cap(MAX_EXACT_STATES);
            let Ok((dist, _)) = try_exact(&expr, &mut budget, None, None) else {
                continue;
            };
            let got: BTreeSet<i64> = dist.entries().iter().map(|&(v, _)| v).collect();
            assert_eq!(got, want, "{src}");
            // The existence check the rounds use for an undecided operand agrees.
            let mut memo = super::RoundMemo::new(&expr);
            let mut budget = ExactBudget::tolerant_with_cap(MAX_EXACT_STATES);
            let (stand_in, _) =
                super::ExactRounds::evaluate(&expr, super::Want::Succeeds, &mut budget, &mut memo)
                    .unwrap();
            assert_eq!(stand_in.is_empty(), want.is_empty(), "{src}: succeeds");
            // With the left operand's support in the memo (a memo hit, as in the rounds), the
            // support and the existence check are unchanged.
            if let Expr::Binary { left, .. } = &expr {
                let mut b = ExactBudget::tolerant_with_cap(MAX_EXACT_STATES);
                if let Ok((l, _)) = try_exact(left, &mut b, None, None) {
                    let mut memo = super::RoundMemo::new(&expr);
                    let c = memo.class(left);
                    memo.dists.insert(c, l);
                    let mut b = ExactBudget::tolerant_with_cap(MAX_EXACT_STATES);
                    let (d, _) = try_exact(&expr, &mut b, None, Some(&memo)).unwrap();
                    let again: BTreeSet<i64> = d.entries().iter().map(|&(v, _)| v).collect();
                    assert_eq!(again, want, "{src}: memo hit");
                    let mut b = ExactBudget::tolerant_with_cap(MAX_EXACT_STATES);
                    let (si, _) = super::ExactRounds::evaluate(
                        &expr,
                        super::Want::Succeeds,
                        &mut b,
                        &mut memo,
                    )
                    .unwrap();
                    assert_eq!(si.is_empty(), want.is_empty(), "{src}: succeeds, memo hit");
                    memo_hits += 1;
                }
            }
            compared += 1;
            if super::exact_phase(&expr).is_err() {
                with_errors += 1;
            }
        }
        assert!(
            compared > 800 && with_errors > 200 && memo_hits > 300,
            "{compared} {with_errors} {memo_hits}"
        );
        // A pair whose every result overflows on one side (the cast guard in
        // `tolerant_pairwise`), and an operand that never succeeds.
        let big = super::Distribution {
            entries: alloc::vec![(i64::MAX - 1, 0.5), (i64::MAX, 0.5)],
        };
        let small = super::Distribution {
            entries: alloc::vec![(2, 0.5), (3, 0.5)],
        };
        for op in [BinaryOp::Add, BinaryOp::Mul] {
            let mut b = ExactBudget::tolerant_with_cap(MAX_EXACT_STATES);
            let d = super::tolerant_pairwise(op, &big, &small, &mut b).unwrap();
            assert!(d.is_empty(), "{op:?}");
            assert_eq!(b.transitions, 0, "{op:?}: nothing charged");
        }
        let never = parse("(9223372036854775807+1d2)*1d4").unwrap();
        let mut b = ExactBudget::tolerant_with_cap(MAX_EXACT_STATES);
        let (si, _) = super::ExactRounds::evaluate(
            &never,
            super::Want::Succeeds,
            &mut b,
            &mut super::RoundMemo::new(&never),
        )
        .unwrap();
        assert!(si.is_empty());
    }
}
