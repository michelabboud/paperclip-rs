//! The pictures of agents (P31): the drawn characters, and what is made of a
//! picture that somebody uploads. All of it blocks: call it with `blocking`.
//!
//! The characters are shapes that the renderer of the original made once
//! (`scripts/agent-avatars`), so this draws what TS
//! `services/agent-avatar-worker.ts` does without that renderer.

use std::io::Cursor;

use image::codecs::jpeg::JpegDecoder;
use image::codecs::png::{PngDecoder, PngEncoder};
use image::codecs::webp::WebPDecoder;
use image::imageops::FilterType;
use image::{DynamicImage, ExtendedColorType, ImageDecoder, ImageEncoder, Limits};
use tiny_skia::{
    Color, FillRule, GradientStop, LineCap, LineJoin, LinearGradient, Mask, Paint, Path,
    PathBuilder, Pixmap, Point, Shader, SpreadMode, Stroke, Transform,
};

/// See `scripts/agent-avatars/pack.py` for what is in it.
const SHAPES: &[u8] = include_bytes!("../../assets/agent-avatars/cap-v1.bin");
const MAGIC: &[u8] = b"CAP1";
pub(crate) const POSES: [&str; 9] = [
    "rest",
    "idle",
    "listening",
    "thinking",
    "working",
    "success",
    "confused",
    "sleepy",
    "loading",
];
const VIEWS: usize = 2;
/// The largest size of each class that is drawn alike.
const CLASSES: [u32; 7] = [16, 20, 24, 32, 48, 128, 512];
/// Of a side of a drawing, and the parts of one of them.
const UNITS: f32 = 512.0;
const UNIT: f32 = 32.0;
/// The dark background of the page.
const DARK: u32 = 0x171717;
/// For each palette the ends of the darker shell, then its own colors.
const COLORS: [(&str, [u32; 4]); 18] = [
    ("bubblegum-sky", [0xea49af, 0x7fc2ea, 0xff51bf, 0x8bd4ff]),
    ("pink-lemonade", [0xeae27e, 0xea229a, 0xfff78a, 0xff26a8]),
    ("orchid-peach", [0xeac671, 0xd467ea, 0xffd87c, 0xe771ff]),
    ("coral-mint", [0xea6e70, 0xaeead4, 0xff797b, 0xbeffe8]),
    ("lime-lagoon", [0x22ccea, 0xa5ea96, 0x26dfff, 0xb4ffa4]),
    ("arctic-blue", [0x0078ea, 0x8aeadf, 0x0084ff, 0x97fff3]),
    ("solar-flare", [0xe93639, 0xd8b954, 0xfe3c3f, 0xecca5c]),
    ("violet-ember", [0x5959ea, 0xea543d, 0x6262ff, 0xff5c43]),
    ("deep-tide", [0x2deae7, 0x003757, 0x32fffc, 0x003d60]),
    ("coral-current", [0xea5d5d, 0x22cfea, 0xff6666, 0x26e2ff]),
    ("golden-hour", [0xe8d2aa, 0xeabc48, 0xfde5ba, 0xffcd4f]),
    ("tangerine-cobalt", [0x3b60ea, 0xea9e2d, 0x4169ff, 0xffad32]),
    ("electric-grove", [0x008150, 0xa5ea2d, 0x008d58, 0xb4ff32]),
    ("flamingo-jade", [0x31d99b, 0xea488d, 0x36edaa, 0xff4f9a]),
    ("cherry-pop", [0xc3193f, 0xea60c9, 0xd51c46, 0xff69db]),
    ("turquoise-cherry", [0xea485b, 0x32dcc9, 0xff4f64, 0x37f0db]),
    ("ultraviolet-tide", [0x00d4bf, 0x6b13bd, 0x00e8d1, 0x7516cf]),
    ("muted-dream", [0x3d3f43, 0x989b9e, 0x44464a, 0xa6aaad]),
];

const MOST_PIXELS: u64 = 16_777_216;
/// Four colors of 16 bits, and the same again for the decoder.
const MOST_MEMORY: u64 = MOST_PIXELS * 16;
/// Of an uploaded picture. A longer one takes much memory to make it smaller.
const LONGEST: u32 = 16_384;
const MOST_SIDE: u32 = 512;

/// A picture of a character.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Character {
    /// Of [`COLORS`].
    palette: usize,
    /// Of [`POSES`].
    pose: usize,
    /// As it is shown, and the pixels for each of those.
    size: u32,
    scale: u32,
    is_portrait: bool,
    is_dark: bool,
}

impl Character {
    /// Those that there are. Whoever asks for another gets none.
    pub fn new(palette: &str, pose: &str, size: u32, scale: u32) -> Option<Self> {
        const SIZES: [u32; 11] = [16, 20, 24, 32, 40, 48, 64, 96, 128, 256, 512];
        let palette = COLORS.iter().position(|(name, _)| *name == palette)?;
        let pose = POSES.iter().position(|name| *name == pose)?;
        let is_known = SIZES.contains(&size) && [1, 2].contains(&scale);
        is_known.then_some(Self {
            palette,
            pose,
            size,
            scale,
            is_portrait: false,
            is_dark: false,
        })
    }

    /// Seen a little from the side.
    pub fn portrait(self, is_portrait: bool) -> Self {
        Self {
            is_portrait,
            ..self
        }
    }

    /// On the background of the dark page.
    pub fn dark(self, is_dark: bool) -> Self {
        Self { is_dark, ..self }
    }

    /// Whether it is one of the few that `Appearance::avatar_url` names.
    pub fn is_usual(self) -> bool {
        let is_plain = !self.is_portrait && !self.is_dark;
        self.pose == 0 && self.size == 512 && self.scale == 1 && is_plain
    }

    /// As a PNG.
    pub fn draw(self) -> Option<Vec<u8>> {
        let class = CLASSES.iter().position(|most| self.size <= *most)?;
        let place = (self.pose * VIEWS + usize::from(self.is_portrait)) * CLASSES.len() + class;
        let mut shapes = Shapes(SHAPES.strip_prefix(MAGIC)?);
        for _ in 0..place {
            for _ in 0..shapes.short()? {
                shapes.shape()?;
            }
        }
        let side = self.size * self.scale;
        let mut picture = Pixmap::new(side, side)?;
        if self.is_dark {
            picture.fill(color(rgb(DARK), u8::MAX));
        }
        let colors = COLORS[self.palette].1;
        for _ in 0..shapes.short()? {
            shapes.shape()?.draw(&mut picture, &colors);
        }
        encoded(&picture.take_demultiplied(), side, side)
    }
}

pub(crate) fn encoded(pixels: &[u8], width: u32, height: u32) -> Option<Vec<u8>> {
    let mut png = Vec::new();
    let encoder = PngEncoder::new(&mut png);
    let done = encoder.write_image(pixels, width, height, ExtendedColorType::Rgba8);
    done.ok().map(|()| png)
}

fn color(rgb: [u8; 3], opacity: u8) -> Color {
    let [red, green, blue] = rgb;
    Color::from_rgba8(red, green, blue, opacity)
}

fn rgb(color: u32) -> [u8; 3] {
    let [_, red, green, blue] = color.to_be_bytes();
    [red, green, blue]
}

/// What is left of the shapes to read.
struct Shapes<'a>(&'a [u8]);

struct Shape {
    /// 0 its own color, 1 the shell, 2 the palette, 3 a line.
    paint: u8,
    color: [u8; 3],
    opacity: u8,
    ends: [Point; 2],
    width: f32,
    /// Where it is seen. With `true` outside of that.
    clips: Vec<(bool, Option<Path>)>,
    path: Option<Path>,
}

impl Shapes<'_> {
    fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (taken, rest) = self.0.split_first_chunk::<N>()?;
        self.0 = rest;
        Some(*taken)
    }

    fn short(&mut self) -> Option<u16> {
        self.take().map(u16::from_le_bytes)
    }

    fn point(&mut self) -> Option<Point> {
        let [a, b, c, d] = self.take()?;
        let length = |bytes| f32::from(i16::from_le_bytes(bytes)) / UNIT;
        Some(Point::from_xy(length([a, b]), length([c, d])))
    }

    /// `Some(None)` where there is nothing to draw.
    fn path(&mut self, is_line: bool) -> Option<Option<Path>> {
        let mut path = PathBuilder::new();
        for _ in 0..self.short()? {
            for place in 0..self.short()? {
                let Point { x, y } = self.point()?;
                match place {
                    0 => path.move_to(x, y),
                    _ => path.line_to(x, y),
                }
            }
            if !is_line {
                path.close();
            }
        }
        Some(path.finish())
    }

    fn shape(&mut self) -> Option<Shape> {
        let [paint] = self.take()?;
        let (color, [opacity]) = (self.take()?, self.take()?);
        let ends = [self.point()?, self.point()?];
        let width = f32::from(self.short()?) / UNIT;
        let [count] = self.take()?;
        let mut clips = Vec::new();
        for _ in 0..count {
            let [is_outside] = self.take()?;
            clips.push((is_outside == 1, self.path(false)?));
        }
        let path = self.path(paint == 3)?;
        Some(Shape {
            paint,
            color,
            opacity,
            ends,
            width,
            clips,
            path,
        })
    }
}

impl Shape {
    /// None when nothing of it is seen.
    fn mask(&self, side: u32, scale: Transform) -> Option<Option<Mask>> {
        let mut mask: Option<Mask> = None;
        for (is_outside, clip) in &self.clips {
            let clip = clip.as_ref()?;
            match &mut mask {
                Some(mask) => mask.intersect_path(clip, FillRule::Winding, true, scale),
                None => {
                    let mut first = Mask::new(side, side)?;
                    first.fill_path(clip, FillRule::Winding, true, scale);
                    if *is_outside {
                        first.invert();
                    }
                    mask = Some(first);
                }
            }
        }
        Some(mask)
    }

    fn shader(&self, colors: &[u32; 4]) -> Shader<'static> {
        let plain = || Shader::SolidColor(color(self.color, self.opacity));
        let ends = match self.paint {
            1 => [colors[0], colors[1]],
            2 => [colors[2], colors[3]],
            _ => return plain(),
        };
        let stop =
            |at: usize| GradientStop::new([0.0, 1.0][at], color(rgb(ends[at]), self.opacity));
        let [from, to] = self.ends;
        let stops = vec![stop(0), stop(1)];
        let shader = LinearGradient::new(from, to, stops, SpreadMode::Pad, Transform::identity());
        shader.unwrap_or_else(plain)
    }

    fn draw(&self, picture: &mut Pixmap, colors: &[u32; 4]) {
        let side = picture.width();
        let scale = side as f32 / UNITS;
        let scale = Transform::from_scale(scale, scale);
        let (Some(path), Some(mask)) = (&self.path, self.mask(side, scale)) else {
            return;
        };
        let paint = Paint {
            shader: self.shader(colors),
            ..Paint::default()
        };
        if self.paint == 3 {
            let stroke = Stroke {
                width: self.width,
                line_cap: LineCap::Round,
                line_join: LineJoin::Round,
                ..Stroke::default()
            };
            picture.stroke_path(path, &paint, &stroke, scale, mask.as_ref());
        } else {
            picture.fill_path(path, &paint, FillRule::Winding, scale, mask.as_ref());
        }
    }
}

/// A PNG of an uploaded picture, with nothing else that was in the file: at
/// most 512 pixels on a side, and turned as its camera said. None if it is no
/// PNG, JPEG or WebP, has more than 16 million pixels, or moves.
pub(crate) fn normalized(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut limits = Limits::default();
    limits.max_alloc = Some(MOST_MEMORY);
    let read = Cursor::new(bytes);
    let picture = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        let decoder = PngDecoder::with_limits(read, limits.clone()).ok()?;
        let moves = decoder.is_apng().ok()?;
        (!moves).then(|| decoded(decoder, limits))?
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        decoded(JpegDecoder::new(read).ok()?, limits)
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        if !has_small_frames(bytes) {
            return None;
        }
        let decoder = WebPDecoder::new(read).ok()?;
        (!decoder.has_animation()).then(|| decoded(decoder, limits))?
    } else {
        None
    }?;
    let picture = match picture.width().max(picture.height()) > MOST_SIDE {
        true => picture.resize(MOST_SIDE, MOST_SIDE, FilterType::Lanczos3),
        false => picture,
    };
    let (width, height) = (picture.width(), picture.height());
    encoded(&picture.into_rgba8(), width, height)
}

fn is_huge(width: u32, height: u32) -> bool {
    u64::from(width) * u64::from(height) > MOST_PIXELS || width.max(height) > LONGEST
}

/// Whether each frame of a WebP is as small as it must be. The decoder tells
/// only the size of the whole picture, and makes a frame before it compares.
fn has_small_frames(webp: &[u8]) -> bool {
    let mut rest = webp.get(12..).unwrap_or_default();
    while let Some((head, data)) = rest.split_at_checked(8) {
        let (kind, length) = head.split_at(4);
        let size = match (kind, data) {
            (b"VP8 ", [_, _, _, 0x9d, 0x01, 0x2a, w0, w1, h0, h1, ..]) => Some((
                u32::from(u16::from_le_bytes([*w0, *w1]) & 0x3fff),
                u32::from(u16::from_le_bytes([*h0, *h1]) & 0x3fff),
            )),
            (b"VP8L", [0x2f, a, b, c, d, ..]) => {
                let both = u32::from_le_bytes([*a, *b, *c, *d]);
                Some(((both & 0x3fff) + 1, ((both >> 14) & 0x3fff) + 1))
            }
            (b"VP8 " | b"VP8L", _) => return false,
            _ => None,
        };
        if size.is_some_and(|(width, height)| is_huge(width, height)) {
            return false;
        }
        let length = length.try_into().map_or(0, u32::from_le_bytes);
        let next = usize::try_from(length).ok();
        let next = next.and_then(|length| length.checked_add(length % 2));
        let Some(next) = next.and_then(|next| data.get(next..)) else {
            return true;
        };
        rest = next;
    }
    true
}

fn decoded(mut decoder: impl ImageDecoder, limits: Limits) -> Option<DynamicImage> {
    let (width, height) = decoder.dimensions();
    if is_huge(width, height) {
        return None;
    }
    decoder.set_limits(limits).ok()?;
    let turned = decoder.orientation().ok()?;
    let mut picture = DynamicImage::from_decoder(decoder).ok()?;
    picture.apply_orientation(turned);
    // Before it is made smaller, so that it takes less memory then.
    Some(DynamicImage::ImageRgba8(picture.into_rgba8()))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use image::codecs::jpeg::JpegEncoder;
    use image::{ImageFormat, Rgba, RgbaImage};

    fn opened(png: &[u8]) -> RgbaImage {
        let picture = image::load_from_memory_with_format(png, ImageFormat::Png);
        picture.unwrap().into_rgba8()
    }

    /// Red at the left, blue at the right.
    pub(crate) fn two_colors(width: u32, height: u32, format: ImageFormat) -> Vec<u8> {
        let picture = RgbaImage::from_fn(width, height, |x, _| match x < width / 2 {
            true => Rgba([255, 0, 0, 255]),
            false => Rgba([0, 0, 255, 255]),
        });
        let mut bytes = Cursor::new(Vec::new());
        let picture = DynamicImage::ImageRgba8(picture);
        if format == ImageFormat::Jpeg {
            let picture = picture.into_rgb8();
            let mut encoder = JpegEncoder::new_with_quality(&mut bytes, 95);
            encoder.encode_image(&picture).unwrap();
        } else {
            picture.write_to(&mut bytes, format).unwrap();
        }
        bytes.into_inner()
    }

    fn is_near(pixel: &Rgba<u8>, color: [u8; 4]) -> bool {
        let pairs = pixel.0.into_iter().zip(color);
        pairs.into_iter().all(|(a, b)| a.abs_diff(b) < 12)
    }

    #[test]
    fn each_character_can_be_drawn() {
        let mut shapes = Shapes(SHAPES.strip_prefix(MAGIC).unwrap());
        for _ in 0..POSES.len() * VIEWS * CLASSES.len() {
            let count = shapes.short().unwrap();
            assert!(count > 1);
            for _ in 0..count {
                assert!(shapes.shape().unwrap().path.is_some());
            }
        }
        assert!(shapes.0.is_empty());

        let known = paperclip_domain::appearance::PALETTES;
        assert!(known.iter().eq(COLORS[..17].iter().map(|(name, _)| name)));
        let draw = |one: Character| opened(&one.draw().unwrap());
        for pose in POSES {
            for is_portrait in [false, true] {
                let one = Character::new("muted-dream", pose, 48, 2).unwrap();
                let picture = draw(one.portrait(is_portrait));
                assert_eq!(picture.dimensions(), (96, 96));
                assert_eq!(picture.get_pixel(0, 0).0, [0; 4]);
                assert_eq!(picture.get_pixel(48, 48).0[3], 255);
            }
        }
        // As the renderer of the original draws them.
        let one = Character::new("bubblegum-sky", "rest", 512, 1).unwrap();
        let picture = draw(one);
        for (x, y, color) in [
            (256, 120, [155, 193, 246, 255]),
            (150, 300, [222, 118, 209, 255]),
            (256, 430, [230, 78, 177, 255]),
        ] {
            let found = picture.get_pixel(x, y);
            assert!(is_near(found, color), "{found:?}");
        }
        let small = draw(Character::new("bubblegum-sky", "rest", 20, 1).unwrap());
        assert!(is_near(small.get_pixel(10, 10), [194, 140, 216, 255]));
        assert_eq!(draw(one.dark(true)).get_pixel(0, 0).0, [23, 23, 23, 255]);
        assert_ne!(one.portrait(true).draw(), one.draw());

        for (palette, pose, size, scale) in [
            ("none", "rest", 512, 1),
            ("deep-tide", "none", 512, 1),
            ("deep-tide", "rest", 100, 1),
            ("deep-tide", "rest", 512, 3),
        ] {
            assert_eq!(Character::new(palette, pose, size, scale), None);
        }
    }

    #[test]
    fn an_uploaded_picture_is_made_anew() {
        for format in [ImageFormat::Png, ImageFormat::Jpeg, ImageFormat::WebP] {
            let bytes = two_colors(1000, 500, format);
            let picture = opened(&normalized(&bytes).unwrap());
            assert_eq!(picture.dimensions(), (512, 256), "{format:?}");
            assert!(is_near(picture.get_pixel(50, 100), [255, 0, 0, 255]));
            assert!(is_near(picture.get_pixel(460, 100), [0, 0, 255, 255]));
            // What is missing of a JPEG is gray, as browsers show it.
            let is_lost = normalized(&bytes[..bytes.len() / 2]).is_none();
            assert_eq!(is_lost, format != ImageFormat::Jpeg, "{format:?}");
        }
        let small = two_colors(10, 20, ImageFormat::Png);
        let mut with_more = small.clone();
        with_more.extend_from_slice(b"<script>");
        let picture = normalized(&with_more).unwrap();
        assert_eq!(opened(&picture).dimensions(), (10, 20));
        assert!(!picture.windows(8).any(|part| part == b"<script>"));
        for wrong in [
            b"".as_slice(),
            b"GIF89a",
            b"<svg></svg>",
            b"\x89PNG\r\n\x1a\n",
        ] {
            assert_eq!(normalized(wrong), None);
        }
    }

    #[test]
    fn a_picture_is_turned_as_its_camera_said() {
        let jpeg = two_colors(200, 100, ImageFormat::Jpeg);
        // One entry, the orientation: a quarter to the right.
        let tiff = b"II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0";
        let mut turned = jpeg[..2].to_vec();
        turned.extend([0xff, 0xe1]);
        let length = u16::try_from(2 + 6 + tiff.len()).unwrap();
        turned.extend(length.to_be_bytes());
        turned.extend(b"Exif\0\0");
        turned.extend(tiff);
        turned.extend(&jpeg[2..]);
        let picture = opened(&normalized(&turned).unwrap());
        assert_eq!(picture.dimensions(), (100, 200));
        assert!(is_near(picture.get_pixel(50, 20), [255, 0, 0, 255]));
        assert!(is_near(picture.get_pixel(50, 180), [0, 0, 255, 255]));
    }

    /// A PNG chunk with its checksum.
    fn chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let body = [kind.as_slice(), data].concat();
        let mut sum = u32::MAX;
        for byte in &body {
            sum ^= u32::from(*byte);
            for _ in 0..8 {
                sum = (sum >> 1) ^ (0xedb8_8320 & (sum & 1).wrapping_neg());
            }
        }
        let length = u32::try_from(data.len()).unwrap();
        [
            &length.to_be_bytes(),
            body.as_slice(),
            &(!sum).to_be_bytes(),
        ]
        .concat()
    }

    #[test]
    fn what_moves_or_is_huge_is_no_picture() {
        let png = two_colors(10, 10, ImageFormat::Png);
        // After the signature and the header.
        let (begin, rest) = png.split_at(8 + 25);
        let control = chunk(b"acTL", &[0, 0, 0, 1, 0, 0, 0, 0]);
        assert_eq!(normalized(&[begin, &control, rest].concat()), None);
        assert!(normalized(&[begin, &chunk(b"tEXt", b"a\0b"), rest].concat()).is_some());

        // It says that it has 5000 pixels on each side.
        let mut header = [0; 13];
        header[..4].copy_from_slice(&5000_u32.to_be_bytes());
        header[4..8].copy_from_slice(&5000_u32.to_be_bytes());
        header[8..10].copy_from_slice(&[8, 6]);
        let huge = [&png[..8], &chunk(b"IHDR", &header), rest].concat();
        assert_eq!(normalized(&huge), None);
        // One pixel high, and too long.
        header[..4].copy_from_slice(&(LONGEST + 1).to_be_bytes());
        header[4..8].copy_from_slice(&1_u32.to_be_bytes());
        let long = [&png[..8], &chunk(b"IHDR", &header), rest].concat();
        assert_eq!(normalized(&long), None);
    }

    /// A WebP of these chunks.
    fn webp(chunks: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
        let mut body = b"WEBP".to_vec();
        for (kind, data) in chunks {
            body.extend(*kind);
            body.extend(u32::try_from(data.len()).unwrap().to_le_bytes());
            body.extend(*data);
            body.resize(body.len().next_multiple_of(2), 0);
        }
        let length = u32::try_from(body.len()).unwrap().to_le_bytes();
        [b"RIFF".as_slice(), &length, &body].concat()
    }

    #[test]
    fn a_frame_is_no_larger_than_its_picture_may_be() {
        let small = two_colors(10, 10, ImageFormat::WebP);
        assert!(has_small_frames(&small) && normalized(&small).is_some());
        // The whole is one pixel, and the frame in it is 16383 on each side.
        let whole = [0; 10];
        let lossy = [0x10, 0, 0, 0x9d, 0x01, 0x2a, 0xff, 0x3f, 0xff, 0x3f];
        let lossless = [0x2f, 0xff, 0xff, 0xff, 0x0f, 0, 0, 0];
        for frame in [(b"VP8 ", lossy.as_slice()), (b"VP8L", &lossless)] {
            for chunks in [
                &[frame][..],
                &[(b"VP8X", &whole), frame],
                &[(b"VP8X", &whole), (b"ICCP", b"odd"), frame],
            ] {
                let file = webp(chunks);
                assert!(!has_small_frames(&file));
                assert_eq!(normalized(&file), None);
            }
        }
        assert!(!has_small_frames(&webp(&[(b"VP8 ", b"short")])));
        // With the bit that says that it moves.
        let moving = [2, 0, 0, 0, 9, 0, 0, 9, 0, 0];
        let frame = &small[20..];
        assert_eq!(
            normalized(&webp(&[(b"VP8X", &moving), (b"VP8L", frame)])),
            None
        );
    }
}
