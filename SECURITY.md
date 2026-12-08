# Security Policy

## Supported Versions

Security fixes target the current release line of `@mcptoolshop/roll` (`roll-core` and `roll-cli` remain `3.0.0-dev` unpublished workspace crates).

| Version | Supported |
|---------|-----------|
| 2.1.x   | Yes       |
| < 2.1   | No        |

## Reporting a Vulnerability

If you discover a security vulnerability in `roll`, please report it privately:

1. **Do not** open a public issue.
2. Report privately via [GitHub Security Advisories](https://github.com/mcp-tool-shop-org/roll/security/advisories/new) or by email at **64996768+mcp-tool-shop@users.noreply.github.com**.
3. Include a description of the vulnerability, steps to reproduce, affected version(s), and potential impact.

### Response Timeline

| Action | Target |
|--------|--------|
| Acknowledge & triage report | 48 hours |
| Initial assessment & severity classification | 7 days |
| Target fix release (critical issues expedited) | 30 days |
| Coordinated public disclosure | Within 90 days (or upon fix release) |

### Disclosure Policy

- Please allow up to 90 days for a coordinated fix and advisory before public disclosure.
- Reporters are credited in the changelog/advisory unless anonymity is requested.
- We will not pursue legal action against good-faith security researchers.

## Security Boundaries & Input Controls

- **Zero runtime dependencies** in `@mcptoolshop/roll` and `forbid(unsafe_code)` across `roll-core` and `roll-cli`.
- **No network or telemetry**: dice parsing, rolling, probability analysis, and table evaluation run purely in memory (`--loot` reads one local JSON file, stripping terminal control characters before display).
- **Cryptographic RNG**: unseeded rolls use `crypto.randomInt` (TS) and `ChaCha12Rng` / Lemire range sampling (Rust).
- **Resource caps**: expressions are bounded at parse time (`MAX_EXPRESSION_LENGTH`, `MAX_DICE_COUNT`, `MAX_DIE_SIDES` in TS; `MAX_EXPRESSION_BYTES`, `MAX_DICE_PER_GROUP`, `MAX_DIE_SIDES`, `MAX_NESTING_DEPTH`, `MAX_TOTAL_DRAWS` in Rust), and exact probability analysis falls back to bounded Monte Carlo before exceeding state/work limits.
- **HTTP bridge**: binds loopback by default with body size and request timeouts; internal errors are logged server-side and never sent over the wire.
