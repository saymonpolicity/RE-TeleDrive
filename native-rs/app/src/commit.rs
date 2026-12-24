//! Opt-in, journal-compatible copy-on-write on ONE explicitly selected private channel.
use super::{
    E,
    native_session::{NativeWriteIssue, NativeWriteLevel},
};
use re_teledrive_catalog::{
    CommitError, IndexMessage, IndexStore, TeleFile, commit_catalog, current_write_snapshot,
    decode_chunk, decode_chunk_strict, select_snapshot,
};
use re_teledrive_telegram::{StorageChannel, StorageMessage, Telegram};
use std::collections::{BTreeMap, BTreeSet};
pub(crate) struct Backend<'a> {
    pub(crate) tg: &'a Telegram,
    pub(crate) channel: &'a StorageChannel,
}
fn failure(e: impl std::fmt::Display) -> CommitError {
    CommitError::Transport(e.to_string())
}
const INDEX_SEARCH_QUERY: &str = "teledrive_index";
const MAX_CANDIDATE_MANIFESTS: usize = 3;
const MAX_SATELLITE_FETCH: usize = 10_000;
const FAST_SEARCH_PAGES: usize = 10;
const FALLBACK_HISTORY_PAGES: usize = 20;

pub(crate) fn looks_like_index(m: &StorageMessage) -> bool {
    let text = m.text.trim();
    text.starts_with("teledrive_index")
        || (text.starts_with('{') && text.contains("\"teledrive_index\""))
}
fn candidate(m: StorageMessage) -> Result<Option<IndexMessage>, CommitError> {
    if !looks_like_index(&m) {
        return Ok(None);
    }
    let chunk = decode_chunk_strict(m.text.trim())?;
    Ok(Some(IndexMessage {
        msg_id: i64::from(m.id),
        edited_at: u64::try_from(m.date_unix).unwrap_or(0) * 1000,
        chunk,
    }))
}
pub(crate) struct DiscoveredIndex {
    pub(crate) messages: BTreeMap<i64, StorageMessage>,
    pub(crate) history_complete: bool,
    pub(crate) search_complete: bool,
}
pub(crate) trait IndexFetch {
    async fn pins(&self, limit: usize) -> Result<Vec<StorageMessage>, CommitError>;
    async fn history(
        &self,
        before: Option<i32>,
        limit: usize,
    ) -> Result<Vec<StorageMessage>, CommitError>;
    async fn search_index(
        &self,
        before: Option<i32>,
        limit: usize,
    ) -> Result<Vec<StorageMessage>, CommitError>;
    async fn messages(&self, ids: &[i32]) -> Result<Vec<StorageMessage>, CommitError>;
}
struct TelegramFetch<'a> {
    tg: &'a Telegram,
    channel: &'a StorageChannel,
}
impl IndexFetch for TelegramFetch<'_> {
    async fn pins(&self, limit: usize) -> Result<Vec<StorageMessage>, CommitError> {
        self.tg.pins(self.channel, limit).await.map_err(failure)
    }
    async fn history(
        &self,
        before: Option<i32>,
        limit: usize,
    ) -> Result<Vec<StorageMessage>, CommitError> {
        self.tg
            .history(self.channel, before, limit)
            .await
            .map_err(failure)
    }
    async fn search_index(
        &self,
        before: Option<i32>,
        limit: usize,
    ) -> Result<Vec<StorageMessage>, CommitError> {
        self.tg
            .search_text(self.channel, INDEX_SEARCH_QUERY, before, limit)
            .await
            .map_err(failure)
    }
    async fn messages(&self, ids: &[i32]) -> Result<Vec<StorageMessage>, CommitError> {
        self.tg.messages(self.channel, ids).await.map_err(failure)
    }
}
fn insert_index_messages(out: &mut BTreeMap<i64, StorageMessage>, page: Vec<StorageMessage>) {
    for m in page {
        if looks_like_index(&m) {
            out.insert(i64::from(m.id), m);
        }
    }
}
fn tolerant_rows(messages: &BTreeMap<i64, StorageMessage>) -> Vec<IndexMessage> {
    messages
        .values()
        .filter_map(|m| {
            let chunk = decode_chunk(m.text.trim()).ok()?;
            Some(IndexMessage {
                msg_id: i64::from(m.id),
                edited_at: u64::try_from(m.date_unix).ok()?.saturating_mul(1000),
                chunk,
            })
        })
        .collect()
}
fn has_manifest_anchor(rows: &[IndexMessage]) -> bool {
    rows.iter()
        .any(|r| r.chunk.chunk_index == 0 && r.chunk.chunk_msg_ids.is_some())
}
fn missing_candidate_satellites(
    messages: &BTreeMap<i64, StorageMessage>,
) -> Result<Vec<i32>, CommitError> {
    let mut manifests = Vec::new();
    for (&msg_id, m) in messages {
        if let Ok(chunk) = decode_chunk(m.text.trim())
            && chunk.valid_manifest()
            && let Some(saved_at) = chunk.saved_at.filter(|n| *n > 0)
            && let Some(ids) = chunk.chunk_msg_ids
        {
            manifests.push(((saved_at, msg_id), ids));
        }
    }
    manifests.sort_by(|a, b| b.0.cmp(&a.0));
    let missing: BTreeSet<i64> = manifests
        .into_iter()
        .take(MAX_CANDIDATE_MANIFESTS)
        .flat_map(|(_, ids)| ids)
        .filter(|id| !messages.contains_key(id))
        .collect();
    if missing.len() > MAX_SATELLITE_FETCH {
        return Err(CommitError::Invalid(
            "catalog exceeds native preview safety limit",
        ));
    }
    missing
        .into_iter()
        .map(|id| i32::try_from(id).map_err(failure))
        .collect()
}
async fn fetch_satellites<F: IndexFetch>(
    fetch: &F,
    messages: &mut BTreeMap<i64, StorageMessage>,
) -> Result<(), CommitError> {
    let missing = missing_candidate_satellites(messages)?;
    if !missing.is_empty() {
        insert_index_messages(messages, fetch.messages(&missing).await?);
    }
    Ok(())
}
pub(crate) async fn discover_index_messages_with<F: IndexFetch>(
    fetch: &F,
) -> Result<DiscoveredIndex, CommitError> {
    let mut messages = BTreeMap::new();
    let pins = fetch.pins(100).await?;
    insert_index_messages(&mut messages, pins);
    let recent = fetch.history(None, 100).await?;
    let mut history_complete = recent.len() < 100;
    let mut recent_cursor = recent.last().map(|m| m.id);
    insert_index_messages(&mut messages, recent);

    let mut search_complete = history_complete;
    let mut search_cursor = None;
    let mut search_pages = 0usize;
    if !history_complete {
        let page = fetch.search_index(None, 100).await?;
        search_pages += 1;
        search_complete = page.len() < 100;
        search_cursor = page.last().map(|m| m.id);
        insert_index_messages(&mut messages, page);
    }

    fetch_satellites(fetch, &mut messages).await?;

    let rows = tolerant_rows(&messages);
    let snap = select_snapshot(&rows);
    let have_complete_manifest = snap
        .as_ref()
        .is_some_and(|s| s.iter().any(|r| r.chunk.valid_manifest()));
    let need_more_search =
        !have_complete_manifest && !(snap.is_some() && has_manifest_anchor(&rows));
    if need_more_search && !search_complete {
        while !search_complete && search_pages < FAST_SEARCH_PAGES {
            let Some(prev) = search_cursor else {
                break;
            };
            let page = fetch.search_index(Some(prev), 100).await?;
            search_pages += 1;
            if page.is_empty() {
                search_complete = true;
                break;
            }
            let Some(end) = page.last().map(|m| m.id) else {
                break;
            };
            if end >= prev {
                return Err(CommitError::Invalid("history cursor did not advance"));
            }
            search_cursor = Some(end);
            let len = page.len();
            insert_index_messages(&mut messages, page);
            if len < 100 {
                search_complete = true;
                break;
            }
        }
        fetch_satellites(fetch, &mut messages).await?;
    }

    if messages.is_empty() && !history_complete {
        for _ in 0..FALLBACK_HISTORY_PAGES {
            let page = fetch.history(recent_cursor, 100).await?;
            if page.is_empty() {
                history_complete = true;
                break;
            }
            let Some(end) = page.last().map(|m| m.id) else {
                break;
            };
            if recent_cursor.is_some_and(|p| end >= p) {
                return Err(CommitError::Invalid("history cursor did not advance"));
            }
            recent_cursor = Some(end);
            let len = page.len();
            insert_index_messages(&mut messages, page);
            if len < 100 {
                history_complete = true;
                break;
            }
        }
        if !messages.is_empty() {
            fetch_satellites(fetch, &mut messages).await?;
        }
    }

    Ok(DiscoveredIndex {
        messages,
        history_complete,
        search_complete,
    })
}
pub(crate) async fn discover_index_messages(
    tg: &Telegram,
    channel: &StorageChannel,
) -> Result<DiscoveredIndex, CommitError> {
    discover_index_messages_with(&TelegramFetch { tg, channel }).await
}
pub(crate) fn parse_strict_index_messages(
    messages: &BTreeMap<i64, StorageMessage>,
) -> Result<Vec<IndexMessage>, CommitError> {
    let mut rows = Vec::with_capacity(messages.len());
    for m in messages.values() {
        if let Some(r) = candidate(m.clone())? {
            rows.push(r);
        }
    }
    Ok(rows)
}
pub(crate) fn native_snapshot_from_messages(
    messages: &BTreeMap<i64, StorageMessage>,
) -> Result<(Vec<IndexMessage>, NativeWriteLevel), NativeWriteIssue> {
    let rows = parse_strict_index_messages(messages).map_err(classify_catalog_error)?;
    native_snapshot(&rows)
}
const HISTORY_PAGES: usize = 100;
pub(crate) fn history_has_room(used: usize, planned: usize) -> bool {
    used.checked_add(planned)
        .is_some_and(|n| n < HISTORY_PAGES * 100)
}
impl Backend<'_> {
    pub(crate) async fn history(
        &self,
        mut observe: impl FnMut(&StorageMessage) + Send,
    ) -> Result<Vec<IndexMessage>, CommitError> {
        let mut items = BTreeMap::new();
        let mut before = None;
        let mut finished = false;
        for _ in 0..HISTORY_PAGES {
            let page = self
                .tg
                .history(self.channel, before, 100)
                .await
                .map_err(failure)?;
            if page.is_empty() {
                finished = true;
                break;
            }
            let Some(end) = page.last().map(|m| m.id) else {
                break;
            };
            if before.is_some_and(|p| end >= p) {
                return Err(CommitError::Invalid("history cursor did not advance"));
            }
            before = Some(end);
            let count = page.len();
            for m in page {
                observe(&m);
                if let Some(r) = candidate(m)? {
                    items.insert(r.msg_id, r);
                }
            }
            if count < 100 {
                finished = true;
                break;
            }
        }
        if !finished {
            return Err(CommitError::Invalid(
                "complete history unavailable; writes disabled",
            ));
        }
        let sats: BTreeSet<_> = items
            .values()
            .flat_map(|r| r.chunk.chunk_msg_ids.iter().flatten().copied())
            .filter(|id| !items.contains_key(id))
            .collect();
        let sat_ids: Vec<i32> = sats
            .into_iter()
            .map(|id| i32::try_from(id).map_err(failure))
            .collect::<Result<_, _>>()?;
        if !sat_ids.is_empty() {
            for m in self
                .tg
                .messages(self.channel, &sat_ids)
                .await
                .map_err(failure)?
            {
                if let Some(r) = candidate(m)? {
                    items.insert(r.msg_id, r);
                }
            }
        }
        Ok(items.into_values().collect())
    }
}
impl IndexStore for Backend<'_> {
    async fn read_index(&mut self) -> Result<Vec<IndexMessage>, CommitError> {
        let discovered = discover_index_messages(self.tg, self.channel).await?;
        parse_strict_index_messages(&discovered.messages)
    }
    async fn post_index(&mut self, text: String) -> Result<i64, CommitError> {
        self.tg
            .publish_text(self.channel, &text)
            .await
            .map(i64::from)
            .map_err(failure)
    }
    async fn pin_index(&mut self, id: i64) -> Result<(), CommitError> {
        self.tg
            .pin(self.channel, i32::try_from(id).map_err(failure)?)
            .await
            .map_err(failure)
    }
}
pub async fn load(t: &Telegram) -> Result<(StorageChannel, Vec<IndexMessage>), E> {
    let id = std::env::var("TELEDRIVE_CHANNEL_ID")
        .map_err(|_| "writable mode requires an explicit existing owned channel ID")?
        .parse::<i64>()?;
    let c = t
        .find_storage(Some(id))
        .await?
        .filter(|c| c.id == id && c.is_creator() && c.is_private_broadcast())
        .ok_or("not the owner of the selected private channel")?;
    let mut b = Backend { tg: t, channel: &c };
    let data = b.read_index().await?;
    let snap = select_snapshot(&data).ok_or("no complete writable index")?;
    if !snap.iter().all(|r| r.chunk.version <= 3) {
        return Err("unsupported catalog version".into());
    }
    Ok((c, snap))
}
/// Exact lookup only. Unlike automatic read-only discovery, never rank or
/// examine an alternate storage channel when the chosen ID is missing.
pub(crate) async fn owned_native_channel(
    t: &Telegram,
    id: i64,
) -> Result<StorageChannel, NativeWriteIssue> {
    match t.select_channel(&id.to_string()).await {
        Ok(c) if c.id == id && c.is_creator() && c.is_private_broadcast() => Ok(c),
        Ok(_) | Err(re_teledrive_telegram::Error::Invalid(_)) => {
            Err(NativeWriteIssue::OwnershipRequired)
        }
        Err(_) => Err(NativeWriteIssue::VerificationUnavailable),
    }
}

fn classify_catalog_error(error: CommitError) -> NativeWriteIssue {
    match error {
        CommitError::Transport(_) => NativeWriteIssue::CatalogReadFailed,
        CommitError::Conflict
        | CommitError::NoCompleteSnapshot
        | CommitError::Invalid(
            "complete history unavailable; writes disabled" | "history cursor did not advance",
        ) => NativeWriteIssue::CatalogIncomplete,
        _ => NativeWriteIssue::CatalogUnsupported,
    }
}

fn native_snapshot(
    data: &[IndexMessage],
) -> Result<(Vec<IndexMessage>, NativeWriteLevel), NativeWriteIssue> {
    if data.is_empty() {
        // No index messages from this read is not proof of a brand-new
        // channel: older data messages may still be present. Never publish.
        return Err(NativeWriteIssue::CatalogMissing);
    }
    let snap = current_write_snapshot(data).map_err(classify_catalog_error)?;
    let protected = snap.iter().any(|r| {
        r.chunk.e2ee.is_some()
            || r.chunk
                .files
                .iter()
                .any(|f| f.0.get("enc").is_some_and(|value| !value.is_null()))
    });
    let level = if !protected {
        NativeWriteLevel::Full
    } else if snap
        .first()
        .and_then(|r| r.chunk.e2ee.as_ref())
        .and_then(|v| v.get("encryptNewUploads"))
        .and_then(serde_json::Value::as_bool)
        == Some(false)
    {
        NativeWriteLevel::AppendOnly
    } else {
        NativeWriteLevel::FoldersOnly
    };
    Ok((snap, level))
}

/// Read and validate an existing owned catalog, never post/pin/initialize.
pub(crate) async fn load_native_owned(
    t: &Telegram,
    id: i64,
) -> Result<(StorageChannel, Vec<IndexMessage>, NativeWriteLevel), NativeWriteIssue> {
    let c = owned_native_channel(t, id).await?;
    let (snapshot, level) = inspect_native_catalog(&mut Backend { tg: t, channel: &c }).await?;
    Ok((c, snapshot, level))
}

async fn inspect_native_catalog<S: IndexStore>(
    store: &mut S,
) -> Result<(Vec<IndexMessage>, NativeWriteLevel), NativeWriteIssue> {
    let data = store.read_index().await.map_err(classify_catalog_error)?;
    native_snapshot(&data)
}

/// Extra write boundary for a vault-bearing or encrypted-file catalog:
/// an exact append of one ordinary upstream directory record is the only
/// admissible delta. No row, file envelope, or unknown field is rewritten.
pub(crate) fn is_native_folder_append(
    base: &[IndexMessage],
    next: &[TeleFile],
    channel_id: i64,
) -> bool {
    let mut allowed = base.iter().flat_map(|m| m.chunk.files.iter());
    let Some((folder, existing)) = next.split_last() else {
        return false;
    };
    if !existing.iter().eq(allowed.by_ref())
        || !folder.is_dir()
        || folder.text("channelId") != channel_id.to_string()
        || folder.0.get("enc").is_some_and(|v| !v.is_null())
        || folder.number("size") != 0
        || folder.number("messageId") != 0
    {
        return false;
    }
    // The ordinary create-folder path builds exactly this record. Anything
    // with extra payload metadata or an implicit namespace is rejected.
    let expected = re_teledrive_catalog::folder_record(
        folder.folder_path(),
        folder.name(),
        &channel_id.to_string(),
        folder.number("uploadedAt"),
    );
    *folder == expected && !existing.iter().any(|row| row.id() == folder.id())
}

pub async fn save(
    t: &Telegram,
    c: &StorageChannel,
    base: &[IndexMessage],
    files: &[TeleFile],
) -> Result<Vec<IndexMessage>, E> {
    let mut b = Backend { tg: t, channel: c };
    let r = commit_catalog(&mut b, base, files, crate::host::timestamp()).await?;
    if matches!(r.pin_state, re_teledrive_catalog::PinState::Failed(_)) {
        eprintln!(
            "Catalog was published and verified, but could not be pinned. Check channel permissions."
        );
    }
    Ok(r.snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;
    use re_teledrive_catalog::IndexChunk;

    #[tokio::test]
    async fn enabling_access_can_inspect_the_catalog_without_posting_or_pinning() {
        struct ReadOnlyWitness(usize);
        impl IndexStore for ReadOnlyWitness {
            async fn read_index(&mut self) -> Result<Vec<IndexMessage>, CommitError> {
                self.0 += 1;
                Ok(vec![IndexMessage {
                    msg_id: 1,
                    edited_at: 1,
                    chunk: IndexChunk::new(0, 1, Vec::new()),
                }])
            }
            async fn post_index(&mut self, _: String) -> Result<i64, CommitError> {
                panic!("enabling writes must never post an index")
            }
            async fn pin_index(&mut self, _: i64) -> Result<(), CommitError> {
                panic!("enabling writes must never pin an index")
            }
        }
        let mut read = ReadOnlyWitness(0);
        assert_eq!(inspect_native_catalog(&mut read).await.unwrap().0.len(), 1);
        assert_eq!(read.0, 1);
    }

    fn fixture(chunk: IndexChunk, msg_id: i64) -> IndexMessage {
        IndexMessage {
            msg_id,
            edited_at: msg_id as u64,
            chunk,
        }
    }

    #[test]
    fn no_index_incomplete_newer_or_invalid_protection_are_not_an_empty_drive() {
        assert!(matches!(
            native_snapshot(&[]),
            Err(NativeWriteIssue::CatalogMissing)
        ));
        let good = IndexChunk::new(0, 1, Vec::new());
        let broken = IndexChunk::new(0, 2, Vec::new());
        assert_eq!(
            native_snapshot(&[fixture(good.clone(), 1)]).unwrap().1,
            NativeWriteLevel::Full
        );
        assert!(matches!(
            native_snapshot(&[fixture(good.clone(), 1), fixture(broken, 2)]),
            Err(NativeWriteIssue::CatalogIncomplete)
        ));
        let mut unsupported = good.clone();
        unsupported.version = 9;
        assert!(matches!(
            native_snapshot(&[fixture(unsupported, 3)]),
            Err(NativeWriteIssue::CatalogUnsupported)
        ));
        let mut malformed = good;
        malformed.e2ee = Some(serde_json::json!({"synthetic": true}));
        assert!(matches!(
            native_snapshot(&[fixture(malformed, 4)]),
            Err(NativeWriteIssue::CatalogUnsupported)
        ));
        assert_eq!(
            classify_catalog_error(CommitError::Transport("made-up".into())),
            NativeWriteIssue::CatalogReadFailed
        );
    }

    #[test]
    fn vault_with_new_encryption_disabled_allows_uploads_but_not_edits() {
        const CHANNEL: i64 = -1_234_567_890_123;
        let protected_file: TeleFile = serde_json::from_value(serde_json::json!({
            "id":"fixture", "name":"unchanged.txt", "folderPath":"/", "channelId":CHANNEL.to_string(),
            "size":6, "messageId":77, "uploadedAt":12, "mime":"text/plain",
            "enc":{"v":1, "s":"fixture-envelope", "plainSize":2, "futureFixture":1},
            "customFixture":true
        })).unwrap();
        let mut chunk = IndexChunk::new(0, 1, vec![protected_file.clone()]);
        // An opaque, entirely invented serialized shape. No key material is
        // decoded, generated, authenticated, replaced or used in this test.
        let vault = serde_json::json!({
            "v":1,"vaultId":"fixture","saltB64":"fixture","canaryIvB64":"fixture",
            "canaryCtB64":"fixture","encryptNewUploads":false,"futureFixture":"unchanged"
        });
        chunk.e2ee = Some(vault.clone());
        chunk.extra.insert("futureHeader".into(), 1.into());
        let (base, level) = native_snapshot(&[fixture(chunk.clone(), 1)]).unwrap();
        assert_eq!(level, NativeWriteLevel::AppendOnly);
        assert!(level.allows("create_folder"));
        assert!(level.allows("upload"));
        for action in [
            "load_file",
            "rename",
            "archive",
            "trash",
            "restore",
            "delete",
            "move",
            "star",
        ] {
            assert!(!level.allows(action), "{action} changed scope");
        }
        for flag in [Some(true), None] {
            let object = chunk.e2ee.as_mut().unwrap().as_object_mut().unwrap();
            object.remove("encryptNewUploads");
            if let Some(value) = flag {
                object.insert("encryptNewUploads".into(), value.into());
            }
            let limited = native_snapshot(&[fixture(chunk.clone(), 1)]).unwrap().1;
            assert_eq!(limited, NativeWriteLevel::FoldersOnly);
            assert!(!limited.allows("upload"));
        }
        chunk.e2ee = None;
        assert_eq!(
            native_snapshot(&[fixture(chunk, 1)]).unwrap().1,
            NativeWriteLevel::FoldersOnly
        );

        let folder =
            re_teledrive_catalog::folder_record("/", "Synthetic folder", &CHANNEL.to_string(), 22);
        let rows = vec![protected_file.clone(), folder.clone()];
        assert!(is_native_folder_append(&base, &rows, CHANNEL));
        assert!(!is_native_folder_append(&base, &rows, CHANNEL + 1));
        assert!(!is_native_folder_append(&base, &[folder.clone()], CHANNEL));
        assert!(!is_native_folder_append(
            &base,
            &[protected_file.clone(), protected_file.clone()],
            CHANNEL
        ));
        let mut touched = rows.clone();
        touched[0].set("name", "not the same");
        assert!(!is_native_folder_append(&base, &touched, CHANNEL));
        let mut envelope_changed = rows.clone();
        envelope_changed[0].0.remove("enc");
        assert!(!is_native_folder_append(&base, &envelope_changed, CHANNEL));
        let mut non_folder_metadata = rows.clone();
        non_folder_metadata[1].set("extra", true);
        assert!(!is_native_folder_append(
            &base,
            &non_folder_metadata,
            CHANNEL
        ));

        let mut rows = rows;
        let mut upload = crate::native_session::native_folder::file_record(
            "/Synthetic folder",
            "new.txt",
            "new-file",
            32,
            25,
        );
        upload.0.remove("nativeBlob");
        upload.set("channelId", CHANNEL.to_string());
        upload.set("messageId", 78);
        rows.push(upload);
        // Generic folder edits cannot smuggle in an upload. The upload path
        // appends staged records to the exact snapshot and preserves the vault.
        assert!(!is_native_folder_append(&base, &rows, CHANNEL));
        let plan = re_teledrive_catalog::prepare_commit(&base, &rows, 40).unwrap();
        assert_eq!(plan.chunks[0].e2ee, Some(vault));
        assert_eq!(plan.chunks[0].extra, base[0].chunk.extra);
        assert_eq!(
            plan.chunks
                .into_iter()
                .flat_map(|c| c.files)
                .collect::<Vec<_>>(),
            rows
        );
    }

    #[tokio::test]
    async fn actual_cow_commit_publishes_only_the_folder_delta_and_pins_after_verification() {
        struct MockStore {
            rows: Vec<IndexMessage>,
            posted: u32,
            pinned: bool,
        }
        impl IndexStore for MockStore {
            async fn read_index(&mut self) -> Result<Vec<IndexMessage>, CommitError> {
                Ok(self.rows.clone())
            }
            async fn post_index(&mut self, text: String) -> Result<i64, CommitError> {
                self.posted += 1;
                let id = self.posted as i64 + 1;
                self.rows.push(fixture(decode_chunk_strict(&text)?, id));
                Ok(id)
            }
            async fn pin_index(&mut self, id: i64) -> Result<(), CommitError> {
                assert_eq!(self.rows.last().unwrap().msg_id, id);
                self.pinned = true;
                Ok(())
            }
        }
        const CHANNEL: i64 = -1_234_567_890_123;
        let legacy = re_teledrive_catalog::folder_record("/", "Existing", &CHANNEL.to_string(), 5);
        let mut chunk = IndexChunk::new(0, 1, vec![legacy.clone()]);
        chunk.e2ee = Some(serde_json::json!({
            "v":1, "vaultId":"synthetic", "saltB64":"synthetic", "canaryIvB64":"synthetic",
            "canaryCtB64":"synthetic", "encryptNewUploads":true
        }));
        let original = fixture(chunk, 1);
        let (base, level) = native_snapshot(&[original.clone()]).unwrap();
        assert_eq!(level, NativeWriteLevel::FoldersOnly);
        let mut next = vec![legacy];
        re_teledrive_catalog::create_folder(
            &mut next,
            "/Existing",
            "Subfolder",
            &CHANNEL.to_string(),
            25,
        )
        .unwrap();
        assert!(is_native_folder_append(&base, &next, CHANNEL));

        let mut concurrent = MockStore {
            rows: vec![original.clone(), fixture(IndexChunk::new(0, 2, vec![]), 2)],
            posted: 0,
            pinned: false,
        };
        assert!(
            commit_catalog(&mut concurrent, &base, &next, 44)
                .await
                .is_err()
        );
        assert_eq!(concurrent.posted, 0);
        assert!(!concurrent.pinned);

        let mut store = MockStore {
            rows: vec![original.clone()],
            posted: 0,
            pinned: false,
        };
        let receipt = commit_catalog(&mut store, &base, &next, 44).await.unwrap();
        assert_eq!(store.posted, 1);
        assert!(store.pinned);
        assert_eq!(store.rows[0].chunk, original.chunk);
        assert_eq!(receipt.snapshot[0].chunk.e2ee, original.chunk.e2ee);
        assert_eq!(receipt.snapshot[0].chunk.files, next);
    }

    #[test]
    fn strict_catalog_inspection_never_normalizes_existing_user_rows() {
        let mut file = re_teledrive_catalog::folder_record("/", "Fixture", "42", 7);
        file.set("folderPath", "/unsafe//legacy/");
        let text = re_teledrive_catalog::encode_chunk(&IndexChunk::new(0, 1, vec![file])).unwrap();
        assert!(re_teledrive_catalog::decode_chunk(&text).is_ok());
        assert!(decode_chunk_strict(&text).is_err());
    }

    fn msg(id: i32, text: String) -> StorageMessage {
        StorageMessage {
            id,
            date_unix: 1_700_000_000 + i64::from(id),
            text,
            file: None,
        }
    }

    fn file_msg(id: i32) -> StorageMessage {
        msg(id, format!("teledrive_file:file_{id}"))
    }

    fn manifest_msg(id: i32, saved_at: u64, sat_ids: Vec<i64>, files: Vec<TeleFile>) -> StorageMessage {
        let mut chunk = IndexChunk::new(0, sat_ids.len() + 1, files);
        chunk.saved_at = Some(saved_at);
        chunk.chunk_msg_ids = Some(sat_ids);
        msg(id, re_teledrive_catalog::encode_chunk(&chunk).unwrap())
    }

    fn sat_msg(
        id: i32,
        chunk_index: usize,
        total_chunks: usize,
        saved_at: u64,
        files: Vec<TeleFile>,
    ) -> StorageMessage {
        let mut chunk = IndexChunk::new(chunk_index, total_chunks, files);
        chunk.saved_at = Some(saved_at);
        msg(id, re_teledrive_catalog::encode_chunk(&chunk).unwrap())
    }

    fn legacy_msg(
        id: i32,
        chunk_index: usize,
        total_chunks: usize,
        files: Vec<TeleFile>,
    ) -> StorageMessage {
        let mut chunk = IndexChunk::new(chunk_index, total_chunks, files);
        chunk.version = 1;
        msg(id, re_teledrive_catalog::encode_chunk(&chunk).unwrap())
    }

    fn sample_folder(name: &str) -> TeleFile {
        re_teledrive_catalog::folder_record("/", name, "-1001234567890", 10)
    }

    struct MockFetch {
        pinned: Vec<StorageMessage>,
        all_history: Vec<StorageMessage>, // descending by id
        search_results: Vec<StorageMessage>, // descending by id
        by_id: BTreeMap<i32, StorageMessage>,
        pins_calls: std::cell::Cell<usize>,
        history_calls: std::cell::Cell<usize>,
        search_calls: std::cell::Cell<usize>,
        messages_calls: std::cell::Cell<usize>,
        requested_batches: std::cell::RefCell<Vec<Vec<i32>>>,
    }
    impl MockFetch {
        fn new(
            pinned: Vec<StorageMessage>,
            all_history: Vec<StorageMessage>,
            search_results: Vec<StorageMessage>,
            by_id: Vec<StorageMessage>,
        ) -> Self {
            let by_id = by_id.into_iter().map(|m| (m.id, m)).collect();
            Self {
                pinned,
                all_history,
                search_results,
                by_id,
                pins_calls: std::cell::Cell::new(0),
                history_calls: std::cell::Cell::new(0),
                search_calls: std::cell::Cell::new(0),
                messages_calls: std::cell::Cell::new(0),
                requested_batches: std::cell::RefCell::new(Vec::new()),
            }
        }
    }
    impl IndexFetch for MockFetch {
        async fn pins(&self, limit: usize) -> Result<Vec<StorageMessage>, CommitError> {
            self.pins_calls.set(self.pins_calls.get() + 1);
            Ok(self.pinned.iter().take(limit).cloned().collect())
        }
        async fn history(
            &self,
            before: Option<i32>,
            limit: usize,
        ) -> Result<Vec<StorageMessage>, CommitError> {
            self.history_calls.set(self.history_calls.get() + 1);
            Ok(self
                .all_history
                .iter()
                .filter(|m| before.is_none_or(|b| m.id < b))
                .take(limit)
                .cloned()
                .collect())
        }
        async fn search_index(
            &self,
            before: Option<i32>,
            limit: usize,
        ) -> Result<Vec<StorageMessage>, CommitError> {
            self.search_calls.set(self.search_calls.get() + 1);
            Ok(self
                .search_results
                .iter()
                .filter(|m| before.is_none_or(|b| m.id < b))
                .take(limit)
                .cloned()
                .collect())
        }
        async fn messages(&self, ids: &[i32]) -> Result<Vec<StorageMessage>, CommitError> {
            self.messages_calls.set(self.messages_calls.get() + 1);
            self.requested_batches.borrow_mut().push(ids.to_vec());
            Ok(ids
                .iter()
                .filter_map(|id| self.by_id.get(id).cloned())
                .collect())
        }
    }

    #[tokio::test]
    async fn fast_index_discovery_skips_full_history_on_large_channel() {
        let mut all_history = Vec::with_capacity(5000);
        for id in (1..=5000).rev() {
            all_history.push(file_msg(id));
        }
        let sat1 = sat_msg(4900, 1, 3, 2000, vec![sample_folder("Sat1")]);
        let sat2 = sat_msg(4901, 2, 3, 2000, vec![sample_folder("Sat2")]);
        let latest = manifest_msg(4902, 2000, vec![4900, 4901], vec![sample_folder("Root")]);
        let mut search_results = vec![latest.clone()];
        let mut by_id = vec![sat1.clone(), sat2.clone()];
        for i in 1..=25i32 {
            let saved_at = 1000 + i as u64;
            let s_id = 100 + i * 2;
            let m_id = s_id + 1;
            let s = sat_msg(s_id, 1, 2, saved_at, vec![sample_folder(&format!("OldS{i}"))]);
            let m = manifest_msg(
                m_id,
                saved_at,
                vec![i64::from(s_id)],
                vec![sample_folder(&format!("OldM{i}"))],
            );
            search_results.push(m);
            by_id.push(s);
        }
        let mock = MockFetch::new(vec![latest.clone()], all_history, search_results, by_id);
        let discovered = discover_index_messages_with(&mock).await.unwrap();
        assert_eq!(mock.pins_calls.get(), 1);
        assert_eq!(mock.history_calls.get(), 1);
        assert_eq!(mock.search_calls.get(), 1);
        assert!(mock.messages_calls.get() <= 1);
        let requested = mock.requested_batches.borrow();
        assert_eq!(requested.len(), 1);
        // Only the top 3 manifests' missing satellites are fetched (latest + 2 newest old).
        assert_eq!(requested[0].len(), 4);

        let (snap, level) = native_snapshot_from_messages(&discovered.messages).unwrap();
        assert_eq!(level, NativeWriteLevel::Full);
        assert_eq!(snap.len(), 3);
        assert_eq!(snap[0].msg_id, 4902);
        assert_eq!(snap[1].msg_id, 4900);
        assert_eq!(snap[2].msg_id, 4901);
    }

    #[tokio::test]
    async fn fast_index_discovery_sees_recent_commit_despite_search_lag() {
        let old_sat = sat_msg(50, 1, 2, 1000, vec![sample_folder("OldSat")]);
        let old_manifest = manifest_msg(51, 1000, vec![50], vec![sample_folder("OldRoot")]);
        let new_sat = sat_msg(250, 1, 2, 2000, vec![sample_folder("NewSat")]);
        let new_manifest = manifest_msg(251, 2000, vec![250], vec![sample_folder("NewRoot")]);
        let mut all_history = Vec::new();
        for id in (100..=260).rev() {
            if id == 251 {
                all_history.push(new_manifest.clone());
            } else if id == 250 {
                all_history.push(new_sat.clone());
            } else {
                all_history.push(file_msg(id));
            }
        }
        let mock = MockFetch::new(
            vec![old_manifest.clone()],
            all_history,
            vec![old_manifest],
            vec![old_sat],
        );
        let discovered = discover_index_messages_with(&mock).await.unwrap();
        let (snap, level) = native_snapshot_from_messages(&discovered.messages).unwrap();
        assert_eq!(level, NativeWriteLevel::Full);
        assert_eq!(snap.len(), 2);
        assert_eq!(snap[0].msg_id, 251);
        assert_eq!(snap[1].msg_id, 250);
    }

    #[tokio::test]
    async fn fast_index_discovery_blocks_write_on_unpinned_incomplete_newer_manifest_while_allowing_readonly()
     {
        let old_sat = sat_msg(50, 1, 2, 1000, vec![sample_folder("OldSat")]);
        let old_manifest = manifest_msg(51, 1000, vec![50], vec![sample_folder("OldRoot")]);
        // Newer unpinned manifest points to missing satellite 999.
        let newer_incomplete = manifest_msg(200, 2000, vec![999], vec![sample_folder("NewRoot")]);
        let all_history: Vec<_> = (100..=250).rev().map(file_msg).collect();
        let mock = MockFetch::new(
            vec![old_manifest.clone()],
            all_history,
            vec![newer_incomplete, old_manifest],
            vec![old_sat],
        );
        let discovered = discover_index_messages_with(&mock).await.unwrap();
        assert!(matches!(
            native_snapshot_from_messages(&discovered.messages),
            Err(NativeWriteIssue::CatalogIncomplete)
        ));
        let files = crate::remote::select_catalog_from_discovered(&discovered).unwrap();
        assert_eq!(files.len(), 2);
        assert!(files.iter().any(|f| f.name() == "OldRoot"));
        assert!(files.iter().any(|f| f.name() == "OldSat"));
    }

    #[tokio::test]
    async fn fast_index_discovery_skips_search_on_small_channel() {
        let sat = sat_msg(2, 1, 2, 1500, vec![sample_folder("Sat")]);
        let manifest = manifest_msg(3, 1500, vec![2], vec![sample_folder("Root")]);
        let all_history = vec![manifest, sat, file_msg(1)];
        let mock = MockFetch::new(vec![], all_history, vec![], vec![]);
        let discovered = discover_index_messages_with(&mock).await.unwrap();
        assert_eq!(mock.search_calls.get(), 0);
        assert_eq!(mock.history_calls.get(), 1);
        assert!(discovered.history_complete);
        let (snap, _) = native_snapshot_from_messages(&discovered.messages).unwrap();
        assert_eq!(snap[0].msg_id, 3);
    }

    #[tokio::test]
    async fn fast_index_discovery_falls_back_to_history_when_search_misses_legacy_index() {
        let legacy = legacy_msg(80, 0, 1, vec![sample_folder("LegacyRoot")]);
        let all_history: Vec<_> = (1..=200)
            .rev()
            .map(|id| {
                if id == 80 {
                    legacy.clone()
                } else {
                    file_msg(id)
                }
            })
            .collect();
        let mock = MockFetch::new(vec![], all_history, vec![], vec![]);
        let discovered = discover_index_messages_with(&mock).await.unwrap();
        assert_eq!(mock.search_calls.get(), 1);
        assert_eq!(mock.history_calls.get(), 3);
        assert!(discovered.history_complete);
        let files = crate::remote::select_catalog_from_discovered(&discovered).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].name(), "LegacyRoot");
    }
}
