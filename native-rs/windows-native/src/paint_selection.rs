//! Floating FileBrowser actions. Geometry is shared by paint, hover and clicks.
use super::*;
use windows_sys::Win32::Foundation::COLORREF;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bulk {
    Download,
    Move,
    Trash,
    Restore,
    Delete,
    Clear,
}

impl Bulk {
    pub fn enabled(self, s: &Snapshot) -> bool {
        if self == Self::Clear {
            return true;
        }
        if s.busy || !s.ready || !s.catalog_loaded {
            return false;
        }
        match self {
            Self::Download => s.permits("download"),
            Self::Move => s.mode.can_write() && s.permits("move"),
            Self::Trash => s.mode.can_write() && s.permits("trash"),
            Self::Restore => s.mode.can_write() && s.permits("restore"),
            Self::Delete => !s.mode.is_telegram() && s.permits("delete"),
            Self::Clear => true,
        }
    }

    fn icon(self) -> Icon {
        match self {
            Self::Download => Icon::Download,
            Self::Move => Icon::FolderInput,
            Self::Trash | Self::Delete => Icon::Trash2,
            Self::Restore => Icon::RotateCcw,
            Self::Clear => Icon::X,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Bar {
    pub bounds: Rect,
    badge: Rect,
    divider: Rect,
    actions: &'static [Bulk],
    dpi: u32,
}

impl Bar {
    pub(super) fn new(client: Rect, dpi: u32, s: &Snapshot) -> Option<Self> {
        use Bulk::*;
        if !s.ready || s.selected.is_empty() || s.scope == Scope::Settings {
            return None;
        }
        let actions: &[Bulk] = match s.scope {
            Scope::Trash => &[Restore, Delete, Clear],
            Scope::Archived | Scope::Backups => &[Download, Clear],
            _ => &[Download, Move, Trash, Clear],
        };
        let p = |n| px(dpi, n);
        let badge_width = 27 + 7 * s.selected.len().ilog10() as i32;
        let caption = if client.w >= p(380) { 58 } else { 0 };
        let divider_x = 21 + badge_width + caption + 16;
        let w = p(divider_x + 1 + 16 + actions.len() as i32 * 40 - 6 + 21);
        let h = p(56);
        let x = client.x + (client.w - w) / 2;
        let y = client.bottom() - p(24) - h;
        if w > client.w || y < client.y + p(64) {
            return None;
        }
        Some(Self {
            bounds: Rect::new(x, y, w, h),
            badge: Rect::new(x + p(21), y + p(18), p(badge_width), p(20)),
            divider: Rect::new(x + p(divider_x), y + p(20), p(1), p(16)),
            actions,
            dpi,
        })
    }

    fn buttons(self) -> impl Iterator<Item = (Bulk, Rect)> {
        self.actions
            .iter()
            .copied()
            .enumerate()
            .map(move |(i, action)| {
                let p = |n| px(self.dpi, n);
                let x = self.divider.right() + p(16 + i as i32 * 40);
                (action, Rect::new(x, self.bounds.y + p(11), p(34), p(34)))
            })
    }

    pub(super) fn button(self, action: Bulk) -> Option<Rect> {
        self.buttons().find(|(a, _)| *a == action).map(|(_, r)| r)
    }

    pub(super) fn hit(self, x: i32, y: i32, s: &Snapshot) -> Hit {
        self.buttons()
            .find(|(a, r)| r.contains(x, y) && a.enabled(s))
            .map_or(Hit::SelectionBar, |(a, _)| Hit::Bulk(a))
    }

    /// Full source aperture for the backdrop in private, initialized memory.
    pub(super) fn backdrop_sample(
        self,
        dirty: Rect,
        p: Palette,
        effects_enabled: bool,
    ) -> Option<Rect> {
        if !effects_enabled || p.high_contrast || self.dpi == 0 || self.dpi > MAX_GLASS_DPI {
            return None;
        }
        self.bounds.overlap(dirty)?;
        pixel_count(self.bounds)?;
        Some(self.bounds)
    }

    /// # Safety
    /// The caller supplies the current UI thread's live paint DC and fonts.
    /// If given, `source` bounds were freshly painted in a private memory DC
    /// before this overlay; never pass any other window or an onscreen DC.
    pub(super) unsafe fn paint(
        self,
        dc: HDC,
        l: Layout,
        dirty: Rect,
        s: &Snapshot,
        hover: Hit,
        f: &Fonts,
        p: Palette,
        source: Option<Rect>,
    ) {
        let r = self.bounds;
        if r.inset(-l.p(24), -l.p(32)).overlap(dirty).is_none() {
            return;
        }
        let (face, edge, divider, hot) = if p.high_contrast {
            (p.surface, p.border, p.border, p.muted)
        } else if p.dark {
            (
                color(0x141518),
                color(0x27282a),
                color(0x222326),
                color(0x1f2124),
            )
        } else {
            (
                color(0xffffff),
                color(0xd5dde6),
                color(0xd5dde6),
                color(0xf0f4f9),
            )
        };
        // Capture before the bar’s own shadow, border or controls change the scene.
        let glass = source
            .filter(|scene| scene.overlap(r) == Some(r))
            .and(self.backdrop_sample(dirty, p, true))
            .and_then(|rect| {
                // SAFETY: The caller initialized the entire aperture in private memory.
                let mut tile = unsafe { Glass::capture(dc, rect) }?;
                tile.filter(rect, l.dpi, p, face)?;
                Some(tile)
            });
        // SAFETY: All painter resources belong to the same live UI thread/DC.
        unsafe {
            if !p.high_contrast {
                crate::native_aa::pill_shadow(dc, r.win(), l.p(16), l.p(10));
            }
            if !glass.is_some_and(|tile| tile.paint(dc, r)) {
                round(dc, r, r.h, edge);
                let inner = r.inset(l.p(1), l.p(1));
                round(dc, inner, inner.h, face);
            }
            round(dc, self.badge, self.badge.h, p.primary);
            text(
                dc,
                self.badge,
                &s.selected.len().to_string(),
                f.label,
                p.primary_text,
                true,
            );
            let start = self.badge.right() + l.p(8);
            text(
                dc,
                Rect::new(start, r.y, self.divider.x - l.p(8) - start, r.h),
                s.language.text("selected", "выбрано"),
                f.chip,
                p.text,
                false,
            );
            fill(dc, self.divider, divider);
            for (action, slot) in self.buttons() {
                let enabled = action.enabled(s);
                let over = enabled && hover == Hit::Bulk(action);
                if over {
                    round(dc, slot, slot.h, hot);
                }
                let ink = match action {
                    _ if !enabled => mix(face, p.secondary_text, 44),
                    Bulk::Clear if over => p.text,
                    Bulk::Clear => p.muted_label(),
                    Bulk::Delete => p.danger,
                    Bulk::Trash if over => p.danger,
                    _ if over => p.primary,
                    _ => p.secondary_text,
                };
                draw_original_stroke(dc, action.icon(), slot.win(), 18, l.dpi, ink);
            }
        }
    }
}

// FileBrowser.tsx:2457 at upstream 4b381a3 uses backdrop-blur-md (12 CSS px)
// under a 95% face tint. This is a local raster effect, never a window/screen
// capture. An unknown or disabled Windows preference keeps the opaque face.
const MAX_GLASS_PIXELS: usize = 128 * 1024;
const MAX_GLASS_DPI: u32 = 288;

pub(super) fn transparency_enabled() -> bool {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};

    // Microsoft Learn: Windows settings reference, Personalization > colors.
    const KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize";
    let key = wide(KEY);
    let name = wide("EnableTransparency");
    let mut enabled = 0u32;
    let mut size = std::mem::size_of_val(&enabled) as u32;
    // SAFETY: The borrowed buffers are null-terminated UTF-16 and the valid
    // u32 output is backed by exactly the size supplied. This does not write HKCU.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_DWORD,
            null_mut(),
            (&mut enabled as *mut u32).cast(),
            &mut size,
        )
    };
    status == 0 && size == std::mem::size_of::<u32>() as u32 && enabled == 1
}

fn pixel_count(rect: Rect) -> Option<usize> {
    let w = usize::try_from(rect.w).ok()?;
    let h = usize::try_from(rect.h).ok()?;
    let count = w.checked_mul(h)?;
    (count > 0 && count <= MAX_GLASS_PIXELS).then_some(count)
}

struct Glass {
    dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    bits: std::ptr::NonNull<u32>,
    count: usize,
}

impl Glass {
    /// # Safety
    /// source_dc is the caller's live same-thread, owned memory DC. Its bitmap
    /// already holds all pixels in the logical source rect, before the bar.
    unsafe fn capture(source_dc: HDC, rect: Rect) -> Option<Self> {
        let count = pixel_count(rect)?;
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: rect.w,
                biHeight: -rect.h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..Default::default()
            },
            ..Default::default()
        };
        // SAFETY: See caller contract. Check DC kind as well so this effect can
        // never fall through to sampling a screen or HWND DC.
        if unsafe { GetObjectType(source_dc) } != OBJ_MEMDC as u32 {
            return None;
        }
        // SAFETY: The validated nonempty DIB bounds remain within our budget.
        // The new DC, DIB and its selected object stay on this UI thread.
        let tile = unsafe {
            let dc = CreateCompatibleDC(null_mut());
            if dc.is_null() {
                return None;
            }
            let mut bits = null_mut();
            let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            let Some(bits) = std::ptr::NonNull::new(bits.cast::<u32>()).filter(|_| !bitmap.is_null())
            else {
                if !bitmap.is_null() {
                    DeleteObject(bitmap);
                }
                DeleteDC(dc);
                return None;
            };
            let previous = SelectObject(dc, bitmap);
            if previous.is_null() || previous as isize == -1 {
                DeleteObject(bitmap);
                DeleteDC(dc);
                return None;
            }
            Self {
                dc,
                bitmap,
                previous,
                bits,
                count,
            }
        };
        // SAFETY: Distinct valid raster DCs, zero-origin destination of the
        // exact bitmap extent and initialized source coordinates from caller.
        if unsafe {
            BitBlt(tile.dc, 0, 0, rect.w, rect.h, source_dc, rect.x, rect.y, SRCCOPY) == 0
                || GdiFlush() == 0
        } {
            return None;
        }
        Some(tile)
    }

    fn filter(&mut self, rect: Rect, dpi: u32, palette: Palette, face: COLORREF) -> Option<()> {
        let w = usize::try_from(rect.w).ok()?;
        let h = usize::try_from(rect.h).ok()?;
        if w.checked_mul(h)? != self.count || dpi == 0 || dpi > MAX_GLASS_DPI {
            return None;
        }
        let mut scratch = Vec::new();
        scratch.try_reserve_exact(self.count).ok()?;
        scratch.resize(self.count, 0u32);
        // SAFETY: Capture completed and explicitly flushed GDI. The DIB is
        // live, uniquely borrowed, and GDI is not called during CPU access.
        let pixels = unsafe { std::slice::from_raw_parts_mut(self.bits.as_ptr(), self.count) };
        let sigma = px(dpi, 12).max(1);
        // Three sliding box passes approximate a Gaussian at this sigma.
        // Mirroring at the CSS border box avoids sampling another surface.
        for radius in [sigma - 1, sigma - 1, sigma] {
            box_axis(pixels, &mut scratch, w, h, radius, false);
            box_axis(&scratch, pixels, w, h, radius, true);
        }
        let face = color(face);
        let edge = if palette.dark { 0x00ff_ffff } else { 0x00cb_d5e1 };
        let edge_opacity = if palette.dark { 8 } else { 80 };
        let border = px(dpi, 1).max(1);
        for (y, row) in pixels.chunks_exact_mut(w).enumerate() {
            for (x, pixel) in row.iter_mut().enumerate() {
                let x = x as i32;
                let y = y as i32;
                let coverage = round_coverage(x, y, rect.w, rect.h);
                if coverage == 0 {
                    *pixel = 0;
                    continue;
                }
                let inner = round_coverage(
                    x - border,
                    y - border,
                    rect.w - 2 * border,
                    rect.h - 2 * border,
                ).min(coverage);
                let face_rgb = blend_rgb(*pixel, face, 95);
                let border_rgb = blend_rgb(face_rgb, edge, edge_opacity);
                // Combine covered inner/edge samples as premultiplied BGRA,
                // then let GDI composite remaining samples over painter output.
                let rim = coverage - inner;
                let mut result = ((coverage * 255 + 8) / 16) << 24;
                for shift in [0, 8, 16] {
                    let interior = (face_rgb >> shift) & 255;
                    let stroke = (border_rgb >> shift) & 255;
                    result |= ((interior * inner + stroke * rim + 8) / 16) << shift;
                }
                *pixel = result;
            }
        }
        Some(())
    }

    /// # Safety
    /// dc is a live client render DC on this thread; rect is the same extent
    /// that produced this tile. GDI honors the existing destination clip.
    unsafe fn paint(&self, dc: HDC, rect: Rect) -> bool {
        // SAFETY: The caller provides both valid lifetimes and the original
        // extent; the source contains explicit premultiplied BGRA pixels.
        unsafe {
            GdiAlphaBlend(
                dc,
                rect.x,
                rect.y,
                rect.w,
                rect.h,
                self.dc,
                0,
                0,
                rect.w,
                rect.h,
                BLENDFUNCTION {
                    BlendOp: AC_SRC_OVER as u8,
                    BlendFlags: 0,
                    SourceConstantAlpha: 255,
                    AlphaFormat: AC_SRC_ALPHA as u8,
                },
            ) != 0
        }
    }
}

impl Drop for Glass {
    fn drop(&mut self) {
        // SAFETY: These handles are owned and were selected once at creation;
        // restore the original before disposing of our bitmap and DC.
        unsafe {
            SelectObject(self.dc, self.previous);
            DeleteObject(self.bitmap);
            DeleteDC(self.dc);
        }
    }
}

fn blend_rgb(bg: u32, fg: u32, opacity: u32) -> u32 {
    let mut out = 0;
    for shift in [0, 8, 16] {
        let a = (bg >> shift) & 255;
        let b = (fg >> shift) & 255;
        out |= ((a * (100 - opacity) + b * opacity + 50) / 100) << shift;
    }
    out
}

fn round_coverage(x: i32, y: i32, w: i32, h: i32) -> u32 {
    if x < 0 || y < 0 || x >= w || y >= h {
        return 0;
    }
    let radius = w.min(h) * 4;
    let nearest_x = x.min(w - 1 - x);
    let nearest_y = y.min(h - 1 - y);
    if nearest_x * 8 >= radius || nearest_y * 8 >= radius {
        return 16;
    }
    let squared = i64::from(radius) * i64::from(radius);
    let mut inside = 0;
    for dy in [1, 3, 5, 7] {
        for dx in [1, 3, 5, 7] {
            let x = i64::from(radius - (nearest_x * 8 + dx));
            let y = i64::from(radius - (nearest_y * 8 + dy));
            inside += u32::from(x * x + y * y <= squared);
        }
    }
    inside
}

fn reflect(i: i32, length: usize) -> usize {
    let len = length as i32;
    // Each sample is reflected around the adjoining pixel edge, never taken
    // from outside the initialized box. Fast path for ordinary interior work.
    if (0..len).contains(&i) {
        return i as usize;
    }
    let within = i.rem_euclid(2 * len);
    within.min(2 * len - 1 - within) as usize
}

fn box_axis(src: &[u32], dst: &mut [u32], w: usize, h: usize, radius: i32, vertical: bool) {
    let (lines, len, jump, along) = if vertical {
        (w, h, 1, w)
    } else {
        (h, w, w, 1)
    };
    let count = (radius * 2 + 1) as u64;
    // Independent 16-bit sub-lanes; 73 * 255 at our DPI cap is < 2^16.
    let pack = |rgb: u32| {
        u64::from(rgb & 255)
            | u64::from(rgb & 0x0000_ff00) << 8
            | u64::from(rgb & 0x00ff_0000) << 16
    };
    for line in 0..lines {
        let base = line * jump;
        let sample = |at| pack(src[base + reflect(at, len) * along]);
        let mut total = (-radius..=radius).map(sample).sum::<u64>();
        for i in 0..len {
            let channel = |shift| (((total >> shift) & 65_535u64) + count / 2) / count;
            dst[base + i * along] = (channel(0) | (channel(16) << 8) | (channel(32) << 16)) as u32;
            if i + 1 != len {
                let at = i as i32;
                total = total - sample(at - radius) + sample(at + radius + 1);
            }
        }
    }
}

#[cfg(test)]
#[path = "paint_selection_tests.rs"]
mod tests;
