//! Draws the picture of a folder that only sorts things: up to three
//! posters fanned over a blur of the front one, with the folder's name
//! below them, so it reads as a folder and never as a film.

use std::sync::LazyLock;

use ab_glyph::{Font, FontRef, Glyph, PxScale, ScaleFont};
use image::imageops::{self, FilterType};
use image::{DynamicImage, ImageBuffer, Rgb, RgbImage};

/// Most posters one picture shows.
pub const FAN: usize = 3;
/// Part of every picture's version: raise it when they are drawn
/// differently, and every one is drawn again.
pub const STYLE: u32 = 1;

type Canvas = ImageBuffer<Rgb<f32>, Vec<f32>>;

static FONT: LazyLock<FontRef<'static>> = LazyLock::new(|| {
    FontRef::try_from_slice(include_bytes!("../assets/fonts/FiraSansCondensed-Bold.ttf")).expect("the built-in font")
});

/// What shape the picture is, and what shape the things in it are.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Shape {
    /// As wide as high, like the albums beside it; else a poster's 2:3.
    pub square: bool,
    /// Album covers rather than posters.
    pub covers: bool,
}

/// Whether the font has every letter of a name. A picture goes without a
/// name it would get wrong.
pub fn can_write(name: &str) -> bool {
    name.chars().any(|c| !c.is_whitespace())
        && name.chars().all(|c| c.is_whitespace() || FONT.glyph_id(c).0 != 0)
}

/// The picture as a JPEG, of the given posters, front one first.
pub fn draw(pictures: &[DynamicImage], name: &str, shape: Shape) -> anyhow::Result<Vec<u8>> {
    let (w, h) = (600u32, if shape.square { 600u32 } else { 900 });
    let named = can_write(name);
    let pictures = &pictures[..pictures.len().min(FAN)];

    let mut canvas = match pictures.first() {
        Some(front) => blurred(front, w, h),
        None => plain(name, w, h),
    };
    darken(&mut canvas);

    let card = match (shape.square, shape.covers) {
        (true, true) => (290u32, 290u32),
        (true, false) => (210, 315),
        (false, true) => (370, 370),
        (false, false) => (333, 500),
    };
    // Where the cards end and the name begins.
    let foot = if shape.square { 410.0 } else { 655.0 };
    let middle = if named { foot * 0.5 + if shape.square { 10.0 } else { 47.0 } } else { h as f32 / 2.0 };
    // From the back: how far off the middle, and turned by how much.
    let reach = card.0 as f32 * 0.27;
    let places: &[(f32, f32)] = match pictures.len() {
        0 => &[],
        1 => &[(0.0, 0.0)],
        2 => &[(-0.5, -4.0), (0.8, 8.0)],
        _ => &[(0.0, 0.0), (-1.0, -9.0), (1.0, 9.0)],
    };
    for (picture, (off, turn)) in pictures.iter().zip(places).rev() {
        let picture = picture.resize_to_fill(card.0, card.1, FilterType::Triangle).to_rgb8();
        place(&mut canvas, &picture, (w as f32 / 2.0 + off * reach, middle), turn.to_radians());
    }

    if named {
        let (top, bottom) = match (pictures.is_empty(), shape.square) {
            (true, _) => (0.0, h as f32),
            (false, true) => (foot, h as f32 - 20.0),
            (false, false) => (foot, h as f32 - 40.0),
        };
        write(&mut canvas, name, top, bottom);
    }

    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 86).encode_image(&to_rgb8(&canvas))?;
    Ok(out)
}

/// The picture filling the canvas, much enlarged and out of focus. Blurred
/// small, which looks the same and takes no time.
fn blurred(picture: &DynamicImage, w: u32, h: u32) -> Canvas {
    const SMALLER: u32 = 15;
    let (sw, sh) = (w / SMALLER, h / SMALLER);
    let small = picture.resize_to_fill(sw * 7 / 5, sh * 7 / 5, FilterType::Triangle).to_rgb32f();
    let small = imageops::blur(&small, 4.0);
    let small = imageops::crop_imm(&small, sw / 5, sh / 5, sw, sh).to_image();
    imageops::resize(&small, w, h, FilterType::CatmullRom)
}

/// A plain colour for a folder nothing in which has a picture; which one
/// depends on the name, so neighbours differ and each keeps its own.
fn plain(name: &str, w: u32, h: u32) -> Canvas {
    const COLOURS: [[f32; 3]; 8] = [
        [0.55, 0.24, 0.24],
        [0.58, 0.39, 0.18],
        [0.38, 0.46, 0.20],
        [0.18, 0.47, 0.36],
        [0.17, 0.44, 0.53],
        [0.24, 0.35, 0.62],
        [0.42, 0.29, 0.60],
        [0.56, 0.25, 0.47],
    ];
    let pick = name.bytes().fold(0usize, |n, b| n.wrapping_mul(31).wrapping_add(b as usize));
    ImageBuffer::from_pixel(w, h, Rgb(COLOURS[pick % COLOURS.len()]))
}

/// Shade towards the foot, for the name to stand out on any poster.
fn darken(canvas: &mut Canvas) {
    let h = canvas.height() as f32;
    for (_, y, px) in canvas.enumerate_pixels_mut() {
        let keep = 0.78 - 0.53 * (y as f32 / h);
        px.0 = px.0.map(|c| c.clamp(0.0, 1.0) * keep);
    }
}

/// How far a point is outside a rounded rectangle about the origin;
/// negative inside it.
fn outside((x, y): (f32, f32), (w, h): (f32, f32), radius: f32) -> f32 {
    let (dx, dy) = (x.abs() - w / 2.0 + radius, y.abs() - h / 2.0 + radius);
    dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - radius
}

fn blend(px: &mut Rgb<f32>, colour: [f32; 3], alpha: f32) {
    for (c, new) in px.0.iter_mut().zip(colour) {
        *c += (new - *c) * alpha;
    }
}

/// A poster laid on the canvas about a point, turned, with round corners
/// and a shadow.
fn place(canvas: &mut Canvas, card: &RgbImage, (cx, cy): (f32, f32), turn: f32) {
    const CORNER: f32 = 13.0;
    const SHADOW: f32 = 42.0;
    const DROP: f32 = 13.0;
    let (w, h) = (card.width() as f32, card.height() as f32);
    let (sin, cos) = turn.sin_cos();
    let reach = w.hypot(h) / 2.0 + SHADOW + DROP;
    let range = |middle: f32, size: u32| (middle - reach).max(0.0) as u32..((middle + reach).max(0.0) as u32).min(size);
    for y in range(cy, canvas.height()) {
        for x in range(cx, canvas.width()) {
            // The point as the unturned card has it.
            let (dx, dy) = (x as f32 + 0.5 - cx, y as f32 + 0.5 - cy);
            let at = (dx * cos + dy * sin, dy * cos - dx * sin);
            let out = outside(at, (w, h), CORNER);
            let px = canvas.get_pixel_mut(x, y);
            if out > -1.0 {
                let below = (at.0 - DROP * sin, at.1 - DROP * cos);
                let t = (0.5 - outside(below, (w, h), CORNER) / (2.0 * SHADOW)).clamp(0.0, 1.0);
                blend(px, [0.0; 3], 0.75 * t * t * (3.0 - 2.0 * t));
            }
            if out < 0.5 {
                blend(px, sample(card, at.0 + w / 2.0 - 0.5, at.1 + h / 2.0 - 0.5), (0.5 - out).min(1.0));
            }
        }
    }
}

/// The colour between four pixels.
fn sample(card: &RgbImage, x: f32, y: f32) -> [f32; 3] {
    let (x, y) = (x.clamp(0.0, card.width() as f32 - 1.0), y.clamp(0.0, card.height() as f32 - 1.0));
    let (x0, y0) = (x as u32, y as u32);
    let (x1, y1) = ((x0 + 1).min(card.width() - 1), (y0 + 1).min(card.height() - 1));
    let (fx, fy) = (x - x0 as f32, y - y0 as f32);
    let at = |x, y, c: usize| card.get_pixel(x, y).0[c] as f32 / 255.0;
    std::array::from_fn(|c| {
        let top = at(x0, y0, c) * (1.0 - fx) + at(x1, y0, c) * fx;
        let bottom = at(x0, y1, c) * (1.0 - fx) + at(x1, y1, c) * fx;
        top * (1.0 - fy) + bottom * fy
    })
}

/// A line of text and how wide it is.
fn width(text: &str, size: f32) -> f32 {
    let font = FONT.as_scaled(PxScale::from(size));
    let mut last = None;
    text.chars()
        .map(|c| {
            let id = font.glyph_id(c);
            let kern = last.replace(id).map_or(0.0, |l| font.kern(l, id));
            kern + font.h_advance(id)
        })
        .sum()
}

/// The name on one line as large as fits, or on two when that keeps it
/// larger; what still doesn't fit at the smallest size is cut short.
fn lines(name: &str, room: f32, height: f32) -> (Vec<String>, f32) {
    const LARGEST: f32 = 118.0;
    const TWO_LINES: f32 = 88.0;
    const SMALLEST: f32 = 50.0;
    let words: Vec<&str> = name.split_whitespace().collect();
    let mut size = LARGEST;
    loop {
        let last = size <= SMALLEST;
        let most = if size <= TWO_LINES && 2.0 * size <= height { 2 } else { 1 };
        let mut out: Vec<String> = vec![String::new()];
        for word in &words {
            let line = out.last_mut().unwrap();
            let longer = if line.is_empty() { word.to_string() } else { format!("{line} {word}") };
            if line.is_empty() || width(&longer, size) <= room || (last && out.len() == most) {
                *out.last_mut().unwrap() = longer;
            } else {
                out.push(word.to_string());
            }
        }
        if out.len() <= most && out.iter().all(|l| width(l, size) <= room) {
            return (out, size);
        }
        if last {
            for line in &mut out {
                if width(line, size) > room {
                    while !line.is_empty() && width(&format!("{line}…"), size) > room {
                        line.pop();
                    }
                    *line = format!("{}…", line.trim_end());
                }
            }
            return (out, size);
        }
        size -= 4.0;
    }
}

/// The name, centred between two heights.
fn write(canvas: &mut Canvas, name: &str, top: f32, bottom: f32) {
    const MARGIN: f32 = 34.0;
    let (w, h) = canvas.dimensions();
    let (lines, size) = lines(name, w as f32 - 2.0 * MARGIN, bottom - top);
    let font = FONT.as_scaled(PxScale::from(size));
    // By the height of capitals, which is what the eye centres on.
    let capital = FONT
        .outline_glyph(FONT.glyph_id('H').with_scale(size))
        .map_or(size * 0.6, |g| g.px_bounds().height());
    let step = size * 0.98;
    let mut baseline = (top + bottom + capital - step * (lines.len() - 1) as f32) / 2.0;
    for line in &lines {
        let mut x = (w as f32 - width(line, size)) / 2.0;
        let mut last = None;
        for c in line.chars() {
            let id = font.glyph_id(c);
            x += last.replace(id).map_or(0.0, |l| font.kern(l, id));
            let glyph: Glyph = id.with_scale_and_position(size, ab_glyph::point(x, baseline));
            x += font.h_advance(id);
            let Some(outline) = FONT.outline_glyph(glyph) else { continue };
            let corner = outline.px_bounds().min;
            outline.draw(|gx, gy, cover| {
                let (px, py) = (corner.x as i32 + gx as i32, corner.y as i32 + gy as i32);
                if (0..w as i32).contains(&px) && (0..h as i32).contains(&py) {
                    blend(canvas.get_pixel_mut(px as u32, py as u32), [1.0; 3], cover.min(1.0));
                }
            });
        }
        baseline += step;
    }
}

/// Down to eight bits, the rounding scattered so that the backdrop's slow
/// shades don't come out in bands.
fn to_rgb8(canvas: &Canvas) -> RgbImage {
    let mut noise = 0x2545_f491u32;
    ImageBuffer::from_fn(canvas.width(), canvas.height(), |x, y| {
        noise ^= noise << 13;
        noise ^= noise >> 17;
        noise ^= noise << 5;
        let scatter = (noise >> 24) as f32 / 255.0;
        Rgb(canvas.get_pixel(x, y).0.map(|c| (c.clamp(0.0, 1.0) * 254.0 + scatter) as u8))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn poster(colour: [u8; 3]) -> DynamicImage {
        DynamicImage::ImageRgb8(RgbImage::from_pixel(50, 75, Rgb(colour)))
    }

    #[test]
    fn every_number_of_posters_in_every_shape_is_drawn() {
        let posters = [poster([200, 30, 30]), poster([30, 200, 30]), poster([30, 30, 200]), poster([0; 3])];
        for (n, square, covers) in [(0, false, false), (1, false, true), (2, true, false), (3, false, false), (4, true, true)] {
            let jpeg = draw(&posters[..n], "Science Fiction", Shape { square, covers }).unwrap();
            let drawn = image::load_from_memory(&jpeg).unwrap().to_rgb8();
            assert_eq!(drawn.dimensions(), (600, if square { 600 } else { 900 }));
            let Rgb([r, g, b]) = *drawn.get_pixel(300, 200);
            // The first poster is the one in front, and not darkened.
            assert!(n == 0 || (r > 180 && g < 60 && b < 60), "{n} posters: {r} {g} {b}");
            let white = drawn.pixels().filter(|p| p.0.iter().all(|c| *c > 240)).count();
            assert!(white > 2000, "no name on it: {white}");
        }
    }

    #[test]
    fn a_name_the_font_cannot_write_is_left_out() {
        assert!(can_write("Amélie – 8 & ½"));
        assert!(can_write("Тарковский") && can_write("Λάνθιμος"));
        assert!(!can_write("黒澤明") && !can_write("Kurosawa 黒澤明") && !can_write("") && !can_write("  "));
        let jpeg = draw(&[poster([90, 20, 20])], "黒澤明", Shape::default()).unwrap();
        let drawn = image::load_from_memory(&jpeg).unwrap().to_rgb8();
        assert!(drawn.pixels().all(|p| p.0[1] < 120));
    }

    #[test]
    fn a_name_fits_whatever_its_length() {
        let fit = |name: &str| {
            let (lines, size) = lines(name, 532.0, 205.0);
            assert!(lines.iter().all(|l| width(l, size) <= 532.0), "{lines:?} at {size}");
            assert!(lines.len() as f32 * size <= 205.0);
            (lines, size)
        };
        assert_eq!(fit("1990s"), (vec!["1990s".to_string()], 118.0));
        assert_eq!(fit("Science Fiction").0.len(), 1);
        assert_eq!(fit("The Lord of the Rings Collection").0.len(), 2);
        assert_eq!(fit("").0, [""]);
        let (long, _) = fit("The Assassination of Jesse James by the Coward Robert Ford and More");
        assert!(long.len() == 2 && long[1].ends_with('…'), "{long:?}");
        assert!(fit(&"x".repeat(200)).0[0].ends_with('…'));
        fit(&format!("{} {}", "y".repeat(90), "z".repeat(90)));
    }
}
