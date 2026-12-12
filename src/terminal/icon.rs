//! Icons programs send with their notifications (OSC 99 `p=icon`): PNG,
//! JPEG or GIF images, decoded and scaled down to the size a notification
//! shows.

use std::fmt;
use std::io::Cursor;
use std::num::NonZeroU64;
use std::sync::{Arc, Mutex};

use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;

/// The longest side of an image accepted as an icon: decoding a larger one
/// would hold up the terminal for an icon shown far smaller.
const MAX_SIDE: u32 = 1024;
/// The longest side of an icon as it goes to the notification daemon.
/// Daemons show icons at a few dozen pixels; this keeps the D-Bus message
/// small (64 KiB of pixels).
const MAX_SHOWN_SIDE: u32 = 128;
/// Bytes a decoder may allocate for the pixels of the largest image.
const MAX_DECODED: u64 = MAX_SIDE as u64 * MAX_SIDE as u64 * 4;

/// A decoded icon.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Icon {
    pub width: u32,
    pub height: u32,
    /// RGBA pixels, not premultiplied, row after row without padding.
    pub rgba: Vec<u8>,
}

/// An icon as the program sent it, decoded the first time it is used: only
/// once a notification is actually shown, as the rate limit allows, so a
/// flood of icons costs no more than its parsing.
#[derive(Debug)]
pub struct IconData {
    state: Mutex<State>,
}

#[derive(Debug)]
enum State {
    Encoded(Vec<u8>),
    /// `None` when it couldn't be decoded.
    Decoded(Option<Arc<Icon>>),
}

impl IconData {
    #[must_use]
    pub fn new(encoded: Vec<u8>) -> Self {
        IconData {
            state: Mutex::new(State::Encoded(encoded)),
        }
    }

    /// An icon that is already decoded.
    #[cfg(test)]
    #[must_use]
    pub fn from_icon(icon: Icon) -> Self {
        IconData {
            state: Mutex::new(State::Decoded(Some(Arc::new(icon)))),
        }
    }

    /// The decoded icon, decoding it on the first call.
    pub fn get(&self) -> Option<Arc<Icon>> {
        // Only the event loop's thread uses it; a panic while decoding
        // leaves no icon.
        let Ok(mut state) = self.state.lock() else {
            return None;
        };
        if let State::Encoded(encoded) = &*state {
            let icon = match decode(encoded) {
                Ok(icon) => Some(Arc::new(icon)),
                Err(e) => {
                    log::debug!("ignoring a notification icon: {e}");
                    None
                }
            };
            *state = State::Decoded(icon);
        }
        match &*state {
            State::Decoded(icon) => icon.clone(),
            State::Encoded(_) => None,
        }
    }

    /// The bytes it holds, encoded or decoded.
    #[must_use]
    pub fn size(&self) -> usize {
        match self.state.lock().as_deref() {
            Ok(State::Encoded(encoded)) => encoded.len(),
            Ok(State::Decoded(Some(icon))) => icon.rgba.len(),
            Ok(State::Decoded(None)) | Err(_) => 0,
        }
    }
}

/// Two notifications have the same icon when they share it.
impl PartialEq for IconData {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

impl Eq for IconData {}

/// Decodes a PNG, JPEG or GIF image (the first frame of a GIF) and scales
/// it down to at most [`MAX_SHOWN_SIDE`] pixels on its longer side.
fn decode(data: &[u8]) -> Result<Icon, String> {
    let (width, height, rgba) = if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        decode_png(data, MAX_SIDE, MAX_DECODED as usize).map_err(|e| match e {
            PngError::TooLarge => "the PNG is too large for an icon".to_owned(),
            e => format!("bad PNG: {e}"),
        })?
    } else if data.starts_with(&[0xff, 0xd8, 0xff]) {
        decode_jpeg(data)?
    } else if data.starts_with(b"GIF8") {
        decode_gif(data)?
    } else {
        return Err("not a PNG, JPEG or GIF image".into());
    };
    if width == 0 || height == 0 || rgba.len() != width as usize * height as usize * 4 {
        return Err("the image has no pixels".into());
    }
    Ok(scale_down(width, height, rgba))
}

fn check_size(width: u32, height: u32) -> Result<(), String> {
    if width > MAX_SIDE || height > MAX_SIDE {
        return Err(format!("{width}x{height} is too large for an icon"));
    }
    Ok(())
}

/// Why [`decode_png`] gave up.
#[derive(Debug)]
pub(super) enum PngError {
    TooLarge,
    Decoding(png::DecodingError),
    ColorType(png::ColorType),
}

impl fmt::Display for PngError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PngError::TooLarge => f.write_str("the PNG is too large"),
            PngError::Decoding(e) => e.fmt(f),
            PngError::ColorType(c) => write!(f, "unexpected PNG color type {c:?}"),
        }
    }
}

/// Decodes a PNG to RGBA, refusing one with a side over `max_side` pixels or
/// that would take more than `max_bytes` of pixels.
pub(super) fn decode_png(
    data: &[u8],
    max_side: u32,
    max_bytes: usize,
) -> Result<(u32, u32, Vec<u8>), PngError> {
    let mut decoder =
        png::Decoder::new_with_limits(Cursor::new(data), png::Limits { bytes: max_bytes });
    decoder.set_transformations(
        png::Transformations::normalize_to_color8() | png::Transformations::ALPHA,
    );
    let mut reader = decoder.read_info().map_err(PngError::Decoding)?;
    let (width, height) = (reader.info().width, reader.info().height);
    if width > max_side || height > max_side || width as usize * height as usize * 4 > max_bytes {
        return Err(PngError::TooLarge);
    }
    let size = reader.output_buffer_size().ok_or(PngError::TooLarge)?;
    let mut buf = vec![0; size];
    let info = reader.next_frame(&mut buf).map_err(PngError::Decoding)?;
    buf.truncate(info.buffer_size());
    let rgba = match info.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::GrayscaleAlpha => buf
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|&[v, a]| [v, v, v, a])
            .collect(),
        other => return Err(PngError::ColorType(other)),
    };
    Ok((info.width, info.height, rgba))
}

fn decode_jpeg(data: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    let options = DecoderOptions::default()
        .set_max_width(MAX_SIDE as usize)
        .set_max_height(MAX_SIDE as usize)
        .jpeg_set_out_colorspace(ColorSpace::RGBA);
    let mut decoder = JpegDecoder::new_with_options(Cursor::new(data), options);
    let rgba = decoder.decode().map_err(|e| format!("bad JPEG: {e:?}"))?;
    let info = decoder.info().ok_or("the JPEG has no header")?;
    Ok((u32::from(info.width), u32::from(info.height), rgba))
}

/// The first frame of a GIF, on a canvas of the image's size.
fn decode_gif(data: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    let bad = |e: gif::DecodingError| format!("bad GIF: {e}");
    let mut options = gif::DecodeOptions::new();
    options.set_color_output(gif::ColorOutput::RGBA);
    let limit = NonZeroU64::new(MAX_DECODED).expect("MAX_DECODED is not zero");
    options.set_memory_limit(gif::MemoryLimit::Bytes(limit));
    let mut decoder = options.read_info(Cursor::new(data)).map_err(bad)?;
    let (width, height) = (u32::from(decoder.width()), u32::from(decoder.height()));
    check_size(width, height)?;
    let frame = decoder
        .read_next_frame()
        .map_err(bad)?
        .ok_or("the GIF has no frame")?;
    let mut canvas = vec![0; width as usize * height as usize * 4];
    let (left, top) = (u32::from(frame.left), u32::from(frame.top));
    let frame_width = usize::from(frame.width);
    // The part of the frame inside the canvas.
    let columns = (u32::from(frame.width)).min(width.saturating_sub(left)) as usize;
    let rows = if columns == 0 {
        0
    } else {
        (u32::from(frame.height)).min(height.saturating_sub(top)) as usize
    };
    for y in 0..rows {
        let from = y * frame_width * 4;
        let Some(src) = frame.buffer.get(from..from + columns * 4) else {
            break;
        };
        let to = ((top as usize + y) * width as usize + left as usize) * 4;
        canvas[to..to + columns * 4].copy_from_slice(src);
    }
    Ok((width, height, canvas))
}

/// Averages boxes of pixels down to at most [`MAX_SHOWN_SIDE`] on the
/// longer side. Colors are weighted by alpha, so transparent pixels don't
/// darken the edges.
fn scale_down(width: u32, height: u32, rgba: Vec<u8>) -> Icon {
    let side = width.max(height);
    if side <= MAX_SHOWN_SIDE {
        return Icon {
            width,
            height,
            rgba,
        };
    }
    let new_width = (width * MAX_SHOWN_SIDE / side).max(1);
    let new_height = (height * MAX_SHOWN_SIDE / side).max(1);
    let mut out = Vec::with_capacity(new_width as usize * new_height as usize * 4);
    for out_y in 0..new_height {
        // Each box is at least one pixel: the image shrinks.
        let (y0, y1) = (
            out_y * height / new_height,
            (out_y + 1) * height / new_height,
        );
        for out_x in 0..new_width {
            let (x0, x1) = (out_x * width / new_width, (out_x + 1) * width / new_width);
            let mut sum = [0u64; 4];
            for y in y0..y1 {
                let row = (y * width) as usize * 4;
                for pixel in rgba[row + x0 as usize * 4..row + x1 as usize * 4]
                    .as_chunks::<4>()
                    .0
                {
                    let alpha = u64::from(pixel[3]);
                    for (total, &channel) in sum.iter_mut().zip(&pixel[..3]) {
                        *total += u64::from(channel) * alpha;
                    }
                    sum[3] += alpha;
                }
            }
            let count = u64::from((x1 - x0) * (y1 - y0));
            let alpha = sum[3];
            let color = |total: u64| total.checked_div(alpha).unwrap_or(0) as u8;
            out.extend([
                color(sum[0]),
                color(sum[1]),
                color(sum[2]),
                (alpha / count) as u8,
            ]);
        }
    }
    Icon {
        width: new_width,
        height: new_height,
        rgba: out,
    }
}

/// A PNG of `width`×`height` pixels, all `pixel`, for tests.
#[cfg(test)]
pub(super) fn png(width: u32, height: u32, pixel: [u8; 4]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().unwrap();
    let pixels: Vec<u8> = (0..width * height).flat_map(|_| pixel).collect();
    writer.write_image_data(&pixels).unwrap();
    writer.finish().unwrap();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_a_small_png_as_it_is() {
        let icon = decode(&png(3, 2, [1, 2, 3, 4])).unwrap();
        assert_eq!((icon.width, icon.height), (3, 2));
        assert_eq!(icon.rgba, [1, 2, 3, 4].repeat(6));
    }

    #[test]
    fn scales_large_icons_down_keeping_the_aspect() {
        let icon = decode(&png(512, 256, [200, 100, 50, 255])).unwrap();
        assert_eq!((icon.width, icon.height), (128, 64));
        assert_eq!(&icon.rgba[..4], [200, 100, 50, 255]);
        assert_eq!(icon.rgba.len(), 128 * 64 * 4);
    }

    #[test]
    fn transparent_pixels_dont_darken_the_average() {
        // A 2x1 box: one opaque red pixel and one transparent black one.
        let mut rgba = Vec::new();
        for _ in 0..MAX_SHOWN_SIDE {
            rgba.extend([255, 0, 0, 255, 0, 0, 0, 0]);
        }
        let icon = scale_down(MAX_SHOWN_SIDE * 2, 1, rgba);
        assert_eq!((icon.width, icon.height), (MAX_SHOWN_SIDE, 1));
        assert_eq!(&icon.rgba[..4], [255, 0, 0, 127]);
    }

    #[test]
    fn icon_data_decodes_once() {
        let data = IconData::new(png(1, 1, [1, 2, 3, 4]));
        assert_eq!(data.size(), png(1, 1, [1, 2, 3, 4]).len());
        let icon = data.get().unwrap();
        assert!(Arc::ptr_eq(&icon, &data.get().unwrap()));
        assert_eq!(data.size(), 4);
        let bad = IconData::new(b"junk".to_vec());
        assert!(bad.get().is_none() && bad.get().is_none());
        assert_eq!(bad.size(), 0);
    }

    #[test]
    fn refuses_huge_images_and_other_formats() {
        assert!(decode(&png(MAX_SIDE + 1, 1, [0; 4])).is_err());
        assert!(decode(b"<svg/>").is_err());
        assert!(decode(b"\x89PNG\r\n\x1a\nbroken").is_err());
        assert!(decode(b"GIF89a").is_err());
        assert!(decode(&[0xff, 0xd8, 0xff, 0xe0, 0, 0]).is_err());
    }

    #[test]
    fn decodes_the_first_gif_frame() {
        let mut out = Vec::new();
        {
            let mut encoder = gif::Encoder::new(&mut out, 4, 4, &[]).unwrap();
            let mut frame = gif::Frame::from_palette_pixels(2, 2, [0; 4], [9, 8, 7], None);
            frame.left = 1;
            frame.top = 1;
            encoder.write_frame(&frame).unwrap();
        }
        let icon = decode(&out).unwrap();
        assert_eq!((icon.width, icon.height), (4, 4));
        let at = |x: usize, y: usize| &icon.rgba[(y * 4 + x) * 4..][..4];
        assert_eq!(at(0, 0)[3], 0);
        assert_eq!(at(1, 1), [9, 8, 7, 255]);
        assert_eq!(at(2, 2), [9, 8, 7, 255]);
        assert_eq!(at(3, 3)[3], 0);
    }

    #[test]
    fn ignores_a_gif_frame_outside_the_image() {
        let mut out = Vec::new();
        {
            let mut encoder = gif::Encoder::new(&mut out, 10, 10, &[]).unwrap();
            let mut frame = gif::Frame::from_palette_pixels(1, 1, [0], [9, 8, 7], None);
            frame.left = 50;
            frame.top = 9;
            encoder.write_frame(&frame).unwrap();
        }
        let icon = decode(&out).unwrap();
        assert_eq!((icon.width, icon.height), (10, 10));
        assert!(icon.rgba.iter().all(|&b| b == 0));
    }
}
