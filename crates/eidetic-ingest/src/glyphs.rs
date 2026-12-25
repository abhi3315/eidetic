//! A tiny 5x7 bitmap font for labels drawn into generated images (preview
//! sheets, the screen's numbered frame grid). Only the characters those
//! labels use exist; any other character draws nothing.

use image::{Rgb, RgbImage};

/// Columns one character takes, gap included, at scale 1.
pub const ADVANCE: u32 = 6;
/// Rows one line takes at scale 1.
pub const HEIGHT: u32 = 7;

/// Draw `text` in white with its top-left corner at (`x`, `y`), each font
/// pixel `scale` image pixels wide. Pixels outside the image are skipped.
pub fn draw_text(img: &mut RgbImage, x: u32, y: u32, scale: u32, text: &str) {
    for (i, c) in text.chars().enumerate() {
        let Some(rows) = glyph(c) else { continue };
        let gx = x + i as u32 * ADVANCE * scale;
        for (r, bits) in rows.iter().enumerate() {
            for col in 0..5u32 {
                if bits & (0b10000 >> col) == 0 {
                    continue;
                }
                for dy in 0..scale {
                    for dx in 0..scale {
                        let (px, py) = (gx + col * scale + dx, y + r as u32 * scale + dy);
                        if px < img.width() && py < img.height() {
                            img.put_pixel(px, py, Rgb([255, 255, 255]));
                        }
                    }
                }
            }
        }
    }
}

/// A 5x7 bitmap for every character a label can contain; bit 4 is the
/// leftmost column. The labels are generated, so this is the whole alphabet.
pub fn glyph(c: char) -> Option<[u8; 7]> {
    Some(match c {
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
        '3' => [0x1F, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        '#' => [0x0A, 0x0A, 0x1F, 0x0A, 0x1F, 0x0A, 0x0A],
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1E],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'N' => [0x11, 0x11, 0x19, 0x15, 0x13, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x15, 0x0A],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        // Lower case so "2.50s" cannot be misread as "2.505".
        's' => [0x00, 0x00, 0x0F, 0x10, 0x0E, 0x01, 0x1E],
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lit(img: &RgbImage) -> Vec<(u32, u32)> {
        img.enumerate_pixels()
            .filter(|(_, _, p)| p.0 == [255, 255, 255])
            .map(|(x, y, _)| (x, y))
            .collect()
    }

    #[test]
    fn a_glyph_draws_its_bitmap_at_scale_one() {
        let mut img = RgbImage::new(20, 10);
        draw_text(&mut img, 1, 2, 1, "1");
        // '1': the centre column all the way down, a foot three wide, a
        // serif to the left on the second row.
        let px = lit(&img);
        assert!(px.contains(&(3, 2)), "top of the stem");
        assert!(px.contains(&(2, 3)), "the serif");
        assert!(px.contains(&(2, 8)) && px.contains(&(4, 8)), "the foot");
        assert!(
            px.iter()
                .all(|&(x, y)| (2..5).contains(&x) && (2..9).contains(&y))
        );
        assert_eq!(px.len(), 1 + 2 + 1 + 1 + 1 + 1 + 3);
    }

    #[test]
    fn scale_four_multiplies_every_pixel_and_advances_between_characters() {
        let mut one = RgbImage::new(20, 10);
        draw_text(&mut one, 0, 0, 1, "8");
        let mut four = RgbImage::new(80, 40);
        draw_text(&mut four, 0, 0, 4, "8");
        assert_eq!(lit(&four).len(), lit(&one).len() * 16);

        let mut two = RgbImage::new(100, 40);
        draw_text(&mut two, 0, 0, 4, "88");
        let px = lit(&two);
        assert_eq!(px.len(), lit(&four).len() * 2);
        // The second character starts one advance to the right.
        assert!(px.iter().any(|&(x, _)| x >= ADVANCE * 4));
        assert!(px.iter().all(|&(x, _)| x < ADVANCE * 4 * 2));
    }

    #[test]
    fn unknown_characters_and_pixels_off_the_image_draw_nothing() {
        let mut img = RgbImage::new(6, 6);
        draw_text(&mut img, 0, 0, 1, "?");
        assert!(lit(&img).is_empty());
        draw_text(&mut img, 0, 0, 4, "8");
        assert!(!lit(&img).is_empty(), "clipped, not skipped");
    }
}
