//! Frame quality for the reel's quality floor (goals-v0.8.md phase 0): how
//! sharp a frame is, and how much of it is clipped to black or white. Both
//! come from one decode of the frame.
//!
//! Sharpness is the variance of the Laplacian — the standard cheap focus
//! measure: a sharp image has strong second derivatives everywhere, a
//! blurry one doesn't. Scores are computed on a ≤640px-wide grayscale copy
//! so numbers are comparable across sources (a 4K frame and a 1024px
//! thumbnail of the same scene otherwise score wildly differently).
//!
//! The score is content-dependent (a clean sky scores near zero even in
//! perfect focus), so callers use it as a *relative* gate over candidates
//! with a conservative floor, never as an absolute verdict.
//!
//! Exposure ([`Exposure`]) is measured on a grid of square cells
//! [`EXPOSURE_CELLS`] along the short side, so the shares mean the same at
//! any size and either way up.

use crate::error::{Error, Result};
use crate::video;
use image::{DynamicImage, GrayImage, imageops::FilterType};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Width sharpness is measured at. Images narrower than this are used
/// as-is (upscaling adds no information and softens the measure).
const MEASURE_WIDTH: u32 = 640;

/// Cells along the short side of the exposure grid (fewer on a smaller
/// picture: one per pixel). Cells are square, so a 16:9 frame has 160x90
/// cells whichever way up it is.
pub const EXPOSURE_CELLS: u32 = 90;
/// A cell whose mean luma is at most this is near black.
pub const NEAR_BLACK: u8 = 20;
/// A cell whose mean luma is at least this is blown out.
pub const NEAR_WHITE: u8 = 245;
/// A cell whose brightest pixel reaches this holds a light: a lit window,
/// a street lamp, a star. The maximum, not the mean, so a point of light
/// one pixel wide still counts.
pub const LIT: u8 = 128;

// Thresholds measured on the synthetic set in the tests (the values are
// recorded there): a clipped frame scores black or white 1.0000, the darkest
// night scene that must pass (a moon and five lamps on black) keeps lit
// ≥ 0.0017 at video, portrait and thumbnail scale, and the brightest scene
// that must pass (a sky 40% blown) stays at white ≤ 0.40.
/// [`Clipped::Dark`]: at least this share of cells is near black ...
pub const DARK_BLACK: f32 = 0.90;
/// ... and fewer than this share holds a light.
pub const DARK_LIT: f32 = 0.0005;
/// [`Clipped::Blown`]: at least this share of cells is blown out.
pub const BLOWN_WHITE: f32 = 0.85;

/// How much of a frame is clipped, as shares (0..1) of the exposure grid's
/// cells.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Exposure {
    /// Cells whose mean is at most [`NEAR_BLACK`].
    pub black: f32,
    /// Cells whose mean is at least [`NEAR_WHITE`].
    pub white: f32,
    /// Cells whose brightest pixel reaches [`LIT`].
    pub lit: f32,
}

/// A frame too badly exposed to show early in a reel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Clipped {
    /// Mostly near black, with no lights to speak of (a lens cap, a
    /// pocket, a night with nothing lit).
    Dark,
    /// Mostly blown out to white.
    Blown,
}

impl Exposure {
    /// Whether the frame is clipped. A dark frame with lights in it (a city
    /// at night, a starfield) is not.
    pub fn clipped(&self) -> Option<Clipped> {
        if self.white >= BLOWN_WHITE {
            Some(Clipped::Blown)
        } else if self.black >= DARK_BLACK && self.lit < DARK_LIT {
            Some(Clipped::Dark)
        } else {
            None
        }
    }
}

/// What one decode of a frame measures.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameQuality {
    /// Variance of the Laplacian at ≤640px wide.
    pub sharpness: f64,
    pub exposure: Exposure,
}

/// The exposure of a grayscale picture: one pass that keeps each cell's
/// mean and maximum.
pub fn exposure(gray: &GrayImage) -> Exposure {
    let (w, h) = gray.dimensions();
    if w == 0 || h == 0 {
        return Exposure::default();
    }
    let short = w.min(h) as u64;
    let across = short.min(EXPOSURE_CELLS as u64);
    let cols = (w as u64 * across).div_ceil(short).max(1);
    let rows = (h as u64 * across).div_ceil(short).max(1);
    let cells = (cols * rows) as usize;
    let (mut sum, mut count, mut max) = (vec![0u64; cells], vec![0u32; cells], vec![0u8; cells]);
    for (x, y, p) in gray.enumerate_pixels() {
        let cell = (y as u64 * rows / h as u64 * cols + x as u64 * cols / w as u64) as usize;
        let v = p.0[0];
        sum[cell] += v as u64;
        count[cell] += 1;
        max[cell] = max[cell].max(v);
    }
    let (mut black, mut white, mut lit, mut filled) = (0u32, 0u32, 0u32, 0u32);
    for i in 0..cells {
        if count[i] == 0 {
            continue;
        }
        filled += 1;
        let mean = sum[i] / count[i] as u64;
        black += u32::from(mean <= NEAR_BLACK as u64);
        white += u32::from(mean >= NEAR_WHITE as u64);
        lit += u32::from(max[i] >= LIT);
    }
    let share = |n: u32| n as f32 / filled.max(1) as f32;
    Exposure {
        black: share(black),
        white: share(white),
        lit: share(lit),
    }
}

/// Variance of the 4-neighbour Laplacian over the interior pixels.
pub fn laplacian_variance(gray: &GrayImage) -> f64 {
    let (w, h) = gray.dimensions();
    if w < 3 || h < 3 {
        return 0.0;
    }
    let px = |x: u32, y: u32| gray.get_pixel(x, y).0[0] as f64;
    let mut sum = 0.0f64;
    let mut sum_sq = 0.0f64;
    let n = ((w - 2) * (h - 2)) as f64;
    for y in 1..h - 1 {
        for x in 1..w - 1 {
            let lap = px(x - 1, y) + px(x + 1, y) + px(x, y - 1) + px(x, y + 1) - 4.0 * px(x, y);
            sum += lap;
            sum_sq += lap * lap;
        }
    }
    let mean = sum / n;
    (sum_sq / n - mean * mean).max(0.0)
}

/// Quality of an image file (a photo, or a photo's thumbnail).
pub fn image_quality(path: &Path) -> Result<FrameQuality> {
    crate::ensure_heic_registered();
    let img = image::open(path).map_err(|source| Error::ImageDecode {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(measure(&img))
}

/// Quality of the video frame at `ts_secs`, decoded at full size (and
/// tone-mapped when HDR). `Ok(None)` without ffmpeg.
pub fn video_quality(path: &Path, ts_secs: f64) -> Result<Option<FrameQuality>> {
    Ok(video::extract_frame(path, ts_secs, video::sdr_filter(path))?.map(|f| measure(&f)))
}

/// Both measures of one decoded picture.
pub fn measure(img: &DynamicImage) -> FrameQuality {
    let gray = img.to_luma8();
    let small = if gray.width() > MEASURE_WIDTH {
        let h = (gray.height() as u64 * MEASURE_WIDTH as u64 / gray.width() as u64).max(1) as u32;
        image::imageops::resize(&gray, MEASURE_WIDTH, h, FilterType::Triangle)
    } else {
        gray.clone()
    };
    FrameQuality {
        sharpness: laplacian_variance(&small),
        exposure: exposure(&gray),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::imageops;

    /// A checkerboard is as sharp as an image gets; blurring it must
    /// collapse the score by orders of magnitude.
    #[test]
    fn blur_collapses_the_score() {
        let sharp = GrayImage::from_fn(128, 128, |x, y| {
            image::Luma([if (x / 8 + y / 8) % 2 == 0 { 230 } else { 20 }])
        });
        let blurred = imageops::blur(&sharp, 4.0);
        let s = laplacian_variance(&sharp);
        let b = laplacian_variance(&blurred);
        assert!(s > 1000.0, "checkerboard variance: {s}");
        assert!(b < s / 20.0, "blurred {b} vs sharp {s}");
    }

    #[test]
    fn flat_image_scores_zero() {
        let flat = GrayImage::from_pixel(64, 64, image::Luma([128]));
        assert_eq!(laplacian_variance(&flat), 0.0);
    }

    #[test]
    fn tiny_images_do_not_panic() {
        let tiny = GrayImage::from_pixel(2, 2, image::Luma([128]));
        assert_eq!(laplacian_variance(&tiny), 0.0);
        assert_eq!(exposure(&tiny).clipped(), None);
        assert_eq!(exposure(&GrayImage::new(0, 0)), Exposure::default());
    }

    /// A deterministic pseudo-random source (Knuth's MMIX LCG), so the
    /// synthetic frames are the same on every run.
    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self) -> u32 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (self.0 >> 33) as u32
        }
        /// Uniform in `lo..=hi`.
        fn range(&mut self, lo: u32, hi: u32) -> u32 {
            lo + self.next() % (hi - lo + 1)
        }
    }

    #[derive(Debug, Clone, Copy)]
    enum Scene {
        Black,
        White,
        NightCity,
        Starfield,
        /// A moon and five lamps on black: the least light a night shot
        /// that must pass has.
        MoonAndLamps,
        Daylight,
        Snow,
        BrightSky,
    }

    fn disc(img: &mut image::RgbImage, cx: u32, cy: u32, r: u32, v: u8) {
        let (w, h) = img.dimensions();
        for y in cy.saturating_sub(r)..(cy + r + 1).min(h) {
            for x in cx.saturating_sub(r)..(cx + r + 1).min(w) {
                let (dx, dy) = (x as i64 - cx as i64, y as i64 - cy as i64);
                if dx * dx + dy * dy <= (r * r) as i64 {
                    img.put_pixel(x, y, image::Rgb([v, v, v]));
                }
            }
        }
    }

    /// `scene` at `w`x`h`. Features scale with the frame (a 4032-wide
    /// photo's lamp is about twice as wide as a 1920-wide frame's), so a
    /// point light is 1-2 px across at 1080p.
    fn synth(scene: Scene, w: u32, h: u32) -> DynamicImage {
        let mut rng = Lcg(w as u64 * 31 + h as u64 + scene as u64 * 1009);
        let scale = w.min(h) as f64 / 1080.0;
        let px = |n: f64| ((n * scale).round() as u32).max(1);
        let grey = |v: u32| image::Rgb([v as u8, v as u8, v as u8]);
        let mut img = image::RgbImage::new(w, h);
        let fill = |img: &mut image::RgbImage, rng: &mut Lcg, lo: u32, hi: u32| {
            for p in img.pixels_mut() {
                *p = grey(rng.range(lo, hi));
            }
        };
        match scene {
            Scene::Black => fill(&mut img, &mut rng, 0, 6),
            Scene::White => fill(&mut img, &mut rng, 250, 255),
            Scene::NightCity => {
                fill(&mut img, &mut rng, 8, 14);
                // Lit windows in the lower half, then street lights.
                for _ in 0..120 {
                    let (x, y) = (rng.range(0, w - 1), rng.range(h / 2, h - 1));
                    let v = rng.range(180, 230);
                    for yy in y..(y + px(10.0)).min(h) {
                        for xx in x..(x + px(6.0)).min(w) {
                            img.put_pixel(xx, yy, grey(v));
                        }
                    }
                }
                for _ in 0..40 {
                    let (x, y) = (rng.range(0, w - 1), rng.range(h / 3, h - 1));
                    disc(&mut img, x, y, px(3.0), 255);
                }
            }
            Scene::Starfield => {
                fill(&mut img, &mut rng, 0, 10);
                for _ in 0..300 {
                    let (x, y) = (rng.range(0, w - 1), rng.range(0, h - 1));
                    let v = rng.range(200, 255) as u8;
                    let size = px(rng.range(1, 2) as f64);
                    for yy in y..(y + size).min(h) {
                        for xx in x..(x + size).min(w) {
                            img.put_pixel(xx, yy, image::Rgb([v, v, v]));
                        }
                    }
                }
            }
            Scene::MoonAndLamps => {
                fill(&mut img, &mut rng, 0, 10);
                disc(&mut img, w / 4, h / 5, px(18.0), 230);
                for i in 0..5 {
                    disc(&mut img, w / 3 + i * w / 10, h * 4 / 5, px(2.0), 255);
                }
            }
            Scene::Daylight => {
                for (_, y, p) in img.enumerate_pixels_mut() {
                    *p = if y < h / 2 {
                        grey(220 - 70 * y / (h / 2) + rng.range(0, 4))
                    } else {
                        grey(rng.range(60, 140))
                    };
                }
            }
            Scene::Snow => fill(&mut img, &mut rng, 215, 245),
            Scene::BrightSky => {
                for (_, y, p) in img.enumerate_pixels_mut() {
                    *p = if y < h * 2 / 5 {
                        grey(rng.range(248, 255))
                    } else {
                        grey(rng.range(120, 200))
                    };
                }
            }
        }
        DynamicImage::ImageRgb8(img)
    }

    /// `img` as reels measure a photo: through the 1024-px medium thumbnail
    /// (Lanczos3, JPEG q85), read back from disk.
    fn as_thumbnail(img: &DynamicImage, dir: &Path) -> DynamicImage {
        let hash = eidetic_core::Sha256::from_hex(&"ab".repeat(32)).expect("hex");
        crate::thumbnail::generate_thumbnails_from_image(img, &hash, dir).expect("thumbnail");
        let path =
            crate::thumbnail::thumbnail_path(dir, &hash, crate::thumbnail::ThumbSize::Medium);
        image::open(path).expect("thumbnail decodes")
    }

    /// Every scene at the three scales reels measure: a landscape video
    /// frame and a portrait one at full size, and a 12 MP photo through its
    /// thumbnail. Measured (black / white / lit):
    ///
    /// | scene        | video 1920x1080        | portrait 1080x1920     | photo 4032x3024 thumb  |
    /// |--------------|------------------------|------------------------|------------------------|
    /// | black        | 1.0000 0.0000 0.0000   | 1.0000 0.0000 0.0000   | 1.0000 0.0000 0.0000   |
    /// | white        | 0.0000 1.0000 1.0000   | 0.0000 1.0000 1.0000   | 0.0000 1.0000 1.0000   |
    /// | night city   | 0.9790 0.0000 0.0261   | 0.9794 0.0000 0.0265   | 0.9736 0.0000 0.0312   |
    /// | starfield    | 1.0000 0.0000 0.0224   | 1.0000 0.0000 0.0228   | 1.0000 0.0000 0.0130   |
    /// | moon + lamps | 0.9991 0.0000 0.0017   | 0.9992 0.0000 0.0023   | 0.9989 0.0000 0.0031   |
    /// | daylight     | 0.0000 0.0000 1.0000   | 0.0000 0.0000 1.0000   | 0.0000 0.0000 0.5000   |
    /// | snow         | 0.0000 0.0000 1.0000   | 0.0000 0.0000 1.0000   | 0.0000 0.0000 1.0000   |
    /// | bright sky   | 0.0000 0.4000 1.0000   | 0.0000 0.4000 1.0000   | 0.0000 0.3889 1.0000   |
    ///
    /// So the clipped frames sit at 1.0 and every scene that must pass is far
    /// from [`BLOWN_WHITE`] (0.85); the darkest passing scene keeps a lit
    /// share over 3x [`DARK_LIT`] at every scale (0.0005, so 7 lit cells of
    /// a 16:9 frame's 14400, or 5 of a 4:3 thumbnail's 10800, still read
    /// as dark).
    #[test]
    fn exposure_on_the_synthetic_set() {
        use Scene::*;
        let scenes = [
            Black,
            White,
            NightCity,
            Starfield,
            MoonAndLamps,
            Daylight,
            Snow,
            BrightSky,
        ];
        let scales = [
            ("video", 1920, 1080),
            ("portrait", 1080, 1920),
            ("photo", 4032, 3024),
        ];
        // Each frame is built and measured on its own thread: a 12 MP
        // Lanczos resize is slow in a debug build.
        let measured: Vec<(Scene, &str, Exposure)> = std::thread::scope(|s| {
            let jobs: Vec<_> = scenes
                .iter()
                .flat_map(|&scene| scales.iter().map(move |&scale| (scene, scale)))
                .map(|(scene, (label, w, h))| {
                    s.spawn(move || {
                        let frame = synth(scene, w, h);
                        let frame = if label == "photo" {
                            let dir = tempfile::tempdir().expect("tempdir");
                            as_thumbnail(&frame, dir.path())
                        } else {
                            frame
                        };
                        (scene, label, exposure(&frame.to_luma8()))
                    })
                })
                .collect();
            jobs.into_iter().map(|j| j.join().expect("job")).collect()
        });
        for (scene, label, e) in measured {
            println!(
                "{scene:?} {label}: black {:.4} white {:.4} lit {:.4} -> {:?}",
                e.black,
                e.white,
                e.lit,
                e.clipped()
            );
            let want = match scene {
                Black => Some(Clipped::Dark),
                White => Some(Clipped::Blown),
                _ => None,
            };
            assert_eq!(e.clipped(), want, "{scene:?} {label}: {e:?}");
            if matches!(scene, NightCity | Starfield | MoonAndLamps) {
                assert!(
                    e.black >= DARK_BLACK,
                    "{scene:?} {label} is a dark scene: {e:?}"
                );
                assert!(
                    e.lit >= 2.0 * DARK_LIT,
                    "{scene:?} {label} keeps its lights with margin: {e:?}"
                );
            }
        }
    }

    #[test]
    fn clipped_follows_the_thresholds() {
        let e = |black, white, lit| Exposure { black, white, lit };
        assert_eq!(e(0.95, 0.0, 0.0).clipped(), Some(Clipped::Dark));
        assert_eq!(e(DARK_BLACK, 0.0, DARK_LIT).clipped(), None, "lit enough");
        assert_eq!(e(0.89, 0.0, 0.0).clipped(), None, "not dark enough");
        assert_eq!(e(0.0, BLOWN_WHITE, 1.0).clipped(), Some(Clipped::Blown));
        assert_eq!(e(0.0, 0.84, 1.0).clipped(), None);
        assert_eq!(
            serde_json::to_value(Clipped::Dark).unwrap(),
            serde_json::json!("dark")
        );
    }

    /// Calibration diagnostic, not an assertion: prints the score of every
    /// image under EIDETIC_SHARPNESS_DIR (and each video's 2s frame) so a
    /// gate threshold can be sanity-checked against real media.
    /// Run: EIDETIC_SHARPNESS_DIR=<dir> cargo test -p eidetic-ingest \
    ///      calibrate_sharpness -- --ignored --nocapture
    #[test]
    #[ignore]
    fn calibrate_sharpness_on_real_media() {
        let Some(dir) = std::env::var_os("EIDETIC_SHARPNESS_DIR") else {
            eprintln!("set EIDETIC_SHARPNESS_DIR to run");
            return;
        };
        let mut entries: Vec<_> = walkdir::WalkDir::new(dir)
            .into_iter()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_file())
            .map(|e| e.into_path())
            .collect();
        entries.sort();
        for path in entries {
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            let quality = match ext.as_str() {
                "jpg" | "jpeg" | "png" | "webp" | "heic" => image_quality(&path).ok(),
                "mp4" | "mov" | "mkv" => video_quality(&path, 2.0).unwrap_or(None),
                _ => None,
            };
            if let Some(q) = quality {
                let e = q.exposure;
                println!(
                    "{:>10.1}  black {:.4} white {:.4} lit {:.4} {:?}  {}",
                    q.sharpness,
                    e.black,
                    e.white,
                    e.lit,
                    e.clipped(),
                    path.display()
                );
            }
        }
    }
}
