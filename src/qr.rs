//! Draws the pairing code for terminals and as an image.

use anyhow::Result;
use qrcode::{Color, EcLevel, QrCode, render::unicode::Dense1x2};

const SCALE: usize = 8;
const MARGIN: usize = 4;

fn encode(code: &str) -> Result<QrCode> {
    Ok(QrCode::with_error_correction_level(code, EcLevel::L)?)
}

/// Inverted so that it scans on the usual dark terminal.
pub fn text(code: &str) -> Result<String> {
    Ok(encode(code)?
        .render::<Dense1x2>()
        .dark_color(Dense1x2::Light)
        .light_color(Dense1x2::Dark)
        .build())
}

/// For a real terminal: fixed black on white, so that it scans on any theme.
pub fn terminal(code: &str) -> Result<String> {
    let drawn = encode(code)?.render::<Dense1x2>().build();
    Ok(drawn
        .lines()
        .map(|line| format!("\x1b[38;5;16;48;5;231m{line}\x1b[0m\n"))
        .collect())
}

pub fn png(code: &str) -> Result<Vec<u8>> {
    let qr = encode(code)?;
    let (modules, colors) = (qr.width(), qr.to_colors());
    let size = (modules + 2 * MARGIN) * SCALE;
    let mut pixels = vec![255u8; size * size];
    for (i, _) in colors
        .iter()
        .enumerate()
        .filter(|(_, c)| **c == Color::Dark)
    {
        let (x, y) = (
            (i % modules + MARGIN) * SCALE,
            (i / modules + MARGIN) * SCALE,
        );
        for row in y..y + SCALE {
            pixels[row * size + x..row * size + x + SCALE].fill(0);
        }
    }
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, size as u32, size as u32);
    encoder.set_color(png::ColorType::Grayscale);
    encoder.write_header()?.write_image_data(&pixels)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads a code back like a phone would; `dark` tells what a point shows.
    fn scan(size: usize, dark: impl Fn(usize, usize) -> bool) -> String {
        let shade = |x, y| if dark(x, y) { 0 } else { 255 };
        let mut image = rqrr::PreparedImage::prepare_from_greyscale(size, size, shade);
        image.detect_grids()[0].decode().unwrap().1
    }

    #[test]
    fn a_phone_can_read_both_forms() {
        let code = format!("2@{},abc+/=,1", "Xy9/".repeat(55));

        let bytes = png(&code).unwrap();
        let mut reader = png::Decoder::new(std::io::Cursor::new(bytes))
            .read_info()
            .unwrap();
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        let size = reader.next_frame(&mut pixels).unwrap().width as usize;
        assert_eq!(scan(size, |x, y| pixels[y * size + x] == 0), code);

        // Black ink on a white background, two rows in each character.
        let drawn = terminal(&code).unwrap();
        let lines: Vec<Vec<char>> = drawn
            .lines()
            .map(|l| {
                let ink = l.strip_prefix("\x1b[38;5;16;48;5;231m").unwrap();
                ink.strip_suffix("\x1b[0m").unwrap().chars().collect()
            })
            .collect();
        let ink = |x: usize, y: usize| match lines.get(y / 2).and_then(|l| l.get(x)) {
            Some('█') => true,
            Some('▀') => y.is_multiple_of(2),
            Some('▄') => !y.is_multiple_of(2),
            _ => false,
        };
        let size = lines[0].len();
        assert_eq!(scan(size * 4, |x, y| ink(x / 4, y / 4)), code);
    }
}
