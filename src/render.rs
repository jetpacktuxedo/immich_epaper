use std::{collections::HashMap, fs::File, path::Path};

use image::imageops::{self, ColorMap, FilterType};
use image::{ExtendedColorType, ImageEncoder, ImageResult, Rgb, RgbImage, codecs::png::PngEncoder};
use serde::{Deserialize, Serialize};

use crate::AppResult;

const DEFAULT_PANEL: &str = "photopainter";

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Fit {
    #[default]
    Cover,
    Contain,
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Dither {
    #[default]
    FloydSteinberg,
    Atkinson,
    Bayer,
    None,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    width: u32,
    height: u32,
    fit: Fit,
    dither: Dither,
    brightness: f32,
    contrast: f32,
    gamma: f32,
    saturation: f32,
    red_gain: f32,
    green_gain: f32,
    blue_gain: f32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            width: 480,
            height: 800,
            fit: Fit::Cover,
            dither: Dither::FloydSteinberg,
            brightness: 0.0,
            contrast: 1.0,
            gamma: 1.0,
            saturation: 1.0,
            red_gain: 1.0,
            green_gain: 1.0,
            blue_gain: 1.0,
        }
    }
}

impl Settings {
    fn validate(self) -> Result<Self, &'static str> {
        if !(1..=4096).contains(&self.width)
            || !(1..=4096).contains(&self.height)
            || self.width * self.height > 2_000_000
        {
            return Err("width and height must be 1–4096 with at most 2,000,000 output pixels");
        }
        if !(-1.0..=1.0).contains(&self.brightness) {
            return Err("brightness must be between -1 and 1");
        }
        if !(0.1..=3.0).contains(&self.gamma) {
            return Err("gamma must be between 0.1 and 3");
        }
        if [
            self.contrast,
            self.saturation,
            self.red_gain,
            self.green_gain,
            self.blue_gain,
        ]
        .into_iter()
        .any(|value| !(0.0..=3.0).contains(&value))
        {
            return Err("contrast, saturation, and RGB gains must be between 0 and 3");
        }
        Ok(self)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestOptions {
    panel: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    fit: Option<Fit>,
    dither: Option<Dither>,
    brightness: Option<f32>,
    contrast: Option<f32>,
    gamma: Option<f32>,
    saturation: Option<f32>,
    red_gain: Option<f32>,
    green_gain: Option<f32>,
    blue_gain: Option<f32>,
}

impl RequestOptions {
    pub fn resolve(self, profiles: &Profiles) -> Result<(Settings, &Palette), &'static str> {
        let profile = profiles
            .get(self.panel.as_deref().unwrap_or(DEFAULT_PANEL))
            .ok_or("unknown panel profile")?;
        let default = profile.settings;
        let settings = Settings {
            width: self.width.unwrap_or(default.width),
            height: self.height.unwrap_or(default.height),
            fit: self.fit.unwrap_or(default.fit),
            dither: self.dither.unwrap_or(default.dither),
            brightness: self.brightness.unwrap_or(default.brightness),
            contrast: self.contrast.unwrap_or(default.contrast),
            gamma: self.gamma.unwrap_or(default.gamma),
            saturation: self.saturation.unwrap_or(default.saturation),
            red_gain: self.red_gain.unwrap_or(default.red_gain),
            green_gain: self.green_gain.unwrap_or(default.green_gain),
            blue_gain: self.blue_gain.unwrap_or(default.blue_gain),
        };
        Ok((settings.validate()?, &profile.palette))
    }

    /// Resolve rows for `/compare.png`: any parameter may be a comma-separated list with one
    /// value per row, and a scalar `height` is split evenly between the rows.
    pub fn resolve_variants<'a>(
        query: &str,
        profiles: &'a Profiles,
    ) -> Result<Vec<(Settings, &'a Palette)>, String> {
        let pairs: Vec<(String, String)> = serde_urlencoded::from_str(query)
            .map_err(|error| format!("invalid frame options: {error}"))?;
        let rows = pairs
            .iter()
            .map(|(_, value)| value.split(',').count())
            .max()
            .unwrap_or(1);
        if pairs.iter().any(|(_, value)| {
            let count = value.split(',').count();
            count > 1 && count != rows
        }) {
            return Err("comma-separated lists must have the same length".into());
        }
        let split_height = pairs
            .iter()
            .filter(|(key, _)| key == "height")
            .all(|(_, value)| !value.contains(','));
        let mut variants = Vec::with_capacity(rows);
        for row in 0..rows {
            let fields: Vec<(String, String)> = pairs
                .iter()
                .map(|(key, value)| {
                    let nth = value
                        .split(',')
                        .nth(row)
                        .unwrap_or_else(|| value.split(',').next().unwrap());
                    (key.clone(), nth.to_owned())
                })
                .collect();
            let options: RequestOptions = serde_urlencoded::from_str(
                &serde_urlencoded::to_string(&fields).expect("string pairs encode"),
            )
            .map_err(|error| format!("invalid frame options: {error}"))?;
            variants.push(options.resolve(profiles).map_err(str::to_owned)?);
        }
        if split_height {
            let total = variants[0].0.height;
            if total < rows as u32 {
                return Err(format!("height must be at least {rows} for {rows} rows"));
            }
            let share = total / rows as u32;
            for (row, (settings, _)) in variants.iter_mut().enumerate() {
                settings.height = if row + 1 < rows {
                    share
                } else {
                    total - share * (rows as u32 - 1)
                };
            }
        }
        Ok(variants)
    }
}

pub type Profiles = HashMap<String, Profile>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    #[serde(default)]
    settings: Settings,
    palette: Palette,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(transparent)]
pub struct Palette(Vec<PaletteColor>);

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PaletteColor {
    output_rgb: [u8; 3],
    match_rgb: Option<[u8; 3]>,
}

impl PaletteColor {
    fn matching_rgb(&self) -> [u8; 3] {
        self.match_rgb.unwrap_or(self.output_rgb)
    }
}

impl ColorMap for Palette {
    type Color = Rgb<u8>;

    fn index_of(&self, color: &Self::Color) -> usize {
        self.0
            .iter()
            .enumerate()
            .min_by_key(|(_, entry)| {
                let [r, g, b] = std::array::from_fn(|i| {
                    i32::from(color[i]) - i32::from(entry.matching_rgb()[i])
                });
                3 * r * r + 4 * g * g + 2 * b * b
            })
            .expect("panel palette has been validated")
            .0
    }

    fn map_color(&self, color: &mut Self::Color) {
        *color = Rgb(self.0[self.index_of(color)].matching_rgb());
    }
}

pub fn load_profiles(path: Option<&Path>) -> AppResult<Profiles> {
    let mut profiles: Profiles = if let Some(path) = path {
        serde_json::from_reader(File::open(path)?)?
    } else {
        Profiles::new()
    };
    profiles
        .entry(DEFAULT_PANEL.to_owned())
        .or_insert_with(|| Profile {
            settings: Settings::default(),
            palette: Palette(
                [
                    [0, 0, 0],
                    [255, 255, 255],
                    [255, 0, 0],
                    [0, 255, 0],
                    [0, 0, 255],
                    [255, 255, 0],
                ]
                .into_iter()
                .map(|output_rgb| PaletteColor {
                    output_rgb,
                    match_rgb: None,
                })
                .collect(),
            ),
        });
    for (name, profile) in &profiles {
        profile
            .settings
            .validate()
            .map_err(|error| format!("panel {name}: {error}"))?;
        if !(2..=16).contains(&profile.palette.0.len()) {
            return Err(format!("panel {name}: palette must contain 2–16 colors").into());
        }
    }
    Ok(profiles)
}

pub fn png(source: &RgbImage, settings: Settings, palette: &Palette) -> ImageResult<Vec<u8>> {
    encode(&quantize(source, settings, palette), settings.width, settings.height)
}

/// Render each variant into a horizontal band of the same panel and stack them
/// top to bottom, so one frame can show several settings side by side.
pub fn comparison(
    source: &RgbImage,
    variants: &[(Settings, Palette)],
) -> ImageResult<Vec<u8>> {
    let (_, palette) = &variants[0];
    let width = variants.iter().map(|(s, _)| s.width).max().unwrap_or(1);
    let height = variants.iter().map(|(s, _)| s.height).sum::<u32>().max(1);
    let padding = Rgb(palette.0[palette.index_of(&Rgb([255; 3]))].output_rgb);
    let mut canvas = RgbImage::from_pixel(width, height, padding);
    let mut y = 0;
    for (settings, palette) in variants {
        let band = quantize(source, *settings, palette);
        imageops::replace(
            &mut canvas,
            &band,
            i64::from((width - settings.width) / 2),
            i64::from(y),
        );
        y += settings.height;
    }
    encode(&canvas, width, height)
}

fn encode(image: &RgbImage, width: u32, height: u32) -> ImageResult<Vec<u8>> {
    let mut bytes = Vec::new();
    PngEncoder::new(&mut bytes).write_image(
        image.as_raw(),
        width,
        height,
        ExtendedColorType::Rgb8,
    )?;
    Ok(bytes)
}

fn quantize(source: &RgbImage, settings: Settings, palette: &Palette) -> RgbImage {
    let mut image = resize(source, settings);
    let gains = [settings.red_gain, settings.green_gain, settings.blue_gain];
    let saturation_delta = settings.saturation - 1.0;
    for pixel in image.pixels_mut() {
        let corrected = std::array::from_fn(|i| {
            let value = (f32::from(pixel[i]) / 255.0).powf(settings.gamma);
            ((value - 0.5) * settings.contrast + 0.5 + settings.brightness) * gains[i]
        });
        let [red, green, blue] = corrected;
        let luma = 0.2126 * red + 0.7152 * green + 0.0722 * blue;
        pixel.0 = corrected.map(|channel| {
            let saturated = channel + saturation_delta * (channel - luma);
            (saturated.clamp(0.0, 1.0) * 255.0).round() as u8
        });
    }
    match settings.dither {
        Dither::FloydSteinberg if image.width() > 1 => imageops::dither(&mut image, palette),
        // imageops::dither requires a row of at least two pixels.
        Dither::FloydSteinberg if image.height() > 1 => {
            let mut row = imageops::rotate270(&image);
            imageops::dither(&mut row, palette);
            image = imageops::rotate90(&row);
        }
        // Atkinson: pass 1/8 of the error to each of four neighbors and drop the
        // rest, which keeps the image brighter and more contrasty than Floyd–Steinberg.
        Dither::Atkinson => {
            let (width, height) = (image.width() as i64, image.height() as i64);
            let data = image.as_mut();
            for y in 0..height {
                for x in 0..width {
                    let offset = (y * width + x) as usize * 3;
                    let old = Rgb([data[offset], data[offset + 1], data[offset + 2]]);
                    let nearest = palette.0[palette.index_of(&old)].matching_rgb();
                    data[offset..offset + 3].copy_from_slice(&nearest);
                    let error: [i16; 3] = std::array::from_fn(|i| i16::from(old[i]) - i16::from(nearest[i]));
                    for (dx, dy) in [(1, 0), (-1, 1), (0, 1), (1, 1)] {
                        let (nx, ny) = (x + dx, y + dy);
                        if nx < 0 || nx >= width || ny >= height {
                            continue;
                        }
                        let neighbor = (ny * width + nx) as usize * 3;
                        for i in 0..3 {
                            data[neighbor + i] =
                                (i16::from(data[neighbor + i]) + error[i] / 8).clamp(0, 255) as u8;
                        }
                    }
                }
            }
        }
        Dither::Bayer => {
            const BAYER: [[i16; 4]; 4] =
                [[0, 8, 2, 10], [12, 4, 14, 6], [3, 11, 1, 9], [15, 7, 13, 5]];
            for (x, y, pixel) in image.enumerate_pixels_mut() {
                let offset = (2 * BAYER[y as usize % 4][x as usize % 4] - 15) * 8;
                for channel in &mut pixel.0 {
                    *channel = (i16::from(*channel) + offset).clamp(0, 255) as u8;
                }
            }
        }
        Dither::FloydSteinberg | Dither::None => {}
    }
    for pixel in image.pixels_mut() {
        *pixel = Rgb(palette.0[palette.index_of(pixel)].output_rgb);
    }

    let (width, height) = (settings.width, settings.height);
    if image.dimensions() != (width, height) {
        let padding = palette.0[palette.index_of(&Rgb([255; 3]))].output_rgb;
        let mut canvas = RgbImage::from_pixel(width, height, Rgb(padding));
        imageops::replace(
            &mut canvas,
            &image,
            i64::from((width - image.width()) / 2),
            i64::from((height - image.height()) / 2),
        );
        image = canvas;
    }
    image
}

fn resize(source: &RgbImage, settings: Settings) -> RgbImage {
    let (source_width, source_height) = source.dimensions();
    let (width, height) = (settings.width, settings.height);
    match settings.fit {
        Fit::Cover => {
            // Crop before scaling so extreme aspect ratios cannot create a huge intermediate image.
            let crop_width = (source_height * width / height).clamp(1, source_width);
            let crop_height = (source_width * height / width).clamp(1, source_height);
            let crop = imageops::crop_imm(
                source,
                (source_width - crop_width) / 2,
                (source_height - crop_height) / 2,
                crop_width,
                crop_height,
            );
            imageops::resize(&*crop, width, height, FilterType::Lanczos3)
        }
        Fit::Contain => {
            let fit_width = (source_width * height / source_height).clamp(1, width);
            let fit_height = (source_height * width / source_width).clamp(1, height);
            imageops::resize(source, fit_width, fit_height, FilterType::Lanczos3)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saturation_boosts_ink_selection_without_tinting_gray() {
        let source = RgbImage::from_raw(2, 1, vec![124, 100, 100, 190, 190, 190]).unwrap();
        let profiles = load_profiles(None).unwrap();
        for (query, color) in [
            ("width=2&height=1&dither=none", [0, 0, 0]),
            ("width=2&height=1&dither=none&saturation=1.25", [255, 0, 0]),
        ] {
            let request: RequestOptions = serde_urlencoded::from_str(query).unwrap();
            let (settings, palette) = request.resolve(&profiles).unwrap();
            let bytes = png(&source, settings, palette).unwrap();
            let frame = image::load_from_memory(&bytes).unwrap().into_rgb8();
            assert_eq!(frame.get_pixel(0, 0), &Rgb(color));
            assert_eq!(frame.get_pixel(1, 0), &Rgb([255; 3]));
        }
    }

    #[test]
    fn gamma_below_one_lifts_shadows_without_touching_neutral() {
        let source = RgbImage::from_pixel(2, 1, Rgb([100, 100, 100]));
        let palette = Palette(
            [[0; 3], [255; 3]]
                .into_iter()
                .map(|output_rgb| PaletteColor {
                    output_rgb,
                    match_rgb: None,
                })
                .collect(),
        );
        let settings = Settings {
            width: 2,
            height: 1,
            dither: Dither::None,
            ..Settings::default()
        };
        let render = |gamma| {
            let frame =
                image::load_from_memory(&png(&source, Settings { gamma, ..settings }, &palette).unwrap())
                    .unwrap()
                    .into_rgb8();
            frame.get_pixel(0, 0).0[0]
        };
        assert_eq!(render(1.0), 0);
        assert_eq!(render(0.5), 255);
    }

    #[test]
    fn variants_split_height_and_expand_lists() {
        let profiles = load_profiles(None).unwrap();
        let variants =
            RequestOptions::resolve_variants("dither=none,atkinson&gamma=0.9,0.9&height=500", &profiles)
                .unwrap();
        let rows = variants
            .iter()
            .map(|(settings, _)| {
                (
                    settings.height,
                    matches!(settings.dither, Dither::Atkinson),
                    settings.gamma,
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(rows, [(250, false, 0.9), (250, true, 0.9)]);
        assert!(RequestOptions::resolve_variants("dither=none,atkinson&gamma=0.9,0.9,1", &profiles).is_err());
        assert_eq!(RequestOptions::resolve_variants("", &profiles).unwrap().len(), 1);

        // Each row resolves its own panel profile, including its palette.
        let six = profiles.get(DEFAULT_PANEL).unwrap().palette.clone();
        let mut profiles = Profiles::new();
        profiles.insert(
            "two".to_owned(),
            Profile {
                settings: Settings::default(),
                palette: Palette(
                    [[0u8; 3], [255; 3]]
                        .into_iter()
                        .map(|output_rgb| PaletteColor {
                            output_rgb,
                            match_rgb: None,
                        })
                        .collect(),
                ),
            },
        );
        profiles.insert(
            "six".to_owned(),
            Profile {
                settings: Settings::default(),
                palette: six,
            },
        );
        let variants = RequestOptions::resolve_variants("panel=six,two", &profiles).unwrap();
        assert_eq!(
            variants.iter().map(|(_, palette)| palette.0.len()).collect::<Vec<_>>(),
            [6, 2]
        );
    }

    #[test]
    fn comparison_stacks_rows_top_to_bottom() {
        let source = RgbImage::from_pixel(2, 2, Rgb([128; 3]));
        let profiles = load_profiles(None).unwrap();
        let variants = RequestOptions::resolve_variants("width=2&height=4&brightness=1,-1", &profiles)
            .unwrap()
            .into_iter()
            .map(|(settings, palette)| (settings, palette.clone()))
            .collect::<Vec<_>>();
        let frame = image::load_from_memory(&comparison(&source, &variants).unwrap())
            .unwrap()
            .into_rgb8();
        assert_eq!(frame.dimensions(), (2, 4));
        assert_eq!(frame.get_pixel(0, 0), &Rgb([255; 3]));
        assert_eq!(frame.get_pixel(0, 3), &Rgb([0; 3]));
    }

    #[test]
    fn atkinson_diffuses_error_and_stays_in_palette() {
        let source = RgbImage::from_fn(8, 2, |x, _| Rgb([100 + x as u8 * 10; 3]));
        let palette = Palette(
            [[0; 3], [255; 3]]
                .into_iter()
                .map(|output_rgb| PaletteColor {
                    output_rgb,
                    match_rgb: None,
                })
                .collect(),
        );
        let render = |dither| {
            let settings = Settings {
                width: 8,
                height: 2,
                dither,
                ..Settings::default()
            };
            image::load_from_memory(&png(&source, settings, &palette).unwrap())
                .unwrap()
                .into_rgb8()
        };
        let flat = render(Dither::None);
        let dithered = render(Dither::Atkinson);
        assert_ne!(flat, dithered);
        for pixel in dithered.pixels() {
            assert!(pixel.0 == [0; 3] || pixel.0 == [255; 3]);
        }
    }

    #[test]
    fn padded_frame_uses_driver_colors_after_matching() {
        let source = RgbImage::from_pixel(6, 3, Rgb([20, 30, 90]));
        let palette = Palette(vec![
            PaletteColor {
                output_rgb: [0; 3],
                match_rgb: None,
            },
            PaletteColor {
                output_rgb: [255; 3],
                match_rgb: None,
            },
            PaletteColor {
                output_rgb: [255, 0, 0],
                match_rgb: Some([20, 30, 90]),
            },
        ]);
        let settings = Settings {
            width: 4,
            height: 6,
            fit: Fit::Contain,
            ..Settings::default()
        };
        let bytes = png(&source, settings, &palette).unwrap();
        let frame = image::load_from_memory(&bytes).unwrap().into_rgb8();
        assert_eq!(frame.dimensions(), (4, 6));
        assert_eq!(frame.get_pixel(2, 0), &Rgb([255; 3]));
        assert_eq!(frame.get_pixel(2, 2), &Rgb([255, 0, 0]));
        assert_eq!(frame.get_pixel(2, 5), &Rgb([255; 3]));
    }
}
