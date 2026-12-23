//! Floating bottom-right transfer queue panel matching `UploadProgressPanel.tsx`.
//! Renders active/completed uploads and downloads without revealing source paths.

use super::{Fonts, Hit, Rect, draw, px, round, size, text};
use crate::icons::Icon;
use crate::state::{
    Language, TransferDirection, TransferItem, TransferPanelState, TransferStatus,
};
use crate::theme::{Palette, color};
use windows_sys::Win32::Graphics::Gdi::{
    Arc, CreatePen, DeleteObject, Ellipse, GetStockObject, HDC, IntersectClipRect, NULL_BRUSH,
    PS_SOLID, RestoreDC, SaveDC, SelectObject,
};

pub(crate) const MAX_VISIBLE_ROWS: usize = 60;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TransferPanelLayout {
    pub bounds: Rect,
    pub header: Rect,
    pub toggle: Rect,
    pub close: Rect,
    pub body: Rect,
    pub list: Rect,
    pub minimized: bool,
    pub scroll: i32,
    pub max_scroll: i32,
    pub dpi: u32,
    row_h: i32,
    subheader_h: i32,
    more_h: i32,
}

impl TransferPanelLayout {
    pub fn new(
        client: Rect,
        dpi: u32,
        top_limit: i32,
        state: &TransferPanelState,
        minimized: bool,
        scroll: i32,
    ) -> Option<Self> {
        if !state.visible || client.w < px(dpi, 220) || client.h < px(dpi, 120) {
            return None;
        }
        let p = |z: i32| px(dpi, z);
        let w = p(352).min((client.w - p(24)).max(p(200)));
        let margin = p(24);
        let header_h = p(48);
        let row_h = p(54);
        let subheader_h = p(34);
        let more_h = p(28);
        let safe_top = top_limit.max(client.y + p(12));
        let available_h = client.bottom() - margin - safe_top;
        if available_h < header_h {
            return None;
        }
        let visible_rows = state.items.len().min(MAX_VISIBLE_ROWS);
        let has_more = state.items.len() > MAX_VISIBLE_ROWS;
        let has_note_only = state.items.is_empty() && !state.phase_note.is_empty();
        let content_h = if has_note_only {
            p(56)
        } else {
            subheader_h
                + (visible_rows as i32) * row_h
                + if has_more { more_h } else { 0 }
        };
        let max_expanded = p(384).min(available_h).max(header_h);
        let h = if minimized || available_h < header_h + p(56) {
            header_h
        } else {
            (header_h + content_h).min(max_expanded).max(header_h + p(56))
        };
        let x = (client.right() - w - margin).max(client.x + p(12));
        let y = (client.bottom() - h - margin).max(safe_top);
        let effective_minimized = minimized || h <= header_h;
        let bounds = Rect::new(x, y, w, h);
        let header = Rect::new(x, y, w, header_h);
        let btn = p(28);
        let btn_y = y + (header_h - btn) / 2;
        let close = Rect::new(header.right() - p(12) - btn, btn_y, btn, btn);
        let toggle = Rect::new(close.x - p(4) - btn, btn_y, btn, btn);
        let body = if effective_minimized {
            Rect::new(x, header.bottom(), w, 0)
        } else {
            Rect::new(x, header.bottom(), w, (bounds.bottom() - header.bottom()).max(0))
        };
        let list = if effective_minimized || has_note_only {
            body
        } else {
            Rect::new(
                body.x,
                body.y + subheader_h,
                body.w,
                (body.h - subheader_h).max(0),
            )
        };
        let full_list_h = (visible_rows as i32) * row_h + if has_more { more_h } else { 0 };
        let max_scroll = if effective_minimized || has_note_only {
            0
        } else {
            (full_list_h - list.h).max(0)
        };
        let scroll = scroll.clamp(0, max_scroll);
        Some(Self {
            bounds,
            header,
            toggle,
            close,
            body,
            list,
            minimized: effective_minimized,
            scroll,
            max_scroll,
            dpi,
            row_h,
            subheader_h,
            more_h,
        })
    }

    pub fn hit(&self, x: i32, y: i32) -> Option<Hit> {
        if !self.bounds.contains(x, y) {
            return None;
        }
        if self.close.contains(x, y) {
            return Some(Hit::TransferClose);
        }
        if self.toggle.contains(x, y) {
            return Some(Hit::TransferToggle);
        }
        if self.header.contains(x, y) {
            return Some(Hit::TransferHeader);
        }
        Some(Hit::TransferPanel)
    }

    pub fn p(&self, z: i32) -> i32 {
        px(self.dpi, z)
    }

    pub(super) unsafe fn paint(
        &self,
        dc: HDC,
        state: &TransferPanelState,
        lang: Language,
        hover: Hit,
        f: &Fonts,
        p: Palette,
    ) {
        unsafe {
        let (card_bg, header_bg, border, divider, brand, emerald, danger, muted, pill_bg, hover_bg) =
            if p.dark {
                (
                    color(0x0e1015),
                    color(0x181a20),
                    color(0x262932),
                    color(0x1b1e25),
                    color(0xa8c7fa),
                    color(0x34d399),
                    color(0xf2b8b5),
                    color(0x8e918f),
                    color(0x161719),
                    color(0x2a2d36),
                )
            } else {
                (
                    color(0xffffff),
                    color(0xf0f4f9),
                    color(0xcbd5e1),
                    color(0xf1f5f9),
                    color(0x0b57d0),
                    color(0x059669),
                    color(0xef4444),
                    color(0x747775),
                    color(0xf0f4f9),
                    color(0xe2e8f0),
                )
            };

        let radius = self.p(16);
        round(dc, self.bounds, radius, border);
        round(dc, self.bounds.inset(1, 1), (radius - 1).max(1), card_bg);

        // Header surface (rounded top corners, square bottom join when expanded).
        let saved = SaveDC(dc);
        IntersectClipRect(
            dc,
            self.header.x + 1,
            self.header.y + 1,
            self.header.right() - 1,
            self.header.bottom(),
        );
        round(dc, self.bounds.inset(1, 1), (radius - 1).max(1), header_bg);
        RestoreDC(dc, saved);
        if !self.minimized {
            round(
                dc,
                Rect::new(self.header.x + 1, self.header.bottom() - 1, self.header.w - 2, 1),
                0,
                divider,
            );
        }

        let total = state.total_count();
        let done = state.done_count();
        let errors = state.error_count();
        let processed = state.processed_count();
        let active = state.active_count();
        let overall = state.overall_percent();
        let all_finished = state.is_all_finished();

        let icon_slot = Rect::new(
            self.header.x + self.p(14),
            self.header.y + (self.header.h - self.p(18)) / 2,
            self.p(18),
            self.p(18),
        );
        if all_finished {
            if errors > 0 {
                draw(dc, Icon::XCircle, icon_slot.win(), 17, self.dpi, danger);
            } else {
                draw(dc, Icon::CheckCircle2, icon_slot.win(), 17, self.dpi, emerald);
            }
        } else if self.minimized && (active > 0 || state.checking_total > 0) {
            draw_ring(dc, icon_slot, overall, brand, border, self.p(2).max(1));
        } else {
            draw(dc, Icon::Loader2, icon_slot.win(), 16, self.dpi, brand);
        }

        let title = header_title(state, lang, overall, active, done, errors, total);
        let title_r = Rect::new(
            icon_slot.right() + self.p(10),
            self.header.y + (self.header.h - self.p(20)) / 2,
            (self.toggle.x - icon_slot.right() - self.p(16)).max(10),
            self.p(20),
        );
        text(dc, title_r, &title, f.label, p.text, false);

        if hover == Hit::TransferToggle {
            round(dc, self.toggle, self.toggle.w / 2, hover_bg);
        }
        draw(
            dc,
            if self.minimized {
                Icon::ChevronUp
            } else {
                Icon::ChevronDown
            },
            self.toggle.win(),
            16,
            self.dpi,
            p.secondary_text,
        );
        if hover == Hit::TransferClose {
            round(dc, self.close, self.close.w / 2, hover_bg);
        }
        draw(dc, Icon::X, self.close.win(), 16, self.dpi, p.secondary_text);

        if self.minimized {
            return;
        }

        if state.items.is_empty() {
            let note_r = Rect::new(
                self.body.x + self.p(14),
                self.body.y + self.p(10),
                (self.body.w - self.p(28)).max(10),
                self.p(20),
            );
            text(dc, note_r, &state.phase_note, f.small, p.secondary_text, false);
            if state.checking_total > 0 {
                let bar = Rect::new(
                    self.body.x + self.p(14),
                    self.body.y + self.p(38),
                    (self.body.w - self.p(28)).max(10),
                    self.p(4).max(3),
                );
                paint_progress_bar(dc, bar, overall, pill_bg, brand);
            }
            return;
        }

        // Subheader + overall progress bar.
        let sub_text = if total > 1 {
            if errors > 0 {
                format!(
                    "{} ({processed}/{total} · {}: {errors})",
                    super::t(lang, "Uploads", "Загрузки"),
                    super::t(lang, "errors", "ошибок")
                )
            } else {
                format!(
                    "{} ({processed}/{total})",
                    super::t(lang, "Uploads", "Загрузки")
                )
            }
        } else {
            super::t(lang, "Uploads", "Загрузки").to_owned()
        };
        let sub_r = Rect::new(
            self.body.x + self.p(14),
            self.body.y + self.p(8),
            (self.body.w - self.p(28)).max(10),
            self.p(16),
        );
        text(dc, sub_r, &sub_text, f.small, muted, false);
        if active > 0 || state.wait_secs.is_some() {
            let bar = Rect::new(
                self.body.x + self.p(14),
                self.body.y + self.subheader_h - self.p(8),
                (self.body.w - self.p(28)).max(10),
                self.p(4).max(3),
            );
            paint_progress_bar(dc, bar, overall, pill_bg, brand);
        }
        round(
            dc,
            Rect::new(self.body.x + 1, self.body.y + self.subheader_h - 1, self.body.w - 2, 1),
            0,
            divider,
        );

        let indices = prioritized_indices(&state.items);
        let visible_count = indices.len().min(MAX_VISIBLE_ROWS);
        let hidden_count = indices.len().saturating_sub(visible_count);

        let clip = SaveDC(dc);
        IntersectClipRect(
            dc,
            self.list.x + 1,
            self.list.y,
            self.list.right() - 1,
            self.list.bottom() - 2,
        );
        for (slot, &idx) in indices.iter().take(visible_count).enumerate() {
            let item = &state.items[idx];
            let ry = self.list.y + (slot as i32) * self.row_h - self.scroll;
            if ry + self.row_h < self.list.y || ry > self.list.bottom() {
                continue;
            }
            let row_rect = Rect::new(self.list.x + 1, ry, self.list.w - 2, self.row_h);
            let ic = Rect::new(
                row_rect.x + self.p(14),
                row_rect.y + self.p(10),
                self.p(14),
                self.p(14),
            );
            let dir_icon = match item.direction {
                TransferDirection::Upload => Icon::Upload,
                TransferDirection::Download => Icon::Download,
            };
            draw(dc, dir_icon, ic.win(), 13, self.dpi, brand);

            let status_w = self.p(72);
            let name_r = Rect::new(
                ic.right() + self.p(8),
                row_rect.y + self.p(8),
                (row_rect.right() - self.p(14) - status_w - ic.right() - self.p(8)).max(24),
                self.p(18),
            );
            text(dc, name_r, &item.name, f.small, p.text, false);

            let badge_r = Rect::new(
                row_rect.right() - self.p(14) - status_w,
                row_rect.y + self.p(8),
                status_w,
                self.p(18),
            );
            match item.status {
                TransferStatus::Done => {
                    let s = Rect::new(badge_r.right() - self.p(16), badge_r.y + 1, self.p(16), self.p(16));
                    draw(dc, Icon::CheckCircle2, s.win(), 15, self.dpi, emerald);
                }
                TransferStatus::Error => {
                    let s = Rect::new(badge_r.right() - self.p(16), badge_r.y + 1, self.p(16), self.p(16));
                    draw(dc, Icon::XCircle, s.win(), 15, self.dpi, danger);
                }
                TransferStatus::Active => {
                    let pct = format!("{}%", item.progress_pct);
                    text(dc, badge_r, &pct, f.small, brand, false);
                }
                TransferStatus::Pending => {
                    let pill = Rect::new(
                        badge_r.right() - self.p(68),
                        badge_r.y,
                        self.p(68),
                        self.p(18),
                    );
                    round(dc, pill, pill.h / 2, pill_bg);
                    text(
                        dc,
                        pill,
                        super::t(lang, "Queued", "В очереди"),
                        f.small,
                        p.secondary_text,
                        true,
                    );
                }
            }

            let meta_left = size(item.size);
            let meta_text = if item.detail.is_empty() {
                meta_left
            } else {
                format!("{meta_left} · {}", item.detail)
            };
            let meta_r = Rect::new(
                row_rect.x + self.p(14),
                row_rect.y + self.p(28),
                (row_rect.w - self.p(28)).max(16),
                self.p(16),
            );
            text(dc, meta_r, &meta_text, f.small, muted, false);

            if item.status == TransferStatus::Active {
                let bar = Rect::new(
                    row_rect.x + self.p(14),
                    row_rect.bottom() - self.p(8),
                    (row_rect.w - self.p(28)).max(16),
                    self.p(4).max(3),
                );
                paint_progress_bar(dc, bar, item.progress_pct, pill_bg, brand);
            }
            round(
                dc,
                Rect::new(row_rect.x + self.p(12), row_rect.bottom() - 1, row_rect.w - self.p(24), 1),
                0,
                divider,
            );
        }
        if hidden_count > 0 {
            let more_y = self.list.y + (visible_count as i32) * self.row_h - self.scroll;
            let more_r = Rect::new(self.list.x + self.p(12), more_y, self.list.w - self.p(24), self.more_h);
            let label = format!(
                "+{hidden_count} {}",
                super::t(lang, "more items in queue", "в очереди")
            );
            text(dc, more_r, &label, f.small, muted, true);
        }
        RestoreDC(dc, clip);
        }
    }
}

pub(crate) fn prioritized_indices(items: &[TransferItem]) -> Vec<usize> {
    let mut out = Vec::with_capacity(items.len());
    for target in [
        TransferStatus::Active,
        TransferStatus::Error,
        TransferStatus::Pending,
        TransferStatus::Done,
    ] {
        for (i, item) in items.iter().enumerate() {
            if item.status == target {
                out.push(i);
            }
        }
    }
    out
}

fn header_title(
    state: &TransferPanelState,
    lang: Language,
    overall: u8,
    active: usize,
    done: usize,
    errors: usize,
    total: usize,
) -> String {
    if let Some(secs) = state.wait_secs {
        return format!(
            "{} {secs} {}",
            super::t(lang, "Telegram wait:", "Пауза Telegram:"),
            super::t(lang, "s", "с")
        );
    }
    if total == 0 {
        if state.checking_total > 0 {
            return format!(
                "{} {}/{} ({overall}%)",
                super::t(lang, "Checking", "Проверка"),
                state.checking_done,
                state.checking_total
            );
        }
        return if state.phase_note.is_empty() {
            super::t(lang, "Uploading…", "Загрузка…").to_owned()
        } else {
            state.phase_note.clone()
        };
    }
    if active > 0 || !state.is_all_finished() {
        let processed = state.processed_count();
        return format!(
            "{} {processed}/{total} ({overall}%)",
            super::t(lang, "Uploading", "Загрузка")
        );
    }
    if errors > 0 {
        if done > 0 {
            return format!(
                "{} {done}/{total} · {}: {errors}",
                super::t(lang, "Uploaded", "Загружено"),
                super::t(lang, "errors", "ошибок")
            );
        }
        return format!(
            "{}: {errors}",
            super::t(lang, "Upload errors", "Ошибки загрузки")
        );
    }
    format!(
        "{} {done}",
        super::t(lang, "Uploaded", "Загружено")
    )
}

unsafe fn paint_progress_bar(dc: HDC, bar: Rect, pct: u8, track: u32, fill: u32) {
    unsafe {
        let rad = (bar.h / 2).max(1);
        round(dc, bar, rad, track);
        let clamped = pct.min(100);
        if clamped > 0 {
            let fw =
                ((i64::from(bar.w) * i64::from(clamped)) / 100).max(i64::from(bar.h)) as i32;
            round(dc, Rect::new(bar.x, bar.y, fw.min(bar.w), bar.h), rad, fill);
        }
    }
}

unsafe fn draw_ring(dc: HDC, slot: Rect, pct: u8, fg: u32, track: u32, stroke: i32) {
    unsafe {
        let inset = stroke.max(1);
        let r = slot.inset(inset, inset);
        if r.w < 4 || r.h < 4 {
            return;
        }
        let null_brush = GetStockObject(NULL_BRUSH);
        let old_brush = SelectObject(dc, null_brush);
        let track_pen = CreatePen(PS_SOLID, stroke, track);
        let old_pen = SelectObject(dc, track_pen);
        Ellipse(dc, r.x, r.y, r.right(), r.bottom());
        SelectObject(dc, old_pen);
        DeleteObject(track_pen);

        if pct > 0 {
            let fg_pen = CreatePen(PS_SOLID, stroke, fg);
            let prev = SelectObject(dc, fg_pen);
            let cx = r.x + r.w / 2;
            let cy = r.y + r.h / 2;
            let angle = std::f64::consts::FRAC_PI_2
                - (f64::from(pct.min(100)) / 100.0) * std::f64::consts::TAU;
            let rx = f64::from(r.w) / 2.0;
            let ry = f64::from(r.h) / 2.0;
            let ex = (f64::from(cx) + rx * angle.cos()).round() as i32;
            let ey = (f64::from(cy) - ry * angle.sin()).round() as i32;
            if pct >= 100 {
                Ellipse(dc, r.x, r.y, r.right(), r.bottom());
            } else {
                Arc(dc, r.x, r.y, r.right(), r.bottom(), ex, ey, cx, r.y);
            }
            SelectObject(dc, prev);
            DeleteObject(fg_pen);
        }
        SelectObject(dc, old_brush);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_item(id: u64, status: TransferStatus) -> TransferItem {
        TransferItem {
            id,
            direction: TransferDirection::Upload,
            name: format!("file-{id}.bin"),
            size: 1024,
            progress_pct: if status == TransferStatus::Done { 100 } else { 40 },
            status,
            detail: String::new(),
        }
    }

    #[test]
    fn prioritized_indices_orders_active_error_pending_done() {
        let items = vec![
            sample_item(1, TransferStatus::Done),
            sample_item(2, TransferStatus::Pending),
            sample_item(3, TransferStatus::Error),
            sample_item(4, TransferStatus::Active),
        ];
        assert_eq!(prioritized_indices(&items), vec![3, 2, 1, 0]);
    }

    #[test]
    fn layout_hit_testing_and_scroll_clamping_work_for_both_states() {
        let state = TransferPanelState {
            visible: true,
            generation: 1,
            items: (0..80).map(|i| sample_item(i, TransferStatus::Pending)).collect(),
            ..Default::default()
        };
        let client = Rect::new(0, 0, 1280, 720);
        let collapsed = TransferPanelLayout::new(client, 96, 180, &state, true, 999).unwrap();
        assert_eq!(collapsed.max_scroll, 0);
        assert_eq!(collapsed.bounds.h, collapsed.header.h);
        assert_eq!(
            collapsed.hit(collapsed.close.x + 2, collapsed.close.y + 2),
            Some(Hit::TransferClose)
        );
        assert_eq!(
            collapsed.hit(collapsed.toggle.x + 2, collapsed.toggle.y + 2),
            Some(Hit::TransferToggle)
        );
        assert_eq!(
            collapsed.hit(collapsed.header.x + 10, collapsed.header.y + 10),
            Some(Hit::TransferHeader)
        );

        let expanded = TransferPanelLayout::new(client, 96, 180, &state, false, 999_999).unwrap();
        assert!(expanded.max_scroll > 0);
        assert_eq!(expanded.scroll, expanded.max_scroll);
        assert!(expanded.bounds.y >= 180);
        assert_eq!(
            expanded.hit(expanded.body.x + 10, expanded.body.y + 10),
            Some(Hit::TransferPanel)
        );
        assert_eq!(expanded.hit(10, 10), None);

        // Panel never overlaps toolbar on short windows.
        let short = Rect::new(0, 0, 1024, 320);
        let clamped = TransferPanelLayout::new(short, 96, 200, &state, false, 0).unwrap();
        assert!(clamped.bounds.y >= 200);
        assert!(TransferPanelLayout::new(short, 96, 280, &state, false, 0).is_none());
    }

    #[test]
    fn transfer_header_and_progress_advance_across_failed_items() {
        let mut items = Vec::with_capacity(1487);
        for i in 0..69 {
            items.push(sample_item(i, TransferStatus::Done));
        }
        for i in 69..148 {
            let mut failed = sample_item(i, TransferStatus::Error);
            failed.progress_pct = 0;
            items.push(failed);
        }
        let mut active = sample_item(148, TransferStatus::Active);
        active.progress_pct = 95;
        items.push(active);
        for i in 149..1487 {
            let mut pending = sample_item(i, TransferStatus::Pending);
            pending.progress_pct = 0;
            items.push(pending);
        }
        let state = TransferPanelState {
            visible: true,
            generation: 1,
            items,
            ..Default::default()
        };
        assert_eq!(state.done_count(), 69);
        assert_eq!(state.error_count(), 79);
        assert_eq!(state.processed_count(), 148);
        assert_eq!(state.overall_percent(), 10);
        let title = header_title(
            &state,
            Language::Russian,
            state.overall_percent(),
            state.active_count(),
            state.done_count(),
            state.error_count(),
            state.total_count(),
        );
        assert!(title.contains("148/1487"), "unexpected title: {title}");
        assert!(title.contains("10%"), "unexpected title: {title}");

        let finished = TransferPanelState {
            visible: true,
            generation: 2,
            items: vec![
                sample_item(1, TransferStatus::Done),
                sample_item(2, TransferStatus::Done),
                {
                    let mut failed = sample_item(3, TransferStatus::Error);
                    failed.progress_pct = 0;
                    failed
                },
            ],
            ..Default::default()
        };
        assert!(finished.is_all_finished());
        assert_eq!(finished.overall_percent(), 100);
        let done_title = header_title(
            &finished,
            Language::Russian,
            finished.overall_percent(),
            finished.active_count(),
            finished.done_count(),
            finished.error_count(),
            finished.total_count(),
        );
        assert!(done_title.contains("2/3"), "unexpected title: {done_title}");
        assert!(done_title.contains("1"), "unexpected title: {done_title}");
    }
}
