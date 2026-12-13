# NexiumX — Implementation Status

Updated: 2026-12-13

This document collects the implementation status, test coverage, known
limitations and licensing details. Product overview and usage live in
[README.md](../README.md); the phase-by-phase delivery checklist lives in
[ROADMAP.md](ROADMAP.md).

> Working-tree note (2026-12-13): a large batch of features below is
> implemented in the working tree and passed its targeted agent test suites.
> The parent integrated build/regression/docs pass is still pending, so
> claims for those items should be read as "implemented in the working
> tree", not yet as a completed integrated validation run. See "Testing".

## Status

**Phase 1 — Foundation** is implemented and tested:

- URL parsing and normalization (bare hosts default to HTTPS).
- Async HTTP/1.1 + HTTP/2 client over Rustls with connection pooling,
  redirects, timeouts, response size limits and buffered bodies.
- Character-set decoding: BOM, HTTP `charset`, `<meta charset>`, UTF-8 fallback
  (via `encoding_rs`, covering Windows-1252, GBK, Shift_JIS and others).
- HTML tokenizer and tree builder: tags, attributes, comments, doctypes, the
  full WHATWG named character reference table, RCDATA/RAWTEXT/script, implied
  elements, void elements, quirks-mode detection, table foster parenting,
  templates with detached content fragments, and SVG/MathML foreign content
  (namespaces, case restoration, self-closing tags, HTML integration points
  and breakout).
- Formatting-element reconstruction and the WHATWG adoption agency for
  misnested inline markup, including the outer/inner loops, bookmarks,
  clone/re-parent steps and scope-boundary-aware "in scope" checks.
- Arena-backed DOM with mutation APIs, text content, HTML serialization,
  `QuirksMode`, namespaces, template content, and a CSS selector engine: type,
  `#id`, `.class`, attribute operators with `i`/`s` flags, `html|`/`svg|`/
  `math|`/`*|` namespaces, all sibling combinators, `:first-child`,
  `:nth-child()`, `:not()`, `:root`, `:empty`, `:hover`, plus `::before`/
  `::after` generated-content matching.
- Networking: gzip/deflate/brotli decompression, a domain/path/secure/
  expiry-aware cookie jar with SameSite and public-suffix rules, a fresh-GET
  HTTP cache with `ETag`/`Last-Modified` revalidation, HTTP CONNECT and
  SOCKS5/SOCKS5H proxy support with `no_proxy` bypass lists, and
  request/response interception hooks.
- Non-HTML responses are handled correctly: text/JSON/XML documents become
  preformatted text instead of being parsed as HTML; binary payloads are not
  parsed.

**Phase 2 — CSS, layout and rendering** is implemented and tested:

- CSS tokenizer and parser: rules, declarations, `!important`, nested
  `@media` (width/height, orientation, aspect-ratio, color-scheme; `calc()`,
  `min()`, `max()`, `clamp()` and range syntax), `@supports`, `@import`
  (fetched and expanded in order), `@namespace`, comments, functions, URLs,
  custom properties, and `calc()` linear length expressions.
- Cascade and computed styles: UA + author + inline origins, specificity,
  source order, `!important`, inheritance, `var()` with fallbacks, the common
  color formats (named, hex, `rgb()`, `rgba()`, `hsl()`), and relative units
  (`em`, `rem`, `%`, `pt`, `vw`, `vh`, `vmin`, `vmax`, `calc()`).
- Shorthand expansion for `margin`, `padding`, `border*`, `inset`, `font`,
  `flex`, `gap`, `background`, `list-style`.
- Layout engine: block formatting with sibling and parent/child margin
  collapsing, inline formatting with word wrapping and CJK breaks, text
  measurement through fontdue, inline-block, multi-line flexbox (row,
  grow/shrink, gap, flex-wrap, justify-content, align-items, align-content),
  table layout (rows, cells, colspan, rowspan, cell stretching, border-spacing,
  collapsed borders, captions), relative/absolute/fixed positioning, percentage
  heights, min/max sizing, display:none, overflow clipping.
- Paint pipeline: backgrounds (repeat/position/size), border-radius, solid/
  dashed/dotted/double borders, `box-shadow` layers (outer and inset, painted
  in declaration order — working tree), text glyph rasterization (bundled
  DejaVu Sans/Serif/Mono with synthetic italics), underlines, list markers,
  replaced images, basic z-index ordering, alpha compositing and opacity.
- CSS transforms (working tree): `translate`/`scale` affect layout, paint and
  hit testing as before; `rotate()` now rasterises the element subtree into an
  offscreen buffer rotated about the box centre (nearest-neighbour blit), and
  computed style exposes a rotate-aware `transform` matrix plus `boxShadow`.
  Rotate is paint-time only: layout geometry and hit testing stay unrotated,
  the root box is never rotated, and a subtree whose offscreen buffer would
  exceed the paint cap (24M pixels) falls back to unrotated painting.
- Screenshots: full page, viewport and element crops; PNG, JPEG and lossless
  WebP output with tunable PNG compression/filter and JPEG quality; clip
  regions with output scale; fixed/sticky-aware scrolled viewport captures;
  resizing and pixel comparison; `--screenshot` CLI support.
- Author stylesheets: `<style>` blocks, `<link rel="stylesheet">` resources and
  `@import` chains are fetched and applied in document order.

**Phase 3 — JavaScript** is implemented and tested:

- Boa embeddable runtime with a host event loop (microtasks/promises, timers,
  `requestAnimationFrame`) and script loading during page load (inline and
  external `src`, document order, charset decoding, `javascript_enabled`).
- DOM bindings: `document.getElementById/querySelector/querySelectorAll`,
  `createElement`/`createTextNode`/`createComment`, attribute APIs,
  `textContent`, `innerHTML`, `outerHTML`, append/insert/remove, `children`,
  `childNodes`, parent/sibling traversal, `className`, `id`, form `value`,
  `checked`/`disabled`, `style` (camelCase accessors, `cssText`, `setProperty`)
  and `classList`.
- Events: `addEventListener`/`removeEventListener`, bubbling dispatch,
  `preventDefault`/`stopPropagation`, `click()` (checkbox toggling),
  `DOMContentLoaded` and `load`.
- Browser APIs: `console`, `window`/`document`, `navigator`, `location`,
  `screen`, `performance`, `history`, `alert`/`confirm`/`prompt`, `fetch`
  (with `Headers`/`Request`/`AbortController`, CORS + MIME checks, preflight
  for non-simple cross-origin requests, and `no-cors` opaque responses —
  working tree) + `Response` (`text()`/`json()`), a synchronous-style
  `XMLHttpRequest`, `URL`/`URLSearchParams`, `TextEncoder`/`TextDecoder`,
  `Blob`/`File`/`FormData` (with `Blob.arrayBuffer()`),
  `localStorage`/`sessionStorage` (bounded by the `storage_quota_bytes`
  config, UTF-16 code-unit × 2 accounting, `0` disables the quota — working
  tree), `atob`/`btoa`, `Element.matches`/`Element.closest` (working tree),
  `document.readyState` lifecycle with `readystatechange` (working tree),
  `MutationObserver` (childList, attributes, characterData, attributeFilter),
  and layout-backed `IntersectionObserver`/`ResizeObserver` (host publishes
  layout rects and scroll; regression rerun pending — working tree).
- Scripts can inject `<script>` elements and use `document.write`; ES modules
  support static imports/re-exports and dynamic `import()` across relative,
  absolute and external URLs, with one cached instance per module. Import
  maps support `scopes` (longest-prefix scope first) and dynamically added
  maps (only the first map in the document is read — working tree); module
  and `fetch` loads enforce CORS and JavaScript MIME types (working tree). Event
  listeners support capture and bubble phases,
  `stopPropagation`/`stopImmediatePropagation`, `once`, `passive`, `on*`
  handler properties and inline `on*` attributes; trusted host events report
  `isTrusted`.
- DOM mutations and inline style changes made by scripts are used by layout
  and rendering (screenshots reflect scripted pages).
- Console output and script errors are captured on the page
  (`page.console`, `page.script_errors`).

**Phase 4 — Browser functionality** is implemented and tested:

- Tabs with stable ids, switching, closing, active-tab tracking, and a
  per-tab session-storage map.
- History navigation (`navigate`, `back`, `forward`, `reload`) with index
  rollback when a load fails.
- Named persistent profiles under `data_dir/profiles/<name>` with
  preferences, per-origin local storage, cookie import/export, history
  (capped at 5000 entries), download/session/cache/IndexedDB directories.
- Persistent cookies restored into the HTTP client, a fresh-GET cache with
  metadata/body files and conditional revalidation, and IndexedDB databases
  persisted per origin with object stores, autoIncrement keys, indexes,
  cursors, key ranges and compound keys. Working tree adds IndexedDB
  transaction modes/scopes with abort and deferred persist, cross-runtime
  freshness merge (per-key 3-way delta replay onto newer on-disk state),
  process-local `versionchange` blocking (5b: blocked upgrade/delete opens
  fire `onversionchange`/`onblocked` and complete once blockers close), and
  a structured-clone codec for stored values shared with `structuredClone`
  and worker `postMessage` (legacy plain-JSON files remain readable).
- Session save/restore: tabs, per-tab histories, active index and session
  storage are serialized to JSON and reloaded. Profile browsers also autosave
  the session snapshot on a best-effort basis for crash recovery (working
  tree), and per-tab interaction state (focus, hover, selection, pending
  navigation) is captured/restored across Tab switches and API-driven session
  recreation (working tree).
- Bookmarks API (working tree): add/update/list/remove per browser, persisted
  for profile browsers with an in-memory fallback for non-profile browsers,
  exposed over REST (`/browser/bookmarks/*`) and MCP
  (`browser_bookmarks_add/list/remove`).
- Atomic filesystem writes (temp file + rename + fsync) behind exclusive
  `fs2` lock files.

**Phase 5 — Visual and interaction system** is implemented and tested:

- A persistent per-page JavaScript runtime keeps listeners, timers,
  observers and IndexedDB alive after load so host input reaches page code.
- `PageSession` viewport management: resizing with relayout, clamped
  `scroll_to`/`scroll_by`/`scroll_into_view`, and max-scroll reporting.
- Hit testing against layout border boxes in viewport coordinates; element
  detection with tag, id, classes, text, role/name, href, geometry,
  visibility, viewport intersection and clickability.
- Mouse interactions: hover/move, down/up, left/middle/right click,
  double-click and wheel (with preventDefault-aware scrolling). `Browser`
  convenience methods apply the same interactions and write the updated page,
  scroll state and storage back into the active tab.
- Keyboard interactions: focused input/textarea/contenteditable targets,
  keydown/keypress/keyup, text insertion, Backspace and modifier flags;
  Tab/Shift+Tab focus traversal, focus/blur and Input events fire as DOM
  events. Clicking a link or a submit button (and Enter in a text input)
  navigates the active tab, including GET/POST form submission via the
  page-load path.
- Hover tracks the hit element for `:hover` styling and dispatches trusted
  synthetic events; text selection over focused editable content is exposed.
  Focus, hover, selection and pending navigation persist on the tab across
  Tab switches (working tree; see Phase 4).
- Memory reporting: `GET /memory`, `/health.memory` and
  `browser_status.memory` expose process RSS/VSZ/threads and system memory.
- Memory behavior: font families load lazily (only the families a page uses),
  and freed allocator arenas are trimmed when sessions close on GNU targets.
- Screenshots: full page, scrolled viewport crops (fixed/sticky content is
  laid out at the scroll offset) and element crops, plus clip regions.
- Accessibility tree extraction with inferred roles, accessible names,
  values and checked/expanded/disabled states.
- Structured DOM snapshots (serialized HTML, visible text, counts,
  viewport and scroll state) suitable for JSON responses.
- Layout-grounded vision index: painted text runs with per-character viewport
  rectangles, visual elements with clickability/styling/raster signals, phrase
  lookup across inline fragments (including preserved space runs), and
  natural-language element ranking with explainable scores. `ElementLocator` is
  pluggable (`HeuristicLocator` default, `locator()` registry, `find_with`), and
  `element_at_point` resolves the deepest element rather than `html`/`body`.
- Opt-in raster OCR: `OcrBackend` with `NoOcr` (`none`, default) and bounded,
  template-based `GlyphOcr` (`glyph`) for clean painted text from canvas/`<img>`.
- Before/after verification: pixel-difference ratio and changed regions, plus
  semantic text diffs, exposed through the `vision_*` REST/MCP surface. The
  composite `vision_act` tool chains describe → locate → disambiguate → scroll
  → act → verify in one call and refuses ambiguous or stale targets. Working
  tree adds filtered comparison (`filtered_ratio` excluding `ignore_rects`
  and, with `ignore_focused`, focused-element pixels) and derives
  `success_hint` from the filtered pixel count.

**Phase 6 — AI integration** is implemented and tested:

- Axum REST control plane implementing every documented `/browser/*`
  endpoint (create/close/status, navigation, click/type/press/scroll/hover,
  screenshot/snapshot/extract/evaluate, tabs, session save/restore, network,
  console) with `{ "ok": true, "data": ... }` and structured errors.
- WebSocket `/ws` transport for commands plus real-time session, navigation,
  loading, console, network, screenshot and interaction events, filtered to
  the authenticated agent's own sessions.
- Native MCP JSON-RPC server (`nexium --mcp` over stdio, Streamable HTTP at
  `POST /mcp` + `GET /mcp` SSE stream + `DELETE /mcp`, or the legacy SSE
  transport at `GET /mcp/sse` + `POST /mcp/message`) exposing the documented
  `browser_*` tools (the original 19 plus, in the working tree,
  `browser_bookmarks_add/list/remove` and
  `browser_downloads_add/list/remove/clear`), seven `vision_*` tools (and
  the `snapshot` alias) and the `repo_*` tools, with descriptions, JSON
  schemas, structured content and tool-level error reporting.
- Seven vision REST routes (`POST /browser/vision/{snapshot,analyze,extract-text,
  find-element,click-target,act,compare}`) sharing payloads with the MCP tools:
  text finding, description-based element localization, coordinate clicks with
  optional execution/verification, describe-act-verify, and before/after
  comparison. `ocr_backend` and `locator` are per-request options on the
  relevant tools; unknown values return a 400.
- Multiple isolated agent sessions selected with `X-Nexium-Session`; ownership
  is enforced against `X-Nexium-Agent`, and persistent profile names cannot be
  shared across agents.
- Bearer-token authentication (`api_token` / `--api-token`) plus a token
  registry with per-agent tokens, rotation and revocation
  (`/v1/admin/tokens*`); unauthenticated servers refuse to bind beyond loopback.
- Per-agent rate limiting for REST and WebSocket commands with structured
  `429` errors, and a bounded audit log (`GET /v1/audit`).
- Native automation protocols: a W3C WebDriver subset (`/status`, `/session`
  create/delete, url/title/source/screenshot, CSS element find/click/text/
  attributes/rect/state, clear/submit, execute, history, window/cookies),
  WebDriver BiDi over `WS /session` (session, browsingContext, script,
  navigation/network/log events), and a CDP subset (`/json/version|list|new|
  close|activate|protocol`, `/devtools/page/{id}` and `/devtools/browser`
  WebSockets; Browser, Target, Page, Runtime, DOM, Input, Network, Storage,
  Emulation, Log, Console, Performance, Security domains). Working tree adds
  a single-source CDP registry (71 dispatched commands: 41 implemented and
  advertised, 25 stub dispatch-only, 5 unsupported returning `-32601`) from
  which `/json/protocol` and `Schema.getDomains` are generated — advertised
  therefore means implemented; cargo verification of the registry build is
  still pending, so integrated validation remains outstanding.
- Loopback-origin CORS (including private-network preflight) and RFC 9728
  OAuth protected-resource metadata for browser-based MCP clients.
- `nexium --api` starts the HTTP control plane (default `127.0.0.1:9222`).

**Phase 7 — Modern web compatibility** is implemented as a tested subset:

- CSS Grid: explicit/implicit rows and columns, numeric `repeat()`,
  `repeat(auto-fit/auto-fill, minmax(...))`, `fr`/length/auto tracks,
  row/column spans, line placement, auto-placement (working tree adds column
  flow with sparse and dense packing), gaps, stretch and item alignment.
- Advanced flexbox: row/column reverse and column main-axis `justify-content`.
- SVG painting: `svg`/`g`, viewBox scaling, rect (working tree: `rx`/`ry`
  rounded corners), circle, ellipse, line, polyline, polygon, path
  (`M/L/H/V/C/S/Q/T/A/Z` approximations), fill/stroke, opacity, fill rules,
  linear/radial gradients, patterns, affine transforms, text, `<use>`,
  `<image>` (`data:` URLs decoded by the painter; other sources only when
  already in the page image map), `<clipPath>`, masks, and a limited filter
  set (`feFlood`/`feColorMatrix`/`feGaussianBlur`/`feOffset`/`feComposite`/
  `feMerge`/`feImage` — see Known limitations) — working tree.
- Canvas 2D subset: rects, paths (including bezier/quadratic curves), arcs,
  `ellipse`, `roundRect`, `arcTo`, fills/strokes, `clip()`, text
  (`fillText`/`strokeText`/`measureText`, kerning), linear/radial gradients,
  `drawImage` from canvases, `data:` images and network `<img>` sources,
  `getImageData`/`putImageData`, `createPattern`, basic shadows
  (box-blur approximation), transforms, styles, `globalAlpha`,
  `save`/`restore`, `toDataURL`, and screenshots that include canvas pixels
  — working tree adds the curve/ellipse/roundRect/arcTo/clip/image-data/
  pattern/shadow items.
- Page WebSocket client (`onopen`/`onmessage`/`onerror`/`onclose`, send/close)
  with echo tested against a real WebSocket server. Working tree adds
  binary/`Blob` modes (`binaryType`), subprotocol negotiation and a bounded
  outbound queue (a full queue drops further frames instead of blocking).
- Web Workers: background Boa runtime, external worker scripts, structured
  `postMessage` and `onmessage`. Working tree adds classic-worker
  `fetch`/`importScripts` (blocking the worker thread behind the returned
  promise / synchronously, respectively).
- Modern APIs: `matchMedia`, `getComputedStyle` (cascaded subset with
  `getPropertyValue` and camelCase accessors), `getBoundingClientRect`/
  `getClientRects`, `structuredClone`, `requestIdleCallback`, plus responsive
  media behavior.
- CSS transforms: `translate`/`translateX`/`translateY` and `scale`/`scaleX`/
  `scaleY` affect layout, paint and hit testing; `rotate()` rasterises its
  subtree about the box centre at paint time (working tree; limits in
  Phase 2 above and Known limitations).

**Phase 8 — Optimization and stability** is implemented as a hardening pass:

- Configurable per-browser tab limit (`max_tabs`) and API session limit, plus
  idle-session sweeping (`api_session_idle_timeout_ms`).
- Bounded resources throughout: response-size caps, cache entry caps, a
  500-entry network log, IndexedDB task queues, JS loop-iteration limits and
  timer/observer delivery limits.
- Graceful cleanup: dropping a profile browser saves its session; JS runtime,
  worker and WebSocket threads exit when their page/session is dropped.
- Crash recovery through the profile session snapshot written on drop and
  restorable with `restore_profile_session`/`browser_session_restore`.
- Optional SSRF hardening (`block_private_networks`) that resolves hostnames
  and rejects any private IPv4/IPv6 target, re-checked on every redirect hop,
  alongside bearer auth, token rotation/revocation, rate limiting, agent/
  session ownership, profile isolation and sanitized session snapshot names.
- Proxy bypass lists (`no_proxy`) for HTTP CONNECT and SOCKS5/5H matching
  hostnames, domains, CIDR ranges and ports.
- Stability/stress tests for tab limits, idle sweeps, repeated
  navigate/render cycles, API session churn, large generated documents,
  blocked private requests and profile recovery, plus an opt-in long soak
  (`soak_navigation_and_rendering_stays_bounded`).
- Browser-wide benchmark (`examples/benchmark.rs`) reporting parse, render
  and JS throughput together with process RSS; optionally runs a timed soak.

**Repository navigation** is implemented and tested:

- `RepoRef` parses GitHub URLs and `owner/repo@ref:path` shorthand, decodes
  percent escapes, rejects traversal and unsupported hosts, and renders a
  canonical reference used by every response.
- `github` backend: REST contents/tree plus raw reads, in-memory ETag
  revalidation with TTL/size bounds, optional header-only bearer token
  (`GITHUB_TOKEN` fallback), and 403/429/404 error mapping.
- `browser` backend (new): opens GitHub UI pages through `Browser`, maps
  `tree`/`blob` anchors to directories/files, extracts `blob-code`/
  `react-code-text` rows with a `visible_text` fallback, derives the default
  branch from branch links, and walks tree links to depth 3. Markup changes
  degrade to fewer entries, never panics.
- Both backends share binary detection, line numbering, line-range reads and
  truncation limits. The trait returns boxed futures so it can be held as
  `Arc<dyn RepoBackend>` by the API service.
- Tool surface: `repo_open`, `repo_tree`, `repo_list`, `repo_read`,
  `repo_search`, `repo_navigate` and (working tree) `repo_history` over REST
  `/browser/repo/*` (history at `POST /browser/repo/history`) and MCP, with
  per-session navigation history and a `source` field. Core/browser coverage
  lives in `tests/repo_core_tests.rs` and `tests/repo_browser_tests.rs` using
  local mock servers only.
- Model/vision-based folder detection remains an optional enhancement; DOM
  anchor detection ships today. See [REPOSITORIES.md](REPOSITORIES.md) for
  the full reference and limits.

Not implemented yet: CSS transitions/animations, CSS Grid subgrid/named
lines, advanced SVG gradient transforms (and the filter primitives outside
the limited set above), and HTTP/3. Transforms (including paint-time
`rotate()`), box shadows, floats, `clear`, `table-layout: fixed` and flex
column wrapping are implemented (rotate/box-shadow in the working tree).
These are tracked in [ROADMAP.md](ROADMAP.md).

NexiumX is a work in progress and does **not** claim web-platform compatibility.
See "Known limitations" below.

## Testing

The working-tree batch above was validated by its targeted agent test
suites (CSS box-shadow/rotate/grid flow, JS DOM/import-map/lifecycle/worker/
WebSocket/storage-quota, interaction persistence, vision diff filtering, CDP
registry, `repo_history`, bookmarks/downloads, IndexedDB transactions/clone
codec, Canvas 2D and SVG additions). The parent integrated build/regression
pass (`cargo test`, clippy, fmt) is still pending at the time of writing, so
no current total test count is claimed here; the previously documented
"359 tests (2 ignored)" figure predates this batch and should not be read as
the current total. Observer geometry/scroll publishing likewise awaits its
regression rerun. Earlier suites cover tokenization, malformed HTML recovery,
DOM mutation/selectors/serialization, entities/quirks/templates/foreign
content, formatting reconstruction, CSS parsing/cascade/variables/media
queries, `@import`/`@supports`/`calc()`, generated pseudo content,
block/inline/flex/table layout geometry, margin collapsing, percentage
heights, backgrounds, border radius/strokes, z-index, list markers,
JavaScript DOM/web APIs/events/timers/promises/fetch/modules/observers/
external scripts, text rasterization, screenshots (PNG/JPEG,
viewport/element crops), compression, cookies, cache, proxy tunneling,
interception, image decoding and page inspection, plus browser profiles,
cookie/local-storage/IndexedDB persistence, tabs and navigation, session
save/restore and the disk HTTP cache, plus interaction: hit testing,
click/hover/typing dispatch into live scripts, scrolling, accessibility
extraction and DOM snapshots, plus REST auth/session isolation, MCP tool
discovery/execution, WebSocket commands/events, network logging, CSS Grid
geometry, SVG/canvas painting, page WebSockets, Web Workers and modern
browser APIs. The vision suites cover the core visual index, REST service
routes and all seven MCP tools (including the `snapshot` alias and
`structuredContent` shapes) against local HTML fixtures.
Networking and script tests use in-process servers; no external network
access is required.

## Known limitations

HTML/DOM:

- The adoption agency implements the WHATWG outer/inner loops, bookmarks,
  clone/re-parent steps and the "has an element in scope" check with
  HTML/MathML/SVG scope boundaries.
- Interaction state (focus, hover, selection, pending navigation) is held by
  the page session and, in the working tree, captured per tab so it persists
  across Tab switches and API-driven session recreation. Live JS state (timers,
  listeners) is not part of that snapshot.
- SVG/MathML reach the DOM with correct namespaces and adjusted camelCase
  names/attributes for the standard lists. Qualified attribute namespaces
  (`xlink:`, `xml:`, `xmlns:` and custom `xmlns` bindings) are modelled with
  namespace-aware lookup and round-trip serialization. SVG painting covers
  basic shapes, paths, text, gradients, simple patterns, affine transforms,
  `<use>`, `<image>` (see Phase 7 limits), `<clipPath>`, masks and the limited
  filter set listed in Phase 7 (working tree); unknown filter primitives are
  skipped (previous result passes through), primitive subregions and
  `BackgroundImage` inputs are not honoured, and advanced gradient transforms
  remain incomplete. MathML has text fallback plus dedicated `mfrac` layout
  (numerator/rule/denominator); scripts and radicals are approximated inline.
- Template content is correctly detached, but template support in the CSS
  cascade/layout pipeline is minimal (templates are `display: none`).

JavaScript:

- ES modules resolve static imports/re-exports and dynamic `import()` for
  relative, absolute, `data:` and http(s) URLs. Bare specifiers resolve via
  `<script type="importmap">` exact, trailing-slash and `scopes` mappings,
  including dynamically added maps — but only the first import map in the
  document is read (working tree). Module loads enforce CORS and JavaScript
  MIME types via the shared fetch checks (working tree; `data:` URLs exempt).
- `IntersectionObserver`/`ResizeObserver` are layout-backed in the working
  tree: the host publishes document-space layout rects and scroll offsets and
  the JS runtime derives viewport geometry from them (falling back when the
  host has published nothing). Regression rerun for this change is pending.
- Web Workers support external scripts, structured `postMessage`/`onmessage`,
  `type: "module"` workers with static imports, and termination. Classic
  workers also expose `fetch` and `importScripts` (working tree): `fetch`
  blocks the worker thread behind the returned promise and `importScripts`
  loads synchronously; `importScripts` is rejected in module workers, and
  nested workers are not supported.
- Page `WebSocket` supports text and binary/`Blob` send/receive (`binaryType`
  = `arraybuffer`/`blob`), subprotocol negotiation and close, with a bounded
  outbound queue: when full, further `send()` frames are dropped rather than
  blocking the page thread (working tree). Socket messages are delivered
  while timers or event-loop work are active.
- `fetch` performs a blocking request behind a promise. CORS enforcement,
  preflight for non-simple cross-origin requests, `no-cors` opaque responses
  and MIME checks are implemented (working tree); streaming bodies and true
  mid-flight abort are not (an already-aborted `AbortSignal` rejects before
  the request). `XMLHttpRequest` is synchronous.
- Event handling supports capture and bubble phases, `once`, `passive`, `on*`
  properties and inline `on*` attributes; there is no event delegation
  emulation beyond normal bubbling. `document.readyState` follows the
  loading → interactive → complete lifecycle with `readystatechange` events
  (working tree). `getBoundingClientRect`/`getClientRects` report layout
  geometry, `document.cookie` reads/writes the network cookie jar on fetched
  pages, and `Element.matches`/`closest` are exposed (working tree).
- Timers run during load up to `javascript_max_runtime_ms` (default 2 s);
  very long timeouts are skipped. Animation frames are approximated with a
  16 ms timer.
- DOM collections expose `item`, `forEach`, `keys`, `values`, `entries` and
  iteration (`querySelectorAll` is static, `childNodes`/`children`/live
  collections re-query). `style` supports `getPropertyValue`,
  `getPropertyPriority`, `removeProperty`, `cssText`, `item` and a broad
  camelCase property set.
- `MutationObserver` supports `childList`, `attributes`, `characterData`,
  `subtree` and `attributeFilter`; `characterData` is detected by text
  snapshots at delivery time. Callbacks that mutate their own observed subtree
  hit a delivery limit instead of looping forever.
- Script execution is synchronous per document; iframes are not browsed.

CSS:

- Pseudo-element support is limited to `::before`/`::after` generated text
  (strings and `attr()`); other pseudo-elements parse but do not render.
  Generated content is laid out as inline text, including inside block
  containers, but cannot itself be block-level.
- `calc()` supports linear length expressions (`+`, `-`, `*`, `/`, nested
  parentheses); `min()`/`max()`/`clamp()` are supported in properties and
  media queries. `translate`/`scale` transforms are applied to layout, paint
  and hit testing; `rotate()` is rasterised at paint time only (working tree):
  the subtree is rendered into an offscreen buffer (capped at 24M pixels —
  larger boxes fall back to unrotated painting) and blitted with an inverse,
  nearest-neighbour rotation about the box centre, so layout geometry and hit
  testing remain unrotated. Transitions/animations are not implemented.
  `getComputedStyle` exposes a cascaded subset (including `box-shadow` and a
  rotate-aware `transform` matrix — working tree) rather than every computed
  property.
- `@namespace` declarations are parsed and participate in selector matching,
  in addition to the built-in `html`/`svg`/`math`/`*` prefixes.
- Media queries support width/height (min/max and range syntax with
  `calc`/`min`/`max`/`clamp`), orientation, aspect-ratio and
  prefers-color-scheme: light; `print` never matches and resolution queries
  are not implemented.
- `:hover` matches the current pointer target; `:focus`, `:focus-visible` and
  `:focus-within` match the focused element, including script-driven focus.
- CSS Grid covers explicit/implicit tracks, `repeat()`, `fr`, spans, line
  placement, auto-placement (row and, in the working tree, column flow with
  sparse and dense packing), gaps and `auto-fit`; subgrid and named
  lines/areas are not implemented. Floats (`float`/`clear`) wrap inline
  content beside left/right boxes. Flex wrapping supports rows and columns
  (with a definite height); row/column reverse and column `justify-content`
  are supported.
- Tables implement rows, cells, colspan, rowspan, border-spacing, collapsed
  borders, captions and cell stretching; `table-layout: fixed` distributes
  `<col>`/first-row widths with even sharing of unspecified columns.
- Margin collapsing covers sibling and parent/child cases for positive margins
  through empty/block containers; empty-block-through and negative-margin edge
  cases are simplified.
- Percentage heights require a definite containing height (as in CSS);
  otherwise they resolve as auto.
- z-index provides basic stacking order for positioned elements, not full
  stacking-context semantics.

Rendering:

- Border radius is uniform (first value) and elliptical corners are not
  supported; backgrounds are rounded, content is not clipped unless overflow
  is hidden.
- CSS gradients and `<video>` content are not rendered; `box-shadow` layers
  (outer and inset) are painted (working tree). SVG and Canvas are rendered
  through subsets: SVG supports the limited filter set in Phase 7 (unknown
  primitives pass through; advanced gradient transforms remain incomplete);
  Canvas supports curves/`ellipse`/`roundRect`/`arcTo`/`clip`/`getImageData`/
  `putImageData`/`createPattern`/basic shadows (working tree, shadow is a
  box-blur approximation) alongside text/images/gradients.
- Background images support repeat/position/size, but gradient functions are
  ignored.
- Font family selection maps serif/sans-serif/monospace and common aliases to
  the bundled DejaVu Sans/Serif/Mono fonts; custom webfonts are not loaded.
  Italics are synthesized; no kerning or subpixel positioning.
- Form controls are approximated (text inputs show value/placeholder, selects
  show the first option).
- `position: sticky` boxes are clamped into the viewport at the rendered
  scroll offset (not full in-flow sticky positioning against their containing
  block).

Browsing and storage:

- Profiles isolate cookies, local storage, history, cache and IndexedDB.
  Session storage is per tab and survives explicit session save/restore;
  API sessions can additionally be persisted to disk for restart recovery.
- IndexedDB implements `open`/upgrade, object stores, transactions,
  get/put/delete/getAll/count, `autoIncrement`, indexes (including unique
  constraints), cursors, key ranges and compound keys. Working tree adds
  transaction modes/scopes with abort and deferred persist (writes apply in
  memory and persist at completion), cross-runtime freshness merge (a clean
  runtime reloads newer on-disk state; a dirty runtime replays its per-key
  delta onto it — last rename still wins for whole-file races), and
  `versionchange` blocking (5b) that is **process-local only**: the connection
  registry is in-process memory, progress is pump-driven, and separate
  processes are not coordinated. Full spec transaction isolation is not
  claimed.
- Stored values use the structured-clone codec (working tree) shared with
  `structuredClone`/worker `postMessage`: `undefined`/special numbers/
  `bigint`/`Date`/`RegExp`/`Map`/`Set`/binary/`Error`/`Blob`, shared references
  and cycles round-trip (depth-capped at 512; typed-array views over one
  buffer decode as independent buffers; functions, symbols and DOM nodes
  raise `DataCloneError`). Legacy plain-JSON files (no `format_version`)
  remain readable and are escaped on load; residual tag-collision risk is
  limited to hand-crafted format-version-1 files.
- Local storage is persisted per profile and origin; cookies are saved after
  each page load. Web Storage writes are quota-bounded (working tree) by
  `storage_quota_bytes` (default 5 MiB, UTF-16 code-unit × 2 accounting per
  key+value, `0` disables); exceeding a non-zero quota throws. No storage
  eviction is performed.
- History keeps the most recent 5000 entries. Bookmarks (profile-persisted
  with memory fallback) and a downloads queue are exposed over REST/MCP
  (working tree); a permission API is not exposed.

Control plane:

- Authentication is bearer-token based with a per-agent token registry,
  rotation/revocation, rate limiting and an in-memory audit log; there is no
  OAuth. Agent identity is only as trustworthy as its token.
- The server supports native HTTPS (Rustls, HTTP/1.1) when
  `api_tls_cert`/`api_tls_key` or `--tls-cert`/`--tls-key` are set, and can
  serve plain HTTP and HTTPS at the same time by adding `api_tls_bind`/
  `--tls-bind`. HTTP/2 on the server side still requires a TLS terminator.
  Unauthenticated binds outside loopback are refused.
- Sessions live in memory and are swept when idle (on the next create);
  with `api_session_persistence_enabled` they are also written to a disk
  manifest and can be restored across restarts via `restore_persisted_sessions`
  (or the REST/MCP restore endpoints). Screenshots can opt into an artifact
  store (`api_artifacts_dir`) that writes the image to disk and returns its
  path/URL alongside base64. SSRF blocking is opt-in, resolves hostnames,
  rejects any private resolved address and re-checks each redirect hop, then
  dials that pinned address for direct connections and proxy tunnels (CONNECT
  targets the IP; SOCKS5H sends the IP). A malicious proxy can still ignore
  the tunnel target,
  so sensitive hosts should stay off untrusted proxies.
- JS `evaluate` is limited by script length and Boa loop-iteration limits, not
  a hard wall-clock kill switch.
- WebDriver support is a subset: CSS selectors only (no XPath/link-text), no
  W3C actions/pointer input, window rect or cookie APIs. CDP support is a
  subset driven by a single-source registry (working tree): of 71 dispatched
  commands, 41 are implemented and advertised in `/json/protocol` /
  `Schema.getDomains`, 25 are stub dispatch-only (accepted, canned result, not
  advertised) and 5 are unsupported (`-32601`, not advertised). Cargo
  verification of the registry build is pending; several advertised commands
  remain documented shims (see `src/api/cdp_registry.rs` honesty notes).
- Screenshots are returned as base64 inside JSON; clip coordinates default to
  the document origin and can be switched to the viewport, and CDP/BiDi clip
  and format parameters are honored. MCP supports JSON-RPC POST,
  Streamable HTTP (`GET /mcp` SSE stream, `DELETE /mcp`) and the legacy
  `/mcp/sse` transport; stdio remains the recommended local transport.

Vision:

- DOM text and element facts come from text/styles and the rendered layout and
  remain exact; OCR only covers painted/canvas text. Canvas/`<img>` text needs
  the opt-in `ocr_backend: "glyph"` (`none` is the default). Glyph OCR is a
  bounded, template-based recognizer for clean opaque text at moderate/large
  sizes — no model weights, GPU or VLM; the bounded-working-set / tiling /
  ordered-merge concepts come from baidu/Unlimited-OCR, not its model or code.
  Wide connected components are split on ink valleys/waists, with shallow-waist
  and balanced-mass fallbacks for very wide components, before the size filter;
  touching glyphs read as separate letters without over-splitting single wide
  glyphs such as `W`. Remaining limits: extreme overlap with no usable valley,
  waist or balanced mass (~0.8x advance) can be rejected; anti-aliased/very small text,
  exotic fonts and descender-heavy lowercase text are bounded by the 16x16
  template matcher.
- Element localization uses deterministic token/affordance scoring
  (`HeuristicLocator`) rather than a trained model. `ElementLocator` and
  `OcrBackend` are pluggable traits, but no model/object-detection backend
  ships; they remain extension points only. `vision_act` refuses tied top-two
  candidates and stale targets instead of guessing.
- Pixel diffs can report caret blinking or animation as a change; tune
  `threshold`/`min_pixels`, freeze content around the capture, or pass
  `ignore_rects` (and `ignore_focused` to exclude focused-element pixels) —
  `filtered_ratio`/`success_hint` are computed over the surviving pixels
  (working tree).

Interaction:

- Hit testing walks the layout tree in paint order; z-index/stacking contexts
  and overlapping fixed/absolute content are approximate.
- Host-dispatched events report `isTrusted`; script-created events do not.
  Link clicks record and can follow the resolved href, forms submit GET/POST,
  and Tab/Shift+Tab traverse focus. Selector-driven clicks resolve inline
  elements (links/spans) and follow link/form navigation automatically.
  Pointer hover persists across separate API calls; focus, hover, selection
  and pending navigation also persist per tab (working tree) via captured
  interaction state, restored across Tab switches and session recreation.
- Hover drives `:hover` styling and JS events; `:focus`, `:focus-visible` and
  `:focus-within` match the focused element. Keyboard text entry supports
  input/textarea and contenteditable editing with logical selection ranges,
  but not IME composition.
- Scrolling changes viewport crops and wheel offsets; scrollbars, scroll
  chaining, smooth scrolling and sticky/fixed repaint semantics are not
  modeled.
- Accessibility roles/names are inferred heuristically from tags and ARIA
  attributes but include states and live-region hints, and inline
  `srcdoc`/raw-content iframes are traversed; there is no full
  accessibility-tree conformance or external iframe `src` loading.

Networking:

- Cookies and the HTTP cache are persisted for profiles; non-profile clients
  keep them in memory. SameSite rules are enforced (same-site derived from
  registrable domains; top-level navigations carry an explicit request flag);
  cookies whose domain is a public suffix are rejected. Stale
  fresh-GET entries revalidate with `ETag`/`Last-Modified` and reuse the cached
  body on 304.
- The cache stores only explicitly fresh (`max-age`/`Expires`) GET responses,
  ignores `Vary`, and never caches responses or requests carrying cookies,
  authorization or `Set-Cookie`.
- Proxies support HTTP CONNECT and SOCKS5/SOCKS5H tunnels (optional username/
  password), `no_proxy` bypass lists and PAC files whose `FindProxyForURL`
  runs through Boa with the standard PAC functions (`shExpMatch`,
  `dnsDomainIs`, `isPlainHostName`, `isInNet`, `dnsResolve`,
  `dnsDomainLevels`, `myIpAddress`); a pattern matcher is the fallback if the
  script cannot run. HTTP proxy `ForwardProxy` mode is not implemented.
- gzip, deflate and brotli are decoded; zstd and HTTP/3 are not implemented
  (HTTP/3 remains a later milestone).
- No authentication challenge handling; redirects drop `Authorization` on
  cross-origin hops. Request/response interception is available through the
  `RequestInterceptor` API only (no declarative rules).
- Non-text binary payloads are fetched but not decoded/rendered.

## License

NexiumX is released under the MIT License (see [LICENSE](../LICENSE)). Bundled
DejaVu fonts are covered by the license in
`assets/fonts/LICENSE-DejaVu.txt`. Third-party Rust crates retain their own
licenses.
