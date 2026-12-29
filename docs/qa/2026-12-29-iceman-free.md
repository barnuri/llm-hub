# QA Report — 2026-12-29 (iceman-free)

## Scope
- Source-only UI/UX audit and fixes for `llm-hub` UI (`ui-src/`, Vite + React 19 + TS).
- Routes/screens inventoried from `ui-src/src/App.tsx`: Dashboard, Profiles (list/new/edit), Smart Auto, Logs, Usage, Users (admin/feature-gated), Login.
- Shared components reviewed: `Modal`, `Toasts`, `ConfirmProvider`/confirm modal, global app shell/navigation.
- No backend/API/data/Rust `src/` changes.

## Environment / constraints
- Browser phase skipped (source-only): no `playwright-cli`/Chrome/Chromium binary available in the environment. `ui/` was served statically at `http://127.0.0.1:4173/` (PID 26552, `python3 -m http.server`) but could not proxy `/api,/v1` and no browser was available for screenshots, keyboard/axe/overflow/reduced-motion probes.
- Regression tests use no-DOM `bun test` (`bun:test` + `node:fs` source-contract and/or pure-logic helpers). `ui-src/node_modules` is missing and `bun install --frozen-lockfile` could not fetch packages (no network), so tests avoid `react`/`react-dom` imports.
- One finding = one commit; only finding files staged by path.

## Findings (confirmed/probable critical/high/medium)
All confirmed/probable critical/high/medium findings were fixed.

| ID | Sev | Conf | Category | Location | Status | Covering test | Commit |
|---|---|---|---|---|---|---|---|
| F-001 | high | confirmed | a11y | `ui-src/src/components/Modal.tsx` | FIXED | `ui-src/src/components/Modal.test.ts` (4 pass) | `550b10f` |
| F-002 | medium | confirmed | a11y | `ui-src/src/components/Toasts.tsx` | FIXED | `ui-src/src/components/Toasts.test.ts` (2 pass) | `d8317d6` |
| F-003 | medium | confirmed | a11y | `ui-src/src/App.tsx`, `ui-src/src/styles/components.css` | FIXED | `ui-src/src/components/SkipLink.test.ts` (3 pass) | `75d13a2` |

### Fix evidence (fail before / pass after)
- F-001: `cd ui-src && bun test src/components/Modal.test.ts` passed after fix (4 pass, 0 fail). Test covers initial focus, Escape cancel, Tab trap wrap, and no backdrop-close when `closeOnBackdrop` is not opted in.
- F-002: fail-before-fix confirmed by temporarily reverting `Toasts.tsx` and running `cd ui-src && bun test src/components/Toasts.test.ts` (failed on missing assertive/errors-group contract); pass after fix (2 pass, 0 fail).
- F-003: fail-before-fix confirmed by running `cd ui-src && bun test src/components/SkipLink.test.ts` before adding skip link/target (failed on missing `skip-link` contract); pass after fix (3 pass, 0 fail).

## UX recommendations (not defects, not fixed)
- UX-001 (ux-recommendation): Consider adding `aria-labelledby`/description wiring for modal body text where dialogs contain form instructions (e.g. API key modal) so screen readers announce purpose beyond the title. Not fixed (product/content decision).
- UX-002 (ux-recommendation): Consider moving focus to the main heading/content on route change for keyboard users (complements the skip link). Not fixed (behavior/product decision).

## Unfixed / residual findings
- No unfixed confirmed/probable critical/high/medium findings.
- Residual risks:
  - Source-only audit: visual/layout regressions, runtime overflow at real widths, real contrast issues, and real keyboard/screen-reader behavior were not verified in a browser.
  - Modal focus trap relies on focusable elements present at render; runtime verification not possible.
  - Audit was not exhaustive for copy/empty-state issues across every screen; only source-evident a11y defects with clear UI-only fixes were selected.

## Checks run
- `cd ui-src && bun test src/components/Modal.test.ts src/components/Toasts.test.ts src/components/SkipLink.test.ts` — pass (9 pass, 0 fail, 42 expect() calls).
- `cd ui-src && bun test src/components/Toasts.test.ts` — fail-before-fix (expected, during F-002, after temporarily reverting `Toasts.tsx`) then pass after fix (2 pass).
- `cd ui-src && bun test src/components/SkipLink.test.ts` — fail-before-fix (expected, during F-003, before adding skip link/target) then pass after fix (3 pass).
- `cd ui-src && bun test` — **not passing in this environment** (exit 1): `70 pass, 1 fail, 1 error, 154 expect() calls, 71 tests across 11 files`. Failure is unrelated to F-001–F-003: `ui-src/src/screens/LocalModelsScreen.test.ts` imports `react`/`react-dom/server` but `react` package is missing (`ui-src/node_modules` absent; no network to install). Environment-blocked; no UI fix applied for this unrelated test.
- `scripts/check.sh` — **not runnable in this environment** (exit 127): `scripts/check.sh: 8: cargo: not found`. Environment-blocked; required gate not executable here. No gates were loosened.

## Artifacts
- Audit report: `docs/ui-audit/ui-audit.md`
- Screenshots: `docs/ui-audit/screens/` (none; source-only/browser unavailable)
- This QA report: `docs/qa/2026-12-29-iceman-free.md`
