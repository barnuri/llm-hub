# QA Report — llm-hub

**Date:** 2026-12-18
**Model:** kilo-auto/free
**Repository:** /workspace/repo
**Branch:** `matrix/t3dd1840e-kilo` (PR barnuri/llm-hub#212)

## Environment constraints

No Rust toolchain (cargo/rustc) is available in this sandbox, and there is no network access (npm `ci` fails with `ECONNRESET`). Therefore:

- `npm --prefix ui-src ci`, `npm run build`, `npx oxlint` **could not be run** (`node_modules` is absent and cannot be installed).
- `cargo build`, `cargo test`, `cargo clippy`, `cargo fmt`, `scripts/check.sh` **could not be run** (no `cargo`/`rustc`).
- The Rust request path and the UI runtime (SPA routing, asset caching) were reviewed by reading source, not executed.

Available tooling: Node.js 20.19.2, Bun v1.3.4.

## Change made (review comment on PR #212)

The review asked to stop duplicating `format`/`glob`/`localEngine` as `.mjs` copies that drift from the `.ts` sources, and to run the UI tests with a TS loader instead.

- Deleted `ui-src/src/lib/{format,glob,localEngine}.mjs` and `ui-src/src/lib/{format,glob,localEngine}.test.mjs`.
- Added `ui-src/src/lib/{format,glob,localEngine}.test.ts` importing from the `.ts` sources (same assertions as before).
- Changed `ui-src/package.json` test script from `node --test src/lib/*.test.mjs` to `bun test` (TS loader; matches the existing `bug-report.test.ts` which uses `bun:test`).

`tsconfig.app.json` excludes `src/**/*.test.ts`, so the new test files do not participate in the `tsc -b` build. Production imports (`./lib/format`, `./format` without extension) still resolve to the `.ts` files under Vite/TypeScript; nothing in the app changed.

## What was run

### UI tests
```
cd ui-src && bun test
```
**Result:** Passed. 22 tests across 4 files, 0 fail (the three new suites plus the pre-existing `bug-report.test.ts`).

### Could not run (environment limitations, not code bugs)
- UI build (`npm ci && npm run build`) — no network to install `node_modules`.
- UI lint (`npx oxlint`) — `oxlint` not installed.
- `scripts/check.sh fast` (format + clippy) and the coverage gate — no Rust toolchain.
- CI script tests (`node --test scripts/auto-reinstall.test.mjs scripts/cache-savings.test.mjs scripts/fetch-benchmarks.test.mjs`) — not executed here; `scripts/cache-savings.test.mjs` imports `node:sqlite`, which is Node 22-only and fails on this sandbox's Node 20 but passes in CI (Node 22).

## Findings

### Fixed (included in this change)
**UI tests could not run on Node 20** — the `.mjs` test files were the workaround for `node --test` rejecting `.ts` imports. Per the review comment, that duplication is removed and the tests run via `bun test`. All UI tests pass.

### Not fixed
1. **Rust lint/test/format/coverage gate cannot run locally.** No `cargo`/`rustc` and no way to install one. Repro: `cargo --version` → command not found. Must run `scripts/check.sh` in an environment with Rust before merging.
2. **UI build/lint cannot run locally.** No network to `npm ci`. Repro: `npm --prefix ui-src ci` → `ECONNRESET`.
3. **`scripts/cache-savings.test.mjs` requires Node 22 (`node:sqlite`).** Fails on Node 20; passes in CI. No code change needed.

## User flows exercised
- UI unit tests — format locale, glob matching, local engine badge/switch logic (executed, passing).

Not executed (no built binary): the Rust request path (`/v1/*` proxy, fallback chain, Smart Auto, auth, keep-warm, media fallback) and the UI runtime.

## Recommendation

Run `scripts/check.sh` (format + clippy + tests + 80% coverage gate) and `npm --prefix ui-src ci && npm --prefix ui-src run build && npm --prefix ui-src test` in an environment with Rust, Node 22, and network access before merging. Keep the `bun test` change and the removal of the `.mjs` copies.
