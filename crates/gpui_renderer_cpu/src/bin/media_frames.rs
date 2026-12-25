//! Drive the public software window renderer with scrolling Loom-style media.
use std::{
    borrow::Cow, env, hint::black_box, io::{self, Write}, time::Instant,
};
use gpui::{
    AtlasKey, AtlasTile, Bounds, ContentMask, Corners, DevicePixels, ImageId, PlatformAtlas,
    PolychromeSprite, RenderImageParams, ScaledPixels, Scene, point, size,
};
use gpui_renderer_cpu::{Canvas, CpuRenderer};

#[derive(Clone, Copy)]
struct Grid {
    cols: usize,
    rows: usize,
    width: usize,
    height: usize,
    source: usize,
    extent: usize,
    gap: usize,
    radius: f32,
    alpha: bool,
}

fn bounds(x: f32, y: f32, w: f32, h: f32) -> Bounds<ScaledPixels> {
    Bounds {
        origin: point(ScaledPixels(x), ScaledPixels(y)),
        size: size(ScaledPixels(w), ScaledPixels(h)),
    }
}

fn images(renderer: &CpuRenderer, g: Grid, generation: u32) -> Vec<AtlasTile> {
    (0..g.rows * g.cols).map(|id| {
        let key = AtlasKey::Image(RenderImageParams { image_id: ImageId(id), frame_index: 0 });
        renderer.sprite_atlas().get_or_insert_with(key, &mut || {
            let side = DevicePixels(g.source as i32);
            let mut bgra = Vec::with_capacity(g.source * g.source * 4);
            let mut state = (id as u32 + 1 + generation).wrapping_mul(2654435761);
            for _ in 0..g.source * g.source {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                let [b, g1, r, a] = state.to_le_bytes();
                bgra.extend_from_slice(&[b, g1, r, if g.alpha { a } else { 255 }]);
            }
            Ok(Some((size(side, side), Cow::Owned(bgra))))
        }).expect("upload").expect("space")
    }).collect()
}

fn scene(g: Grid, tiles: &[AtlasTile], n: usize, kind: &str) -> Scene {
    let mut scene = Scene::default();
    let stride = g.extent + g.gap;
    let offset = n * 5 % (stride * g.rows);
    let extent = g.extent as f32 + if kind == "zoom" { (n % 27) as f32 / 4.0 } else { 0.0 };
    let mask = bounds(0., 0., g.width as f32, g.height as f32);
    let mut visible = 0;
    for (i, &tile) in tiles.iter().enumerate() {
        let row = (i / g.cols + g.rows - offset / stride) % g.rows;
        let x = (i % g.cols * stride) as f32;
        let y = (row * stride) as f32 - (offset % stride) as f32;
        if y >= g.height as f32 || y + (if kind == "mixed" {96.} else {extent}) <= 0.0 {
            continue;
        }
        let sprite = PolychromeSprite {
            order: 0,
            corner_curve: Default::default(),
            pad: 0,
            tile,
            grayscale: false.into(),
            opacity: 1.0,
            bounds: bounds(x, y, extent, extent),
            content_mask: ContentMask { bounds: mask },
            corner_radii: Corners::all(ScaledPixels(g.radius)),
        };
        let mut sprite = sprite;
        if kind == "style" {
            sprite.grayscale = ((n / 5 + i).is_multiple_of(3)).into();
            sprite.opacity = if n % 6 == 2 { 0.7 } else { 1.0 };
            if n % 8 >= 4 { sprite = sprite.with_premultiplied_alpha(); }
            sprite.corner_radii = Corners::all(ScaledPixels(((n / 2 + i) % 50) as f32));
        }
        if kind == "crop" {
            if n % 8 < 6 {
                sprite.tile.bounds.origin.x += DevicePixels((n / 3 % 9) as i32);
                sprite.tile.bounds.size.width -= DevicePixels(10);
                sprite.tile.bounds.origin.y += DevicePixels((n / 2 % 6) as i32);
                sprite.tile.bounds.size.height -= DevicePixels(10);
            } else {
                sprite.tile.padding = u32::from_le_bytes([35, 102, 91, 4]);
            }
        }
        if kind == "mixed" {
            sprite.bounds.size.height = ScaledPixels(96.);
            if i % 4 == 2 && n % 5 > 1 { sprite.bounds.origin.x += ScaledPixels(0.375); }
            sprite.content_mask.bounds.origin.x = ScaledPixels(10.);
            sprite.content_mask.bounds.size.width = ScaledPixels(427.);
        }
        scene.insert_primitive(sprite);
        visible += 1;
    }
    scene.finish();
    assert_eq!(scene.polychrome_sprites.len(), visible);
    assert!(visible > 0);
    scene
}

fn main() {
    let mut args = env::args().skip(1);
    let kind = args.next().expect("scene");
    let frames: usize = args.next().expect("frame count").parse().unwrap();
    let dump = args.next().as_deref() == Some("pixels");
    let grid = Grid { cols: 7, rows: 10, width: 852, height: 720, source: 256, extent: 120, gap: 2, radius: 0., alpha: false };
    let g = match &*kind {
        "grid" => grid,
        "enlarged" => Grid { source: 80, ..grid },
        "aligned" => Grid { source: 120, ..grid },
        "half" => Grid { source: 240, ..grid },
        "zoom" => Grid { gap: 10, width: 910, ..grid },
        "avatars" => Grid { cols: 1, rows: 26, width: 384, height: 900, source: 100, extent: 50, gap: 14, radius: 25., alpha: false },
        "stickers" => Grid { cols: 7, rows: 11, width: 602, height: 580, source: 192, extent: 80, gap: 6, radius: 0., alpha: true },
        "small" | "replace" | "crop" | "mixed" | "style" => Grid { cols: 4, rows: 6, width: 488, height: 460, ..grid },
        "clipped" => Grid { cols: 1, rows: 3, width: 336, height: 505, source: 736, extent: 512, gap: 5, radius: 14., alpha: false },
        _ => panic!("unknown scene"),
    };
    let mut renderer = CpuRenderer::default();
    renderer.update_transparency(false);
    let mut tiles = images(&renderer, g, 0);
    let original = renderer.sprite_atlas().texture_bytes(tiles[0].texture_id);
    let mut pixels = vec![0u32; g.width * g.height];
    let mut durations = Vec::with_capacity(frames);
    let mut regions = 0;
    let mut out = io::stdout().lock();
    for frame in 0..frames + 16 {
        if kind == "replace" && frame % 12 == 11 {
            for id in 0..tiles.len() {
                renderer.sprite_atlas().remove(&AtlasKey::Image(RenderImageParams { image_id: ImageId(id), frame_index: 0 }));
            }
            assert_eq!(renderer.sprite_atlas().texture_bytes(tiles[0].texture_id), 0);
            tiles = images(&renderer, g, frame as u32);
        }
        let scene = scene(g, &tiles, frame, &kind);
        let start = Instant::now();
        let damage = renderer.draw(&scene, Canvas::new(&mut pixels, g.width, g.height), 1);
        let took = start.elapsed().as_nanos();
        if frame >= 16 { durations.push(took); }
        black_box(&pixels);
        assert!(!damage.is_empty(), "every frame scrolls");
        regions += damage.len();
        if dump {
            let bytes: Vec<_> = pixels.iter().flat_map(|p| p.to_le_bytes()).collect();
            out.write_all(&bytes).unwrap();
        }
    }
    durations.sort_unstable();
    let at = |pct| durations[(frames - 1) * pct / 100];
    let stored = renderer.sprite_atlas().texture_bytes(tiles[0].texture_id) - original;
    assert!(stored <= 4 * 1024 * 1024);
    eprintln!("{kind} frames={frames} regions={regions} scaled={stored} p50={} p95={} p99={} max={} ns", at(50usize), at(95), at(99), at(100));
}
