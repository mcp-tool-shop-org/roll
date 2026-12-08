# Contributing to roll

Thank you for contributing to `mcp-tool-shop-org/roll` (`@mcptoolshop/roll` + Rust `roll-core` / `roll-cli`).

## Development Setup

### TypeScript / Node.js (`>= 22`)

1. Install dependencies from the committed lockfile:

   ```bash
   npm ci
   ```

2. Build, typecheck, and run the test suite (including `fast-check` property-based fuzz tests):

   ```bash
   npm run verify
   ```

3. Run dependency and architecture checks:

   ```bash
   npm audit --audit-level=high
   npm audit --audit-level=high --prefix site
   npx --yes @dogfood-lab/atlas@1.28.0 check
   ```

### Rust (`roll-core` & `roll-cli`)

1. Format, lint, and run tests (including property-based and fuzz-corpus regression tests):

   ```bash
   cargo fmt --all -- --check
   cargo clippy --workspace --all-targets --locked -- -D warnings
   cargo test --workspace --locked
   ```

2. Verify `no_std + alloc` and WASI targets:

   ```bash
   cargo check -p roll-core --no-default-features --target wasm32-unknown-unknown --locked
   ```

3. Check conformance fixtures for drift:

   ```bash
   cargo run -p roll-cli --locked -- fixtures --out fixtures/conformance/v3/
   ```

### Fuzzing

- TypeScript property-based fuzzing uses `fast-check` under `tests/`.
- Rust `cargo-fuzz` targets live under `fuzz/` (`fuzz/Cargo.toml` and `fuzz/fuzz_targets/`), paired with deterministic corpus/property tests in `crates/roll-core/tests/`.

## Pull Request Guidelines

- Keep changes focused and ensure `npm run verify`, `cargo clippy --workspace --all-targets --locked -- -D warnings`, and `cargo test --workspace --locked` pass with zero warnings or failures.
- Do not include personal names, local home paths, tokens, or secrets in code, tests, or fixtures.
- Update `atlas/` via `npx --yes @dogfood-lab/atlas@1.28.0 map` if module boundaries change.
- Report security vulnerabilities privately per [SECURITY.md](SECURITY.md) rather than opening a public issue.
