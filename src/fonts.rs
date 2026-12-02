//! Font setup.
//!
//! The UI uses "8823 Gothic", bundled into the binary: JetBrains Mono for Latin and
//! BIZ UDゴシック for Japanese, merged into ONE font by `tools/build_font.py`.
//! Because both scripts share one set of vertical metrics, mixed names like
//! "2610_研究AIを作る.pdf" sit on a single baseline, and the Japanese glyphs are scaled
//! to 92% and lowered slightly so they line up optically with the Latin. (Pairing a Latin font with a
//! separate Japanese fallback makes kana/kanji ride higher or lower than the Latin.)
//! A full-width character advances by two half-width cells.
//! The system's Japanese font stays loaded as a last resort for rare glyphs.

use eframe::egui::{self, FontData, FontDefinitions, FontFamily};
use std::path::PathBuf;
use std::sync::Arc;

/// (file, face index inside a .ttc)
fn candidates() -> Vec<(PathBuf, u32)> {
    let mut v = Vec::new();
    #[cfg(windows)]
    {
        let fonts = std::env::var_os("WINDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("C:\\Windows"))
            .join("Fonts");
        // Yu Gothic UI (Win 8.1+), Meiryo UI, MS Gothic as last resort.
        v.push((fonts.join("YuGothM.ttc"), 1));
        v.push((fonts.join("YuGothR.ttc"), 1));
        v.push((fonts.join("meiryo.ttc"), 2));
        v.push((fonts.join("msgothic.ttc"), 0));
    }
    #[cfg(target_os = "macos")]
    {
        // Hiragino Sans (ヒラギノ角ゴシック) ships with every macOS; W4 reads best at UI sizes.
        for w in ["W4", "W3", "W5"] {
            v.push((PathBuf::from(format!("/System/Library/Fonts/ヒラギノ角ゴシック {w}.ttc")), 0));
        }
        v.push((PathBuf::from("/System/Library/Fonts/Hiragino Sans GB.ttc"), 0));
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        for p in [
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc",
        ] {
            v.push((PathBuf::from(p), 0));
        }
    }
    v
}

static BUNDLED: &[u8] = include_bytes!("../assets/fonts/8823Gothic-Regular.ttf");

// egui's fallback fonts, minus Hack and Ubuntu-Light (8823 Gothic covers what they do).
// Copied from epaint_default_fonts 0.37 so the egui `default_fonts` feature can stay
// off; with it on, Hack and Ubuntu-Light are linked in even when unused.
static EGUI_ICONS: &[u8] = include_bytes!("../assets/fonts/egui/egui-icons.ttf");
static NOTO_EMOJI: &[u8] = include_bytes!("../assets/fonts/egui/NotoEmoji-Regular.ttf");
static EMOJI_ICON: &[u8] = include_bytes!("../assets/fonts/egui/emoji-icon-font.ttf");

/// Same fonts, order and scaling as egui's own defaults (after its Hack/Ubuntu-Light).
fn egui_fallbacks() -> FontDefinitions {
    let mut fonts = FontDefinitions::empty();
    let tweak = |bytes: &'static [u8], scale: f32| {
        Arc::new(FontData::from_static(bytes).tweak(egui::FontTweak { scale, ..Default::default() }))
    };
    fonts.font_data.insert("egui-icons".into(), tweak(EGUI_ICONS, 0.90));
    fonts.font_data.insert("NotoEmoji-Regular".into(), tweak(NOTO_EMOJI, 0.81));
    fonts.font_data.insert("emoji-icon-font".into(), tweak(EMOJI_ICON, 0.90));
    let list: Vec<String> = ["egui-icons", "NotoEmoji-Regular", "emoji-icon-font"].map(String::from).into();
    fonts.families.insert(FontFamily::Proportional, list.clone());
    fonts.families.insert(FontFamily::Monospace, list);
    fonts
}

/// Returns a description of the font in use, for the status bar.
pub fn install(ctx: &egui::Context) -> Option<String> {
    let mut fonts = egui_fallbacks();
    let mut primary = vec!["8823-gothic".to_string()];
    fonts.font_data.insert("8823-gothic".into(), Arc::new(FontData::from_static(BUNDLED)));
    let mut desc = "8823 Gothic (JetBrains Mono + BIZ UDゴシック)".to_string();

    // FONT_8823=/path/to/font.ttf overrides the UI font.
    if let Some(p) = std::env::var_os("FONT_8823") {
        if let Ok(bytes) = std::fs::read(&p) {
            fonts.font_data.insert("user".into(), Arc::new(FontData::from_owned(bytes)));
            primary.insert(0, "user".into());
            desc = PathBuf::from(p).display().to_string();
        }
    }
    for fam in [FontFamily::Proportional, FontFamily::Monospace] {
        if let Some(list) = fonts.families.get_mut(&fam) {
            for (i, name) in primary.iter().enumerate() {
                list.insert(i, name.clone());
            }
        }
    }

    // System Japanese font as a last resort for anything the bundled font lacks.
    for (path, index) in candidates() {
        let Ok(bytes) = std::fs::read(&path) else { continue };
        let index = if index < ttc_face_count(&bytes) { index } else { 0 };
        let mut data = FontData::from_owned(bytes);
        data.index = index;
        fonts.font_data.insert("ja-system".into(), Arc::new(data));
        for fam in [FontFamily::Proportional, FontFamily::Monospace] {
            if let Some(list) = fonts.families.get_mut(&fam) {
                list.push("ja-system".into());
            }
        }
        break;
    }

    ctx.set_fonts(fonts);
    Some(desc)
}

/// Number of faces in a TrueType collection (1 for a plain .ttf/.otf).
fn ttc_face_count(b: &[u8]) -> u32 {
    if b.len() >= 12 && &b[0..4] == b"ttcf" {
        u32::from_be_bytes([b[8], b[9], b[10], b[11]])
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Shortcut labels are full of symbols (⌘ ⇧ ↩ …). One that no loaded font can draw shows
    /// as an empty box, as ⌫ did in the Mac's menus.
    #[test]
    fn every_shortcut_label_can_be_drawn() {
        let ctx = egui::Context::default();
        install(&ctx);
        let mut labels: Vec<String> = crate::plat::help().into_iter().flat_map(|(keys, what)| [keys, what]).collect();
        for keys in [crate::plat::DELETE_KEY, crate::plat::BACK_KEY, crate::plat::FWD_KEY, "Ctrl+Shift+Alt+Enter", "Esc", "Tab", "Delete"] {
            labels.push(crate::plat::keys(keys));
        }
        ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.fonts_mut(|fonts| {
                let font = egui::FontId::proportional(12.0);
                for label in &labels {
                    for ch in label.chars() {
                        assert!(fonts.has_glyph(&font, ch), "no glyph for {ch:?} in {label:?}");
                    }
                }
            });
        }).drop_without_applying_deltas();
    }

    #[test]
    fn bundled_font_aligns_fullwidth_and_halfwidth_text() {
        let ctx = egui::Context::default();
        let mut definitions = FontDefinitions::empty();
        definitions.font_data.insert("bundled".into(), Arc::new(FontData::from_static(BUNDLED)));
        definitions.families.insert(FontFamily::Proportional, vec!["bundled".into()]);
        ctx.set_fonts(definitions);

        ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.fonts_mut(|fonts| {
                let font = egui::FontId::proportional(12.0);
                let cell = fonts.glyph_width(&font, '0');
                assert!(cell > 0.0);
                for ch in " AWilm09éｱｶﾞ".chars() {
                    assert!(fonts.has_glyph(&font, ch), "missing {ch:?}");
                    assert_eq!(fonts.glyph_width(&font, ch), cell, "{ch:?}");
                }
                for ch in "Ａ０日本語あいうカタカナ。、「」　".chars() {
                    assert!(fonts.has_glyph(&font, ch), "missing {ch:?}");
                    assert_eq!(fonts.glyph_width(&font, ch), 2.0 * cell, "{ch:?}");
                }
                let mixed = fonts.layout_no_wrap("A研究ｶ1".into(), font.clone(), egui::Color32::WHITE);
                let latin = fonts.layout_no_wrap("1234567".into(), font, egui::Color32::WHITE);
                assert_eq!(mixed.size().x, latin.size().x);
            });
        }).drop_without_applying_deltas();
    }
}
