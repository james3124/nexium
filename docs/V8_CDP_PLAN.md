# V8 JavaScript Runtime and Chrome DevTools Protocol — Implementation Plan

## Goal

Replace the embedded Boa engine with a real V8 isolate per page/worker, and grow the
existing CDP subset into **Nexium DevTools built from scratch**: our own clean-room
DevTools Protocol server (and, in Phase 9, our own small DevTools frontend). Wire
compatibility with external CDP clients (Puppeteer-core, Playwright's CDP mode,
Chrome DevTools frontend, simple raw-WebSocket clients) is a conformance goal, not a
code dependency — see design decision 3.

This is two coupled programmes:

1. **Runtime programme** — a behind-a-feature V8 backend that passes the same test
   suites as the current Boa backend, then becomes the default.
2. **Protocol programme** — a real CDP implementation (discovery, targets, flattened
   sessions, Runtime/Page/DOM/Network/Input domains with events) on top of the
   existing session/browser machinery.

Neither programme changes Nexium's defining constraint: V8 supplies the JavaScript
language runtime only. The DOM, CSS, layout, paint, networking, and storage remain
Nexium's own; host objects are Nexium objects exposed to V8 through bindings.

## Current state (verified in tree)

### JavaScript runtime — Boa

- `boa_engine = "0.22.0"` is a direct dependency (`Cargo.toml:19`) and is used by all
  JS host files: `mod.rs`, `dom.rs`, `events.rs`, `fetch.rs`, `webapi.rs`, `canvas.rs`,
  `indexeddb.rs`, `observers.rs`, `modules.rs`, `websockets.rs`, `workers.rs`, plus PAC
  evaluation in `src/networking/pac.rs`.
- One dedicated `nexium-js` OS thread per persistent page session owns the Boa
  `Context`, an `Rc<RefCell<Document>>`, and thread-local `JsState`
  (`src/engine/javascript/mod.rs`: `ScriptSession` ~L152, `SessionCommand` ~L114,
  `JsState` ~L374, `initialize_runtime` ~L835, `install_globals` ~L1309).
- Host→JS communication is an mpsc `SessionCommand` channel with replies
  (Event/Key/Text/Layout/Scroll/Snapshot/Evaluate); JS→host work (fetch, WebSocket,
  workers, IndexedDB) uses additional channels pumped from `drive_event_loop` /
  `drain_ready` in `mod.rs`.
- Limits today: Boa loop-iteration limit only; `javascript_max_runtime_ms`
  (`src/config.rs:40`, default 2000) is checked between timers, not as a hard deadline.
- Workers run the same Boa code on separate threads with thread-local client/URL
  state (`workers.rs`); there is no cross-realm object sharing.

Consequences for V8: the thread-affinity and channel model already matches V8's
isolate-per-thread requirement. The work is a backend swap behind the existing
session/thread/event-loop skeleton, not a redesign of page execution.

### CDP — functional subset

- Endpoints exist (`src/api/routes.rs:272-280`): `/json/version`, `/json/list`,
  `/json`, `/json/new`, `/json/close/{id}`, `/json/activate/{id}`, `/json/protocol`,
  `/devtools/page/{id}`, `/devtools/browser`.
- Dispatch is a flat `method → service call` match in `src/api/cdp.rs` (~L535 onward),
  sharing `ApiService` with REST/WebSocket/MCP/WebDriver/BiDi.
- `Browser.getVersion` still reports `"jsVersion": "Boa"` and a fixed
  `"protocolVersion": "1.3"` regardless of what is actually implemented.
- Implemented for real: Target discovery/create/close/attach, `Page.navigate/reload`,
  `Page.captureScreenshot` (format/clip/origin), `Page.getLayoutMetrics`,
  `Page.getFrameTree`, `Page.getNavigationHistory`, cookie get/set/delete,
  `Runtime.evaluate`, `Runtime.callFunctionOn` (single-node selector shim),
  `DOM.getDocument/describeNode/querySelector(All)/getOuterHTML/getAttributes/
  getBoxModel/getContentQuads/getNodeForLocation/resolveNode/focus`,
  `Input.dispatchMouseEvent/dispatchKeyEvent/insertText`,
  `Emulation.setDeviceMetricsOverride`, lifecycle-ish events on navigate
  (`Page.domContentEventFired`, `Page.loadEventFired`, `Network.*`,
  `Runtime.consoleAPICalled`, `Log.entryAdded`).
- Stubs/no-ops to replace: `Runtime.getProperties` returns empty arrays;
  `Performance.getMetrics` returns `[]`; most `*.enable/disable` return `{}`;
  `Network.setExtraHTTPHeaders`/`emulateNetworkConditions`,
  `Security.setIgnoreCertificateErrors`, `Fetch.*` return `{}` without effect;
  `Schema.getDomains` lists fewer domains than `/json/protocol` advertises;
  no flattened-session routing beyond the current `sessionId` parameter handling;
  no `Runtime.executionContextCreated/Destroyed`, `exceptionThrown` (as distinct
  events), `DOM.documentUpdated`, or Network body/redirect-chain fidelity.

## Design decisions

1. **Embed V8 via `rusty_v8`, feature-gated.** Add an optional `v8` Cargo feature and a
   `javascript_engine` config (`"boa"` | `"v8"`, default `"boa"` initially). Rationale:
   direct isolate/handle control, no assumptions from a full runtime distribution, and
   the existing thread/channel skeleton maps 1:1. `deno_core` is the fallback option
   only if the spike shows unacceptable glue cost; it brings ops/permissions machinery
   Nexium does not need.
2. **One isolate per existing JS thread.** Persistent page sessions keep their
   dedicated thread; workers keep theirs. No isolate is ever touched from two threads.
   Cross-thread traffic remains the existing channels; V8 handles never cross threads
   (only IDs, strings, and JSON values do).
3. **Nexium DevTools is built from scratch — clean-room CDP, no V8 inspector, no
   Chromium code.** The DevTools Protocol server is first-party Nexium code, written
   from the public CDP specification and our own `ApiService` session/target model:
   discovery endpoints, WebSocket transport, flattened sessions, command registry,
   dispatch, events, and (in Phase 9) a small Nexium-owned DevTools frontend served
   by Nexium itself. We do **not** enable V8's built-in inspector (it would fight
   Nexium's target/session/auth model and endpoint ownership) and we do **not** reuse
   Chromium or DevTools-frontend source. Wire compatibility with CDP clients is the
   goal; code provenance stays ours.
4. **Real object identity for Runtime/DOM.** Introduce stable opaque IDs:
   - Runtime remote object IDs: `obj-<n>` mapped to rooted V8 `Global<Object>` handles
     (plus a small cache with eviction; `releaseObject(s)` actually drops them).
   - DOM node IDs: the existing `NodeId` index, made session-stable and validated
     against the current document revision; `DOM.resolveNode` returns the Runtime
     object ID for the same node so `Runtime.callFunctionOn` operates on the real
     object instead of the current querySelector shim.
5. **No silent capability lies.** `/json/protocol`, `Schema.getDomains`, and
   `Browser.getVersion` are generated from one registry of actually-implemented
   commands. Unimplemented commands return `-32601` (method not found), never `{}`.
   The advertised protocol version stays `1.3` only while the implemented subset is
   honestly described by the registry; `jsVersion` reports the real engine
   (`Boa <version>` or `V8 <version>`).
6. **Process isolation is out of scope and must be said so.** V8 in-process raises the
   memory-corruption blast radius versus Boa. Mitigations in this plan: heap limits,
   watchdog termination, no host callbacks that trust JS-provided pointers, and the
   existing token/loopback/SSRF posture. A sandboxed-process design is a separate
   future programme (see Phase 8 remaining gaps).

---

## Phase 0 — Spike and decision gate (1–2 days)

- [ ] Add `rusty_v8` behind feature `v8`; verify it builds and links on every release
      matrix target (`.github/workflows/release.yml`: linux x64/arm64, darwin
      x64/arm64, win32 x64) using prebuilt static archives. Record the pinned
      `rusty_v8`/V8 version and binary-size delta.
- [ ] Verify the current development device class (aarch64 Linux, low memory):
      prebuilt availability, link time, and idle RSS of an empty isolate. If aarch64
      Linux must build V8 from source, that target stays on Boa (conditional
      compilation) — decide explicitly, do not discover it at release time.
- [ ] Confirm the exact APIs needed exist in the pinned version: isolate creation,
      `Context`, script compile/run, module compile/link/instantiate/evaluate,
      microtask checkpoint control, `Isolate::terminate_execution`, heap limits,
      `Global`/`Persistent` handles, typed arrays, BigInt, promise rejection events.
- [ ] Gate: a hello-world V8 isolate evaluates `1+1`, runs a module with top-level
      await, and is terminated mid-infinite-loop by the watchdog. No integration yet.

## Phase 1 — Engine abstraction over the current skeleton

Goal: Boa and V8 both sit behind one internal interface; all existing tests pass on Boa.

- [ ] Introduce `src/engine/javascript/engine.rs`:
  - `EngineHost` trait (implemented per backend): `new_context(options)`,
    `eval(code, name) -> Result<JsOutcome, JsFailure>`,
    `eval_module(...)`, `perform_microtasks()`, `terminate()`,
    value conversion (`to_json`, `to_string`), object-ID registry operations.
  - Internal value model `JsValue`-agnostic enum for cross-thread results
    (undefined/null/bool/number/string/bigint/object-id/array/typed-array bytes),
    replacing direct Boa types at session boundaries.
- [ ] Thread the existing `ScriptSession`/`SessionCommand` flow through the trait:
  Evaluate/Key/Text/Layout/Scroll/Snapshot/Event commands unchanged externally.
- [ ] Config: `javascript_engine: String` (`"boa"` default now) in `src/config.rs` +
  `config/default.toml`; `javascript_heap_limit_mb` (default 0 = V8 default) and
  `javascript_max_runtime_ms` redefined as a hard watchdog budget (Phase 3).
- [ ] PAC evaluation (`networking/pac.rs`) stays on Boa in this phase (documented);
  it is not page JavaScript and must not block the migration.

Gate: full existing JavaScript suites green on Boa through the abstraction.

## Phase 2 — Minimal V8 backend (core language + globals)

Goal: a V8 session that can load a page, run classic + module scripts, timers,
console, location/navigator, and `Runtime.evaluate` — with no DOM bindings yet.

- [ ] `src/engine/javascript/v8_backend.rs` (feature-gated): isolate + context setup,
      global installation mirroring `install_globals` order in `mod.rs`
      (console, timers, navigator, location/screen, storage stubs), script
      compile/run with source URLs, exception → message/stack formatting,
      microtask checkpoints after every host-dispatched task.
- [ ] Event-loop pump parity: timers (`setTimeout/setInterval`, rAF 16 ms model)
      driven by the existing host loop; promises settle only at checkpoints the host
      controls, matching current `drain_ready` semantics.
- [ ] Modules: V8 module API wired to the existing resolver (import maps incl.
      `scopes`, dynamic-map re-read, CORS/MIME gates from `fetch.rs`/`modules.rs`
      remain host-side and engine-agnostic).
- [ ] Watchdog: a host thread holding `IsolateHandle` calls `terminate_execution`
      at `javascript_max_runtime_ms`; the JS thread observes termination exception,
      marks the session dead, and replies with the existing timeout error shape.
      Also apply heap limit from config. This replaces the Boa loop-limit-only model
      for V8 sessions (Boa sessions keep current semantics until removal).
- [ ] Object IDs v1: every non-primitive evaluate result gets an `obj-<n>` ID rooted
      in a bounded registry (LRU, e.g. 512 entries); `releaseObject` drops it.

Gate: `javascript_tests`, module tests, timer/promise tests pass with
`javascript_engine="v8"`; infinite loop is killed by watchdog within budget.

## Phase 3 — DOM and host bindings on V8

Goal: the full custom DOM/web-platform surface on V8, file by file, in dependency
order. Each step keeps Boa green and adds V8 parity tests.

1. `dom.rs` — Document/Node/Element/HTML* prototypes, collections (live/static),
   selectors (`matches/closest`), style (`CSSStyleDeclaration`), geometry
   (`getBoundingClientRect` against published layout + scroll), `readyState`
   (lifecycle already implemented host-side; dispatch stays in `mod.rs`).
2. `events.rs` — Event/EventTarget/capture-bubble/`on*` properties, trusted flag,
   keyboard/mouse/input event factories incl. composition fields when IME lands.
3. `webapi.rs` — storage (quota-enforced), `navigator.permissions` surface,
   `structuredClone` (now backed by V8's serializer where possible — a genuine
   upgrade over the JSON codec), Blob/File/FormData, matchMedia, history/location.
4. `fetch.rs` — fetch/XHR on V8 promises with existing CORS/MIME gates; streaming
   bodies and true abort become implementable here because the network future can be
   owned by host tasks while V8 only tracks promise settlement (separate slice).
5. `canvas.rs` — Canvas2D bindings and `ImageData` typed-array interop.
6. `observers.rs` — Mutation/Intersection/Resize observers over published layout.
7. `indexeddb.rs` — IDB on V8 values; structured-clone codec upgrade lands here.
8. `workers.rs` — worker isolates reuse the backend; `fetch`/`importScripts`
   (already implemented on Boa) ported; nested workers remain a later slice.
9. `websockets.rs` — binary/subprotocol support ported.

Binding rules: host objects are thin wrappers storing `NodeId`/state indexes;
every JS→host call validates receiver identity and document revision; no raw
pointers cross the boundary; finalizers only drop registry entries.

Gate: the full `tests/javascript_*`, `gap_*` JS suites pass on **both** engines
(feature-matrix CI job), plus new V8-only tests for BigInt, typed arrays, Proxy,
generators/async iteration smoke cases Boa handled differently.

## Phase 4 — CDP core: discovery, targets, sessions

Goal: a standards-shaped connection surface.

- [ ] Single command/event registry (`src/api/cdp.rs` refactor or new
      `src/api/cdp_registry.rs`) driving dispatch, `Schema.getDomains`,
      `/json/protocol`, and tests. Remove hand-maintained duplicate lists.
- [ ] `Browser.getVersion` reports real product/jsVersion/protocol; `/json/version`
      exposes `webSocketDebuggerUrl` for the browser endpoint.
- [ ] Targets: browser-level WebSocket (`/devtools/browser`) with flattened sessions
      (`Target.attachToTarget {flatten:true}` → per-session `sessionId` routing),
      `Target.getTargets/getTargetInfo/createTarget/closeTarget/activateTarget/
      setDiscoverTargets/setAutoAttach/detachFromTarget` with real target lifecycle
      tied to `ApiService` sessions (owner-checked like every other transport).
- [ ] `\u200b/json/new|close|activate` keep working for simple clients; IDs are the
      same target IDs used by flattened sessions.
- [ ] AuthN/Z: CDP sockets require the same bearer model as REST (`api_token` /
      per-agent tokens) when configured; unauthenticated non-loopback binds remain
      refused. Target IDs are unguessable per session and owner-scoped.

Gate: raw-WebSocket test client can list targets, attach flattened, and detach.

## Phase 5 — Runtime domain (real objects)

- [ ] `Runtime.enable/disable` with `executionContextCreated/Destroyed` events
      (default context per page; worker contexts when workers exist).
- [ ] `Runtime.evaluate`: `expression`, `returnByValue`, `awaitPromise`,
      `objectGroup`, `includeCommandLineAPI` (expose a minimal `inspect()`/`$x`
      `CommandLineAPI` only if cheap), `contextId`, `byObjectId` for `this`,
      `generatePreview`, real `exceptionDetails` (text, line, stack), `replMode`
      best-effort.
- [ ] `Runtime.callFunctionOn` on real object IDs (DOM nodes and JS objects),
      `returnByValue`, `arguments` (by value/objectId), `thisObjectId`.
- [ ] `Runtime.getProperties` with real descriptors/preview, `queryObjects` if cheap,
      `releaseObject`/`releaseObjectGroup` with registry eviction.
- [ ] `Runtime.consoleAPICalled` (existing event, now with args/execution context),
      `Runtime.exceptionThrown`, `Runtime.bindingCalled` only if bindings are added.
- [ ] `Runtime.runIfWaitingForDebugger`/`disable` honest no-ops only where the
      protocol allows; everything else `-32601`.

Gate: Puppeteer-core `page.evaluate` with object handles, `$eval`, and console
capture works against a local fixture page.

## Phase 6 — Page, DOM, Input, Emulation domains

- [ ] **Page**: `enable/disable` event discipline (`frameStartedLoading/Navigated/
      StoppedLoading`, `domContentEventFired`, `loadEventFired`, `lifecycleEvent`),
      `navigate` (frameId/errorText), `reload` options, `getFrameTree`,
      `getNavigationHistory` + `navigateToHistoryEntry`, `getLayoutMetrics`
      (layout/visual viewport + content size from real layout/scroll),
      `captureScreenshot` (format jpeg/png/webp, quality, clip+scale, origin
      viewport/document, `fromSurface`, `captureBeyondViewport`), cookies via the
      existing jar, `bringToFront`, `close`, `setLifecycleEventsEnabled`,
      `add/removeScriptToEvaluateOnNewDocument` if the script pipeline supports it
      cleanly.
- [ ] **DOM**: `getDocument` (depth/pierce honesty), `describeNode`, `querySelector
      (All)`, `getOuterHTML`, `getAttributes/modifyDOM` only if mutation commands
      are implemented for real, `getBoxModel`, `getContentQuads`,
      `getNodeForLocation`, `resolveNode` (real Runtime IDs), `focus`,
      `scrollIntoViewIfNeeded`, `requestChildNodes` best-effort, `documentUpdated`
      on mutation batches, `setAttributeValue/removeAttribute` behind the same
      mutation path as JS setters.
- [ ] **Input**: `dispatchMouseEvent` (press/release/move/wheel, buttons/modifiers/
      clickCount), `dispatchKeyEvent` (rawKeyDown/keyDown/keyUp/char, modifiers,
      windowsVirtualKeyCode), `insertText`, `dispatchTouchEvent` mapped to the
      existing pointer path, `setIgnoreInputEvents`.
- [ ] **Emulation**: `setDeviceMetricsOverride` (viewport + deviceScaleFactor via
      screenshot scale), `clearDeviceMetricsOverride`,
      `setUserAgentOverride`, `setTimezoneOverride` only if the host clock supports
      it honestly, `setGeolocationOverride` deferred with the permissions slice.

Gate: Puppeteer-core `goto`, screenshot, click/type, and `$eval` smoke test passes.

## Phase 7 — Network, Storage, Security, Performance, Log

- [ ] **Network**: `enable/disable` with `requestWillBeSent` (requestId, loaderId,
      initiator, redirect chain), `requestWillBeSentExtraInfo`,
      `responseReceived(+ExtraInfo)`, `dataReceived`, `loadingFinished/Failed`
      (errorText, canceled), `getResponseBody` for buffered text bodies,
      `setCacheDisabled`, `clearBrowserCache`, `setExtraHTTPHeaders` (actually
      applied in `HttpClient`), `emulateNetworkConditions` (latency/throttle at the
      host fetch layer), `setBypassServiceWorker` honest no-op only if documented.
      Interception is `Fetch` domain (Phase 8), not Network hacks.
- [ ] **Storage**: `getCookies/setCookies/clearDataForOrigin` on the real jar,
      `getUsageAndQuota/getQuota` from storage accounting (quota slice landed),
      `localStorage/sessionStorage` clearing per origin.
- [ ] **Security**: `setIgnoreCertificateErrors` wired to the TLS client policy or
      `-32601` until it can be honest; `certificateError` events deferred.
- [ ] **Performance**: `enable/getMetrics` from real counters (JS heap used,
      document/preload parse times where measurable), `setTimeDomain`.
- [ ] **Log**: `enable/disable`, `entryAdded` from console + network errors
      (already partially emitted; unify sources).

Gate: Network events observed by a raw CDP client for a 3-resource page; response
bodies retrievable for text resources.

## Phase 8 — Fetch interception, workers/frames, Inspector-adjacent domains

- [ ] **Fetch**: `enable/disable`, `requestPaused` with continueRequest/
      failRequest/fulfillRequest against the existing `RequestInterceptor` API;
      pattern matching on URL/method/resource type.
- [ ] **Workers/frames**: `Target.setAutoAttach` for OOP workers when nested
      workers land; `ServiceWorker` domain only if a service-worker engine exists
      (currently none — keep `-32601`).
- [ ] **Inspector/HeapProfiler/Profiler**: honest `-32601` unless a real backend is
      built; do not stub-return success. (V8 CPU/heap profilers via `rusty_v8`
      inspector-adjacent APIs are a research spike, not a commitment.)
- [ ] **CSS domain**: `getComputedStyleForNode` over the existing computed-style
      producer; rule matching deferred.

Gate: request interception test mutates a response body seen by page JS.

## Phase 9 — Hardening, conformance, release

- [ ] **Client conformance**: scripted smoke suites with `puppeteer-core` (connect
      over browser WS, launch-equivalent flow) and a minimal Playwright CDP attach
      check; record exactly which client features work/fail in `docs/PROTOCOLS.md`.
- [ ] **Protocol conformance**: generated `protocol.json` diffed in CI against the
      registry (advertised == implemented); contract tests for every advertised
      command (unknown → `-32601`, bad params → `-32602`, session errors).
- [ ] **Abuse cases**: evaluate flood, giant return values, cyclic objects,
      detached nodes, cross-agent target access (must 404), unauthenticated socket
      when tokens configured, watchdog kill during module load and during timers.
- [ ] **Performance/memory**: isolate RSS per tab, screenshot+eval latency,
      heap-limit enforcement test; document expected overhead vs Boa.
- [ ] **Nexium DevTools frontend (built from scratch)**: a small first-party web UI
      served by Nexium itself (static assets owned by this repo, no Chromium or
      DevTools-frontend code) speaking our CDP WebSocket: target picker, Console
      (evaluate/log), Elements (DOM tree + box model), Network (request list), and
      Performance (metrics). It is a client of our protocol like any other — useful
      dogfood for Phases 4–8, shipped after the protocol core is stable.
- [ ] **Packaging**: CI matrix builds both engines; release notes state engine,
      V8 version, binary-size delta, and that Boa remains available via config.
      npm package unchanged (it ships the platform binary via GitHub releases).
- [ ] **Default flip**: after two clean release cycles on V8, switch the config
      default to `v8`; keep `boa` selectable for one more cycle, then remove Boa
      (and its PAC usage migrates to V8 or a minimal regex-free PAC subset).

## Workstreams and sequencing

W1 **Runtime core** (Phases 1–2): engine trait, V8 backend skeleton, watchdog,
modules. Owns new `engine.rs`/`v8_backend.rs` + `javascript/mod.rs` seams.
W2 **Bindings** (Phase 3): dom/events/webapi/fetch/canvas/observers/IDB/workers/
websockets — sequential sub-slices, one file-family at a time.
W3 **CDP core+Runtime** (Phases 4–5): registry, targets/sessions, Runtime objects.
W4 **CDP domains** (Phases 6–8): Page/DOM/Input/Emulation, Network/Storage/
Security/Performance/Log, Fetch.
W5 **Conformance/release/frontend** (Phase 9): client smokes, abuse tests, docs,
packaging, and the from-scratch Nexium DevTools frontend.

W3 can start against the Boa backend (CDP is engine-agnostic above `ApiService`);
W4 builds on W3's registry. W2 is the long pole and gates the default flip, not CDP
progress.

## Risks and mitigations

| Risk | Mitigation |
|---|---|
| `rusty_v8` prebuilts missing for a release target (esp. aarch64 Linux) | Phase 0 gate per-target; feature stays opt-in; Boa fallback per-target via cfg. |
| Unsafe handle lifetimes / GC collecting host-referenced objects | Strict `ContextScope` discipline per task; rooted `Global` registry only for CDP-visible objects; fuzz conversion paths. |
| Isolate thread affinity violated by background agents | Handles never leave the JS thread; IDs + JSON only on channels (existing model). |
| Microtask/promise ordering divergence vs Boa suites | Parity test matrix per engine; explicit checkpoints at the same pump points as `drain_ready` today. |
| Watchdog-terminated sessions wedged | Termination exception path marks session dead; host replies with timeout error; new session unaffected. |
| Memory blow-up with many tabs | Heap limit config, idle isolate teardown with tab close (already the lifecycle), RSS budget test. |
| CDP clients stricter than our subset (Playwright) | Honest registry + `-32601`; conformance smokes record exact failures; no fake `{}` successes. |
| Security: CDP + V8 increase attack surface | Token auth unchanged, loopback rules unchanged, owner-scoped targets, SSRF policy unchanged; document in-process risk. |

## Out of scope

- Chromium-site completeness: no Blink layout/paint, no real Chrome profile,
  no extension/background-page targets, no service workers.
- V8 built-in inspector endpoint or Chromium/DevTools-frontend reuse (Nexium
  DevTools is built from scratch; see design decision 3).
- Process sandboxing (separate programme; see ROADMAP Phase 8).
- `Inspector`, `HeapProfiler`, `Profiler`, `Tracing` domains beyond honest errors.
- Removing Boa in the same release that introduces V8.

## Definition of done

- `javascript_engine="v8"` passes the full JS test matrix; `cargo build` (parent)
  green on all release targets with the `v8` feature.
- Puppeteer-core smoke (connect, goto a local fixture, evaluate, `$eval`,
  screenshot, input) passes against the browser WebSocket endpoint.
- `/json/protocol` output is generated from the registry and matches dispatch
  behaviour in contract tests; no advertised command is a silent no-op.
- Watchdog kills an infinite loop within budget and the session errors cleanly.
- The from-scratch Nexium DevTools frontend connects over our CDP WebSocket and
  exercises Console/Elements/Network/Performance against a fixture page.
- Docs (`PROTOCOLS.md`, `STATUS.md`, `ROADMAP.md`) describe engines, CDP coverage,
  limits, and client compatibility honestly.
