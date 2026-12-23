//! Integration of the real planner, file checkpoints, durable journal,
//! delivery state machine and catalog publication, against only local fakes.
use super::*;
use native_folder::{LocalFolderEntry, LocalFolderTree, SelectedSource};
use re_teledrive_catalog::IndexStore;
use std::fs::File;

const FILES: usize = 130;

struct IndexFixture {
    rows: Vec<cat::IndexMessage>,
    next: i64,
    reads: usize,
    posts: usize,
    anchors: usize,
    pins: Vec<i64>,
}

impl IndexFixture {
    fn empty() -> Self {
        // Message IDs are disjoint from the fake document IDs. This fake
        // exercises complete-index discovery and publication, not MTProto's
        // network pagination or a real channel history.
        let mut chunk = cat::IndexChunk::new(0, 1, Vec::new());
        chunk.saved_at = Some(1);
        chunk.chunk_msg_ids = Some(Vec::new());
        Self {
            rows: vec![cat::IndexMessage {
                msg_id: 10_000,
                edited_at: 1,
                chunk,
            }],
            next: 10_000,
            reads: 0,
            posts: 0,
            anchors: 0,
            pins: Vec::new(),
        }
    }
}

impl cat::IndexStore for IndexFixture {
    async fn read_index(&mut self) -> Result<Vec<cat::IndexMessage>, cat::CommitError> {
        self.reads += 1;
        Ok(self.rows.clone())
    }
    async fn post_index(&mut self, text: String) -> Result<i64, cat::CommitError> {
        let chunk = cat::decode_chunk_strict(&text)?;
        self.next += 1;
        self.posts += 1;
        self.anchors += usize::from(chunk.chunk_index == 0);
        self.rows.push(cat::IndexMessage {
            msg_id: self.next,
            edited_at: chunk.saved_at.unwrap_or(1),
            chunk,
        });
        Ok(self.next)
    }
    async fn pin_index(&mut self, id: i64) -> Result<(), cat::CommitError> {
        assert!(
            self.rows
                .iter()
                .any(|r| r.msg_id == id && r.chunk.chunk_index == 0)
        );
        self.pins.push(id);
        Ok(())
    }
}

fn selected_names(i: usize) -> Vec<String> {
    const EXT: [&str; 6] = ["jpg", "mp4", "mp3", "pdf", "zip", "dat"];
    vec![
        if i % 2 == 0 { "A".into() } else { "B".into() },
        format!("item-{i:03}.{}", EXT[i % EXT.len()]),
    ]
}
fn selected_bytes(i: usize) -> Vec<u8> {
    format!("fixture {i:03}").into_bytes()
}
fn select_all(sources: &Path) -> LocalFolderTree {
    let mut entries = vec![
        LocalFolderEntry::Directory {
            components: vec!["B".into()],
        },
        LocalFolderEntry::Directory {
            components: vec!["A".into()],
        },
    ];
    for i in (0..FILES).rev() {
        let path = sources.join(i.to_string());
        let meta = fs::metadata(&path).unwrap();
        entries.push(LocalFolderEntry::File {
            components: selected_names(i),
            expected_len: meta.len(),
            source: SelectedSource::new(meta, move || File::open(path)),
        });
    }
    LocalFolderTree {
        root: "Checkpoint".into(),
        entries,
    }
}

fn flatten(snapshot: &[cat::IndexMessage]) -> Vec<cat::TeleFile> {
    snapshot
        .iter()
        .flat_map(|r| r.chunk.files.iter().cloned())
        .collect()
}

async fn publish(
    indexes: &mut IndexFixture,
    base: &mut Vec<cat::IndexMessage>,
    state: &mut ContextState,
    added: Vec<cat::TeleFile>,
) {
    assert!(!added.is_empty());
    let mut next = flatten(base);
    next.extend(added.iter().cloned());
    let receipt = cat::commit_catalog(indexes, base, &next, 1).await.unwrap();
    assert!(receipt.published_new);
    state.committed(&added);
    *base = receipt.snapshot;
    assert_eq!(flatten(base), next);
}

#[tokio::test]
async fn checkpointed_130_file_upload_restart_never_resends_accepted_documents() {
    let (tmp, profile, _unused) = fixture(b"unused");
    let sources = tmp.path().join("sources");
    fs::create_dir(&sources).unwrap();
    for i in 0..FILES {
        fs::write(sources.join(i.to_string()), selected_bytes(i)).unwrap();
    }
    let channel = CHANNEL.to_string();
    let mut attempts = vec![Attempt::Accept; 70];
    attempts.push(Attempt::LostReply); // #71: seventh in second file checkpoint
    let net = FakeNetwork::with_attempts(&attempts);
    let mut indexes = IndexFixture::empty();
    let mut snapshot = cat::current_write_snapshot(&indexes.rows).unwrap();

    // Phase one: real planner, real grouping and real catalog commits.
    let mut state = open(&profile, HashMap::new(), false);
    let plan = native_folder::resume_plan(&[], None, select_all(&sources), 1, &channel).unwrap();
    let (mut batch, report) = plan.stage_remote(&profile).await.unwrap();
    assert_eq!(report.files, FILES);
    assert_eq!(report.folders, 3);
    batch.prepare(CHANNEL).unwrap();
    let mut checkpoints = batch.checkpoints().unwrap().into_iter();
    let dirs = checkpoints.next().unwrap();
    assert_eq!(dirs.file_count(), 0);
    assert_eq!(dirs.records.len(), 3);
    let (added, skip) = dirs
        .send_checked(native_folder::DOCUMENT_BYTES, async |r, p, part, d| {
            state.deliver_with(&net, r, p, part, d).await
        })
        .await
        .unwrap();
    assert_eq!(skip, 0);
    publish(&mut indexes, &mut snapshot, &mut state, added).await;

    let first = checkpoints.next().unwrap();
    assert_eq!(first.file_count(), 64);
    let (added, skip) = first
        .send_checked(native_folder::DOCUMENT_BYTES, async |r, p, part, d| {
            state.deliver_with(&net, r, p, part, d).await
        })
        .await
        .unwrap();
    assert_eq!(added.len(), 64);
    assert_eq!(skip, 0);
    publish(&mut indexes, &mut snapshot, &mut state, added).await;

    let second = checkpoints.next().unwrap();
    assert_eq!(second.file_count(), 64);
    let error = second
        .send_checked(native_folder::DOCUMENT_BYTES, async |r, p, part, d| {
            state.deliver_with(&net, r, p, part, d).await
        })
        .await
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<LocalFolderImportError>(),
        Some(&LocalFolderImportError::RemoteUnverified)
    );
    // The pending file was accepted remotely, yet none of this checkpoint
    // was published in this simulated stop *before* prefix settlement. Previously published rows remain the complete head.
    assert_eq!(
        flatten(&snapshot).iter().filter(|r| !r.is_dir()).count(),
        64
    );
    let (unknown_id, unknown_name) = {
        let log = net.log.lock().unwrap();
        assert_eq!(log.send.len(), 71);
        assert_eq!(log.documents.len(), 71);
        let id = *log.documents.keys().max().unwrap();
        (id, log.documents[&id].name.clone())
    };
    assert_eq!(indexes.anchors, 2);
    drop(checkpoints);
    drop(state);

    // Phase two: rebuild from authoritative catalog and reconstructed
    // unindexed document captions. The actual journal is reopened from disk.
    let discovered = indexes.read_index().await.unwrap();
    snapshot = cat::current_write_snapshot(&discovered).unwrap();
    let current = flatten(&snapshot);
    let referenced: HashSet<i32> = current
        .iter()
        .flat_map(|r| r.message_ids())
        .map(|id| i32::try_from(id).unwrap())
        .collect();
    let mut orphan_map = HashMap::<String, Vec<Orphan>>::new();
    {
        let log = net.log.lock().unwrap();
        for doc in log
            .documents
            .values()
            .filter(|d| !referenced.contains(&d.id))
        {
            let idx = (0..FILES)
                .find(|&i| selected_names(i)[1] == doc.name)
                .unwrap();
            let names = selected_names(idx);
            let parent = format!("/Checkpoint/{}", names[0]);
            let caption = format!("teledrive_file:{}", serde_json::json!({"folder":parent}));
            let message = StorageMessage {
                id: doc.id,
                date_unix: 1,
                text: caption,
                file: Some(re_teledrive_telegram::RemoteFile {
                    name: doc.name.clone(),
                    size: doc.bytes.len() as u64,
                    mime: None,
                }),
            };
            let (key, orphan) = candidate(&message).unwrap();
            assert!(orphan.exact_single);
            orphan_map.entry(key).or_default().push(orphan);
        }
    }
    assert_eq!(orphan_map.values().map(Vec::len).sum::<usize>(), 7);

    let mut state = open(&profile, orphan_map, true);
    state.referenced = referenced;
    let mut plan =
        native_folder::resume_plan(&current, None, select_all(&sources), 2, &channel).unwrap();
    assert_eq!(plan.checks.len(), 64);
    assert_eq!(plan.report.reused_folders, 3);
    for check in std::mem::take(&mut plan.checks) {
        let row = check.row.clone();
        let digest = check.local_hash().await.unwrap();
        assert!(
            state
                .compare_existing_with(&net, &row, digest)
                .await
                .unwrap()
        );
        plan.report.duplicates += 1;
    }
    assert_eq!(plan.report.duplicates, 64);
    let (mut batch, report) = plan.stage_remote(&profile).await.unwrap();
    assert_eq!(report.files, 66);
    batch.prepare(CHANNEL).unwrap();
    let mut skipped = 0;
    let mut resumed_rows = 0;
    for checkpoint in batch.checkpoints().unwrap() {
        let (added, unknown) = checkpoint
            .send_checked(native_folder::DOCUMENT_BYTES, async |r, p, part, d| {
                state.deliver_with(&net, r, p, part, d).await
            })
            .await
            .unwrap();
        skipped += unknown;
        resumed_rows += added.len();
        if !added.is_empty() {
            publish(&mut indexes, &mut snapshot, &mut state, added).await;
        }
    }
    assert_eq!(skipped, 1);
    assert_eq!(resumed_rows, 65);
    assert_eq!(state.recovered, 6);
    assert_eq!(state.conflicts, 0);

    let final_history = indexes.read_index().await.unwrap();
    let final_snapshot = cat::current_write_snapshot(&final_history).unwrap();
    assert!(cat::same_snapshot(&snapshot, &final_snapshot));
    let final_rows = flatten(&final_snapshot);
    let actual: HashSet<_> = final_rows
        .iter()
        .filter(|r| !r.is_dir())
        .map(cat::TeleFile::full_path)
        .collect();
    let expected: HashSet<_> = (0..FILES)
        .filter(|&i| selected_names(i)[1] != unknown_name)
        .map(|i| format!("/Checkpoint/{}", selected_names(i).join("/")))
        .collect();
    assert_eq!(actual, expected);
    assert_eq!(actual.len(), 129);
    assert_eq!(final_rows.iter().filter(|r| r.is_dir()).count(), 3);
    assert!(
        !final_rows
            .iter()
            .any(|r| r.message_ids().contains(&(unknown_id as u64)))
    );
    let log = net.log.lock().unwrap();
    assert_eq!(log.send.len(), 130);
    assert_eq!(log.documents.len(), 130);
    assert_eq!(
        log.send
            .iter()
            .map(|(n, _)| n)
            .collect::<HashSet<_>>()
            .len(),
        130
    );
    assert_eq!(log.verify.len(), 70);
    assert!(log.compare.is_empty());
    // Four successful catalog publications; read counts are observed from the
    // real commit API and include the two explicit discovery reads, not a
    // claim about actual Telegram history pagination or RPC traffic.
    assert_eq!(indexes.anchors, 4);
    assert_eq!(indexes.pins.len(), indexes.anchors);
    assert!(indexes.posts >= indexes.anchors);
    assert!(indexes.reads >= indexes.anchors * 3 + 2);
    println!(
        "checkpoint fixture: files={}, successful prior receipt recoveries={}, original ACK unresolved={}, retransmitted documents={}, send attempts={}, document identity checks={}, comparison downloads={}, actual fake index history reads={}, actual index posts={}, catalog publications={}",
        FILES,
        state.recovered,
        skipped,
        log.send.len() - log.documents.len(),
        log.send.len(),
        log.verify.len(),
        log.compare.len(),
        indexes.reads,
        indexes.posts,
        indexes.anchors
    );
}

// Public 0.3.0 showed the folder index but no payload rows on an early stop.
// Use the same prefix settlement operation as the host, not a counter-only fake.
#[tokio::test]
async fn interrupted_first_checkpoint_publishes_sixteen_without_resending_after_restart() {
    for (attempt, wait, uncertain) in [
        (Attempt::LostReply, false, true),
        (Attempt::Flood, true, false),
        (Attempt::NotSent, false, false),
    ] {
        let (tmp, profile, _) = fixture(b"unused");
        let sources = tmp.path().join("photos");
        fs::create_dir(&sources).unwrap();
        for i in 0..FILES {
            fs::write(sources.join(i.to_string()), selected_bytes(i)).unwrap();
        }
        let channel = CHANNEL.to_string();
        let mut attempts = vec![Attempt::Accept; 16];
        attempts.push(attempt);
        let net = FakeNetwork::with_attempts(&attempts);
        let mut indexes = IndexFixture::empty();
        let mut base = cat::current_write_snapshot(&indexes.rows).unwrap();
        let mut state = open(&profile, HashMap::new(), false);
        let plan =
            native_folder::resume_plan(&[], None, select_all(&sources), 1, &channel).unwrap();
        let (mut batch, _) = plan.stage_remote(&profile).await.unwrap();
        batch.prepare(CHANNEL).unwrap();
        let mut checkpoints = batch.checkpoints().unwrap().into_iter();
        let dirs = checkpoints
            .next()
            .unwrap()
            .send_prefix(native_folder::DOCUMENT_BYTES, async |_, _, _, _| {
                panic!("directory must not send a file")
            })
            .await;
        publish(&mut indexes, &mut base, &mut state, dirs.added).await;
        assert!(flatten(&base).iter().all(|row| row.is_dir()));

        let elapsed = std::cell::Cell::new(0u64);
        let delivered = checkpoints
            .next()
            .unwrap()
            .send_prefix(native_folder::DOCUMENT_BYTES, async |r, p, part, d| {
                // Synthetic clock: the seventeenth operation at around one minute.
                elapsed.set(elapsed.get() + 3500);
                state.deliver_with(&net, r, p, part, d).await
            })
            .await;
        assert_eq!(elapsed.get(), 59_500);
        assert_eq!(delivered.visited, 17);
        assert_eq!(delivered.added.len(), 16);
        let expected_stop = if wait {
            LocalFolderImportError::WaitElapsed { seconds: 7 }
        } else if uncertain {
            LocalFolderImportError::RemoteUnverified
        } else {
            LocalFolderImportError::TransferNotSent
        };
        let (committed, stop) = delivered
            .finish(
                async |seconds, n| {
                    assert!(wait);
                    assert_eq!((seconds, n), (7, 16));
                    elapsed.set(elapsed.get() + 1000 * seconds);
                },
                async |rows| {
                    assert_eq!(
                        elapsed.get(),
                        59_500 + if wait { 7000 } else { 0 },
                        "no catalog traffic during a server wait"
                    );
                    publish(&mut indexes, &mut base, &mut state, rows.to_vec()).await;
                    Ok(())
                },
            )
            .await;
        assert_eq!(stop, Some(expected_stop));
        assert_eq!(committed.len(), 16);
        assert_eq!(indexes.anchors, 2);
        assert_eq!(net.log.lock().unwrap().send.len(), 17);
        drop(state);
        drop(checkpoints);

        // New session from the real confirmed catalog + journal on disk.
        let current =
            flatten(&cat::current_write_snapshot(&indexes.read_index().await.unwrap()).unwrap());
        assert_eq!(current.iter().filter(|r| !r.is_dir()).count(), 16);
        let mut state = open(&profile, HashMap::new(), false);
        state.committed(&current);
        let mut plan =
            native_folder::resume_plan(&current, None, select_all(&sources), 2, &channel).unwrap();
        assert_eq!(plan.checks.len(), 16);
        for check in std::mem::take(&mut plan.checks) {
            let row = check.row.clone();
            assert!(
                state
                    .compare_existing_with(&net, &row, check.local_hash().await.unwrap())
                    .await
                    .unwrap()
            );
        }
        let (mut batch, _) = plan.stage_remote(&profile).await.unwrap();
        batch.prepare(CHANNEL).unwrap();
        let mut unresolved = 0;
        for group in batch.checkpoints().unwrap() {
            let sent = group
                .send_prefix(native_folder::DOCUMENT_BYTES, async |r, p, part, d| {
                    state.deliver_with(&net, r, p, part, d).await
                })
                .await;
            unresolved += sent.skipped;
            let (_, stop) = sent
                .finish(
                    async |_, _| panic!("unexpected second wait"),
                    async |rows| {
                        publish(&mut indexes, &mut base, &mut state, rows.to_vec()).await;
                        Ok(())
                    },
                )
                .await;
            assert!(stop.is_none());
        }
        let log = net.log.lock().unwrap();
        assert_eq!(unresolved, usize::from(uncertain));
        assert_eq!(log.documents.len(), FILES);
        assert_eq!(log.send.len(), FILES + usize::from(!uncertain));
        assert_eq!(
            flatten(&base).iter().filter(|r| !r.is_dir()).count(),
            FILES - usize::from(uncertain)
        );
        assert!(
            log.send[..16]
                .iter()
                .all(|(n, _)| log.send.iter().filter(|(x, _)| x == n).count() == 1)
        );
    }
}

#[tokio::test]
async fn prefix_index_deferred_for_long_wait_and_never_claimed_on_failed_publish() {
    for (reason, calls) in [
        (LocalFolderImportError::Wait { seconds: 5400 }, 0),
        (LocalFolderImportError::RemoteUnverified, 1),
    ] {
        let deliver = native_folder::CheckpointDelivery {
            added: vec![row("synthetic", 4)],
            skipped: 0,
            stop: Some(reason.clone()),
            visited: 2,
        };
        let mut attempts = 0;
        let (accepted, stopped) = deliver
            .finish(
                async |_, _| panic!("no short wait expected"),
                async |_| {
                    attempts += 1;
                    Err("synthetic catalog refused".into())
                },
            )
            .await;
        assert!(accepted.is_empty());
        assert_eq!(attempts, calls);
        assert_eq!(
            stopped,
            Some(LocalFolderImportError::PendingIndex {
                files: 1,
                reason: Box::new(reason),
                index_unverified: calls != 0
            })
        );
    }
    assert_eq!(wait_seconds(Duration::from_millis(1)), 1);
    assert_eq!(wait_seconds(Duration::from_millis(1100)), 2);
}

#[test]
fn diagnostics_keep_the_stage_but_never_the_private_source_or_remote_text() {
    let err = re_teledrive_telegram::Error::Io(std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        "synthetic private source name must never escape",
    ));
    let msg = transport_detail(&err, LocalFolderImportError::TransferNotSent).to_string();
    assert!(msg.contains("IO_TIMEOUT"));
    assert!(!msg.contains("private"));
    assert!(msg.contains("not sent"));
}

#[tokio::test]
async fn resilient_delivery_waits_out_flood_and_retries_transient_not_sent_to_complete_all_130_files()
{
    let (tmp, profile, _unused) = fixture(b"unused");
    let sources = tmp.path().join("sources");
    fs::create_dir(&sources).unwrap();
    for i in 0..FILES {
        fs::write(sources.join(i.to_string()), selected_bytes(i)).unwrap();
    }
    let channel = CHANNEL.to_string();
    let mut attempts = vec![Attempt::Accept; 10];
    attempts.push(Attempt::Flood);
    attempts.push(Attempt::Accept);
    attempts.push(Attempt::TransientIo);
    attempts.push(Attempt::Accept);
    attempts.extend(std::iter::repeat_n(Attempt::Accept, 60));
    attempts.push(Attempt::Flood);
    attempts.push(Attempt::TransientIo);
    attempts.push(Attempt::Accept);
    let net = FakeNetwork::with_attempts(&attempts);
    let mut indexes = IndexFixture::empty();
    let mut snapshot = cat::current_write_snapshot(&indexes.rows).unwrap();
    let mut state = open(&profile, HashMap::new(), false);
    let plan = native_folder::resume_plan(&[], None, select_all(&sources), 1, &channel).unwrap();
    let (mut batch, _) = plan.stage_remote(&profile).await.unwrap();
    batch.prepare(CHANNEL).unwrap();
    let mut pauses = Vec::new();
    for checkpoint in batch.checkpoints().unwrap() {
        let (added, skipped) = checkpoint
            .send_checked(native_folder::DOCUMENT_BYTES, async |r, p, part, d| {
                state
                    .deliver_with_retry(&net, r, p, part, d, async |pause| {
                        pauses.push(pause);
                    })
                    .await
            })
            .await
            .unwrap();
        assert_eq!(skipped, 0);
        if !added.is_empty() {
            publish(&mut indexes, &mut snapshot, &mut state, added).await;
        }
    }
    assert_eq!(
        pauses,
        vec![
            RetryPause::FloodWait { seconds: 7 },
            RetryPause::Transient {
                attempt: 1,
                max_attempts: MAX_TRANSIENT_RETRIES,
                seconds: TRANSIENT_BACKOFF_SECS[0],
            },
            RetryPause::FloodWait { seconds: 7 },
            RetryPause::Transient {
                attempt: 1,
                max_attempts: MAX_TRANSIENT_RETRIES,
                seconds: TRANSIENT_BACKOFF_SECS[0],
            },
        ]
    );
    let log = net.log.lock().unwrap();
    assert_eq!(log.documents.len(), FILES);
    assert_eq!(log.send.len(), FILES + 4);
    assert_eq!(
        flatten(&snapshot).iter().filter(|r| !r.is_dir()).count(),
        FILES
    );
}

#[tokio::test]
async fn resilient_delivery_never_retries_uncertain_permanent_not_sent_or_long_flood() {
    // Uncertain send (lost reply) must never be retried and must keep pending intent.
    {
        let (_tmp, profile, source) = fixture(b"lost");
        let row = row("lost.bin", 4);
        let hash = digest(b"lost");
        let p = part(0, 1, 0, 4);
        let net = FakeNetwork::with_attempts(&[Attempt::LostReply]);
        let mut state = open(&profile, HashMap::new(), false);
        let mut pauses = Vec::new();
        let err = state
            .deliver_with_retry(&net, &row, &source, p, hash, async |pause| {
                pauses.push(pause);
            })
            .await
            .unwrap_err();
        assert_eq!(
            err.downcast_ref::<LocalFolderImportError>(),
            Some(&LocalFolderImportError::RemoteUnverified)
        );
        assert!(pauses.is_empty());
        assert_eq!(net.log.lock().unwrap().send.len(), 1);
        let key = UploadKey::new(ACCOUNT, CHANNEL, &row.full_path(), 4, hash).unwrap();
        assert!(state.journal.lookup(&key).unwrap().pending.is_some());
    }

    // Permanent (non-transient) NotSent error must stop after 1 attempt with zero pauses.
    {
        let (_tmp, profile, source) = fixture(b"perm");
        let row = row("perm.bin", 4);
        let hash = digest(b"perm");
        let p = part(0, 1, 0, 4);
        let net = FakeNetwork::with_attempts(&[Attempt::NotSent]);
        let mut state = open(&profile, HashMap::new(), false);
        let mut pauses = Vec::new();
        let err = state
            .deliver_with_retry(&net, &row, &source, p, hash, async |pause| {
                pauses.push(pause);
            })
            .await
            .unwrap_err();
        assert_eq!(
            err.downcast_ref::<LocalFolderImportError>(),
            Some(&LocalFolderImportError::TransferNotSent)
        );
        assert!(pauses.is_empty());
        assert_eq!(net.log.lock().unwrap().send.len(), 1);
    }

    // FloodWait above MAX_AUTO_WAIT_SECS must stop immediately without waiting.
    {
        let (_tmp, profile, source) = fixture(b"wait");
        let row = row("wait.bin", 4);
        let hash = digest(b"wait");
        let p = part(0, 1, 0, 4);
        let net = FakeNetwork::with_attempts(&[Attempt::LongFlood]);
        let mut state = open(&profile, HashMap::new(), false);
        let mut pauses = Vec::new();
        let err = state
            .deliver_with_retry(&net, &row, &source, p, hash, async |pause| {
                pauses.push(pause);
            })
            .await
            .unwrap_err();
        assert_eq!(
            err.downcast_ref::<LocalFolderImportError>(),
            Some(&LocalFolderImportError::Wait { seconds: 301 })
        );
        assert!(pauses.is_empty());
        assert_eq!(net.log.lock().unwrap().send.len(), 1);
    }
}
