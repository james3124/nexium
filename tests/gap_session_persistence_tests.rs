//! Persistence of page interaction state (focus incl. `:focus-visible`,
//! selection, pending navigation) across recreated `PageSession`s and
//! across separate `Browser` calls (which recreate the session per call).

mod common;

use common::spawn_test_server;
use nexium::engine::css::Viewport;
use nexium::interaction::Navigation;
use nexium::{AccessibilityNode, Browser, Config, PageSession};

const VIEWPORT: Viewport = Viewport {
    width: 800.0,
    height: 600.0,
};

fn session(page: nexium::Page) -> PageSession {
    PageSession::new(page, VIEWPORT)
}

/// Recreate a session the way separate API calls do: capture the state
/// from the old session, rebuild from its page, restore the state.
fn recreate(mut session: PageSession) -> (PageSession, nexium::interaction::PageSessionState) {
    let state = session.capture_state();
    let page = session.into_page();
    let mut next = PageSession::new(page, VIEWPORT);
    next.restore_state(state.clone());
    (next, state)
}

fn background(session: &PageSession, selector: &str) -> (u8, u8, u8) {
    let node = session.page().select(selector).unwrap().unwrap();
    let style = session.layout().style(node).expect("style for node");
    (
        style.background_color.r,
        style.background_color.g,
        style.background_color.b,
    )
}

fn border_top(session: &PageSession, selector: &str) -> (u8, u8, u8) {
    let node = session.page().select(selector).unwrap().unwrap();
    let style = session.layout().style(node).expect("style for node");
    (
        style.border_color.top.r,
        style.border_color.top.g,
        style.border_color.top.b,
    )
}

/// `:focus` paints the background red; `:focus-visible` paints the
/// border green (blue by default), so the two are independently visible.
const FOCUS_PAGE: &str = r#"<html><head><style>
  body { margin: 0; }
  #btn { position: absolute; left: 10px; top: 10px; width: 100px; height: 40px; background-color: #0000ff; border: 2px solid #0000ff; }
  #btn:focus { background-color: #ff0000; }
  #btn:focus-visible { border-color: #00ff00; }
</style></head><body>
  <button id="btn">Press</button>
</body></html>"#;

fn center(session: &PageSession, selector: &str) -> (f32, f32) {
    let node = session.page().select(selector).unwrap().unwrap();
    let info = session.element_info(node).expect("element geometry");
    (
        info.rect.x + info.rect.width / 2.0,
        info.rect.y + info.rect.height / 2.0,
    )
}

#[tokio::test]
async fn pointer_focus_without_focus_visible_survives_recreation() {
    let browser = Browser::new(Config::default());
    let page = browser
        .load_html("http://test.local/ptr-focus", FOCUS_PAGE)
        .unwrap();
    let mut session = session(page);
    let button = session.page().select("#btn").unwrap().unwrap();
    let button_index = session.element_info(button).unwrap().node;

    let (x, y) = center(&session, "#btn");
    session.click(x, y);
    assert_eq!(session.focused_node(), Some(button));
    assert!(
        !session.focus_visible(),
        "pointer focus is not focus-visible"
    );
    assert_eq!(background(&session, "#btn"), (255, 0, 0), ":focus applies");
    assert_eq!(
        border_top(&session, "#btn"),
        (0, 0, 255),
        ":focus-visible must not match pointer focus"
    );

    let (next, state) = recreate(session);
    assert!(!state.focus_visible);
    assert_eq!(state.focus, Some(button));
    let restored = next.page().select("#btn").unwrap().unwrap();
    assert_eq!(
        next.element_info(restored).unwrap().node,
        button_index,
        "focused node identity survives recreation"
    );
    assert_eq!(next.focused_node(), Some(restored));
    assert!(
        !next.focus_visible(),
        "pointer focus_visible=false must survive capture/restore"
    );
    assert_eq!(
        background(&next, "#btn"),
        (255, 0, 0),
        ":focus still matches"
    );
    assert_eq!(
        border_top(&next, "#btn"),
        (0, 0, 255),
        ":focus-visible still must not match after restore"
    );
}

#[tokio::test]
async fn keyboard_focus_visible_survives_recreation() {
    let browser = Browser::new(Config::default());
    let page = browser
        .load_html("http://test.local/kbd-focus", FOCUS_PAGE)
        .unwrap();
    let mut session = session(page);

    session.press_key("Tab");
    let button = session.page().select("#btn").unwrap().unwrap();
    assert_eq!(session.focused_node(), Some(button));
    assert!(session.focus_visible(), "keyboard focus is focus-visible");
    assert_eq!(background(&session, "#btn"), (255, 0, 0));
    assert_eq!(
        border_top(&session, "#btn"),
        (0, 255, 0),
        ":focus-visible matches keyboard focus"
    );

    let (next, state) = recreate(session);
    assert!(state.focus_visible);
    let restored = next.page().select("#btn").unwrap().unwrap();
    assert_eq!(next.focused_node(), Some(restored));
    assert!(
        next.focus_visible(),
        "keyboard focus_visible=true must survive capture/restore"
    );
    assert_eq!(background(&next, "#btn"), (255, 0, 0));
    assert_eq!(
        border_top(&next, "#btn"),
        (0, 255, 0),
        ":focus-visible still matches after restore"
    );
}

#[tokio::test]
async fn selection_survives_recreation_and_typing_clears_it() {
    let browser = Browser::new(Config::default());
    let page = browser
        .load_html(
            "http://test.local/selection",
            r#"<html><head><style>
  body { margin: 0; }
  #ce { position: absolute; left: 10px; top: 10px; width: 200px; height: 40px; }
</style></head><body>
  <div id="ce" contenteditable="true">start</div>
</body></html>"#,
        )
        .unwrap();
    let mut session = session(page);
    let (x, y) = center(&session, "#ce");
    session.click(x, y);
    let selection = session.select_text(0, 3).expect("selection");
    assert_eq!((selection.start, selection.end), (0, 3));
    assert_eq!(session.selection(), Some(selection));

    let (mut next, state) = recreate(session);
    assert_eq!(state.selection, Some(selection));
    assert_eq!(
        next.selection(),
        Some(selection),
        "selection must survive session recreation"
    );

    next.type_text("!");
    assert_eq!(
        next.selection(),
        None,
        "typing in the new session clears the restored selection"
    );
}

#[tokio::test]
async fn pending_navigation_survives_recreation_at_session_level() {
    let browser = Browser::new(Config::default());
    let page = browser
        .load_html(
            "http://test.local/pending-link",
            r#"<html><head><style>
  body { margin: 0; }
  #l { position: absolute; left: 10px; top: 10px; width: 120px; height: 20px; }
</style></head><body>
  <a id="l" href="http://test.local/next">next</a>
</body></html>"#,
        )
        .unwrap();
    let mut session = session(page);
    let (x, y) = center(&session, "#l");
    session.click(x, y);
    let expected = Navigation {
        url: "http://test.local/next".to_owned(),
        method: "GET".to_owned(),
        body: None,
    };
    assert_eq!(session.pending_navigation(), Some(&expected));

    let (next, state) = recreate(session);
    assert_eq!(state.pending_navigation.as_ref(), Some(&expected));
    assert_eq!(
        next.pending_navigation(),
        Some(&expected),
        "pending navigation must survive session recreation"
    );

    // Enter-submit produces pending navigation through the same field.
    let page = browser
        .load_html(
            "http://test.local/pending-form",
            r#"<html><head><style>body { margin: 0; }</style></head><body>
  <form id="f" action="http://test.local/submit" method="get">
    <input id="name" name="name" value="Alice">
  </form>
</body></html>"#,
        )
        .unwrap();
    let mut session = PageSession::new(page, VIEWPORT);
    let (x, y) = center(&session, "#name");
    session.click(x, y);
    session.press_key("Enter");
    let submitted = session
        .pending_navigation()
        .expect("Enter submit navigation")
        .clone();
    assert_eq!(submitted.method, "GET");
    assert!(submitted.url.contains("name=Alice"), "{}", submitted.url);

    let (next, _) = recreate(session);
    assert_eq!(
        next.pending_navigation(),
        Some(&submitted),
        "Enter-submit pending navigation must survive session recreation"
    );
}

#[tokio::test]
async fn script_driven_focus_is_captured_and_restored() {
    let browser = Browser::new(Config::default());
    let page = browser
        .load_html("http://test.local/script-focus", FOCUS_PAGE)
        .unwrap();
    let mut session = session(page);
    let button = session.page().select("#btn").unwrap().unwrap();

    session
        .evaluate("document.getElementById('btn').focus()")
        .expect("focus() evaluation");
    assert_eq!(session.focused_node(), Some(button));
    assert_eq!(background(&session, "#btn"), (255, 0, 0));

    let (next, state) = recreate(session);
    assert_eq!(state.focus, Some(button));
    let restored = next.page().select("#btn").unwrap().unwrap();
    assert_eq!(
        next.focused_node(),
        Some(restored),
        "script-driven focus must survive capture/restore via the probe"
    );
    assert_eq!(background(&next, "#btn"), (255, 0, 0), ":focus reapplies");
}

fn find_focused<'a>(
    node: &'a AccessibilityNode,
    predicate: impl Fn(&AccessibilityNode) -> bool + Copy,
) -> Option<&'a AccessibilityNode> {
    if node.focused && predicate(node) {
        return Some(node);
    }
    node.children
        .iter()
        .find_map(|child| find_focused(child, predicate))
}

#[tokio::test]
async fn browser_focus_survives_across_calls() {
    let addr = spawn_test_server().await;
    let mut browser = Browser::new(Config::default());
    browser.set_viewport(800, 600).unwrap();
    browser
        .open_tab(&format!("http://{addr}/interact"))
        .await
        .unwrap();

    let input = browser.element("#name").unwrap().expect("input");
    browser
        .click(
            input.rect.x + input.rect.width / 2.0,
            input.rect.y + input.rect.height / 2.0,
        )
        .unwrap();

    // Separate call: recreates the session, so a focused textbox in the
    // tree proves the tab restored the stored focus.
    let tree = browser.accessibility_tree().unwrap();
    let focused = find_focused(&tree, |node| node.role == "textbox")
        .expect("input must still be focused in a later Browser call");
    assert_eq!(focused.name.as_deref(), Some("Name"));
}

#[tokio::test]
async fn browser_pending_navigation_survives_across_calls() {
    let addr = spawn_test_server().await;
    let mut browser = Browser::new(Config::default());
    browser.set_viewport(800, 600).unwrap();
    browser
        .open_tab(&format!("http://{addr}/interact"))
        .await
        .unwrap();

    let link = browser.element("#link").unwrap().expect("link");
    browser.click(link.rect.x + 5.0, link.rect.y + 5.0).unwrap();

    let expected_url = format!("http://{addr}/two");
    let pending = browser
        .pending_navigation()
        .expect("pending navigation stored on the tab after click");
    assert_eq!(pending.url, expected_url);
    assert_eq!(pending.method, "GET");
    assert_eq!(pending.body, None);

    // A separate Browser call recreates the page session; the pending
    // navigation must be restored into it and stored back afterwards.
    let snapshot = browser.dom_snapshot().unwrap();
    assert!(snapshot.html.contains("id=\"link\""));
    assert_eq!(
        browser.pending_navigation(),
        Some(Navigation {
            url: expected_url,
            method: "GET".to_owned(),
            body: None,
        }),
        "pending navigation must survive across Browser calls"
    );
    // Peeking does not consume it.
    assert!(browser.pending_navigation().is_some());
}

#[tokio::test]
async fn browser_navigation_clears_stored_interaction_state() {
    let addr = spawn_test_server().await;
    let mut browser = Browser::new(Config::default());
    browser.set_viewport(800, 600).unwrap();
    browser
        .open_tab(&format!("http://{addr}/interact"))
        .await
        .unwrap();

    let link = browser.element("#link").unwrap().expect("link");
    browser.click(link.rect.x + 5.0, link.rect.y + 5.0).unwrap();
    assert!(browser.pending_navigation().is_some());

    browser
        .navigate(&format!("http://{addr}/one"))
        .await
        .unwrap();
    assert_eq!(
        browser.pending_navigation(),
        None,
        "navigation must clear stored pending navigation"
    );

    // Reload clears freshly stored state too: rebuild a pending
    // navigation on /interact, then reload.
    browser
        .navigate(&format!("http://{addr}/interact"))
        .await
        .unwrap();
    let link = browser.element("#link").unwrap().expect("link");
    browser.click(link.rect.x + 5.0, link.rect.y + 5.0).unwrap();
    assert!(browser.pending_navigation().is_some());
    browser.reload().await.unwrap();
    assert_eq!(
        browser.pending_navigation(),
        None,
        "reload must clear stored pending navigation"
    );
}
