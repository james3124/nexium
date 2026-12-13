# Nexium Handoff — Remaining Work

Snapshot date: 2026-12-13. Base release commit: `6675ccc` (v0.8.6).
This checkpoint commit includes the large uncommitted batch described below.
The untracked session transcript `2026-11-11-074850-proceed-to-phase-5.txt` is
intentionally not part of the repo — delete or ignore it.

## Build / test constraints (important on this device)

- Memory is tight (~4 GB). Always cap parallel Rust jobs:
  `CARGO_BUILD_JOBS=2 cargo test -j 2 ...` (use `-j 1` when targeted suites fail to
  progress). Do **not** run `cargo test` (full workspace) in one shot on-device;
  run targeted suites, then let GitHub CI run the full suite.
- Sub-agents may run `cargo fmt`, `cargo check`, and targeted `cargo test`.
  Only the parent/operator runs `cargo build`.
- Edition is 2024: format with `cargo fmt --all` (plain `rustfmt` defaults to an
  older edition and rejects let-chains).

## Implemented in this checkpoint (targeted agent tests passed; integrated full run pending)

CSS/layout/painting:
- `box-shadow` (parse/cascade/paint, inset/outset/spread/blur approximation),
  paint-time `rotate()` for box subtrees, grid column flow + sparse/dense placement,
  computed-style `box-shadow` + rotate-aware transform matrix, floats/clear,
  `table-layout: fixed`, flex column wrapping (earlier batches).
- SVG: affine transforms (rotate/matrix/skew, rad/grad/turn), rect rx/ry,
  percentage geometry, `gradientTransform`/`patternTransform`, `<use>`
  (incl. external + nested), `<image>` (preloaded/`data:`/http via pipeline),
  `<clipPath>`, filters (`feFlood/feColorMatrix/feGaussianBlur/feOffset/
  feComposite/feMerge`, limited `feImage`), masks.
- Canvas2D: bezier/quadratic curves, `ellipse`, `roundRect`, `arcTo`, `clip()`,
  `getImageData`/`putImageData`, `createPattern`, shadows.
- Video: `<poster>` collection + fitted painting (no decoding).
- Web fonts: `@font-face` parsing, fetch/decode, per-render registry,
  family/weight/style selection (targeted suite 9/9; regression run in flight
  at snapshot time).

JavaScript/Web APIs:
- `Element.matches()`/`closest()`, import-map `scopes` + dynamic maps (first map only),
  `document.readyState` lifecycle + `readystatechange`, real History stack with
  `popstate`/`hashchange` and reactive `location`, module/fetch CORS+MIME+preflight
  (`no-cors` opaque), worker `fetch`/`importScripts`, nested workers (depth cap 3),
  WebSocket binary/blob + subprotocols + bounded outbound queue, storage quotas
  (`storage_quota_bytes`, UTF-16×2 accounting, 0 disables), NodeList collections,
  expanded `CSSStyleDeclaration`, `FormData` multipart, layout-backed
  Intersection/Resize observers + dynamic scroll publishing, async task-based
  `fetch` with true abort and binary `arrayBuffer()`/`blob()` bodies, async XHR,
  hard wall-clock watchdog (budget+grace, dead-session semantics; wedged threads
  are abandoned, documented).

Browser/storage:
- IndexedDB: transaction mode/scope enforcement, abort rollback, deferred
  persistence to commit, zero-request completion; cross-runtime freshness
  (fingerprint + 3-way merge); process-local `versionchange` blocking with a
  connection registry; full structured-clone codec (legacy JSON files readable).
- Session-storage autosave (profile crash recovery), per-`Tab` interaction-state
  persistence (focus/`focus-visible`/selection/pending navigation), bookmarks API
  (profile + in-memory fallback, REST+MCP), downloads queue (see in-flight note).

Vision/repo/API:
- Vision: layout text-run index, visual elements, heuristic locator, pluggable
  `ElementLocator`/`OcrBackend` traits, bounded glyph OCR with touching-glyph
  splitting, `vision_act` with verification, screenshot diff `filtered_ratio` +
  `ignore_rects`/`ignore_focused` + fixed `success_hint`.
- Repository tools: `repo_open/tree/list/read/search/navigate/history` over GitHub
  REST/raw (`github`) and browser-UI (`browser`) backends; `RepoRef` parsing/caps/ETag.
- CDP from scratch (groundwork): single registry in `src/api/cdp_registry.rs`
  (71 commands = 41 implemented/advertised, 25 stub dispatch-only, 5 unsupported
  `-32601`); `/json/protocol` + `Schema.getDomains` generated from it.
  **Registry tests still need a parent cargo run** (lib compiled in later checks;
  exact commands in `docs/V8_CDP_PLAN.md`).
- V8 scaffolding only: optional `v8` package pin (130.0.7, alias `rusty_v8`),
  `examples/v8_spike.rs` (not yet built/run), unwired `engine.rs` model,
  `javascript_engine`/`javascript_heap_limit_mb` config (default `"boa"`).

Docs: `STATUS.md`, `ROADMAP.md`, `PROTOCOLS.md`, `README.md`, `REPOSITORIES.md`
reconciled with the above; plans in `docs/VISION_PLAN.md`,
`docs/REPO_NAVIGATION_PLAN.md`, `docs/V8_CDP_PLAN.md`.

## In flight at snapshot time (check for later commits/reports before redoing)

- Named grid lines/areas agent — implementation present, validation running.
- Downloads queue agent — implementation present, targeted tests running.
- Observer scroll follow-ups — targeted suite passed 6/6; regression suites running.
- Web fonts — targeted suite passed; rendering/video/SVG regressions running.
- Worker CORS agent — just launched; no test file existed at snapshot time.
- Parent integration still owed for the whole batch (below).

## Remaining gaps (do these next, in this order)

1. **Integrate and verify this checkpoint first.**
   `cargo fmt --all` → `cargo check -j 2 --lib` → parent `cargo build -j 2`
   → targeted suites already named in each slice report → chunked full-suite runs
   (e.g. 4 batches of test targets) → fix fallout. Confirm CI on GitHub is green;
   CI (`.github/workflows/test.yml`) runs fmt + build + all tests + doc tests.
2. **CDP verification + Phase 4/5** (`docs/V8_CDP_PLAN.md`): run
   `cargo test -j 1 --test gap_cdp_registry_tests` and `webdriver_tests cdp`;
   then real flattened sessions (`Target.attachToTarget {flatten:true}` routing),
   real Runtime object IDs (`obj-<n>` registry replacing the `node-<id>` shim),
   `Runtime.getProperties/releaseObject`, execution-context/exception events,
   then Page/DOM/Input/Network domain fidelity. Keep advertised == implemented.
3. **V8 spike build/run** (parent only, memory permitting):
   `CARGO_BUILD_JOBS=1 cargo check -j 1 --features v8 --example v8_spike`, then run it.
   Verify prebuilt availability for aarch64-Linux and all release targets; any
   target without a prebuilt stays on Boa. Then Phase 1 wiring (`pub mod engine;`
   after the current `mod.rs` owners finish) and Phase 2 minimal backend.
4. **CSS/layout/painting leftovers:** transitions/animations (stateless virtual-time
   overlay first, session transitions later); subgrid; full stacking contexts
   (`z-index: auto` vs `0`, paint order + hit-testing together); pseudo-elements
   beyond `::before/::after` + block-level generated content; advanced table
   auto-layout; elliptical radii + rounded clipping + split `overflow-x/y` +
   `clip-path`; fuller `getComputedStyle`; finish `rotate()` (root/inline,
   layout/hit rects, ordered transforms + origin, AA, large-buffer fallback);
   form-control glyphs/selected/password masking; SVG filters stylesheet props,
   pattern-space details, nested `<svg>` viewports; Canvas `setTransform` patterns.
5. **JavaScript/Web APIs leftovers:** worker CORS (in flight); module-worker bare
   specifiers via import maps; fetch streaming bodies/progress (buffered only now);
   history browser-tab sync (`Tab.history` reconciliation, stack-bottom escape,
   `location.reload()`); `document.onpopstate/onhashchange` property handlers;
   nested-worker module test + `onmessageerror`; XSS-safe `readystatechange`
   cancelable flag/window conflation; multi-import-map semantics decision;
   pre-script layout seeding for observers + reactive `window.scroll*` already
   done (verify), fixed/sticky observer drift.
6. **Browser/storage leftovers:** storage eviction/LRU + real usage reporting
   (`navigator.storage`, CDP `Storage.getUsageAndQuota`); per-origin
   session-storage partitioning; whole-snapshot autosave cost (debounce);
   permissions API (`navigator.permissions.query`, setters, CDP grantPermissions);
   downloads `<a download>` status verification if the agent reports it incomplete;
   IDB cross-process coordination (registry is process-local).
7. **Interaction/accessibility/vision leftovers:** IME composition; on-disk
   interaction-state in `SessionTab`; thread-local focus in screenshot renders;
   scrollbars/scrollports/scroll chaining/smooth scrolling + element scroll APIs;
   incremental repaint/composited layers (Document revision + caches);
   accessibility conformance (bounds/relations/text leaves, role validation,
   recursive labelledby/describedby, value min/max/now, more states,
   fieldset-disabled, unified focusability); external iframe `src` preload/paint
   + JS frame realms; command-backed then hosted locator/OCR backends;
   diff freeze/reduced-motion support.
8. **Other tracked areas:** OAuth server; HTTP/2 TLS termination; fuller
   WebDriver/CDP subsets; sandbox process isolation; Web Platform Tests corpus;
   HTTP/3; zstd; `ForwardProxy`; auth challenges; declarative interception.

## Immediate next commands (parent)

```bash
cargo fmt --all -- --check
CARGO_BUILD_JOBS=2 cargo check -j 2 --lib
CARGO_BUILD_JOBS=2 cargo build -j 2
CARGO_BUILD_JOBS=1 cargo test -j 1 --test gap_cdp_registry_tests
CARGO_BUILD_JOBS=1 cargo test -j 1 --features v8 --example v8_spike   # after deps settle
```
