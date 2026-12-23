//! Remote delivery state-machine tests. The only transport is a local fake;
//! no Telegram credentials, network requests, or live channel operations.
use super::*;
use re_teledrive_telegram::{Error as TelegramError, OrdinaryDocumentId};
use std::{collections::VecDeque, fs, path::PathBuf, sync::Mutex, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const ACCOUNT: i64 = 123;
const CHANNEL: i64 = -100456;

#[derive(Clone)]
struct FakeDocument {
    id: i32,
    document_id: i64,
    name: String,
    bytes: Vec<u8>,
    protected: bool,
}

#[derive(Clone, Copy)]
enum Attempt {
    Accept,
    Flood,
    LongFlood,
    TransientIo,
    LostReply,
    NotSent,
}

#[derive(Default)]
struct NetworkLog {
    documents: HashMap<i32, FakeDocument>,
    send: Vec<(String, Vec<u8>)>,
    verify: Vec<i32>,
    verify_batch_calls: usize,
    verify_batch_outcomes: VecDeque<Attempt>,
    compare: Vec<i32>,
    outcomes: VecDeque<Attempt>,
    read_wait: bool,
}

#[derive(Default)]
struct FakeNetwork {
    log: Mutex<NetworkLog>,
}

impl FakeNetwork {
    fn with_attempts(outcomes: &[Attempt]) -> Self {
        let net = Self::default();
        net.log
            .lock()
            .unwrap()
            .outcomes
            .extend(outcomes.iter().copied());
        net
    }

    fn existing(&self, id: i32, name: &str, bytes: &[u8], protected: bool) {
        self.log.lock().unwrap().documents.insert(
            id,
            FakeDocument {
                id,
                document_id: i64::from(id) + 1000,
                name: name.into(),
                bytes: bytes.to_vec(),
                protected,
            },
        );
    }

    fn eligible(
        log: &NetworkLog,
        account: i64,
        id: i32,
        name: &str,
        size: u64,
    ) -> Result<FakeDocument, E> {
        if log.read_wait {
            return Err(LocalFolderImportError::Wait { seconds: 17 }.into());
        }
        let doc = log.documents.get(&id).ok_or("fake document missing")?;
        if account != ACCOUNT || doc.name != name || doc.bytes.len() as u64 != size || doc.protected
        {
            return Err("fake document unavailable or not eligible".into());
        }
        Ok(doc.clone())
    }

    fn proof(doc: &FakeDocument) -> OrdinaryDocumentId {
        OrdinaryDocumentId {
            message_id: doc.id,
            document_id: doc.document_id,
            size: doc.bytes.len() as u64,
        }
    }
}

impl Documents for FakeNetwork {
    async fn verify(
        &self,
        account: i64,
        id: i32,
        name: &str,
        size: u64,
        _caption: Option<&str>,
    ) -> Result<OrdinaryDocumentId, E> {
        let mut log = self.log.lock().unwrap();
        log.verify.push(id);
        Ok(Self::proof(&Self::eligible(&log, account, id, name, size)?))
    }

    async fn verify_batch(
        &self,
        account: i64,
        items: &[re_teledrive_telegram::DocumentVerifyRequest<'_>],
    ) -> Result<Vec<Result<OrdinaryDocumentId, E>>, E> {
        let mut log = self.log.lock().unwrap();
        log.verify_batch_calls += 1;
        if let Some(Attempt::TransientIo) = log.verify_batch_outcomes.pop_front() {
            return Err(TelegramError::Io(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "synthetic batch reset",
            ))
            .into());
        }
        if log.read_wait {
            return Err(LocalFolderImportError::Wait { seconds: 17 }.into());
        }
        Ok(items
            .iter()
            .map(|item| {
                Self::eligible(
                    &log,
                    account,
                    item.message_id,
                    item.expected_name.unwrap_or(""),
                    item.expected_size,
                )
                .map(|doc| Self::proof(&doc))
            })
            .collect())
    }

    async fn compare(
        &self,
        account: i64,
        id: i32,
        name: &str,
        size: u64,
        _caption: Option<&str>,
        out: &mut HashSink,
    ) -> Result<OrdinaryDocumentId, E> {
        let doc = {
            let mut log = self.log.lock().unwrap();
            log.compare.push(id);
            Self::eligible(&log, account, id, name, size)?
        };
        out.write_all(&doc.bytes).await?;
        Ok(Self::proof(&doc))
    }

    async fn send(
        &self,
        mut reader: tokio::io::Take<tokio::fs::File>,
        size: u64,
        name: &str,
        _mime: &str,
        _caption: &str,
    ) -> Result<OrdinaryDocumentId, UploadAttemptError> {
        let mut bytes = Vec::new();
        reader
            .read_to_end(&mut bytes)
            .await
            .map_err(|e| UploadAttemptError::NotSent(TelegramError::Io(e)))?;
        assert_eq!(bytes.len() as u64, size);
        let mut log = self.log.lock().unwrap();
        log.send.push((name.into(), bytes.clone()));
        let outcome = log.outcomes.pop_front().unwrap_or(Attempt::Accept);
        if matches!(outcome, Attempt::NotSent) {
            return Err(UploadAttemptError::NotSent(TelegramError::Invalid(
                "synthetic unsent",
            )));
        }
        if matches!(outcome, Attempt::TransientIo) {
            return Err(UploadAttemptError::NotSent(TelegramError::Io(
                std::io::Error::new(std::io::ErrorKind::ConnectionReset, "synthetic reset"),
            )));
        }
        if matches!(outcome, Attempt::Flood) {
            return Err(UploadAttemptError::FloodWait(Duration::from_secs(7)));
        }
        if matches!(outcome, Attempt::LongFlood) {
            return Err(UploadAttemptError::FloodWait(Duration::from_secs(301)));
        }
        let id = log.documents.keys().copied().max().unwrap_or(100) + 1;
        let doc = FakeDocument {
            id,
            document_id: i64::from(id) + 1000,
            name: name.into(),
            bytes,
            protected: false,
        };
        let proof = Self::proof(&doc);
        log.documents.insert(id, doc);
        if matches!(outcome, Attempt::LostReply) {
            return Err(UploadAttemptError::Uncertain(TelegramError::Invalid(
                "synthetic lost reply",
            )));
        }
        Ok(proof)
    }
}

fn row(name: &str, size: u64) -> cat::TeleFile {
    native_folder::file_record("/Folder", name, "synthetic-row-id", size, 1)
}

fn part(index: u64, count: u64, offset: u64, size: u64) -> native_folder::Part {
    native_folder::Part {
        index,
        count,
        offset,
        size,
    }
}

fn digest(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn fixture(bytes: &[u8]) -> (tempfile::TempDir, PathBuf, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let profile = tmp.path().join("profile");
    crate::storage::session_dir(&profile).unwrap();
    let source = tmp.path().join("fixture");
    fs::write(&source, bytes).unwrap();
    (tmp, profile, source)
}

fn open(
    profile: &Path,
    orphans: HashMap<String, Vec<Orphan>>,
    legacy_allowed: bool,
) -> ContextState {
    ContextState {
        account: ACCOUNT,
        channel: CHANNEL,
        journal: Journal::open(profile).unwrap(),
        orphans,
        referenced: HashSet::new(),
        legacy_allowed,
        recovered: 0,
        conflicts: 0,
    }
}

fn orphan(row: &cat::TeleFile, id: i32, name: &str, size: u64, exact_single: bool) -> Orphan {
    Orphan {
        id,
        name: name.into(),
        size,
        exact_path: row.full_path(),
        exact_single,
    }
}

fn orphans(row: &cat::TeleFile, items: Vec<Orphan>) -> HashMap<String, Vec<Orphan>> {
    HashMap::from([(native_folder::portable_path_key(&row.full_path()), items)])
}

#[tokio::test]
async fn definite_flood_wait_retries_only_unsent_part_after_verified_restart() {
    let bytes = b"abcdefgh";
    let (_tmp, profile, source) = fixture(bytes);
    let row = row("video.mp4", 8);
    let hash = digest(bytes);
    let first = part(0, 2, 0, 4);
    let second = part(1, 2, 4, 4);
    let net = FakeNetwork::with_attempts(&[Attempt::Accept, Attempt::Flood, Attempt::Accept]);
    let initial = {
        let mut state = open(&profile, HashMap::new(), false);
        let msg = state
            .deliver_with(&net, &row, &source, first, hash)
            .await
            .unwrap()
            .unwrap();
        let err = state
            .deliver_with(&net, &row, &source, second, hash)
            .await
            .unwrap_err();
        assert_eq!(
            err.downcast_ref::<LocalFolderImportError>(),
            Some(&LocalFolderImportError::Wait { seconds: 7 })
        );
        let key = UploadKey::new(ACCOUNT, CHANNEL, &row.full_path(), 8, hash).unwrap();
        let receipt = state.journal.lookup(&key).unwrap();
        assert_eq!(receipt.parts.len(), 1);
        assert!(receipt.pending.is_none());
        msg
    };

    let mut state = open(
        &profile,
        orphans(
            &row,
            vec![orphan(&row, initial, "video.mp4.part001", 4, false)],
        ),
        false,
    );
    assert_eq!(
        state
            .deliver_with(&net, &row, &source, first, hash)
            .await
            .unwrap(),
        Some(initial)
    );
    // No second attempt of the first part was transmitted.
    {
        let log = net.log.lock().unwrap();
        assert_eq!(log.send.len(), 2);
        assert_eq!(log.verify, vec![initial]);
    }
    let last = state
        .deliver_with(&net, &row, &source, second, hash)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(initial, last);
    let key = UploadKey::new(ACCOUNT, CHANNEL, &row.full_path(), 8, hash).unwrap();
    assert!(state.journal.lookup(&key).unwrap().is_complete());
    let log = net.log.lock().unwrap();
    assert_eq!(
        log.send,
        vec![
            ("video.mp4.part001".into(), b"abcd".to_vec()),
            ("video.mp4.part002".into(), b"efgh".to_vec()),
            ("video.mp4.part002".into(), b"efgh".to_vec()),
        ]
    );
    assert!(log.compare.is_empty());
    assert_eq!(log.documents.len(), 2);
}

#[tokio::test]
async fn unknown_last_ack_remains_pending_and_is_never_resent_after_restart() {
    let (_tmp, profile, source) = fixture(b"abcdefgh");
    let hash = digest(b"abcdefgh");
    let row = row("photo.bin", 8);
    let first = part(0, 2, 0, 4);
    let second = part(1, 2, 4, 4);
    let net = FakeNetwork::with_attempts(&[Attempt::Accept, Attempt::LostReply]);
    let initial = {
        let mut s = open(&profile, HashMap::new(), true);
        let first_id = s
            .deliver_with(&net, &row, &source, first, hash)
            .await
            .unwrap()
            .unwrap();
        let err = s
            .deliver_with(&net, &row, &source, second, hash)
            .await
            .unwrap_err();
        assert_eq!(
            err.downcast_ref::<LocalFolderImportError>(),
            Some(&LocalFolderImportError::RemoteUnverified)
        );
        first_id
    };
    let uncertain = initial + 1;
    let mut s = open(
        &profile,
        orphans(
            &row,
            vec![
                orphan(&row, initial, "photo.bin.part001", 4, false),
                orphan(&row, uncertain, "photo.bin.part002", 4, false),
            ],
        ),
        true,
    );
    assert_eq!(
        s.deliver_with(&net, &row, &source, first, hash)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        s.deliver_with(&net, &row, &source, second, hash)
            .await
            .unwrap(),
        None
    );
    let receipt_key = UploadKey::new(ACCOUNT, CHANNEL, &row.full_path(), 8, hash).unwrap();
    let record = s.journal.lookup(&receipt_key).unwrap();
    assert_eq!(record.parts.len(), 1);
    assert!(record.pending.is_some());
    assert!(!record.is_complete());
    let log = net.log.lock().unwrap();
    assert_eq!(log.send.len(), 2);
    assert_eq!(log.documents.len(), 2); // the fake server accepted the unknown send
    assert!(log.compare.is_empty());
}

#[tokio::test]
async fn legacy_ordinary_single_document_is_attached_only_by_verified_content() {
    let bytes = b"same bytes";
    let (_tmp, profile, source) = fixture(bytes);
    let hash = digest(bytes);
    let row = row("image.jpg", bytes.len() as u64);
    let single = part(0, 1, 0, bytes.len() as u64);
    let net = FakeNetwork::default();
    net.existing(11, "image.jpg", bytes, false);
    {
        let mut s = open(
            &profile,
            orphans(&row, vec![orphan(&row, 11, "image.jpg", single.size, true)]),
            true,
        );
        assert_eq!(
            s.deliver_with(&net, &row, &source, single, hash)
                .await
                .unwrap(),
            Some(11)
        );
        assert_eq!(s.recovered, 1);
        let key = UploadKey::new(ACCOUNT, CHANNEL, &row.full_path(), single.size, hash).unwrap();
        let receipt = s.journal.lookup(&key).unwrap();
        assert!(receipt.is_complete());
        assert_eq!(receipt.parts[0].document_id, 1011);
    }
    let mut s = open(
        &profile,
        orphans(&row, vec![orphan(&row, 11, "image.jpg", single.size, true)]),
        true,
    );
    assert_eq!(
        s.deliver_with(&net, &row, &source, single, hash)
            .await
            .unwrap(),
        Some(11)
    );
    let log = net.log.lock().unwrap();
    assert_eq!(log.compare, vec![11]);
    assert_eq!(log.verify, vec![11]);
    assert!(log.send.is_empty());
}

#[tokio::test]
async fn conflicting_or_protected_ambiguous_and_legacy_vault_orphans_are_not_sent_or_linked() {
    let bytes = b"same";
    let (_tmp, profile, source) = fixture(bytes);
    let hash = digest(bytes);
    let single = part(0, 1, 0, 4);
    let row = row("report.pdf", 4);
    let net = FakeNetwork::default();
    net.existing(21, "report.pdf", b"diff", false);
    net.existing(22, "report.pdf", bytes, true);
    net.existing(23, "report.pdf", bytes, false);
    net.existing(24, "report.pdf", bytes, false);

    let cases = [
        (
            vec![orphan(&row, 21, "report.pdf", 4, true)],
            true,
            1,
            1usize,
        ),
        (vec![orphan(&row, 22, "report.pdf", 4, true)], true, 0, 2),
        (
            vec![
                orphan(&row, 23, "report.pdf", 4, true),
                orphan(&row, 24, "report.pdf", 4, true),
            ],
            true,
            0,
            2,
        ),
        (vec![orphan(&row, 23, "report.pdf", 4, true)], false, 0, 2),
        (vec![orphan(&row, 23, "report.pdf", 4, false)], true, 0, 2),
    ];
    for (items, allowed, conflicts, compares) in cases {
        let mut s = open(&profile, orphans(&row, items), allowed);
        assert_eq!(
            s.deliver_with(&net, &row, &source, single, hash)
                .await
                .unwrap(),
            None
        );
        assert_eq!(s.conflicts, conflicts);
        assert_eq!(s.recovered, 0);
        let key = UploadKey::new(ACCOUNT, CHANNEL, &row.full_path(), 4, hash).unwrap();
        assert!(s.journal.lookup(&key).is_none());
        let log = net.log.lock().unwrap();
        assert_eq!(log.compare.len(), compares);
        assert!(log.send.is_empty());
        assert!(log.verify.is_empty());
    }
}

#[tokio::test]
async fn receipt_document_identity_change_prevents_reusing_or_resending_it() {
    let bytes = b"x";
    let (_tmp, profile, source) = fixture(bytes);
    let row = row("one.txt", 1);
    let hash = digest(bytes);
    let p = part(0, 1, 0, 1);
    let net = FakeNetwork::default();
    let id = {
        let mut s = open(&profile, HashMap::new(), false);
        s.deliver_with(&net, &row, &source, p, hash)
            .await
            .unwrap()
            .unwrap()
    };
    net.log
        .lock()
        .unwrap()
        .documents
        .get_mut(&id)
        .unwrap()
        .document_id += 1;
    let mut s = open(
        &profile,
        orphans(&row, vec![orphan(&row, id, "one.txt", 1, true)]),
        true,
    );
    assert_eq!(
        s.deliver_with(&net, &row, &source, p, hash).await.unwrap(),
        None
    );
    let log = net.log.lock().unwrap();
    assert_eq!(log.send.len(), 1);
    assert_eq!(log.verify, vec![id]);
    assert!(log.compare.is_empty());
}

#[tokio::test]
async fn incomplete_legacy_caption_never_causes_recovery_or_resend() {
    let (_dir, profile, source) = fixture(b"42");
    let net = FakeNetwork::default();
    let parent = (0..6)
        .map(|_| format!("/{}", "x".repeat(245)))
        .collect::<String>();
    let mut file = native_folder::file_record(&parent, "s.bin", "x", 2, 1);
    file.set("messageId", 110);
    let p = part(0, 1, 0, 2);
    let (name, text) = p.wire_labels(&file);
    let wire = caption_key(&text, &name).unwrap();
    assert_ne!(wire, native_folder::portable_path_key(&file.full_path()));
    let m = StorageMessage {
        id: 110,
        date_unix: 0,
        text,
        file: Some(re_teledrive_telegram::RemoteFile {
            name: name.clone(),
            mime: None,
            size: 2,
        }),
    };
    let (k, o) = candidate(&m).unwrap();
    assert_eq!(k, wire);
    assert!(!o.exact_single);
    let mut s = open(&profile, HashMap::from([(k, vec![o])]), true);
    assert_eq!(s.new_document_budget(&file), 0);
    assert!(
        s.deliver_with(&net, &file, &source, p, digest(b"42"))
            .await
            .unwrap()
            .is_none()
    );
    assert!(net.log.lock().unwrap().send.is_empty());
}
#[tokio::test]
async fn proof_reads_preserve_server_wait_and_verified_receipt() {
    let bytes = b"1234";
    let (_dir, profile, source) = fixture(bytes);
    let net = FakeNetwork::default();
    let mut file = row("x.bin", 4);
    file.set("messageId", 113);
    let p = part(0, 1, 0, 4);
    let orphans = orphans(&file, vec![orphan(&file, 7, "x.bin", 4, true)]);
    net.existing(7, "x.bin", bytes, false);
    let mut s = open(&profile, orphans, true);
    assert_eq!(s.new_document_budget(&file), 0);
    assert!(crate::commit::history_has_room(
        8500,
        2107 * s.new_document_budget(&file) + 4
    ));
    net.log.lock().unwrap().read_wait = true;
    let e = s
        .deliver_with(&net, &file, &source, p, digest(bytes))
        .await
        .unwrap_err();
    assert!(matches!(
        e.downcast_ref::<LocalFolderImportError>(),
        Some(LocalFolderImportError::Wait { seconds: 17 })
    ));
    net.log.lock().unwrap().read_wait = false;
    assert_eq!(
        s.deliver_with(&net, &file, &source, p, digest(bytes))
            .await
            .unwrap(),
        Some(7)
    );
    net.log.lock().unwrap().read_wait = true;
    let e = s
        .deliver_with(&net, &file, &source, p, digest(bytes))
        .await
        .unwrap_err();
    assert!(matches!(
        e.downcast_ref::<LocalFolderImportError>(),
        Some(LocalFolderImportError::Wait { seconds: 17 })
    ));
    assert!(net.log.lock().unwrap().send.is_empty());
}

#[tokio::test]
async fn batched_duplicate_verification_chunks_rpcs_isolates_tampered_and_falls_back() {
    let tmp = tempfile::tempdir().unwrap();
    let profile = tmp.path().join("profile");
    crate::storage::session_dir(&profile).unwrap();
    let net = FakeNetwork::default();
    net.log
        .lock()
        .unwrap()
        .verify_batch_outcomes
        .push_back(Attempt::TransientIo);

    let mut hashed = Vec::new();
    {
        let mut s = open(&profile, HashMap::new(), false);
        for i in 0..120usize {
            let name = format!("f{i:03}.bin");
            let payload = format!("payload-{i:03}");
            let bytes = payload.as_bytes();
            let src = tmp.path().join(&name);
            fs::write(&src, bytes).unwrap();
            let mut r = row(&name, bytes.len() as u64);
            r.set("id", format!("id-{i:03}"));
            let h = digest(bytes);
            let p = part(0, 1, 0, bytes.len() as u64);
            let msg_id = s.deliver_with(&net, &r, &src, p, h).await.unwrap().unwrap();
            r.set("messageId", msg_id);
            if i == 7 {
                // Tamper with one document's remote identity.
                net.log
                    .lock()
                    .unwrap()
                    .documents
                    .get_mut(&msg_id)
                    .unwrap()
                    .document_id += 99;
            }
            hashed.push((r, Ok(h)));
        }
    }

    // Add one un-receipted existing file that must fall back to full download compare.
    let fb_bytes = b"fallback-content";
    let fb_id = 900;
    net.existing(fb_id, "fallback.bin", fb_bytes, false);
    let mut fb_row = row("fallback.bin", fb_bytes.len() as u64);
    fb_row.set("id", "id-fallback");
    fb_row.set("messageId", fb_id);
    hashed.push((fb_row, Ok(digest(fb_bytes))));

    let s = open(&profile, HashMap::new(), false);
    let mut pauses = 0usize;
    let mut on_pause = async |pause: RetryPause, _checked: usize| {
        assert!(matches!(pause, RetryPause::Transient { .. }));
        pauses += 1;
    };
    let summary = s
        .verify_hashed_batch(&net, hashed, 0, 121, &mut on_pause)
        .await
        .unwrap();

    assert_eq!(summary.duplicates, 120); // 119 trusted + 1 fallback
    assert_eq!(summary.batched, 119);
    assert_eq!(summary.downloaded, 1);
    assert_eq!(summary.unverified, 1); // tampered item #7 isolated
    assert_eq!(summary.conflicts, 0);
    assert_eq!(pauses, 1);

    let log = net.log.lock().unwrap();
    // 1 transient failure + 1 retry for first chunk (100 items) + 1 call for remaining 20 items = 3 calls.
    assert_eq!(log.verify_batch_calls, 3);
    assert_eq!(log.compare, vec![fb_id]);
}

#[test]
fn global_stop_and_uncertain_classifiers_unwrap_transport_details() {
    let wrapped_wait: E = LocalFolderImportError::TransportDetail {
        diagnostic: "FLOOD_WAIT",
        reason: Box::new(LocalFolderImportError::Wait { seconds: 42 }),
    }
    .into();
    let wrapped_receipt: E = LocalFolderImportError::TransportDetail {
        diagnostic: "IO",
        reason: Box::new(LocalFolderImportError::ReceiptUnavailable),
    }
    .into();
    let wrapped_uncertain: E = LocalFolderImportError::TransportDetail {
        diagnostic: "RPC_TIMEOUT",
        reason: Box::new(LocalFolderImportError::RemoteUnverified),
    }
    .into();
    let wrapped_not_sent: E = LocalFolderImportError::TransportDetail {
        diagnostic: "RESET",
        reason: Box::new(LocalFolderImportError::TransferNotSent),
    }
    .into();

    assert!(is_global_upload_stop(&wrapped_wait));
    assert!(is_global_upload_stop(&wrapped_receipt));
    assert!(!is_global_upload_stop(&wrapped_uncertain));
    assert!(!is_global_upload_stop(&wrapped_not_sent));

    let direct_uncertain: E = LocalFolderImportError::RemoteUnverified.into();
    assert!(is_uncertain_upload_error(&wrapped_uncertain));
    assert!(is_uncertain_upload_error(&direct_uncertain));
    assert!(!is_uncertain_upload_error(&wrapped_wait));
    assert!(!is_uncertain_upload_error(&wrapped_not_sent));
}

#[tokio::test]
async fn uncertain_file_abandoned_allows_next_file_in_same_context_to_upload() {
    let (_tmp, profile, source1) = fixture(b"first-bytes");
    let source2 = _tmp.path().join("fixture2");
    fs::write(&source2, b"second-bytes").unwrap();
    let row1 = row("first.bin", 11);
    let mut row2 = row("second.bin", 12);
    row2.set("id", "synthetic-row-id-2");
    let hash1 = digest(b"first-bytes");
    let hash2 = digest(b"second-bytes");
    let net = FakeNetwork::with_attempts(&[Attempt::LostReply, Attempt::Accept]);
    let mut s = open(&profile, HashMap::new(), false);

    let err = s
        .deliver_with(&net, &row1, &source1, part(0, 1, 0, 11), hash1)
        .await
        .unwrap_err();
    assert!(is_uncertain_upload_error(&err));
    s.abandon_uncertain(&row1, hash1);

    // Uncertain file stays skipped on re-delivery in the same context.
    assert_eq!(
        s.deliver_with(&net, &row1, &source1, part(0, 1, 0, 11), hash1)
            .await
            .unwrap(),
        None
    );

    // Next unrelated file uploads and acknowledges cleanly without ReceiptUnavailable.
    let sent = s
        .deliver_with(&net, &row2, &source2, part(0, 1, 0, 12), hash2)
        .await
        .unwrap()
        .unwrap();
    assert!(sent > 0);
    let key1 = UploadKey::new(ACCOUNT, CHANNEL, &row1.full_path(), 11, hash1).unwrap();
    let key2 = UploadKey::new(ACCOUNT, CHANNEL, &row2.full_path(), 12, hash2).unwrap();
    assert!(s.journal.lookup(&key1).unwrap().pending.is_some());
    assert!(s.journal.lookup(&key2).unwrap().is_complete());
    assert_eq!(net.log.lock().unwrap().send.len(), 2);
}

#[path = "checkpoint_flow.rs"]
mod checkpoint_flow;
