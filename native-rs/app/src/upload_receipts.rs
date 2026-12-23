//! Durable, private upload receipts. These are local evidence, never remote
//! catalog metadata or permission to access a Telegram document.
//!
//! Hold the enclosing profile lock for the journal's lifetime. The caller
//! must prove the account/channel binding and each remote immutable document
//! identity again before reusing an acknowledgement. Never send after a
//! pending intent has been found: a missing acknowledgement is not evidence
//! that the server rejected a message.
use crate::{E, storage};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::Path,
};

const NAME: &str = "native-upload-receipts-v1.jsonl";
const HEADER: &[u8] = b"RE-TeleDrive native upload receipts v1\n";
const MAX_BYTES: u64 = 64 * 1024 * 1024;
const MAX_RECORD_BYTES: u64 = 32 * 1024;
const MAX_KEYS: usize = 65_536;
const MAX_PARTS: u64 = 65_536;

fn invalid() -> E {
    "upload receipt journal is invalid or inconsistent".into()
}

/// The identity of one specific logical upload; this includes content, not
/// just the filename. Fields are deliberately private.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UploadKey {
    account: i64,
    channel: i64,
    path: String,
    size: u64,
    sha256: [u8; 32],
}

impl UploadKey {
    /// Constructs an ordinary full (not directory-only) catalog path key.
    /// Requires exact canonical spelling for receipt reuse. Portable-equivalent spellings
    /// are considered occupied, not interchangeable.
    pub(crate) fn new(
        account: i64,
        channel: i64,
        path: &str,
        size: u64,
        sha256: [u8; 32],
    ) -> Result<Self, E> {
        use re_teledrive_catalog as cat;
        if account <= 0
            || channel >= 0
            || size == 0
            || path.len() > 8192
            || !path.starts_with('/')
            || path == "/"
        {
            return Err(invalid());
        }
        let canonical = cat::normalize_path(path);
        if canonical != path
            || path[1..].split('/').any(|c| {
                c.is_empty()
                    || matches!(c, "." | "..")
                    || c.chars().any(|ch| ch.is_control() || ch == '\\')
            })
        {
            return Err(invalid());
        }
        let folded = cat::normalize_path(&canonical.to_uppercase());
        if folded.len() > 8192 || cat::within(&folded, "/TELEDRIVE BACKUPS") {
            return Err(invalid());
        }
        Ok(Self {
            account,
            channel,
            path: canonical,
            size,
            sha256,
        })
    }

    fn validate(&self) -> Result<(), E> {
        if Self::new(
            self.account,
            self.channel,
            &self.path,
            self.size,
            self.sha256,
        )? != *self
        {
            return Err(invalid());
        }
        Ok(())
    }
}

/// A durably recorded send intent. It does not establish delivery.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PendingPart {
    pub index: u64,
    pub count: u64,
    pub size: u64,
}

/// A durably acknowledged message with its immutable document identity.
/// Must be reverified against the bound Telegram channel before use.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct PartReceipt {
    pub index: u64,
    pub count: u64,
    pub size: u64,
    pub message_id: i32,
    pub document_id: i64,
}

/// The sequential progress known to the local journal.
#[derive(Default)]
pub(crate) struct Receipt {
    pub parts: Vec<PartReceipt>,
    pub pending: Option<PendingPart>,
    bytes: u64,
}

impl Receipt {
    /// Whether every expected part was acknowledged, with no pending intent.
    pub(crate) fn is_complete(&self) -> bool {
        self.pending.is_none()
            && self
                .parts
                .last()
                .is_some_and(|last| last.count == self.parts.len() as u64)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    key: UploadKey,
    event: Event,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields, tag = "event", rename_all = "snake_case")]
enum Event {
    Begin { part: PendingPart },
    Ack { message_id: i32, document_id: i64 },
    NotSent,
}

/// One open append-only journal. Any append error poisons the handle,
/// including when the write succeeded but the sync did not.
pub(crate) struct Journal {
    file: File,
    bytes: u64,
    state: State,
    chain: [u8; 32],
    poisoned: bool,
    // Only an intent issued through this live handle can be cleared by
    // not_sent; a restarted client cannot reuse that escape hatch.
    issued: HashSet<UploadKey>,
}

#[derive(Default)]
struct State {
    entries: HashMap<UploadKey, Receipt>,
    targets: HashMap<(i64, i64, String), usize>,
    messages: HashSet<(i64, i64, i32)>,
}

fn ordinary_file(meta: &fs::Metadata) -> Result<(), E> {
    if !meta.is_file() || meta.file_type().is_symlink() {
        return Err(invalid());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.mode() & 0o077 != 0 || meta.nlink() != 1 {
            return Err(invalid());
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const REPARSE_POINT: u32 = 0x0000_0400;
        if meta.file_attributes() & REPARSE_POINT != 0 {
            return Err(invalid());
        }
    }
    Ok(())
}

fn open_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    // On Windows use GENERIC_WRITE so FlushFileBuffers is supported.
    // The exclusive lock and validated seek to EOF retain append-only behavior.
    options.read(true).write(true);
    #[cfg(unix)]
    options.append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(OPEN_REPARSE_POINT);
    }
    options
}

// Detect accidental data corruption, including structurally valid changes to a
// receipt. This is NOT a MAC: the journal depends on the private profile
// trust boundary, and remote identity verification is always necessary.
fn checksum(previous: &[u8; 32], bytes: &[u8]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(previous);
    hash.update(bytes);
    hash.finalize().into()
}

fn encode(record: &Record, previous: &[u8; 32]) -> Result<(Vec<u8>, [u8; 32]), E> {
    let payload = serde_json::to_vec(record)?;
    let tag = checksum(previous, &payload);
    let mut output = Vec::with_capacity(66 + payload.len());
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in tag {
        output.push(HEX[usize::from(byte >> 4)]);
        output.push(HEX[usize::from(byte & 15)]);
    }
    output.push(b' ');
    output.extend(payload);
    output.push(b'\n');
    if output.len() as u64 > MAX_RECORD_BYTES {
        return Err(invalid());
    }
    Ok((output, tag))
}

fn decode(line: &[u8], previous: &[u8; 32]) -> Result<(Record, [u8; 32]), E> {
    if !(66..=MAX_RECORD_BYTES as usize).contains(&line.len())
        || line[64] != b' '
        || line.last() != Some(&b'\n')
    {
        return Err(invalid());
    }
    let mut tag = [0u8; 32];
    let digits = std::str::from_utf8(&line[..64]).map_err(|_| invalid())?;
    if !digits.is_ascii() {
        return Err(invalid());
    }
    for (i, byte) in tag.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&digits[i * 2..i * 2 + 2], 16).map_err(|_| invalid())?;
    }
    let body = &line[65..line.len() - 1];
    if tag != checksum(previous, body) {
        return Err(invalid());
    }
    let record = serde_json::from_slice(body).map_err(|_| invalid())?;
    Ok((record, tag))
}

impl Journal {
    /// Opens the local journal once for the current operation.
    ///
    /// Fails closed on malformed, oversized, truncated or unfamiliar records.
    /// Does not erase, reset, truncate or repair an existing journal.
    pub(crate) fn open(profile: &Path) -> Result<Self, E> {
        storage::private_dir(profile)?;
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if fs::symlink_metadata(profile)?.file_attributes() & 0x400 != 0 {
                return Err(invalid());
            }
        }
        let path = profile.join(NAME);
        let (mut file, created) = match fs::symlink_metadata(&path) {
            Ok(meta) => {
                ordinary_file(&meta)?;
                (open_options().open(&path)?, false)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                (open_options().create_new(true).open(&path)?, true)
            }
            Err(e) => return Err(e.into()),
        };
        ordinary_file(&file.metadata()?)?;
        FileExt::try_lock_exclusive(&file)?;
        if created {
            file.write_all(HEADER)?;
            file.sync_all()?;
            #[cfg(unix)]
            File::open(profile)?.sync_all()?;
        }
        let bytes = file.metadata()?.len();
        if bytes < HEADER.len() as u64 || bytes > MAX_BYTES {
            return Err(invalid());
        }

        // Read through the same locked handle (Windows lock ranges are
        // associated with handles, so do not read through a duplicate).
        file.seek(SeekFrom::Start(0))?;
        let mut reader = BufReader::new(&mut file);
        let mut header = [0_u8; HEADER.len()];
        reader.read_exact(&mut header)?;
        if header != HEADER {
            return Err(invalid());
        }
        let mut state = State::default();
        let mut chain: [u8; 32] = Sha256::digest(HEADER).into();

        let mut line = Vec::new();
        let mut seen = HEADER.len() as u64;
        while seen < bytes {
            line.clear();
            let n = (&mut reader)
                .take(MAX_RECORD_BYTES + 1)
                .read_until(b'\n', &mut line)?;
            if n == 0 || n as u64 > MAX_RECORD_BYTES {
                return Err(invalid());
            }
            seen = seen.checked_add(n as u64).ok_or_else(invalid)?;
            if seen > bytes {
                return Err(invalid());
            }
            let (record, tag) = decode(&line, &chain)?;
            state.validate_record(&record)?;
            state.apply(&record);
            chain = tag;
        }
        if !reader.fill_buf()?.is_empty() {
            return Err(invalid());
        }
        drop(reader);
        if file.metadata()?.len() != bytes {
            return Err(invalid());
        }
        Ok(Self {
            file,
            bytes,
            state,
            chain,
            poisoned: false,
            issued: HashSet::new(),
        })
    }

    /// The exact known progress for this path/content combination. A poisoned
    /// journal exposes no trustworthy progress and cannot be appended.
    pub(crate) fn lookup(&self, key: &UploadKey) -> Option<&Receipt> {
        if self.poisoned {
            None
        } else {
            self.state.entries.get(key)
        }
    }

    /// Detects existing attempted uploads of different content at the same
    /// path, including incomplete sends. Treat a positive result cautiously;
    /// old entries may refer to intentionally removed catalog files.
    pub(crate) fn has_other_receipt(&self, key: &UploadKey) -> bool {
        if self.poisoned {
            return true;
        }
        let target = (
            key.account,
            key.channel,
            re_teledrive_catalog::normalize_path(&key.path.to_uppercase()),
        );
        let here = usize::from(self.state.entries.contains_key(key));
        self.state.targets.get(&target).is_some_and(|n| *n > here)
    }

    fn append(&mut self, record: Record, reserve: u64) -> Result<(), E> {
        if self.poisoned {
            return Err(invalid());
        }
        self.state.validate_record(&record)?;
        let (line, tag) = encode(&record, &self.chain)?;
        let next = self
            .bytes
            .checked_add(line.len() as u64)
            .ok_or_else(invalid)?;
        if next.checked_add(reserve).is_none_or(|n| n > MAX_BYTES) {
            return Err("upload receipt journal is full".into());
        }
        // A failed write/sync may have changed the file. Never continue using
        // this handle, even when the previous in-memory state remains valid.
        self.poisoned = true;
        if self.file.metadata()?.len() != self.bytes
            || self.file.seek(SeekFrom::End(0))? != self.bytes
        {
            return Err(invalid());
        }
        self.file.write_all(&line)?;
        self.file.sync_all()?;
        self.bytes = next;
        self.state.apply(&record);
        self.chain = tag;
        self.poisoned = false;
        Ok(())
    }

    /// Persist and sync an intent before sending exactly one new part.
    /// Refuses duplicate, out-of-order or pending sends; reserves enough disk
    /// budget for its acknowledgement, so the configured size limit cannot
    /// strand the newly sent part.
    pub(crate) fn begin(
        &mut self,
        key: &UploadKey,
        index: u64,
        count: u64,
        size: u64,
    ) -> Result<(), E> {
        // Keep one active reservation per handle, so another new intent
        // cannot consume the configured journal budget reserved for its ack.
        if !self.issued.is_empty() {
            return Err("another upload part is awaiting acknowledgement".into());
        }
        let event = Event::Begin {
            part: PendingPart { index, count, size },
        };
        let max_ack = encode(
            &Record {
                key: key.clone(),
                event: Event::Ack {
                    message_id: i32::MAX,
                    document_id: i64::MIN,
                },
            },
            &self.chain,
        )?
        .0
        .len() as u64;
        self.append(
            Record {
                key: key.clone(),
                event,
            },
            max_ack,
        )?;
        self.issued.insert(key.clone());
        Ok(())
    }

    /// Persist and sync the observed remote identity for a pending part.
    /// The caller must have actually received this expected remote document.
    pub(crate) fn ack(
        &mut self,
        key: &UploadKey,
        message_id: i32,
        document_id: i64,
    ) -> Result<(), E> {
        self.append(
            Record {
                key: key.clone(),
                event: Event::Ack {
                    message_id,
                    document_id,
                },
            },
            0,
        )?;
        self.issued.remove(key);
        Ok(())
    }
    /// Release the in-memory reservation for an unrecoverable uncertain part
    /// so later unrelated files can proceed. The durable pending intent stays
    /// on disk and in memory so this key can never be cleared by `not_sent`
    /// or resent.
    pub(crate) fn abandon_pending(&mut self, key: &UploadKey) {
        self.issued.remove(key);
    }

    /// Clear a pending intent ONLY when the transport explicitly proves
    /// that this attempted part was not accepted. Timeout, disconnected or
    /// otherwise ambiguous replies do not count as proof. Existing confirmed
    /// parts remain, and a subsequent attempt must use the next same index.
    pub(crate) fn not_sent(&mut self, key: &UploadKey) -> Result<(), E> {
        if !self.issued.contains(key) {
            return Err(invalid());
        }
        self.append(
            Record {
                key: key.clone(),
                event: Event::NotSent,
            },
            0,
        )?;
        self.issued.remove(key);
        Ok(())
    }
}

impl State {
    fn validate_record(&self, r: &Record) -> Result<(), E> {
        let key = &r.key;
        key.validate()?;
        let old = self.entries.get(key);
        match r.event {
            Event::Begin { part } => {
                let previous = old.and_then(|p| p.parts.last());
                let index = old.map_or(0, |p| p.parts.len() as u64);
                let transferred = old.map_or(0, |p| p.bytes);
                let delivered = transferred.checked_add(part.size).ok_or_else(invalid)?;
                if old.is_some_and(|p| p.pending.is_some() || p.is_complete())
                    || (old.is_none() && self.entries.len() >= MAX_KEYS)
                    || part.count == 0
                    || part.count > MAX_PARTS
                    || part.index != index
                    || index >= part.count
                    || previous.is_some_and(|p| p.count != part.count)
                    || part.size == 0
                    || delivered > key.size
                {
                    return Err(invalid());
                }
                // Require an exact logical length at the final part; all
                // remaining nonfinal parts must contain at least one byte.
                let left = part.count - index - 1;
                let remaining = key.size - delivered;
                if (left == 0 && remaining != 0) || remaining < left {
                    return Err(invalid());
                }
            }
            Event::NotSent => {
                if old.is_none_or(|p| p.pending.is_none()) {
                    return Err(invalid());
                }
            }
            Event::Ack {
                message_id,
                document_id,
            } => {
                if message_id <= 0
                    || document_id == 0
                    || old.is_none_or(|p| p.pending.is_none())
                    || self
                        .messages
                        .contains(&(key.account, key.channel, message_id))
                {
                    return Err(invalid());
                }
            }
        }
        Ok(())
    }

    // Validation and durable append must already have succeeded.
    fn apply(&mut self, r: &Record) {
        let key = &r.key;
        match r.event {
            Event::Begin { part } => {
                if !self.entries.contains_key(key) {
                    *self
                        .targets
                        .entry((
                            key.account,
                            key.channel,
                            re_teledrive_catalog::normalize_path(&key.path.to_uppercase()),
                        ))
                        .or_default() += 1;
                }
                self.entries.entry(key.clone()).or_default().pending = Some(part);
            }
            Event::NotSent => {
                let progress = self.entries.get_mut(key).expect("validated upload key");
                progress.pending = None;
                if progress.parts.is_empty() {
                    self.entries.remove(key);
                    let target = (
                        key.account,
                        key.channel,
                        re_teledrive_catalog::normalize_path(&key.path.to_uppercase()),
                    );
                    let count = self.targets.get_mut(&target).expect("validated target");
                    *count -= 1;
                    if *count == 0 {
                        self.targets.remove(&target);
                    }
                }
            }
            Event::Ack {
                message_id,
                document_id,
            } => {
                let progress = self.entries.get_mut(key).expect("validated upload key");
                let part = progress.pending.take().expect("validated pending intent");
                progress.bytes += part.size; // bounded by validated logical size
                progress.parts.push(PartReceipt {
                    index: part.index,
                    count: part.count,
                    size: part.size,
                    message_id,
                    document_id,
                });
                self.messages.insert((key.account, key.channel, message_id));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile() -> tempfile::TempDir {
        let t = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(t.path(), fs::Permissions::from_mode(0o700)).unwrap();
        }
        t
    }
    fn key(path: &str, size: u64, byte: u8) -> UploadKey {
        UploadKey::new(1, -100123, path, size, [byte; 32]).unwrap()
    }

    #[test]
    fn interrupted_intent_is_not_resent_after_reopen() {
        let dir = profile();
        let k = key("/Album/one.bin", 7, 42);
        {
            let mut j = Journal::open(dir.path()).unwrap();
            j.begin(&k, 0, 2, 5).unwrap();
            j.ack(&k, 12, 101).unwrap();
            j.begin(&k, 1, 2, 2).unwrap();
        }
        let mut j = Journal::open(dir.path()).unwrap();
        let p = j.lookup(&k).unwrap();
        assert_eq!(p.parts[0].document_id, 101);
        assert!(p.pending.is_some());
        assert!(!p.is_complete());
        assert!(j.begin(&k, 1, 2, 2).is_err());
        assert!(j.not_sent(&k).is_err());
        assert!(j.begin(&k, 0, 2, 5).is_err());
        assert_ne!(j.lookup(&k).unwrap().pending.unwrap().size, 0);
    }

    #[test]
    fn completed_receipts_are_preserved_and_bound_to_content_and_account() {
        let dir = profile();
        let k = key("/Album/photo.png", 8, 7);
        {
            let mut j = Journal::open(dir.path()).unwrap();
            j.begin(&k, 0, 1, 8).unwrap();
            j.ack(&k, 55, -1234).unwrap();
        }
        let mut j = Journal::open(dir.path()).unwrap();
        assert!(j.lookup(&k).unwrap().is_complete());
        assert!(j.begin(&k, 0, 1, 8).is_err());
        for other in [
            key("/Album/photo.png", 8, 9),
            key("/Album/photo.png", 9, 7),
            UploadKey::new(2, -100123, "/Album/photo.png", 8, [7; 32]).unwrap(),
            UploadKey::new(1, -100124, "/Album/photo.png", 8, [7; 32]).unwrap(),
            key("/Album/other.png", 8, 7),
        ] {
            assert!(j.lookup(&other).is_none());
        }
        assert!(j.has_other_receipt(&key("/album/PHOTO.PNG", 8, 9)));
        assert!(j.lookup(&key("/album/PHOTO.PNG", 8, 7)).is_none());
        assert!(j.has_other_receipt(&key("/album/PHOTO.PNG", 8, 7)));
    }

    #[test]
    fn rejects_invalid_lengths_and_duplicate_messages() {
        let dir = profile();
        let k = key("/part", 10, 1);
        let mut j = Journal::open(dir.path()).unwrap();
        assert!(j.begin(&k, 0, 1, 9).is_err());
        assert!(j.begin(&k, 0, 2, 10).is_err());
        assert!(j.begin(&k, 1, 2, 5).is_err());
        j.begin(&k, 0, 2, 5).unwrap();
        assert!(j.begin(&key("/other", 1, 1), 0, 1, 1).is_err());
        assert!(j.ack(&k, 0, 42).is_err());
        assert!(j.ack(&k, 11, 0).is_err());
        j.ack(&k, 11, 42).unwrap();
        assert!(j.begin(&k, 1, 3, 1).is_err());
        j.begin(&k, 1, 2, 5).unwrap();
        assert!(j.ack(&k, 11, 43).is_err());
        j.ack(&k, 12, 43).unwrap();
        assert!(j.lookup(&k).unwrap().is_complete());
        let second = key("/second", 1, 2);
        j.begin(&second, 0, 1, 1).unwrap();
        assert!(j.ack(&second, 11, 42).is_err());
    }

    #[test]
    fn torn_or_modified_tail_fails_closed_without_resetting() {
        for bad_tail in [
            b"torn record".as_slice(),
            b"0000000000000000 {}\n".as_slice(),
        ] {
            let dir = profile();
            let k = key("/file.bin", 8, 2);
            {
                let mut j = Journal::open(dir.path()).unwrap();
                j.begin(&k, 0, 1, 8).unwrap();
            }
            let path = dir.path().join(NAME);
            fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap()
                .write_all(bad_tail)
                .unwrap();
            let before = fs::read(&path).unwrap();
            assert!(Journal::open(dir.path()).is_err());
            assert_eq!(fs::read(&path).unwrap(), before);
        }
    }

    #[test]
    fn only_a_definite_not_sent_result_reopens_a_pending_index() {
        let dir = profile();
        let k = key("/file", 3, 4);
        {
            let mut j = Journal::open(dir.path()).unwrap();
            assert!(j.not_sent(&k).is_err());
            j.begin(&k, 0, 2, 1).unwrap();
            j.not_sent(&k).unwrap();
            assert!(j.lookup(&k).is_none());
            j.begin(&k, 0, 2, 1).unwrap();
            j.ack(&k, 11, 100).unwrap();
            j.begin(&k, 1, 2, 2).unwrap();
            j.not_sent(&k).unwrap();
        }
        let mut j = Journal::open(dir.path()).unwrap();
        assert_eq!(j.lookup(&k).unwrap().parts.len(), 1);
        assert!(j.lookup(&k).unwrap().pending.is_none());
        j.begin(&k, 1, 2, 2).unwrap();
        j.ack(&k, 12, 101).unwrap();
        assert!(j.lookup(&k).unwrap().is_complete());
        assert!(j.not_sent(&k).is_err());
    }

    #[test]
    fn journal_replays_2107_acknowledged_files_without_changing_them() {
        let dir = profile();
        {
            let mut j = Journal::open(dir.path()).unwrap();
            for i in 1..=2107i32 {
                let k = key(&format!("/large/sub{}/file-{i}", i % 2), 5_874_000, 1);
                j.begin(&k, 0, 1, 5_874_000).unwrap();
                j.ack(&k, i, i64::from(i) + 10_000).unwrap();
            }
        }
        let j = Journal::open(dir.path()).unwrap();
        for i in 1..=2107i32 {
            let k = key(&format!("/large/sub{}/file-{i}", i % 2), 5_874_000, 1);
            let r = j.lookup(&k).unwrap();
            assert!(r.is_complete());
            assert_eq!(r.parts[0].message_id, i);
        }
        assert!(fs::metadata(dir.path().join(NAME)).unwrap().len() < 3 * 1024 * 1024);
    }

    #[test]
    fn deleting_an_entire_middle_record_breaks_the_chain() {
        let dir = profile();
        let k = key("/file", 2, 3);
        {
            let mut j = Journal::open(dir.path()).unwrap();
            j.begin(&k, 0, 2, 1).unwrap();
            j.ack(&k, 1, 11).unwrap();
            j.begin(&k, 1, 2, 1).unwrap();
            j.ack(&k, 2, 12).unwrap();
        }
        let path = dir.path().join(NAME);
        let bytes = fs::read(&path).unwrap();
        let mut lines = bytes.split_inclusive(|b| *b == b'\n').collect::<Vec<_>>();
        lines.drain(1..=2);
        let damaged = lines.concat();
        fs::write(&path, &damaged).unwrap();
        assert!(Journal::open(dir.path()).is_err());
        assert_eq!(fs::read(path).unwrap(), damaged);
    }

    #[cfg(unix)]
    #[test]
    fn journal_rejects_links_and_nonprivate_files() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = profile();
        let other = dir.path().join("other");
        fs::write(&other, b"leave unchanged").unwrap();
        let path = dir.path().join(NAME);
        symlink(&other, &path).unwrap();
        assert!(Journal::open(dir.path()).is_err());
        fs::remove_file(&path).unwrap();
        drop(Journal::open(dir.path()).unwrap());
        fs::hard_link(&path, dir.path().join("alias")).unwrap();
        assert!(Journal::open(dir.path()).is_err());
        fs::remove_file(dir.path().join("alias")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(Journal::open(dir.path()).is_err());
        assert_eq!(fs::read(other).unwrap(), b"leave unchanged");
    }

    #[test]
    fn abandoned_pending_blocks_same_key_but_allows_next_file() {
        let dir = profile();
        let k1 = key("/first.bin", 4, 1);
        let k2 = key("/second.bin", 5, 2);
        {
            let mut j = Journal::open(dir.path()).unwrap();
            j.begin(&k1, 0, 1, 4).unwrap();
            assert!(j.begin(&k2, 0, 1, 5).is_err());
            j.abandon_pending(&k1);
            assert!(j.not_sent(&k1).is_err());
            assert!(j.begin(&k1, 0, 1, 4).is_err());
            assert!(j.lookup(&k1).unwrap().pending.is_some());
            j.begin(&k2, 0, 1, 5).unwrap();
            j.ack(&k2, 21, 2001).unwrap();
        }
        let mut j = Journal::open(dir.path()).unwrap();
        assert!(j.lookup(&k1).unwrap().pending.is_some());
        assert!(!j.lookup(&k1).unwrap().is_complete());
        assert!(j.begin(&k1, 0, 1, 4).is_err());
        assert!(j.not_sent(&k1).is_err());
        assert!(j.lookup(&k2).unwrap().is_complete());
        assert_eq!(j.lookup(&k2).unwrap().parts[0].message_id, 21);
    }

    #[test]
    fn local_target_and_digest_are_never_taken_from_catalog_rows() {
        assert!(UploadKey::new(0, -100123, "/file", 1, [0; 32]).is_err());
        assert!(UploadKey::new(1, 100123, "/file", 1, [0; 32]).is_err());
        for path in [
            "/",
            "/../file",
            "/Back\\file",
            "/TeleDrive Backups/file",
            "/x//file",
        ] {
            assert!(UploadKey::new(1, -100123, path, 1, [0; 32]).is_err());
        }
    }
}
