use std::{ops::Range, sync::atomic::Ordering};

use gpui::{
    FontId, FontRun, GlyphId, LineLayout, Pixels, ShapedGlyph, ShapedGlyphs, ShapedRun, point, px,
};
use gpui_util::ResultExt as _;
use smallvec::SmallVec;
use windows::{
    Win32::Graphics::DirectWrite::*,
    core::{BOOL, HSTRING, Interface as _, PCWSTR, Result},
};

use super::{
    DirectWriteComponents, DirectWriteState, FontInfo, StringIndexConverter,
    glyph_utf16_start_indices,
};

#[derive(Clone, Copy, PartialEq)]
enum Script {
    Common,
    Latin,
    Cyrillic,
}

fn script(character: char) -> Option<Script> {
    match character {
        'A'..='Z' | 'a'..='z' | 'À'..='Ö' | 'Ø'..='ö' | 'ø'..='ɏ' => Some(Script::Latin),
        '\u{400}'..='\u{482}' | '\u{48A}'..='\u{52F}' => Some(Script::Cyrillic),
        ' '..='~'
        | '\u{A0}'
        | '£'
        | '§'
        | '«'
        | '°'
        | '±'
        | '·'
        | '»'
        | '×'
        | '÷'
        | '–'
        | '—'
        | '‘'..='‟'
        | '•'
        | '…'
        | '€'
        | '№' => Some(Script::Common),
        _ => None,
    }
}

pub(super) struct PlainTextAnalyzer {
    analyzer: IDWriteTextAnalyzer1,
    common: Option<DWRITE_SCRIPT_ANALYSIS>,
    latin: Option<DWRITE_SCRIPT_ANALYSIS>,
    cyrillic: Option<DWRITE_SCRIPT_ANALYSIS>,
}

impl PlainTextAnalyzer {
    pub(super) fn new(factory: &IDWriteFactory5) -> Result<Self> {
        // SAFETY: `factory` is a live COM object.
        let analyzer: IDWriteTextAnalyzer1 = unsafe { factory.CreateTextAnalyzer()? }.cast()?;
        let script = |code: &[u8; 4]| {
            (0..512)
                .map(|script| DWRITE_SCRIPT_ANALYSIS {
                    script,
                    shapes: DWRITE_SCRIPT_SHAPES_DEFAULT,
                })
                .map_while(|analysis| {
                    let mut properties = DWRITE_SCRIPT_PROPERTIES::default();
                    // SAFETY: `properties` outlives the call, and an unknown script id is an error.
                    unsafe { analyzer.GetScriptProperties(analysis, &mut properties) }.ok()?;
                    Some((analysis, properties))
                })
                .find(|(_, properties)| properties.isoScriptCode == u32::from_le_bytes(*code))
                .map(|(analysis, _)| analysis)
        };
        let [common, latin, cyrillic] = [b"Zyyy", b"Latn", b"Cyrl"].map(script);
        Ok(Self {
            analyzer,
            common,
            latin,
            cyrillic,
        })
    }

    fn nominal_glyphs(&self, text: &[u16], font: &FontInfo, glyphs: &mut [u16]) -> Option<bool> {
        let glyphs = &mut glyphs[..text.len()];
        let mut start = 0;
        while start < text.len() {
            let (mut simple, mut read) = (BOOL::default(), 0);
            // SAFETY: Both pointers cover the rest of `text`: `glyphs` is as long as `text`, and
            // slicing it checks that.
            unsafe {
                self.analyzer.GetTextComplexity(
                    PCWSTR(text[start..].as_ptr()),
                    (text.len() - start) as u32,
                    &font.font_face,
                    &mut simple,
                    &mut read,
                    Some(glyphs[start..].as_mut_ptr()),
                )
            }
            .log_err()?;
            if !simple.as_bool() || read == 0 {
                return Some(false);
            }
            start += read as usize;
        }
        Some(true)
    }
}

const MAX_KEPT_SCRATCH: usize = 8 * 1024;

#[derive(Default)]
pub(super) struct PlainTextScratch {
    text: Vec<u16>,
    glyphs: Vec<u16>,
    design_advances: Vec<i32>,
    clusters: Vec<u16>,
    text_properties: Vec<DWRITE_SHAPING_TEXT_PROPERTIES>,
    glyph_properties: Vec<DWRITE_SHAPING_GLYPH_PROPERTIES>,
    advances: Vec<f32>,
    offsets: Vec<DWRITE_GLYPH_OFFSET>,
    glyph_starts: Vec<usize>,
    index_converter: StringIndexConverter,
}

impl PlainTextScratch {
    fn place_nominal_glyphs(
        &mut self,
        font: &FontInfo,
        font_size: f32,
        range: Range<usize>,
    ) -> Option<()> {
        let count = range.len();
        self.design_advances.resize(count, 0);
        let mut metrics = DWRITE_FONT_METRICS1::default();
        // SAFETY: `glyphs[range]` and `design_advances` both have `count` elements, and `metrics`
        // outlives the call.
        unsafe {
            font.font_face.GetMetrics(&mut metrics);
            font.font_face.GetDesignGlyphAdvances(
                count as u32,
                self.glyphs[range].as_ptr(),
                self.design_advances.as_mut_ptr(),
                false,
            )
        }
        .log_err()?;
        let scale = font_size / f32::from(metrics.Base.designUnitsPerEm);
        self.advances.clear();
        self.advances.extend(
            self.design_advances
                .iter()
                .map(|&advance| advance as f32 * scale),
        );
        self.offsets.clear();
        self.offsets.resize(count, Default::default());
        self.glyph_starts.clear();
        self.glyph_starts.extend(0..count);
        Some(())
    }

    fn shape_glyphs(
        &mut self,
        analyzer: &PlainTextAnalyzer,
        locale: &HSTRING,
        font: &FontInfo,
        font_size: f32,
        script: &DWRITE_SCRIPT_ANALYSIS,
        range: Range<usize>,
    ) -> Option<usize> {
        let text = &self.text[range];
        let capacity = text.len() * 3 / 2 + 16;
        self.clusters.resize(text.len(), 0);
        self.text_properties.resize(text.len(), Default::default());
        self.glyph_properties.resize(capacity, Default::default());
        let first = self.text.len();
        self.glyphs.resize(first + capacity, 0);
        let glyphs = &mut self.glyphs[first..];
        let mut count = 0;
        // SAFETY: `clusters` and `text_properties` have an element for each UTF-16 unit of `text`,
        // `glyphs` and `glyph_properties` have `capacity` elements. DirectWrite returns an error
        // instead of writing more glyphs than that.
        unsafe {
            analyzer.analyzer.GetGlyphs(
                PCWSTR(text.as_ptr()),
                text.len() as u32,
                &font.font_face,
                false,
                false,
                script,
                locale,
                None,
                None,
                None,
                0,
                capacity as u32,
                self.clusters.as_mut_ptr(),
                self.text_properties.as_mut_ptr(),
                glyphs.as_mut_ptr(),
                self.glyph_properties.as_mut_ptr(),
                &mut count,
            )
        }
        .log_err()?;
        self.advances.resize(count as usize, 0.0);
        self.offsets.resize(count as usize, Default::default());
        // SAFETY: The inputs are the ones that `GetGlyphs` filled for the same text, and `advances`
        // and `offsets` have an element for each of its `count` glyphs.
        unsafe {
            analyzer.analyzer.GetGlyphPlacements(
                PCWSTR(text.as_ptr()),
                self.clusters.as_ptr(),
                self.text_properties.as_mut_ptr(),
                text.len() as u32,
                glyphs.as_ptr(),
                self.glyph_properties.as_ptr(),
                count,
                &font.font_face,
                font_size,
                false,
                false,
                script,
                locale,
                None,
                None,
                0,
                self.advances.as_mut_ptr(),
                self.offsets.as_mut_ptr(),
            )
        }
        .log_err()?;
        glyph_utf16_start_indices(&self.clusters, count as usize, &mut self.glyph_starts);
        Some(count as usize)
    }
}

struct StyledRun {
    font_id: FontId,
    range: Range<usize>,
    size: f32,
    simple: bool,
}

impl DirectWriteState {
    pub(super) fn layout_plain_text(
        &self,
        components: &DirectWriteComponents,
        scratch: &mut PlainTextScratch,
        text: &str,
        font_size: Pixels,
        font_runs: &[FontRun],
    ) -> Option<LineLayout> {
        if font_runs.iter().map(|run| run.len).sum::<usize>() != text.len()
            || !font_runs.iter().all(|run| {
                self.fonts[run.font_id.0]
                    .draws_own_face
                    .load(Ordering::Relaxed)
            })
        {
            return None;
        }
        let layout = self.layout_plain_text_with(components, scratch, text, font_size, font_runs);
        if scratch.text.capacity() > MAX_KEPT_SCRATCH {
            *scratch = PlainTextScratch::default();
        }
        layout
    }

    fn layout_plain_text_with(
        &self,
        components: &DirectWriteComponents,
        scratch: &mut PlainTextScratch,
        text: &str,
        font_size: Pixels,
        font_runs: &[FontRun],
    ) -> Option<LineLayout> {
        scratch.text.clear();
        for character in text.chars() {
            script(character)?;
            scratch.text.push(character as u16);
        }
        if !self.needs_no_typography(text, font_runs) {
            return None;
        }
        scratch.index_converter.reset(text);
        scratch.glyphs.clear();
        scratch.glyphs.resize(scratch.text.len(), 0);
        let trailing = text.trim_end_matches([' ', '\u{A0}']).chars().count();

        let mut styled = SmallVec::<[StyledRun; 8]>::new();
        let mut size = font_size.as_f32();
        let mut next_size = size.next_up();
        let mut utf8_start = 0;
        let mut start = 0;
        for (index, run) in font_runs.iter().enumerate() {
            if run.len == 0 && index > 0 {
                continue;
            }
            let run_text = text.get(utf8_start..utf8_start + run.len)?;
            utf8_start += run.len;
            let end = start + run_text.chars().count();
            if index > 0 {
                std::mem::swap(&mut size, &mut next_size);
            }
            if end > start {
                let simple = components.plain_text.nominal_glyphs(
                    &scratch.text[start..end],
                    &self.fonts[run.font_id.0],
                    &mut scratch.glyphs[start..end],
                )?;
                styled.push(StyledRun {
                    font_id: run.font_id,
                    range: start..end,
                    size,
                    simple,
                });
            }
            start = end;
        }

        let mut scripts = SmallVec::<[(usize, Script); 8]>::new();
        let mut analyzed_end = 0;
        let mut runs = Vec::with_capacity(styled.len());
        let mut origin = 0.0;
        let mut width = 0.0f32;
        for (index, run) in styled.iter().enumerate() {
            let font_id = run.font_id;
            let font = &self.fonts[font_id.0];
            let mut start = run.range.start;
            if !run.simple && start >= analyzed_end {
                let shaped = styled[index..].iter().take_while(|run| !run.simple);
                analyzed_end = shaped.last()?.range.end;
                scripts.clear();
                for (offset, &unit) in scratch.text[start..analyzed_end].iter().enumerate() {
                    let script = script(char::from_u32(u32::from(unit))?)?;
                    if script != Script::Common
                        && scripts
                            .last()
                            .is_none_or(|(_, previous)| *previous != script)
                    {
                        scripts.push((start + offset, script));
                    }
                }
            }
            while start < run.range.end {
                let mut end = run.range.end;
                let (first, count) = if run.simple {
                    scratch.place_nominal_glyphs(font, run.size, start..end)?;
                    (start, end - start)
                } else {
                    let next = scripts.partition_point(|(at, _)| *at <= start).max(1);
                    let script = scripts
                        .get(next - 1)
                        .map_or(Script::Common, |(_, script)| *script);
                    let analysis = match script {
                        Script::Latin => components.plain_text.latin.as_ref()?,
                        Script::Cyrillic => components.plain_text.cyrillic.as_ref()?,
                        Script::Common => components.plain_text.common.as_ref()?,
                    };
                    end = scripts.get(next).map_or(end, |(at, _)| end.min(*at));
                    let count = scratch.shape_glyphs(
                        &components.plain_text,
                        &components.locale,
                        font,
                        run.size,
                        analysis,
                        start..end,
                    )?;
                    (scratch.text.len(), count)
                };
                let glyph_ids = &scratch.glyphs[first..first + count];
                if glyph_ids
                    .iter()
                    .any(|&id| id == 0 || font.face_info.is_color_glyph(GlyphId(u32::from(id))))
                {
                    return None;
                }

                let converter = &scratch.index_converter;
                let glyph_starts = &scratch.glyph_starts[..count];
                let split = if start < trailing {
                    glyph_starts.partition_point(|&glyph_start| start + glyph_start < trailing)
                } else {
                    count
                };
                for part in [0..split, split..count] {
                    if part.is_empty() {
                        continue;
                    }
                    let mut advance = 0.0;
                    let glyphs: ShapedGlyphs = part
                        .map(|glyph| {
                            let offset = &scratch.offsets[glyph];
                            let x = origin + advance + offset.advanceOffset;
                            advance += scratch.advances[glyph];
                            ShapedGlyph {
                                id: GlyphId(u32::from(glyph_ids[glyph])),
                                position: point(px(x), px(-offset.ascenderOffset)),
                                index: converter.utf8_ix_for_utf16_ix(start + glyph_starts[glyph]),
                                is_emoji: false,
                            }
                        })
                        .collect();
                    origin += advance;
                    width = width.max(origin);
                    runs.push(ShapedRun { font_id, glyphs });
                }
                start = end;
            }
        }

        let (ascent, descent) = self.ascent_and_descent(font_size, font_runs);
        Some(LineLayout {
            font_size,
            width: px(width),
            ascent,
            descent,
            runs,
            len: text.len(),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::{borrow::Cow, sync::atomic::Ordering};

    use anyhow::Result;
    use gpui::{Font, FontId, FontRun, FontWeight, LineLayout, PlatformTextSystem, px};

    use super::{super::DirectWriteTextSystem, PlainTextScratch};

    fn text_system() -> Result<(DirectWriteTextSystem, Vec<FontId>)> {
        let fonts = DirectWriteTextSystem::new()?;
        fonts.add_fonts(vec![Cow::Borrowed(include_bytes!(
            "../../../../assets/fonts/lilex/Lilex-Regular.ttf"
        ))])?;
        let bold = Font {
            weight: FontWeight::BOLD,
            ..gpui::font("Lilex")
        };
        let font_ids = ["Segoe UI", "Arial", "Consolas", "Courier New", "Lilex"]
            .map(gpui::font)
            .iter()
            .chain([&bold])
            .map(|font| fonts.font_id(font))
            .collect::<Result<_>>()?;
        Ok((fonts, font_ids))
    }

    fn layouts(
        fonts: &DirectWriteTextSystem,
        text: &str,
        font_size: f32,
        font_runs: &[FontRun],
    ) -> (LineLayout, Option<LineLayout>) {
        for font in &fonts.state.read().fonts {
            font.draws_own_face.store(false, Ordering::Relaxed);
        }
        let expected = fonts.layout_line(text, px(font_size), font_runs);
        let state = fonts.state.read();
        let mut scratch = PlainTextScratch::default();
        let plain = state.layout_plain_text(
            &fonts.components,
            &mut scratch,
            text,
            px(font_size),
            font_runs,
        );
        (expected, plain)
    }

    #[test]
    fn plain_lines_match_the_lines_of_a_text_layout() -> Result<()> {
        let (fonts, font_ids) = text_system()?;
        for text in [
            "a",
            "The quick brown fox jumps over the lazy dog",
            "office waffle fjord, \"AVATAR\" -> != 0123 Te To",
            "Zażółć gęślą jaźń ŁÓDŹ",
            "Съешь ещё этих мягких булок, ТУ ГА",
            "Привет, Hello! 10:30 (утро) — «Yes», AV",
            "WAVA  ",
            "Да\u{A0}",
        ] {
            for (index, &font_id) in font_ids.iter().enumerate() {
                let len = text.len();
                let whole = [FontRun { font_id, len }];
                let words = text
                    .split_inclusive(' ')
                    .enumerate()
                    .map(|(word, part)| FontRun {
                        font_id: font_ids[(index + word) % font_ids.len()],
                        len: part.len(),
                    })
                    .collect::<Vec<_>>();
                for font_runs in [&whole[..], &words] {
                    for font_size in [14.0, 11.5] {
                        let (expected, plain) = layouts(&fonts, text, font_size, font_runs);
                        let plain = plain.map(|layout| format!("{layout:?}"));
                        assert_eq!(plain, Some(format!("{expected:?}")), "{text:?}");
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn lines_in_symbol_fonts_use_a_text_layout() -> Result<()> {
        let fonts = DirectWriteTextSystem::new()?;
        let text = "ab9: ";
        for family in ["Symbol", "Webdings", "Wingdings"] {
            let font_id = fonts.font_id(&gpui::font(family))?;
            let len = text.len();
            let (_, plain) = layouts(&fonts, text, 14.0, &[FontRun { font_id, len }]);
            assert!(plain.is_none(), "{family}");
        }
        Ok(())
    }

    #[test]
    fn neutral_characters_join_the_script_that_directwrite_gives_them() -> Result<()> {
        let (fonts, font_ids) = text_system()?;
        let [segoe, arial] = [font_ids[0], font_ids[1]];
        for (first, second) in [
            ("ab", " ГА"),
            ("AB", " ГА"),
            ("аб", "/5 To"),
            ("AV", "/5 ГА To"),
        ] {
            let text = format!("{first}{second}");
            let font_runs = [(segoe, first), (arial, second)].map(|(font_id, part)| FontRun {
                font_id,
                len: part.len(),
            });
            let (expected, plain) = layouts(&fonts, &text, 14.0, &font_runs);
            let plain = plain.map(|layout| format!("{layout:?}"));
            assert_eq!(plain, Some(format!("{expected:?}")), "{text:?}");
        }
        Ok(())
    }

    #[test]
    fn other_lines_use_a_text_layout() -> Result<()> {
        let (fonts, font_ids) = text_system()?;
        for text in [
            "a\tb",
            "a\nb",
            "a\u{200B}b",
            "e\u{301}",
            "שלום",
            "سلام",
            "日本",
            "ok 👋",
        ] {
            let len = text.len();
            let font_id = font_ids[0];
            let (_, plain) = layouts(&fonts, text, 14.0, &[FontRun { font_id, len }]);
            assert!(plain.is_none(), "{text:?}");
        }
        Ok(())
    }
}
