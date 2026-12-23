//! Verification of candidates is scoped to this selected destination and profile.
//! Catalog names, byte lengths and remote-provided hashes are *not* proof of equality.
use super::{App, E, native_folder};
use sha2::{Digest, Sha256};
use std::{
    io,
    pin::Pin,
    task::{Context, Poll},
};
use tokio::io::AsyncWrite;

#[derive(Default)]
struct HashSink {
    state: Sha256,
    count: u64,
}
impl AsyncWrite for HashSink {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.count = self
            .count
            .checked_add(bytes.len() as u64)
            .ok_or(io::ErrorKind::InvalidData)?;
        self.state.update(bytes);
        Poll::Ready(Ok(bytes.len()))
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}
use super::{
    LocalFolderImportError,
    upload_receipts::{Journal, UploadKey},
};
use re_teledrive_catalog as cat;
use re_teledrive_telegram::{
    OrdinaryDocumentId, StorageChannel, StorageMessage, Telegram, UploadAttemptError,
};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

/// A caption alone is not evidence of bytes, identity or user consent. Its sole
/// purpose on its own is to prevent automatic resend. Only an unambiguous ordinary
/// single-document caption, freshly verified content, and a supported historical
/// catalog permit recovery without a local receipt.
#[derive(Clone, Debug)]
struct Orphan {
    id: i32,
    exact_single: bool,
    size: u64,
    name: String,
    exact_path: String,
}
fn candidate(m: &StorageMessage) -> Option<(String, Orphan)> {
    let f = m.file.as_ref()?;
    let text = m.text.trim();
    let data: serde_json::Value = serde_json::from_str(
        text.strip_prefix("teledrive_file:")
            .or_else(|| text.strip_prefix("teledrive_file_part:"))?,
    )
    .ok()?;
    let folder = data.get("folder")?.as_str()?;
    if !folder.starts_with('/') || cat::normalize_path(folder) != folder {
        return None;
    }
    let name = match data.get("name") {
        Some(v) => v.as_str()?,
        None => f.name.as_str(),
    };
    if !native_folder::valid_local_folder_component(name) {
        return None;
    }
    let path = cat::join_path(folder, name);
    let exact_single = data.as_object().is_some_and(|obj| obj.len() == 1)
        // If one 255-byte component (up to 510 UTF-16 units after JSON
        // escaping) could have overflowed the caption, an ancestor may have
        // been recorded instead of the real folder. Never adopt on that basis.
        && text.encode_utf16().count()<=1024-511
        && text==m.text
        && text.starts_with("teledrive_file:")
        && f.name == name
        && m.id > 0
        && f.size > 0
        && name == cat::normalized_name(name)
        && !cat::under_backup(&path);
    Some((
        native_folder::portable_path_key(&path),
        Orphan {
            id: m.id,
            exact_single,
            size: f.size,
            name: f.name.clone(),
            exact_path: path,
        },
    ))
}
pub(super) struct ContextState {
    account: i64,
    channel: i64,
    journal: Journal,
    orphans: HashMap<String, Vec<Orphan>>,
    legacy_allowed: bool,
    recovered: usize,
    conflicts: usize,
    referenced: HashSet<i32>,
}
fn legacy_candidate<'a>(
    rows: &'a [Orphan],
    allowed: bool,
    journal_exists: bool,
    full: &str,
    name: &str,
    p: native_folder::Part,
) -> Option<&'a Orphan> {
    if !allowed || journal_exists || p.index != 0 || p.count != 1 {
        return None;
    }
    let [one] = rows else {
        return None;
    };
    (one.exact_single && one.exact_path == full && one.name == name && one.size == p.size)
        .then_some(one)
}
/// Adapter used identically by the real transport and the offline failure fixtures.
trait Documents: Sync {
    async fn verify(
        &self,
        account: i64,
        id: i32,
        name: &str,
        size: u64,
        caption: Option<&str>,
    ) -> Result<OrdinaryDocumentId, E>;
    async fn verify_batch(
        &self,
        account: i64,
        items: &[re_teledrive_telegram::DocumentVerifyRequest<'_>],
    ) -> Result<Vec<Result<OrdinaryDocumentId, E>>, E>;
    async fn compare(
        &self,
        account: i64,
        id: i32,
        name: &str,
        size: u64,
        caption: Option<&str>,
        out: &mut HashSink,
    ) -> Result<OrdinaryDocumentId, E>;
    async fn send(
        &self,
        reader: tokio::io::Take<tokio::fs::File>,
        size: u64,
        name: &str,
        mime: &str,
        caption: &str,
    ) -> Result<OrdinaryDocumentId, UploadAttemptError>;
}
const OPEN_HISTORY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);
const VERIFY_DOC_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
const VERIFY_BATCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);
const VERIFY_CHUNK_SIZE: usize = re_teledrive_telegram::VERIFY_BATCH_LIMIT;
const VERIFY_BATCH_PACING: std::time::Duration = std::time::Duration::from_millis(350);
const HASH_CONCURRENCY: usize = 4;

fn unwrap_folder_error(err: &LocalFolderImportError) -> &LocalFolderImportError {
    let mut current = err;
    while let LocalFolderImportError::TransportDetail { reason, .. } = current {
        current = reason;
    }
    current
}

/// Returns `true` when an upload error requires stopping the whole folder run
/// rather than skipping just the current file.
pub(super) fn is_global_upload_stop(err: &E) -> bool {
    let Some(folder) = err.downcast_ref::<LocalFolderImportError>() else {
        return false;
    };
    matches!(
        unwrap_folder_error(folder),
        LocalFolderImportError::Wait { .. }
            | LocalFolderImportError::ReceiptUnavailable
            | LocalFolderImportError::CatalogCapacity
            | LocalFolderImportError::LocalCatalogCapacity
            | LocalFolderImportError::PublicationUnverified
    )
}

/// Returns `true` when Telegram's reply to a send attempt was lost or uncertain.
pub(super) fn is_uncertain_upload_error(err: &E) -> bool {
    let Some(folder) = err.downcast_ref::<LocalFolderImportError>() else {
        return false;
    };
    matches!(
        unwrap_folder_error(folder),
        LocalFolderImportError::RemoteUnverified
    )
}

fn diag_error_code(err: &E) -> &'static str {
    if let Some(tg) = err.downcast_ref::<re_teledrive_telegram::Error>() {
        return tg.upload_diagnostic().unwrap_or("telegram_error");
    }
    if let Some(folder) = err.downcast_ref::<LocalFolderImportError>() {
        return match folder {
            LocalFolderImportError::TransportDetail { diagnostic, .. } => diagnostic,
            LocalFolderImportError::RemoteUnverified => "folder_remote_unverified",
            LocalFolderImportError::TransferNotSent => "folder_not_sent",
            LocalFolderImportError::ReceiptUnavailable => "folder_receipt_unavailable",
            LocalFolderImportError::Wait { .. } => "folder_wait",
            LocalFolderImportError::Partial { .. } => "folder_partial",
            LocalFolderImportError::PendingIndex { .. } => "folder_pending_index",
            LocalFolderImportError::PublicationUnverified => "folder_pub_unverified",
            _ => "folder_other",
        };
    }
    "other"
}

fn timed_out_error() -> re_teledrive_telegram::Error {
    re_teledrive_telegram::Error::Io(io::Error::from(io::ErrorKind::TimedOut))
}

struct OwnedDocuments<'a> {
    t: &'a Telegram,
    c: &'a StorageChannel,
}
impl Documents for OwnedDocuments<'_> {
    async fn verify(
        &self,
        account: i64,
        id: i32,
        name: &str,
        size: u64,
        caption: Option<&str>,
    ) -> Result<OrdinaryDocumentId, E> {
        let work = async {
            Ok::<_, E>(match caption {
                Some(caption) => {
                    self.t
                        .verify_with_caption(self.c, account, id, Some(name), size, caption)
                        .await?
                }
                None => {
                    self.t
                        .verify_owned_document(self.c, account, id, Some(name), size)
                        .await?
                }
            })
        };
        tokio::time::timeout(VERIFY_DOC_TIMEOUT, work)
            .await
            .map_err(|_| -> E { timed_out_error().into() })?
    }
    async fn verify_batch(
        &self,
        account: i64,
        items: &[re_teledrive_telegram::DocumentVerifyRequest<'_>],
    ) -> Result<Vec<Result<OrdinaryDocumentId, E>>, E> {
        let rows = tokio::time::timeout(
            VERIFY_BATCH_TIMEOUT,
            self.t.verify_owned_documents_batch(self.c, account, items),
        )
        .await
        .map_err(|_| -> E { timed_out_error().into() })??;
        Ok(rows
            .into_iter()
            .map(|r| r.map_err(|e| -> E { e.into() }))
            .collect())
    }
    async fn compare(
        &self,
        account: i64,
        id: i32,
        name: &str,
        size: u64,
        caption: Option<&str>,
        out: &mut HashSink,
    ) -> Result<OrdinaryDocumentId, E> {
        let limit = std::time::Duration::from_secs(
            120u64.saturating_add((size / (128 * 1024)).min(1680)),
        );
        let work = async {
            Ok::<_, E>(match caption {
                Some(caption) => {
                    self.t
                        .compare_with_caption(self.c, account, id, Some(name), size, caption, out)
                        .await?
                }
                None => {
                    self.t
                        .download_for_comparison(self.c, account, id, Some(name), size, out)
                        .await?
                }
            })
        };
        tokio::time::timeout(limit, work)
            .await
            .map_err(|_| -> E { timed_out_error().into() })?
    }
    async fn send(
        &self,
        mut reader: tokio::io::Take<tokio::fs::File>,
        size: u64,
        name: &str,
        mime: &str,
        caption: &str,
    ) -> Result<OrdinaryDocumentId, UploadAttemptError> {
        self.t
            .upload_stream_with_receipt(self.c, &mut reader, size, name, mime, caption)
            .await
    }
}
pub(super) const MAX_AUTO_WAIT_SECS: u64 = 300;
pub(super) const MAX_FLOOD_RETRIES: usize = 8;
pub(super) const MAX_TRANSIENT_RETRIES: usize = 5;
pub(super) const TRANSIENT_BACKOFF_SECS: [u64; MAX_TRANSIENT_RETRIES] = [2, 4, 8, 15, 30];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RetryPause {
    FloodWait {
        seconds: u64,
    },
    Transient {
        attempt: usize,
        max_attempts: usize,
        seconds: u64,
    },
}

enum DeliverFailure {
    FloodWait(u64),
    TransientNotSent(E),
    Fatal(E),
}

/// A remaining subsecond cooldown must never become permission to retry now.
pub(super) fn wait_seconds(d: std::time::Duration) -> u64 {
    d.as_secs()
        .saturating_add(u64::from(d.subsec_nanos() != 0))
        .max(1)
}
pub(super) fn known_wait(e: &E) -> Option<LocalFolderImportError> {
    if let Some(LocalFolderImportError::Wait { seconds }) =
        e.downcast_ref::<LocalFolderImportError>()
    {
        return Some(LocalFolderImportError::Wait { seconds: *seconds });
    }
    e.downcast_ref::<re_teledrive_telegram::Error>()?
        .retry_after()
        .map(|d| LocalFolderImportError::Wait {
            seconds: wait_seconds(d),
        })
}
pub(super) fn is_transient_error(e: &E) -> bool {
    e.downcast_ref::<re_teledrive_telegram::Error>()
        .is_some_and(re_teledrive_telegram::Error::is_transient_upload_error)
}
fn transport_detail(error: &re_teledrive_telegram::Error, reason: LocalFolderImportError) -> E {
    match error.upload_diagnostic() {
        Some(diagnostic) => LocalFolderImportError::TransportDetail {
            diagnostic,
            reason: Box::new(reason),
        }
        .into(),
        None => reason.into(),
    }
}
fn caption_key(caption: &str, name: &str) -> Option<String> {
    let (_, encoded) = caption.split_once(':')?;
    let object: serde_json::Value = serde_json::from_str(encoded).ok()?;
    let path = cat::join_path(object.get("folder")?.as_str()?, name);
    Some(native_folder::portable_path_key(&path))
}
impl ContextState {
    /// Known single-document candidates cannot cause a new message: they
    /// must either pass proof and reuse the ID or be reported unresolved.
    pub(super) fn new_document_budget(&self, row: &cat::TeleFile) -> usize {
        let n = row.segments().len();
        if n != 1 {
            return n;
        }
        let full = native_folder::portable_path_key(&row.full_path());
        if self.orphans.get(&full).is_some_and(|v| !v.is_empty()) {
            return 0;
        }
        let p = native_folder::Part {
            index: 0,
            count: 1,
            offset: 0,
            size: row.number("size"),
        };
        let (_, caption) = p.wire_labels(row);
        if caption_key(&caption, row.name())
            .is_some_and(|k| k != full && self.orphans.get(&k).is_some_and(|v| !v.is_empty()))
        {
            0
        } else {
            1
        }
    }
    pub(super) async fn open(a: &App) -> Result<Self, E> {
        if !a.can_native_upload() {
            return Err("verified catalog required".into());
        }
        let t = a.telegram.as_ref().ok_or("not connected")?;
        let c = a.channel.as_ref().ok_or("no channel")?;
        let account = t.account_identity().await?.id;
        if !c.is_creator()
            || !c.is_private_broadcast()
            || a.native_write_binding
                .is_some_and(|b| b.account_id != account || b.channel_id != c.id)
        {
            return Err("account changed".into());
        }
        let mut all = Vec::new();
        let history = tokio::time::timeout(
            OPEN_HISTORY_TIMEOUT,
            crate::commit::Backend { tg: t, channel: c }.history(|m| {
                if let Some(row) = candidate(m) {
                    all.push(row);
                }
            }),
        )
        .await
        .map_err(|_| -> E { timed_out_error().into() })??;
        if !cat::same_snapshot(&cat::current_write_snapshot(&history)?, &a.snapshot) {
            return Err("catalog changed, refresh before retrying".into());
        }
        let referenced: HashSet<_> = a
            .files
            .iter()
            .flat_map(|r| r.message_ids())
            .filter_map(|m| i32::try_from(m).ok())
            .collect();
        let historical: HashSet<_> = history
            .iter()
            .flat_map(|m| &m.chunk.files)
            .flat_map(|f| f.message_ids())
            .filter_map(|n| i32::try_from(n).ok())
            .collect();
        // Unknown/vault index generations may not expose usable historical references.
        let legacy_allowed = history
            .iter()
            .all(|s| s.chunk.e2ee.is_none() && s.chunk.version <= 3);
        let mut orphans = HashMap::<String, Vec<Orphan>>::new();
        for (path, mut o) in all {
            if !referenced.contains(&o.id) {
                o.exact_single &= !historical.contains(&o.id);
                orphans.entry(path).or_default().push(o);
            }
        }
        let referenced = referenced.union(&historical).copied().collect();
        let journal = Journal::open(&a.profile)?;
        Ok(Self {
            account,
            channel: c.id,
            journal,
            orphans,
            referenced,
            legacy_allowed,
            recovered: 0,
            conflicts: 0,
        })
    }
    async fn compare(
        &self,
        t: &Telegram,
        c: &StorageChannel,
        row: &cat::TeleFile,
        digest: [u8; 32],
    ) -> Result<bool, E> {
        if c.id != self.channel {
            return Err("incorrect channel for comparison".into());
        }
        self.compare_existing_with(&OwnedDocuments { t, c }, row, digest)
            .await
    }
}

struct TrustedPart {
    message_id: i32,
    name: String,
    size: u64,
    expected_document_id: i64,
}

enum CandidatePlan {
    Trusted(Vec<TrustedPart>),
    DownloadFallback,
}

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
struct BatchVerifySummary {
    duplicates: usize,
    conflicts: usize,
    unverified: usize,
    batched: usize,
    downloaded: usize,
}

async fn hash_candidate_chunk(
    chunk: Vec<native_folder::ExistingCheck>,
) -> Vec<(cat::TeleFile, Result<[u8; 32], E>)> {
    let total = chunk.len();
    let mut rows: Vec<Option<cat::TeleFile>> = chunk.iter().map(|c| Some(c.row.clone())).collect();
    let mut results: Vec<Option<Result<[u8; 32], E>>> = (0..total).map(|_| None).collect();
    let mut pending = chunk.into_iter().enumerate();
    let mut tasks = tokio::task::JoinSet::new();

    for _ in 0..HASH_CONCURRENCY {
        let Some((idx, candidate)) = pending.next() else {
            break;
        };
        tasks.spawn(async move { (idx, candidate.local_hash().await) });
    }

    while let Some(joined) = tasks.join_next().await {
        if let Ok((idx, res)) = joined
            && let Some(slot) = results.get_mut(idx)
        {
            *slot = Some(res);
        }
        if let Some((idx, candidate)) = pending.next() {
            tasks.spawn(async move { (idx, candidate.local_hash().await) });
        }
    }

    rows.into_iter()
        .zip(results)
        .filter_map(|(row, res)| {
            let row = row?;
            Some((
                row,
                res.unwrap_or_else(|| Err("local hash task failed".into())),
            ))
        })
        .collect()
}

impl ContextState {
    fn plan_existing(&self, row: &cat::TeleFile, digest: [u8; 32]) -> Result<CandidatePlan, E> {
        let size = row.number("size");
        let key = UploadKey::new(self.account, self.channel, &row.full_path(), size, digest)?;
        let list = row.segments();
        let raw = row.0.get("segments");
        if list.is_empty()
            || list.len() > 65_536
            || row.number("messageId") != list[0].0
            || raw.is_some_and(|v| {
                !v.is_array()
                    || v.as_array()
                        .is_none_or(|a| !a.is_empty() && a.len() != list.len())
            })
            || list.iter().try_fold(0u64, |a, (_, s)| a.checked_add(*s)) != Some(size)
        {
            return Err("unverifiable file manifest".into());
        }
        let mut ids = HashSet::new();
        if list
            .iter()
            .any(|(id, n)| *n == 0 || i32::try_from(*id).is_err() || !ids.insert(*id))
        {
            return Err("unverifiable segments".into());
        }
        let receipt = self.journal.lookup(&key);
        let trusted = receipt.filter(|r| {
            r.is_complete()
                && r.parts.len() == list.len()
                && r.parts
                    .iter()
                    .zip(&list)
                    .all(|(a, (id, s))| a.message_id as u64 == *id && a.size == *s)
        });
        let Some(r) = trusted else {
            return Ok(CandidatePlan::DownloadFallback);
        };
        let mut parts = Vec::with_capacity(list.len());
        for (i, (id, n)) in list.iter().enumerate() {
            let name = if list.len() == 1 {
                row.name().to_owned()
            } else {
                format!("{}.part{:03}", row.name(), i + 1)
            };
            parts.push(TrustedPart {
                message_id: i32::try_from(*id)?,
                name,
                size: *n,
                expected_document_id: r.parts[i].document_id,
            });
        }
        Ok(CandidatePlan::Trusted(parts))
    }

    async fn verify_hashed_batch(
        &self,
        net: &impl Documents,
        hashed: Vec<(cat::TeleFile, Result<[u8; 32], E>)>,
        checked_offset: usize,
        total: usize,
        on_pause: &mut impl AsyncFnMut(RetryPause, usize),
    ) -> Result<BatchVerifySummary, E> {
        let mut summary = BatchVerifySummary::default();
        let mut trusted_parts: Vec<(usize, TrustedPart)> = Vec::new();
        let mut trusted_count = 0usize;
        let mut fallbacks: Vec<(usize, cat::TeleFile, [u8; 32])> = Vec::new();

        for (i, (row, hash_res)) in hashed.into_iter().enumerate() {
            let checked_at = checked_offset.saturating_add(i + 1).min(total.max(1));
            let digest = match hash_res {
                Ok(d) => d,
                Err(e) => {
                    let code = diag_error_code(&e);
                    crate::diag::warn("upload", |b| {
                        use std::fmt::Write as _;
                        let _ = write!(
                            b,
                            "event=verify_unverified checked={checked_at} total={total} diag={code}"
                        );
                    });
                    summary.unverified += 1;
                    continue;
                }
            };
            match self.plan_existing(&row, digest) {
                Ok(CandidatePlan::Trusted(parts)) => {
                    let cand_idx = trusted_count;
                    trusted_count += 1;
                    for part in parts {
                        trusted_parts.push((cand_idx, part));
                    }
                }
                Ok(CandidatePlan::DownloadFallback) => {
                    fallbacks.push((checked_at, row, digest));
                }
                Err(e) => {
                    let code = diag_error_code(&e);
                    crate::diag::warn("upload", |b| {
                        use std::fmt::Write as _;
                        let _ = write!(
                            b,
                            "event=verify_unverified checked={checked_at} total={total} diag={code}"
                        );
                    });
                    summary.unverified += 1;
                }
            }
        }

        let mut trusted_ok = vec![true; trusted_count];
        for slice in trusted_parts.chunks(re_teledrive_telegram::VERIFY_BATCH_LIMIT) {
            let requests: Vec<re_teledrive_telegram::DocumentVerifyRequest<'_>> = slice
                .iter()
                .map(|(_, part)| re_teledrive_telegram::DocumentVerifyRequest {
                    message_id: part.message_id,
                    expected_name: Some(part.name.as_str()),
                    expected_size: part.size,
                    expected_caption: None,
                })
                .collect();
            let mut flood_attempts = 0usize;
            let mut transient_attempts = 0usize;
            let batch_checked = checked_offset
                .saturating_add(trusted_count.min(slice.len()))
                .min(total.max(1));
            let batch_res = loop {
                match net.verify_batch(self.account, &requests).await {
                    Ok(outcomes) => break Ok(outcomes),
                    Err(e) => {
                        if let Some(LocalFolderImportError::Wait { seconds }) = known_wait(&e)
                            && seconds <= MAX_AUTO_WAIT_SECS
                            && flood_attempts < MAX_FLOOD_RETRIES
                        {
                            flood_attempts += 1;
                            on_pause(RetryPause::FloodWait { seconds }, batch_checked).await;
                            continue;
                        }
                        if is_transient_error(&e) && transient_attempts < MAX_TRANSIENT_RETRIES {
                            let seconds = TRANSIENT_BACKOFF_SECS[transient_attempts];
                            transient_attempts += 1;
                            on_pause(
                                RetryPause::Transient {
                                    attempt: transient_attempts,
                                    max_attempts: MAX_TRANSIENT_RETRIES,
                                    seconds,
                                },
                                batch_checked,
                            )
                            .await;
                            continue;
                        }
                        break Err(e);
                    }
                }
            };
            match batch_res {
                Ok(outcomes) => {
                    for ((cand_idx, part), outcome) in slice.iter().zip(outcomes) {
                        let valid = matches!(
                            outcome,
                            Ok(actual)
                                if actual.message_id == part.message_id
                                    && actual.size == part.size
                                    && actual.document_id == part.expected_document_id
                        );
                        if !valid && let Some(flag) = trusted_ok.get_mut(*cand_idx) {
                            *flag = false;
                        }
                    }
                }
                Err(e) => {
                    if let Some(w) = known_wait(&e) {
                        return Err(w.into());
                    }
                    let code = diag_error_code(&e);
                    crate::diag::warn("upload", |b| {
                        use std::fmt::Write as _;
                        let _ = write!(
                            b,
                            "event=verify_batch_err checked={batch_checked} total={total} diag={code}"
                        );
                    });
                    for (cand_idx, _) in slice {
                        if let Some(flag) = trusted_ok.get_mut(*cand_idx) {
                            *flag = false;
                        }
                    }
                }
            }
        }
        for ok in trusted_ok {
            if ok {
                summary.duplicates += 1;
                summary.batched += 1;
            } else {
                summary.unverified += 1;
            }
        }

        for (checked_at, row, digest) in fallbacks {
            let mut flood_attempts = 0usize;
            let mut transient_attempts = 0usize;
            let actual = loop {
                match self.compare_existing_with(net, &row, digest).await {
                    Err(e) => {
                        if let Some(LocalFolderImportError::Wait { seconds }) = known_wait(&e)
                            && seconds <= MAX_AUTO_WAIT_SECS
                            && flood_attempts < MAX_FLOOD_RETRIES
                        {
                            flood_attempts += 1;
                            on_pause(RetryPause::FloodWait { seconds }, checked_at).await;
                            continue;
                        }
                        if is_transient_error(&e) && transient_attempts < MAX_TRANSIENT_RETRIES {
                            let seconds = TRANSIENT_BACKOFF_SECS[transient_attempts];
                            transient_attempts += 1;
                            on_pause(
                                RetryPause::Transient {
                                    attempt: transient_attempts,
                                    max_attempts: MAX_TRANSIENT_RETRIES,
                                    seconds,
                                },
                                checked_at,
                            )
                            .await;
                            continue;
                        }
                        break Err(e);
                    }
                    ok => break ok,
                }
            };
            match actual {
                Ok(true) => {
                    summary.duplicates += 1;
                    summary.downloaded += 1;
                }
                Ok(false) => {
                    summary.conflicts += 1;
                    summary.downloaded += 1;
                }
                Err(e) => {
                    if let Some(w) = known_wait(&e) {
                        return Err(w.into());
                    }
                    let code = diag_error_code(&e);
                    crate::diag::warn("upload", |b| {
                        use std::fmt::Write as _;
                        let _ = write!(
                            b,
                            "event=verify_unverified checked={checked_at} total={total} diag={code}"
                        );
                    });
                    summary.unverified += 1;
                }
            }
        }

        Ok(summary)
    }

    async fn compare_existing_with(
        &self,
        net: &impl Documents,
        row: &cat::TeleFile,
        digest: [u8; 32],
    ) -> Result<bool, E> {
        let size = row.number("size");
        match self.plan_existing(row, digest)? {
            CandidatePlan::Trusted(parts) => {
                for part in parts {
                    let actual = net
                        .verify(self.account, part.message_id, &part.name, part.size, None)
                        .await?;
                    if actual.message_id != part.message_id || actual.size != part.size {
                        return Err("unexpected stored document".into());
                    }
                    if actual.document_id != part.expected_document_id {
                        return Err("stored document identity changed".into());
                    }
                }
                Ok(true)
            }
            CandidatePlan::DownloadFallback => {
                let list = row.segments();
                let mut sink = HashSink::default();
                for (i, (id, n)) in list.iter().enumerate() {
                    let name = if list.len() == 1 {
                        row.name().to_owned()
                    } else {
                        format!("{}.part{:03}", row.name(), i + 1)
                    };
                    let id = i32::try_from(*id)?;
                    let got = net
                        .compare(self.account, id, &name, *n, None, &mut sink)
                        .await?;
                    if got.message_id != id || got.size != *n {
                        return Err("unexpected stored document".into());
                    }
                }
                Ok(sink.count == size && <[u8; 32]>::from(sink.state.finalize()) == digest)
            }
        }
    }
}

impl ContextState {
    #[cfg(test)]
    pub(super) async fn deliver(
        &mut self,
        t: &Telegram,
        c: &StorageChannel,
        row: &cat::TeleFile,
        path: &Path,
        part: native_folder::Part,
        digest: [u8; 32],
    ) -> Result<Option<i32>, E> {
        if c.id != self.channel {
            return Err(LocalFolderImportError::RemoteUnverified.into());
        }
        self.deliver_with(&OwnedDocuments { t, c }, row, path, part, digest)
            .await
    }
    pub(super) async fn deliver_resilient(
        &mut self,
        t: &Telegram,
        c: &StorageChannel,
        row: &cat::TeleFile,
        path: &Path,
        part: native_folder::Part,
        digest: [u8; 32],
        on_pause: impl AsyncFnMut(RetryPause),
    ) -> Result<Option<i32>, E> {
        if c.id != self.channel {
            return Err(LocalFolderImportError::RemoteUnverified.into());
        }
        self.deliver_with_retry(&OwnedDocuments { t, c }, row, path, part, digest, on_pause)
            .await
    }
    async fn deliver_with_retry(
        &mut self,
        net: &impl Documents,
        row: &cat::TeleFile,
        path: &Path,
        part: native_folder::Part,
        digest: [u8; 32],
        mut on_pause: impl AsyncFnMut(RetryPause),
    ) -> Result<Option<i32>, E> {
        let mut flood_attempts = 0usize;
        let mut transient_attempts = 0usize;
        loop {
            match self.deliver_once(net, row, path, part, digest).await {
                Ok(id) => return Ok(id),
                Err(DeliverFailure::FloodWait(seconds)) => {
                    if seconds <= MAX_AUTO_WAIT_SECS && flood_attempts < MAX_FLOOD_RETRIES {
                        flood_attempts += 1;
                        crate::diag::warn("upload", |b| {
                            use std::fmt::Write as _;
                            let _ = write!(
                                b,
                                "event=flood_wait seconds={seconds} attempt={flood_attempts} max={MAX_FLOOD_RETRIES}"
                            );
                        });
                        on_pause(RetryPause::FloodWait { seconds }).await;
                        continue;
                    }
                    crate::diag::warn("upload", |b| {
                        use std::fmt::Write as _;
                        let _ = write!(b, "event=flood_wait_stop seconds={seconds}");
                    });
                    return Err(LocalFolderImportError::Wait { seconds }.into());
                }
                Err(DeliverFailure::TransientNotSent(err)) => {
                    let code = diag_error_code(&err);
                    if transient_attempts < MAX_TRANSIENT_RETRIES {
                        let seconds = TRANSIENT_BACKOFF_SECS[transient_attempts];
                        transient_attempts += 1;
                        crate::diag::warn("upload", |b| {
                            use std::fmt::Write as _;
                            let _ = write!(
                                b,
                                "event=transient_retry attempt={transient_attempts} max={MAX_TRANSIENT_RETRIES} wait_s={seconds} diag={code}"
                            );
                        });
                        on_pause(RetryPause::Transient {
                            attempt: transient_attempts,
                            max_attempts: MAX_TRANSIENT_RETRIES,
                            seconds,
                        })
                        .await;
                        continue;
                    }
                    crate::diag::warn("upload", |b| {
                        use std::fmt::Write as _;
                        let _ = write!(b, "event=transient_stop diag={code}");
                    });
                    return Err(err);
                }
                Err(DeliverFailure::Fatal(err)) => {
                    let code = diag_error_code(&err);
                    crate::diag::warn("upload", |b| {
                        use std::fmt::Write as _;
                        let _ = write!(b, "event=deliver_stop diag={code}");
                    });
                    return Err(err);
                }
            }
        }
    }
    #[cfg(test)]
    async fn deliver_with(
        &mut self,
        net: &impl Documents,
        row: &cat::TeleFile,
        path: &Path,
        part: native_folder::Part,
        digest: [u8; 32],
    ) -> Result<Option<i32>, E> {
        self.deliver_once(net, row, path, part, digest)
            .await
            .map_err(|failure| match failure {
                DeliverFailure::FloodWait(seconds) => {
                    LocalFolderImportError::Wait { seconds }.into()
                }
                DeliverFailure::TransientNotSent(err) | DeliverFailure::Fatal(err) => err,
            })
    }
    async fn deliver_once(
        &mut self,
        net: &impl Documents,
        row: &cat::TeleFile,
        path: &Path,
        part: native_folder::Part,
        digest: [u8; 32],
    ) -> Result<Option<i32>, DeliverFailure> {
        let full = row.full_path();
        let key = UploadKey::new(
            self.account,
            self.channel,
            &full,
            row.number("size"),
            digest,
        )
        .map_err(DeliverFailure::Fatal)?;
        let receipt = self.journal.lookup(&key);
        if self.journal.has_other_receipt(&key) || receipt.is_some_and(|r| r.pending.is_some()) {
            return Ok(None);
        }
        let (tag_name, caption) = part.wire_labels(row);
        let document = tag_name;
        let full_key = native_folder::portable_path_key(&full);
        let wire_key = caption_key(&caption, row.name())
            .ok_or_else(|| DeliverFailure::Fatal("unverifiable native caption".into()))?;
        if wire_key != full_key
            && self.orphans.get(&wire_key).is_some_and(|rows| {
                rows.iter()
                    .any(|o| !receipt.is_some_and(|r| r.parts.iter().any(|p| p.message_id == o.id)))
            })
        {
            return Ok(None);
        }
        let orphan_rows = self.orphans.get(&full_key);
        if let Some(rows) = orphan_rows
            && !rows
                .iter()
                .all(|o| receipt.is_some_and(|r| r.parts.iter().any(|p| p.message_id == o.id)))
        {
            let Some(o) = legacy_candidate(
                rows,
                self.legacy_allowed,
                receipt.is_some(),
                &full,
                &document,
                part,
            ) else {
                return Ok(None);
            };
            // Exact original path and single-document shape, no former catalog reference,
            // no transfer of plaintext into an encrypted vault. Download verifies
            // account, channel, immutable ID, file size, eligibility and source name.
            let mut sink = HashSink::default();
            let proof = match net
                .compare(
                    self.account,
                    o.id,
                    &document,
                    part.size,
                    Some(&caption),
                    &mut sink,
                )
                .await
            {
                Ok(p) => p,
                Err(e) => {
                    if let Some(LocalFolderImportError::Wait { seconds }) = known_wait(&e) {
                        return Err(DeliverFailure::FloodWait(seconds));
                    }
                    if is_transient_error(&e) {
                        return Err(DeliverFailure::TransientNotSent(e));
                    }
                    return Ok(None);
                }
            };
            if proof.message_id != o.id || proof.size != part.size || proof.document_id == 0 {
                return Ok(None);
            }
            if sink.count != part.size {
                return Ok(None);
            }
            if <[u8; 32]>::from(sink.state.finalize()) != digest {
                self.conflicts += 1;
                return Ok(None);
            }
            // Make a verified-byte receipt for interrupted catalog publication. No
            // message was sent; a crash before ack fails conservatively on next run.
            self.journal
                .begin(&key, 0, 1, part.size)
                .map_err(|_| DeliverFailure::Fatal(LocalFolderImportError::ReceiptUnavailable.into()))?;
            self.journal
                .ack(&key, proof.message_id, proof.document_id)
                .map_err(|_| DeliverFailure::Fatal(LocalFolderImportError::ReceiptUnavailable.into()))?;
            self.recovered += 1;
            return Ok(Some(proof.message_id));
        }
        if let Some(proof) = receipt
            .and_then(|r| r.parts.get(part.index as usize))
            .copied()
        {
            if proof.count != part.count
                || proof.size != part.size
                || self.referenced.contains(&proof.message_id)
            {
                return Ok(None);
            }
            let actual = match net
                .verify(
                    self.account,
                    proof.message_id,
                    &document,
                    part.size,
                    Some(&caption),
                )
                .await
            {
                Ok(p) => p,
                Err(e) => {
                    if let Some(LocalFolderImportError::Wait { seconds }) = known_wait(&e) {
                        return Err(DeliverFailure::FloodWait(seconds));
                    }
                    if is_transient_error(&e) {
                        return Err(DeliverFailure::TransientNotSent(e));
                    }
                    return Ok(None);
                }
            };
            if actual.message_id != proof.message_id || actual.size != part.size {
                return Ok(None);
            }
            if actual.document_id != proof.document_id {
                return Ok(None);
            }
            if part.index + 1 == part.count {
                self.recovered += 1;
            }
            return Ok(Some(proof.message_id));
        }
        let mut f = tokio::fs::File::open(path)
            .await
            .map_err(|_| DeliverFailure::Fatal(LocalFolderImportError::SourceUnavailable.into()))?;
        f.seek(std::io::SeekFrom::Start(part.offset))
            .await
            .map_err(|_| DeliverFailure::Fatal(LocalFolderImportError::SourceUnavailable.into()))?;
        self.journal
            .begin(&key, part.index, part.count, part.size)
            .map_err(|_| DeliverFailure::Fatal(LocalFolderImportError::ReceiptUnavailable.into()))?;
        match net
            .send(
                f.take(part.size),
                part.size,
                &document,
                row.mime(),
                &caption,
            )
            .await
        {
            Ok(r) => {
                if r.size != part.size || r.message_id <= 0 || r.document_id == 0 {
                    return Err(DeliverFailure::Fatal(
                        LocalFolderImportError::RemoteUnverified.into(),
                    ));
                }
                self.journal
                    .ack(&key, r.message_id, r.document_id)
                    .map_err(|_| {
                        DeliverFailure::Fatal(LocalFolderImportError::ReceiptUnavailable.into())
                    })?;
                Ok(Some(r.message_id))
            }
            Err(UploadAttemptError::NotSent(error)) => {
                self.journal.not_sent(&key).map_err(|_| {
                    DeliverFailure::Fatal(LocalFolderImportError::ReceiptUnavailable.into())
                })?;
                let transient = error.is_transient_upload_error();
                let wrapped = transport_detail(&error, LocalFolderImportError::TransferNotSent);
                if transient {
                    Err(DeliverFailure::TransientNotSent(wrapped))
                } else {
                    Err(DeliverFailure::Fatal(wrapped))
                }
            }
            Err(UploadAttemptError::FloodWait(d)) => {
                self.journal.not_sent(&key).map_err(|_| {
                    DeliverFailure::Fatal(LocalFolderImportError::ReceiptUnavailable.into())
                })?;
                Err(DeliverFailure::FloodWait(wait_seconds(d)))
            }
            Err(UploadAttemptError::Uncertain(error)) => {
                let code = error.upload_diagnostic().unwrap_or("unknown");
                crate::diag::warn("upload", |b| {
                    use std::fmt::Write as _;
                    let _ = write!(b, "event=deliver_uncertain diag={code}");
                });
                Err(DeliverFailure::Fatal(transport_detail(
                    &error,
                    LocalFolderImportError::RemoteUnverified,
                )))
            }
        }
    }

    /// Best-effort read-only reconciliation after an uncertain single-part send.
    ///
    /// Scans the latest 25 channel messages after a brief settle delay and
    /// recovers the document receipt only when caption, metadata, and SHA-256
    /// bytes match exactly.
    pub(super) async fn reconcile_uncertain(
        &mut self,
        t: &Telegram,
        c: &StorageChannel,
        row: &cat::TeleFile,
        part: native_folder::Part,
        digest: [u8; 32],
    ) -> Result<Option<i32>, E> {
        if c.id != self.channel || part.count != 1 {
            return Ok(None);
        }
        let key = UploadKey::new(
            self.account,
            self.channel,
            &row.full_path(),
            row.number("size"),
            digest,
        )?;
        let (document, caption) = part.wire_labels(row);
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        let messages = match tokio::time::timeout(VERIFY_DOC_TIMEOUT, t.history(c, None, 25)).await
        {
            Ok(Ok(list)) => list,
            _ => return Ok(None),
        };
        let Some(candidate) = messages.into_iter().find(|m| {
            !self.referenced.contains(&m.id)
                && m.text.trim() == caption
                && m.file.as_ref().is_some_and(|f| {
                    re_teledrive_telegram::document_name_matches(&document, &f.name)
                        && f.size == part.size
                })
        }) else {
            return Ok(None);
        };
        let mut sink = HashSink::default();
        let Ok(proof) = OwnedDocuments { t, c }
            .compare(
                self.account,
                candidate.id,
                &document,
                part.size,
                Some(&caption),
                &mut sink,
            )
            .await
        else {
            return Ok(None);
        };
        if proof.message_id != candidate.id
            || proof.size != part.size
            || proof.document_id == 0
            || sink.count != part.size
            || <[u8; 32]>::from(sink.state.finalize()) != digest
        {
            return Ok(None);
        }
        self.journal
            .ack(&key, proof.message_id, proof.document_id)
            .map_err(|_| LocalFolderImportError::ReceiptUnavailable)?;
        self.recovered += 1;
        crate::diag::info("upload", |b| {
            use std::fmt::Write as _;
            let _ = write!(b, "event=uncertain_recovered msg_id={}", proof.message_id);
        });
        Ok(Some(proof.message_id))
    }
    pub(super) fn abandon_uncertain(&mut self, row: &cat::TeleFile, digest: [u8; 32]) {
        if let Ok(key) = UploadKey::new(
            self.account,
            self.channel,
            &row.full_path(),
            row.number("size"),
            digest,
        ) {
            self.journal.abandon_pending(&key);
        }
    }
    pub(super) fn conflicts(&self) -> usize {
        self.conflicts
    }
    pub(super) fn recovered(&self) -> usize {
        self.recovered
    }
    pub(super) fn committed(&mut self, added: &[cat::TeleFile]) {
        self.referenced.extend(
            added
                .iter()
                .flat_map(|r| r.message_ids())
                .filter_map(|n| i32::try_from(n).ok()),
        );
    }
    pub(super) fn account(&self) -> i64 {
        self.account
    }
}

impl App {
    pub(super) async fn verify_duplicate_candidates(
        &self,
        plan: &mut native_folder::Plan,
        scope: Option<&ContextState>,
    ) -> Result<(), E> {
        self.verify_duplicate_candidates_with_progress(plan, scope, &mut |_| {})
            .await
    }
    pub(super) async fn verify_duplicate_candidates_with_progress(
        &self,
        plan: &mut native_folder::Plan,
        scope: Option<&ContextState>,
        progress: &mut (impl FnMut(native_folder::FolderProgress) + Send),
    ) -> Result<(), E> {
        const COOLDOWN_MARGIN: std::time::Duration = std::time::Duration::from_millis(300);
        let checks = std::mem::take(&mut plan.checks);
        let total = checks.len();
        let started = std::time::Instant::now();
        let live = self.live_requested;
        crate::diag::info("upload", |b| {
            use std::fmt::Write as _;
            let _ = write!(b, "event=verify_start total={total} live={live}");
        });
        if live && total > 0 {
            let state = scope.ok_or("missing remote context")?;
            let telegram = self.telegram.as_ref().ok_or("not connected")?;
            let channel = self.channel.as_ref().ok_or("no channel")?;
            let net = OwnedDocuments {
                t: telegram,
                c: channel,
            };
            let mut total_batched = 0usize;
            let mut total_downloaded = 0usize;
            let mut checked = 0usize;
            let mut remaining = checks.into_iter();
            progress(native_folder::FolderProgress::Checking { checked: 1, total });
            loop {
                let chunk: Vec<_> = remaining.by_ref().take(VERIFY_CHUNK_SIZE).collect();
                if chunk.is_empty() {
                    break;
                }
                let chunk_len = chunk.len();
                let hashed = hash_candidate_chunk(chunk).await;
                let progress_slot = std::sync::Mutex::new(&mut *progress);
                let mut on_pause = async |pause: RetryPause, number: usize| {
                    let event = match pause {
                        RetryPause::FloodWait { seconds } => {
                            crate::diag::warn("upload", |b| {
                                use std::fmt::Write as _;
                                let _ = write!(
                                    b,
                                    "event=verify_flood_wait checked={number} total={total} seconds={seconds}"
                                );
                            });
                            native_folder::FolderProgress::WaitToResume {
                                number,
                                total,
                                seconds,
                            }
                        }
                        RetryPause::Transient {
                            attempt,
                            max_attempts,
                            seconds,
                        } => {
                            crate::diag::warn("upload", |b| {
                                use std::fmt::Write as _;
                                let _ = write!(
                                    b,
                                    "event=verify_retry checked={number} total={total} attempt={attempt} wait_s={seconds}"
                                );
                            });
                            native_folder::FolderProgress::Retrying {
                                number,
                                total,
                                attempt,
                                max_attempts,
                                seconds,
                            }
                        }
                    };
                    progress_slot.lock().unwrap_or_else(|e| e.into_inner())(event);
                    let wait = match pause {
                        RetryPause::FloodWait { seconds } => {
                            std::time::Duration::from_secs(seconds) + COOLDOWN_MARGIN
                        }
                        RetryPause::Transient { seconds, .. } => {
                            std::time::Duration::from_secs(seconds)
                        }
                    };
                    tokio::time::sleep(wait).await;
                };
                let summary = match state
                    .verify_hashed_batch(&net, hashed, checked, total, &mut on_pause)
                    .await
                {
                    Ok(s) => s,
                    Err(e) => {
                        if let Some(w) = known_wait(&e) {
                            crate::diag::warn("upload", |b| {
                                use std::fmt::Write as _;
                                let _ = write!(
                                    b,
                                    "event=verify_wait_stop checked={checked} total={total} elapsed_ms={}",
                                    started.elapsed().as_millis()
                                );
                            });
                            return Err(w.into());
                        }
                        return Err(e);
                    }
                };
                plan.report.duplicates += summary.duplicates;
                plan.report.conflicts += summary.conflicts;
                plan.report.unverified += summary.unverified;
                total_batched += summary.batched;
                total_downloaded += summary.downloaded;
                checked += chunk_len;
                progress(native_folder::FolderProgress::Checking { checked, total });
                crate::diag::info("upload", |b| {
                    use std::fmt::Write as _;
                    let _ = write!(
                        b,
                        "event=verify_progress checked={checked} total={total} duplicates={} conflicts={} unverified={} batched={total_batched} downloaded={total_downloaded} elapsed_ms={}",
                        plan.report.duplicates,
                        plan.report.conflicts,
                        plan.report.unverified,
                        started.elapsed().as_millis()
                    );
                });
                if checked < total {
                    tokio::time::sleep(VERIFY_BATCH_PACING).await;
                }
            }
            crate::diag::info("upload", |b| {
                use std::fmt::Write as _;
                let _ = write!(
                    b,
                    "event=verify_done total={total} duplicates={} conflicts={} unverified={} batched={total_batched} downloaded={total_downloaded} elapsed_ms={}",
                    plan.report.duplicates,
                    plan.report.conflicts,
                    plan.report.unverified,
                    started.elapsed().as_millis()
                );
            });
            return Ok(());
        }
        for (index, candidate) in checks.into_iter().enumerate() {
            let number = index + 1;
            if number == 1 || number % 10 == 0 || number == total {
                progress(native_folder::FolderProgress::Checking {
                    checked: number,
                    total,
                });
            }
            let row = candidate.row.clone();
            let actual = async {
                let local = candidate.local_hash().await?;
                let mut sink = HashSink::default();
                self.native_copy(&row, &mut sink, None).await?;
                if sink.count != row.number("size") {
                    return Err("incomplete local file".into());
                }
                Ok::<_, E>(local == <[u8; 32]>::from(sink.state.finalize()))
            }
            .await;
            match actual {
                Ok(true) => plan.report.duplicates += 1,
                Ok(false) => plan.report.conflicts += 1,
                Err(e) => {
                    if let Some(w) = known_wait(&e) {
                        crate::diag::warn("upload", |b| {
                            use std::fmt::Write as _;
                            let _ = write!(
                                b,
                                "event=verify_wait_stop checked={number} total={total} elapsed_ms={}",
                                started.elapsed().as_millis()
                            );
                        });
                        return Err(w.into());
                    }
                    let code = diag_error_code(&e);
                    crate::diag::warn("upload", |b| {
                        use std::fmt::Write as _;
                        let _ = write!(
                            b,
                            "event=verify_unverified checked={number} total={total} diag={code}"
                        );
                    });
                    plan.report.unverified += 1;
                }
            }
            if number % 25 == 0 || number == total {
                crate::diag::info("upload", |b| {
                    use std::fmt::Write as _;
                    let _ = write!(
                        b,
                        "event=verify_progress checked={number} total={total} duplicates={} conflicts={} unverified={} elapsed_ms={}",
                        plan.report.duplicates,
                        plan.report.conflicts,
                        plan.report.unverified,
                        started.elapsed().as_millis()
                    );
                });
            }
        }
        crate::diag::info("upload", |b| {
            use std::fmt::Write as _;
            let _ = write!(
                b,
                "event=verify_done total={total} duplicates={} conflicts={} unverified={} elapsed_ms={}",
                plan.report.duplicates,
                plan.report.conflicts,
                plan.report.unverified,
                started.elapsed().as_millis()
            );
        });
        Ok(())
    }
}

#[cfg(test)]
#[path = "upload_resume_flow_tests.rs"]
mod resume_flow_tests;
