//! Bounded import of a selected directory into the local or Telegram drive.
//! Native callers supply capabilities (regular open handles) rather than ambient source paths.
use crate::{E, storage};
use re_teledrive_catalog as cat;
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs::{File, Metadata},
    io::SeekFrom,
    path::Path,
};
use tempfile::{NamedTempFile, TempPath};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufReader};
use uuid::Uuid;

pub const LOCAL_FOLDER_MAX_ENTRIES: usize = 250_000;
pub const LOCAL_FOLDER_MAX_DEPTH: usize = 128;
// A physical Telegram document must fit every account tier. A logical file can span documents.
pub(crate) const DOCUMENT_BYTES: u64 = 1900 * 1024 * 1024;
const MAX_SEGMENTS: u64 = 65_536;
pub const MAX_SELECTION_METADATA: usize = 64 * 1024 * 1024;

pub struct SelectedSource {
    seen: Metadata,
    open: Opener,
}
enum Opener {
    Pinned(File),
    Deferred(Box<dyn FnOnce() -> std::io::Result<File> + Send + Sync>),
}
impl SelectedSource {
    pub fn new(
        seen: Metadata,
        open: impl FnOnce() -> std::io::Result<File> + Send + Sync + 'static,
    ) -> Self {
        Self {
            seen,
            open: Opener::Deferred(Box::new(open)),
        }
    }
    pub fn from_file(file: File) -> std::io::Result<Self> {
        Ok(Self {
            seen: file.metadata()?,
            open: Opener::Pinned(file),
        })
    }
    pub fn open(self) -> std::io::Result<File> {
        match self.open {
            Opener::Pinned(file) => Ok(file),
            Opener::Deferred(open) => open(),
        }
    }
}
const MAX_CATALOG_PATH_BYTES: usize = 8192;
const COPY_BUFFER: usize = 256 * 1024;

pub struct LocalFolderTree {
    /// The selected directory's name, not a path.
    pub root: String,
    /// Entries beneath the root. Parents must be explicit and the order is immaterial.
    pub entries: Vec<LocalFolderEntry>,
}

pub enum LocalFolderEntry {
    Directory {
        components: Vec<String>,
    },
    File {
        components: Vec<String>,
        source: SelectedSource,
        expected_len: u64,
    },
}
impl LocalFolderEntry {
    fn components(&self) -> &[String] {
        match self {
            Self::Directory { components } | Self::File { components, .. } => components,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LocalFolderImportReport {
    /// Includes the selected root, even when empty.
    pub folders: usize,
    pub files: usize,
    /// The Telegram queue cannot send empty documents. Offline imports retain them.
    pub skipped_empty: usize,
    pub duplicates: usize,
    /// Newly cataloged files whose bytes were all already present and verified.
    pub recovered: usize,
    pub conflicts: usize,
    pub unverified: usize,
    pub reused_folders: usize,
    /// Exact file bytes copied; directories contribute no bytes.
    pub bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum LocalFolderImportError {
    /// The destination already has the selected name or descendants.
    DestinationConflict,
    /// Telegram may have accepted files before the catalog was confirmed.
    RemoteUnverified,
    TransferNotSent,
    TransportDetail {
        diagnostic: &'static str,
        reason: Box<LocalFolderImportError>,
    },
    SourceUnavailable,
    ReceiptUnavailable,
    WaitElapsed {
        seconds: u64,
    },
    /// Complete local receipts, but publication is deferred or not confirmed.
    PendingIndex {
        files: usize,
        reason: Box<LocalFolderImportError>,
        index_unverified: bool,
    },
    AtFile {
        number: usize,
        total: usize,
        reason: Box<LocalFolderImportError>,
    },
    Wait {
        seconds: u64,
    },
    Partial {
        files: usize,
        folders: usize,
        reason: Box<LocalFolderImportError>,
    },
    RemoteFileLimit,
    RemoteEmptyFile,
    CatalogCapacity,
    LocalCatalogCapacity,
    /// Catalog publication may have happened; reopen to check before retrying.
    PublicationUnverified,
}
impl std::fmt::Display for LocalFolderImportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Wait { seconds } => {
                return write!(
                    f,
                    "Telegram requested a wait of {seconds} seconds; no retry was sent"
                );
            }
            Self::Partial {
                files,
                folders,
                reason,
            } => {
                return write!(
                    f,
                    "Confirmed in the catalog: {files} files, {folders} folders. {reason}"
                );
            }
            Self::WaitElapsed { seconds } => {
                return write!(
                    f,
                    "Telegram paused the upload for {seconds}s; the wait has elapsed"
                );
            }
            Self::PendingIndex {
                files,
                reason,
                index_unverified,
            } => {
                return write!(
                    f,
                    "{files} files have upload receipts but catalog publication {}. {reason}",
                    if *index_unverified {
                        "could not be confirmed"
                    } else {
                        "is deferred"
                    }
                );
            }
            Self::AtFile {
                number,
                total,
                reason,
            } => return write!(f, "File {number}/{total}: {reason}"),
            Self::TransportDetail { diagnostic, reason } => {
                return write!(f, "{diagnostic}: {reason}");
            }
            Self::SourceUnavailable => "could not read or stage that selected file",
            Self::ReceiptUnavailable => {
                "could not update the local transfer journal; no automatic resend"
            }
            Self::TransferNotSent => "the document was not sent; the transfer stopped",
            Self::LocalCatalogCapacity => "the local catalog would exceed its stable storage limit",
            Self::CatalogCapacity => {
                "the selected upload would exceed the safely verifiable channel history"
            }
            Self::RemoteUnverified => "check the channel and refresh before retrying",
            Self::RemoteEmptyFile => "Telegram cannot upload an empty document",
            Self::RemoteFileLimit => "this client cannot represent that many segments",
            Self::DestinationConflict => "the destination already contains this name or subtree",
            Self::PublicationUnverified => {
                "folder catalog publication unverified; reopen the profile before retrying"
            }
        })
    }
}
impl std::error::Error for LocalFolderImportError {}

/// The existing native upload name rules also apply to each tree component.
/// The catalog compares canonical NFC/trimmed names but stores their display spelling.
pub fn valid_local_folder_component(name: &str) -> bool {
    !name.trim().is_empty()
        && name.len() <= 255
        && !matches!(name.trim(), "." | "..")
        && !name
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\'))
}

struct Payload {
    id: String,
    source: SelectedSource,
    expected: u64,
}

pub(crate) struct Plan {
    records: Vec<cat::TeleFile>,
    payloads: Vec<Payload>,
    pub(crate) report: LocalFolderImportReport,
    pub(crate) checks: Vec<ExistingCheck>,
}
pub(crate) struct ExistingCheck {
    pub row: cat::TeleFile,
    source: Payload,
}
impl ExistingCheck {
    pub async fn local_hash(self) -> Result<[u8; 32], E> {
        let payload = self.source;
        let seen = payload.source.seen.clone();
        let mut src = tokio::fs::File::from_std(
            tokio::task::spawn_blocking(move || payload.source.open()).await??,
        );
        let before = src.metadata().await?;
        source_unchanged(&seen, &before, payload.expected)?;
        src.seek(SeekFrom::Start(0)).await?;
        let mut reader = src.take(payload.expected.saturating_add(1));
        let mut hash = Sha256::new();
        let mut n = 0u64;
        let mut buf = vec![0u8; COPY_BUFFER];
        loop {
            let k = reader.read(&mut buf).await?;
            if k == 0 {
                break;
            }
            n = n.checked_add(k as u64).ok_or("source grew")?;
            hash.update(&buf[..k]);
        }
        if n != payload.expected {
            return Err("source byte count changed".into());
        }
        source_unchanged(
            &before,
            &reader.into_inner().metadata().await?,
            payload.expected,
        )?;
        Ok(hash.finalize().into())
    }
}

/// Conservative portable key: two spellings which compare equal when
/// uppercased cannot be added as separate Windows-facing names. Normalize
/// again in case the uppercase mapping introduced a decomposed sequence.
pub(crate) fn portable_path_key(path: &str) -> String {
    cat::normalize_path(&cat::normalize_path(path).to_uppercase())
}

fn reserved_backup_path(path: &str) -> bool {
    cat::within(&portable_path_key(path), "/TELEDRIVE BACKUPS")
}

pub(crate) fn ordinary_destination(files: &[cat::TeleFile], id: Option<&str>) -> Result<String, E> {
    let Some(id) = id else {
        return Ok("/".into());
    };
    if id.is_empty() || id.len() > 4096 {
        return Err("invalid destination folder identity".into());
    }
    let mut matches = files.iter().filter(|f| f.id() == id);
    let folder = matches.next().ok_or("destination folder not found")?;
    if matches.next().is_some()
        || !folder.active()
        || !folder.is_dir()
        || folder.is_backup()
        || folder.is_encrypted()
        || !valid_local_folder_component(folder.name())
    {
        return Err("destination is not an ordinary writable folder".into());
    }
    let path = folder.full_path();
    if path == "/" || path.len() > MAX_CATALOG_PATH_BYTES || reserved_backup_path(&path) {
        return Err("destination is not an ordinary writable folder".into());
    }

    // A stale/ambiguous item's ID must not permit writes into a deleted,
    // archived, or missing ancestor through an orphaned directory record.
    let key = portable_path_key(&path);
    let mut expected = HashSet::new();
    let mut p = key.as_str();
    loop {
        expected.insert(p);
        p = p.rsplit_once('/').map_or("", |(parent, _)| parent);
        if p.is_empty() {
            break;
        }
    }
    for f in files {
        // In a valid model, every directory in the selected path is the
        // unique ordinary active catalog row for that canonical path.
        if !f.is_dir() && f.name().is_empty() {
            continue;
        }
        let full = portable_path_key(&f.full_path());
        if cat::within(&key, &full) && full != "/" {
            if !f.is_dir()
                || !f.active()
                || f.is_backup()
                || f.is_encrypted()
                || !valid_local_folder_component(f.name())
                || !expected.remove(full.as_str())
            {
                return Err("destination hierarchy is ambiguous or read-only".into());
            }
        }
    }
    if !expected.is_empty() {
        return Err("destination hierarchy is incomplete".into());
    }
    Ok(path)
}

fn add_component(parent: &str, name: &str) -> Result<String, E> {
    if !valid_local_folder_component(name) {
        return Err("invalid folder import name or component".into());
    }
    let path = cat::join_path(parent, name);
    if path.len() > MAX_CATALOG_PATH_BYTES || reserved_backup_path(&path) {
        return Err("folder import path is too long or reserved".into());
    }
    Ok(path)
}

fn observed_source(meta: &Metadata, expected: u64) -> Result<(), E> {
    if !meta.is_file() || meta.len() != expected {
        return Err("folder import source is not the expected regular file".into());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // A source preflight already excludes reparse points. An opened
        // reparse-point handle is not a regular payload, either.
        if meta.file_attributes() & 0x0400 != 0 {
            return Err("folder import source is a reparse point".into());
        }
    }
    // Don't silently waive change detection if this filesystem cannot
    // supply an ordinary modification timestamp.
    meta.modified()?;
    Ok(())
}

fn source_unchanged(before: &Metadata, after: &Metadata, expected: u64) -> Result<(), E> {
    observed_source(after, expected)?;
    if before.modified()? != after.modified()? {
        return Err("folder import source changed while copying".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (
            before.dev(),
            before.ino(),
            before.ctime(),
            before.ctime_nsec(),
        ) != (after.dev(), after.ino(), after.ctime(), after.ctime_nsec())
        {
            return Err("folder import source changed while copying".into());
        }
    }
    Ok(())
}

fn directory_record(parent: &str, name: &str, now: u64) -> cat::TeleFile {
    let mut record = cat::folder_record(parent, name, "local", now);
    // Catalog IDs/paths are canonical; display spelling remains as selected.
    record.set("name", name);
    record
}

pub(crate) fn file_record(
    parent: &str,
    name: &str,
    id: &str,
    size: u64,
    now: u64,
) -> cat::TeleFile {
    let mut record = cat::TeleFile(serde_json::Map::new());
    record.set("id", id);
    record.set("name", name);
    record.set("folderPath", parent);
    record.set("size", size);
    record.set(
        "mime",
        mime_guess::from_path(name).first_or_octet_stream().as_ref(),
    );
    record.set("uploadedAt", now);
    record.set("channelId", "local");
    record.set("messageId", 0);
    record.set("nativeBlob", id);
    for key in ["starred", "archived", "trashed"] {
        record.set(key, false);
    }
    record
}

pub(crate) fn plan(
    files: &[cat::TeleFile],
    target_id: Option<&str>,
    tree: LocalFolderTree,
    now: u64,
) -> Result<Plan, E> {
    if tree.entries.len() >= LOCAL_FOLDER_MAX_ENTRIES {
        return Err("folder import has too many entries".into());
    }
    let destination = ordinary_destination(files, target_id)?;
    let root_path = add_component(&destination, &tree.root)?;
    let root_key = portable_path_key(&root_path);
    if files.iter().any(|f| {
        // Include hidden/archived/trashed records and orphaned descendants.
        // Never merge them into the new tree or replace anything by name.
        cat::within(&portable_path_key(&f.full_path()), &root_key)
            || cat::within(&portable_path_key(f.folder_path()), &root_key)
    }) {
        return Err(LocalFolderImportError::DestinationConflict.into());
    }

    let mut report = LocalFolderImportReport {
        folders: 1,
        ..Default::default()
    };
    let mut directories = HashSet::new();
    let mut paths = HashSet::new();
    for entry in &tree.entries {
        let parts = entry.components();
        if parts.is_empty() || parts.len() >= LOCAL_FOLDER_MAX_DEPTH {
            return Err("invalid folder import depth".into());
        }
        let mut path = root_path.clone();
        for part in parts {
            path = add_component(&path, part)?;
        }
        if !paths.insert(portable_path_key(&path)) {
            return Err("the folder import contains conflicting names".into());
        }
        match entry {
            LocalFolderEntry::Directory { components } => {
                directories.insert(components.as_slice());
                report.folders += 1;
            }
            LocalFolderEntry::File { expected_len, .. } => {
                report.bytes = report
                    .bytes
                    .checked_add(*expected_len)
                    .ok_or("folder import exceeds its byte limit")?;
                report.files += 1;
            }
        }
    }
    for entry in &tree.entries {
        let parts = entry.components();
        if parts.len() > 1 && !directories.contains(&parts[..parts.len() - 1]) {
            return Err("folder import is missing an exact parent directory".into());
        }
    }

    let existing_ids = files.iter().map(cat::TeleFile::id).collect::<HashSet<_>>();
    let existing_blob_ids = files
        .iter()
        .map(|f| f.text("nativeBlob"))
        .collect::<HashSet<_>>();
    let mut new_ids = HashSet::<String>::new();
    let mut records = Vec::with_capacity(tree.entries.len() + 1);
    let root = directory_record(&destination, &tree.root, now);
    if existing_ids.contains(root.id()) {
        return Err("the folder import would reuse an existing item identity".into());
    }
    new_ids.insert(root.id().to_owned());
    records.push(root);

    let mut entries = tree.entries;
    entries.sort_by(|a, b| {
        let a = a.components();
        let b = b.components();
        a.len().cmp(&b.len()).then_with(|| a.cmp(b))
    });

    let mut payloads = Vec::with_capacity(report.files);
    for entry in entries {
        let (components, source) = match entry {
            LocalFolderEntry::Directory { components } => (components, None),
            LocalFolderEntry::File {
                components,
                source,
                expected_len,
            } => (components, Some((source, expected_len))),
        };
        let (name, parent_parts) = components
            .split_last()
            .ok_or("invalid folder import entry")?;
        let mut parent = root_path.clone();
        for component in parent_parts {
            parent = cat::join_path(&parent, component);
        }
        let record = if let Some((mut handle, expected)) = source {
            let id = Uuid::new_v4().to_string();
            if existing_blob_ids.contains(id.as_str()) {
                return Err("the folder import would reuse an existing object identity".into());
            }
            // An explicit held capability still names the same file after a rename.
            // A deferred capability instead retains the metadata captured by the walker.
            if let Opener::Pinned(f) = &handle.open {
                handle.seen = f.metadata()?;
            }
            observed_source(&handle.seen, expected)?;
            let record = file_record(&parent, name, &id, expected, now);
            payloads.push(Payload {
                id,
                source: handle,
                expected,
            });
            record
        } else {
            directory_record(&parent, name, now)
        };
        if existing_ids.contains(record.id()) || !new_ids.insert(record.id().to_owned()) {
            return Err("the folder import would reuse an existing item identity".into());
        }
        records.push(record);
    }
    Ok(Plan {
        checks: Vec::new(),
        records,
        payloads,
        report,
    })
}

/// Plan a new selection against only its validated destination ancestors, then reconcile
/// exact paths against *all* rows, including otherwise-hidden catalog items.
pub(crate) fn resume_plan(
    files: &[cat::TeleFile],
    target: Option<&str>,
    tree: LocalFolderTree,
    now: u64,
    channel: &str,
) -> Result<Plan, E> {
    let dest = ordinary_destination(files, target)?;
    let ancestors: Vec<_> = files
        .iter()
        .filter(|r| cat::within(&dest, &r.full_path()))
        .cloned()
        .collect();
    if ancestors.iter().any(|r| !compatible(r, channel)) {
        return Err(LocalFolderImportError::DestinationConflict.into());
    }
    let draft = plan(&ancestors, target, tree, now)?;
    draft.reconcile(files, channel)
}
pub(crate) fn compatible(row: &cat::TeleFile, channel: &str) -> bool {
    row.active()
        && !row.is_backup()
        && !row.is_encrypted()
        && !row.flag("hidden")
        && !row.flag("protected")
        && !row.flag("noForwards")
        && !row.flag("restricted")
        && row.text("channelId") == channel
        && valid_local_folder_component(row.name())
        && [
            "trashed",
            "archived",
            "hidden",
            "protected",
            "noForwards",
            "restricted",
        ]
        .iter()
        .all(|k| row.0.get(*k).is_none_or(serde_json::Value::is_boolean))
        && row.0.get("enc").is_none_or(serde_json::Value::is_null)
}
impl Plan {
    pub(crate) fn reconcile(mut self, files: &[cat::TeleFile], channel: &str) -> Result<Self, E> {
        use std::collections::{HashMap, HashSet};
        let mut index = HashMap::<String, Vec<&cat::TeleFile>>::new();
        let mut parents = HashSet::<String>::new();
        let mut catalog_ids = HashSet::new();
        let mut repeated_ids = HashSet::new();
        for f in files {
            if !catalog_ids.insert(f.id()) {
                repeated_ids.insert(f.id());
            }
            index
                .entry(portable_path_key(&f.full_path()))
                .or_default()
                .push(f);
            let mut p = portable_path_key(f.folder_path());
            while p != "/" && !p.is_empty() {
                if !parents.insert(p.clone()) {
                    break;
                }
                let i = p.rfind('/').unwrap_or(0);
                p.truncate(i);
            }
        }
        let mut pending = self
            .payloads
            .into_iter()
            .map(|p| (p.id.clone(), p))
            .collect::<HashMap<_, _>>();
        let mut kept = Vec::new();
        let mut payloads = Vec::new();
        let mut blocked = HashSet::new();
        let total = self.records.len();
        for (i, row) in self.records.into_iter().enumerate() {
            let key = portable_path_key(&row.full_path());
            let parent = portable_path_key(row.folder_path());
            let matches = index.get(&key).map(Vec::as_slice).unwrap_or(&[]);
            let mut payload = pending.remove(row.id());
            let clash = blocked.contains(&parent)
                || matches.len() > 1
                || matches.first().is_some_and(|r| {
                    !compatible(r, channel)
                        || r.name() != row.name()
                        || r.folder_path() != row.folder_path()
                        || r.is_dir() != row.is_dir()
                        || repeated_ids.contains(r.id())
                })
                || (matches.is_empty()
                    && (parents.contains(&key) || catalog_ids.contains(row.id())));
            if clash {
                if row.is_dir() && i == 0 {
                    return Err(LocalFolderImportError::DestinationConflict.into());
                }
                if row.is_dir() {
                    blocked.insert(key);
                    self.report.folders -= 1;
                } else {
                    self.report.files -= 1;
                    self.report.bytes -= row.number("size");
                }
                self.report.conflicts += 1;
                continue;
            }
            if let [existing] = matches {
                if row.is_dir() {
                    self.report.folders -= 1;
                    self.report.reused_folders += 1;
                } else {
                    self.report.files -= 1;
                    self.report.bytes -= row.number("size");
                    if !existing.0.get("size").is_some_and(|v| v.is_u64()) {
                        self.report.unverified += 1;
                    } else if existing.number("size") != row.number("size") {
                        self.report.conflicts += 1;
                    } else {
                        self.checks.push(ExistingCheck {
                            row: (*existing).clone(),
                            source: payload.take().ok_or("no source capability")?,
                        });
                    }
                }
                continue;
            }
            if let Some(p) = payload {
                payloads.push(p);
            }
            kept.push(row);
        }
        if !pending.is_empty() || kept.len() > total {
            return Err("invalid reconciliation".into());
        }
        self.records = kept;
        self.payloads = payloads;
        Ok(self)
    }
    pub(crate) fn is_empty(&self) -> bool {
        self.records.is_empty()
    }
}

pub(crate) struct StagedFolder {
    records: Vec<cat::TeleFile>,
    report: LocalFolderImportReport,
}
impl StagedFolder {
    pub(crate) fn count(&self) -> usize {
        self.records.len()
    }

    pub(crate) fn into_catalog_additions(self) -> (Vec<cat::TeleFile>, LocalFolderImportReport) {
        (self.records, self.report)
    }
}

fn ordinary_private_object_dir(path: &Path) -> Result<(), E> {
    storage::private_dir(path)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if std::fs::symlink_metadata(path)?.file_attributes() & 0x0400 != 0 {
            return Err("folder import requires ordinary private object storage".into());
        }
    }
    Ok(())
}
async fn stage_payload(payload: Payload, dir: &Path) -> Result<(String, TempPath, [u8; 32]), E> {
    let staged = NamedTempFile::new_in(dir).map_err(|_| "cannot stage a private folder payload")?;
    let seen = payload.source.seen.clone();
    let mut source = tokio::fs::File::from_std(
        tokio::task::spawn_blocking(move || payload.source.open()).await??,
    );
    let before = source.metadata().await?;
    source_unchanged(&seen, &before, payload.expected)?;
    source.seek(SeekFrom::Start(0)).await?;
    let mut reader =
        BufReader::with_capacity(COPY_BUFFER, source.take(payload.expected.saturating_add(1)));
    let mut destination = tokio::fs::File::from_std(
        staged
            .reopen()
            .map_err(|_| "cannot reopen the private temporary payload")?,
    );
    let mut hash = Sha256::new();
    let mut bytes = 0u64;
    let mut buf = vec![0u8; COPY_BUFFER];
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
        destination.write_all(&buf[..n]).await?;
        bytes = bytes.checked_add(n as u64).ok_or("source size changed")?;
    }
    if bytes != payload.expected {
        return Err("folder import source changed size while copying".into());
    }
    let after = reader.into_inner().into_inner().metadata().await?;
    source_unchanged(&before, &after, payload.expected)?;
    destination.flush().await?;
    destination.sync_all().await?;
    Ok((payload.id, staged.into_temp_path(), hash.finalize().into()))
}
/// Only newly generated rows travel with the staged bytes. The existing
/// snapshot is never passed to the sender for modification.
pub(crate) struct UploadBatch {
    pub records: Vec<cat::TeleFile>,
    payloads: Vec<Payload>,
    directory: std::path::PathBuf,
}

/// Only complete logical rows can reach the publisher. A stopped multipart
/// upload may have individual part receipts but never contributes a catalog row.
pub(crate) struct CheckpointDelivery {
    pub added: Vec<cat::TeleFile>,
    pub skipped: usize,
    pub stop: Option<LocalFolderImportError>,
    pub visited: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FolderFileOutcome {
    Sent,
    Recovered,
    Skipped,
    Failed,
}

pub enum FolderProgress {
    Preparing,
    Checking {
        checked: usize,
        total: usize,
    },
    Queue {
        items: Vec<(String, u64)>,
    },
    File {
        number: usize,
        total: usize,
        part: u64,
        parts: u64,
    },
    FileDone {
        number: usize,
        total: usize,
        outcome: FolderFileOutcome,
    },
    SavingCatalog {
        files: usize,
    },
    WaitToIndex {
        seconds: u64,
        files: usize,
    },
    WaitToResume {
        number: usize,
        total: usize,
        seconds: u64,
    },
    Retrying {
        number: usize,
        total: usize,
        attempt: usize,
        max_attempts: usize,
        seconds: u64,
    },
}

impl CheckpointDelivery {
    /// Never resend payloads here. A short, server-provided wait may delay a
    /// catalog-only commit; a lengthy wait is returned to the user immediately.
    pub(crate) async fn finish(
        mut self,
        mut wait: impl AsyncFnMut(u64, usize),
        mut publish: impl AsyncFnMut(&[cat::TeleFile]) -> Result<(), E>,
    ) -> (Vec<cat::TeleFile>, Option<LocalFolderImportError>) {
        let files = self.added.iter().filter(|r| !r.is_dir()).count();
        if self.added.is_empty() {
            return (Vec::new(), self.stop);
        }
        if let Some(LocalFolderImportError::Wait { seconds }) = self.stop {
            if seconds > 60 {
                return (
                    Vec::new(),
                    Some(LocalFolderImportError::PendingIndex {
                        files,
                        reason: Box::new(LocalFolderImportError::Wait { seconds }),
                        index_unverified: false,
                    }),
                );
            }
            wait(seconds, files).await;
            self.stop = Some(LocalFolderImportError::WaitElapsed { seconds });
        }
        if publish(&self.added).await.is_err() {
            // Never claim a successful commit after a lost catalog response.
            let error = LocalFolderImportError::PendingIndex {
                files,
                reason: Box::new(
                    self.stop
                        .unwrap_or(LocalFolderImportError::PublicationUnverified),
                ),
                index_unverified: true,
            };
            return (Vec::new(), Some(error));
        }
        (self.added, self.stop)
    }
}

impl UploadBatch {
    pub(crate) fn file_count(&self) -> usize {
        self.payloads.len()
    }
    /// Display basenames and byte sizes for queued non-directory entries.
    pub(crate) fn file_manifest(&self) -> Vec<(String, u64)> {
        self.records
            .iter()
            .filter(|r| !r.is_dir())
            .map(|r| (r.name().to_owned(), r.number("size")))
            .collect()
    }
    pub(crate) fn prepare(&mut self, channel: i64) -> Result<(), E> {
        // Check the entire ticket count before constructing per-part placeholder arrays.
        // Otherwise huge sparse files could exhaust memory before the history guard runs.
        let mut documents = 0usize;
        for row in self.records.iter().filter(|r| !r.is_dir()) {
            documents = documents
                .checked_add(usize::try_from(segment_count(
                    row.number("size"),
                    DOCUMENT_BYTES,
                )?)?)
                .ok_or(LocalFolderImportError::CatalogCapacity)?;
            if !crate::commit::history_has_room(0, documents) {
                return Err(LocalFolderImportError::CatalogCapacity.into());
            }
        }
        let mut payloads = self.payloads.iter();
        for row in &mut self.records {
            row.set("channelId", channel.to_string());
            if !row.is_dir() {
                if payloads.next().map(|p| p.id.as_str()) != Some(row.id()) {
                    return Err("missing or mismatched staged payload".into());
                }
                row.0.remove("nativeBlob");
                // Use maximum-width IDs in the preflight. Actual compression can differ:
                // always validate and confirm the catalog again after the real IDs arrive.
                let bytes = row.number("size");
                let count = segment_count(bytes, DOCUMENT_BYTES)?;
                row.set("messageId", i32::MAX);
                if count > 1 {
                    let placeholders: Vec<_> = (0..count)
                        .map(|i| {
                            serde_json::json!({
                                "messageId": i32::MAX - i as i32,
                                "size": (bytes - i * DOCUMENT_BYTES).min(DOCUMENT_BYTES),
                            })
                        })
                        .collect();
                    row.set("segments", placeholders);
                }
            }
        }
        if payloads.next().is_some() {
            return Err("unexpected staged payload".into());
        }
        Ok(())
    }

    /// Folders first, then bounded independent catalog checkpoints. Rows stay paired
    /// with the original selected capabilities; no source paths are reopened.
    pub(crate) fn checkpoints(self) -> Result<Vec<Self>, E> {
        const BATCH: usize = 64;
        let (dirs, files): (Vec<_>, Vec<_>) = self.records.into_iter().partition(|r| r.is_dir());
        let mut groups = Vec::new();
        for (rows, with_files) in [(dirs, false), (files, true)] {
            let mut group = Vec::new();
            for row in rows {
                group.push(row);
                if group.len() == BATCH {
                    groups.push((std::mem::take(&mut group), with_files));
                }
            }
            if !group.is_empty() {
                groups.push((group, with_files));
            }
        }
        let mut payloads = self.payloads.into_iter();
        let mut out = Vec::new();
        for (records, with_files) in groups {
            let selected = if with_files {
                payloads.by_ref().take(records.len()).collect::<Vec<_>>()
            } else {
                Vec::new()
            };
            if with_files
                && (selected.len() != records.len()
                    || selected.iter().zip(&records).any(|(p, r)| p.id != r.id()))
            {
                return Err("invalid checkpoint selection".into());
            }
            out.push(Self {
                records,
                payloads: selected,
                directory: self.directory.clone(),
            });
        }
        if payloads.next().is_some() {
            return Err("unpaired selected source".into());
        }
        Ok(out)
    }
    #[cfg(test)]
    pub(crate) async fn send(
        self,
        upload: impl AsyncFnMut(&cat::TeleFile, &Path, Part) -> Result<i32, E>,
    ) -> Result<Vec<cat::TeleFile>, E> {
        self.send_with_size(DOCUMENT_BYTES, upload).await
    }
    #[cfg(test)]
    async fn send_with_size(
        self,
        chunk: u64,
        mut upload: impl AsyncFnMut(&cat::TeleFile, &Path, Part) -> Result<i32, E>,
    ) -> Result<Vec<cat::TeleFile>, E> {
        Ok(self
            .send_checked(chunk, async |r, p, part, _| {
                Ok(Some(upload(r, p, part).await?))
            })
            .await?
            .0)
    }
    #[cfg(test)]
    pub(crate) async fn send_checked(
        self,
        chunk: u64,
        upload: impl AsyncFnMut(&cat::TeleFile, &Path, Part, [u8; 32]) -> Result<Option<i32>, E>,
    ) -> Result<(Vec<cat::TeleFile>, usize), E> {
        let delivery = self.send_prefix(chunk, upload).await;
        if let Some(stop) = delivery.stop {
            return Err(stop.into());
        }
        Ok((delivery.added, delivery.skipped))
    }
    pub(crate) async fn send_prefix(
        self,
        chunk: u64,
        mut upload: impl AsyncFnMut(&cat::TeleFile, &Path, Part, [u8; 32]) -> Result<Option<i32>, E>,
    ) -> CheckpointDelivery {
        let mut seen = HashSet::new();
        let mut kept = Vec::with_capacity(self.records.len());
        let mut src = self.payloads.into_iter();
        let mut skipped = 0;
        let mut visited = 0;
        let result: Result<(), E> = async {
            'rows: for mut row in self.records {
                if !row.is_dir() {
                    visited += 1;
                    let p = src
                        .next()
                        .filter(|p| p.id == row.id())
                        .ok_or("invalid payload order")?;
                    let bytes = row.number("size");
                    let count = segment_count(bytes, chunk)?;
                    let (_, file, digest) = stage_payload(p, &self.directory)
                        .await
                        .map_err(|_| LocalFolderImportError::SourceUnavailable)?;
                    let mut segments = Vec::new();
                    for index in 0..count {
                        let offset = index * chunk;
                        let size = (bytes - offset).min(chunk);
                        let Some(id) = upload(
                            &row,
                            file.as_ref(),
                            Part {
                                index,
                                count,
                                offset,
                                size,
                            },
                            digest,
                        )
                        .await?
                        else {
                            skipped += 1;
                            continue 'rows;
                        };
                        if id <= 0 || !seen.insert(id) {
                            return Err("unconfirmed or duplicate Telegram message".into());
                        }
                        if index == 0 {
                            row.set("messageId", id);
                        }
                        if count > 1 {
                            segments.push(serde_json::json!({"messageId":id,"size":size}));
                        }
                    }
                    if count > 1 {
                        row.set("segments", segments);
                    }
                }
                kept.push(row);
            }
            if src.next().is_some() {
                return Err("unexpected source".into());
            }
            Ok(())
        }
        .await;
        CheckpointDelivery {
            added: kept,
            skipped,
            visited,
            stop: result.err().map(|e| {
                e.downcast::<LocalFolderImportError>()
                    .map(|e| *e)
                    .unwrap_or(LocalFolderImportError::RemoteUnverified)
            }),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Part {
    pub index: u64,
    pub count: u64,
    pub offset: u64,
    pub size: u64,
}
pub(crate) fn document_parts(size: u64) -> Result<u64, E> {
    segment_count(size, DOCUMENT_BYTES)
}

impl Part {
    pub(crate) fn wire_labels(self, row: &cat::TeleFile) -> (String, String) {
        let name = row.name();
        let document = if self.count == 1 {
            name.to_owned()
        } else {
            format!("{name}.part{:03}", self.index + 1)
        };
        let tag = if self.index == 0 {
            "teledrive_file:"
        } else {
            "teledrive_file_part:"
        };
        let mut folder = row.folder_path();
        loop {
            let data = if self.count == 1 {
                serde_json::json!({"folder":folder})
            } else {
                serde_json::json!({"folder":folder,"name":name,"seg":self.index,"totalSegs":self.count})
            };
            let caption = format!("{tag}{data}");
            // Validated file basenames are <=255 UTF-8 bytes and contain no control
            // characters, so even an all-escaped basename fits at the root.
            if caption.encode_utf16().count() <= 1024 || folder == "/" {
                return (document, caption);
            }
            folder = folder
                .rsplit_once('/')
                .map(|(parent, _)| parent)
                .filter(|v| !v.is_empty())
                .unwrap_or("/");
        }
    }
}
fn segment_count(size: u64, chunk: u64) -> Result<u64, E> {
    if size == 0 {
        return Err(LocalFolderImportError::RemoteEmptyFile.into());
    }
    let n = size.div_ceil(chunk);
    if !(1..=MAX_SEGMENTS).contains(&n) {
        return Err(LocalFolderImportError::RemoteFileLimit.into());
    }
    Ok(n)
}

impl Plan {
    pub(crate) fn single(row: cat::TeleFile, file: File) -> Result<Self, E> {
        let expected = row.number("size");
        let source = SelectedSource::from_file(file)?;
        observed_source(&source.seen, expected)?;
        Ok(Self {
            checks: Vec::new(),
            payloads: vec![Payload {
                id: row.id().to_owned(),
                source,
                expected,
            }],
            records: vec![row],
            report: LocalFolderImportReport {
                files: 1,
                bytes: expected,
                ..Default::default()
            },
        })
    }

    pub(crate) fn check_local_catalog(&self, current: &[cat::TeleFile]) -> Result<(), E> {
        // Matches serde_json's compact JSON array as used by storage::file_json.
        // Preflight before persisting blobs rather than leaving orphaned copies on a known failure.
        let mut bytes = 2u64;
        for (i, row) in current.iter().chain(&self.records).enumerate() {
            bytes = bytes
                .saturating_add(u64::try_from(serde_json::to_vec(row)?.len())?)
                .saturating_add(u64::from(i != 0));
            if bytes > storage::LIMIT {
                return Err(LocalFolderImportError::LocalCatalogCapacity.into());
            }
        }
        Ok(())
    }

    pub(crate) async fn stage_remote(
        mut self,
        profile: &Path,
    ) -> Result<(UploadBatch, LocalFolderImportReport), E> {
        // Upstream skips empty Telegram documents with a notice; preserve the
        // parent directory and account for skipped files in the final UI.
        self.payloads.retain(|p| p.expected != 0);
        self.records.retain(|r| r.is_dir() || r.number("size") != 0);
        self.report.skipped_empty = self.report.files - self.payloads.len();
        self.report.files = self.payloads.len();
        for p in &self.payloads {
            document_parts(p.expected)?;
        }
        let dir = profile.join("objects");
        ordinary_private_object_dir(profile)?;
        storage::session_dir(&dir)?;
        ordinary_private_object_dir(&dir)?;
        // Snapshot one logical file at a time; publishing an index still waits for all
        // acknowledged documents. A failed/cancelled transfer drops only our temporary file.
        Ok((
            UploadBatch {
                records: self.records,
                payloads: self.payloads,
                directory: dir,
            },
            self.report,
        ))
    }

    pub(crate) async fn stage(self, profile: &Path) -> Result<StagedFolder, E> {
        ordinary_private_object_dir(profile)?;
        if !self.payloads.is_empty() {
            let dir = profile.join("objects");
            storage::session_dir(&dir)?;
            ordinary_private_object_dir(&dir)?;

            let mut staged = Vec::with_capacity(self.payloads.len());
            for payload in self.payloads {
                staged.push(stage_payload(payload, &dir).await?);
            }
            for (id, _, _) in &staged {
                match std::fs::symlink_metadata(dir.join(id)) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Ok(_) => {
                        return Err("an opaque folder payload identity is already in use".into());
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            // Persist only fully synced tempfiles and never overwrite an object.
            // The profile lock excludes other instances. If a late filesystem
            // failure or external writer races these operations, do not unlink
            // previously published names: they may have been swapped, and there
            // is no portable atomic compare-identity-and-unlink operation.
            for (id, file, _) in staged {
                file.persist_noclobber(dir.join(id)).map_err(|e| e.error)?;
            }
            #[cfg(unix)]
            {
                File::open(dir)?.sync_all()?;
                // The objects directory itself may have just been created.
                File::open(profile)?.sync_all()?;
            }
        }
        Ok(StagedFolder {
            records: self.records,
            report: self.report,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_session::{OwnedConnectionRoute, Session};
    use serde_json::json;
    use std::{
        fs,
        io::{Seek, SeekFrom},
    };

    fn parts(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| n.to_string()).collect()
    }
    fn directory(names: &[&str]) -> LocalFolderEntry {
        LocalFolderEntry::Directory {
            components: parts(names),
        }
    }
    fn file(path: &Path, names: &[&str], expected_len: u64) -> LocalFolderEntry {
        LocalFolderEntry::File {
            components: parts(names),
            source: SelectedSource::from_file(File::open(path).unwrap()).unwrap(),
            expected_len,
        }
    }
    fn tree(root: &str, entries: Vec<LocalFolderEntry>) -> LocalFolderTree {
        LocalFolderTree {
            root: root.into(),
            entries,
        }
    }

    #[tokio::test]
    async fn telegram_batch_sends_staged_bytes_and_preserves_paths_without_local_ids() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path().join("profile");
        storage::session_dir(&profile).unwrap();
        let src = tmp.path().join("payload.txt");
        fs::write(&src, b"selected").unwrap();
        let selection = tree(
            "Фото",
            vec![
                file(&src, &["nested", "one.txt"], 8),
                directory(&["empty"]),
                directory(&["nested"]),
            ],
        );
        let (mut batch, report) = plan(&[], None, selection, 123)
            .unwrap()
            .stage_remote(&profile)
            .await
            .unwrap();
        batch.prepare(-100123).unwrap();
        let rows = batch
            .send(async |row, path, _part| {
                assert_eq!(row.name(), "one.txt");
                assert_eq!(row.folder_path(), "/Фото/nested");
                assert_eq!(fs::read(path).unwrap(), b"selected");
                Ok(42)
            })
            .await
            .unwrap();
        assert_eq!((report.folders, report.files, report.bytes), (3, 1, 8));
        assert!(
            rows.iter()
                .all(|r| r.text("channelId") == "-100123" && !r.0.contains_key("nativeBlob"))
        );
        assert!(
            rows.iter()
                .any(|r| r.is_dir() && r.full_path() == "/Фото/empty")
        );
        assert_eq!(rows.last().unwrap().number("messageId"), 42);
        assert_eq!(fs::read_dir(profile.join("objects")).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn queue_stages_one_file_at_a_time_and_reassembles_unequal_segments() {
        use std::io::{Read, Seek};
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path().join("profile");
        storage::session_dir(&profile).unwrap();
        let src = tmp.path().join("source");
        fs::write(&src, b"abcdefgh").unwrap();
        let selection = tree("Tree", vec![file(&src, &["a"], 8), file(&src, &["b"], 8)]);
        let (mut batch, _) = plan(&[], None, selection, 1)
            .unwrap()
            .stage_remote(&profile)
            .await
            .unwrap();
        batch.prepare(-100123).unwrap();
        assert_eq!(fs::read_dir(profile.join("objects")).unwrap().count(), 0);
        let mut reconstructed = Vec::new();
        let mut next = 100;
        let rows = batch
            .send_with_size(3, async |_, path, part| {
                assert_eq!(fs::read_dir(profile.join("objects"))?.count(), 1);
                let mut f = File::open(path)?;
                f.seek(SeekFrom::Start(part.offset))?;
                f.take(part.size).read_to_end(&mut reconstructed)?;
                next += 1;
                Ok(next)
            })
            .await
            .unwrap();
        assert_eq!(reconstructed, b"abcdefghabcdefgh");
        let first = rows.iter().find(|r| r.name() == "a").unwrap();
        assert_eq!(first.number("messageId"), 101);
        assert_eq!(first.segments(), vec![(101, 3), (102, 3), (103, 2)]);
        assert_eq!(fs::read_dir(profile.join("objects")).unwrap().count(), 0);
        assert_eq!(segment_count(DOCUMENT_BYTES, DOCUMENT_BYTES).unwrap(), 1);
        assert_eq!(
            segment_count(DOCUMENT_BYTES + 1, DOCUMENT_BYTES).unwrap(),
            2
        );
    }

    #[test]
    fn multipart_recovery_captions_keep_the_longest_fitting_ancestor_and_marker() {
        let parent = format!("/keep/{}", "x".repeat(950));
        let path = format!("{parent}/{}", "😀".repeat(60));
        let row = file_record(&path, "review.txt", "id", 10, 1);
        let part = Part {
            index: 1,
            count: 2,
            offset: 5,
            size: 5,
        };
        let (name, caption) = part.wire_labels(&row);
        assert_eq!(name, "review.txt.part002");
        assert!(caption.encode_utf16().count() <= 1024);
        let data: serde_json::Value =
            serde_json::from_str(caption.strip_prefix("teledrive_file_part:").unwrap()).unwrap();
        assert_eq!(
            data["folder"],
            if format!(
                "teledrive_file_part:{}",
                serde_json::json!({"folder":parent,"name":"review.txt","seg":1,"totalSegs":2})
            )
            .encode_utf16()
            .count()
                <= 1024
            {
                parent
            } else {
                "/keep".to_owned()
            }
        );
    }

    #[tokio::test]
    async fn large_queue_uploads_every_nonempty_file_and_reports_only_empty_files_as_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path().join("profile");
        storage::session_dir(&profile).unwrap();
        let src = tmp.path().join("src");
        fs::write(&src, b"content").unwrap();
        let zero = tmp.path().join("zero");
        fs::write(&zero, []).unwrap();
        let mut entries: Vec<_> = (0..300)
            .map(|i| file(&src, &[&format!("item{i:03}")], 7))
            .collect();
        entries.push(file(&zero, &["empty"], 0));
        entries.push(directory(&["emptydir"]));
        let (mut batch, report) = plan(&[], None, tree("pack", entries), 1)
            .unwrap()
            .stage_remote(&profile)
            .await
            .unwrap();
        assert_eq!(
            (
                report.files,
                report.skipped_empty,
                report.folders,
                report.bytes
            ),
            (300, 1, 2, 2100)
        );
        batch.prepare(-100123).unwrap();
        let mut n = 0;
        let rows = batch
            .send(async |_, path, p| {
                assert_eq!(fs::read(path)?, b"content");
                assert_eq!(p.count, 1);
                n += 1;
                Ok(n)
            })
            .await
            .unwrap();
        assert_eq!(n, 300);
        assert_eq!(rows.len(), 302);
        assert!(rows.iter().any(|r| r.is_dir() && r.name() == "emptydir"));
        assert!(rows.iter().all(|r| r.name() != "empty"));
    }
    #[tokio::test]
    async fn a_changed_queued_file_is_not_sent() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path().join("profile");
        storage::session_dir(&profile).unwrap();
        let src = tmp.path().join("source");
        fs::write(&src, b"original").unwrap();
        let selection = tree("Tree", vec![file(&src, &["a"], 8)]);
        let (mut batch, _) = plan(&[], None, selection, 1)
            .unwrap()
            .stage_remote(&profile)
            .await
            .unwrap();
        batch.prepare(-100123).unwrap();
        fs::write(&src, b"replacement").unwrap();
        assert!(
            batch
                .send(async |_, _, _| panic!("changed file was sent"))
                .await
                .is_err()
        );
        assert_eq!(fs::read_dir(profile.join("objects")).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn telegram_batch_stops_on_unconfirmed_message_and_discards_staging() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path().join("profile");
        storage::session_dir(&profile).unwrap();
        let src = tmp.path().join("payload");
        fs::write(&src, b"content").unwrap();
        let selection = tree(
            "Test",
            vec![
                file(&src, &["a"], 7),
                file(&src, &["b"], 7),
                file(&src, &["c"], 7),
            ],
        );
        let (mut batch, _) = plan(&[], None, selection, 123)
            .unwrap()
            .stage_remote(&profile)
            .await
            .unwrap();
        batch.prepare(-100123).unwrap();
        let mut sent = 0;
        let result = batch
            .send(async |_, _, _| {
                sent += 1;
                Ok(if sent == 1 { 42 } else { 0 })
            })
            .await;
        assert!(result.is_err());
        assert_eq!(sent, 2);
        assert_eq!(fs::read_dir(profile.join("objects")).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn native_session_imports_unordered_tree_empty_dirs_unicode_and_exact_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path().join("profile");
        let mut s = Session::open(profile.clone(), false, false).await.unwrap();
        s.command(json!({"action":"create_folder","name":"Inbox"}))
            .await
            .unwrap();
        let inbox = s.files()[0].id().to_owned();
        let source = tmp.path().join("payload");
        let zero = tmp.path().join("zero");
        let bytes = b"downloadable\0payload\r\n\xff";
        fs::write(&source, bytes).unwrap();
        fs::write(&zero, []).unwrap();
        let mut held = File::open(&source).unwrap();
        held.seek(SeekFrom::Start(7)).unwrap();

        let report = s
            .import_local_folder(
                tree(
                    "旅行",
                    vec![
                        file(&zero, &["空.txt"], 0),
                        LocalFolderEntry::File {
                            components: parts(&["資料", "уровень", "帰り.bin"]),
                            source: SelectedSource::from_file(held).unwrap(),
                            expected_len: bytes.len() as u64,
                        },
                        directory(&["資料", "уровень"]),
                        directory(&["пусто"]),
                        directory(&["資料"]),
                    ],
                ),
                Some(&inbox),
            )
            .await
            .unwrap();
        assert_eq!(
            report,
            LocalFolderImportReport {
                duplicates: 0,
                recovered: 0,
                conflicts: 0,
                unverified: 0,
                reused_folders: 0,
                skipped_empty: 0,
                folders: 4,
                files: 2,
                bytes: bytes.len() as u64
            }
        );
        let rows = s
            .command(json!({"action":"list","scope":"drive","folderId":inbox}))
            .await
            .unwrap();
        assert_eq!(rows["items"][0]["name"], "旅行");
        let empty_id = s
            .files()
            .iter()
            .find(|f| f.name() == "пусто")
            .unwrap()
            .id()
            .to_owned();
        let rows = s
            .command(json!({"action":"list","scope":"drive","folderId":empty_id}))
            .await
            .unwrap();
        assert_eq!(rows["items"], json!([]));
        let payload = s.files().iter().find(|f| f.name() == "帰り.bin").unwrap();
        let file_id = payload.id().to_owned();
        assert_eq!(payload.folder_path(), "/Inbox/旅行/資料/уровень");
        assert_eq!(payload.text("nativeBlob"), file_id);
        assert_eq!(fs::read(&source).unwrap(), bytes);
        let zero_id = s
            .files()
            .iter()
            .find(|f| f.name() == "空.txt")
            .unwrap()
            .id()
            .to_owned();
        drop(s);

        let mut reopened = Session::open(profile.clone(), false, false).await.unwrap();
        assert_eq!(reopened.files().len(), 7);
        let output = tmp.path().join("download");
        let zero_out = tmp.path().join("download-zero");
        reopened.download_path(&file_id, &output).await.unwrap();
        reopened.download_path(&zero_id, &zero_out).await.unwrap();
        assert_eq!(fs::read(output).unwrap(), bytes);
        assert_eq!(fs::read(zero_out).unwrap(), b"");
        assert_eq!(fs::read_dir(profile.join("objects")).unwrap().count(), 2);
    }

    #[tokio::test]
    async fn a_selected_empty_root_is_a_real_committed_folder_without_any_object_storage() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path().join("profile");
        let mut s = Session::open(profile.clone(), false, false).await.unwrap();
        let report = s
            .import_local_folder(tree("empty", vec![]), None)
            .await
            .unwrap();
        assert_eq!(
            report,
            LocalFolderImportReport {
                duplicates: 0,
                recovered: 0,
                conflicts: 0,
                unverified: 0,
                reused_folders: 0,
                skipped_empty: 0,
                folders: 1,
                files: 0,
                bytes: 0
            }
        );
        assert_eq!(s.files()[0].name(), "empty");
        assert!(s.files()[0].is_dir());
        assert!(!profile.join("objects").exists());
        drop(s);
        let reopened = Session::open(profile, false, false).await.unwrap();
        assert_eq!(reopened.files().len(), 1);
        assert_eq!(reopened.files()[0].name(), "empty");
    }

    #[tokio::test]
    async fn collisions_and_invalid_plans_leave_catalog_and_objects_entirely_unchanged() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path().join("profile");
        let mut s = Session::open(profile.clone(), false, false).await.unwrap();
        for title in ["Pack", "café"] {
            s.command(json!({"action":"create_folder","name":title}))
                .await
                .unwrap();
        }
        let catalog = profile.join("catalog.json");
        let before = fs::read(&catalog).unwrap();
        for title in ["pack", " cafe\u{301} "] {
            let error = s
                .import_local_folder(tree(title, vec![]), None)
                .await
                .unwrap_err();
            assert_eq!(
                error.downcast_ref::<LocalFolderImportError>(),
                Some(&LocalFolderImportError::DestinationConflict)
            );
        }
        for invalid in [
            tree("escape", vec![directory(&[".."])]),
            tree("prefix", vec![directory(&["missing", "child"])]),
            tree(
                "names",
                vec![directory(&["Folder"]), directory(&["folder"])],
            ),
            tree(
                "names",
                vec![directory(&["café"]), directory(&["cafe\u{301}"])],
            ),
            tree(
                "exact-parent",
                vec![directory(&["Parent"]), directory(&["parent", "child"])],
            ),
            tree("TeLeDriVe Backups", vec![]),
            tree(
                "too-deep",
                vec![LocalFolderEntry::Directory {
                    components: vec!["x".to_owned(); LOCAL_FOLDER_MAX_DEPTH],
                }],
            ),
            tree(
                "too-many",
                (0..LOCAL_FOLDER_MAX_ENTRIES)
                    .map(|i| LocalFolderEntry::Directory {
                        components: vec![i.to_string()],
                    })
                    .collect(),
            ),
        ] {
            assert!(s.import_local_folder(invalid, None).await.is_err());
        }
        let source = tmp.path().join("payload");
        fs::write(&source, b"a").unwrap();
        for invalid in [
            tree("wrong-len", vec![file(&source, &["x"], 2)]),
            tree(
                "file-cap",
                vec![file(&source, &["x"], 4 * 1024u64.pow(3) + 1)],
            ),
            tree(
                "total-cap",
                vec![
                    file(&source, &["a"], 4 * 1024u64.pow(3)),
                    file(&source, &["b"], 4 * 1024u64.pow(3)),
                    file(&source, &["c"], 1),
                ],
            ),
        ] {
            assert!(s.import_local_folder(invalid, None).await.is_err());
        }
        assert_eq!(fs::read(&catalog).unwrap(), before);
        assert_eq!(s.files().len(), 2);
        assert!(!profile.join("objects").exists());

        let archived = s.files()[0].id().to_owned();
        s.command(json!({"action":"archive","id":archived,"archived":true}))
            .await
            .unwrap();
        let archived_catalog = fs::read(&catalog).unwrap();
        assert!(
            s.import_local_folder(tree("child", vec![]), Some(&archived))
                .await
                .is_err()
        );
        assert_eq!(fs::read(&catalog).unwrap(), archived_catalog);
    }

    #[tokio::test]
    async fn all_bytes_are_staged_before_naming_and_no_existing_payload_is_replaced() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path().join("profile");
        let s = Session::open(profile.clone(), false, false).await.unwrap();
        let first = tmp.path().join("source-a");
        let second = tmp.path().join("source-b");
        fs::write(&first, b"A").unwrap();
        fs::write(&second, b"B").unwrap();
        let p = plan(
            s.files(),
            None,
            tree(
                "tree",
                vec![file(&first, &["a"], 1), file(&second, &["b"], 1)],
            ),
            1,
        )
        .unwrap();
        fs::write(&second, b"changed").unwrap();
        assert!(p.stage(&profile).await.is_err());
        let objects = profile.join("objects");
        assert_eq!(fs::read_dir(&objects).unwrap().count(), 0);
        assert_eq!(fs::read(profile.join("catalog.json")).unwrap(), b"[]");

        let p = plan(
            s.files(),
            None,
            tree(
                "tree",
                vec![file(&first, &["a"], 1), file(&second, &["b"], 7)],
            ),
            1,
        )
        .unwrap();
        let collision = objects.join(&p.payloads[1].id);
        fs::write(&collision, b"foreign").unwrap();
        assert!(p.stage(&profile).await.is_err());
        assert_eq!(fs::read(&collision).unwrap(), b"foreign");
        assert_eq!(fs::read_dir(&objects).unwrap().count(), 1);
        assert_eq!(fs::read(profile.join("catalog.json")).unwrap(), b"[]");
    }

    #[tokio::test]
    async fn ambiguous_commit_keeps_staged_objects_but_never_changes_in_memory_catalog() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path().join("profile");
        let mut s = Session::open(profile.clone(), false, false).await.unwrap();
        let catalog = profile.join("catalog.json");
        fs::remove_file(&catalog).unwrap();
        fs::create_dir(&catalog).unwrap();
        let source = tmp.path().join("source");
        fs::write(&source, b"retained").unwrap();
        let error = s
            .import_local_folder(tree("folder", vec![file(&source, &["payload"], 8)]), None)
            .await
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<LocalFolderImportError>(),
            Some(&LocalFolderImportError::PublicationUnverified)
        );
        assert!(s.files().is_empty());
        assert!(catalog.is_dir());
        let mut files = fs::read_dir(profile.join("objects")).unwrap();
        assert_eq!(
            fs::read(files.next().unwrap().unwrap().path()).unwrap(),
            b"retained"
        );
        assert!(files.next().is_none());
    }

    #[tokio::test]
    async fn recovery_disallows_import_before_tree_or_handles_are_examined() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path().join("live-recovery");
        let mut s = Session::open_native_configured(profile.clone(), true, true, |_| {
            Err::<OwnedConnectionRoute, _>("synthetic unavailable route".into())
        })
        .await
        .unwrap();
        let error = s
            .import_local_folder(tree("invalid/name", vec![]), Some("invalid"))
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("only in the offline local drive")
        );
        assert!(!profile.join("objects").exists());
        assert_eq!(
            s.command(json!({"action":"state"})).await.unwrap()["auth"],
            "unavailable"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn import_never_reopens_the_selected_source_path() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path().join("profile");
        let mut s = Session::open(profile, false, false).await.unwrap();
        let original_path = tmp.path().join("selected");
        fs::write(&original_path, b"original").unwrap();
        let selected = file(&original_path, &["leaf"], 8);
        fs::rename(&original_path, tmp.path().join("moved")).unwrap();
        fs::write(&original_path, b"replaced").unwrap();
        s.import_local_folder(tree("root", vec![selected]), None)
            .await
            .unwrap();
        let id = s
            .files()
            .iter()
            .find(|f| f.name() == "leaf")
            .unwrap()
            .id()
            .to_owned();
        let destination = tmp.path().join("download");
        s.download_path(&id, &destination).await.unwrap();
        assert_eq!(fs::read(destination).unwrap(), b"original");
        assert_eq!(fs::read(original_path).unwrap(), b"replaced");
    }
}

#[cfg(test)]
#[path = "native_folder_resume_tests.rs"]
mod resume_tests;
