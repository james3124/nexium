<div align="center">

<img src="assets/NexiumX.png" alt="NexiumX logo" width="280" />

# NexiumX

**The headless browser engine written from scratch, in Rust.**

No Chromium. No WebKit. No Playwright wrapper. The HTML parser, DOM, CSS
engine, layout, JavaScript runtime, networking and renderer are all
implemented in this repository.

[![npm](https://img.shields.io/npm/v/nexiumx)](https://www.npmjs.com/package/nexiumx)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-2024-orange?logo=rust)](https://www.rust-lang.org)

</div>

## Why another engine?

Because a headless browser is not a browser with the window hidden — it is a
different product with different constraints. NexiumX is built for servers,
crawlers and AI agents:

- **Independent implementation.** Nothing is delegated to an existing browser
  engine, so behavior is inspectable and the whole pipeline is in one language.
- **Headless first.** The primary outputs are DOM trees, structured snapshots,
  accessibility trees and PNG/JPEG screenshots — not a window.
- **Automation-native.** A persistent JavaScript runtime, viewport-bound input,
  REST API, WebSocket events and an MCP server ship in the same binary.
- **Embeddable.** Use the Rust crate directly, drive the CLI, or connect over
  HTTP/MCP from another process or language.
- **Honest scope.** Unsupported web-platform features are tracked explicitly in
  [docs/STATUS.md](docs/STATUS.md).

## Features

| Area | What works today |
|---|---|
| Parsing | WHATWG HTML tokenizer and tree builder, adoption agency, templates, SVG/MathML namespaces, charset detection |
| DOM | Arena-backed DOM, attributes and namespaces, selectors (combinators, `:nth-child`, `:not`, `:hover`), HTML serialization |
| CSS | Cascade/specificity, inheritance, variables, `calc`/`min`/`max`/`clamp`, `@media` with range syntax, `@supports`, `@import`, `@namespace` |
| Layout | Block/inline flow, margin collapsing, flexbox, basic grid, tables (colspan, rowspan, border-collapse, captions), positioning |
| Paint | Backgrounds, borders/radius, box shadows, text rasterization (bundled DejaVu), z-index, SVG shapes/gradients/patterns/filters, Canvas 2D with text (working tree) |
| JavaScript | Boa runtime, DOM/events (incl. `matches`/`closest`, import-map scopes), ES modules with imports and dynamic `import()`, observers, cookies/storage quotas, IndexedDB, Web Workers (working tree) |
| Networking | HTTP/1.1 + HTTP/2 over Rustls, redirects, cookies (SameSite), disk cache with revalidation, CONNECT/SOCKS5 proxies, `no_proxy`, SSRF checks |
| Interaction | Hit testing, mouse/keyboard events, `:hover`, Tab focus, form submission, contenteditable, accessibility tree, DOM snapshots |
| Vision | Layout-grounded text runs and element ranking, description-based find/click, phrase lookup and before/after diffs (REST + MCP) |
| Repositories | GitHub URL/shorthand parsing, bounded tree/read/navigate tools via REST + MCP, REST/raw backend and a browser-UI fallback backend |
| Control plane | REST + WebSocket + MCP (stdio, Streamable HTTP, legacy SSE), per-agent sessions, tokens, rate limits, audit log, native HTTPS |

## Quick start

### Install

Through npm (the launcher downloads a platform binary from GitHub Releases):

```bash
npm install --global nexiumx
nexium https://example.com --dump-dom
```

Or download a release archive directly:

| Platform | Archive |
|---|---|
| Linux x86_64 | `nexium-v0.8.4-linux-x64.tar.gz` |
| Linux arm64 | `nexium-v0.8.4-linux-arm64.tar.gz` |
| macOS arm64 | `nexium-v0.8.4-darwin-arm64.tar.gz` |
| macOS x86_64 | `nexium-v0.8.4-darwin-x64.tar.gz` |
| Windows x86_64 | `nexium-v0.8.4-win32-x64.tar.gz` |

```bash
curl -L -o nexium.tar.gz \
  https://github.com/james3124/nexium/releases/download/v0.8.4/nexium-v0.8.4-linux-x64.tar.gz
tar -xzf nexium.tar.gz
./nexium --version
```

Or build from source:

```bash
git clone https://github.com/james3124/nexium
cd nexium
cargo build --release
./target/release/nexium --help
```

### Fetch and inspect a page

```bash
nexium https://example.com                 # summary
nexium https://example.com --dump-html     # serialized DOM
nexium https://example.com --dump-dom      # indented tree
nexium https://example.com --selector "a"  # query elements
nexium https://example.com --json          # JSON summary
```

### Render screenshots

```bash
nexium https://example.com --screenshot page.png
nexium https://example.com --screenshot view.png --viewport 1280x720 --viewport-shot
nexium https://example.com --screenshot heading.png --element "h1"
```

### Run the MCP server

```bash
nexium --mcp                               # stdio transport
nexium --api --bind 127.0.0.1:9222         # REST + WebSocket + MCP over HTTP
```

MCP client configuration:

```json
{
  "mcpServers": {
    "nexium": {
      "command": "npx",
      "args": ["-y", "nexiumx", "--mcp"]
    }
  }
}
```

HTTP transports: `POST /mcp` (JSON-RPC), Streamable HTTP (`GET /mcp` SSE
stream, `DELETE /mcp`), and legacy `GET /mcp/sse` + `POST /mcp/message`.

### Tool calls

MCP servers expose `initialize`, `ping`, `tools/list` and `tools/call`:

```json
{"jsonrpc":"2.0","id":1,"method":"tools/call",
 "params":{"name":"browser_navigate","arguments":{"url":"https://example.com"}}}
```

The 19 `browser_*` tools: `browser_create`, `browser_close`,
`browser_navigate`, `browser_click`, `browser_type`, `browser_press`,
`browser_scroll`, `browser_hover`, `browser_screenshot`, `browser_snapshot`,
`browser_extract`, `browser_wait`, `browser_tabs`, `browser_switch_tab`,
`browser_session_save`, `browser_session_restore`, `browser_evaluate`,
`browser_network`, `browser_status`. Working-tree additions:
`browser_bookmarks_add/list/remove` and
`browser_downloads_add/list/remove/clear` (REST: `/browser/bookmarks/*`,
`/browser/downloads/*`).

Seven `vision_*` tools add layout-grounded automation: `vision_snapshot`,
`vision_analyze`, `vision_extract_text`, `vision_find_element`,
`vision_click_target`, `vision_act` and `vision_compare` (`snapshot` is a
callable alias of `vision_snapshot`). Find/click by description instead of a
selector:

```json
{"jsonrpc":"2.0","id":2,"method":"tools/call",
 "params":{"name":"vision_click_target",
           "arguments":{"description":"green Submit order button","execute":true,"verify":true}}}
```

`vision_act` does locate → disambiguate → scroll → act → verify in one call:

```json
{"jsonrpc":"2.0","id":3,"method":"tools/call",
 "params":{"name":"vision_act",
           "arguments":{"description":"Submit order button","action":"click","verify":true}}}
```

`action` is `click` (default), `hover` or `scroll_into_view`; tied candidates
and stale targets return `{ambiguous:true, executed:false}` without acting.

Seven `repo_*` tools add repository navigation: `repo_open`, `repo_tree`,
`repo_list`, `repo_read`, `repo_search`, `repo_navigate` and (working tree)
`repo_history`. They accept a
GitHub URL or `owner/repo@ref:path` shorthand, keep per-session history, and
return bounded, line-numbered file reads. The default `github` backend uses the
REST/raw endpoints (with optional `GITHUB_TOKEN`); `backend: "browser"` reads
the same repository through the browser UI as a fallback.

```json
{"jsonrpc":"2.0","id":4,"method":"tools/call",
 "params":{"name":"repo_open","arguments":{"repo":"owner/repo@main"}}}
```

Vision-based folder detection remains optional. Full
reference: [docs/REPOSITORIES.md](docs/REPOSITORIES.md).
`vision_snapshot`/`vision_analyze`/`vision_extract_text` accept `ocr_backend`
(`none` default, `glyph` opt-in for clean painted canvas/`<img>` text) and
`vision_find_element`/`vision_click_target`/`vision_act` accept `locator`
(`heuristic`/`default`); unknown values return a 400. `vision_extract_text`
always includes `ocr: [...]`. Results carry viewport coordinates,
`confidence`/`signals` and an optional `verification` diff (`ratio`,
`changed_regions`, `text_added`/`text_removed`, `success_hint`); `vision_compare`
returns `ratio`, `changed_regions` and text changes.

### REST control plane

```bash
curl -X POST http://127.0.0.1:9222/browser/create \
  -H 'Content-Type: application/json' \
  -d '{"url":"https://example.com"}'
# -> {"ok":true,"data":{"session_id":"sess-..."}}

curl -X POST http://127.0.0.1:9222/browser/snapshot \
  -H 'X-Nexium-Session: sess-...' \
  -H 'Content-Type: application/json' -d '{}'
```

Endpoints: `/health`, `/browser/{create,close,status,navigate,back,forward,
reload,click,type,press,scroll,hover,screenshot,snapshot,extract,evaluate,
tabs,tabs/create,tabs/close,tabs/switch,session/save,session/restore,network,
console,dom}`, `POST /browser/vision/{snapshot,analyze,extract-text,
find-element,click-target,act,compare}`, `POST /browser/repo/{open,tree,list,
read,search,navigate,history}`, `POST /browser/bookmarks/{add,list,remove}`,
`POST /browser/downloads/{add,list,remove,clear}`, `/memory` (process RSS/VSZ/threads + system memory),
`/ws`, `/v1/audit`, `/v1/admin/tokens*`. WebDriver and CDP adapters share the
same engine — see [docs/PROTOCOLS.md](docs/PROTOCOLS.md).

Responses use `{"ok":true,"data":...}` or structured errors. Authentication
uses `Authorization: Bearer <token>`; requests select an agent with
`X-Nexium-Agent` and a session with `X-Nexium-Session`. Browser-based MCP
inspectors are supported through loopback-origin CORS.

### WebDriver and CDP

Both browser-automation protocols are implemented in-process (no external
driver binary):

- **W3C WebDriver subset** — `GET /status`, `POST /session`, `WS /session`
  (WebDriver BiDi: session/browsingContext/script modules, navigation and
  network/log events),
  `DELETE /session/{id}`, `GET|POST /session/{id}/url`, `title`, `source`,
  `screenshot`, `POST element`/`elements` (CSS selector), element
  `click`/`text`/`value`, `execute/sync`, `back`/`forward`/`refresh`,
  `window`, `window/handles`, `timeouts`.
- **Chrome DevTools Protocol subset** — discovery at `/json/version`,
  `/json/list`, `/json/new`; WebSocket at `/devtools/page/{id}` and
  `/devtools/browser`. Domains: `Browser`, `Target` (list/create/close/
  attach, flattened sessions), `Page` (navigate/reload/captureScreenshot/
  getLayoutMetrics/getFrameTree/getNavigationHistory), `Runtime` (evaluate/
  callFunctionOn with objectIds), `DOM` (full tree, querySelector(All),
  outerHTML, attributes, box model, resolveNode/focus), `Input` (mouse,
  keys, insertText), `Emulation`, plus navigation-triggered `Network`
  events. Working tree: a CDP registry (71 dispatched commands — 41
  implemented/advertised, 25 stub, 5 unsupported `-32601`) generates
  `/json/protocol`; cargo verification pending. Full command matrix:
  [docs/PROTOCOLS.md](docs/PROTOCOLS.md).

```bash
# WebDriver
curl -X POST http://127.0.0.1:9222/session -d '{"capabilities":{}}'
curl http://127.0.0.1:9222/status

# CDP discovery
curl http://127.0.0.1:9222/json/version
curl -X PUT 'http://127.0.0.1:9222/json/new?url=https://example.com'
```

### HTTPS

```bash
nexium --api --bind 127.0.0.1:9222 \
  --tls-cert cert.pem --tls-key key.pem          # HTTPS on the bind port
nexium --api --bind 127.0.0.1:9222 \
  --tls-cert cert.pem --tls-key key.pem \
  --tls-bind 127.0.0.1:9443                      # HTTP + HTTPS together
```

The API port also accepts both schemes on one port (TLS is detected per
connection), so clients that upgrade to `https://` still connect.

## Use it as a library

```rust
use nexium::engine::css::Viewport;
use nexium::{Browser, Config, RenderOptions};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let browser = Browser::new(Config::default());
    let page = browser.open("https://example.com").await?;

    let rendered = browser
        .render(&page, RenderOptions {
            viewport: Viewport { width: 1280.0, height: 720.0 },
            ..RenderOptions::default()
        })
        .await?;

    rendered.save_png("page.png")?;
    println!("{} — {}", page.title().unwrap_or_default(), page.url);
    Ok(())
}
```

Interaction uses a viewport-bound session over a loaded page:

```rust
use nexium::engine::css::Viewport;
use nexium::{Browser, Config, PageSession};

let browser = Browser::new(Config::default());
let page = browser.open("https://example.com").await?;
let mut session = PageSession::new(page, Viewport { width: 1280.0, height: 720.0 });

session.click(100.0, 80.0);
session.type_text("hello");
session.scroll_by(0.0, 400.0);

let tree = session.accessibility_tree();
let snapshot = session.dom_snapshot();
```

## Architecture

```
src/
├── main.rs               CLI (inspect, screenshot, API/MCP servers)
├── api/                  Axum REST routes, sessions, WebSocket, TLS
├── mcp/                  MCP JSON-RPC handlers and tool schemas
├── engine/
│   ├── html/             tokenizer + tree builder
│   ├── dom/              arena DOM, selectors, serialization
│   ├── css/              tokenizer, parser, cascade, computed styles
│   ├── javascript/       Boa runtime, DOM/events, IndexedDB, canvas, workers
│   ├── layout/           block/inline/flex/grid/table layout
│   ├── paint/            CSS/SVG/canvas painting and glyph rasterization
│   └── text.rs           font loading and text measurement
├── networking/           HTTP(S) client, cookies, cache, proxies, SSRF
├── browser/              tabs, history, profiles, sessions
├── interaction/          viewport/scroll, hit testing, input, accessibility
├── storage/              atomic filesystem store, profiles
├── rendering/            render pipeline + screenshot encode/crop/diff
└── intelligence/         DOM dumps, visible text, layout-grounded vision index,
                          repository refs and github/browser backends
```

## Status and roadmap

NexiumX implements Phases 1–8 as documented, with explicit gaps tracked rather
than hidden:

- Runtime status, test coverage and known limitations:
  [docs/STATUS.md](docs/STATUS.md)
- Phase-by-phase delivery and remaining gaps:
  [docs/ROADMAP.md](docs/ROADMAP.md)
- Vision design, implementation status and remaining backends:
  [docs/VISION_PLAN.md](docs/VISION_PLAN.md)
- Repository tools, backends, auth and limits:
  [docs/REPOSITORIES.md](docs/REPOSITORIES.md)
- npm packaging and release workflow: [docs/NPM.md](docs/NPM.md)

Not implemented yet: CSS transitions/animations, subgrid, named grid
lines/areas, advanced SVG gradient transforms, HTTP/3, and full WPT
conformance. `translate`/`scale` transforms and paint-time `rotate()`
rasterisation (working tree), box shadows (working tree), floats, flex
column wrapping, grid `auto-fit`/`auto-fill` (plus column flow), limited SVG
filters, `getBoundingClientRect` and `getComputedStyle` are supported.
Web Storage is quota-bounded via `storage_quota_bytes` (default 5 MiB,
`0` disables; working tree).

## Development

```bash
cargo build --release
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

Tests run entirely in-process — no external network is required. The latest
working-tree batch passed its targeted suites; the parent integrated
test/clippy/fmt run is still pending, so no current total is claimed here.
A self-contained rendering demo is available:

```bash
cargo run --example render_demo   # writes /tmp/nexium-demo.png
```

## Contributing

Issues and pull requests are welcome. Please keep changes scoped, run the
checks above, and update [docs/STATUS.md](docs/STATUS.md) when behavior or
limitations change.

## License

[MIT](LICENSE). Bundled DejaVu fonts are covered by
`assets/fonts/LICENSE-DejaVu.txt`; third-party Rust crates retain their own
licenses.
