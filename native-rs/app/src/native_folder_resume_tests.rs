//! Reimport regressions using disposable profiles and synthetic inputs only.
use super::*;
use crate::native_session::Session;
use serde_json::json;
use std::{collections::HashMap, fs, path::PathBuf};

const TOTAL_FILES: usize = 2107;
const TOTAL_BYTES: u64 = 12_365_586_432;
const EXTENSIONS: [&str; 7] = ["jpg", "mp4", "mp3", "pdf", "zip", "7z", "dat"];

fn names(i: usize) -> Vec<String> {
    let name = format!("file-{i:04}.{}", EXTENSIONS[i % EXTENSIONS.len()]);
    match i % 3 {
        0 => vec![name],
        1 => vec!["Media".into(), name],
        _ => vec!["Other".into(), name],
    }
}

fn dirs() -> Vec<LocalFolderEntry> {
    vec![
        LocalFolderEntry::Directory {
            components: vec!["Media".into()],
        },
        LocalFolderEntry::Directory {
            components: vec!["Other".into()],
        },
    ]
}

fn tree(root: &str, entries: Vec<LocalFolderEntry>) -> LocalFolderTree {
    LocalFolderTree {
        root: root.into(),
        entries,
    }
}

fn synthetic_file(path: PathBuf, components: Vec<String>) -> LocalFolderEntry {
    let metadata = fs::metadata(&path).unwrap();
    LocalFolderEntry::File {
        components,
        expected_len: metadata.len(),
        // Deliberately keep no open handle per file. This is a temp fixture;
        // the native picker performs the separate checked capability reopen.
        source: SelectedSource::new(metadata, move || File::open(path)),
    }
}

fn mixed_tree(source: &Path) -> LocalFolderTree {
    let mut entries = dirs();
    // Deliberately reverse order, so catalog completeness cannot rely on input order.
    entries.extend(
        (0..TOTAL_FILES)
            .rev()
            .map(|i| synthetic_file(source.join(i.to_string()), names(i))),
    );
    tree("Mixed", entries)
}

fn mixed_content(i: usize) -> Vec<u8> {
    format!("synthetic-content:{i:04}\0").into_bytes()
}

#[tokio::test]
async fn all_2107_mixed_tiny_files_are_visible_and_reimport_exactly_once_after_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let profile = tmp.path().join("profile");
    let sources = tmp.path().join("independent-sources");
    fs::create_dir(&sources).unwrap();
    for i in 0..TOTAL_FILES {
        fs::write(sources.join(i.to_string()), mixed_content(i)).unwrap();
    }
    let expected_bytes = (0..TOTAL_FILES)
        .map(|i| mixed_content(i).len() as u64)
        .sum::<u64>();
    {
        let mut session = Session::open(profile.clone(), false, false).await.unwrap();
        let first = session
            .import_local_folder(mixed_tree(&sources), None)
            .await
            .unwrap();
        assert_eq!(
            first,
            LocalFolderImportReport {
                files: TOTAL_FILES,
                folders: 3,
                bytes: expected_bytes,
                ..Default::default()
            }
        );
        assert_eq!(session.files().len(), TOTAL_FILES + 3);
    }

    let mut session = Session::open(profile.clone(), false, false).await.unwrap();
    let before = session.files().to_vec();
    let expected_paths: HashSet<_> = (0..TOTAL_FILES)
        .map(|i| format!("/Mixed/{}", names(i).join("/")))
        .collect();
    let actual_paths: HashSet<_> = session
        .files()
        .iter()
        .filter(|r| !r.is_dir())
        .map(cat::TeleFile::full_path)
        .collect();
    assert_eq!(actual_paths, expected_paths);

    // Fetch every physical folder through the same Drive list command as the
    // application; reset an image-only category to all and check exact sorted paths.
    let mut listed = HashSet::new();
    for parent in ["/Mixed", "/Mixed/Media", "/Mixed/Other"] {
        let id = before
            .iter()
            .find(|r| r.is_dir() && r.full_path() == parent)
            .unwrap()
            .id();
        let images = session
            .command(json!({"action":"list","scope":"drive","folderId":id,
            "category":"images","sort":"nameAsc"}))
            .await
            .unwrap();
        let only_images = images["items"].as_array().unwrap();
        assert!(!only_images.is_empty());
        assert!(
            only_images
                .iter()
                .all(|v| v["name"].as_str().unwrap().ends_with(".jpg"))
        );
        let all = session
            .command(json!({"action":"list","scope":"drive","folderId":id,
            "category":"all","sort":"nameAsc"}))
            .await
            .unwrap();
        let items = all["items"].as_array().unwrap();
        let mut file_names = Vec::new();
        for item in items.iter().filter(|item| item["kind"] == "file") {
            let file_name = item["name"].as_str().unwrap();
            assert!(listed.insert(format!("{parent}/{file_name}")));
            file_names.push(file_name);
        }
        assert!(file_names.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(file_names.len() > only_images.len());
    }
    assert_eq!(listed, expected_paths);

    let report = session
        .import_local_folder(mixed_tree(&sources), None)
        .await
        .unwrap();
    assert_eq!(
        report,
        LocalFolderImportReport {
            duplicates: TOTAL_FILES,
            reused_folders: 3,
            ..Default::default()
        }
    );
    assert_eq!(session.files(), before.as_slice());
    assert_eq!(
        fs::read_dir(profile.join("objects")).unwrap().count(),
        TOTAL_FILES
    );

    for i in [0, 1, 2, 3, 4, 5, 6, TOTAL_FILES - 1] {
        let expected = mixed_content(i);
        let selected_path = format!("/Mixed/{}", names(i).join("/"));
        let item = before
            .iter()
            .find(|r| r.full_path() == selected_path)
            .unwrap();
        let output = tmp.path().join(format!("read-{i}"));
        session.download_path(item.id(), &output).await.unwrap();
        assert_eq!(fs::read(output).unwrap(), expected);
        assert_eq!(fs::read(sources.join(i.to_string())).unwrap(), expected);
    }
}

#[tokio::test]
async fn virtual_12365586432_byte_2107_file_manifest_keeps_all_rows_and_ordered_document_sizes() {
    let tmp = tempfile::tempdir().unwrap();
    let profile = tmp.path().join("profile");
    storage::session_dir(&profile).unwrap();
    // No gigabytes are allocated: only the queue metadata is constructed.
    // An accidental invocation of a local source opener must fail this test.
    let fixture = tmp.path().join("unused");
    fs::write(&fixture, b"x").unwrap();
    let meta = fs::metadata(fixture).unwrap();
    let first = 3 * 1024u64.pow(3) + 17;
    let quotient = (TOTAL_BYTES - first) / (TOTAL_FILES as u64 - 1);
    let remainder = (TOTAL_BYTES - first) % (TOTAL_FILES as u64 - 1);
    let mut records = vec![
        directory_record("/", "Mixed", 1),
        directory_record("/Mixed", "Media", 1),
        directory_record("/Mixed", "Other", 1),
    ];
    let mut payloads = Vec::new();
    let mut expected = HashMap::new();
    for i in 0..TOTAL_FILES {
        let size = if i == 0 {
            first
        } else {
            quotient + u64::from((i as u64) <= remainder)
        };
        let components = names(i);
        let (name, parents) = components.split_last().unwrap();
        let parent = if parents.is_empty() {
            "/Mixed".into()
        } else {
            format!("/Mixed/{}", parents.join("/"))
        };
        let id = format!("mock-id-{i}");
        records.push(file_record(&parent, name, &id, size, 1));
        expected.insert(format!("{parent}/{name}"), size);
        payloads.push(Payload {
            id,
            expected: size,
            source: SelectedSource::new(meta.clone(), || {
                panic!("metadata-only source must not open")
            }),
        });
    }
    let report = LocalFolderImportReport {
        files: TOTAL_FILES,
        folders: 3,
        bytes: TOTAL_BYTES,
        ..Default::default()
    };
    let plan = Plan {
        records,
        payloads,
        report,
        checks: Vec::new(),
    };
    let (mut batch, prepared) = plan.stage_remote(&profile).await.unwrap();
    assert_eq!(prepared, report);
    assert_eq!(batch.file_count(), TOTAL_FILES);
    batch.prepare(-100123).unwrap();
    let mut actual = HashMap::new();
    let mut bytes = 0u64;
    for row in batch.records.iter().filter(|r| !r.is_dir()) {
        let size = row.number("size");
        let parts = row.segments();
        assert!(!parts.is_empty());
        let total = parts.iter().map(|(_, len)| *len).sum::<u64>();
        assert_eq!(size, total);
        assert!(
            parts
                .iter()
                .all(|(id, len)| *id > 0 && *len > 0 && *len <= DOCUMENT_BYTES)
        );
        if size == first {
            assert!(parts.len() > 1);
            assert_eq!(parts[0].0, row.number("messageId"));
            assert_eq!(parts[0].1, DOCUMENT_BYTES);
        }
        assert_eq!(row.text("channelId"), "-100123");
        bytes += size;
        assert!(actual.insert(row.full_path(), size).is_none());
    }
    assert_eq!(actual, expected);
    assert_eq!(batch.records.len(), TOTAL_FILES + 3);
    assert_eq!(bytes, TOTAL_BYTES);
    assert_eq!(fs::read_dir(profile.join("objects")).unwrap().count(), 0);
}

fn named_file(sources: &Path, name: &str) -> LocalFolderEntry {
    synthetic_file(sources.join(name), vec![name.into()])
}

#[tokio::test]
async fn reimport_preserves_conflicts_and_missing_blobs_and_retries_an_interrupted_new_selection() {
    let tmp = tempfile::tempdir().unwrap();
    let profile = tmp.path().join("profile");
    let sources = tmp.path().join("sources");
    fs::create_dir(&sources).unwrap();
    let names = [
        "same.jpg",
        "changed.pdf",
        "missing.mp4",
        "trashed.mp3",
        "hidden.dat",
        "foreign.zip",
    ];
    for name in names {
        fs::write(sources.join(name), b"same").unwrap();
    }
    fs::write(sources.join("fresh.7z"), b"new!").unwrap();
    {
        let mut session = Session::open(profile.clone(), false, false).await.unwrap();
        let imported = session
            .import_local_folder(
                tree(
                    "Partial",
                    names.iter().map(|n| named_file(&sources, n)).collect(),
                ),
                None,
            )
            .await
            .unwrap();
        assert_eq!(imported.files, names.len());
        let trashed = session
            .files()
            .iter()
            .find(|r| r.name() == "trashed.mp3")
            .unwrap()
            .id()
            .to_owned();
        session
            .command(json!({"action":"trash","id":trashed}))
            .await
            .unwrap();
    }

    // Deliberately create a corrupt/missing local object and hidden/foreign
    // catalog entries inside this disposable fixture, without touching originals.
    let mut rows = storage::files(&profile).unwrap();
    let missing = rows
        .iter()
        .find(|r| r.name() == "missing.mp4")
        .unwrap()
        .text("nativeBlob")
        .to_owned();
    fs::remove_file(profile.join("objects").join(&missing)).unwrap();
    rows.iter_mut()
        .find(|r| r.name() == "hidden.dat")
        .unwrap()
        .set("hidden", true);
    rows.iter_mut()
        .find(|r| r.name() == "foreign.zip")
        .unwrap()
        .set("channelId", "-10099");
    storage::file_json(&profile, "catalog.json", &json!(rows)).unwrap();
    fs::write(sources.join("changed.pdf"), b"diff").unwrap();

    let mut session = Session::open(profile.clone(), false, false).await.unwrap();
    let before = session.files().to_vec();
    let object_count = fs::read_dir(profile.join("objects")).unwrap().count();
    let meta = fs::metadata(sources.join("fresh.7z")).unwrap();
    // Source disappears during later staging. The operation must not publish
    // either newly planned file, even after some earlier file copied into a temp.
    let interrupted = tree(
        "Partial",
        vec![
            named_file(&sources, "same.jpg"),
            named_file(&sources, "fresh.7z"),
            LocalFolderEntry::File {
                components: vec!["z-lost.pdf".into()],
                expected_len: meta.len(),
                source: SelectedSource::new(meta, || {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "synthetic missing source",
                    ))
                }),
            },
        ],
    );
    assert!(
        session
            .import_local_folder(interrupted, None)
            .await
            .is_err()
    );
    assert_eq!(session.files(), before.as_slice());
    assert_eq!(
        fs::read_dir(profile.join("objects")).unwrap().count(),
        object_count
    );
    drop(session);
    let mut session = Session::open(profile.clone(), false, false).await.unwrap();
    assert_eq!(session.files(), before.as_slice());

    let mut entries = names
        .iter()
        .map(|n| named_file(&sources, n))
        .collect::<Vec<_>>();
    entries.push(named_file(&sources, "fresh.7z"));
    let report = session
        .import_local_folder(tree("Partial", entries), None)
        .await
        .unwrap();
    assert_eq!(
        report,
        LocalFolderImportReport {
            files: 1,
            bytes: 4,
            duplicates: 1,
            conflicts: 4,
            unverified: 1,
            reused_folders: 1,
            ..Default::default()
        }
    );
    for old in &before {
        assert_eq!(
            session.files().iter().find(|r| r.id() == old.id()).unwrap(),
            old
        );
    }
    let changed = before.iter().find(|r| r.name() == "changed.pdf").unwrap();
    assert_eq!(
        fs::read(profile.join("objects").join(changed.text("nativeBlob"))).unwrap(),
        b"same"
    );
    assert_eq!(fs::read(sources.join("changed.pdf")).unwrap(), b"diff");
    assert!(!profile.join("objects").join(&missing).exists());
    assert_eq!(session.files().len(), before.len() + 1);
    assert_eq!(
        fs::read_dir(profile.join("objects")).unwrap().count(),
        object_count + 1
    );
    let final_catalog = session.files().to_vec();
    drop(session);
    let reopened = Session::open(profile, false, false).await.unwrap();
    assert_eq!(reopened.files(), final_catalog.as_slice());
}

#[tokio::test]
async fn folder_checkpoint_precedes_content_and_only_durable_rows_survive_a_mid_batch_stop() {
    let tmp = tempfile::tempdir().unwrap();
    let profile = tmp.path().join("profile");
    crate::storage::session_dir(&profile).unwrap();
    let selected = tmp.path().join("fixture");
    fs::write(&selected, b"x").unwrap();
    let make = || {
        tree(
            "Drive",
            std::iter::once(LocalFolderEntry::Directory {
                components: vec!["sub".into()],
            })
            .chain((0..130).map(|i| {
                synthetic_file(selected.clone(), vec!["sub".into(), format!("{i:03}.bin")])
            }))
            .collect(),
        )
    };
    let p = resume_plan(&[], None, make(), 1, "-1007").unwrap();
    let (mut b, _) = p.stage_remote(&profile).await.unwrap();
    b.prepare(-1007).unwrap();
    let mut chunks = b.checkpoints().unwrap().into_iter();
    let mut durable = chunks
        .next()
        .unwrap()
        .send(async |_, _, _| panic!("folder sent a document"))
        .await
        .unwrap();
    assert_eq!(durable.len(), 2);
    assert!(durable.iter().all(|r| r.is_dir()));
    let mut id = 120;
    let first = chunks
        .next()
        .unwrap()
        .send(async |_, _, _| {
            id += 1;
            Ok(id)
        })
        .await
        .unwrap();
    assert_eq!(first.len(), 64);
    durable.extend(first);
    let mut attempts = 0;
    let stopped = chunks
        .next()
        .unwrap()
        .send(async |_, _, _| {
            attempts += 1;
            if attempts == 7 {
                return Err(LocalFolderImportError::Wait { seconds: 19 }.into());
            }
            id += 1;
            Ok(id)
        })
        .await;
    assert!(matches!(
        stopped
            .unwrap_err()
            .downcast_ref::<LocalFolderImportError>(),
        Some(LocalFolderImportError::Wait { seconds: 19 })
    ));
    assert_eq!(chunks.next().unwrap().file_count(), 2);
    assert!(chunks.next().is_none());
    let p = resume_plan(&durable, None, make(), 2, "-1007").unwrap();
    assert_eq!(p.report.reused_folders, 2);
    assert_eq!(p.checks.len(), 64);
    assert_eq!(p.report.files, 66);
}
