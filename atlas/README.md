# roll: how it works

Mapped at 2026-12-08 from commit fd39785 by Atlas 1.28.0.

## What this is

9 parts, mostly TypeScript (59 files), Rust (27), CSS (2), Astro (1) and JavaScript (1). Work enters through 11 doors; the busiest is CI, which reaches 4 parts. It publishes to npm. It deploys a site to GitHub Pages. People run roll, roll-bridge and roll-mcp. People import @mcptoolshop/roll. fuzz_parse_eval, fuzz_receipt_verify and roll are commands built from crates/roll-cli and fuzz (nothing ships them).

## What changed since 2026-12-06 (a3af380)

- fuzz now imports roll-core.
- OpenSSF Scorecard (.github/workflows/scorecard.yml) is a new door. It starts on a `branch_protection_rule` event; on a schedule (`53 13 * * 3`), Wednesday at 13:53 UTC; or by hand. It runs no file this map can see.
- fuzz_parse_eval (fuzz/Cargo.toml) is a new command. It runs fuzz/fuzz_targets/fuzz_parse_eval.rs.
- fuzz_receipt_verify (fuzz/Cargo.toml) is a new command. It runs fuzz/fuzz_targets/fuzz_receipt_verify.rs.
- crates/roll-core/ is now also read by fuzz/Cargo.toml.
- fixtures/ is now also read by CONTRIBUTING.md.
- fixtures/conformance/v3/ is now also read by CONTRIBUTING.md.
- And 3 more new writers and readers of places.
- fuzz is a new part, drawn from `fuzz/**`.
- 8 files added and 17 changed content, across 6 parts.

## What comes in

1. **CI.** On a pull request; on a push touching 15 paths; or by hand. Runs crates/roll-cli/src/main.rs, src/bin.ts, crates/roll-cli/tests/ and 39 more; builds src/; checks crates/roll-cli/src/lib.rs and crates/roll-core/src/lib.rs.
2. **Release.** When a tag matching `v*` is pushed; or by hand. Runs tests/; builds src/.
3. **Deploy site to GitHub Pages.** On a push to main touching 2 paths; or by hand. Runs site/astro.config.mjs and site/src/.
4. **OpenSSF Scorecard.** On a `branch_protection_rule` event; on a schedule (`53 13 * * 3`), Wednesday at 13:53 UTC; or by hand. Runs no file this map can see.
5. **fuzz_parse_eval** (a command built from fuzz, which nothing ships). Runs fuzz/fuzz_targets/fuzz_parse_eval.rs.
6. **fuzz_receipt_verify** (a command built from fuzz, which nothing ships). Runs fuzz/fuzz_targets/fuzz_receipt_verify.rs.
7. **roll** (a command built from crates/roll-cli, which nothing ships, from crates/roll-cli/Cargo.toml). Runs crates/roll-cli/src/main.rs.
8. **@mcptoolshop/roll** (the package people import). Loads src/index.ts, src/bridge/handler.ts and src/tables/engine.ts.
9. **roll** (a command people run, from package.json). Runs src/bin.ts.
10. **roll-bridge** (a command people run). Runs src/bridge/server.ts.
11. **roll-mcp** (a command people run). Runs src/mcp/server.ts.

## What happens through CI

1. The workflow runs crates/roll-cli/src/main.rs and crates/roll-cli/tests/ in roll-cli, crates/roll-core/src/analyze.rs, crates/roll-core/src/support.rs and crates/roll-core/tests/ in roll-core, src/bin.ts in src, and tests/ in tests; it builds src/ in src; it checks crates/roll-cli/src/lib.rs in roll-cli and crates/roll-core/src/lib.rs in roll-core.
2. It uploads coverage to Codecov.

## Who reads the results

CI writes nothing this map can see.

## The other doors

**Release** runs tests/, builds src/, uploads dist-tarballs/* and files named at run time to the release, and publishes to npm and creates a GitHub release (on a run by hand, only with dry_run false).

**Deploy site to GitHub Pages** runs site/astro.config.mjs and site/src/, and deploys the site.

**OpenSSF Scorecard** runs no file this map can see and uploads a SARIF report to code scanning.

**fuzz_parse_eval** (a command built from fuzz, which nothing ships) runs fuzz/fuzz_targets/fuzz_parse_eval.rs and reaches roll-core.

**fuzz_receipt_verify** (a command built from fuzz, which nothing ships) runs fuzz/fuzz_targets/fuzz_receipt_verify.rs and reaches roll-core.

**roll** (a command built from crates/roll-cli, which nothing ships, from crates/roll-cli/Cargo.toml) runs crates/roll-cli/src/main.rs and reaches roll-core.

**@mcptoolshop/roll** (the package people import) loads src/index.ts, src/bridge/handler.ts and src/tables/engine.ts.

**roll** (a command people run, from package.json) runs src/bin.ts.

**roll-bridge** (a command people run) runs src/bridge/server.ts.

**roll-mcp** (a command people run) runs src/mcp/server.ts.

## What breaks what

- **roll-core** is imported by 2 parts (fuzz, roll-cli) and sits on the path of 4 doors.
- **src** is imported only from tests, by 1 part (tests), and sits on the path of 6 doors.
- **fuzz** is imported by no other part and sits on the path of 2 doors.
- **roll-cli** is imported by no other part and sits on the path of 2 doors.
- **tests** is imported by no other part and sits on the path of 2 doors.

## What tends to change together

- **crates/roll-core/src/ast.rs** and **crates/roll-core/src/error.rs** changed together in 6 of 6 commits, inside the roll-core part.
- **crates/roll-core/src/analyze.rs** and **crates/roll-core/tests/analyzer.rs** changed together in 7 of 8 commits, inside the roll-core part.
- **crates/roll-core/src/lib.rs** and **crates/roll-core/tests/properties.rs** changed together in 7 of 8 commits, inside the roll-core part.
- **src/bin.ts** and **src/mcp/server.ts** changed together in 7 of 8 commits, inside the src part.
- **crates/roll-core/src/ast.rs** and **crates/roll-core/tests/properties.rs** changed together in 6 of 7 commits, inside the roll-core part.

Confidence is low: fewer than 25 source files reach 10 revisions in the window.

Window: 180 days; a pair counts from 3 shared commits, since 0 source files reach 10 revisions; the floor rises to 10 when 25 do.

## What no test touches

- **fuzz** is imported by no test.

## Written but never read

No place this map can see is written, so none goes unread.

## Helpers that look duplicated

No two parts export a helper that looks alike.

## Generated, never hand-edited

Nothing in this repository writes to a tracked place this map can see.

## Hand-authored

People write .github/, the repository root and site/. Nothing in this repository writes to them. The data in fixtures/ is written by no code this map names.

## Where to start

.github/workflows/ci.yml → src/bin.ts → src/display/box.ts → src/display/color.ts

Read those in order to follow one pull request end to end.

Beside the path, src/bin.ts also calls src/loot/table.ts.

## What this map cannot see

- 3 writes and 2 reads go to a path their caller passes, not to this repository.
- 1 file belongs to no part: docs/spec/roll-3.0.md.
- Statistics confidence is low: fewer than 25 source files reach 10 revisions in the window.

Regenerate with `npx --yes @dogfood-lab/atlas map`.
