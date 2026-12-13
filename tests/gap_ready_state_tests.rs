use nexium::engine::css::Viewport;
use nexium::{Browser, Config};

fn browser() -> Browser {
    Browser::new(Config::default())
}

fn body_attribute(page: &nexium::Page, name: &str) -> Option<String> {
    let body = page.select("body").unwrap().unwrap();
    page.document.get_attribute(body, name).map(str::to_owned)
}

#[test]
fn ready_state_is_loading_during_parse_time_script() {
    let page = browser()
        .load_html(
            "https://js.test/",
            r#"<body><p id="out"></p><script>
  document.body.setAttribute("data-parse-state", document.readyState);
  document.body.setAttribute("data-parse-is-loading", String(document.readyState === "loading"));
</script></body>"#,
        )
        .unwrap();
    assert_eq!(
        body_attribute(&page, "data-parse-state").as_deref(),
        Some("loading")
    );
    assert_eq!(
        body_attribute(&page, "data-parse-is-loading").as_deref(),
        Some("true")
    );
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
}

#[test]
fn ready_state_is_loading_during_module_script() {
    let page = browser()
        .load_html(
            "https://js.test/",
            r#"<body><p id="out"></p><script type="module">
  document.body.setAttribute("data-module-state", document.readyState);
</script></body>"#,
        )
        .unwrap();
    assert_eq!(
        body_attribute(&page, "data-module-state").as_deref(),
        Some("loading"),
        "errors={:?}",
        page.script_errors
    );
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
}

#[test]
fn ready_state_is_interactive_in_dom_content_loaded_handler() {
    let page = browser()
        .load_html(
            "https://js.test/",
            r#"<body><p id="out"></p><script>
  document.addEventListener("DOMContentLoaded", function () {
    document.body.setAttribute("data-dcl-state", document.readyState);
  });
</script></body>"#,
        )
        .unwrap();
    assert_eq!(
        body_attribute(&page, "data-dcl-state").as_deref(),
        Some("interactive")
    );
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
}

#[test]
fn ready_state_is_complete_in_load_handler_and_post_load_evaluate() {
    let page = browser()
        .load_html(
            "https://js.test/",
            r#"<body><p id="out"></p><script>
  document.addEventListener("load", function () {
    document.body.setAttribute("data-load-state", document.readyState);
  });
</script></body>"#,
        )
        .unwrap();
    assert_eq!(
        body_attribute(&page, "data-load-state").as_deref(),
        Some("complete")
    );
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);

    let mut session = nexium::PageSession::new(
        page,
        Viewport {
            width: 640.0,
            height: 480.0,
        },
    );
    let value = session.evaluate("document.readyState").unwrap();
    assert_eq!(value.as_str(), Some("complete"));
}

#[test]
fn ready_state_transitions_in_order_loading_interactive_complete() {
    let page = browser()
        .load_html(
            "https://js.test/",
            r#"<body><p id="out"></p><script>
  var order = [document.readyState];
  document.addEventListener("DOMContentLoaded", function () {
    order.push(document.readyState);
  });
  document.addEventListener("load", function () {
    order.push(document.readyState);
    document.body.setAttribute("data-order", order.join(","));
  });
</script></body>"#,
        )
        .unwrap();
    let observed = body_attribute(&page, "data-order").expect("transition order recorded");
    assert_eq!(observed, "loading,interactive,complete");
    let parts: Vec<&str> = observed.split(',').collect();
    let loading = parts.iter().position(|part| *part == "loading").unwrap();
    let interactive = parts
        .iter()
        .position(|part| *part == "interactive")
        .unwrap();
    let complete = parts.iter().position(|part| *part == "complete").unwrap();
    assert!(
        loading < interactive && interactive < complete,
        "{observed}"
    );
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
}

#[test]
fn readystatechange_records_interactive_then_complete_with_new_state() {
    let page = browser()
        .load_html(
            "https://js.test/",
            r#"<body><p id="out"></p><script>
  var rsc = [];
  document.addEventListener("readystatechange", function (event) {
    rsc.push(event.type + ":" + document.readyState + ":" + String(event.target === document));
    if (document.readyState === "complete") {
      document.body.setAttribute("data-rsc", rsc.join("|"));
    }
  });
</script></body>"#,
        )
        .unwrap();
    let observed = body_attribute(&page, "data-rsc").expect("readystatechange sequence recorded");
    assert_eq!(
        observed,
        "readystatechange:interactive:true|readystatechange:complete:true"
    );
    let interactive = observed.find("interactive").unwrap();
    let complete = observed.find("complete").unwrap();
    assert!(interactive < complete, "{observed}");
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
}

#[test]
fn readystatechange_fires_for_listener_and_onreadystatechange_property() {
    let page = browser()
        .load_html(
            "https://js.test/",
            r#"<body><p id="out"></p><script>
  var viaListener = [];
  var viaProperty = [];
  document.addEventListener("readystatechange", function () {
    viaListener.push(document.readyState);
    if (document.readyState === "complete") {
      document.body.setAttribute("data-rsc-listener", viaListener.join(","));
    }
  });
  document.onreadystatechange = function () {
    viaProperty.push(document.readyState);
    if (document.readyState === "complete") {
      document.body.setAttribute("data-rsc-property", viaProperty.join(","));
    }
  };
</script></body>"#,
        )
        .unwrap();
    assert_eq!(
        body_attribute(&page, "data-rsc-listener").as_deref(),
        Some("interactive,complete")
    );
    assert_eq!(
        body_attribute(&page, "data-rsc-property").as_deref(),
        Some("interactive,complete")
    );
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
}

#[test]
fn readystatechange_precedes_dom_content_loaded_and_load() {
    let page = browser()
        .load_html(
            "https://js.test/",
            r#"<body><p id="out"></p><script>
  var log = [document.readyState];
  document.addEventListener("readystatechange", function () {
    log.push("rsc:" + document.readyState);
  });
  document.addEventListener("DOMContentLoaded", function () {
    log.push("dcl:" + document.readyState);
  });
  document.addEventListener("load", function () {
    log.push("load:" + document.readyState);
    document.body.setAttribute("data-lifecycle-order", log.join(","));
  });
</script></body>"#,
        )
        .unwrap();
    assert_eq!(
        body_attribute(&page, "data-lifecycle-order").as_deref(),
        Some("loading,rsc:interactive,dcl:interactive,rsc:complete,load:complete")
    );
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
}
