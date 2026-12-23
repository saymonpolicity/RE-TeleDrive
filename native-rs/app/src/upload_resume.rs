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
use re_teledrive_telegram::{StorageChannel, StorageMessage, Telegram, UploadAttemptError};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

/// A caption alone is not evidence of bytes, identity or user consent. Its sole
/// purpose here is to prevent an automatic resend on top of a pre-journal orphan.
fn candidate(m: &StorageMessage) -> Option<(String, i32)> {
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
    Some((cat::join_path(folder, name), m.id))
}
pub(super) struct ContextState {
    account: i64,
    channel: i64,
    journal: Journal,
    orphans: HashMap<String, HashSet<i32>>,
    referenced: HashSet<i32>,
}
impl ContextState {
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
        let history = crate::commit::Backend { tg: t, channel: c }
            .history(|m| {
                if let Some(row) = candidate(m) {
                    all.push(row);
                }
            })
            .await?;
        if !cat::same_snapshot(&cat::current_write_snapshot(&history)?, &a.snapshot) {
            return Err("catalog changed, refresh before retrying".into());
        }
        let referenced: HashSet<_> = a
            .files
            .iter()
            .flat_map(|r| r.message_ids())
            .filter_map(|m| i32::try_from(m).ok())
            .collect();
        let mut orphans = HashMap::<String, HashSet<i32>>::new();
        for (path, id) in all {
            if !referenced.contains(&id) {
                orphans.entry(path).or_default().insert(id);
            }
        }
        let journal = Journal::open(&a.profile)?;
        Ok(Self {
            account,
            channel: c.id,
            journal,
            orphans,
            referenced,
        })
    }
    async fn compare(
        &self,
        t: &Telegram,
        c: &StorageChannel,
        row: &cat::TeleFile,
        digest: [u8; 32],
    ) -> Result<bool, E> {
        let size = row.number("size");
        let key = UploadKey::new(self.account, self.channel, &row.full_path(), size, digest)?;
        let list = row.segments();
        let raw = row.0.get("segments");
        if c.id != self.channel
            || list.is_empty()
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
        let mut sink = HashSink::default();
        for (i, (id, n)) in list.iter().enumerate() {
            let name = if list.len() == 1 {
                row.name().to_owned()
            } else {
                format!("{}.part{:03}", row.name(), i + 1)
            };
            let id = i32::try_from(*id)?;
            if let Some(r) = trusted {
                let actual = t
                    .verify_owned_document(c, self.account, id, Some(&name), *n)
                    .await?;
                if actual.document_id != r.parts[i].document_id {
                    return Err("stored document identity changed".into());
                }
            } else {
                t.download_for_comparison(c, self.account, id, Some(&name), *n, &mut sink)
                    .await?;
            }
        }
        Ok(trusted.is_some()
            || (sink.count == size && <[u8; 32]>::from(sink.state.finalize()) == digest))
    }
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
        let full = row.full_path();
        let key = UploadKey::new(
            self.account,
            self.channel,
            &full,
            row.number("size"),
            digest,
        )?;
        let receipt = self.journal.lookup(&key);
        if self.journal.has_other_receipt(&key)
            || receipt.is_some_and(|r| r.pending.is_some())
            || self.orphans.get(&full).is_some_and(|unindexed| {
                !unindexed
                    .iter()
                    .all(|id| receipt.is_some_and(|r| r.parts.iter().any(|p| p.message_id == *id)))
            })
        {
            return Ok(None);
        }
        let (document, caption) = part.wire_labels(row);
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
            let Ok(actual) = t
                .verify_owned_document(
                    c,
                    self.account,
                    proof.message_id,
                    Some(&document),
                    part.size,
                )
                .await
            else {
                return Ok(None);
            };
            return Ok((actual.document_id == proof.document_id).then_some(proof.message_id));
        }
        let mut f = tokio::fs::File::open(path).await?;
        f.seek(std::io::SeekFrom::Start(part.offset)).await?;
        self.journal
            .begin(&key, part.index, part.count, part.size)?;
        match t
            .upload_stream_with_receipt(
                c,
                &mut f.take(part.size),
                part.size,
                &document,
                row.mime(),
                &caption,
            )
            .await
        {
            Ok(r) => {
                self.journal
                    .ack(&key, r.message_id, r.document_id)
                    .map_err(|_| LocalFolderImportError::RemoteUnverified)?;
                Ok(Some(r.message_id))
            }
            Err(UploadAttemptError::NotSent(_)) => {
                self.journal.not_sent(&key)?;
                Err(LocalFolderImportError::TransferNotSent.into())
            }
            Err(UploadAttemptError::FloodWait(d)) => {
                self.journal.not_sent(&key)?;
                Err(LocalFolderImportError::Wait {
                    seconds: d.as_secs(),
                }
                .into())
            }
            Err(UploadAttemptError::Uncertain(_)) => {
                Err(LocalFolderImportError::RemoteUnverified.into())
            }
        }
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
        for candidate in std::mem::take(&mut plan.checks) {
            let row = candidate.row.clone();
            let actual = async {
                let local = candidate.local_hash().await?;
                if self.live_requested {
                    let state = scope.ok_or("missing remote context")?;
                    return state
                        .compare(
                            self.telegram.as_ref().ok_or("not connected")?,
                            self.channel.as_ref().ok_or("no channel")?,
                            &row,
                            local,
                        )
                        .await;
                }
                let mut sink = HashSink::default();
                self.native_copy(&row, &mut sink, None).await?;
                if sink.count != row.number("size") {
                    return Err("incomplete local file".into());
                }
                Ok(local == <[u8; 32]>::from(sink.state.finalize()))
            }
            .await;
            match actual {
                Ok(true) => plan.report.duplicates += 1,
                Ok(false) => plan.report.conflicts += 1,
                Err(_) => plan.report.unverified += 1,
            }
        }
        Ok(())
    }
}
