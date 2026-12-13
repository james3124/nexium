use base64::Engine as _;
use image::{Rgba, RgbaImage};
use nexium::engine::css::Viewport;
use nexium::{Browser, Config, RenderOptions};

async fn render(html: &str, width: f32, height: f32) -> RgbaImage {
    let browser = Browser::new(Config::default());
    let page = browser
        .load_html("https://effects.test/", html)
        .expect("page");
    let rendered = browser
        .render(
            &page,
            RenderOptions {
                viewport: Viewport { width, height },
                ..RenderOptions::default()
            },
        )
        .await
        .expect("render");
    rendered.image
}

fn pixel(image: &RgbaImage, x: u32, y: u32) -> Rgba<u8> {
    *image.get_pixel(x.min(image.width() - 1), y.min(image.height() - 1))
}

const WHITE: Rgba<u8> = Rgba([255, 255, 255, 255]);
const RED: Rgba<u8> = Rgba([255, 0, 0, 255]);
const GREEN: Rgba<u8> = Rgba([0, 255, 0, 255]);
const BLUE: Rgba<u8> = Rgba([0, 0, 255, 255]);

#[tokio::test]
async fn outer_shadow_paints_at_offset_and_not_without_shadow() {
    let with_shadow = render(
        "<style>body{margin:0}#b{width:50px;height:50px;background:#ffffff;\
         box-shadow:20px 20px 0 0 #ff0000}</style><div id=b></div>",
        200.0,
        150.0,
    )
    .await;
    // Inside the offset shadow shape (20..70, 20..70), outside the box.
    assert_eq!(pixel(&with_shadow, 60, 60), RED);
    // The box interior itself shows its own background, not the shadow.
    assert_eq!(pixel(&with_shadow, 10, 10), WHITE);

    let without_shadow = render(
        "<style>body{margin:0}#b{width:50px;height:50px;background:#ffffff}</style><div id=b></div>",
        200.0,
        150.0,
    )
    .await;
    assert_eq!(pixel(&without_shadow, 60, 60), WHITE);

    let none_shadow = render(
        "<style>body{margin:0}#b{width:50px;height:50px;background:#ffffff;\
         box-shadow:none}</style><div id=b></div>",
        200.0,
        150.0,
    )
    .await;
    assert_eq!(pixel(&none_shadow, 60, 60), WHITE);
}

#[tokio::test]
async fn shadow_color_may_come_first_and_offset_may_be_unitless_zero() {
    let image = render(
        "<style>body{margin:0}#b{width:40px;height:40px;background:#ffffff;\
         box-shadow:#ff0000 15px 0}</style><div id=b></div>",
        200.0,
        100.0,
    )
    .await;
    // Shadow shape is (15..55, 0..40); (50, 20) is outside the box.
    assert_eq!(pixel(&image, 50, 20), RED);
    assert_eq!(pixel(&image, 10, 20), WHITE);
}

#[tokio::test]
async fn shadow_is_masked_under_a_transparent_background() {
    let image = render(
        "<style>body{margin:0}#b{width:50px;height:50px;\
         box-shadow:20px 20px 0 0 #ff0000}</style><div id=b></div>",
        200.0,
        150.0,
    )
    .await;
    // (30, 30) is inside both the border box and the shadow shape; with a
    // transparent background the shadow must not show through the box.
    assert_eq!(pixel(&image, 30, 30), WHITE);
    assert_eq!(pixel(&image, 60, 60), RED);
}

#[tokio::test]
async fn spread_widens_the_shadow() {
    let spread = render(
        "<style>body{margin:0}#b{width:50px;height:50px;background:#ffffff;\
         box-shadow:0 0 0 10px #ff0000}</style><div id=b></div>",
        200.0,
        150.0,
    )
    .await;
    // Shape expanded to (-10..60, -10..60): (55, 25) is just outside the box.
    assert_eq!(pixel(&spread, 55, 25), RED);

    let no_spread = render(
        "<style>body{margin:0}#b{width:50px;height:50px;background:#ffffff;\
         box-shadow:0 0 0 0 #ff0000}</style><div id=b></div>",
        200.0,
        150.0,
    )
    .await;
    assert_eq!(pixel(&no_spread, 55, 25), WHITE);
}

#[tokio::test]
async fn blur_widens_and_softens_the_shadow() {
    let blurred = render(
        "<style>body{margin:0}#b{width:40px;height:40px;background:#ffffff;\
         box-shadow:60px 0 0 10px #ff0000}</style><div id=b></div>",
        250.0,
        120.0,
    )
    .await;
    // Shadow shape spans x=50..110. Well inside it the shadow is solid.
    assert_eq!(pixel(&blurred, 80, 20), RED);
    // Hard edge for zero blur: just past the shape there is nothing.
    assert_eq!(pixel(&blurred, 115, 20), WHITE);

    let soft = render(
        "<style>body{margin:0}#b{width:40px;height:40px;background:#ffffff;\
         box-shadow:60px 0 20px 10px #ff0000}</style><div id=b></div>",
        250.0,
        120.0,
    )
    .await;
    // With a 20px blur the falloff reaches past the shape edge: (115, 20) is
    // partially covered (pinkish), and the interior is still solid red.
    let edge = pixel(&soft, 115, 20);
    assert_eq!(
        edge[0], 255,
        "blurred edge should stay red-dominant: {edge:?}"
    );
    assert!(
        edge[1] > 0 && edge[1] < 250,
        "blurred edge should be blended: {edge:?}"
    );
    assert_eq!(pixel(&soft, 80, 20), RED);
}

#[tokio::test]
async fn multiple_shadows_paint_each_colour() {
    let image = render(
        "<style>body{margin:0}#b{width:40px;height:40px;background:#ffffff;\
         box-shadow:60px 0 0 0 #ff0000, 0 60px 0 0 #0000ff}</style><div id=b></div>",
        200.0,
        180.0,
    )
    .await;
    assert_eq!(pixel(&image, 80, 20), RED);
    assert_eq!(pixel(&image, 20, 80), BLUE);
}

#[tokio::test]
async fn inset_shadow_paints_inside_the_border_box() {
    // Offset inset shadow: the shape moves right, leaving a strip on the left.
    let offset = render(
        "<style>body{margin:0}#b{width:80px;height:80px;background:#ffffff;\
         box-shadow:inset 10px 0 0 0 #ff0000}</style><div id=b></div>",
        200.0,
        150.0,
    )
    .await;
    assert_eq!(pixel(&offset, 5, 40), RED);
    assert_eq!(pixel(&offset, 30, 40), WHITE);

    // Positive spread shrinks the inset shape, framing the inside edges.
    let framed = render(
        "<style>body{margin:0}#b{width:80px;height:80px;background:#ffffff;\
         box-shadow:inset 0 0 0 10px #00ff00}</style><div id=b></div>",
        200.0,
        150.0,
    )
    .await;
    assert_eq!(pixel(&framed, 5, 40), GREEN);
    assert_eq!(pixel(&framed, 40, 40), WHITE);
}

#[tokio::test]
async fn shadow_shape_follows_border_radius() {
    let image = render(
        "<style>body{margin:0}#b{width:50px;height:50px;background:#ffffff;\
         border-radius:25px;box-shadow:20px 0 0 0 #ff0000}</style><div id=b></div>",
        200.0,
        120.0,
    )
    .await;
    // Shadow shape is (20..70, 0..50) with 25px corners: the corner pixel
    // (68, 2) is rounded away, while the right edge middle (69, 25) is solid.
    assert_eq!(pixel(&image, 68, 2), WHITE);
    assert_eq!(pixel(&image, 69, 25), RED);
}

#[tokio::test]
async fn rotate_90deg_moves_painted_pixels() {
    let rotated = render(
        "<style>body{margin:0}#b{width:80px;height:20px;background:#ff0000;\
         transform:rotate(90deg)}</style><div id=b></div>",
        200.0,
        150.0,
    )
    .await;
    // The 80x20 box centred at (40, 10) becomes 20 wide x 80 tall centred at
    // the same point, spanning y=-30..50.
    assert_eq!(pixel(&rotated, 40, 40), RED, "below the original box");
    assert_eq!(
        pixel(&rotated, 10, 10),
        WHITE,
        "left end of the original box"
    );

    let plain = render(
        "<style>body{margin:0}#b{width:80px;height:20px;background:#ff0000}</style><div id=b></div>",
        200.0,
        150.0,
    )
    .await;
    assert_eq!(pixel(&plain, 10, 10), RED);
    assert_eq!(pixel(&plain, 40, 40), WHITE);
}

#[tokio::test]
async fn rotate_45deg_moves_painted_pixels() {
    let rotated = render(
        "<style>body{margin:0}#b{width:80px;height:20px;background:#ff0000;\
         transform:rotate(45deg)}</style><div id=b></div>",
        200.0,
        150.0,
    )
    .await;
    // Centre + R45*(30, 0) ~= (61, 31) lies along the rotated long axis.
    assert_eq!(pixel(&rotated, 61, 31), RED);
    // The original right end (75, 10) is outside the rotated box.
    assert_eq!(pixel(&rotated, 75, 10), WHITE);
}

#[tokio::test]
async fn rotate_accepts_rad_and_turn_angles() {
    let turn = render(
        "<style>body{margin:0}#b{width:80px;height:20px;background:#ff0000;\
         transform:rotate(0.25turn)}</style><div id=b></div>",
        200.0,
        150.0,
    )
    .await;
    assert_eq!(pixel(&turn, 40, 40), RED);
    assert_eq!(pixel(&turn, 10, 10), WHITE);

    let rad = render(
        "<style>body{margin:0}#b{width:80px;height:20px;background:#ff0000;\
         transform:rotate(1.5708rad)}</style><div id=b></div>",
        200.0,
        150.0,
    )
    .await;
    assert_eq!(pixel(&rad, 40, 40), RED);
    assert_eq!(pixel(&rad, 10, 10), WHITE);
}

#[tokio::test]
async fn rotate_moves_a_replaced_image() {
    use std::io::Cursor;

    use image::{ImageFormat, RgbaImage as Img};

    let mut source = Img::new(2, 2);
    for px in source.pixels_mut() {
        *px = Rgba([255, 0, 0, 255]);
    }
    let mut png = Cursor::new(Vec::new());
    source.write_to(&mut png, ImageFormat::Png).unwrap();
    let encoded = base64::engine::general_purpose::STANDARD.encode(png.into_inner());
    let html = format!(
        "<style>body{{margin:0}}img{{width:80px;height:20px;\
         transform:rotate(90deg)}}</style><img src=\"data:image/png;base64,{encoded}\">"
    );
    let rotated = render(&html, 200.0, 150.0).await;
    assert_eq!(pixel(&rotated, 40, 40), RED, "image rotated below its box");
    assert_eq!(
        pixel(&rotated, 10, 10),
        WHITE,
        "original image corner vacated"
    );
}
