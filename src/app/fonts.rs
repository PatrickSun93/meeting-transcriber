//! Fonts for the scripts egui's own fonts lack (Chinese, Japanese, Korean,
//! …): the system's, memory-mapped by egui's provider, so that no font file
//! is read into memory whole. The Chinese one is there from the start, the
//! others once a character needs them.

use std::sync::{Arc, OnceLock};

use eframe::egui::epaint::text::{FallbackRequest, FontInsert, FontProvider, FontTweak, Fonts};
use eframe::egui::{Color32, Context, FontData, FontDefinitions, FontFamily, FontId};
use egui_system_font_provider::SystemFontProvider;

/// Characters Chinese, Japanese and Korean share are shown in their
/// simplified Chinese form, whatever the system's language.
const LOCALE: &str = "zh-Hans";

/// The system's fonts, each shifted onto the baseline of egui's own.
pub(super) struct SystemFonts {
    system: SystemFontProvider,
    /// The Chinese font of `FontFamily::Proportional`, once egui asked.
    chinese: OnceLock<Option<FontData>>,
}

impl SystemFonts {
    fn new() -> Self {
        Self {
            system: SystemFontProvider::new().with_locale(Some(LOCALE)),
            chinese: OnceLock::new(),
        }
    }

    /// Lets `ctx` use the system's fonts. Instead of eframe's own fallback
    /// (`NativeOptions::system_font_fallback`), which would be asked first.
    pub fn install(ctx: &Context) -> Arc<Self> {
        let fonts = Arc::new(Self::new());
        ctx.add_font_provider(fonts.clone());
        fonts
    }

    /// Those used so far for `FontFamily::Proportional`, in the order egui
    /// tries them after its own. `discovered`: what egui found on demand.
    pub fn used(&self, discovered: &[FontInsert]) -> Vec<FontData> {
        let discovered = discovered
            .iter()
            .filter(|font| font.families.iter().any(|f| f.family == FontFamily::Proportional))
            .map(|font| font.data.clone());
        self.chinese
            .get()
            .cloned()
            .flatten()
            .into_iter()
            .chain(discovered)
            .collect()
    }
}

impl FontProvider for SystemFonts {
    /// The Chinese font, before any other of the system's. It has the
    /// punctuation Chinese, Japanese and Korean share (＋ 「 ，), for which
    /// the system names no font, and else a Korean font that came first
    /// would draw the Chinese characters it has, and only those.
    fn fonts_for_family(&self, family: &FontFamily) -> Vec<FontInsert> {
        let request = FallbackRequest { cluster: "中", family };
        let font = self.font_for(&request);
        if *family == FontFamily::Proportional {
            let _ = self.chinese.set(font.as_ref().map(|font| font.data.clone()));
        }
        font.into_iter().collect()
    }

    fn font_for(&self, request: &FallbackRequest<'_>) -> Option<FontInsert> {
        let mut font = self.system.font_for(request)?;
        let c = request.cluster.chars().next()?;
        font.data.tweak = baseline_tweak(&font.data, request.family, c);
        Some(font)
    }
}

/// egui centres a fallback font's line height on egui's own font. CJK fonts
/// have much taller lines, so their characters sit a few pixels above the
/// baseline and lose their tops at the top edge of a scroll area. Measures
/// how far, on a character the font has, and shifts its glyphs back down.
fn baseline_tweak(data: &FontData, family: &FontFamily, c: char) -> FontTweak {
    const SIZE: f32 = 100.0;
    let mut definitions = FontDefinitions::default();
    definitions.font_data.insert("fallback".into(), Arc::new(data.clone()));
    definitions
        .families
        .entry(family.clone())
        .or_default()
        .push("fallback".into());
    let mut fonts = Fonts::new(Default::default(), definitions);
    let galley = fonts.with_pixels_per_point(1.0).layout_no_wrap(
        format!("x{c}"),
        FontId::new(SIZE, family.clone()),
        Color32::WHITE,
    );
    let lift = match galley.rows.first().map(|row| row.row.glyphs.as_slice()) {
        Some([latin, other, ..]) => latin.pos.y - other.pos.y,
        _ => 0.0,
    };
    FontTweak {
        y_offset_factor: lift / SIZE,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use eframe::egui::{pos2, vec2};

    use super::*;
    use crate::capture::annotate::{Mark, Shape};
    use crate::capture::image::Image;
    use crate::capture::raster;

    /// egui as it starts, with nothing found yet.
    fn start() -> (Arc<SystemFonts>, Fonts) {
        let system = Arc::new(SystemFonts::new());
        let fonts =
            Fonts::new(Default::default(), FontDefinitions::default()).with_font_providers(vec![system.clone()]);
        (system, fonts)
    }

    /// Whether this system has a font for Chinese; CI's Linux has none.
    fn has_chinese() -> bool {
        !SystemFonts::new()
            .fonts_for_family(&FontFamily::Proportional)
            .is_empty()
    }

    /// Chinese next to Latin keeps its tops inside the line, so a scroll
    /// area's top edge does not cut them off; so do Japanese and Korean. Up
    /// to one screen pixel above it is let pass (the soft edge of a tall
    /// character); from half of one on, it is listed, passing or not.
    #[test]
    fn cjk_sits_on_the_baseline() {
        let (_, mut fonts) = start();
        let (mut above, mut wrong) = (Vec::new(), Vec::new());
        let mut checked = std::collections::BTreeSet::new();
        for pixels_per_point in [1.0, 2.0] {
            for size in [11.5, 14.5, 15.0, 21.0] {
                for family in [FontFamily::Proportional, FontFamily::Monospace] {
                    for c in ['한', '확', '中', '这', '測', 'あ'] {
                        let mut view = fonts.with_pixels_per_point(pixels_per_point);
                        let font = FontId::new(size, family.clone());
                        if !view.has_glyph(&font, c) {
                            continue;
                        }
                        checked.insert(c);
                        let galley = view.layout_no_wrap(format!("x{c}"), font, Color32::WHITE);
                        let [latin, cjk] = [0, 1].map(|i| galley.rows[0].row.glyphs[i]);
                        let top = cjk.pos.y + cjk.uv_rect.offset.y;
                        let bottom = top + cjk.uv_rect.size.y;
                        let case = format!("{c} at {size} pt, {pixels_per_point}x, {family:?}");
                        let over = -top * pixels_per_point;
                        if over > 0.5 {
                            above.push(format!("{over} px ({} pt) above the line: {case}", -top));
                        }
                        if over > 1.0 {
                            wrong.push(format!("{over} px above the line: {case}"));
                        }
                        // The characters dip a little below the Latin baseline.
                        if (bottom - latin.pos.y).abs() > 0.25 * size {
                            wrong.push(format!("bottom {bottom} vs baseline {}: {case}", latin.pos.y));
                        }
                    }
                }
            }
        }
        // Straight to stderr, which a passing test shows too.
        let _ = writeln!(
            std::io::stderr(),
            "CJK checked: {checked:?}, above the line: {above:#?}"
        );
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A font with tall lines, which egui alone would lift off the baseline.
    #[cfg(target_os = "macos")]
    #[test]
    fn tall_fonts_are_shifted_down() {
        let Ok(bytes) = std::fs::read("/System/Library/Fonts/Hiragino Sans GB.ttc") else {
            return;
        };
        let tweak = baseline_tweak(&FontData::from_owned(bytes), &FontFamily::Proportional, '中');
        assert!(tweak.y_offset_factor > 0.1, "{tweak:?}");
    }

    /// Whatever is shown first: the "＋" of "New meeting", a bracket, or
    /// Korean, whose font has some Chinese characters too.
    #[test]
    fn the_first_text_does_not_matter() {
        if !has_chinese() {
            return;
        }
        let font = FontId::proportional(14.5);
        for text in [
            "＋  New meeting",
            "「你好」",
            "，。、？！：（）【】《》",
            "한국어 中直接国会议",
        ] {
            let (_, mut fonts) = start();
            let mut view = fonts.with_pixels_per_point(1.0);
            view.layout_no_wrap(text.into(), font.clone(), Color32::WHITE);
            for c in text.chars().filter(|c| !('가'..='힣').contains(c)) {
                assert!(view.has_glyph(&font, c), "{c} of {text}");
            }
            // Only Korean needs another font than the Chinese one.
            let others = usize::from(text.starts_with('한') && view.has_glyph(&font, '한'));
            assert!(fonts.discovered_fonts().len() <= others, "{text}");
        }
    }

    /// Text on a screenshot is saved in the fonts the overlay showed it in:
    /// each character they have is there, where egui puts it.
    #[test]
    fn saved_text_matches_the_overlay() {
        const SIZE: f32 = 40.0;
        let font = FontId::proportional(SIZE);
        let (system, mut fonts) = start();
        for c in ['「', '한', '확', '中', '这', '測', 'あ'] {
            let mut view = fonts.with_pixels_per_point(1.0);
            if !view.has_glyph(&font, c) {
                continue;
            }
            let glyph = view.layout_no_wrap(c.into(), font.clone(), Color32::WHITE).rows[0]
                .row
                .glyphs[0];
            let top = glyph.pos.y + glyph.uv_rect.offset.y;
            let shown = [top, top + glyph.uv_rect.size.y];
            let used = system.used(fonts.discovered_fonts());
            let builtin = FontDefinitions::default();
            let image = Image {
                width: 80,
                height: 80,
                rgba: [255; 4].repeat(80 * 80),
            };
            let mark = Mark {
                shape: Shape::Text {
                    at: pos2(10.0, 10.0),
                    text: c.into(),
                    extent: vec2(SIZE, SIZE),
                },
                size: SIZE,
                color: [0, 0, 0, 255],
            };
            let out = raster::render(&image, &[mark], &raster::Fonts::new(&builtin, &used));
            let inked: Vec<usize> = (0..80)
                .filter(|y| out.rgba[y * 320..(y + 1) * 320].iter().any(|v| *v < 200))
                .collect();
            let saved = [inked.first(), inked.last()].map(|y| *y.expect("the character is drawn") as f32 - 10.0);
            for (shown, saved) in shown.iter().zip(saved) {
                assert!(
                    (shown - saved).abs() <= 3.0,
                    "{c}: {shown} in the overlay, {saved} saved"
                );
            }
        }
    }
}
