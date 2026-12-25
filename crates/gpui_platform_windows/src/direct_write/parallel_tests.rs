use std::{
    sync::{Barrier, mpsc},
    thread,
    time::Duration,
};

use anyhow::Result;
use gpui::{FontId, FontRun, FontWeight, LineLayout, PlatformTextSystem as _, px};
use windows::core::{IUnknown, Interface as _};

use super::DirectWriteTextSystem;

const LINES: [&str; 12] = [
    "",
    "plain AVATAR, да",
    "a\tb\tc",
    "one\ntwo\r\nthree",
    "Съешь ещё этих булок",
    "שלום\tעולם",
    "السلام عليكم 123",
    "नमस्ते क्षत्रिय",
    "สวัสดีครับ",
    "今天天气「很好」、한국어",
    "👋🏽 👨‍👩‍👧 1\u{fe0f}\u{20e3} ☀\u{fe0f}",
    "mixed привет العربية 🎉 今天\tשלום\nend",
];

fn requested_fonts(fonts: &DirectWriteTextSystem) -> Result<[FontId; 3]> {
    let bold = gpui::Font {
        weight: FontWeight::BOLD,
        ..gpui::font("Segoe UI")
    };
    Ok([
        fonts.font_id(&gpui::font("Segoe UI"))?,
        fonts.font_id(&bold)?,
        fonts.font_id(&gpui::font("Consolas"))?,
    ])
}

fn lay_out(fonts: &DirectWriteTextSystem, font_ids: [FontId; 3], index: usize) -> LineLayout {
    let text = LINES[index % LINES.len()];
    let split = text.char_indices().nth(4).map_or(text.len(), |(at, _)| at);
    let first = index / LINES.len();
    let runs = [(first, split), (first + 1, text.len() - split)].map(|(font, len)| FontRun {
        font_id: font_ids[font % 3],
        len,
    });
    fonts.layout_line(text, px(14.), &runs)
}

fn glyphs(line: &LineLayout) -> String {
    let runs = line.runs.iter().map(|run| &run.glyphs);
    format!("{:?} {:?}", line.width, runs.collect::<Vec<_>>())
}

#[test]
fn threads_get_the_lines_and_fonts_of_a_single_thread() -> Result<()> {
    let count = LINES.len() * 3;
    let single = DirectWriteTextSystem::new()?;
    let font_ids = requested_fonts(&single)?;
    let expected = (0..count)
        .map(|index| glyphs(&lay_out(&single, font_ids, index)))
        .collect::<Vec<_>>();
    let served = single.state.read().fonts.len();
    assert!(served > font_ids.len());

    for _ in 0..8 {
        let fonts = DirectWriteTextSystem::new()?;
        let font_ids = requested_fonts(&fonts)?;
        let barrier = Barrier::new(4);
        let lines = thread::scope(|scope| {
            let workers = [0, 1, 2, 3].map(|worker| {
                let (fonts, barrier) = (&fonts, &barrier);
                scope.spawn(move || {
                    barrier.wait();
                    (0..count)
                        .map(|index| (index * 5 + worker * 9) % count)
                        .map(|index| (index, lay_out(fonts, font_ids, index)))
                        .collect::<Vec<_>>()
                })
            });
            workers.map(|worker| worker.join().unwrap())
        });
        for (index, line) in lines.iter().flatten() {
            assert_eq!(glyphs(line), expected[*index], "{index}");
            let again = lay_out(&fonts, font_ids, *index);
            assert_eq!(format!("{line:?}"), format!("{again:?}"), "{index}");
        }

        let state = fonts.state.read();
        assert_eq!(state.fonts.len(), served);
        for (&key, &font_id) in &state.font_info_cache {
            let face = state.fonts[font_id.0].font_face.cast::<IUnknown>()?;
            assert_eq!(face.as_raw().addr(), key);
        }
    }
    Ok(())
}

#[test]
fn a_line_with_known_fonts_does_not_wait_for_readers() -> Result<()> {
    let fonts = DirectWriteTextSystem::new()?;
    let font_ids = requested_fonts(&fonts)?;
    let first = (0..LINES.len())
        .map(|index| format!("{:?}", lay_out(&fonts, font_ids, index)))
        .collect::<Vec<_>>();
    let (sender, receiver) = mpsc::channel();
    let second = thread::scope(|scope| {
        let reader = fonts.state.read();
        scope.spawn(|| {
            let lines = (0..LINES.len()).map(|index| lay_out(&fonts, font_ids, index));
            sender.send(lines.collect::<Vec<_>>())
        });
        let lines = receiver.recv_timeout(Duration::from_secs(20));
        drop(reader);
        lines
    })?;
    for (first, second) in first.iter().zip(&second) {
        assert_eq!(first, &format!("{second:?}"));
    }
    Ok(())
}
