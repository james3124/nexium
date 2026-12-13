use image::{Rgba, RgbaImage};
use nexium::engine::css::Viewport;
use nexium::{Browser, Config, Page, RenderOptions, RenderedPage};

async fn render(html: &str, width: f32, height: f32) -> (Page, RenderedPage) {
    let browser = Browser::new(Config::default());
    let page = browser
        .load_html("https://canvas2d.test/", html)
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
    (page, rendered)
}

fn canvas_bitmap(page: &Page, selector: &str) -> RgbaImage {
    let node = page.select(selector).expect("selector").expect("node");
    page.canvases
        .get(&node)
        .cloned()
        .expect("canvas bitmap should be snapshotted")
}

fn pixel(image: &RgbaImage, x: u32, y: u32) -> Rgba<u8> {
    *image.get_pixel(x.min(image.width() - 1), y.min(image.height() - 1))
}

fn assert_transparent(image: &RgbaImage, x: u32, y: u32, what: &str) {
    let px = pixel(image, x, y);
    assert_eq!(
        px[3], 0,
        "{what} at ({x},{y}) should be transparent, got {px:?}"
    );
}

fn assert_painted(image: &RgbaImage, x: u32, y: u32, what: &str) {
    let px = pixel(image, x, y);
    assert!(
        px[3] > 200,
        "{what} at ({x},{y}) should be painted, got {px:?}"
    );
}

fn assert_color(image: &RgbaImage, x: u32, y: u32, expected: [u8; 3], what: &str) {
    let px = pixel(image, x, y);
    let close = |actual: u8, want: u8| (actual as i32 - want as i32).abs() <= 40;
    assert!(
        close(px[0], expected[0])
            && close(px[1], expected[1])
            && close(px[2], expected[2])
            && px[3] > 200,
        "{what} at ({x},{y}) should be near {expected:?}, got {px:?}"
    );
}

fn body_attr(page: &Page, name: &str) -> String {
    let body = page.select("body").unwrap().unwrap();
    page.document
        .get_attribute(body, name)
        .unwrap_or_else(|| panic!("missing {name}"))
        .to_owned()
}

#[tokio::test]
async fn bezier_quadratic_and_ellipse_fill_expected_pixels() {
    let html = r##"<style>body{margin:0}</style>
<canvas id=b width=100 height=80></canvas>
<canvas id=q width=100 height=80></canvas>
<canvas id=e width=100 height=80></canvas>
<script>
// Cubic: midpoint (t=0.5) of (10,70)-(10,10)-(90,10)-(90,70) is (50,25).
var b = document.getElementById('b').getContext('2d');
b.fillStyle = '#ff0000';
b.beginPath();
b.moveTo(10, 70);
b.bezierCurveTo(10, 10, 90, 10, 90, 70);
b.lineTo(10, 70);
b.closePath();
b.fill();

// Quadratic: midpoint of (10,70)-(50,0)-(90,70) is (50,35).
var q = document.getElementById('q').getContext('2d');
q.fillStyle = '#0000ff';
q.beginPath();
q.moveTo(10, 70);
q.quadraticCurveTo(50, 0, 90, 70);
q.lineTo(10, 70);
q.closePath();
q.fill();

// Ellipse centred (50,40), radii 30x15.
var e = document.getElementById('e').getContext('2d');
e.fillStyle = '#00ff00';
e.beginPath();
e.ellipse(50, 40, 30, 15, 0, 0, Math.PI * 2);
e.closePath();
e.fill();
</script>"##;
    let (page, _) = render(html, 140.0, 300.0).await;

    let bezier = canvas_bitmap(&page, "#b");
    assert_color(
        &bezier,
        50,
        50,
        [255, 0, 0],
        "bezier interior below midpoint",
    );
    assert_color(
        &bezier,
        50,
        35,
        [255, 0, 0],
        "bezier just below curve midpoint y=25",
    );
    assert_transparent(&bezier, 50, 10, "above bezier curve");
    assert_transparent(&bezier, 15, 15, "above bezier curve shoulder");

    let quad = canvas_bitmap(&page, "#q");
    assert_color(&quad, 50, 60, [0, 0, 255], "quadratic interior");
    assert_color(
        &quad,
        50,
        45,
        [0, 0, 255],
        "quadratic just below midpoint y=35",
    );
    assert_transparent(&quad, 50, 20, "above quadratic curve");

    let ellipse = canvas_bitmap(&page, "#e");
    assert_color(&ellipse, 50, 40, [0, 255, 0], "ellipse centre");
    assert_color(&ellipse, 50, 27, [0, 255, 0], "ellipse interior near top");
    assert_transparent(&ellipse, 50, 22, "outside ellipse top");
    assert_transparent(&ellipse, 85, 40, "outside ellipse right");
}

#[tokio::test]
async fn round_rect_corners_are_rounded_and_radii_forms_parse() {
    let html = r##"<style>body{margin:0}</style>
<canvas id=n width=100 height=80></canvas>
<canvas id=o width=100 height=80></canvas>
<canvas id=a width=100 height=80></canvas>
<script>
var n = document.getElementById('n').getContext('2d');
n.fillStyle = '#ff0000';
n.beginPath();
n.roundRect(10, 10, 80, 60, 15);
n.fill();

var o = document.getElementById('o').getContext('2d');
o.fillStyle = '#ff0000';
o.beginPath();
o.roundRect(10, 10, 80, 60, {x: 20, y: 10});
o.fill();

var a = document.getElementById('a').getContext('2d');
a.fillStyle = '#ff0000';
a.beginPath();
a.roundRect(10, 10, 80, 60, [30, 0, 0, 0]);
a.fill();
</script>"##;
    let (page, _) = render(html, 140.0, 300.0).await;

    let numeric = canvas_bitmap(&page, "#n");
    assert_color(&numeric, 50, 40, [255, 0, 0], "roundRect centre");
    assert_color(&numeric, 50, 11, [255, 0, 0], "roundRect top edge");
    assert_transparent(
        &numeric,
        12,
        12,
        "roundRect rounded corner (distance to corner centre > r)",
    );
    assert_transparent(&numeric, 10, 10, "roundRect extreme corner");
    assert_color(&numeric, 20, 20, [255, 0, 0], "roundRect inside corner arc");

    let object = canvas_bitmap(&page, "#o");
    assert_transparent(&object, 11, 11, "roundRect {x,y} corner outside ellipse");
    assert_color(&object, 45, 11, [255, 0, 0], "roundRect {x,y} top edge");

    let array = canvas_bitmap(&page, "#a");
    assert_transparent(&array, 12, 12, "roundRect array TL radius rounds only TL");
    assert_painted(
        &array,
        89,
        11,
        "roundRect array TR radius 0 keeps square corner",
    );
}

#[tokio::test]
async fn arc_to_paints_tangent_arc_and_leaves_corner_blank() {
    let html = r##"<style>body{margin:0}</style>
<canvas id=c width=120 height=120></canvas>
<canvas id=d width=120 height=80></canvas>
<script>
// Tangent geometry: from (60,60) via control (100,60) to (100,10) with
// r=20 gives tangent points (80,60) and (100,40), centre (80,40). The arc
// midpoint at 45 degrees is about (94,54); the corner (100,60) is cut off.
var ctx = document.getElementById('c').getContext('2d');
ctx.strokeStyle = '#ff0000';
ctx.lineWidth = 5;
ctx.beginPath();
ctx.moveTo(10, 60);
ctx.lineTo(60, 60);
ctx.arcTo(100, 60, 100, 10, 20);
ctx.lineTo(100, 10);
ctx.stroke();

// Degenerate radius 0 behaves as lineTo(control point).
var d = document.getElementById('d').getContext('2d');
d.strokeStyle = '#0000ff';
d.lineWidth = 3;
d.beginPath();
d.moveTo(10, 40);
d.arcTo(60, 40, 60, 10, 0);
d.lineTo(60, 10);
d.stroke();
</script>"##;
    let (page, _) = render(html, 160.0, 240.0).await;

    let bitmap = canvas_bitmap(&page, "#c");
    assert_color(&bitmap, 94, 54, [255, 0, 0], "arcTo arc midpoint pixel");
    assert_color(&bitmap, 80, 60, [255, 0, 0], "arcTo first tangent point");
    assert_color(&bitmap, 100, 40, [255, 0, 0], "arcTo second tangent point");
    assert_transparent(&bitmap, 99, 59, "arcTo control corner is cut off");

    let degenerate = canvas_bitmap(&page, "#d");
    assert_color(
        &degenerate,
        60,
        40,
        [0, 0, 255],
        "arcTo r=0 corner reached by lineTo",
    );
    assert_color(
        &degenerate,
        35,
        40,
        [0, 0, 255],
        "arcTo r=0 straight segment",
    );
}

#[tokio::test]
async fn clip_restricts_fill_and_save_restore_restores_it() {
    let html = r##"<style>body{margin:0}</style>
<canvas id=c width=100 height=100></canvas>
<canvas id=r width=100 height=100></canvas>
<script>
var ctx = document.getElementById('c').getContext('2d');
ctx.beginPath();
ctx.arc(50, 50, 30, 0, Math.PI * 2);
ctx.clip();
ctx.fillStyle = '#ff0000';
ctx.fillRect(0, 0, 100, 100);

var r = document.getElementById('r').getContext('2d');
r.fillStyle = '#ff0000';
r.fillRect(0, 0, 100, 100);
r.save();
r.beginPath();
r.arc(50, 50, 30, 0, Math.PI * 2);
r.clip();
r.fillStyle = '#0000ff';
r.fillRect(0, 0, 100, 100);
r.restore();
r.fillStyle = '#00ff00';
r.fillRect(0, 0, 10, 10);
</script>"##;
    let (page, _) = render(html, 140.0, 260.0).await;

    let clipped = canvas_bitmap(&page, "#c");
    assert_color(&clipped, 50, 50, [255, 0, 0], "clip circle centre filled");
    assert_color(&clipped, 50, 25, [255, 0, 0], "clip circle interior");
    assert_transparent(&clipped, 5, 5, "outside clip circle");
    assert_transparent(&clipped, 85, 50, "outside clip circle right");

    let restored = canvas_bitmap(&page, "#r");
    assert_color(
        &restored,
        50,
        50,
        [0, 0, 255],
        "second fill clipped to circle",
    );
    assert_color(
        &restored,
        5,
        5,
        [0, 255, 0],
        "restore removed clip so corner repainted green",
    );
    assert_color(
        &restored,
        95,
        95,
        [255, 0, 0],
        "outside circle keeps original red",
    );
}

#[tokio::test]
async fn get_and_put_image_data_round_trip_and_dirty_rect() {
    let html = r##"<style>body{margin:0}</style>
<canvas id=c width=40 height=40></canvas>
<script>
var ctx = document.getElementById('c').getContext('2d');
ctx.fillStyle = '#336699';
ctx.fillRect(0, 0, 40, 40);

var one = ctx.getImageData(5, 5, 1, 1);
document.body.setAttribute('data-w', String(one.width));
document.body.setAttribute('data-h', String(one.height));
document.body.setAttribute('data-r', String(one.data[0]));
document.body.setAttribute('data-g', String(one.data[1]));
document.body.setAttribute('data-b', String(one.data[2]));
document.body.setAttribute('data-a', String(one.data[3]));
document.body.setAttribute('data-clamped', String(one.data instanceof Uint8ClampedArray));

var oob = ctx.getImageData(-2, -2, 4, 4);
// pixel (0,0) of the result lies outside the canvas: transparent black.
// pixel (2,2) maps to canvas (0,0).
document.body.setAttribute('data-oob-a', String(oob.data[3]));
document.body.setAttribute('data-oob-r', String(oob.data[0]));
document.body.setAttribute('data-in-r', String(oob.data[(2 * 4 + 2) * 4]));

var src = ctx.getImageData(0, 0, 4, 4);
for (var i = 0; i < src.data.length; i += 4) {
  src.data[i] = 0; src.data[i + 1] = 255; src.data[i + 2] = 0; src.data[i + 3] = 255;
}
ctx.globalAlpha = 0.2;
ctx.putImageData(src, 20, 5);
ctx.globalAlpha = 1;

src.data[0] = 0; src.data[1] = 0; src.data[2] = 255; src.data[3] = 255;
for (var j = 4; j < src.data.length; j += 4) {
  src.data[j] = 0; src.data[j + 1] = 0; src.data[j + 2] = 255; src.data[j + 3] = 255;
}
ctx.putImageData(src, 0, 20, 1, 1, 2, 2);

ctx.putImageData({width: 2, height: 1, data: new Uint8ClampedArray([255, 255, 0, 255, 0, 255, 255, 255])}, 30, 30);
</script>"##;
    let (page, _) = render(html, 80.0, 80.0).await;
    let bitmap = canvas_bitmap(&page, "#c");

    assert_eq!(body_attr(&page, "data-w"), "1");
    assert_eq!(body_attr(&page, "data-h"), "1");
    assert_eq!(body_attr(&page, "data-r"), "51");
    assert_eq!(body_attr(&page, "data-g"), "102");
    assert_eq!(body_attr(&page, "data-b"), "153");
    assert_eq!(body_attr(&page, "data-a"), "255");
    assert_eq!(body_attr(&page, "data-clamped"), "true");
    assert_eq!(
        body_attr(&page, "data-oob-a"),
        "0",
        "out-of-bounds pixels are transparent"
    );
    assert_eq!(
        body_attr(&page, "data-oob-r"),
        "0",
        "out-of-bounds pixels are transparent black"
    );
    assert_eq!(
        body_attr(&page, "data-in-r"),
        "51",
        "in-bounds corner maps into the result"
    );

    assert_color(
        &bitmap,
        22,
        7,
        [0, 255, 0],
        "putImageData writes green tile (ignoring globalAlpha)",
    );
    // Dirty rect (1,1,2,2) at dest (0,20) writes dest x in 0..2, y in 20..22.
    assert_color(&bitmap, 0, 20, [0, 0, 255], "dirty rect writes its region");
    assert_color(
        &bitmap,
        1,
        21,
        [0, 0, 255],
        "dirty rect writes its region (2)",
    );
    assert_color(
        &bitmap,
        2,
        20,
        [51, 102, 153],
        "dirty rect leaves right neighbour untouched",
    );
    assert_color(
        &bitmap,
        0,
        22,
        [51, 102, 153],
        "dirty rect leaves lower neighbour untouched",
    );
    assert_color(
        &bitmap,
        2,
        21,
        [51, 102, 153],
        "dirty rect leaves right neighbour untouched (2)",
    );
    assert_color(
        &bitmap,
        30,
        30,
        [255, 255, 0],
        "putImageData accepts a plain ImageData-shaped object",
    );
    assert_color(
        &bitmap,
        31,
        30,
        [0, 255, 255],
        "putImageData plain object second pixel",
    );
}

#[tokio::test]
async fn pattern_fill_repeats_tiles_from_canvas_and_image_data() {
    let html = r##"<style>body{margin:0}</style>
<canvas id=tile width=4 height=4></canvas>
<canvas id=c width=40 height=20></canvas>
<canvas id=im width=40 height=20></canvas>
<canvas id=nr width=40 height=20></canvas>
<script>
var tile = document.getElementById('tile').getContext('2d');
tile.fillStyle = '#ff0000';
tile.fillRect(0, 0, 2, 2);

var ctx = document.getElementById('c').getContext('2d');
ctx.fillStyle = ctx.createPattern(document.getElementById('tile'), 'repeat');
ctx.fillRect(0, 0, 40, 20);

var tileData = tile.getImageData(0, 0, 4, 4);
var im = document.getElementById('im').getContext('2d');
im.fillStyle = im.createPattern(tileData, 'repeat');
im.fillRect(0, 0, 40, 20);

var nr = document.getElementById('nr').getContext('2d');
nr.fillStyle = nr.createPattern(document.getElementById('tile'), 'no-repeat');
nr.fillRect(0, 0, 40, 20);
</script>"##;
    let (page, _) = render(html, 80.0, 120.0).await;

    let repeated = canvas_bitmap(&page, "#c");
    assert_color(&repeated, 1, 1, [255, 0, 0], "pattern tile first block");
    assert_transparent(&repeated, 2, 1, "pattern tile transparent half");
    assert_color(
        &repeated,
        5,
        1,
        [255, 0, 0],
        "pattern tile repeats horizontally",
    );
    assert_color(
        &repeated,
        9,
        0,
        [255, 0, 0],
        "pattern tile repeats horizontally again",
    );
    assert_color(
        &repeated,
        1,
        5,
        [255, 0, 0],
        "pattern tile repeats vertically",
    );
    assert_transparent(&repeated, 2, 5, "pattern gap repeats vertically too");

    let from_image_data = canvas_bitmap(&page, "#im");
    assert_color(
        &from_image_data,
        1,
        1,
        [255, 0, 0],
        "ImageData pattern first block",
    );
    assert_color(
        &from_image_data,
        5,
        1,
        [255, 0, 0],
        "ImageData pattern repeats",
    );
    assert_transparent(&from_image_data, 3, 1, "ImageData pattern gap");

    let no_repeat = canvas_bitmap(&page, "#nr");
    assert_color(
        &no_repeat,
        1,
        1,
        [255, 0, 0],
        "no-repeat pattern paints the single tile",
    );
    assert_transparent(&no_repeat, 5, 1, "no-repeat pattern does not tile");
}

#[tokio::test]
async fn shadow_offsets_silhouette_and_transparent_fill_still_casts() {
    let html = r##"<style>body{margin:0}</style>
<canvas id=c width=80 height=60></canvas>
<canvas id=t width=80 height=60></canvas>
<script>
var ctx = document.getElementById('c').getContext('2d');
ctx.shadowColor = '#ff0000';
ctx.shadowOffsetX = 15;
ctx.shadowOffsetY = 10;
ctx.shadowBlur = 0;
document.body.setAttribute('data-color', String(ctx.shadowColor));
document.body.setAttribute('data-ox', String(ctx.shadowOffsetX));
document.body.setAttribute('data-blur', String(ctx.shadowBlur));
ctx.fillStyle = '#0000ff';
ctx.fillRect(10, 10, 20, 20);

var t = document.getElementById('t').getContext('2d');
t.shadowColor = '#0000ff';
t.shadowOffsetX = 20;
t.shadowOffsetY = 5;
t.shadowBlur = 4;
t.fillStyle = 'rgba(0, 0, 0, 0)';
t.fillRect(10, 10, 20, 20);
</script>"##;
    let (page, _) = render(html, 120.0, 160.0).await;

    assert_eq!(body_attr(&page, "data-color"), "#ff0000");
    assert_eq!(body_attr(&page, "data-ox"), "15");
    assert_eq!(body_attr(&page, "data-blur"), "0");

    let shadowed = canvas_bitmap(&page, "#c");
    assert_color(&shadowed, 15, 15, [0, 0, 255], "shape itself is blue");
    assert_color(
        &shadowed,
        40,
        35,
        [255, 0, 0],
        "shadow visible at offset position",
    );
    assert_color(
        &shadowed,
        35,
        25,
        [255, 0, 0],
        "shadow visible beside the shape",
    );
    assert_transparent(&shadowed, 5, 5, "nothing before the shape");

    let transparent_fill = canvas_bitmap(&page, "#t");
    assert_color(
        &transparent_fill,
        40,
        25,
        [0, 0, 255],
        "blurred shadow of transparent fill at offset",
    );
    assert_transparent(
        &transparent_fill,
        20,
        20,
        "shape position stays empty when fill is transparent",
    );
    assert_transparent(&transparent_fill, 70, 50, "far corner stays empty");
}
