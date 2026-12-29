browser phase skipped: no playwright-cli/Chrome/Chromium binary available in sandbox (`which playwright-cli` empty; no `*chrome*` browser binaries found in `/usr/bin`/`/usr/share`); `ui/` was served statically with `python3 -m http.server` on `http://127.0.0.1:4173/` (PID 26552) but static serving cannot proxy `/api,/v1` and no browser was available for screenshots, keyboard, axe, overflow, or reduced-motion probes. Audit was performed source-only against `ui-src/`.

# UI audit — llm-hub (`ui-src/`)

## Audit metadata
- Date: 2026-12-29
- Auditor: iceman-free (coding agent, unattended)
- App area: llm-hub web UI (`ui-src/`, Vite + React 19 + TypeScript). Routes/shell inventoried from `ui-src/src/App.tsx`: topbar nav, upstreams sidebar, main content, subtabs, and screens (Overview/Usage, Stats, KeepWarm, Availability, Rankings, LocalModels, Notifications, Auto, SmartAuto, Insights, Sessions/SessionDetail, Profiles, Keys, Extensions, Update, Setup, Models/ModelExclusions, Errors) plus restart/API-key modals and toasts.
- URL or build: source audit of `ui-src/`; built `ui/index.html` served statically at `http://127.0.0.1:4173/` for reachability only (no API proxy, no browser).
- Commit or version: `bb0e3ea1c8e8392a67aa899d7f567a27d80c75a6` (`master`, working tree dirty only with unrelated untracked `agent-spec/` during audit; no product code changes before fixes).
- Design reference: none provided (no Figma link). Comparison against Figma not performed.
- Viewports: not runtime-verified (browser phase skipped). Responsive risk reviewed from source/CSS only.
- Themes: not runtime-verified (browser phase skipped). Theme tokens/CSS reviewed from source only.

## Scope
- Screens covered (source): App shell (topbar, side nav, content, subtabs), modal dialogs (restart confirm, API key), toast notifications, KeepWarm kill-confirm modal usage; route inventory from `ui-src/src/App.tsx`.
- Flows covered (source): open restart modal, force-restart toggle, open API key modal, toast emission, keyboard/focus handling in modal/toast/skip navigation.
- Out of scope: backend API/data/`src/` Rust behavior, runtime visual screenshots, axe runtime scan, live keyboard/overflow probes, flows requiring real upstream/API state, copy/content strategy beyond observed a11y/UX impact.

## Method
- Source inspection: `rg` + ranged `read` of `ui-src/src/App.tsx`, `ui-src/src/components/Modal.tsx`, `ui-src/src/components/Toasts.tsx`, `ui-src/src/screens/KeepWarmPage.tsx`, `ui-src/src/styles/base.css`, `ui-src/src/styles/components.css`, `ui-src/index.html`, `ui-src/src/index.css`, `ui-src/package.json`, and existing tests.
- Existing UI test/tooling check: `ui-src/package.json` uses `bun test`; `ui-src/node_modules` absent; `bun` available but no DOM (`document`/`window` undefined); existing component test pattern uses `bun:test` + `react-dom/server` `renderToStaticMarkup`.
- No browser/Playwright/Chrome available; no runtime screenshots captured (see `screens/README.txt`).

## Unattended choices (recorded)
- Fix scope: "All confirmed critical and high (Recommended)" selected; medium findings also fixed per task.
- UX recommendations: listed, not fixed.
- No third-party skill installs.
- No backend/API/data or Rust contract changes.

## Summary
- Counts by severity: 0 critical, 1 high, 2 medium, 0 low (3 confirmed/probable findings total).
- Fix status counts: 3 FIXED (F-001, F-002, F-003). 0 UNCHANGED.
- Counts by confidence: 3 confirmed, 0 probable.
- Top 3 risks before fixes:
  1. Modal dialogs did not handle Escape, focus placement/trap, or focus restore, making keyboard/screen-reader dialog use unreliable and allowing focus to escape behind a modal.
  2. Error toasts were announced only via a polite live region, so failures could be missed by assistive technology.
  3. No skip link existed to bypass repeated topbar/sidebar navigation to main content.

## Checklist
- [ ] I covered the screens and flows named in Scope. (Source-only coverage; runtime flows not exercisable without browser/API proxy.)
- [ ] I ran the axe check and saved the result. (Skipped: no browser.)
- [x] I checked focus visibility, dialog keyboard behavior, reduced motion, and 200% zoom risk from source. (Runtime confirmation skipped.)
- [x] I attached evidence for every finding. (Source evidence attached; screenshots not possible in source-only mode.)
- [x] I separated confirmed/probable findings from UX recommendations.
- [x] I recorded fix status and covering tests for fixed findings (F-001, F-002, F-003 all fixed).

## Findings

### F-001 — Modal dialogs lack Escape/focus management
- Severity: high
- Confidence: confirmed
- Category: a11y
- Location: restart confirmation modal; API key modal; KeepWarm kill confirmation modal
- Evidence:
  - [ ] screenshot
  - [ ] axe
  - [x] note: Before fix, `ui-src/src/components/Modal.tsx` rendered `role="dialog"`/`aria-modal="true"` but had no Escape key handling, no focus trap, no initial focus, no focus restore, and no explicit backdrop-dismiss contract.
  - [x] note: `ui-src/src/App.tsx` uses `Modal` for restart confirm (`confirmRestart`/`forceRestart`, destructive) and API key entry (`askKey`). `ui-src/src/screens/KeepWarmPage.tsx` uses `Modal` for Keep Warm kill confirmation.
  - [x] note: Fix: `ui-src/src/components/Modal.tsx` now focuses first focusable (or dialog) on mount, restores previous focus on unmount, handles Escape as cancel (ignored while `busy`), traps Tab/Shift+Tab via `nextFocusIndex`, and uses opt-in backdrop close (`closeOnBackdrop`, default `false`) only on backdrop itself via `shouldCloseOnBackdrop`. Logic extracted to `ui-src/src/components/modalA11y.ts` for bun-testable regression coverage without react-dom.
- Steps to reproduce (source):
  1. Open the UI and trigger Restart or an action that requires an API key.
  2. Observe the modal opens.
  3. Press Tab/Shift+Tab/Escape: before fix there was no component-level Escape handler or focus trap/restore in `Modal.tsx`.
- Expected: A modal dialog moves focus into the dialog, traps Tab/Shift+Tab within it, closes on Escape (cancel action, not while busy), and restores focus to the trigger on close. Backdrop dismissal must not accidentally confirm destructive actions.
- Actual (before fix): The modal rendered visually but did not manage keyboard focus or Escape dismissal.
- Impact: Keyboard and screen-reader users may be unable to reliably dismiss or operate confirmation/auth dialogs; destructive confirmation was harder to navigate safely.
- Fix status: FIXED
- Covering test: `ui-src/src/components/Modal.test.ts` (focus-trap wrapping, backdrop opt-in contract, focusable selector contract, source contract for dialog semantics/Escape/Tab/focus restore/safe backdrop helper usage)
- Notes: Backdrop close remains opt-in (`false` default) so existing destructive confirms are unchanged.

### F-002 — Error toasts use polite live region
- Severity: medium
- Confidence: confirmed
- Category: a11y
- Location: global toast notifications
- Evidence:
  - [ ] screenshot
  - [ ] axe
  - [x] note: `ui-src/src/components/Toasts.tsx` rendered `<div className="toasts" aria-live="polite">` and styled errors only via `toast.error` class (`isError` prop); there was no assertive/alert announcement for error messages.
  - [x] note: `ui-src/src/App.tsx` emits both success and error toasts through the same `toast(message, isError)` path.
- Steps to reproduce (source):
  1. Trigger an action that emits an error toast (any `toast(..., true)` path).
  2. Inspect `Toasts.tsx`: before fix, error and non-error toasts shared one polite live region.
- Expected: Error notifications are announced promptly (assertive live region or `role="alert"`), while non-error status updates may remain polite.
- Actual (before fix): Error toasts were announced politely, same as non-error toasts.
- Impact: Screen-reader users may miss failures or hear them late, especially during active navigation.
- Fix status: FIXED
- Covering test: `ui-src/src/components/Toasts.test.ts` (separates error/non-error toasts via pure `partitionToasts` helper; source contract asserts assertive error group with `role="alert"` and polite notice group)
- Notes: Fail-before-fix confirmed by temporarily reverting `Toasts.tsx` to the pre-fix polite-only markup and running `cd ui-src && bun test src/components/Toasts.test.ts` (failed on missing assertive/errors-group contract); after restoring the fix the same test passed (2 pass, 0 fail). No backend/API/data changes.

### F-003 — No skip link to main content
- Severity: medium
- Confidence: confirmed
- Category: a11y
- Location: app shell / global navigation
- Evidence:
  - [ ] screenshot
  - [ ] axe
  - [x] note: `ui-src/src/App.tsx` renders topbar nav and sidebar before `<main className="content">` but contained no skip link and `main` had no id/tabindex target.
  - [x] note: `ui-src/index.html` contains only the root mount point; no skip link. A search for "skip" in `ui-src/src` only matched unrelated feature names before the fix.
- Steps to reproduce (source):
  1. Load the app and use keyboard Tab from page start.
  2. Focus moves through topbar controls and sidebar before reaching main content; there is no skip link target.
- Expected: A visible-on-focus skip link allows keyboard users to jump directly to main content.
- Actual: No skip link is present.
- Impact: Keyboard users must traverse repeated navigation on every page load/route change.
- Fix status: FIXED
- Covering test: `ui-src/src/components/SkipLink.test.ts` (`cd ui-src && bun test src/components/SkipLink.test.ts`). Fail-before-fix: failed (missing `className="skip-link"` / skip-link contract) before adding the skip link and `main-content` target. Pass-after: 3 pass, 0 fail.
- Notes: Added a visible-on-focus skip link (`href="#main-content"`, `className="skip-link"`) before the header and gave `<main id="main-content" tabIndex={-1}>` a focus target. Styles in `ui-src/src/styles/components.css` keep the link visually hidden until focused.

## UX recommendations (not defects)
- UX-001 — Consider adding `aria-labelledby`/description wiring for modal body text where the dialog contains form instructions (e.g. API key modal) so screen readers announce purpose beyond the title. Not fixed (UX recommendation).
- UX-002 — Consider persisting/reflecting active route focus after navigation for keyboard users (focus heading/main on route change) after the skip link lands. Not fixed (UX recommendation; needs product/behavior decision).

## Fix log
- F-001 (high, confirmed, a11y): FIXED in `550b10f` (`fix(ui): add modal focus management and escape handling (F-001)`). Added `modalA11y.ts` helpers and `Modal.test.ts` regression (`cd ui-src && bun test src/components/Modal.test.ts` pass).
- F-002 (medium, confirmed, a11y): FIXED in `d8317d6` (`fix(ui): announce error toasts assertively (F-002)`). Error toasts render in an assertive alert live region; non-error toasts remain polite. Added `toastsA11y.ts` and `Toasts.test.ts`. Fail-before-fix confirmed by temporarily reverting `Toasts.tsx` and running `cd ui-src && bun test src/components/Toasts.test.ts` (failed on missing assertive/errors-group contract); pass after fix (2 pass, 0 fail).
- F-003 (medium, confirmed, a11y): FIXED (pending commit in this session). Added visible-on-focus skip link and `main-content` focus target. Added `SkipLink.test.ts`. Fail-before-fix confirmed by running `cd ui-src && bun test src/components/SkipLink.test.ts` before the fix (failed on missing skip-link contract); pass after fix (3 pass, 0 fail).

## Residual risks
- No confirmed/probable critical/high/medium findings remain unfixed. UX-001 and UX-002 remain as recommendations for a person/product decision.
- Source-only audit may miss visual/layout regressions, overflow at runtime widths, real contrast issues, and runtime keyboard behavior in a real browser.
- Other screens were not exhaustively audited for all copy/empty-state issues; only source-evident a11y defects with clear fixes were selected.
- Modal focus trap relies on DOM focusable elements present at render; runtime verification with a real browser was not possible in this environment.
