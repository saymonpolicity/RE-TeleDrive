// SPDX-License-Identifier: GPL-3.0-only
use super::*;

#[test]
fn current_profile_is_checked_but_cannot_open_and_only_first_free_slot_is_offered() {
    let rows = choices(
        Language::Russian,
        Some(Slot(4)),
        true,
        Some("My label & notes"),
        |slot| match slot.0 {
            1 | 3 => Occupancy::Directory,
            2 => Occupancy::Unavailable,
            _ => Occupancy::Missing,
        },
        |slot| (slot.0 == 1).then(|| "Saved label".into()),
    );
    let commands: Vec<_> = rows.iter().map(|row| row.choice).collect();
    assert_eq!(
        commands,
        [Choice::Current, Choice::Open(Slot(1)), Choice::Open(Slot(3)),
         Choice::Add(Slot(5)), Choice::Rename, Choice::Clear]
    );
    assert!(!rows[0].enabled());
    assert!(rows[0].label.contains("My label & notes"));
    assert!(rows[1].label.contains("Saved label"));
    assert_eq!(rows[2].label, "Профиль Telegram 3");
    assert_eq!(picked(&rows, 0), None);
    assert_eq!(picked(&rows, 1), None);
    assert_eq!(picked(&rows, 4), Some(Choice::Add(Slot(5))));
    assert_eq!(picked(&rows, usize::MAX), None);

    let list = themed_rows(&rows);
    assert_eq!(list.iter().filter(|row| row.selected).count(), 1);
    assert!(list[0].selected && !list[0].enabled);
    assert!(list.iter().all(|row| row.icon.is_none() && !row.divider_before));
    assert_eq!(list[1].label, "Профиль Telegram 1 · Saved label");
}

#[test]
fn maximum_numbered_slots_stay_bounded_and_unavailable_labels_do_not_leak() {
    let rows = choices(
        Language::English, Some(Slot(20)), false, Some("Never show me"),
        |_| Occupancy::Directory, |_| None,
    );
    assert_eq!(rows.len(), 20);
    assert_eq!(rows[0].label, "Current profile 20");
    assert_eq!(rows[19].choice, Choice::Open(Slot(19)));
    assert_eq!(picked(&rows, 1), None);
    assert_eq!(picked(&rows, 20), Some(Choice::Open(Slot(19))));
    assert!(rows.iter().all(|row| !matches!(row.choice, Choice::Rename | Choice::Clear | Choice::Add(_))));
    // Same shape as a profile whose lock state is unreadable: numbered only.
    assert!(rows.iter().all(|row| !row.label.contains('·')));
}

#[test]
fn local_save_and_launch_gates_wont_treat_a_file_or_changed_slot_as_open_or_add() {
    let dir = tempfile::tempdir().unwrap();
    let current = Slot(1).path(dir.path());
    let missing = Slot(2).path(dir.path());
    let occupied = Slot(3).path(dir.path());
    let not_a_dir = Slot(4).path(dir.path());
    fs::create_dir(&current).unwrap();
    fs::create_dir(&occupied).unwrap();
    fs::write(&not_a_dir, b"synthetic ordinary file").unwrap();
    assert_eq!(occupancy(&missing), Occupancy::Missing);
    assert_eq!(occupancy(&not_a_dir), Occupancy::Unavailable);
    assert_eq!(launch_path(Choice::Add(Slot(2)), dir.path(), &current).unwrap(), missing);
    assert_eq!(launch_path(Choice::Open(Slot(3)), dir.path(), &current).unwrap(), occupied);
    for invalid in [Choice::Current, Choice::Open(Slot(1)), Choice::Open(Slot(2)),
        Choice::Add(Slot(3)), Choice::Open(Slot(4)), Choice::Add(Slot(4))] {
        // Only the pure preflight runs, even if a validation regression occurs.
        assert_eq!(launch_path(invalid, dir.path(), &current).unwrap_err().kind(), io::ErrorKind::InvalidInput);
    }
}

#[test]
fn user32_accessibility_fallback_owns_a_real_checked_disabled_menu_item() {
    let rows = choices(
        Language::English, Some(Slot(1)), false, None,
        |slot| if slot == Slot(2) { Occupancy::Directory } else { Occupancy::Unavailable },
        |_| Some("Reference & initials".into()),
    );
    let menu = system_menu(&rows).expect("create an actual native HMENU");
    // SAFETY: the test owns this menu and reads its two synthetic commands.
    unsafe {
        assert_eq!(GetMenuItemCount(menu.0), 2);
        let active = GetMenuState(menu.0, 1, MF_BYCOMMAND);
        let saved = GetMenuState(menu.0, 2, MF_BYCOMMAND);
        assert_ne!(active, u32::MAX);
        assert_ne!(saved, u32::MAX);
        assert_ne!(active & MF_CHECKED, 0);
        assert_ne!(active & MF_GRAYED, 0);
        assert_eq!(saved & (MF_CHECKED | MF_GRAYED | MF_DISABLED), 0);
    };
}
