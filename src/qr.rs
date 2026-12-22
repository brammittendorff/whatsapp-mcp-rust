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
    #[test]
    fn both_forms_are_drawn() {
        let code = "2@".to_string() + &"x".repeat(230);
        assert!(super::text(&code).unwrap().lines().count() > 20);
        let drawn = super::terminal(&code).unwrap();
        assert!(
            drawn
                .lines()
                .all(|l| l.starts_with("\x1b[") && l.ends_with("\x1b[0m"))
        );
        assert!(super::png(&code).unwrap().starts_with(b"\x89PNG"));
    }
}
