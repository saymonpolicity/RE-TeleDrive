use crate::{Error, Result, StorageChannel, Telegram};
use grammers_client::{
    InputMessage, grammers_tl_types as tl,
    types::{Media, Message, Peer, media::Document},
};
use re_teledrive_transfer::{Config, Control, PartError, async_download};
use std::{ops::Range, path::Path};
use std::{sync::Arc, time::Duration};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use tokio::sync::RwLock;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteFile {
    pub name: String,
    pub mime: Option<String>,
    pub size: u64,
}
impl RemoteFile {
    pub(crate) fn from_message(m: &Message) -> Option<Self> {
        match m.media()? {
            Media::Document(d) => Some(Self {
                name: d.name().to_owned(),
                mime: d.mime_type().map(str::to_owned),
                size: u64::try_from(d.size()).ok()?,
            }),
            _ => None,
        }
    }
}
/// Maximum number of documents verified in a single batched `get_messages_by_id` call.
pub const VERIFY_BATCH_LIMIT: usize = 100;

/// Metadata expectations for one document in [`Telegram::verify_owned_documents_batch`].
#[derive(Debug, Clone, Copy)]
pub struct DocumentVerifyRequest<'a> {
    pub message_id: i32,
    pub expected_name: Option<&'a str>,
    pub expected_size: u64,
    pub expected_caption: Option<&'a str>,
}

fn collect_unique_positive_ids(items: &[DocumentVerifyRequest<'_>]) -> Vec<i32> {
    let mut seen = std::collections::HashSet::with_capacity(items.len());
    let mut ids = Vec::with_capacity(items.len());
    for item in items {
        if item.message_id > 0 && seen.insert(item.message_id) {
            ids.push(item.message_id);
        }
    }
    ids
}

/// Authoritative identity of an acknowledged Telegram document. A receipt
/// from a send response is not a substitute for rechecking a live document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OrdinaryDocumentId {
    pub message_id: i32,
    pub document_id: i64,
    pub size: u64,
}

/// Outcome classification for a journaled attempt. Only the two first
/// variants prove that no Telegram message was published by this attempt.
#[derive(Debug)]
pub enum UploadAttemptError {
    NotSent(Error),
    FloodWait(Duration),
    Uncertain(Error),
}
fn known_wait(e: &grammers_client::InvocationError) -> Option<Duration> {
    match e {
        grammers_client::InvocationError::Rpc(r)
            if r.code == 420
                && matches!(
                    r.name.as_str(),
                    "FLOOD_WAIT" | "FLOOD_PREMIUM_WAIT" | "SLOWMODE_WAIT"
                ) =>
        {
            r.value
                .map(|secs| Duration::from_secs(u64::from(secs.max(1))))
        }
        _ => None,
    }
}
fn is_upload_part_rejection(e: &grammers_client::InvocationError) -> bool {
    matches!(
        e,
        grammers_client::InvocationError::Rpc(r)
            if r.code == 400
                && matches!(
                    r.name.as_str(),
                    "FILE_PART_MISSING"
                        | "FILE_PARTS_INVALID"
                        | "FILE_ID_INVALID"
                        | "PHOTO_SAVE_FILE_INVALID"
                )
    )
}

impl Error {
    /// Fixed, non-sensitive diagnostics for user-visible transfer failures.
    /// Never forward remote error text, filename, account or session data.
    pub fn upload_diagnostic(&self) -> Option<&'static str> {
        use grammers_client::InvocationError as Invoke;
        fn io(kind: std::io::ErrorKind) -> &'static str {
            use std::io::ErrorKind::*;
            match kind {
                TimedOut => "IO_TIMEOUT",
                ConnectionAborted | ConnectionReset | BrokenPipe | UnexpectedEof => {
                    "CONNECTION_LOST"
                }
                PermissionDenied => "ACCESS_DENIED",
                NotFound => "FILE_NOT_FOUND",
                _ => "IO_ERROR",
            }
        }
        fn rpc(e: &Invoke) -> &'static str {
            match e {
                Invoke::Rpc(r) => match r.name.as_str() {
                    "CHAT_WRITE_FORBIDDEN" => "CHAT_WRITE_FORBIDDEN",
                    "CHANNEL_PRIVATE" => "CHANNEL_PRIVATE",
                    "FILE_PART_MISSING" => "FILE_PART_MISSING",
                    "FILE_PARTS_INVALID" => "FILE_PARTS_INVALID",
                    "MEDIA_INVALID" => "MEDIA_INVALID",
                    "SESSION_REVOKED" => "SESSION_REVOKED",
                    "AUTH_KEY_UNREGISTERED" => "AUTH_KEY_UNREGISTERED",
                    _ => match r.code {
                        400 => "RPC_400",
                        401 => "RPC_401",
                        403 => "RPC_403",
                        420 => "RPC_420",
                        500 => "RPC_500",
                        _ => "RPC_ERROR",
                    },
                },
                Invoke::Io(e) => io(e.kind()),
                Invoke::Dropped => "REQUEST_DROPPED",
                Invoke::Transport(_) => "TRANSPORT_ERROR",
                Invoke::Deserialize(_) => "UNREADABLE_RESPONSE",
                Invoke::Authentication(_) => "CONNECTION_AUTH_ERROR",
                Invoke::InvalidDc => "INVALID_DC",
            }
        }
        match self {
            Error::Io(e) => Some(
                e.get_ref()
                    .and_then(|e| e.downcast_ref::<Invoke>())
                    .map_or_else(|| io(e.kind()), rpc),
            ),
            Error::Protocol(e) => Some(rpc(e)),
            Error::Invalid(
                "ordinary document required"
                | "protected or mismatched document or caption"
                | "unverified storage document",
            ) => Some("DOCUMENT_RESPONSE_MISMATCH"),
            Error::Invalid("document media required") => Some("DOCUMENT_NOT_MEDIA"),
            Error::Invalid("protected message flags rejected") => Some("DOCUMENT_RAW_FLAG"),
            Error::Invalid("protected or missing document") => Some("DOCUMENT_MEDIA_FLAG"),
            Error::Invalid("document size mismatch") => Some("DOCUMENT_SIZE_MISMATCH"),
            Error::Invalid("document filename mismatch") => Some("DOCUMENT_NAME_MISMATCH"),
            Error::Invalid("document caption mismatch") => Some("DOCUMENT_CAPTION_MISMATCH"),
            _ => None,
        }
    }
    /// Server-proven retry duration, including this session's enforced cooldown.
    /// Unknown transport failures and unqualified FLOOD responses remain errors.
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Error::Transfer(re_teledrive_transfer::Error::Remote(PartError::RetryAfter(d))) => {
                Some(*d)
            }
            Error::Protocol(rpc) => known_wait(rpc),
            Error::Io(io) => io
                .get_ref()
                .and_then(|e| e.downcast_ref::<grammers_client::InvocationError>())
                .and_then(known_wait),
            _ => None,
        }
    }
    /// Whether this error is a transient transport/server condition that is safe
    /// to retry when the caller knows the remote state was not modified (or for
    /// read-only checks). Never true for auth, permissions, 4xx, 420 or invalid data.
    pub fn is_transient_upload_error(&self) -> bool {
        fn is_transient_io_kind(kind: std::io::ErrorKind) -> bool {
            use std::io::ErrorKind::*;
            matches!(
                kind,
                TimedOut
                    | ConnectionReset
                    | ConnectionAborted
                    | BrokenPipe
                    | UnexpectedEof
                    | Interrupted
                    | WouldBlock
            )
        }
        fn is_transient_invocation(e: &grammers_client::InvocationError) -> bool {
            use grammers_client::InvocationError as Invoke;
            match e {
                Invoke::Dropped | Invoke::Transport(_) => true,
                Invoke::Io(io) => is_transient_io_kind(io.kind()),
                Invoke::Rpc(r) => {
                    r.code >= 500
                        || matches!(
                            r.name.as_str(),
                            "FILE_PART_MISSING"
                                | "FILE_PARTS_INVALID"
                                | "FILE_ID_INVALID"
                                | "PHOTO_SAVE_FILE_INVALID"
                        )
                }
                Invoke::Deserialize(_) | Invoke::Authentication(_) | Invoke::InvalidDc => false,
            }
        }
        match self {
            Error::Io(e) => e
                .get_ref()
                .and_then(|inner| inner.downcast_ref::<grammers_client::InvocationError>())
                .map_or_else(|| is_transient_io_kind(e.kind()), is_transient_invocation),
            Error::Protocol(inv) => is_transient_invocation(inv),
            Error::Transfer(re_teledrive_transfer::Error::Remote(PartError::Transient(_))) => true,
            _ => false,
        }
    }
}
impl UploadAttemptError {
    fn before_send(e: Error) -> Self {
        let retry = e.retry_after();
        if let Some(d) = retry {
            Self::FloodWait(d)
        } else {
            Self::NotSent(e)
        }
    }
    fn after_send(e: grammers_client::InvocationError) -> Self {
        if let Some(d) = known_wait(&e) {
            Self::FloodWait(d)
        } else if is_upload_part_rejection(&e) {
            Self::NotSent(Error::Protocol(e))
        } else {
            Self::Uncertain(Error::Protocol(e))
        }
    }
    fn into_error(self) -> Error {
        match self {
            Self::NotSent(e) | Self::Uncertain(e) => e,
            Self::FloodWait(d) => Error::Transfer(re_teledrive_transfer::Error::Remote(
                PartError::RetryAfter(d),
            )),
        }
    }
}
impl std::fmt::Display for UploadAttemptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotSent(e) => write!(f, "message was not sent: {e}"),
            Self::FloodWait(d) => write!(
                f,
                "Telegram requested a wait of {d:?}; message was not sent"
            ),
            Self::Uncertain(e) => write!(f, "Telegram publication is uncertain: {e}"),
        }
    }
}
impl std::error::Error for UploadAttemptError {}

#[derive(Clone, Copy)]
struct Comparison<'a> {
    account_id: i64,
    message_id: i32,
    expected_name: Option<&'a str>,
    expected_size: u64,
    expected_caption: Option<&'a str>,
}
fn comparison_channel(raw: &tl::types::Channel, channel_id: i64) -> bool {
    raw.creator
        && raw.broadcast
        && !raw.left
        && !raw.min
        && !raw.megagroup
        && !raw.gigagroup
        && !raw.monoforum
        && !raw.forum
        && !raw.scam
        && !raw.fake
        && !raw.noforwards
        && !raw.restricted
        && raw.restriction_reason.is_none()
        && raw.username.is_none()
        && raw.usernames.as_ref().is_none_or(|names| {
            names.iter().all(|n| match n {
                tl::enums::Username::Username(value) => !value.active,
            })
        })
        && grammers_session::defs::PeerId::from(tl::types::PeerChannel { channel_id: raw.id })
            .bot_api_dialog_id()
            == channel_id
}
fn comparison_raw(raw: &tl::types::Message) -> bool {
    !raw.noforwards
        && raw.ttl_period.is_none()
        && raw.restriction_reason.is_none()
        && raw.fwd_from.is_none()
        && raw.saved_peer_id.is_none()
        && raw.via_bot_id.is_none()
        && raw.via_business_bot_id.is_none()
        && raw.paid_message_stars.is_none()
        && !raw.paid_suggested_post_stars
        && !raw.paid_suggested_post_ton
        && !raw.video_processing_pending
}
const TELEGRAM_MAX_WIRE_NAME_BYTES: usize = 60;
const MAX_WIRE_EXT_BYTES: usize = 11;

fn fnv1a_32(bytes: &[u8]) -> u32 {
    let mut hash = 0x811c_9dc5u32;
    for &b in bytes {
        hash ^= u32::from(b);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

/// Returns a deterministic, Telegram-safe filename (≤60 UTF-8 bytes) for
/// `DocumentAttributeFilename`. Short names are borrowed unchanged; long names
/// are normalized to pure ASCII with an FNV-1a hash suffix while keeping a
/// valid trailing extension so Telegram will not rewrite or truncate them.
pub fn telegram_wire_filename(name: &str) -> std::borrow::Cow<'_, str> {
    if name.len() <= TELEGRAM_MAX_WIRE_NAME_BYTES {
        return std::borrow::Cow::Borrowed(name);
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e))
            if !s.is_empty()
                && (1..=MAX_WIRE_EXT_BYTES).contains(&e.len())
                && e.bytes().all(|b| b.is_ascii_alphanumeric()) =>
        {
            (s, Some(e))
        }
        _ => (name, None),
    };
    let hash = fnv1a_32(name.as_bytes());
    let suffix = match ext {
        Some(e) => format!("_{hash:08x}.{e}"),
        None => format!("_{hash:08x}"),
    };
    let max_prefix = TELEGRAM_MAX_WIRE_NAME_BYTES.saturating_sub(suffix.len());
    let mut prefix = String::with_capacity(max_prefix);
    let mut pending_sep = false;
    for b in stem.bytes() {
        if b.is_ascii_alphanumeric() {
            if pending_sep && !prefix.is_empty() {
                if prefix.len() >= max_prefix {
                    break;
                }
                prefix.push('_');
            }
            if prefix.len() >= max_prefix {
                break;
            }
            prefix.push(char::from(b));
            pending_sep = false;
        } else if !prefix.is_empty() {
            pending_sep = true;
        }
    }
    let trimmed = prefix.trim_end_matches('_');
    let base = if trimmed.is_empty() { "file" } else { trimmed };
    std::borrow::Cow::Owned(format!("{base}{suffix}"))
}

/// Returns `true` when `actual` matches `wanted`, allowing both our
/// deterministic ≤60-byte wire filename and Telegram's server-side truncation
/// of previously uploaded long filenames while requiring exact equality for
/// normal names.
pub fn document_name_matches(wanted: &str, actual: &str) -> bool {
    if actual.is_empty() || actual.contains(['/', '\\', '\0']) {
        return false;
    }
    if actual == wanted {
        return true;
    }
    if wanted.len() > TELEGRAM_MAX_WIRE_NAME_BYTES {
        if actual == telegram_wire_filename(wanted).as_ref() {
            return true;
        }
        if actual.len() < wanted.len() && actual.chars().count() >= 16 {
            if wanted.starts_with(actual) {
                return true;
            }
            if let (Some((w_stem, w_ext)), Some((a_stem, a_ext))) =
                (wanted.rsplit_once('.'), actual.rsplit_once('.'))
                && a_ext.eq_ignore_ascii_case(w_ext)
            {
                let trimmed = a_stem.trim_end_matches(['_', '-', '.', ' ']);
                if trimmed.chars().count() >= 12 && w_stem.starts_with(trimmed) {
                    return true;
                }
            }
        }
    }
    false
}
fn comparison_doc_checked(
    raw: &tl::types::MessageMediaDocument,
    name: Option<&str>,
    size: u64,
) -> Result<()> {
    if raw.ttl_seconds.is_some() || raw.nopremium || raw.spoiler {
        return Err(Error::Invalid("protected or missing document"));
    }
    let Some(tl::enums::Document::Document(doc)) = raw.document.as_ref() else {
        return Err(Error::Invalid("protected or missing document"));
    };
    if doc.id == 0 || u64::try_from(doc.size).ok() != Some(size) {
        return Err(Error::Invalid("document size mismatch"));
    }
    let mut names = doc.attributes.iter().filter_map(|a| match a {
        tl::enums::DocumentAttribute::Filename(f) => Some(f.file_name.as_str()),
        _ => None,
    });
    let Some(actual) = names.next() else {
        return Err(Error::Invalid("document filename mismatch"));
    };
    if actual.is_empty()
        || actual.contains(['/', '\\', '\0'])
        || names.next().is_some()
        || !name.is_none_or(|wanted| document_name_matches(wanted, actual))
    {
        return Err(Error::Invalid("document filename mismatch"));
    }
    Ok(())
}
#[cfg(test)]
fn comparison_doc(raw: &tl::types::MessageMediaDocument, name: Option<&str>, size: u64) -> bool {
    comparison_doc_checked(raw, name, size).is_ok()
}
// A candidate for recovery is bound to the exact caption bytes, not merely
// the immutable document. An edit/move can change its logical source path
// without changing the underlying document or message IDs.
fn comparison_message_checked(
    raw: &tl::types::Message,
    name: Option<&str>,
    size: u64,
    caption: Option<&str>,
) -> Result<Document> {
    let Some(tl::enums::MessageMedia::Document(doc)) = raw.media.as_ref() else {
        return Err(Error::Invalid("document media required"));
    };
    if !comparison_raw(raw) {
        return Err(Error::Invalid("protected message flags rejected"));
    }
    comparison_doc_checked(doc, name, size)?;
    if !caption.is_none_or(|expected| expected == raw.message) {
        return Err(Error::Invalid("document caption mismatch"));
    }
    Ok(Document::from_raw_media(doc.clone()))
}
#[cfg(test)]
fn comparison_message(
    raw: &tl::types::Message,
    name: Option<&str>,
    size: u64,
    caption: Option<&str>,
) -> Option<Document> {
    comparison_message_checked(raw, name, size, caption).ok()
}
fn comparison_identity(
    c: &StorageChannel,
    m: &Message,
    id: i32,
    name: Option<&str>,
    size: u64,
    check_peer: bool,
    caption: Option<&str>,
) -> Result<(Document, OrdinaryDocumentId)> {
    if !c.is_creator()
        || !c.is_private_broadcast()
        || id <= 0
        || m.id() != id
        || m.peer_id() != c.peer.id
    {
        return Err(Error::Invalid("unverified storage document"));
    }
    if check_peer {
        let Ok(Peer::Channel(ch)) = m.peer() else {
            return Err(Error::Invalid("unverified owned private channel"));
        };
        if !comparison_channel(&ch.raw, c.id) {
            return Err(Error::Invalid("protected or unverified storage channel"));
        }
    }
    let tl::enums::Message::Message(raw) = &m.raw else {
        return Err(Error::Invalid("ordinary document required"));
    };
    let d = comparison_message_checked(raw, name, size, caption)?;
    let receipt = OrdinaryDocumentId {
        message_id: id,
        document_id: d.id(),
        size,
    };
    Ok((d, receipt))
}
fn exact_same_document(a: &Document, b: &Document) -> bool {
    match (&a.raw.document, &b.raw.document) {
        (Some(tl::enums::Document::Document(a)), Some(tl::enums::Document::Document(b))) => {
            a.id == b.id
                && a.access_hash == b.access_hash
                && a.size == b.size
                && a.mime_type == b.mime_type
                && a.date == b.date
                && a.attributes == b.attributes
        }
        _ => false,
    }
}

pub fn validate_range(size: u64, range: Option<Range<u64>>) -> Result<Range<u64>> {
    let r = range.unwrap_or(0..size);
    if r.start > r.end || r.end > size {
        return Err(Error::Invalid("requested range is outside the document"));
    }
    Ok(r)
}
impl Telegram {
    pub fn remaining_cooldown(&self) -> Option<Duration> {
        let guard = self
            .transfer_cooldown
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.and_then(|until| until.checked_duration_since(std::time::Instant::now()))
    }
    fn transfer_ready(&self) -> std::result::Result<(), PartError> {
        if let Some(remaining) = self.remaining_cooldown() {
            return Err(PartError::RetryAfter(remaining));
        }
        Ok(())
    }
    pub(crate) fn record_wait(&self, e: &grammers_client::InvocationError) {
        if let grammers_client::InvocationError::Rpc(r) = e {
            if r.code == 420 {
                if let Some(secs) = r.value {
                    let until = std::time::Instant::now() + Duration::from_secs(u64::from(secs));
                    let mut guard = self
                        .transfer_cooldown
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    *guard = Some(guard.map_or(until, |old| old.max(until)));
                }
            }
        }
    }
    fn classify(&self, e: grammers_client::InvocationError) -> PartError {
        self.record_wait(&e);
        part_error(e)
    }
    pub(crate) fn start_transfer(&self) -> Result<()> {
        self.transfer_ready()
            .map_err(|e| Error::Transfer(re_teledrive_transfer::Error::Remote(e)))
    }
    pub async fn upload_stream<R: AsyncRead + Unpin>(
        &self,
        c: &StorageChannel,
        source: &mut R,
        size: u64,
        name: &str,
        mime: &str,
        caption: &str,
    ) -> Result<i32> {
        Ok(self
            .send_stream(c, source, size, name, mime, caption)
            .await
            .map_err(UploadAttemptError::into_error)?
            .id())
    }
    /// Use the actual response to the single upload, never a later lookup, as
    /// the journal receipt. If the server may have accepted an upload but the
    /// response does not identify its document, return an error.
    pub async fn upload_stream_with_receipt<R: AsyncRead + Unpin>(
        &self,
        c: &StorageChannel,
        source: &mut R,
        size: u64,
        name: &str,
        mime: &str,
        caption: &str,
    ) -> std::result::Result<OrdinaryDocumentId, UploadAttemptError> {
        if !c.is_creator() || !c.is_private_broadcast() {
            return Err(UploadAttemptError::NotSent(Error::Invalid(
                "owned private channel required",
            )));
        }
        let msg = self
            .send_stream(c, source, size, name, mime, caption)
            .await?;
        let (_, receipt) =
            comparison_identity(c, &msg, msg.id(), Some(name), size, false, Some(caption))
                .map_err(UploadAttemptError::Uncertain)?;
        Ok(receipt)
    }
    async fn send_stream<R: AsyncRead + Unpin>(
        &self,
        c: &StorageChannel,
        source: &mut R,
        size: u64,
        name: &str,
        mime: &str,
        caption: &str,
    ) -> std::result::Result<Message, UploadAttemptError> {
        if name.is_empty() || name.contains(['/', '\\', '\0']) {
            return Err(UploadAttemptError::NotSent(Error::Invalid(
                "provide a file basename, not a path",
            )));
        }
        if size > 4 * 1024 * 1024 * 1024 {
            return Err(UploadAttemptError::NotSent(Error::Invalid(
                "segment this file before uploading it",
            )));
        }
        let size = usize::try_from(size).map_err(|_| {
            UploadAttemptError::NotSent(Error::Invalid("document is too large for platform"))
        })?;
        size.checked_add(512 * 1024 - 1)
            .ok_or(UploadAttemptError::NotSent(Error::Invalid(
                "upload too large for this platform",
            )))?;
        self.start_transfer()
            .map_err(UploadAttemptError::before_send)?;
        let mut exact = source.take(size as u64);
        let wire_name = telegram_wire_filename(name).into_owned();
        let upload = self
            .download_client
            .upload_stream(&mut exact, size, wire_name)
            .await
            .map_err(|e| {
                if let Some(rpc) = e
                    .get_ref()
                    .and_then(|inner| inner.downcast_ref::<grammers_client::InvocationError>())
                {
                    self.record_wait(rpc);
                }
                UploadAttemptError::before_send(Error::Io(e))
            })?;
        if exact.limit() != 0 {
            return Err(UploadAttemptError::NotSent(Error::Invalid(
                "source file shortened during upload",
            )));
        }
        let msg = InputMessage::new()
            .text(caption)
            .mime_type(mime)
            .file(upload)
            .silent(true);
        self.start_transfer()
            .map_err(UploadAttemptError::before_send)?;
        Ok(self
            .download_client
            .send_message(c.peer, msg)
            .await
            .map_err(|e| {
                self.record_wait(&e);
                UploadAttemptError::after_send(e)
            })?)
    }
    pub async fn upload_file(
        &self,
        c: &StorageChannel,
        path: impl AsRef<Path>,
        name: &str,
        mime: &str,
        caption: &str,
    ) -> Result<i32> {
        let mut file = tokio::fs::File::open(path).await?;
        let meta = file.metadata().await?;
        if !meta.is_file() {
            return Err(Error::Invalid("upload source must be a regular file"));
        }
        self.upload_stream(c, &mut file, meta.len(), name, mime, caption)
            .await
    }
    async fn comparison_account(&self, c: &StorageChannel, account: i64) -> Result<()> {
        self.start_transfer()?;
        if account <= 0 || !c.is_creator() || !c.is_private_broadcast() {
            return Err(Error::Invalid(
                "same authorized account and owned private channel required",
            ));
        }
        let users = self
            .download_client
            .invoke(&tl::functions::users::GetUsers {
                id: vec![tl::enums::InputUser::UserSelf],
            })
            .await
            .map_err(|e| {
                self.record_wait(&e);
                Error::Protocol(e)
            })?;
        if !matches!(users.as_slice(),[tl::enums::User::User(raw)] if raw.is_self&&!raw.bot&&!raw.deleted&&raw.id==account)
        {
            return Err(Error::Invalid("same authorized account required"));
        }
        Ok(())
    }
    async fn comparison_fetch(
        &self,
        c: &StorageChannel,
        w: Comparison<'_>,
    ) -> Result<(Document, OrdinaryDocumentId)> {
        self.comparison_account(c, w.account_id).await?;
        let mut rows = self
            .download_client
            .get_messages_by_id(c.peer, &[w.message_id])
            .await
            .map_err(|e| {
                self.record_wait(&e);
                Error::Protocol(e)
            })?;
        let [Some(msg)] = rows.as_mut_slice() else {
            return Err(Error::Invalid("document not found"));
        };
        comparison_identity(
            c,
            msg,
            w.message_id,
            w.expected_name,
            w.expected_size,
            true,
            w.expected_caption,
        )
    }
    /// Lightweight read-only proof that the expected document is currently
    /// present and eligible. Errors mean not comparable, not duplicate.
    pub async fn verify_owned_document(
        &self,
        c: &StorageChannel,
        account_id: i64,
        message_id: i32,
        expected_name: Option<&str>,
        expected_size: u64,
    ) -> Result<OrdinaryDocumentId> {
        let w = Comparison {
            account_id,
            message_id,
            expected_name,
            expected_size,
            expected_caption: None,
        };
        Ok(self.comparison_fetch(c, w).await?.1)
    }

    /// Read-only proof for an unindexed ordinary recovery candidate. Bind
    /// the current full caption as well as the ordinary document metadata.
    pub async fn verify_with_caption(
        &self,
        c: &StorageChannel,
        account_id: i64,
        message_id: i32,
        expected_name: Option<&str>,
        expected_size: u64,
        caption: &str,
    ) -> Result<OrdinaryDocumentId> {
        let w = Comparison {
            account_id,
            message_id,
            expected_name,
            expected_size,
            expected_caption: Some(caption),
        };
        Ok(self.comparison_fetch(c, w).await?.1)
    }
    /// Read-only batched verification of up to [`VERIFY_BATCH_LIMIT`] owned documents.
    ///
    /// Performs a single account-binding check and a single `get_messages_by_id` RPC
    /// for the entire batch, preserving per-document verification errors.
    pub async fn verify_owned_documents_batch(
        &self,
        c: &StorageChannel,
        account_id: i64,
        items: &[DocumentVerifyRequest<'_>],
    ) -> Result<Vec<Result<OrdinaryDocumentId>>> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        if items.len() > VERIFY_BATCH_LIMIT {
            return Err(Error::Invalid("verify batch exceeds limit"));
        }
        self.comparison_account(c, account_id).await?;
        let ids = collect_unique_positive_ids(items);
        if ids.is_empty() {
            return Ok(items
                .iter()
                .map(|_| Err(Error::Invalid("unverified storage document")))
                .collect());
        }
        let rows = self
            .download_client
            .get_messages_by_id(c.peer, &ids)
            .await
            .map_err(|e| {
                self.record_wait(&e);
                Error::Protocol(e)
            })?;
        let by_id: std::collections::HashMap<i32, &Message> = rows
            .iter()
            .flatten()
            .map(|msg| (msg.id(), msg))
            .collect();
        Ok(items
            .iter()
            .map(|item| {
                let Some(msg) = by_id.get(&item.message_id) else {
                    return Err(Error::Invalid("document not found"));
                };
                comparison_identity(
                    c,
                    msg,
                    item.message_id,
                    item.expected_name,
                    item.expected_size,
                    true,
                    item.expected_caption,
                )
                .map(|(_, receipt)| receipt)
            })
            .collect())
    }
    /// Read an ordinary document for an authorized duplicate comparison.
    /// Callers supply current account-bound manifest data, compare all bytes,
    /// and only accept the result after a successful final identity check.
    pub async fn download_for_comparison<W: AsyncWrite + Unpin>(
        &self,
        c: &StorageChannel,
        account_id: i64,
        message_id: i32,
        expected_name: Option<&str>,
        expected_size: u64,
        writer: &mut W,
    ) -> Result<OrdinaryDocumentId> {
        let w = Comparison {
            account_id,
            message_id,
            expected_name,
            expected_size,
            expected_caption: None,
        };
        self.download_comparison(c, w, writer).await
    }

    /// Compare an unindexed candidate while requiring its exact caption at
    /// every fetch, including file-reference renewal and final revalidation.
    pub async fn compare_with_caption<W: AsyncWrite + Unpin>(
        &self,
        c: &StorageChannel,
        account_id: i64,
        message_id: i32,
        expected_name: Option<&str>,
        expected_size: u64,
        caption: &str,
        writer: &mut W,
    ) -> Result<OrdinaryDocumentId> {
        self.download_comparison(
            c,
            Comparison {
                account_id,
                message_id,
                expected_name,
                expected_size,
                expected_caption: Some(caption),
            },
            writer,
        )
        .await
    }

    async fn download_comparison<W: AsyncWrite + Unpin>(
        &self,
        c: &StorageChannel,
        w: Comparison<'_>,
        writer: &mut W,
    ) -> Result<OrdinaryDocumentId> {
        // Use the same ordered, bounded transfer implementation as a normal
        // download. For comparisons its strict reference policy is mandatory.
        let (n, receipt) = self
            .download_inner(
                c,
                w.message_id,
                None,
                writer,
                &Config::default(),
                &Control::default(),
                Some(w),
            )
            .await?;
        if n != w.expected_size {
            return Err(Error::Invalid("short comparison"));
        }
        receipt.ok_or(Error::Invalid("comparison identity missing"))
    }
    /// Write exactly the half-open range, or the entire document. No shell, temporary file,
    /// externally supplied URL, or whole-file allocation. The caller owns cancellation and commit.
    pub async fn download_to<W: AsyncWrite + Unpin>(
        &self,
        c: &StorageChannel,
        id: i32,
        range: Option<Range<u64>>,
        writer: &mut W,
    ) -> Result<u64> {
        self.download_controlled(
            c,
            id,
            range,
            writer,
            &Config::default(),
            &Control::default(),
        )
        .await
    }
    /// Supply a cancel/pause control for the queue UI, and an optional bounded transfer window.
    pub async fn download_controlled<W: AsyncWrite + Unpin>(
        &self,
        c: &StorageChannel,
        id: i32,
        range: Option<Range<u64>>,
        writer: &mut W,
        cfg: &Config,
        control: &Control,
    ) -> Result<u64> {
        self.download_inner(c, id, range, writer, cfg, control, None)
            .await
            .map(|r| r.0)
    }

    async fn download_inner<W: AsyncWrite + Unpin>(
        &self,
        c: &StorageChannel,
        id: i32,
        range: Option<Range<u64>>,
        writer: &mut W,
        cfg: &Config,
        control: &Control,
        comparison: Option<Comparison<'_>>,
    ) -> Result<(u64, Option<OrdinaryDocumentId>)> {
        if control.is_cancelled() {
            return Err(Error::Transfer(re_teledrive_transfer::Error::Cancelled));
        }
        cfg.validate().map_err(Error::Transfer)?;
        self.start_transfer()?;
        let (doc, witness) = if let Some(w) = comparison {
            let (doc, receipt) = self.comparison_fetch(c, w).await?;
            (doc, Some(receipt))
        } else {
            let msg = self
                .download_client
                .get_messages_by_id(c.peer, &[id])
                .await
                .map_err(|e| {
                    self.record_wait(&e);
                    Error::Protocol(e)
                })?
                .into_iter()
                .flatten()
                .next()
                .ok_or(Error::Invalid("message not found"))?;
            let Some(Media::Document(doc)) = msg.media() else {
                return Err(Error::Invalid("message contains no document"));
            };
            (doc, None)
        };
        let size =
            u64::try_from(doc.size()).map_err(|_| Error::Invalid("invalid document size"))?;
        let range = validate_range(size, range)?;
        let state = RwLock::new((0u64, Arc::new(doc)));
        let state = &state;
        let client = &self.download_client;
        let metrics = async_download(
            size,
            range,
            writer,
            cfg,
            control,
            |offset, chunk| async move {
                self.transfer_ready()?;
                let part = i32::try_from(offset / (chunk as u64))
                    .map_err(|_| PartError::Fatal("range offset too large".into()))?;
                let (version, document) = {
                    let lock = state.read().await;
                    (lock.0, Arc::clone(&lock.1))
                };
                let mut dl = client
                    .iter_download(&*document)
                    .chunk_size(chunk as i32)
                    .skip_chunks(part);
                let bytes = match dl.next().await {
                    // Re-fetch at most once per part. Do not switch documents after an edit.
                    Err(e) if e.is("FILE_REFERENCE_EXPIRED") || e.is("FILE_REFERENCE_*") => {
                        let updated = {
                            let mut lock = state.write().await;
                            if version == lock.0 {
                                let new = if let Some(w) = comparison {
                                    let (fresh, receipt) =
                                        self.comparison_fetch(c, w).await.map_err(|err| {
                                            if let Some(wait)=err.retry_after(){
                                                PartError::RetryAfter(wait)
                                            } else {
                                                PartError::Fatal("document comparison reference cannot be verified".into())
                                            }
                                        })?;
                                    if Some(receipt) != witness
                                        || !exact_same_document(&document, &fresh)
                                    {
                                        return Err(PartError::Fatal(
                                            "comparison document changed".into(),
                                        ));
                                    }
                                    fresh
                                } else {
                                    let fresh = client
                                        .get_messages_by_id(c.peer, &[id])
                                        .await
                                        .map_err(|e| self.classify(e))?
                                        .into_iter()
                                        .flatten()
                                        .next()
                                        .and_then(|m| m.media());
                                    let Some(Media::Document(new)) = fresh else {
                                        return Err(PartError::Fatal(
                                            "source document is no longer available".into(),
                                        ));
                                    };
                                    if document.id() != new.id() || document.size() != new.size() {
                                        return Err(PartError::Fatal(
                                            "source document changed".into(),
                                        ));
                                    }
                                    new
                                };
                                lock.1 = Arc::new(new);
                                lock.0 += 1;
                            }
                            Arc::clone(&lock.1)
                        };
                        client
                            .iter_download(&*updated)
                            .chunk_size(chunk as i32)
                            .skip_chunks(part)
                            .next()
                            .await
                            .map_err(|e| self.classify(e))?
                    }
                    other => other.map_err(|e| self.classify(e))?,
                };
                bytes.ok_or_else(|| PartError::Fatal("truncated Telegram document".into()))
            },
        )
        .await
        .map_err(Error::Transfer)?;
        if let Some(w) = comparison {
            let (fresh, receipt) = self.comparison_fetch(c, w).await?;
            let initial = state.read().await;
            if Some(receipt) != witness || !exact_same_document(&initial.1, &fresh) {
                return Err(Error::Invalid("comparison document changed after read"));
            }
        }
        Ok((metrics.bytes, witness))
    }
}

fn part_error(e: grammers_client::InvocationError) -> PartError {
    use grammers_client::InvocationError as E;
    match &e {
        E::Rpc(r) if r.code == 420 && r.value.is_some() => {
            PartError::RetryAfter(Duration::from_secs(u64::from(r.value.unwrap_or(0))))
        }
        E::Rpc(r) if r.code >= 500 => PartError::Transient(e.to_string()),
        E::Io(io)
            if matches!(
                io.kind(),
                std::io::ErrorKind::TimedOut
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::Interrupted
                    | std::io::ErrorKind::ConnectionAborted
            ) =>
        {
            PartError::Transient(e.to_string())
        }
        _ => PartError::Fatal(e.to_string()),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn channel_fixture() -> tl::types::Channel {
        tl::types::Channel {
            creator: true,
            left: false,
            broadcast: true,
            verified: false,
            megagroup: false,
            restricted: false,
            signatures: false,
            min: false,
            scam: false,
            has_link: false,
            has_geo: false,
            slowmode_enabled: false,
            call_active: false,
            call_not_empty: false,
            fake: false,
            gigagroup: false,
            noforwards: false,
            join_to_send: false,
            join_request: false,
            forum: false,
            stories_hidden: false,
            stories_hidden_min: false,
            stories_unavailable: false,
            signature_profiles: false,
            autotranslation: false,
            broadcast_messages_allowed: false,
            monoforum: false,
            forum_tabs: false,
            id: 42,
            access_hash: Some(123),
            title: "fixture".into(),
            username: None,
            photo: tl::enums::ChatPhoto::Empty,
            date: 0,
            restriction_reason: None,
            admin_rights: None,
            banned_rights: None,
            default_banned_rights: None,
            participants_count: None,
            usernames: None,
            stories_max_id: None,
            color: None,
            profile_color: None,
            emoji_status: None,
            level: None,
            subscription_until_date: None,
            bot_verification_icon: None,
            send_paid_messages_stars: None,
            linked_monoforum_id: None,
        }
    }
    fn doc_fixture() -> tl::types::MessageMediaDocument {
        tl::types::MessageMediaDocument {
            nopremium: false,
            spoiler: false,
            video: false,
            round: false,
            voice: false,
            document: Some(
                tl::types::Document {
                    id: 123,
                    access_hash: 456,
                    file_reference: vec![1],
                    date: 17,
                    mime_type: "application/octet-stream".into(),
                    size: 3,
                    thumbs: None,
                    video_thumbs: None,
                    dc_id: 2,
                    attributes: vec![
                        tl::types::DocumentAttributeFilename {
                            file_name: "x.txt".into(),
                        }
                        .into(),
                    ],
                }
                .into(),
            ),
            alt_documents: None,
            video_cover: None,
            video_timestamp: None,
            ttl_seconds: None,
        }
    }
    fn message_fixture() -> tl::types::Message {
        tl::types::Message {
            out: false,
            mentioned: false,
            media_unread: false,
            silent: false,
            post: true,
            from_scheduled: false,
            legacy: false,
            edit_hide: false,
            pinned: false,
            noforwards: false,
            invert_media: false,
            offline: false,
            video_processing_pending: false,
            paid_suggested_post_stars: false,
            paid_suggested_post_ton: false,
            id: 7,
            from_id: None,
            from_boosts_applied: None,
            peer_id: tl::types::PeerChannel { channel_id: 42 }.into(),
            saved_peer_id: None,
            fwd_from: None,
            via_bot_id: None,
            via_business_bot_id: None,
            reply_to: None,
            date: 0,
            message: String::new(),
            media: Some(doc_fixture().into()),
            reply_markup: None,
            entities: None,
            views: None,
            forwards: None,
            replies: None,
            edit_date: None,
            post_author: None,
            grouped_id: None,
            reactions: None,
            restriction_reason: None,
            ttl_period: None,
            quick_reply_shortcut_id: None,
            effect: None,
            factcheck: None,
            report_delivery_until_date: None,
            paid_message_stars: None,
            suggested_post: None,
        }
    }
    #[test]
    fn comparison_rejects_changed_private_channel_and_forbidden_flags() {
        let c = channel_fixture();
        let expected =
            grammers_session::defs::PeerId::from(tl::types::PeerChannel { channel_id: 42 })
                .bot_api_dialog_id();
        assert!(comparison_channel(&c, expected));
        assert!(!comparison_channel(&c, expected - 1));
        for bad in [
            tl::types::Channel {
                creator: false,
                ..c.clone()
            },
            tl::types::Channel {
                noforwards: true,
                ..c.clone()
            },
            tl::types::Channel {
                left: true,
                ..c.clone()
            },
            tl::types::Channel {
                min: true,
                ..c.clone()
            },
            tl::types::Channel {
                restricted: true,
                ..c.clone()
            },
            tl::types::Channel {
                megagroup: true,
                ..c.clone()
            },
            tl::types::Channel {
                username: Some("public".into()),
                ..c.clone()
            },
        ] {
            assert!(!comparison_channel(&bad, expected));
        }
        let m = message_fixture();
        assert!(comparison_raw(&m));
        for bad in [
            tl::types::Message {
                noforwards: true,
                ..m.clone()
            },
            tl::types::Message {
                ttl_period: Some(1),
                ..m.clone()
            },
            tl::types::Message {
                restriction_reason: Some(vec![]),
                ..m.clone()
            },
            tl::types::Message {
                paid_message_stars: Some(1),
                ..m.clone()
            },
        ] {
            assert!(!comparison_raw(&bad));
        }
    }
    #[test]
    fn comparison_rejects_bad_size_name_and_expiry_and_never_switches_document() {
        let d = doc_fixture();
        assert!(comparison_doc(&d, Some("x.txt"), 3));
        assert!(!comparison_doc(&d, Some("other.txt"), 3));
        assert!(!comparison_doc(&d, Some("x.txt"), 4));
        assert!(!comparison_doc(
            &tl::types::MessageMediaDocument {
                ttl_seconds: Some(1),
                ..d.clone()
            },
            Some("x.txt"),
            3
        ));
        assert!(!comparison_doc(
            &tl::types::MessageMediaDocument {
                document: None,
                ..d.clone()
            },
            Some("x.txt"),
            3
        ));
        let original = Document::from_raw_media(d.clone());
        let Some(tl::enums::Document::Document(mut raw)) = d.document.clone() else {
            panic!()
        };
        raw.file_reference = vec![2];
        let fresh = Document::from_raw_media(tl::types::MessageMediaDocument {
            document: Some(raw.clone().into()),
            ..d.clone()
        });
        assert!(exact_same_document(&original, &fresh));
        raw.id += 1;
        let replaced = Document::from_raw_media(tl::types::MessageMediaDocument {
            document: Some(raw.into()),
            ..d.clone()
        });
        assert!(!exact_same_document(&original, &replaced));
    }
    #[test]
    fn unindexed_recovery_requires_exact_caption_even_for_identical_document() {
        let old = "teledrive_file:{\"folder\":\"/before\"}";
        let new = "teledrive_file:{\"folder\":\"/after\"}";
        let mut original = message_fixture();
        original.message = old.into();
        let a = comparison_message(&original, Some("x.txt"), 3, Some(old)).unwrap();
        let mut moved = original.clone();
        moved.message = new.into();
        let b = comparison_message(&moved, Some("x.txt"), 3, None).unwrap();
        assert!(exact_same_document(&a, &b));
        assert!(comparison_message(&moved, Some("x.txt"), 3, Some(old)).is_none());
        assert!(comparison_message(&moved, Some("x.txt"), 3, Some(new)).is_some());
        // Even a whitespace-only caption change is not the same recovery witness.
        moved.message = format!("{old} ");
        assert!(comparison_message(&moved, Some("x.txt"), 3, Some(old)).is_none());
    }

    #[test]
    fn error_retry_after_exposes_server_wait_and_active_transfer_cooldown() {
        assert_eq!(
            Error::Protocol(rpc(420, "FLOOD_WAIT", Some(31))).retry_after(),
            Some(Duration::from_secs(31))
        );
        assert_eq!(
            Error::Io(std::io::Error::other(rpc(420, "FLOOD_WAIT", Some(37)))).retry_after(),
            Some(Duration::from_secs(37))
        );
        assert_eq!(
            Error::Transfer(re_teledrive_transfer::Error::Remote(PartError::RetryAfter(
                Duration::from_secs(10)
            )))
            .retry_after(),
            Some(Duration::from_secs(10))
        );
        assert!(
            Error::Protocol(rpc(420, "FLOOD_WAIT", None))
                .retry_after()
                .is_none()
        );
        assert!(
            Error::Protocol(rpc(403, "CHANNEL_PRIVATE", None))
                .retry_after()
                .is_none()
        );
    }
    #[test]
    fn upload_attempt_marks_only_definite_rejections_as_retriable() {
        assert!(
            matches!(UploadAttemptError::after_send(rpc(420,"FLOOD_WAIT",Some(90))),UploadAttemptError::FloodWait(d) if d==Duration::from_secs(90))
        );
        assert!(matches!(
            UploadAttemptError::after_send(rpc(420, "FLOOD_WAIT", None)),
            UploadAttemptError::Uncertain(_)
        ));
        assert!(matches!(
            UploadAttemptError::after_send(rpc(500, "INTERNAL", None)),
            UploadAttemptError::Uncertain(_)
        ));
        assert!(matches!(
            UploadAttemptError::before_send(Error::Invalid("staged file changed")),
            UploadAttemptError::NotSent(_)
        ));
        assert!(
            matches!(UploadAttemptError::before_send(Error::Transfer(re_teledrive_transfer::Error::Remote(PartError::RetryAfter(Duration::from_secs(37))))),UploadAttemptError::FloodWait(d) if d==Duration::from_secs(37))
        );
    }
    fn rpc(code: i32, name: &str, value: Option<u32>) -> grammers_client::InvocationError {
        grammers_client::InvocationError::Rpc(grammers_mtsender::RpcError {
            code,
            name: name.into(),
            value,
            caused_by: None,
        })
    }
    #[test]
    fn after_send_treats_explicit_upload_part_rejections_as_retriable_not_sent() {
        for name in ["FILE_PART_MISSING", "FILE_PARTS_INVALID"] {
            match UploadAttemptError::after_send(rpc(400, name, None)) {
                UploadAttemptError::NotSent(err) => assert!(err.is_transient_upload_error()),
                other => panic!("expected NotSent for {name}, got {other:?}"),
            }
        }
        assert!(matches!(
            UploadAttemptError::after_send(rpc(420, "FLOOD_WAIT", Some(12))),
            UploadAttemptError::FloodWait(d) if d == Duration::from_secs(12)
        ));
        assert!(matches!(
            UploadAttemptError::after_send(rpc(500, "INTERNAL", None)),
            UploadAttemptError::Uncertain(_)
        ));
    }

    #[test]
    fn collect_unique_positive_ids_deduplicates_and_filters_non_positive() {
        let req = |message_id| DocumentVerifyRequest {
            message_id,
            expected_name: None,
            expected_size: 1,
            expected_caption: None,
        };
        let ids = collect_unique_positive_ids(&[req(10), req(0), req(-3), req(20), req(10), req(5)]);
        assert_eq!(ids, vec![10, 20, 5]);
    }

    #[test]
    fn transient_upload_error_classifies_only_retriable_transport_failures() {
        use grammers_client::InvocationError as Invoke;
        assert!(
            Error::Io(std::io::Error::from(std::io::ErrorKind::TimedOut))
                .is_transient_upload_error()
        );
        assert!(
            Error::Io(std::io::Error::from(std::io::ErrorKind::ConnectionReset))
                .is_transient_upload_error()
        );
        assert!(Error::Protocol(Invoke::Dropped).is_transient_upload_error());
        assert!(Error::Protocol(rpc(500, "INTERNAL", None)).is_transient_upload_error());
        assert!(Error::Protocol(rpc(400, "FILE_PART_MISSING", None)).is_transient_upload_error());

        assert!(!Error::Protocol(rpc(403, "CHANNEL_PRIVATE", None)).is_transient_upload_error());
        assert!(
            !Error::Protocol(rpc(403, "CHAT_WRITE_FORBIDDEN", None)).is_transient_upload_error()
        );
        assert!(
            !Error::Protocol(rpc(401, "AUTH_KEY_UNREGISTERED", None)).is_transient_upload_error()
        );
        assert!(!Error::Protocol(rpc(420, "FLOOD_WAIT", Some(12))).is_transient_upload_error());
        assert!(!Error::Invalid("staged file changed").is_transient_upload_error());
    }
    #[test]
    fn telegram_wire_filename_preserves_short_and_normalizes_long_names() {
        let short = "photo-01.jpeg";
        assert!(matches!(
            telegram_wire_filename(short),
            std::borrow::Cow::Borrowed("photo-01.jpeg")
        ));

        for (long, expected_ext) in [
            (
                "Snapshot.png - 012345 sample_name caption_here extra_text! more words_and-dashes.jpeg",
                ".jpeg",
            ),
            (
                "Clip-Title-v1.2.3-A-Very-Long-Recording-Name-For-Upload-Test-1080p-H264.mp4",
                ".mp4",
            ),
            (
                "Archive-With-Many-Separators_and.dots_exceeding_sixty_bytes_limit_final.part001",
                ".part001",
            ),
        ] {
            assert!(long.len() > TELEGRAM_MAX_WIRE_NAME_BYTES);
            let wire = telegram_wire_filename(long);
            assert!(wire.len() <= TELEGRAM_MAX_WIRE_NAME_BYTES);
            assert!(wire.ends_with(expected_ext));
            assert!(wire.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.'));
            assert!(document_name_matches(long, &wire));
            assert_eq!(wire, telegram_wire_filename(long));
        }

        // Long non-ASCII name falls back to "file_{hash}.{ext}" within 60 bytes.
        let cyrillic = "ОченьДлинноеИмяФайлаНаКириллицеДляПроверкиОбрезкиИХэшированияТелеграма.png";
        assert!(cyrillic.len() > TELEGRAM_MAX_WIRE_NAME_BYTES);
        let cyrillic_wire = telegram_wire_filename(cyrillic);
        assert!(cyrillic_wire.len() <= TELEGRAM_MAX_WIRE_NAME_BYTES);
        assert!(cyrillic_wire.starts_with("file_"));
        assert!(cyrillic_wire.ends_with(".png"));
        assert!(document_name_matches(cyrillic, &cyrillic_wire));

        // Distinct long names sharing a 70-char prefix produce distinct wire names and don't cross-match.
        let prefix = "shared_prefix_".repeat(5);
        let a = format!("{prefix}alpha.jpeg");
        let b = format!("{prefix}beta.jpeg");
        let wa = telegram_wire_filename(&a);
        let wb = telegram_wire_filename(&b);
        assert_ne!(wa, wb);
        assert!(document_name_matches(&a, &wa));
        assert!(!document_name_matches(&a, &wb));

        // comparison_doc accepts a server document carrying the deterministic wire filename.
        let mut doc = doc_fixture();
        if let Some(tl::enums::Document::Document(ref mut inner)) = doc.document {
            inner.attributes = vec![
                tl::types::DocumentAttributeFilename {
                    file_name: wa.into_owned(),
                }
                .into(),
            ];
        }
        assert!(comparison_doc(&doc, Some(&a), 3));
        assert!(!comparison_doc(&doc, Some(&b), 3));
    }

    #[test]
    fn document_name_matches_accepts_only_long_name_truncation() {
        let long = "a_very_long_camera_export_filename_with_many_characters_0123456789_abcdef_987654321.jpeg";
        assert!(long.len() > 60);
        // Exact match
        assert!(document_name_matches(long, long));
        // Plain prefix truncation
        assert!(document_name_matches(long, &long[..60]));
        // Extension-preserving truncation with trailing separator trimmed
        let ext_trunc =
            "a_very_long_camera_export_filename_with_many_characters_0123_.jpeg";
        assert!(document_name_matches(long, ext_trunc));
        // Wrong extension
        assert!(!document_name_matches(
            long,
            "a_very_long_camera_export_filename_with_many_characters_0123.png"
        ));
        // Too short prefix
        assert!(!document_name_matches(long, "a_very_long.jpeg"));
        // Unrelated long-ish name
        assert!(!document_name_matches(
            long,
            "completely_different_filename_with_enough_chars_012345.jpeg"
        ));
        // Short name must match exactly
        assert!(!document_name_matches("photo.jpeg", "photo.jpg"));
        assert!(!document_name_matches("short_file_name_1234.jpeg", "short_file_name_123.jpeg"));
        // Reject path separators
        assert!(!document_name_matches(long, "sub/a_very_long_camera_export.jpeg"));
        assert!(!document_name_matches(long, ""));
    }

    #[test]
    fn comparison_mismatch_diagnostics_report_granular_codes() {
        assert_eq!(
            Error::Invalid("document media required").upload_diagnostic(),
            Some("DOCUMENT_NOT_MEDIA")
        );
        assert_eq!(
            Error::Invalid("protected message flags rejected").upload_diagnostic(),
            Some("DOCUMENT_RAW_FLAG")
        );
        assert_eq!(
            Error::Invalid("protected or missing document").upload_diagnostic(),
            Some("DOCUMENT_MEDIA_FLAG")
        );
        assert_eq!(
            Error::Invalid("document size mismatch").upload_diagnostic(),
            Some("DOCUMENT_SIZE_MISMATCH")
        );
        assert_eq!(
            Error::Invalid("document filename mismatch").upload_diagnostic(),
            Some("DOCUMENT_NAME_MISMATCH")
        );
        assert_eq!(
            Error::Invalid("document caption mismatch").upload_diagnostic(),
            Some("DOCUMENT_CAPTION_MISMATCH")
        );
        assert_eq!(
            Error::Invalid("ordinary document required").upload_diagnostic(),
            Some("DOCUMENT_RESPONSE_MISMATCH")
        );
    }

    #[test]
    fn preserves_telegram_wait_and_does_not_retry_auth() {
        assert!(
            matches!(part_error(rpc(420,"FLOOD_WAIT",Some(480))),PartError::RetryAfter(d) if d==Duration::from_secs(480))
        );
        assert!(matches!(
            part_error(rpc(420, "FLOOD", None)),
            PartError::Fatal(_)
        ));
        assert!(matches!(
            part_error(rpc(403, "CHANNEL_PRIVATE", None)),
            PartError::Fatal(_)
        ));
        assert!(matches!(
            part_error(rpc(500, "INTERNAL", None)),
            PartError::Transient(_)
        ));
    }
}
