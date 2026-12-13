//! Phase 8 gap coverage: `box-shadow` computed-style serialization and
//! rotate-aware `transform` matrix serialization via `PageSession::evaluate`.

use nexium::engine::css::Viewport;
use nexium::{Browser, Config, PageSession};

const VIEWPORT: Viewport = Viewport {
    width: 800.0,
    height: 600.0,
};

fn session_for(url: &str, html: &str) -> PageSession {
    let browser = Browser::new(Config::default());
    let page = browser.load_html(url, html).unwrap();
    PageSession::new(page, VIEWPORT)
}

fn evaluated_string(session: &mut PageSession, code: &str) -> String {
    let value = session.evaluate(code).unwrap();
    value
        .as_str()
        .unwrap_or_else(|| panic!("expected string from `{code}`, got {value:?}"))
        .to_owned()
}

fn computed_property(session: &mut PageSession, id: &str, property: &str) -> String {
    evaluated_string(
        session,
        &format!(
            "getComputedStyle(document.getElementById('{id}')).getPropertyValue('{property}')"
        ),
    )
}

fn computed_camel(session: &mut PageSession, id: &str, camel_case: &str) -> String {
    evaluated_string(
        session,
        &format!("getComputedStyle(document.getElementById('{id}')).{camel_case}"),
    )
}

#[test]
fn box_shadow_single_inset_layer_serializes_offsets_blur_spread_and_color() {
    let mut session = session_for(
        "http://test.local/phase8-box-shadow-single",
        r#"<html><head><style>
  #target { box-shadow: inset 2px 3px 4px 5px rgb(255, 0, 0); width: 100px; height: 50px; }
</style></head><body><div id="target">x</div></body></html>"#,
    );

    let via_get_property = computed_property(&mut session, "target", "box-shadow");
    assert_eq!(via_get_property, "inset 2px 3px 4px 5px rgb(255, 0, 0)");
    for token in ["inset", "2px", "3px", "4px", "5px", "rgb(255, 0, 0)"] {
        assert!(
            via_get_property.contains(token),
            "box-shadow {via_get_property:?} must contain {token:?}"
        );
    }
    assert_eq!(
        computed_camel(&mut session, "target", "boxShadow"),
        via_get_property
    );
}

#[test]
fn box_shadow_absent_and_explicit_none_serialize_as_none() {
    let mut session = session_for(
        "http://test.local/phase8-box-shadow-none",
        r#"<html><head><style>
  #plain { width: 100px; height: 50px; }
  #none-el { box-shadow: none; width: 100px; height: 50px; }
</style></head><body><div id="plain">x</div><div id="none-el">y</div></body></html>"#,
    );

    for id in ["plain", "none-el"] {
        assert_eq!(
            computed_property(&mut session, id, "box-shadow"),
            "none",
            "{id}"
        );
        assert_eq!(
            computed_camel(&mut session, id, "boxShadow"),
            "none",
            "{id}"
        );
    }
}

#[test]
fn box_shadow_multiple_layers_and_current_color_resolve_to_element_color() {
    let mut session = session_for(
        "http://test.local/phase8-box-shadow-layers",
        r#"<html><head><style>
  #multi {
    color: rgb(0, 128, 255);
    box-shadow: 1px 2px, inset 3px 4px 5px 6px currentColor;
    width: 100px; height: 50px;
  }
</style></head><body><div id="multi">x</div></body></html>"#,
    );

    // The first layer omits a color (defaults to currentColor) and omits
    // blur/spread (0px); the second names currentColor explicitly. Both
    // resolve to the element color rgb(0, 128, 255).
    let expected = "1px 2px 0px 0px rgb(0, 128, 255), inset 3px 4px 5px 6px rgb(0, 128, 255)";
    assert_eq!(
        computed_property(&mut session, "multi", "box-shadow"),
        expected
    );
    assert_eq!(computed_camel(&mut session, "multi", "boxShadow"), expected);
}

#[test]
fn transform_rotation_is_reflected_in_matrix_serialization() {
    let mut session = session_for(
        "http://test.local/phase8-transform-rotate",
        r#"<html><head><style>
  #rot { transform: rotate(90deg); width: 100px; height: 50px; }
  #rot-scale { transform: rotate(90deg) scale(2); width: 100px; height: 50px; }
  #moved { transform: translate(10px, 20px) scale(2, 3); width: 100px; height: 50px; }
  #plain { width: 100px; height: 50px; }
</style></head><body>
  <div id="rot">r</div><div id="rot-scale">rs</div><div id="moved">m</div><div id="plain">p</div>
</body></html>"#,
    );

    assert_eq!(
        computed_property(&mut session, "rot", "transform"),
        "matrix(0, 1, -1, 0, 0, 0)"
    );
    assert_eq!(
        computed_camel(&mut session, "rot", "transform"),
        "matrix(0, 1, -1, 0, 0, 0)"
    );
    assert_eq!(
        computed_property(&mut session, "rot-scale", "transform"),
        "matrix(0, 2, -2, 0, 0, 0)"
    );
    // Existing scalar behaviour is preserved when there is no rotation.
    assert_eq!(
        computed_property(&mut session, "moved", "transform"),
        "matrix(2, 0, 0, 3, 10, 20)"
    );
    assert_eq!(
        computed_property(&mut session, "plain", "transform"),
        "none"
    );
}

#[test]
fn existing_computed_style_keys_are_still_present() {
    let mut session = session_for(
        "http://test.local/phase8-computed-regression",
        r#"<html><head><style>
  #target {
    color: rgb(1, 2, 3);
    background-color: rgb(4, 5, 6);
    font-size: 20px;
    opacity: 0.5;
    width: 120px; height: 40px;
    box-shadow: 2px 2px rgb(7, 8, 9);
    transform: rotate(90deg);
  }
</style></head><body><div id="target">x</div></body></html>"#,
    );

    let expected = [
        ("display", "block"),
        ("position", "static"),
        ("visibility", "visible"),
        ("color", "rgb(1, 2, 3)"),
        ("background-color", "rgb(4, 5, 6)"),
        ("font-size", "20px"),
        // `css_number` formats non-integers with three decimal places.
        ("opacity", "0.500"),
        ("width", "120px"),
        ("height", "40px"),
        ("box-shadow", "2px 2px 0px 0px rgb(7, 8, 9)"),
        ("transform", "matrix(0, 1, -1, 0, 0, 0)"),
    ];
    for (property, value) in expected {
        assert_eq!(
            computed_property(&mut session, "target", property),
            value,
            "getPropertyValue('{property}')"
        );
    }
    assert_eq!(
        computed_camel(&mut session, "target", "backgroundColor"),
        "rgb(4, 5, 6)"
    );
    assert_eq!(
        computed_camel(&mut session, "target", "boxShadow"),
        "2px 2px 0px 0px rgb(7, 8, 9)"
    );
}
