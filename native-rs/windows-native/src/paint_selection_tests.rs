use super::*;
use crate::motion_surface::tests::{OLD, Pixels};

fn selected() -> Snapshot {
    let mut snapshot = Snapshot::starting(crate::state::Mode::Offline);
    snapshot.ready = true;
    snapshot.catalog_loaded = true;
    snapshot.selected = vec!["fixture".into()];
    snapshot
}

#[test]
fn glass_requests_only_the_full_visible_aperture_when_allowed() {
    let snapshot = selected();
    let client = Rect::new(0, 0, 1140, 760);
    let light = Palette::standard(false);
    let high_contrast = Palette { high_contrast: true, ..light };
    for dpi in [96, 120, 144, 192] {
        let bar = Bar::new(client, dpi, &snapshot).unwrap();
        let r = bar.bounds;
        let dirty = Rect::new(r.x + r.w / 2, r.y + r.h / 2, 1, 1);
        assert_eq!(bar.backdrop_sample(dirty, light, true), Some(r));
        assert_eq!(bar.backdrop_sample(dirty, light, false), None);
        assert_eq!(bar.backdrop_sample(dirty, high_contrast, true), None);
        let adjacent = Rect::new(r.right(), r.y, 1, r.h);
        assert_eq!(bar.backdrop_sample(adjacent, light, true), None);
    }

    // At 300% a compact pill may still fit; wide/dense paths do not force
    // extra work beyond the budget even when a native bitmap would fit.
    let small_300 = Bar::new(Rect::new(0, 0, 1100, 760), 288, &snapshot).unwrap();
    assert_eq!(small_300.backdrop_sample(small_300.bounds, light, true), Some(small_300.bounds));
    let wide_300 = Bar::new(Rect::new(0, 0, 1140, 760), 288, &snapshot).unwrap();
    assert_eq!(wide_300.backdrop_sample(wide_300.bounds, light, true), None);
    let bar = Bar::new(Rect::new(0, 0, 2400, 1500), 384, &snapshot).unwrap();
    assert_eq!(bar.backdrop_sample(bar.bounds, light, true), None);
    assert!(pixel_count(Rect::new(0, 0, 1000, 200)).is_none());
}

#[test]
fn glass_preserves_flat_rgb_and_diffuses_color_without_source_alpha() {
    let mut rgb = vec![0xaa09_abcdu32; 81];
    let mut work = vec![0; rgb.len()];
    box_axis(&rgb, &mut work, 9, 9, 12, false);
    assert!(work.iter().all(|&px| px == 0x0009_abcd));
    // Red impulse in a dark field. The reflected filter must remain symmetric,
    // illuminate neighboring red pixels and never introduce green or blue.
    rgb.fill(0);
    rgb[40] = 0x00ff_0000;
    box_axis(&rgb, &mut work, 9, 9, 2, false);
    box_axis(&work, &mut rgb, 9, 9, 2, true);
    assert_eq!(rgb[40], 0x000a_0000);
    assert_eq!(rgb[30], 0x000a_0000);
    assert_eq!(rgb[50], 0x000a_0000);
    assert_eq!(rgb[0], 0);
}

#[test]
fn actual_dib_glass_diffuses_the_underlay_at_96_and_144_dpi_and_keeps_the_clip() {
    for dpi in [96, 144] {
        let p = |n| px(dpi, n);
        let area = Rect::new(p(20), p(16), p(270), p(56));
        let src = Pixels::new(p(294), p(78));
        let dst = Pixels::new(p(294), p(78));
        let mid = area.x + area.w / 2;
        let center_y = area.y + area.h / 2;
        // SAFETY: Both handles own fresh memory-only bitmaps; all logical
        // source pixels are initialized and the translated viewport fits.
        unsafe {
            assert_ne!(SetViewportOrgEx(src.dc, -p(12), -p(8), null_mut()), 0);
            fill(src.dc, area, color(0x000000));
            fill(
                src.dc,
                Rect::new(mid, area.y, area.right() - mid, area.h),
                color(0xffffff),
            );
            let mut tile = Glass::capture(src.dc, area).expect("owned DIB fits");
            tile.filter(area, dpi, Palette::standard(false), color(0xffffff))
                .expect("native filter fits");

            let save = SaveDC(dst.dc);
            assert!(save > 0);
            assert_ne!(ExcludeClipRect(
                dst.dc,
                mid + p(24), center_y - 2, mid + p(30), center_y + 3,
            ), 0);
            assert!(tile.paint(dst.dc, area));
            RestoreDC(dst.dc, save);

            let dark_flat = dst.pixel(mid - p(70), center_y);
            let near_left = dst.pixel(mid - 1, center_y);
            let near_right = dst.pixel(mid, center_y);
            assert_eq!(dark_flat, color(0xf2f2f2));
            assert!(near_left > dark_flat && near_right < color(0xffffff));
            assert!(near_right >= near_left);
            assert_eq!(dst.pixel(mid + p(70), center_y), color(0xffffff));
            assert_eq!(dst.pixel(mid + p(25), center_y), OLD);
            assert_eq!(dst.pixel(area.x, area.y), OLD);
            assert_eq!(dst.pixel(area.x - 1, center_y), OLD);
        }
    }
}

#[test]
fn actual_bar_uses_glass_only_for_initialized_memory_not_opaque_or_partial_fallbacks() {
    let snapshot = selected();
    for (dpi, dark) in [(96, false), (144, true)] {
        let p = |n| px(dpi, n);
        let client = Rect::new(0, 0, p(820), p(565));
        let layout = Layout::new(client, dpi, &snapshot, 0);
        let bar = layout.selection.expect("selected bar");
        let r = bar.bounds;
        let fonts = Fonts::new(dpi);
        let standard = Palette::standard(dark);
        let contrast = Palette { high_contrast: true, ..standard };
        let face = if dark { color(0x141518) } else { color(0xffffff) };
        let x = r.x + r.w / 2;
        let y = r.y + p(7); // below the border, above the glyphs/caption
        for (palette, source, solid) in [
            (standard, None, Some(face)),
            (standard, Some(r.inset(1, 1)), Some(face)),
            (contrast, Some(client), Some(contrast.surface)),
            (standard, Some(client), None),
        ] {
            let target = Pixels::new(client.w, client.h);
            // SAFETY: This owned memory bitmap is seeded over the full client
            // before painting, with the exact layout's local fonts.
            unsafe {
                fill(target.dc, client, color(0x222222));
                fill(
                    target.dc,
                    Rect::new(x, client.y, client.right() - x, client.h),
                    color(0xffffff),
                );
                bar.paint(target.dc, layout, client, &snapshot, Hit::SelectionBar, &fonts, palette, source);
            }
            let sample = target.pixel(x, y);
            if let Some(expected) = solid {
                assert_eq!(sample, expected, "opaque fallback at {dpi}");
            } else if dark {
                assert!(sample > face && sample < color(0x202124), "dark glass {sample:06x}");
            } else {
                assert!(sample > color(0xf2f2f2) && sample < face, "light glass {sample:06x}");
            }
            assert_eq!(target.pixel(x, r.y - p(32)), color(0xffffff));
        }
    }
}
