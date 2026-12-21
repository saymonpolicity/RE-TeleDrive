// SPDX-License-Identifier: GPL-3.0-only
//! Settings profile picker. Only local slot names are read here, never
//! Telegram identities or session contents from inactive profiles.
use super::*;
use crate::motion::Policy;
use std::{env, fs, io, os::windows::fs::MetadataExt};
use windows_sys::Win32::{
    Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT,
    System::Threading::GetCurrentThreadId,
    UI::Accessibility::UiaClientsAreListening,
};

const PICKER_TIMER: usize = 0x5254_5050;
const MAX_SLOTS: u8 = 20;

thread_local! {
    static OPEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

struct Open;
impl Open {
    fn begin() -> Option<Self> {
        if OPEN.with(|open| open.replace(true)) {
            return None;
        }
        Some(Self)
    }
}
impl Drop for Open {
    fn drop(&mut self) {
        OPEN.with(|open| open.set(false));
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Slot(u8);

impl Slot {
    fn path(self, root: &Path) -> PathBuf {
        if self.0 == 1 {
            root.join("default")
        } else {
            root.join(format!("account-{}", self.0))
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Occupancy {
    Directory,
    Missing,
    Unavailable,
}

fn occupancy(path: &Path) -> Occupancy {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 => {
            Occupancy::Directory
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Occupancy::Missing,
        Ok(_) | Err(_) => Occupancy::Unavailable,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Choice {
    Current,
    Open(Slot),
    Add(Slot),
    Rename,
    Clear,
}

struct Row {
    choice: Choice,
    label: String,
    icon: Icon,
    rule: bool,
}

impl Row {
    fn enabled(&self) -> bool {
        self.choice != Choice::Current
    }
}

fn choices(
    lang: Language,
    current: Option<Slot>,
    can_label: bool,
    current_label: Option<&str>,
    mut occupied: impl FnMut(Slot) -> Occupancy,
    mut label: impl FnMut(Slot) -> Option<String>,
) -> Vec<Row> {
    let current_label = current_label.filter(|_| can_label);
    let mut rows = Vec::with_capacity(usize::from(MAX_SLOTS) + 3);
    if let Some(slot) = current {
        let base = lang.text("Current profile", "Текущий профиль");
        let text = current_label.map_or_else(
            || format!("{base} {}", slot.0),
            |name| format!("{base} {} · {name}", slot.0),
        );
        rows.push(Row { choice: Choice::Current, label: text, icon: Icon::Users, rule: false });
    }
    let mut free = None;
    for n in 1..=MAX_SLOTS {
        let slot = Slot(n);
        if Some(slot) == current {
            continue;
        }
        match occupied(slot) {
            Occupancy::Directory => {
                let title = lang.text("Telegram profile", "Профиль Telegram");
                let text = label(slot).map_or_else(
                    || format!("{title} {n}"),
                    |name| format!("{title} {n} · {name}"),
                );
                rows.push(Row { choice: Choice::Open(slot), label: text, icon: Icon::Users, rule: false });
            }
            Occupancy::Missing if free.is_none() => free = Some(slot),
            Occupancy::Missing | Occupancy::Unavailable => {}
        }
    }
    if let Some(slot) = free {
        rows.push(Row {
            choice: Choice::Add(slot),
            label: lang.text("Add account", "Добавить аккаунт").into(),
            icon: Icon::Plus,
            rule: !rows.is_empty(),
        });
    }
    if can_label {
        rows.push(Row {
            choice: Choice::Rename,
            label: lang.text("Rename this local profile…", "Переименовать текущий профиль…").into(),
            icon: Icon::Pencil,
            rule: !rows.is_empty(),
        });
        if current_label.is_some() {
            rows.push(Row {
                choice: Choice::Clear,
                label: lang.text("Clear this profile label", "Убрать подпись текущего профиля").into(),
                icon: Icon::X,
                rule: false,
            });
        }
    }
    rows
}

struct Request {
    profile: PathBuf,
    base: PathBuf,
    anchor: RECT,
    dpi: u32,
    palette: Palette,
    lang: Language,
    policy: Policy,
    can_label: bool,
    telegram: bool,
}

fn base() -> Option<PathBuf> {
    let path = PathBuf::from(env::var_os("LOCALAPPDATA")?);
    if !path.is_absolute() {
        return None;
    }
    let app = path.join("RE-TeleDrive Native");
    let root = app.join("Telegram");
    if [occupancy(&app), occupancy(&root)].contains(&Occupancy::Unavailable) {
        return None;
    }
    Some(root)
}

fn eligible(state: &State) -> bool {
    let frame = state.ctl.snapshot();
    frame.ready
        && frame.scope == Scope::Settings
        && state.settings.active == Section::Account
        && !frame.busy
        && !frame.backup.running
        && !state.ctl.has_pending()
        && !state.locked
        && state.privacy_since.is_none()
        && !state.closing
        && !state.smoke
}

fn can_label(state: &State) -> bool {
    state.ctl.snapshot().mode.is_telegram() && state.policy.method().is_none()
}

unsafe fn request(h: HWND, state: &State) -> Option<Request> {
    if !eligible(state) {
        return None;
    }
    // SAFETY: owner is the live main HWND on this UI thread. The target comes
    // from the same clipped settings layout used for hit tests and paint.
    let layout = unsafe { state.settings_layout(h) };
    let rect = layout.targets().iter().find(|t| t.hit == SettingsHit::SwitchAccount)?.rect;
    let mut tl = POINT { x: rect.x, y: rect.y };
    let mut br = POINT { x: rect.right(), y: rect.bottom() };
    // SAFETY: both POINT values remain local and writable for these calls.
    if unsafe { ClientToScreen(h, &mut tl) == 0 || ClientToScreen(h, &mut br) == 0 } {
        return None;
    }
    Some(Request {
        profile: state.profile.clone(),
        base: base()?,
        anchor: RECT { left: tl.x, top: tl.y, right: br.x, bottom: br.y },
        dpi: layout.dpi,
        palette: state.colors,
        lang: state.ctl.snapshot().language,
        policy: state.motion_policy(),
        can_label: can_label(state),
        telegram: state.ctl.snapshot().mode.is_telegram(),
    })
}

fn themed_rows(rows: &[Row]) -> Vec<drive_popup::PopupRow<'_>> {
    rows.iter().enumerate().map(|(i, row)| drive_popup::PopupRow {
        id: i + 1,
        label: &row.label,
        icon: Some(row.icon),
        divider_before: row.rule,
        danger: false,
        selected: row.choice == Choice::Current,
        enabled: row.enabled(),
    }).collect()
}

fn picked(rows: &[Row], id: usize) -> Option<Choice> {
    let row = rows.get(id.checked_sub(1)?)?;
    row.enabled().then_some(row.choice)
}

fn use_system_menu(p: Palette) -> bool {
    let mut reader = 0i32;
    // SAFETY: SPI_GETSCREENREADER writes a BOOL; the pointer is call-local.
    // Narrator does not set the SPI flag, so also watch UIA subscriptions.
    p.high_contrast || unsafe {
        (SystemParametersInfoW(SPI_GETSCREENREADER, 0, (&mut reader as *mut i32).cast(), 0) != 0
            && reader != 0)
            || UiaClientsAreListening() != 0
    }
}

struct Menu(HMENU);

impl Drop for Menu {
    fn drop(&mut self) {
        // SAFETY: this object exclusively owns the non-null popup HMENU.
        unsafe { DestroyMenu(self.0) };
    }
}

fn system_menu(rows: &[Row]) -> Option<Menu> {
    // SAFETY: creating a fresh unowned USER32 menu; the guard destroys it.
    let raw = unsafe { CreatePopupMenu() };
    let menu = (!raw.is_null()).then_some(raw).map(Menu)?;
    for (index, row) in rows.iter().enumerate() {
        // Ampersands are USER32 access-key markup; escape local labels.
        let label = wide(&row.label.replace('&', "&&"));
        let flags = if row.enabled() { MF_STRING } else { MF_CHECKED | MF_GRAYED };
        // SAFETY: current thread owns the menu; menu copies the UTF-16.
        if (row.rule && unsafe { AppendMenuW(menu.0, MF_SEPARATOR, 0, null()) } == 0)
            || unsafe { AppendMenuW(menu.0, flags, index + 1, label.as_ptr()) } == 0
        {
            return None;
        }
    }
    Some(menu)
}

unsafe fn pick_system(h: HWND, anchor: RECT, rows: &[Row], reduced: bool) -> Option<Choice> {
    let menu = system_menu(rows)?;
    let mut params = TPMPARAMS { cbSize: std::mem::size_of::<TPMPARAMS>() as u32, rcExclude: anchor };
    let motion = if reduced { TPM_NOANIMATION } else { 0 };
    // SAFETY: SM_MENUDROPALIGNMENT is an argument-free USER32 metric.
    let (horizontal, x) = if unsafe { GetSystemMetrics(SM_MENUDROPALIGNMENT) } != 0 {
        (TPM_RIGHTALIGN, anchor.right)
    } else {
        (TPM_LEFTALIGN, anchor.left)
    };
    // SAFETY: live interactive owner and owned menu, with a valid work-area
    // exclusion rectangle. USER32 supplies the keyboard and accessibility UI.
    let result = unsafe {
        TrackPopupMenuEx(menu.0, TPM_RETURNCMD | TPM_NONOTIFY | TPM_VERTICAL | motion | horizontal, x, anchor.bottom, h, &mut params)
    };
    usize::try_from(result).ok().and_then(|id| picked(rows, id))
}

fn launch_path(choice: Choice, root: &Path, current: &Path) -> io::Result<PathBuf> {
    let (slot, expected) = match choice {
        Choice::Open(slot) => (slot, Occupancy::Directory),
        Choice::Add(slot) => (slot, Occupancy::Missing),
        _ => return Err(io::ErrorKind::InvalidInput.into()),
    };
    let path = slot.path(root);
    if path == current || occupancy(&path) != expected {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(path)
}

fn launch(choice: Choice, root: &Path, current: &Path) -> io::Result<()> {
    let path = launch_path(choice, root, current)?;
    env::current_exe()
        .and_then(|exe| {
            std::process::Command::new(exe)
                .args(["--telegram", "--profile"]).arg(path)
                .env_remove("RE_TELEDRIVE_LOGIN_STARTUP_FIXTURE")
                .env_remove("RE_TELEDRIVE_LOGIN_STARTUP_REPORT")
                .spawn()
        })
        .map(|_| ())
}

/// # Safety
/// The owner must be the main HWND on this thread. Do not enter the popup
/// under a borrow of WindowData; its native modal pump can reenter the owner.
pub(super) unsafe fn queue(h: HWND) -> bool {
    if OPEN.with(std::cell::Cell::get) {
        return true;
    }
    // SAFETY: caller owns the live HWND; callback never retains a state pointer
    // or a settings borrow across window/messages or a modal loop.
    unsafe { SetTimer(h, PICKER_TIMER, 10, Some(on_timer)) != 0 }
}

/// # Safety
/// Called by USER32 on an HWND that queue just registered on this GUI thread.
unsafe extern "system" fn on_timer(h: HWND, _: u32, id: usize, _: u32) {
    if id != PICKER_TIMER {
        return;
    }
    // SAFETY: remove the owner's dedicated one-shot before nested messages.
    unsafe { KillTimer(h, id) };
    let Some(_open) = Open::begin() else { return };
    // SAFETY: the dialog owner stays on this thread. Check both current HWND
    // and WindowData freshly before accessing, never across a nested loop.
    let plan = unsafe { with_state(h, |s| request(h, s)) }.flatten();
    let Some(plan) = plan else { return };
    // SAFETY: launch only while the original window remains foreground;
    // neither path should steal focus from another app.
    if unsafe { GetForegroundWindow() != h || IsWindowEnabled(h) == 0 } {
        return;
    }
    let current = (1..=MAX_SLOTS).map(Slot).find(|slot| slot.path(&plan.base) == plan.profile);
    let name = (plan.can_label && occupancy(&plan.profile) == Occupancy::Directory)
        .then(|| crate::profile_label::visible(&plan.profile))
        .flatten();
    let mut rows = choices(plan.lang, current, plan.can_label, name.as_deref(),
        |slot| occupancy(&slot.path(&plan.base)), |slot| crate::profile_label::visible(&slot.path(&plan.base)));
    if plan.telegram && current.is_none() {
        let current = plan.lang.text("Current profile", "Текущий профиль");
        rows.insert(0, Row {
            choice: Choice::Current,
            label: name.as_deref().map_or_else(|| current.into(), |name| format!("{current} · {name}")),
            icon: Icon::Users,
            rule: false,
        });
    }
    if !rows.iter().any(Row::enabled) {
        // SAFETY: this still owns the original HWND; no nested loop has run.
        let _ = unsafe { with_state(h, |s| {
            s.error = plan.lang.text("No local profile slots are available.", "Нет доступных локальных профилей.").into();
            s.invalidate(h);
        }) };
        return;
    }
    let chosen = if use_system_menu(plan.palette) {
        // SAFETY: active owner and its own native accessibility menu.
        unsafe { pick_system(h, plan.anchor, &rows, plan.policy == Policy::Reduced || plan.palette.high_contrast) }
    } else {
        // SAFETY: no WindowData borrow is held during USER32's nested pump.
        // A None return is final (cancel or unavailable), never open a second menu.
        let popup = themed_rows(&rows);
        unsafe { drive_popup::pick_with_policy(h, plan.anchor, plan.dpi, plan.palette, drive_popup::PopupKind::New, &popup, plan.policy, None) }
            .and_then(|id| picked(&rows, id))
    };
    let Some(choice) = chosen else { return };
    let same = |s: &State| {
        eligible(s)
            && s.profile == plan.profile
            && base().as_ref() == Some(&plan.base)
            // SAFETY: the closure is called with the revalidated owner and
            // only asks for the current non-modal Settings layout.
            && unsafe { s.settings_layout(h) }.targets().iter().any(|t| t.hit == SettingsHit::SwitchAccount)
    };
    // SAFETY: validate the restored owner and session after returning from the menu.
    if unsafe { with_state(h, |s| same(s) && (!matches!(choice, Choice::Rename | Choice::Clear) || can_label(s))) } != Some(true) {
        return;
    }
    let edit = if choice == Choice::Rename {
        // SAFETY: the guarded original owner is active and we hold no state
        // borrow; the existing input dialog only collects a local label.
        let draft = unsafe { input_dialog(h, plan.dpi,
            plan.lang.text("Local profile label", "Подпись профиля на этом ПК"),
            plan.lang.text("Local name only, up to 40 characters.", "Только на этом ПК, до 40 символов."),
            name.as_deref().unwrap_or_default(), false) };
        let Some(draft) = draft else { return };
        Some(draft)
    } else { None };

    // SAFETY: freshly read WindowData after modal input, if any. Only the
    // explicitly chosen operation executes; a canceled/stale route is inert.
    let _ = unsafe {
        with_state(h, |s| {
            if !same(s) { return; }
            let error = match choice {
                Choice::Rename | Choice::Clear if can_label(s) => {
                    let value = edit.as_deref().unwrap_or_default();
                    crate::profile_label::save(&s.profile, value).err().map(|_| {
                        plan.lang.text("Could not save the local profile label.", "Не удалось сохранить локальную подпись профиля.")
                    })
                }
                Choice::Open(_) | Choice::Add(_) => launch(choice, &plan.base, &s.profile).err().map(|_| {
                    plan.lang.text("Could not open the selected profile.", "Не удалось открыть выбранный профиль.")
                }),
                _ => return,
            };
            s.error = error.unwrap_or_default().to_owned();
            s.settings_scroll_warm_dirty();
            s.invalidate(h);
        })
    };
}

/// # Safety
/// The caller is the owner UI thread. Its main HWND userdata stores a
/// WindowData pointer until WM_NCDESTROY; op must not pump messages.
unsafe fn with_state<T>(h: HWND, op: impl FnOnce(&mut State) -> T) -> Option<T> {
    // SAFETY: the HWND belongs to the caller and userdata is verified anew.
    let data = unsafe {
        if IsWindow(h) == 0 || GetWindowThreadProcessId(h, null_mut()) != GetCurrentThreadId() {
            return None;
        }
        (GetWindowLongPtrW(h, GWLP_USERDATA) as *const WindowData).as_ref()?
    };
    let mut state = data.state.try_borrow_mut().ok()?;
    Some(op(&mut state))
}

#[cfg(test)]
#[path = "window_profile_picker_tests.rs"]
mod tests;
