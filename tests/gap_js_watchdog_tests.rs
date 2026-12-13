//! Hard wall-clock termination for JavaScript evaluation/load.
//!
//! Sessions whose scripts exceed `javascript_max_runtime_ms` must
//! error within budget + bounded grace (`max(250ms, 25% of budget)`)
//! instead of hanging the host. With the 200ms budget used here the
//! watchdog bound is 450ms; the assertions below use a generous 3s
//! ceiling so a loaded host cannot flake, while still proving the
//! call returned instead of hanging forever (a broken watchdog would
//! hang the suite rather than fail an assertion).

use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use nexium::engine::css::Viewport;
use nexium::{Browser, Config, PageSession};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Busy loop with enough work per iteration that Boa's 10M
/// loop-iteration limit cannot fire before the 450ms watchdog
/// (200ms budget + 250ms grace); this exercises the watchdog path,
/// not the loop limit. The abandoned runtime thread keeps spinning
/// until it does hit that limit, then exits because the dead
/// session's sender was dropped.
const BUSY_LOOP: &str = "var s = 0; while (true) { \
    s += Math.sqrt(s + 1); s += Math.sqrt(s + 2); s += Math.sqrt(s + 3); }";

/// Serializes the wedging tests so at most one abandoned busy-loop
/// thread spins at a time on small hosts.
static WEDGE_LOCK: Mutex<()> = Mutex::new(());

fn wedge_lock() -> MutexGuard<'static, ()> {
    WEDGE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn small_browser() -> Browser {
    Browser::new(Config {
        javascript_max_runtime_ms: 200,
        ..Config::default()
    })
}

fn viewport() -> Viewport {
    Viewport {
        width: 640.0,
        height: 480.0,
    }
}

fn errors_contain_timeout(errors: &[String]) -> bool {
    errors.iter().any(|error| {
        let lower = error.to_lowercase();
        lower.contains("timed out") || lower.contains("timeout")
    })
}

#[test]
fn wedged_evaluate_times_out_and_session_stays_dead() {
    let _wedged = wedge_lock();
    let browser = small_browser();
    let page = browser
        .load_html(
            "https://js-watchdog.test/",
            "<body><p id=\"out\">before</p></body>",
        )
        .unwrap();
    let mut session = PageSession::new(page, viewport());
    // Normal evaluation works under the small budget first.
    assert_eq!(session.evaluate("1 + 1").unwrap().as_f64(), Some(2.0));

    let started = Instant::now();
    let result = session.evaluate(BUSY_LOOP);
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(3),
        "wedged evaluate did not return within bound: {elapsed:?}"
    );
    let error = result
        .expect_err("wedged evaluate must return Err, not hang or succeed")
        .to_string();
    assert!(
        error.to_lowercase().contains("timed out"),
        "timeout error must be clear, got: {error}"
    );
    assert!(
        errors_contain_timeout(&session.page().script_errors),
        "page must record the timeout, got: {:?}",
        session.page().script_errors
    );

    // Dead session: the same timeout error comes back immediately,
    // without touching the wedged thread again.
    let started = Instant::now();
    let second = session.evaluate("1 + 1");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "dead-session evaluate must fail immediately"
    );
    let second_error = second
        .expect_err("dead session must keep returning the timeout error")
        .to_string();
    assert!(
        second_error.to_lowercase().contains("timed out"),
        "dead-session error must replay the timeout, got: {second_error}"
    );

    // Creating a new PageSession over the dead runtime snapshot path
    // must also return promptly (snapshot on a dead session is None).
    let started = Instant::now();
    let _fresh = PageSession::new(session.page().clone(), viewport());
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "PageSession over a dead session must not hang"
    );
}

#[test]
fn wedged_evaluate_does_not_poison_a_new_browser() {
    let _wedged = wedge_lock();
    let browser = small_browser();
    let page = browser
        .load_html(
            "https://js-watchdog.test/",
            "<body><p id=\"out\">x</p></body>",
        )
        .unwrap();
    let mut session = PageSession::new(page, viewport());
    let started = Instant::now();
    let result = session.evaluate(BUSY_LOOP);
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "wedged evaluate did not return within bound"
    );
    assert!(result.is_err(), "wedged evaluate must error");
    drop(session);
    drop(browser);

    // A brand-new Browser/page still loads and evaluates correctly:
    // the wedged thread is abandoned, not host-poisoning.
    let browser = Browser::new(Config::default());
    let page = browser
        .load_html(
            "https://js-watchdog.test/",
            "<body><p id=\"out\">waiting</p><script>\
             document.getElementById('out').textContent = 'alive';\
             </script></body>",
        )
        .unwrap();
    let out = page.select("#out").unwrap().unwrap();
    assert_eq!(page.document.text_content(out), "alive");
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);

    let mut session = PageSession::new(page, viewport());
    assert_eq!(session.evaluate("40 + 2").unwrap().as_f64(), Some(42.0));
}

#[test]
fn busy_loop_page_load_returns_fallback_page() {
    let _wedged = wedge_lock();
    let browser = small_browser();
    let html = format!("<body><p id=\"target\">x</p><script>{BUSY_LOOP}</script></body>");
    let started = Instant::now();
    let page = browser
        .load_html("https://js-watchdog.test/", &html)
        .unwrap();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(3),
        "busy-loop load did not return within bound: {elapsed:?}"
    );
    // Existing panic-fallback shape: empty document + recorded error,
    // and no persistent session left behind.
    assert!(
        errors_contain_timeout(&page.script_errors),
        "fallback page must record the timeout, got: {:?}",
        page.script_errors
    );
    assert!(!page.has_script_runtime());
    assert!(page.select("#target").unwrap().is_none());
}

async fn spawn_busy_server() -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let _ = stream.read(&mut buf).await;
                let body = format!(
                    "<html><body><p id=\"target\">x</p><script>{BUSY_LOOP}</script></body></html>"
                );
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    addr
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn busy_loop_async_page_load_returns_fallback_page() {
    let _wedged = wedge_lock();
    let addr = spawn_busy_server().await;
    let browser = small_browser();
    let started = Instant::now();
    let page = browser.open(&format!("http://{addr}/busy")).await.unwrap();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(3),
        "busy-loop async load did not return within bound: {elapsed:?}"
    );
    assert!(
        errors_contain_timeout(&page.script_errors),
        "fallback page must record the timeout, got: {:?}",
        page.script_errors
    );
    assert!(!page.has_script_runtime());
    assert!(page.select("#target").unwrap().is_none());
}

#[test]
fn normal_evaluate_and_timers_work_under_default_budget() {
    let browser = Browser::new(Config::default());
    let page = browser
        .load_html(
            "https://js-watchdog.test/",
            "<body><p id=\"out\"></p><script>\
             Promise.resolve().then(() => {\
               document.getElementById('out').textContent = 'promise';\
               setTimeout(() => {\
                 document.getElementById('out').setAttribute('data-timer', '1');\
               }, 0);\
             });\
             </script></body>",
        )
        .unwrap();
    let out = page.select("#out").unwrap().unwrap();
    assert_eq!(page.document.text_content(out), "promise");
    assert_eq!(page.document.get_attribute(out, "data-timer"), Some("1"));
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);

    let mut session = PageSession::new(page, viewport());
    assert_eq!(session.evaluate("1 + 1").unwrap().as_f64(), Some(2.0));
    assert_eq!(
        session
            .evaluate("document.getElementById('out').textContent = 'evaluated'")
            .unwrap()
            .as_str(),
        Some("evaluated")
    );
    let out = session.page().select("#out").unwrap().unwrap();
    assert_eq!(session.page().document.text_content(out), "evaluated");
    assert!(session.page().script_errors.is_empty());
}
