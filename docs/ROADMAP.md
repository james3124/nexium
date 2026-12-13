# NexiumX Development Roadmap and Status

Updated: 2026-12-13

Legend: `[x]` implemented and tested · `[~]` implemented as a documented subset

> Working-tree note (2026-12-13): items marked "(working tree)" below are
> implemented in the uncommitted tree and passed targeted agent suites; the
> parent integrated build/regression pass is still pending. Older `[x]`
> items predate this batch.

## Phase 1 — Foundation (complete)

- [x] Rust project setup (library + CLI, async Tokio runtime, tracing).
- [x] URL parsing and normalization (`url` crate, bare hosts → HTTPS).
- [x] HTTP/1.1 and HTTP/2 client over Rustls with connection pooling.
- [x] Redirect handling (301/302/303/307/308, method rewriting, credential
      stripping on cross-origin hops).
- [x] Request timeouts, cancellation via future drop, response size limits.
- [x] Character-set decoding (BOM → HTTP charset → meta → UTF-8).
- [x] HTML tokenizer: tags, attributes, comments, doctypes, RCDATA/RAWTEXT/
      script/plaintext, and the full WHATWG named character reference table.
- [x] HTML tree builder: implied html/head/body, void elements, common
      auto-closing rules, malformed-input recovery, quirks-mode detection,
      templates with detached content fragments, and SVG/MathML foreign content.
- [x] Formatting-element reconstruction and the WHATWG adoption agency
      (outer/inner loops, bookmarks, clone and re-parent steps; the "in scope"
      check is approximated by stack membership).
- [x] DOM: arena-backed nodes, element/text/comment/doctype/fragment,
      attributes, namespaces, append/insert/remove, traversal, text content,
      serialization, queries, `compatMode`.
- [x] Query selectors: type/universal/#id/.class/all attribute operators,
      `i`/`s` flags, `html|`/`svg|`/`math|`/`*|` namespaces, all sibling
      combinators, pseudo-classes and `::before`/`::after` matching.
- [x] Document inspection: title, element/node counts, indented tree dump,
      visible-text extraction.
- [x] Page loading, offline page construction, and text/binary payload handling.
- [x] Networking: gzip/deflate/brotli decompression, in-memory cookie jar
      with SameSite/public-suffix rules, fresh-GET cache with conditional
      revalidation, HTTP CONNECT and SOCKS5/SOCKS5H proxies,
      request/response interception.
- [x] CLI: summary, `--dump-html`, `--dump-dom`, `--selector`, `--json`,
      timeout/redirect/config overrides.
- [x] Test suite (in-process HTTP server; no external network needed).

Deliverable achieved: load an HTML webpage over HTTP(S) and construct an
inspectable DOM.

### Phase 1 remaining gaps (tracked)

- The adoption agency implements the WHATWG outer/inner loops, bookmark
  handling, clone/re-parent steps and the real "has an element in scope"
  check with HTML/MathML/SVG scope boundaries.
- Foreign content reaches the DOM with qualified attribute namespaces
  (`xlink:`, `xml:`, `xmlns:` and custom `xmlns` bindings), namespace-aware
  lookup and round-trip serialization. SVG painting exists, and MathML is
  painted as a text-oriented fallback (no full math layout/scripts/fractions).
- Cookie and cache persistence and profile isolation were delivered in
  Phase 4. SameSite enforcement and public-suffix rejection are implemented;
  top-level navigations carry an explicit request flag and same-site is
  derived from registrable domains.
  Fresh-GET cache entries revalidate with `ETag`/`Last-Modified` and reuse the
  body on 304.
- Proxies support HTTP CONNECT and SOCKS5/SOCKS5H (optional username/password),
  `no_proxy` bypass lists (hostnames, domain suffixes, wildcards, IPv4/IPv6
  CIDR, `host:port`, `*`, env fallback) and PAC files using the common
  `FindProxyForURL` executed through Boa with the standard PAC functions
  (`shExpMatch`, `dnsDomainIs`, `isPlainHostName`, `isInNet`, `dnsResolve`,
  `dnsDomainLevels`, `myIpAddress`) and PROXY/SOCKS5/SOCKS5H/DIRECT
  directives, with a pattern fallback if the script fails. HTTP/3 is deferred to a later
  milestone per the project brief.

## Phase 2 — CSS and Layout (complete)

- [x] CSS tokenizer and parser (declarations, rules, `@media`, `@supports`,
      `@import`, `!important`).
- [x] Selector engine extensions: pseudo-classes (`:first-child`,
      `:last-child`, `:only-child`, `:nth-child()`, `:nth-last-child()`,
      `:not()`, `:root`, `:empty`, `:link`, `:checked`), `~`, attribute
      operators, namespaces, case-insensitive flags, and `::before`/`::after`
      generated text (strings and `attr()`).
- [x] Cascade, specificity, origins, inheritance, computed styles.
- [x] CSS variables with fallbacks; all common color formats; px/em/rem/%/pt/
      viewport units; linear `calc()` plus `min()`/`max()`/`clamp()`;
      `@namespace` declarations; function/range syntax in media queries.
- [x] Box model, block and inline formatting, text measurement (fontdue).
- [x] Sibling *and* parent/child margin collapsing, percentage heights,
      min/max sizing, overflow clipping, relative/absolute/fixed positioning.
- [x] Flexbox with grow/shrink, gap, justify-content, align-items,
      align-content and row flex-wrap.
- [x] Table layout: rows, cells, colspan, rowspan, border-spacing,
      border-collapse, captions and cell stretching.
- [x] Paint pipeline and internal rasterizer (no window manager).
- [x] Background repeat/position/size, border radius, solid/dashed/dotted/
      double borders, list markers and basic z-index ordering.
- [x] Bundled DejaVu Sans/Serif/Mono family selection; synthetic italics.
- [x] PNG/JPEG/WebP output for full-page, viewport and element screenshots,
      with tunable PNG compression/filter and JPEG quality; resizing and
      comparison helpers.
- [x] Responsive layout via width/height, orientation, aspect-ratio and
      color-scheme media queries.

Deliverable achieved: render basic HTML and CSS webpages into images. A
self-contained demo renders flexbox cards, borders, form controls and text to
`/tmp/nexium-demo.png` (`cargo run --example render_demo`).

### Phase 2 remaining gaps (tracked for later phases)

- Basic CSS Grid now exists (Phase 7), including column flow with sparse/
  dense packing (working tree), as do reverse flex directions and
  `flex-wrap: wrap` with `flex-direction: column` (definite height); floats
  with basic inline wrapping and `clear` are implemented. Subgrid, named grid
  lines/areas and full stacking-context semantics remain unimplemented.
- Table layout now covers rowspan, border-collapse, captions and
  `table-layout: fixed` with `<col>`/first-row column widths; advanced table
  algorithms remain future work.
- Transforms and box shadows are implemented (targets for Phase 7 delivered
  in the working tree: `translate`/`scale` in layout, paint-time `rotate()`
  subtree rasterisation with documented limits, and outer/inset `box-shadow`
  painting). Transitions and animations remain unimplemented.
- Pseudo-elements other than `::before`/`::after` do not render; generated
  content is inline-only.
- `@namespace` declarations, `min()`/`max()`/`clamp()` and calc/range syntax in
  media queries are implemented; web fonts, advanced SVG/Canvas/video painting
  and full form-control fidelity remain future work. Sticky positioning is
  clamped at the rendered scroll position.

## Phase 3 — JavaScript (complete)

- [x] Embeddable Boa runtime, host event loop, microtasks/promises and timers.
- [x] DOM bindings: Document/Element/Node, attributes, selectors, mutation,
      text/HTML content, style, classList and form values.
- [x] Events and listeners with capture/bubble phases, `click()`,
      `preventDefault`/`stopPropagation`/`stopImmediatePropagation`, `once`,
      `on*` properties, `DOMContentLoaded` and `load`.
- [x] Timers (`setTimeout`/`setInterval`), promises/async-await,
      `requestAnimationFrame`.
- [x] Fetch + Response (`text()`/`json()`), `Headers`, `Request` and
      `AbortController` (pre-aborted signals), plus a synchronous-style
      `XMLHttpRequest`; `console`, `navigator`, `location`, `screen`,
      `performance`, `history`, `window`.
- [x] `URL`/`URLSearchParams`, `TextEncoder`/`TextDecoder`, `Blob`/`File`/
      `FormData`, `localStorage`/`sessionStorage`, `atob`/`btoa`.
- [x] `MutationObserver` (childList/attributes/characterData/subtree and
      attributeFilter), `IntersectionObserver` and `ResizeObserver` with
      delivery limits; `passive` listeners and `Blob.arrayBuffer()`.
- [x] Dynamic `<script>` injection and `document.write`; ES modules with
      static import/export/re-export resolution and dynamic `import()` across
      inline, relative, absolute, `data:` and http(s) sources, cached per URL.
- [x] (working tree) `Element.matches`/`closest`; `document.readyState`
      lifecycle (`loading`/`interactive`/`complete`) with `readystatechange`;
      import-map `scopes` and dynamically added maps (first map only read);
      module/`fetch` CORS + MIME enforcement with preflight and `no-cors`;
      worker `fetch`/`importScripts` for classic workers (blocking behind a
      promise / synchronous); Web Storage quota (`storage_quota_bytes`,
      UTF-16×2, `0` disables); page WebSocket binary/`Blob` + subprotocols +
      bounded outbound queue. Layout-backed observer geometry/scroll publishing
      also lands here (regression rerun pending).
- [x] Script execution during page load (inline and external sources, order,
      charset, enable/disable, error/console capture).

Deliverable achieved: execute JavaScript, let scripts modify the page, and
render the updated DOM.

### Phase 3 remaining gaps (tracked)

- ES modules resolve static import/export/re-export and dynamic `import()`
  across relative/absolute/data/http(s) URLs with cached instances; bare
  specifiers resolve through `<script type="importmap">` exact, trailing-slash
  and `scopes` mappings (working tree; only the first map is read, including
  dynamically added ones), and `type: "module"` workers execute their static
  import graphs. CORS/MIME enforcement for modules/`fetch` and classic-worker
  `fetch`/`importScripts` are implemented in the working tree (worker fetch
  blocks the worker thread behind its promise; `importScripts` is rejected in
  module workers; nested workers remain unsupported).
- IntersectionObserver/ResizeObserver are layout-backed in the working tree
  (host publishes layout rects + scroll; regression rerun pending) instead of
  approximating from inline styles/attributes/window size; `characterData`
  is detected by snapshot diffing.
- Fetch is blocking behind a promise with CORS/preflight/`no-cors`/MIME
  checks (working tree) but no streaming bodies or true mid-flight abort;
  XHR is synchronous and minimal.
- DOM collections expose NodeList-style methods (`item`, `forEach`, `keys`,
  `values`, `entries`, iteration) with static `querySelectorAll` results and
  live `childNodes`/`children`/collection results; `style` exposes
  `getPropertyValue`/`setProperty`/`removeProperty` plus a broad camelCase
  property set.
- `FormData` and `File`/`Blob` produce RFC 7578 multipart bodies for `fetch`
  and `XMLHttpRequest`. History navigation side effects remain unimplemented.
- Timers are bounded by `javascript_max_runtime_ms` during load.

## Phase 4 — Browser functionality (complete)

- [x] Tab management (open/switch/close, stable ids, active tab), per-tab
      session storage, navigation history with back/forward/reload and
      failed-load index rollback.
- [x] Cookie import/export plus persistent cookie jars in profiles.
- [x] Per-origin local storage and a filesystem-backed fresh-GET HTTP cache
      (metadata + body files), both isolated per profile.
- [x] IndexedDB subset: databases, version upgrades, object stores,
      transactions, indexes (unique), cursors, key ranges, compound keys,
      autoIncrement and get/put/delete/getAll/count with per-origin
      filesystem persistence.
- [x] Named browser profiles with preferences, history (5000 entries),
      downloads/session/cache/IndexedDB directories and isolation.
- [x] Session save/restore (tabs, histories, active index, session storage).
- [x] Atomic file writes (temp + rename + fsync) with exclusive lock files.

Deliverable achieved: operate as a persistent browsing environment with
multiple tabs, profiles and restored sessions.

### Phase 4 remaining gaps (tracked)

- IndexedDB now covers indexes (including unique constraints), cursors,
  key ranges, compound keys and autoIncrement. Working tree adds transaction
  modes/scopes with abort + deferred persist, cross-runtime freshness merge
  (per-key 3-way delta replay; whole-file races remain last-rename-wins),
  process-local `versionchange` blocking (5b — in-process registry only,
  pump-driven; separate processes are not coordinated), and a
  structured-clone codec for stored values (legacy plain-JSON files readable;
  depth cap 512, typed-array view sharing not preserved, functions/symbols/
  DOM nodes raise `DataCloneError`). Full spec transaction isolation is not
  claimed.
- Cookies implement SameSite/public-suffix rules, and fresh-GET cache entries
  revalidate with `ETag`/`Last-Modified`.
- Session storage survives explicit session save/restore, and profile
  browsers autosave the session snapshot for crash recovery (working tree).
  Web Storage quota enforcement exists via `storage_quota_bytes` (default
  5 MiB, UTF-16×2, `0` disables); storage eviction remains unimplemented.
- Bookmarks (profile-persisted, memory fallback) and a downloads queue are
  exposed over REST/MCP in the working tree; a permission API is not exposed.

## Phase 5 — Visual and interaction system (complete)

- [x] Persistent per-page JavaScript runtime preserving listeners, timers,
      observers and IndexedDB across host interactions.
- [x] Viewport management (resize/relayout), clamped scrolling and
      scroll-into-view; full, scrolled-viewport and element screenshots.
- [x] Synthetic mouse events (hover/move/down/up/click/double-click/context
      buttons/wheel) and keyboard events (keydown/keypress/keyup, text input,
      Backspace, modifiers) dispatched into live page scripts; host events
      report `isTrusted`, and hover drives `:hover` styling.
- [x] Focus tracking (`focus`/`blur`/`focusin`/`focusout`), Tab/Shift+Tab
      traversal, checkbox/radio toggling, input/textarea/contenteditable
      editing, `input`/`change` events and logical text selection.
- [x] Link activation records and follows navigation; forms submit GET/POST
      through the page-load path.
- [x] Coordinate hit-testing against layout boxes, element detection with
      geometry, visibility, viewport intersection and clickability.
- [x] Accessibility tree extraction (roles, names, values, checked/expanded/
      disabled states) and structured DOM snapshots.
- [x] Layout-grounded visual index: painted text runs with per-character
      viewport rectangles (space fragments preserved so phrases spanning
      inline elements match), visual elements with styling/raster signals,
      and explainable natural-language ranking.
- [x] Before/after verification with pixel ratios, changed regions and text
      diffs, plus optional before/after PNG artifacts.

Deliverable achieved: interact with rendered webpages without a visible
browser window, using viewport coordinates, live DOM events and visual
descriptions instead of CSS selectors.

### Phase 5 remaining gaps (tracked)

- Host events report `isTrusted`; link clicks record/follow navigation, forms
  submit GET/POST, Tab/Shift+Tab traverse focus, and contenteditable editing
  plus logical selection ranges work. IME composition is not implemented.
  Working tree: focus/hover/selection/pending-navigation persist per tab
  across Tab switches and API-driven session recreation via captured
  interaction state (live JS timers/listeners are not snapshotted).
- Hover drives `:hover` styling and JS events; `:focus`, `:focus-visible` and
  `:focus-within` now match the focused element, including script-driven focus.
- Hit testing approximates stacking contexts; scrollbars, scroll chaining and
  smooth scrolling are not modeled. Layout now positions fixed boxes and
  clamps sticky boxes at the rendered scroll offset.
- Viewport screenshots re-lay out fixed/sticky content at the scroll offset
  before cropping, with clip regions and output scaling; they remain
  single-raster crops with no incremental repaint or composited layers.
- Accessibility roles/names are heuristic but broader (ARIA and tag mapping,
  states, live-region hints); inline `srcdoc`/raw-content iframes are traversed,
  external iframe `src` loading is not.
- Vision pixel diffs gain `filtered_ratio` with `ignore_rects`/`ignore_focused`
  filtering, and `success_hint` is derived from the filtered count (working
  tree).
- Vision text/element facts are derived from the DOM and layout and remain
  exact. Canvas/`<img>` text is covered by the opt-in, bounded `glyph` OCR
  backend (`none` is default; no model weights or GPU); DOM text does not need
  it. Description ranking uses deterministic `HeuristicLocator` scoring; the
  `ElementLocator`/`OcrBackend` traits are extension points, but no trained or
  hosted model backend ships. `vision_act` refuses tied top-two candidates and
  stale targets. Pixel diffs can see caret blinking or animation; tune
  `threshold`/`min_pixels`.

## Phase 6 — AI integration (complete)

- [x] Axum REST API covering browser create/close/status, navigation,
  click/type/press/scroll/hover, screenshot/snapshot/extract/evaluate, tabs,
  session save/restore, network and console, with structured envelopes and
  structured errors (including invalid request bodies).
- [x] WebSocket `/ws` command transport plus session, navigation, loading,
  console, network, screenshot and interaction events, filtered per agent.
- [x] Native Rust MCP server over stdio and HTTP: initialize, ping,
  tools/list and tools/call with all 19 documented `browser_*` tools plus seven
  `vision_*` tools (`snapshot` alias included in dispatch), JSON schemas,
  descriptions, structured content and tool error results.
- [x] (working tree) `browser_bookmarks_add/list/remove` and
  `browser_downloads_add/list/remove/clear` MCP tools with REST parity
  (`/browser/bookmarks/*`, `/browser/downloads/*`); `repo_history` MCP/REST
  (`POST /browser/repo/history`); CDP registry of 71 dispatched commands
  (41 implemented/advertised, 25 stub dispatch-only, 5 unsupported
  `-32601`) generating `/json/protocol` + `Schema.getDomains` — advertised
  means implemented, cargo verification still pending.
- [x] Vision REST routes `POST /browser/vision/{snapshot,analyze,extract-text,
  find-element,click-target,act,compare}` returning the same payload as MCP
  `structuredContent`, with `vision_enabled` as a master switch and per-request
  `ocr_backend`/`locator` options (unknown values → 400).
- [x] Per-agent isolated sessions (`X-Nexium-Session` + `X-Nexium-Agent`),
  profile ownership checks, session limits and bearer-token auth with a
  per-agent token registry, rotation/revocation, rate limiting and audit log;
  MCP JSON-RPC POST plus SSE transport.
- [x] Live `browser_evaluate`, network request log, page extraction and
  configurable screenshot formats.
- [x] Native WebDriver subset (`/session`, navigation, CSS element
  find/click/keys, execute, screenshot) and CDP subset (`/json/*` discovery,
  `/devtools/page/{id}` WebSocket, Browser/Target/Page/Runtime domains;
  working tree: registry truth — see above).

Deliverable achieved: external AI agents can control NexiumX through REST,
WebSocket or MCP without internal Rust access.

### Phase 6 remaining gaps (tracked)

- Bearer tokens support a per-agent registry with rotation and revocation,
  per-agent REST/WebSocket rate limiting and a bounded audit log, plus
  loopback-origin CORS and RFC 9728 protected-resource metadata; an OAuth
  authorization server/token issuance is not implemented. Native HTTPS termination is available via `api_tls_cert`/
  `api_tls_key` (HTTP/1.1), optionally alongside plain HTTP via
  `api_tls_bind`; HTTP/2 server-side needs a TLS terminator.
- MCP supports JSON-RPC POST, Streamable HTTP (`GET /mcp` server stream,
  `DELETE /mcp` session termination) and the legacy SSE transport
  (`GET /mcp/sse` + `POST /mcp/message`); stdio is the local default.
- API sessions can be persisted to disk and restored across restarts with
  `api_session_persistence_enabled`; profiles and storage persist independently.
- Screenshot payloads are base64 JSON by default; an opt-in artifact store can
  write images under `api_artifacts_dir` and return their path/URL.
- JS evaluation is bounded by script size and Boa loop limits, not a hard
  wall-clock termination.

## Phase 7 — Modern web compatibility (complete subset)

- [x] CSS Grid: explicit/implicit tracks, `repeat()`, fr/length/auto tracks,
      spans, line placement, auto-placement (working tree: column flow,
      sparse + dense), gaps, stretch and alignment.
- [x] Advanced flexbox: row/column reverse and column main-axis justify;
      row and column wrapping (column with a definite height).
- [x] SVG painting: groups, viewBox scaling, rect/circle/ellipse/line/
      polyline/polygon/path, fill/stroke, opacity, fill rules, linear/radial
      gradients, patterns, simple transforms and text. Working tree adds
      affine transforms, rect `rx`/`ry`, `<use>`, `<image>` (`data:`/preloaded),
      `<clipPath>`, limited filters (`feFlood`/`feColorMatrix`/`feGaussianBlur`/
      `feOffset`/`feComposite`/`feMerge`/`feImage`) and masks.
- [x] Canvas 2D subset: rects, paths, arcs, text, gradients, `drawImage`,
      styles, transforms, save/restore, toDataURL, and screenshot integration.
      Working tree adds curves, `ellipse`, `roundRect`, `arcTo`, `clip`,
      `getImageData`/`putImageData`, `createPattern` and basic shadows.
- [x] Page WebSocket client and Web Workers with postMessage, plus
      matchMedia/getComputedStyle/structuredClone/requestIdleCallback.
      Working tree adds WebSocket binary/`Blob`/subprotocols/bounded outbound
      queue and classic-worker `fetch`/`importScripts` (blocking).
- [x] (working tree) CSS `box-shadow` painting; `rotate()` subtree
      rasterisation about the box centre (paint-time only, 24M-pixel offscreen
      cap with unrotated fallback; layout/hit testing unrotated); computed-style
      `boxShadow` + rotate-aware `transform` matrix.
- [x] Responsive media behavior via the CSS engine and JS matchMedia.

Deliverable achieved: substantially broader compatibility for modern layouts,
graphics and scripted pages, with unsupported areas explicitly tracked.

### Phase 7 remaining gaps (tracked)

- CSS transitions, animations, subgrid and named grid lines/areas remain.
  Floats/`clear` and flex column wrapping (definite height) are implemented
  (Phase 2). `repeat(auto-fit/auto-fill, minmax(...))`, `translate`/`scale`
  transforms, paint-time `rotate()` rasterisation and `box-shadow` painting
  are implemented (working tree for the last two; rotate limits in STATUS).
- Canvas text (with kerning), gradients and `drawImage` (canvases, `data:` and
  network `<img>` images) exist; working tree adds curves/`ellipse`/
  `roundRect`/`arcTo`/`clip`/`getImageData`/`putImageData`/`createPattern`/
  basic (box-blur) shadows. SVG gradients, patterns, fill rules and opacity
  exist; working tree adds affine transforms, `rx`/`ry`, `<use>`, `<image>`,
  `<clipPath>`, masks and the limited filter set above (unknown primitives
  pass through; advanced gradient transforms and full transform syntax
  remain). HTTP/3 is still deferred.
- `getBoundingClientRect`/`getClientRects` and a jar-backed `document.cookie`
  are available; full getComputedStyle cascade values remain incremental, as
  do broader Web APIs and complex web application compatibility.

## Phase 8 — Optimization and stability (complete hardening pass)

- [x] Resource limits: `max_tabs`, API session cap, response/cache/network-log
      bounds, JS loop limits, timer and observer delivery limits.
- [x] Resource cleanup: JS/worker/WebSocket threads exit on page/session drop;
      API close and idle sweeps release browsers; profile browsers save their
      session on drop.
- [x] Crash recovery: profile session snapshots are written on drop and can be
      restored on the next browser instance.
- [x] Security: optional SSRF blocking that resolves hostnames and rejects
      private IPv4/IPv6 addresses on every redirect hop, bearer-token API auth
      with a per-agent token registry (rotation/revocation), rate limiting,
      audit logging, agent/session ownership checks, profile isolation and
      sanitized snapshot names.
- [x] Stress/stability tests for tab limits, idle sweeping, repeated
      navigation/rendering, blocked private requests and recovery.
- [x] Browser-wide benchmark (`examples/benchmark.rs`) for parse/layout/paint/JS
      throughput and RSS, plus bounded session-churn/large-document tests and
      an opt-in long soak (`soak_navigation_and_rendering_stays_bounded`).
- [x] Documentation updated with limits, security controls and compatibility
      status.

Deliverable achieved: a more stable, bounded and hardened engine with explicit
limits, cleanup and recovery behavior.

### Phase 8 remaining gaps (tracked)

- No Web Platform Tests corpus; performance coverage is the local
  `benchmark` example plus targeted tests, and the long soak is opt-in
  (`#[ignore]`).
- SSRF protection resolves hostnames and rejects any private resolved address,
  re-checking redirect hops, then pins that address for direct connections and
  proxy tunnels (HTTP CONNECT targets the IP, SOCKS5H sends the IP). A
  malicious proxy can still ignore the tunnel target.
- Rate limiting and token rotation/revocation are implemented; sandboxed
  process isolation is not.
- Session snapshots recover tabs/history/storage, not live JS timers or
  in-flight network requests.

## Repository navigation (shipped)

- [x] `RepoRef` parsing for GitHub URL/shorthand forms, canonical `Display`,
      `at_path`/`relative` path handling, percent decoding, and rejection of
      traversal, absolute shorthand paths and unsupported hosts.
- [x] `RepoBackend` with `github` (REST/raw, ETag cache, optional bearer token,
      structured rate-limit/not-found errors) and `browser` (UI anchors,
      DOM code extraction, bounded BFS tree walk) implementations.
- [x] Bounded reads: file byte cap, NUL/UTF-8 binary detection, line ranges
      (1–2000 lines), tree/listing entry cap and truncation flags.
- [x] Tool/REST surface: `repo_open`, `repo_tree`, `repo_list`, `repo_read`,
      `repo_search`, `repo_navigate` at `/browser/repo/*`, with per-session
      history, `source` identification and MCP parity.
- [x] (working tree) `repo_history` (commit history) at
      `POST /browser/repo/history` + MCP `repo_history` tool.
- [x] Local-server tests for the parser, API backend (headers, ETag, error
      mapping) and browser backend (list/read/tree/metadata and link clicks).
- [ ] Model/vision-based folder detection — optional enhancement; DOM anchors
      and the existing vision find/click tools cover current use.

Reference: [REPOSITORIES.md](REPOSITORIES.md).

## Test status

- Targeted suites for the working-tree batch pass (CSS box-shadow/rotate/
  grid flow; JS `matches`/`closest`, import-map scopes/dynamic maps,
  `readyState`, worker `fetch`/`importScripts`, WebSocket binary/subprotocols/
  queue, storage quotas; interaction persistence + session autosave; vision
  `filtered_ratio`/`ignore_rects`/`ignore_focused`/`success_hint`; CDP registry
  41/25/5; `repo_history`; bookmarks/downloads; IndexedDB transactions/
  freshness/`versionchange`/clone codec; Canvas 2D curves/clip/image-data/
  patterns/shadows; SVG affine/`rx`/`ry`/`use`/`image`/`clipPath`/filters/
  masks). The parent integrated full test/clippy/fmt run is still pending, so
  no current total count is claimed (the earlier "359 tests" figure predates
  this batch). Observer layout/scroll publishing awaits its regression rerun.
- Earlier suites cover HTML, DOM, selectors, entities/quirks/templates,
  foster parenting and foreign-content integration points, CSS (`calc`,
  `min`/`max`/`clamp`, `@namespace`, `@import`, `@supports`, media queries
  incl. range syntax), generated content, block/inline/flex/table layout
  (colspan, rowspan, border-collapse, captions), margin collapsing,
  percentage heights, backgrounds/radius/borders/z-index/list markers,
  JavaScript DOM/web APIs/events/timers/promises/fetch/ES modules with import
  maps/module workers and observers, rendering, networking (compression,
  cookies, cache, proxy bypass, interception), configuration, decoding and
  page inspection — plus profiles, persistence (cookies, local storage,
  IndexedDB with indexes/cursors/key ranges/autoIncrement, disk cache),
  tabs/navigation, session restore, hit testing, live click/typing dispatch,
  hover `:hover` styling, trusted events, Tab focus traversal, link/form
  navigation, contenteditable, scrolling, accessibility and DOM snapshots,
  REST auth/session isolation, token rotation, rate limiting, audit log, MCP
  tool discovery/execution and SSE transport, WebSocket commands/events, CSS
  Grid geometry, SVG/canvas painting (gradients/patterns/text), page
  WebSockets, Web Workers, modern browser APIs, the vision core/REST/MCP
  suites (`vision_core_tests`, `vision_api_tests`, `vision_mcp_tests`) plus
  the OCR/locator/`vision_act` suites (`vision_depth_tests`,
  `vision_depth_api_tests`), and stability/security checks for tab limits,
  idle cleanup, session churn, large documents, proxy-pinned SSRF blocking
  and crash recovery.
- Manual verification against `https://example.com` (fetch, DOM inspection and
  screenshot) and `https://news.ycombinator.com` (HTTPS, HTTP/2, real-world
  markup; table rows/cells now lay out side by side).
- No Web Platform Tests are run yet; compatibility claims are intentionally
  conservative.
