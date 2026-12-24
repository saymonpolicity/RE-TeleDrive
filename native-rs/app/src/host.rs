use crate::{
    E,
    native_session::{
        ConnectionRoute, LocalFolderImportError, LocalFolderImportReport, LocalFolderTree,
        NativeConnectIssue, NativeTelegramSettings, NativeWriteAccess, NativeWriteIssue,
        NativeWriteLevel, OwnedConnectionRoute, TelegramApplication, native_folder,
    },
    remote, storage,
};
use axum::{
    Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::Response,
    routing::post,
};
use re_teledrive_catalog as cat;
use re_teledrive_telegram::{LoginState, StorageChannel, Telegram};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{io::AsyncWriteExt, sync::Mutex};
use tower_http::services::ServeDir;
#[path = "blobs.rs"]
mod blobs;
#[path = "device_cloud.rs"]
mod device_cloud;
#[path = "media.rs"]
mod media;
#[path = "recovery.rs"]
mod recovery;
#[path = "upload_receipts.rs"]
mod upload_receipts;
#[path = "upload_resume.rs"]
mod upload_resume;
pub(crate) fn timestamp() -> u64 {
    now()
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
fn strval<'a>(v: &'a Value, key: &str) -> Result<&'a str, E> {
    v[key]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 4096)
        .ok_or_else(|| "missing or invalid field".into())
}
pub(crate) struct App {
    media: std::collections::HashMap<String, (String, u64)>,
    writable: bool,
    live_requested: bool,
    snapshot: Vec<cat::IndexMessage>,
    profile: PathBuf,
    tickets: std::collections::HashMap<String, (String, u64)>,
    telegram: Option<Arc<Telegram>>,
    native_application: Option<TelegramApplication>,
    native_login_issue: Option<NativeConnectIssue>,
    native_attempt: u64,
    native_login_configured: bool,
    native_write_scope: Arc<()>,
    native_write_binding: Option<NativeWriteBinding>,
    recovery: Option<recovery::Preview>,
    channel: Option<StorageChannel>,
    auth: &'static str,
    files: Vec<cat::TeleFile>,
    prefs: Value,
    loaded: bool,
    _lock: std::fs::File,
}
type Shared = Arc<Mutex<App>>;
#[derive(Clone, Copy)]
struct NativeWriteBinding {
    account_id: i64,
    channel_id: i64,
    level: NativeWriteLevel,
}
const NATIVE_WRITE_OFFER_TTL: Duration = Duration::from_secs(120);
const NATIVE_WRITE_VERIFY_LIMIT: Duration = Duration::from_secs(60);
const NATIVE_UPLOAD_VERIFY_LIMIT: Duration = Duration::from_secs(120);
const UPLOAD_PACING: Duration = Duration::from_millis(350);
const COOLDOWN_MARGIN: Duration = Duration::from_millis(300);
const COUNTDOWN_STEP_SECS: u64 = 5;

fn countdown_steps(seconds: u64) -> Vec<u64> {
    let mut steps = Vec::new();
    let mut remaining = seconds;
    while remaining > 0 {
        steps.push(remaining);
        remaining = remaining.saturating_sub(COUNTDOWN_STEP_SECS);
    }
    steps
}

async fn sleep_countdown(seconds: u64, margin: Duration, mut on_tick: impl FnMut(u64)) {
    for remaining in countdown_steps(seconds) {
        on_tick(remaining);
        tokio::time::sleep(Duration::from_secs(remaining.min(COUNTDOWN_STEP_SECS))).await;
    }
    if !margin.is_zero() {
        tokio::time::sleep(margin).await;
    }
}
fn folder(files: &[cat::TeleFile], req: &Value) -> Result<String, E> {
    if req["folderId"].is_null() {
        return Ok("/".into());
    }
    let id = strval(req, "folderId")?;
    files
        .iter()
        .find(|f| f.id() == id && f.is_dir())
        .map(|f| f.full_path())
        .ok_or_else(|| "unknown folder".into())
}
fn rows(files: &[cat::TeleFile], r: &Value) -> Result<Value, E> {
    fn tag<'a>(r: &'a Value, key: &str, default: &'a str) -> Result<&'a str, E> {
        if r[key].is_null() {
            Ok(default)
        } else {
            strval(r, key)
        }
    }
    let scope = strval(r, "scope")?.parse::<cat::ViewScope>()?;
    let path = folder(files, r)?;
    let category = match tag(r, "category", "all")? {
        "all" => None,
        tag => Some(tag.parse()?),
    };
    let sort = tag(
        r,
        "sort",
        match scope {
            cat::ViewScope::Search => "relevance",
            cat::ViewScope::Recent => "dateDesc",
            _ => "nameAsc",
        },
    )?
    .parse()?;
    let items = cat::list_view(
        files,
        cat::ViewOptions {
            scope,
            path: &path,
            query: match &r["query"] {
                Value::Null => "",
                Value::String(x) if x.len() <= 4096 => x,
                _ => return Err("invalid query".into()),
            },
            filters: cat::SearchFilters {
                date: tag(r, "dateRange", "all")?.parse()?,
                size: tag(r, "sizeRange", "all")?.parse()?,
            },
            category,
            sort,
        },
        now(),
    )?;
    Ok(
        json!({"items":items.into_iter().map(|f|json!({"id":f.id(),"name":f.name(),"kind":if f.is_dir(){"folder"}else{"file"},"size":f.number("size"),"modified":f.number("uploadedAt"),"archived":f.flag("archived"),"starred":f.flag("starred"),"mime":f.mime()})).collect::<Vec<_>>()}),
    )
}
fn dedicated_live_profile(profile: &Path) -> Result<(), E> {
    storage::session_dir(profile)?;
    // Do not open an account even if the offline catalog is a dangling symlink.
    match std::fs::symlink_metadata(profile.join("catalog.json")) {
        Ok(_) => Err("use a separate private live profile, not your local working catalog".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}
const NATIVE_CONNECT_LIMIT: Duration = Duration::from_secs(8);
async fn bounded_auth<T>(
    limit: Duration,
    auth: impl std::future::Future<Output = Result<bool, T>>,
) -> Option<&'static str> {
    match tokio::time::timeout(limit, auth).await {
        Ok(Ok(true)) => Some("ready"),
        Ok(Ok(false)) => Some("phone"),
        _ => None,
    }
}

async fn return_to_phone(
    auth: &mut &'static str,
    discard_challenge: impl std::future::Future<Output = Result<(), E>>,
) -> Result<(), E> {
    if *auth != "code" {
        return Err("change the phone number only while verifying a sign-in code".into());
    }
    discard_challenge.await?;
    *auth = "phone";
    Ok(())
}

fn app_credentials_rejected(error: &re_teledrive_telegram::Error) -> bool {
    let re_teledrive_telegram::Error::Protocol(rpc) = error else {
        return false;
    };
    [
        "API_ID_INVALID",
        "API_HASH_INVALID",
        "API_ID_PUBLISHED_FLOOD",
    ]
    .into_iter()
    .any(|name| rpc.is(name))
}

impl App {
    pub(crate) async fn open(profile: PathBuf, live: bool, writable: bool) -> Result<Self, E> {
        Self::open_with_route(profile, live, writable, ConnectionRoute::Environment).await
    }

    pub(crate) async fn open_with_route(
        profile: PathBuf,
        live: bool,
        writable: bool,
        route: ConnectionRoute<'_>,
    ) -> Result<Self, E> {
        if writable && !live {
            return Err("remote writes require a live profile".into());
        }
        // Validate an explicit live route before touching its account directory.
        // The offline branch intentionally does not even resolve the route.
        let proxy = if live {
            remote::selected_proxy(route)?
        } else {
            None
        };
        if live {
            dedicated_live_profile(&profile)?;
        }
        let lock = storage::lock(&profile)?;
        let (telegram, files, auth) = if live {
            let t = remote::open_resolved(&profile, proxy.as_deref())?;
            let state = if t.is_authorized().await? {
                "ready"
            } else {
                "phone"
            };
            (Some(Arc::new(t)), vec![], state)
        } else {
            (None, storage::files(&profile)?, "ready")
        };
        let prefs = storage::preferences(&profile)?;
        let mut app = Self::blank(profile, lock, prefs, live, writable);
        app.telegram = telegram;
        app.files = files;
        app.auth = auth;
        Ok(app)
    }

    pub(crate) async fn open_native_configured<F>(
        profile: PathBuf,
        writable: bool,
        select: F,
    ) -> Result<Self, E>
    where
        F: FnOnce(&Path) -> Result<OwnedConnectionRoute, E>,
    {
        dedicated_live_profile(&profile)?;
        let lock = storage::lock(&profile)?;
        let prefs = storage::preferences(&profile)?;
        let mut app = Self::blank(profile, lock, prefs, true, writable);
        let attempt = (|| {
            let route = select(&app.profile)?;
            let proxy = remote::selected_proxy(route.as_route())?;
            remote::open_resolved(&app.profile, proxy.as_deref())
        })();
        if let Ok(t) = attempt {
            if let Some(auth) = bounded_auth(NATIVE_CONNECT_LIMIT, t.is_authorized()).await {
                app.telegram = Some(Arc::new(t));
                app.auth = auth;
            } else {
                // Cancel further SDK activity if the bounded probe failed.
                t.disconnect();
            }
        }
        Ok(app)
    }
    pub(crate) async fn open_native_login<F>(
        profile: PathBuf,
        writable: bool,
        select: F,
    ) -> Result<Self, E>
    where
        F: FnOnce(&Path) -> Result<NativeTelegramSettings, NativeConnectIssue>,
    {
        dedicated_live_profile(&profile)?;
        let lock = storage::lock(&profile)?;
        let prefs = storage::preferences(&profile)?;
        let mut app = Self::blank(profile, lock, prefs, true, writable);
        app.native_login_configured = true;
        app.retry_native_login(select).await;
        Ok(app)
    }

    pub(crate) async fn retry_native_login<F>(&mut self, select: F)
    where
        F: FnOnce(&Path) -> Result<NativeTelegramSettings, NativeConnectIssue>,
    {
        // Neither changing configuration nor Retry may replace a connected
        // pool or invalidate a persisted authorized session.
        if !self.native_login_configured || !self.route_recovery_only() {
            return;
        }
        self.native_login_issue = match self.try_native_login(select).await {
            Ok(()) => None,
            Err(issue) => Some(issue),
        };
    }

    async fn try_native_login<F>(&mut self, select: F) -> Result<(), NativeConnectIssue>
    where
        F: FnOnce(&Path) -> Result<NativeTelegramSettings, NativeConnectIssue>,
    {
        use NativeConnectIssue::*;
        let selected = select(&self.profile)?;
        let proxy =
            remote::selected_proxy(selected.route.as_route()).map_err(|_| RouteUnavailable)?;
        // An ID-only legacy deployment can still open its authorized SDK
        // session. A fresh session must configure the full pair before login.
        let open = || {
            remote::open_resolved_with_id(&self.profile, proxy.as_deref(), selected.application.id)
        };
        #[cfg(feature = "native-proxy")]
        let telegram = if let Some(connector) = selected.connector {
            crate::storage::session_dir(&self.profile).map_err(|_| SessionUnavailable)?;
            re_teledrive_telegram::Telegram::open_routed(
                &self.profile.join("account"),
                selected.application.id,
                connector,
            )
            .map_err(|_| SessionUnavailable)?
        } else {
            open().map_err(|_| SessionUnavailable)?
        };
        #[cfg(not(feature = "native-proxy"))]
        let telegram = open().map_err(|_| SessionUnavailable)?;
        self.native_attempt = self.native_attempt.saturating_add(1);
        let state = match tokio::time::timeout(NATIVE_CONNECT_LIMIT, telegram.is_authorized()).await
        {
            Ok(Ok(auth)) => Some(if auth { "ready" } else { "phone" }),
            Ok(Err(error)) if app_credentials_rejected(&error) => {
                telegram.disconnect();
                return Err(ApplicationRejected);
            }
            _ => None,
        };
        if let Some(auth) = state {
            if auth != "phone" || selected.application.hash().is_some() {
                self.telegram = Some(Arc::new(telegram));
                self.native_application = Some(selected.application);
                self.auth = auth;
                return Ok(());
            }
        }
        telegram.disconnect();
        match state {
            Some("phone") => Err(MissingConfiguration),
            _ => Err(ConnectionUnavailable),
        }
    }

    pub(crate) fn native_login_outcome(&self) -> (Option<NativeConnectIssue>, u64) {
        (self.native_login_issue, self.native_attempt)
    }

    pub(crate) async fn change_native_login_phone(&mut self) -> Result<(), E> {
        // This is deliberately not a JSON/HTTP command. The native actor
        // owns the only mutable session and serializes authentication actions.
        let telegram = self.telegram.as_deref();
        return_to_phone(&mut self.auth, async {
            telegram
                .ok_or("no active Telegram sign-in")?
                .discard_pending_login_code()
                .await?;
            Ok(())
        })
        .await
    }

    #[cfg(feature = "native-thumbnails")]
    pub(crate) fn current_account_read(&self) -> Option<crate::native_avatar::CurrentAccountRead> {
        if self.auth != "ready" || !self.live_requested || !self.native_login_configured {
            return None;
        }
        Some(crate::native_avatar::CurrentAccountRead {
            telegram: Arc::clone(self.telegram.as_ref()?),
            scope: Arc::clone(&self.native_write_scope),
        })
    }
    #[cfg(feature = "native-thumbnails")]
    pub(crate) fn current_account_matches(
        &self,
        result: &crate::native_avatar::CurrentAccount,
    ) -> bool {
        self.auth == "ready"
            && self.live_requested
            && self.native_login_configured
            && self.telegram.as_ref().is_some_and(|transport| {
                std::ptr::eq(Arc::as_ptr(transport), result.transport.as_ptr())
            })
            && Arc::ptr_eq(&self.native_write_scope, &result.scope)
    }

    fn native_readonly_channel(&self) -> Result<(&Telegram, i64), NativeWriteIssue> {
        if !self.native_login_configured || self.auth != "ready" || !self.loaded || self.writable {
            return Err(NativeWriteIssue::Unavailable);
        }
        let t = self
            .telegram
            .as_deref()
            .ok_or(NativeWriteIssue::Unavailable)?;
        let id = self
            .channel
            .as_ref()
            .and_then(|c| native_broadcast_dialog_id(c.id))
            .ok_or(NativeWriteIssue::Unavailable)?;
        Ok((t, id))
    }

    pub(crate) async fn prepare_native_write_access(
        &self,
    ) -> Result<NativeWriteAccess, NativeWriteIssue> {
        let (t, channel_id) = self.native_readonly_channel()?;
        let (account_id, verified, level) =
            tokio::time::timeout(NATIVE_WRITE_VERIFY_LIMIT, async {
                let account = t
                    .account_identity()
                    .await
                    .map_err(|_| NativeWriteIssue::VerificationUnavailable)?;
                let (channel, _, level) = crate::commit::load_native_owned(t, channel_id).await?;
                Ok::<_, NativeWriteIssue>((account.id, channel, level))
            })
            .await
            .map_err(|_| NativeWriteIssue::VerificationUnavailable)??;
        // Prevent terminal/bidi control characters from obscuring the fixed
        // channel ID shown beside this remote-supplied display title.
        let title = verified.title.chars().filter(|c| !c.is_control() && !matches!(c,
            '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
        )).take(128).collect::<String>();
        Ok(NativeWriteAccess {
            scope: Arc::clone(&self.native_write_scope),
            account_id,
            channel_id,
            title: title.trim().to_owned(),
            level,
            until: std::time::Instant::now() + NATIVE_WRITE_OFFER_TTL,
        })
    }

    fn save_native_storage_hint(&mut self, account_id: i64, channel_id: i64) {
        if !self.native_login_configured {
            return;
        }
        let hint = json!({"account": account_id, "channel": channel_id});
        if self.prefs.get("nativeStorageHint") == Some(&hint) {
            return;
        }
        let mut next = self.prefs.clone();
        next["nativeStorageHint"] = hint;
        if storage::file_json(&self.profile, "settings.json", &next).is_ok() {
            self.prefs = next;
        }
    }

    pub(crate) async fn enable_native_write_access(
        &mut self,
        offer: NativeWriteAccess,
    ) -> Result<(), NativeWriteIssue> {
        let (t, current) = self.native_readonly_channel()?;
        if !offer.matches(&self.native_write_scope, current) {
            return Err(NativeWriteIssue::StaleOffer);
        }
        let binding = NativeWriteBinding {
            account_id: offer.account_id,
            channel_id: offer.channel_id,
            level: offer.level,
        };
        let (channel, snapshot) = Self::verify_native_bound_catalog(t, binding).await?;
        if !offer.matches(&self.native_write_scope, channel.id) {
            return Err(NativeWriteIssue::StaleOffer);
        }
        self.files = snapshot
            .iter()
            .flat_map(|r| r.chunk.files.iter().cloned())
            .collect();
        self.snapshot = snapshot;
        self.channel = Some(channel);
        self.native_write_binding = Some(binding);
        self.writable = true;
        self.save_native_storage_hint(binding.account_id, binding.channel_id);
        Ok(())
    }

    pub(crate) async fn verify_and_enable_native_write_access(
        &mut self,
        expected_channel_id: i64,
    ) -> Result<(), NativeWriteIssue> {
        let (t, current) = self.native_readonly_channel()?;
        if current != expected_channel_id {
            return Err(NativeWriteIssue::StaleOffer);
        }
        let (account_id, channel, snapshot, level) =
            tokio::time::timeout(NATIVE_WRITE_VERIFY_LIMIT, async {
                let account = t
                    .account_identity()
                    .await
                    .map_err(|_| NativeWriteIssue::VerificationUnavailable)?;
                let (channel, snapshot, level) =
                    crate::commit::load_native_owned(t, expected_channel_id).await?;
                Ok::<_, NativeWriteIssue>((account.id, channel, snapshot, level))
            })
            .await
            .map_err(|_| NativeWriteIssue::VerificationUnavailable)??;
        let binding = NativeWriteBinding {
            account_id,
            channel_id: expected_channel_id,
            level,
        };
        self.files = snapshot
            .iter()
            .flat_map(|r| r.chunk.files.iter().cloned())
            .collect();
        self.snapshot = snapshot;
        self.channel = Some(channel);
        self.native_write_binding = Some(binding);
        self.writable = true;
        self.save_native_storage_hint(account_id, expected_channel_id);
        Ok(())
    }

    pub(crate) async fn sync_native_drive(&mut self) -> Result<Result<(), NativeWriteIssue>, E> {
        self.check_ready()?;
        let Some(t) = self.telegram.clone() else {
            return Ok(Ok(()));
        };
        if !self.native_login_configured || self.writable {
            self.reload(true).await?;
            return Ok(Ok(()));
        }
        let saved = self.prefs["nativeStorage"].clone();
        let hint = self.prefs["nativeStorageHint"].clone();
        let account_id = match t.account_identity().await {
            Ok(account) => Ok(account.id),
            Err(err) if !saved.is_null() => return Err(err.into()),
            Err(_) => Err(NativeWriteIssue::VerificationUnavailable),
        };
        let channel = if !saved.is_null() {
            if let Ok(id_account) = account_id
                && saved["account"].as_i64() == Some(id_account)
            {
                let id = saved["channel"]
                    .as_i64()
                    .ok_or("invalid storage preference")?;
                crate::commit::owned_native_channel(&t, id).await?
            } else {
                remote::discover_channel(&t).await?
            }
        } else if let Ok(id_account) = account_id
            && hint["account"].as_i64() == Some(id_account)
            && let Some(hint_id) = hint["channel"].as_i64()
        {
            match crate::commit::owned_native_channel(&t, hint_id).await {
                Ok(ch) => ch,
                Err(NativeWriteIssue::OwnershipRequired) => remote::discover_channel(&t).await?,
                Err(issue) => return Err(issue.into()),
            }
        } else {
            remote::discover_channel(&t).await?
        };
        let discovered = crate::commit::discover_index_messages(&t, &channel).await?;
        let write_issue = match account_id {
            Ok(id_account) => {
                if channel.is_creator()
                    && channel.is_private_broadcast()
                    && native_broadcast_dialog_id(channel.id).is_some()
                {
                    match crate::commit::native_snapshot_from_messages(&discovered.messages) {
                        Ok((snapshot, level)) => {
                            let channel_id = channel.id;
                            self.files = snapshot
                                .iter()
                                .flat_map(|r| r.chunk.files.iter().cloned())
                                .collect();
                            self.snapshot = snapshot;
                            self.channel = Some(channel);
                            self.native_write_binding = Some(NativeWriteBinding {
                                account_id: id_account,
                                channel_id,
                                level,
                            });
                            self.writable = true;
                            self.loaded = true;
                            self.save_native_storage_hint(id_account, channel_id);
                            return Ok(Ok(()));
                        }
                        Err(issue) => issue,
                    }
                } else {
                    NativeWriteIssue::OwnershipRequired
                }
            }
            Err(issue) => issue,
        };
        let files = remote::select_catalog_from_discovered(&discovered)?;
        if self
            .channel
            .as_ref()
            .is_some_and(|prev| prev.id != channel.id)
        {
            self.revoke_native_write_access();
        }
        self.channel = Some(channel);
        self.files = files;
        self.loaded = true;
        Ok(Err(write_issue))
    }

    async fn verify_native_bound_catalog(
        t: &Telegram,
        binding: NativeWriteBinding,
    ) -> Result<(StorageChannel, Vec<cat::IndexMessage>), NativeWriteIssue> {
        Self::verify_native_bound_catalog_within(t, binding, NATIVE_WRITE_VERIFY_LIMIT).await
    }

    async fn verify_native_bound_catalog_within(
        t: &Telegram,
        binding: NativeWriteBinding,
        limit: Duration,
    ) -> Result<(StorageChannel, Vec<cat::IndexMessage>), NativeWriteIssue> {
        tokio::time::timeout(limit, async {
            let account = t
                .account_identity()
                .await
                .map_err(|_| NativeWriteIssue::VerificationUnavailable)?;
            if account.id != binding.account_id {
                return Err(NativeWriteIssue::StaleOffer);
            }
            let (channel, snapshot, level) =
                crate::commit::load_native_owned(t, binding.channel_id).await?;
            if level != binding.level {
                return Err(NativeWriteIssue::StaleOffer);
            }
            Ok((channel, snapshot))
        })
        .await
        .map_err(|_| NativeWriteIssue::VerificationUnavailable)?
    }

    pub(crate) fn native_write_enabled(&self) -> bool {
        self.live_requested && self.writable
    }

    fn native_write_allows(&self, action: &str) -> bool {
        self.writable
            && self.native_write_binding.map_or_else(
                || NativeWriteLevel::Full.allows(action),
                |b| b.level.allows(action),
            )
    }

    fn revoke_native_write_access(&mut self) {
        self.recovery = None;
        self.native_write_scope = Arc::new(());
        if self.native_write_binding.take().is_some() {
            self.writable = false;
        }
    }

    fn record_bad_native_app_credentials(&mut self, error: &(dyn std::error::Error + 'static)) {
        if !self.native_login_configured
            || self.auth != "phone"
            || !error
                .downcast_ref::<re_teledrive_telegram::Error>()
                .is_some_and(app_credentials_rejected)
        {
            return;
        }
        if let Some(telegram) = self.telegram.take() {
            telegram.disconnect();
        }
        self.auth = "unavailable";
        self.native_application = None;
        self.native_login_issue = Some(NativeConnectIssue::ApplicationRejected);
    }

    fn login_hash(&self) -> Result<std::borrow::Cow<'_, str>, E> {
        if self.native_login_configured {
            return self
                .native_application
                .as_ref()
                .and_then(TelegramApplication::hash)
                .map(std::borrow::Cow::Borrowed)
                .ok_or_else(|| "missing Telegram application hash".into());
        }
        std::env::var("TELEGRAM_API_HASH")
            .map(std::borrow::Cow::Owned)
            .map_err(|_| "missing Telegram application hash".into())
    }

    pub(crate) fn route_recovery_only(&self) -> bool {
        self.live_requested && self.telegram.is_none()
    }

    fn blank(
        profile: PathBuf,
        lock: std::fs::File,
        prefs: Value,
        live: bool,
        writable: bool,
    ) -> Self {
        Self {
            media: Default::default(),
            writable,
            live_requested: live,
            snapshot: vec![],
            profile,
            tickets: Default::default(),
            telegram: None,
            native_application: None,
            native_login_issue: None,
            native_attempt: 0,
            native_login_configured: false,
            native_write_scope: Arc::new(()),
            native_write_binding: None,
            recovery: None,
            channel: None,
            auth: if live { "unavailable" } else { "ready" },
            files: Vec::new(),
            prefs,
            loaded: !live,
            _lock: lock,
        }
    }
    fn state(&self) -> Value {
        let remote = self.live_requested;
        let mut caps = vec![];
        if remote && self.auth == "phone" {
            caps.push("login_qr");
        }
        if self.auth == "ready" {
            caps.extend(["set_setting", "download_url", "preview"]);
            if remote {
                caps.extend(["logout", "sync"]);
            }
            for action in [
                "create_folder",
                "rename",
                "move",
                "star",
                "archive",
                "trash",
                "restore",
            ] {
                if !remote || self.native_write_allows(action) {
                    caps.push(action);
                }
            }
            if !remote {
                caps.extend(["load_file", "delete"]);
            } else if self.can_native_upload() {
                caps.push(if self.native_write_binding.is_some() {
                    "upload"
                } else {
                    "load_file"
                });
            }
        }
        json!({"auth":self.auth,"mode":if remote{"telegram"}else{"local"},"name":if self.route_recovery_only(){"Telegram · connection unavailable"}else if remote&&self.writable{if self.can_native_upload(){"Telegram · writable preview"}else{"Telegram · folder creation only"}}else if remote{"Telegram · read-only preview"}else{"Local catalog · offline"},"usageBytes":self.files.iter().map(|f|f.number("size")).fold(0u64,u64::saturating_add),"theme":self.prefs["theme"],"language":self.prefs["language"],"capabilities":caps})
    }
    pub(crate) async fn run(&mut self, q: &Value) -> Result<Value, E> {
        let a = strval(q, "action")?;
        if a == "state" {
            return Ok(self.state());
        }
        if let Some(t) = &self.telegram {
            match (a, self.auth) {
                ("login_qr", "phone") => {
                    let hash = self.login_hash()?;
                    let (phase, fields) = match crate::qr::login(t, &hash).await {
                        Ok(response) => response,
                        Err(error) => {
                            self.record_bad_native_app_credentials(error.as_ref());
                            return Err(error);
                        }
                    };
                    self.auth = match phase.as_str() {
                        "phone" => "phone",
                        "ready" => "ready",
                        "password" => "password",
                        _ => return Err("unsupported response".into()),
                    };
                    let mut s = self.state();
                    if let Some(o) = fields.as_object() {
                        for (k, v) in o {
                            if matches!(k.as_str(), "qrMatrix" | "expiresAt") {
                                s[k] = v.clone()
                            }
                        }
                    }
                    return Ok(s);
                }
                ("login_phone", "phone") => {
                    let hash = self.login_hash()?;
                    if let Err(error) = t.request_login_code(strval(q, "phone")?, &hash).await {
                        self.record_bad_native_app_credentials(&error);
                        return Err(error.into());
                    }
                    self.auth = "code";
                    return Ok(self.state());
                }
                ("login_code", "code") => {
                    self.auth = match t.sign_in(strval(q, "code")?).await? {
                        LoginState::PasswordNeeded => "password",
                        LoginState::Ready => "ready",
                    };
                    return Ok(self.state());
                }
                ("login_password", "password") => {
                    t.check_password(strval(q, "password")?).await?;
                    self.auth = "ready";
                    return Ok(self.state());
                }
                ("logout", "ready") => {
                    t.sign_out().await?;
                    self.revoke_native_write_access();
                    self.files.clear();
                    self.snapshot.clear();
                    self.loaded = false;
                    self.channel = None;
                    self.tickets.clear();
                    self.media.clear();
                    if self
                        .prefs
                        .as_object()
                        .is_some_and(|o| o.contains_key("nativeStorageHint"))
                    {
                        let mut next = self.prefs.clone();
                        if let Some(o) = next.as_object_mut() {
                            o.remove("nativeStorageHint");
                        }
                        if storage::file_json(&self.profile, "settings.json", &next).is_ok() {
                            self.prefs = next;
                        }
                    }
                    self.auth = "phone";
                    if self.native_login_configured && self.login_hash().is_err() {
                        if let Some(telegram) = self.telegram.take() {
                            telegram.disconnect();
                        }
                        self.auth = "unavailable";
                        self.native_login_issue = Some(NativeConnectIssue::MissingConfiguration);
                    }
                    return Ok(self.state());
                }
                _ => {}
            }
        }
        if self.auth != "ready" {
            return Err("sign in first".into());
        }
        if a == "set_setting" {
            let k = strval(q, "key")?;
            let v = strval(q, "value")?;
            if !(k == "theme" && ["light", "system", "dark"].contains(&v)
                || k == "language"
                    && [
                        "en", "de", "es", "fr", "hi", "id", "ja", "pt-BR", "ru", "zh-CN", "zh-TW",
                    ]
                    .contains(&v))
            {
                return Err("unknown preference".into());
            }
            let mut next = self.prefs.clone();
            next[k] = json!(v);
            storage::file_json(&self.profile, "settings.json", &next)?;
            self.prefs = next;
            return Ok(self.state());
        }
        if a == "download_url" {
            return blobs::ticket(self, q);
        }
        if a == "preview" && self.loaded {
            return media::preview(self, q).await;
        }
        if let Some(t) = self.telegram.clone() {
            self.reload(a == "sync").await?;
            if a == "preview" {
                let f = self
                    .files
                    .iter()
                    .find(|f| Some(f.id()) == q["id"].as_str())
                    .ok_or("file not found")?;
                if !(f.mime().starts_with("text/")
                    || matches!(f.mime(), "application/json" | "application/xml"))
                    || f.is_encrypted()
                {
                    return Ok(json!({"kind":"unsupported"}));
                }
                let mut bytes = vec![];
                let n = remote::stream_item(
                    &t,
                    self.channel.as_ref().ok_or("no channel")?,
                    f,
                    &mut bytes,
                    Some(256 * 1024),
                )
                .await?;
                return Ok(
                    json!({"kind":"text","text":String::from_utf8_lossy(&bytes),"truncated":n<f.number("size")}),
                );
            }
            if !matches!(a, "list" | "sync") && !self.native_write_allows(a) {
                return Err("remote catalog writes are not enabled in the preview".into());
            }
        }
        if a == "list" {
            let mut result = rows(&self.files, q)?;
            result["capabilities"] = self.state()["capabilities"].clone();
            return Ok(result);
        }
        if a == "sync" {
            return Ok(self.state());
        }
        if matches!(a, "rename" | "create_folder") {
            let name = strval(q, "name")?;
            if name.trim().is_empty()
                || name.chars().count() > 255
                || name
                    .chars()
                    .any(|c| c.is_control() || matches!(c, '/' | '\\'))
                || matches!(name, "." | "..")
            {
                return Err("invalid file name".into());
            }
        }
        let mut purge = Vec::new();
        let mut next = self.files.clone();
        let id = q["id"].as_str().unwrap_or_default();
        let ids = if let Some(list) = q["ids"].as_array() {
            if !matches!(
                a,
                "move" | "star" | "archive" | "trash" | "restore" | "delete"
            ) || !q["id"].is_null()
                || list.is_empty()
                || list.len() > 1000
            {
                return Err("invalid bulk selection".into());
            }
            list.iter()
                .map(|v| {
                    v.as_str()
                        .filter(|x| !x.is_empty() && x.len() <= 4096)
                        .map(str::to_owned)
                        .ok_or("invalid selection")
                })
                .collect::<Result<Vec<_>, _>>()?
        } else {
            if !q["ids"].is_null() {
                return Err("invalid bulk selection".into());
            }
            if a == "rename" && id.is_empty() {
                return Err("unknown item".into());
            }
            vec![id.to_string()]
        };
        match a {
            "create_folder" => {
                let path = folder(&next, q)?;
                cat::create_folder(
                    &mut next,
                    &path,
                    strval(q, "name")?,
                    &self
                        .channel
                        .as_ref()
                        .map(|c| c.id.to_string())
                        .unwrap_or_else(|| "local".into()),
                    now(),
                )?;
            }
            "rename" => cat::rename(&mut next, id, strval(q, "name")?)?,
            "move" => {
                let path = folder(&next, q)?;
                cat::move_items(&mut next, &ids, &path)?;
            }
            "star" | "archive" | "trash" | "restore" => {
                let act = match a {
                    "star" if q["starred"].as_bool().ok_or("invalid starred")? => {
                        cat::DriveAction::Star
                    }
                    "star" => cat::DriveAction::Unstar,
                    "archive" if q["archived"].as_bool().ok_or("invalid archived")? => {
                        cat::DriveAction::Archive
                    }
                    "archive" => cat::DriveAction::Unarchive,
                    "trash" => cat::DriveAction::Trash,
                    _ => cat::DriveAction::Restore,
                };
                let changed = if a == "star" && ids.len() == 1 {
                    usize::from(cat::set_star(
                        &mut next,
                        &ids[0],
                        matches!(act, cat::DriveAction::Star),
                    )?)
                } else {
                    cat::apply_bulk_action(&mut next, &ids, act)?
                };
                if changed == 0 {
                    return Ok(json!({"ok":true}));
                }
            }
            "delete" => {
                let (kept, removed) = cat::partition_trashed(next, &ids)?;
                for f in &removed {
                    if !f.text("nativeBlob").is_empty()
                        && !kept
                            .iter()
                            .any(|r| r.text("nativeBlob") == f.text("nativeBlob"))
                    {
                        if let Ok(p) = blobs::path(&self.profile, f) {
                            purge.push(p)
                        }
                    }
                }
                next = kept;
            }
            _ => return Err("unsupported action".into()),
        }
        self.save(next).await?;
        for p in purge {
            if std::fs::remove_file(p).is_err() {
                eprintln!("A removed item's local payload could not be purged.");
            }
        }
        Ok(json!({"ok":true}))
    }
    fn check_ready(&self) -> Result<(), E> {
        if self.auth != "ready" {
            return Err("sign in first".into());
        }
        Ok(())
    }
    /// Return only owned private broadcast channels. Choosing one still
    /// requires a fresh ownership and catalog check before changing the binding.
    pub(crate) async fn native_channel_choices(&self) -> Result<Value, E> {
        self.check_ready()?;
        if !self.native_login_configured {
            return Err("channel selection requires a native Telegram profile".into());
        }
        let telegram = self.telegram.as_deref().ok_or("not connected")?;
        let channels = telegram.eligible_channels().await?;
        Ok(Value::Array(
            channels
                .into_iter()
                .filter(|c| c.is_creator() && c.is_private_broadcast())
                .map(|c| {
                    let title: String = c
                        .title
                        .chars()
                        .filter(|ch| {
                            !ch.is_control()
                                && !matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
                        })
                        .take(128)
                        .collect();
                    json!([c.id, title])
                })
                .collect(),
        ))
    }

    pub(crate) async fn switch_native_channel(&mut self, target: &str) -> Result<Value, E> {
        self.check_ready()?;
        if !self.native_login_configured || (self.writable && self.native_write_binding.is_none()) {
            return Err("switching requires a native Telegram profile".into());
        }
        let t = self.telegram.as_deref().ok_or("not connected")?;
        let account = t.account_identity().await?.id;
        let requested = t.select_channel(target).await?;
        let (channel, snapshot, _) = crate::commit::load_native_owned(t, requested.id).await?;
        if account != t.account_identity().await?.id {
            return Err("account changed during channel selection".into());
        }
        // Persist only after checking ownership, audience and the complete index.
        let mut next = self.prefs.clone();
        next["nativeStorage"] = json!({"account":account, "channel":channel.id});
        storage::file_json(&self.profile, "settings.json", &next)?;
        self.revoke_native_write_access();
        self.prefs = next;
        self.media.clear();
        self.tickets.clear();
        self.files = snapshot.into_iter().flat_map(|r| r.chunk.files).collect();
        self.snapshot.clear();
        self.channel = Some(channel);
        self.loaded = true;
        Ok(self.state())
    }

    async fn reload(&mut self, force: bool) -> Result<(), E> {
        if let Some(t) = &self.telegram
            && (!self.loaded || force)
        {
            if self.writable {
                let (c, snap) = if let Some(binding) = self.native_write_binding {
                    let verified = if self.auth == "ready"
                        && self
                            .channel
                            .as_ref()
                            .is_some_and(|c| c.id == binding.channel_id)
                    {
                        Self::verify_native_bound_catalog(t, binding).await
                    } else {
                        Err(NativeWriteIssue::StaleOffer)
                    };
                    match verified {
                        Ok(data) => data,
                        Err(issue) => {
                            self.revoke_native_write_access();
                            self.loaded = false;
                            return Err(issue.into());
                        }
                    }
                } else {
                    crate::commit::load(t).await?
                };
                self.files = snap
                    .iter()
                    .flat_map(|r| r.chunk.files.iter().cloned())
                    .collect();
                self.snapshot = snap;
                self.channel = Some(c);
            } else {
                let saved = &self.prefs["nativeStorage"];
                let hint = &self.prefs["nativeStorageHint"];
                let (c, files) = if self.native_login_configured
                    && !saved.is_null()
                    && saved["account"].as_i64() == Some(t.account_identity().await?.id)
                {
                    let id = saved["channel"]
                        .as_i64()
                        .ok_or("invalid storage preference")?;
                    let (channel, rows, _) = crate::commit::load_native_owned(t, id).await?;
                    (
                        channel,
                        rows.into_iter().flat_map(|r| r.chunk.files).collect(),
                    )
                } else if self.native_login_configured
                    && saved.is_null()
                    && !hint.is_null()
                    && hint["account"].as_i64() == Some(t.account_identity().await?.id)
                    && let Some(hint_id) = hint["channel"].as_i64()
                {
                    match crate::commit::owned_native_channel(t, hint_id).await {
                        Ok(channel) => {
                            let discovered =
                                crate::commit::discover_index_messages(t, &channel).await?;
                            let files = remote::select_catalog_from_discovered(&discovered)?;
                            (channel, files)
                        }
                        Err(NativeWriteIssue::OwnershipRequired) => remote::catalog(t).await?,
                        Err(issue) => return Err(issue.into()),
                    }
                } else {
                    remote::catalog(t).await?
                };
                if self
                    .channel
                    .as_ref()
                    .is_some_and(|previous| previous.id != c.id)
                {
                    self.revoke_native_write_access();
                }
                self.channel = Some(c);
                self.files = files;
            }
            self.loaded = true;
        }
        Ok(())
    }
    pub(crate) fn native_windows_settings(&self) -> Result<Value, E> {
        storage::windows_preferences(&self.prefs)
    }

    pub(crate) fn native_set_windows_setting(&mut self, q: &Value) -> Result<Value, E> {
        if self.auth != "ready" {
            return Err("sign in first".into());
        }
        let key = strval(q, "key")?;
        if key == "syncIntervalMs" && self.telegram.is_none() {
            return Err("remote sync is unavailable in the offline profile".into());
        }
        let value = q.get("value").ok_or("missing preference value")?;
        self.prefs = storage::set_windows_preference(&self.profile, &self.prefs, key, value)?;
        self.native_windows_settings()
    }

    pub(crate) fn native_windows_storage_summary(&self) -> Value {
        if self.auth != "ready" || !self.loaded {
            // A failed/network-pending catalog is not an empty storage profile.
            return json!({"ready":false});
        }
        let (mut files, mut folders, mut trashed, mut bytes) = (0u64, 0u64, 0u64, 0u64);
        for f in &self.files {
            if f.flag("trashed") {
                trashed = trashed.saturating_add(1);
            } else if f.is_dir() {
                folders = folders.saturating_add(1);
            } else {
                files = files.saturating_add(1);
                let size =
                    f.0.get("enc")
                        .and_then(|e| e.get("plainSize"))
                        .and_then(Value::as_u64)
                        .unwrap_or_else(|| f.number("size"));
                bytes = bytes.saturating_add(size);
            }
        }
        json!({"ready":true,"fileCount":files,"folderCount":folders,"trashedCount":trashed,"totalBytes":bytes,"channelId":self.channel.as_ref().map(|c|c.id.to_string())})
    }

    pub(crate) fn native_files(&self) -> &[cat::TeleFile] {
        &self.files
    }
    pub(crate) fn native_profile(&self) -> &Path {
        &self.profile
    }
    pub(crate) async fn native_file(&mut self, id: &str) -> Result<cat::TeleFile, E> {
        self.check_ready()?;
        self.reload(false).await?;
        self.files
            .iter()
            .find(|f| !f.is_dir() && f.id() == id)
            .cloned()
            .ok_or_else(|| "no such file".into())
    }
    pub(crate) async fn native_copy<W: tokio::io::AsyncWrite + Unpin>(
        &self,
        f: &cat::TeleFile,
        output: &mut W,
        limit: Option<u64>,
    ) -> Result<u64, E> {
        use tokio::io::{AsyncReadExt, BufReader};
        self.check_ready()?;
        if f.is_dir() || f.is_encrypted() {
            return Err("encrypted or non-file item requires the original client".into());
        }
        let size = f.number("size");
        let count = limit.unwrap_or(size).min(size);
        let actual = if let Some(t) = &self.telegram {
            remote::stream_item(
                t,
                self.channel.as_ref().ok_or("no channel")?,
                f,
                output,
                limit,
            )
            .await?
        } else {
            storage::private_dir(&self.profile.join("objects"))?;
            let path = blobs::path(&self.profile, f)?;
            let source = ordinary_native_file(&path).await?;
            let before = source.metadata().await?;
            if before.len() != size {
                return Err("local payload no longer matches its catalog size".into());
            }
            let mut reader = BufReader::with_capacity(256 * 1024, source.take(count));
            let n = tokio::io::copy_buf(&mut reader, output).await?;
            let after = reader.into_inner().into_inner().metadata().await?;
            if native_source_changed(&before, &after) {
                return Err("local payload changed while reading".into());
            }
            n
        };
        if actual != count {
            return Err("incomplete or changing file; nothing was committed".into());
        }
        Ok(actual)
    }
    pub(crate) async fn native_upload(
        &mut self,
        source: &Path,
        folder_id: Option<&str>,
    ) -> Result<Value, E> {
        self.check_ready()?;
        if self.live_requested && !self.can_native_upload() {
            return Err("remote upload unavailable".into());
        }
        self.reload(self.live_requested).await?;
        let name = source
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or("invalid source name")?;
        if name.trim().is_empty()
            || name.len() > 255
            || matches!(name, "." | "..")
            || name
                .chars()
                .any(|c| c.is_control() || matches!(c, '/' | '\\'))
        {
            return Err("invalid source name".into());
        }
        let dir = native_folder::ordinary_destination(&self.files, folder_id)?;
        if cat::under_backup(&dir) {
            return Err("the folder is read-only".into());
        }
        let source = ordinary_native_file(source).await?;
        let before = source.metadata().await?;
        let expected = before.len();
        if self.live_requested {
            native_folder::document_parts(expected)?;
        }
        let id = uuid::Uuid::new_v4().to_string();
        let row = native_folder::file_record(&dir, name, &id, expected, now());
        let channel = self
            .channel
            .as_ref()
            .map(|c| c.id.to_string())
            .unwrap_or_else(|| "local".into());
        if self
            .files
            .iter()
            .filter(|r| cat::within(&dir, &r.full_path()))
            .any(|r| !native_folder::compatible(r, &channel))
        {
            return Err(LocalFolderImportError::DestinationConflict.into());
        }
        let mut plan = native_folder::Plan::single(row, source.into_std().await)?
            .reconcile(&self.files, &channel)?;
        let mut scope = if self.live_requested {
            Some(upload_resume::ContextState::open(self).await?)
        } else {
            None
        };
        self.verify_duplicate_candidates(&mut plan, scope.as_ref())
            .await?;
        if self.live_requested {
            self.recheck_upload_catalog().await?;
        }
        if plan.is_empty() {
            return Ok(json!({"ok":true,"duplicate":plan.report.duplicates==1,
            "conflict":plan.report.conflicts!=0,"unverified":plan.report.unverified!=0,"size":expected}));
        }
        // Use the identical preflight/queue for either picker; a large direct file
        // need not consume staging disk just to discover insufficient catalog room.
        if let Some(scope) = scope.as_mut() {
            let (batch, _) = plan.stage_remote(&self.profile).await?;
            let outcome = self.publish_upload(batch, scope, |_| {}).await?;
            if outcome.recovered != 0 {
                return Ok(json!({"ok":true,"recovered":true,"id":id,"size":expected}));
            }
            if outcome.conflicts != 0 {
                return Ok(json!({"ok":true,"conflict":true,"size":expected}));
            }
            if outcome.unverified != 0 {
                return Ok(json!({"ok":true,"unverified":true,"size":expected}));
            }
        } else {
            plan.check_local_catalog(&self.files)?;
            let (rows, _) = plan.stage(&self.profile).await?.into_catalog_additions();
            let mut next = self.files.clone();
            next.extend(rows);
            self.save(next).await?;
        }
        Ok(json!({"ok":true,"id":id,"size":expected}))
    }

    fn can_native_upload(&self) -> bool {
        self.auth == "ready"
            && self.loaded
            && self.telegram.is_some()
            && self.native_write_allows("upload")
            && (self.native_write_binding.is_some()
                || self.snapshot.iter().all(|r| r.chunk.e2ee.is_none()))
    }

    fn upload_error_code(err: &E) -> &'static str {
        if let Some(tg) = err.downcast_ref::<re_teledrive_telegram::Error>() {
            return tg.upload_diagnostic().unwrap_or("telegram_error");
        }
        if let Some(commit) = err.downcast_ref::<cat::CommitError>() {
            return match commit {
                cat::CommitError::Transport(_) => "commit_transport",
                cat::CommitError::Conflict => "commit_conflict",
                cat::CommitError::PublicationUnknown { .. } => "commit_unknown",
                cat::CommitError::Superseded { .. } => "commit_superseded",
                _ => "commit_other",
            };
        }
        if let Some(folder) = err.downcast_ref::<LocalFolderImportError>() {
            return match folder {
                LocalFolderImportError::TransportDetail { diagnostic, .. } => diagnostic,
                LocalFolderImportError::Wait { .. } => "folder_wait",
                LocalFolderImportError::TransferNotSent => "folder_not_sent",
                LocalFolderImportError::ReceiptUnavailable => "folder_receipt_unavailable",
                LocalFolderImportError::Partial { .. } => "folder_partial",
                LocalFolderImportError::PendingIndex { .. } => "folder_pending_index",
                LocalFolderImportError::PublicationUnverified => "folder_pub_unverified",
                LocalFolderImportError::RemoteUnverified => "folder_remote_unverified",
                _ => "folder_other",
            };
        }
        "other"
    }

    pub(crate) async fn native_upload_folder(
        &mut self,
        tree: LocalFolderTree,
        folder_id: Option<&str>,
        mut progress: impl FnMut(native_folder::FolderProgress) + Send,
    ) -> Result<LocalFolderImportReport, E> {
        if !self.can_native_upload() || !self.native_write_allows("create_folder") {
            return Err("remote folder upload unavailable".into());
        }
        let upload_started = std::time::Instant::now();
        let entry_count = tree.entries.len();
        crate::diag::info("upload", |b| {
            use std::fmt::Write as _;
            let _ = write!(b, "event=upload_start entries={entry_count}");
        });
        progress(native_folder::FolderProgress::Preparing);
        let t_reload = std::time::Instant::now();
        if let Err(err) = self.reload(true).await {
            let code = Self::upload_error_code(&err);
            crate::diag::warn("upload", |b| {
                use std::fmt::Write as _;
                let _ = write!(
                    b,
                    "event=reload_err diag={code} elapsed_ms={}",
                    t_reload.elapsed().as_millis()
                );
            });
            return Err(err);
        }
        crate::diag::info("upload", |b| {
            use std::fmt::Write as _;
            let _ = write!(
                b,
                "event=reload_done elapsed_ms={}",
                t_reload.elapsed().as_millis()
            );
        });
        if !self.can_native_upload() {
            return Err("writable catalog must be verified".into());
        }
        let channel = self.channel.as_ref().ok_or("no channel")?.id.to_string();
        let mut plan = native_folder::resume_plan(&self.files, folder_id, tree, now(), &channel)?;
        crate::diag::info("upload", |b| {
            use std::fmt::Write as _;
            let _ = write!(
                b,
                "event=resume_plan files={} folders={} checks={} reused_folders={} conflicts={} unverified={}",
                plan.report.files,
                plan.report.folders,
                plan.checks.len(),
                plan.report.reused_folders,
                plan.report.conflicts,
                plan.report.unverified
            );
        });
        let t_scope = std::time::Instant::now();
        let mut scope = match upload_resume::ContextState::open(self).await {
            Ok(s) => s,
            Err(err) => {
                let code = Self::upload_error_code(&err);
                crate::diag::warn("upload", |b| {
                    use std::fmt::Write as _;
                    let _ = write!(
                        b,
                        "event=scope_open_err diag={code} elapsed_ms={}",
                        t_scope.elapsed().as_millis()
                    );
                });
                return Err(err);
            }
        };
        crate::diag::info("upload", |b| {
            use std::fmt::Write as _;
            let _ = write!(
                b,
                "event=scope_open_done elapsed_ms={}",
                t_scope.elapsed().as_millis()
            );
        });
        self.verify_duplicate_candidates_with_progress(&mut plan, Some(&scope), &mut progress)
            .await?;
        let t_recheck = std::time::Instant::now();
        self.recheck_upload_catalog_with_progress(&mut progress, 0, plan.report.files)
            .await?;
        crate::diag::info("upload", |b| {
            use std::fmt::Write as _;
            let _ = write!(
                b,
                "event=recheck_done elapsed_ms={}",
                t_recheck.elapsed().as_millis()
            );
        });
        if plan.is_empty() {
            crate::diag::info("upload", |b| {
                use std::fmt::Write as _;
                let _ = write!(
                    b,
                    "event=upload_done nothing_new=true duplicates={} conflicts={} unverified={} elapsed_ms={}",
                    plan.report.duplicates,
                    plan.report.conflicts,
                    plan.report.unverified,
                    upload_started.elapsed().as_millis()
                );
            });
            return Ok(plan.report);
        }
        let t_stage = std::time::Instant::now();
        let (batch, mut report) = plan.stage_remote(&self.profile).await?;
        crate::diag::info("upload", |b| {
            use std::fmt::Write as _;
            let _ = write!(
                b,
                "event=stage_remote_done files={} elapsed_ms={}",
                batch.file_count(),
                t_stage.elapsed().as_millis()
            );
        });
        let result = match self.publish_upload(batch, &mut scope, &mut progress).await {
            Ok(r) => r,
            Err(err) => {
                let code = Self::upload_error_code(&err);
                crate::diag::warn("upload", |b| {
                    use std::fmt::Write as _;
                    let _ = write!(
                        b,
                        "event=upload_err diag={code} elapsed_ms={}",
                        upload_started.elapsed().as_millis()
                    );
                });
                return Err(err);
            }
        };
        report.files = result.files;
        report.folders = result.folders;
        report.bytes = result.bytes;
        report.recovered = result.recovered;
        report.conflicts += result.conflicts;
        report.unverified += result.unverified;
        crate::diag::info("upload", |b| {
            use std::fmt::Write as _;
            let _ = write!(
                b,
                "event=upload_done files={} folders={} recovered={} duplicates={} conflicts={} unverified={} bytes={} elapsed_ms={}",
                report.files,
                report.folders,
                report.recovered,
                report.duplicates,
                report.conflicts,
                report.unverified,
                report.bytes,
                upload_started.elapsed().as_millis()
            );
        });
        Ok(report)
    }
    async fn recheck_upload_catalog(&mut self) -> Result<(), E> {
        self.recheck_upload_catalog_with_progress(|_| {}, 0, 0).await
    }
    async fn recheck_upload_catalog_with_progress(
        &mut self,
        mut progress: impl FnMut(native_folder::FolderProgress),
        number: usize,
        total: usize,
    ) -> Result<(), E> {
        let initial = self.snapshot.clone();
        let files = self.files.clone();
        if self.writable
            && let Some(binding) = self.native_write_binding
        {
            if self.auth != "ready"
                || !self
                    .channel
                    .as_ref()
                    .is_some_and(|c| c.id == binding.channel_id)
            {
                self.revoke_native_write_access();
                self.loaded = false;
                return Err(NativeWriteIssue::StaleOffer.into());
            }
            let t = self.telegram.as_ref().ok_or("not connected")?.clone();
            let mut flood_attempts = 0usize;
            let mut transient_attempts = 0usize;
            let (c, snap) = loop {
                match Self::verify_native_bound_catalog_within(
                    &t,
                    binding,
                    NATIVE_UPLOAD_VERIFY_LIMIT,
                )
                .await
                {
                    Ok(data) => break data,
                    Err(
                        issue @ (NativeWriteIssue::CatalogReadFailed
                        | NativeWriteIssue::VerificationUnavailable),
                    ) => {
                        if let Some(wait) = t.remaining_cooldown() {
                            let seconds = upload_resume::wait_seconds(wait);
                            if seconds <= upload_resume::MAX_AUTO_WAIT_SECS
                                && flood_attempts < upload_resume::MAX_FLOOD_RETRIES
                            {
                                flood_attempts += 1;
                                crate::diag::warn("upload", |b| {
                                    use std::fmt::Write as _;
                                    let _ = write!(
                                        b,
                                        "event=recheck_wait file={number} total={total} seconds={seconds} attempt={flood_attempts}"
                                    );
                                });
                                sleep_countdown(seconds, COOLDOWN_MARGIN, |rem| {
                                    progress(native_folder::FolderProgress::WaitToResume {
                                        number,
                                        total,
                                        seconds: rem,
                                    });
                                })
                                .await;
                                continue;
                            }
                            return Err(LocalFolderImportError::Wait { seconds }.into());
                        }
                        if transient_attempts < upload_resume::MAX_TRANSIENT_RETRIES {
                            let seconds = upload_resume::TRANSIENT_BACKOFF_SECS[transient_attempts];
                            transient_attempts += 1;
                            crate::diag::warn("upload", |b| {
                                use std::fmt::Write as _;
                                let _ = write!(
                                    b,
                                    "event=recheck_retry file={number} total={total} attempt={transient_attempts} seconds={seconds}"
                                );
                            });
                            progress(native_folder::FolderProgress::Retrying {
                                number,
                                total,
                                attempt: transient_attempts,
                                max_attempts: upload_resume::MAX_TRANSIENT_RETRIES,
                                seconds,
                            });
                            tokio::time::sleep(Duration::from_secs(seconds)).await;
                            continue;
                        }
                        return Err(issue.into());
                    }
                    Err(issue) => {
                        self.revoke_native_write_access();
                        self.loaded = false;
                        return Err(issue.into());
                    }
                }
            };
            self.files = snap
                .iter()
                .flat_map(|r| r.chunk.files.iter().cloned())
                .collect();
            self.snapshot = snap;
            self.channel = Some(c);
        } else {
            self.reload(true).await?;
        }
        if !self.can_native_upload()
            || !cat::same_snapshot(&self.snapshot, &initial)
            || self.files != files
        {
            return Err("catalog or access changed, refresh before retrying".into());
        }
        Ok(())
    }
    async fn check_upload_capacity_resilient(
        &self,
        batch: &native_folder::UploadBatch,
        scope: &upload_resume::ContextState,
        mut progress: impl FnMut(native_folder::FolderProgress),
        number: usize,
        total: usize,
    ) -> Result<(), E> {
        let t = self.telegram.as_ref().ok_or("not connected")?.clone();
        let mut flood_attempts = 0usize;
        let mut transient_attempts = 0usize;
        loop {
            match self.check_upload_capacity(batch, scope).await {
                Ok(()) => return Ok(()),
                Err(e) => {
                    if e.downcast_ref::<LocalFolderImportError>().is_some() {
                        return Err(e);
                    }
                    let wait = t
                        .remaining_cooldown()
                        .map(upload_resume::wait_seconds)
                        .or_else(|| match upload_resume::known_wait(&e) {
                            Some(LocalFolderImportError::Wait { seconds }) => Some(seconds),
                            _ => None,
                        });
                    if let Some(seconds) = wait {
                        if seconds <= upload_resume::MAX_AUTO_WAIT_SECS
                            && flood_attempts < upload_resume::MAX_FLOOD_RETRIES
                        {
                            flood_attempts += 1;
                            crate::diag::warn("upload", |b| {
                                use std::fmt::Write as _;
                                let _ = write!(
                                    b,
                                    "event=capacity_wait file={number} total={total} seconds={seconds} attempt={flood_attempts}"
                                );
                            });
                            sleep_countdown(seconds, COOLDOWN_MARGIN, |rem| {
                                progress(native_folder::FolderProgress::WaitToResume {
                                    number,
                                    total,
                                    seconds: rem,
                                });
                            })
                            .await;
                            continue;
                        }
                        return Err(LocalFolderImportError::Wait { seconds }.into());
                    }
                    let transient = upload_resume::is_transient_error(&e)
                        || matches!(
                            e.downcast_ref::<cat::CommitError>(),
                            Some(cat::CommitError::Transport(_))
                        );
                    if transient && transient_attempts < upload_resume::MAX_TRANSIENT_RETRIES {
                        let seconds = upload_resume::TRANSIENT_BACKOFF_SECS[transient_attempts];
                        transient_attempts += 1;
                        crate::diag::warn("upload", |b| {
                            use std::fmt::Write as _;
                            let _ = write!(
                                b,
                                "event=capacity_retry file={number} total={total} attempt={transient_attempts} seconds={seconds}"
                            );
                        });
                        progress(native_folder::FolderProgress::Retrying {
                            number,
                            total,
                            attempt: transient_attempts,
                            max_attempts: upload_resume::MAX_TRANSIENT_RETRIES,
                            seconds,
                        });
                        tokio::time::sleep(Duration::from_secs(seconds)).await;
                        continue;
                    }
                    return Err(e);
                }
            }
        }
    }
    async fn check_upload_capacity(
        &self,
        batch: &native_folder::UploadBatch,
        scope: &upload_resume::ContextState,
    ) -> Result<(), E> {
        let mut next = self.files.clone();
        next.extend_from_slice(&batch.records);
        let planned = cat::prepare_commit(&self.snapshot, &next, now())?;
        let documents =
            batch
                .records
                .iter()
                .filter(|r| !r.is_dir())
                .try_fold(0usize, |sum, r| {
                    sum.checked_add(scope.new_document_budget(r))
                        .ok_or("too many documents")
                })?;
        let t = self.telegram.as_ref().ok_or("not connected")?;
        let channel = self.channel.as_ref().ok_or("no channel")?;
        let head = t
            .history(channel, None, 1)
            .await?
            .first()
            .map_or(0, |m| m.id.max(0) as usize);
        let reserve = documents
            .saturating_add(planned.chunks.len().saturating_mul(2))
            .saturating_add(2);
        if !crate::commit::history_has_room(head, reserve) {
            let mut used = 0usize;
            crate::commit::Backend { tg: t, channel }
                .history(|_| used += 1)
                .await?;
            if !crate::commit::history_has_room(used, reserve) {
                return Err(LocalFolderImportError::CatalogCapacity.into());
            }
        }
        Ok(())
    }
    async fn publish_upload(
        &mut self,
        mut batch: native_folder::UploadBatch,
        scope: &mut upload_resume::ContextState,
        mut progress: impl FnMut(native_folder::FolderProgress) + Send,
    ) -> Result<LocalFolderImportReport, E> {
        let id = self.channel.as_ref().ok_or("no channel")?.id;
        batch.prepare(id)?;
        let total = batch.file_count();
        if total > 0 {
            progress(native_folder::FolderProgress::Queue {
                items: batch.file_manifest(),
            });
        }
        crate::diag::info("upload", |b| {
            use std::fmt::Write as _;
            let _ = write!(b, "event=publish_start total={total}");
        });
        self.check_upload_capacity_resilient(&batch, scope, &mut progress, 0, total)
            .await?;
        let mut completed = LocalFolderImportReport::default();
        let mut attempted = 0usize;
        let mut completed_attempts = 0usize;
        let mut checkpoint_index = 0usize;
        for checkpoint in batch.checkpoints()? {
            checkpoint_index += 1;
            let current_at = attempted.saturating_add(1).min(total);
            crate::diag::info("upload", |b| {
                use std::fmt::Write as _;
                let _ = write!(
                    b,
                    "event=checkpoint_start index={checkpoint_index} at={current_at} total={total}"
                );
            });
            let result: Result<LocalFolderImportReport, E> = async {
                self.recheck_upload_catalog_with_progress(&mut progress, current_at, total)
                    .await?;
                self.check_upload_capacity_resilient(
                    &checkpoint,
                    scope,
                    &mut progress,
                    current_at,
                    total,
                )
                .await?;
                let c = self
                    .channel
                    .as_ref()
                    .filter(|c| c.id == id && c.is_creator() && c.is_private_broadcast())
                    .ok_or("invalid upload binding")?;
                let t = self.telegram.as_ref().ok_or("not connected")?;
                if fetch_account_id(t, current_at, total, &mut progress).await? != scope.account() {
                    return Err(LocalFolderImportError::RemoteUnverified.into());
                }
                let before = scope.recovered();
                let before_conflicts = scope.conflicts();
                let delivery = checkpoint
                    .send_prefix(
                        native_folder::DOCUMENT_BYTES,
                        async |row, path, part, digest| {
                            if part.index == 0 {
                                attempted += 1;
                            }
                            let current_file = attempted;
                            progress(native_folder::FolderProgress::File {
                                number: current_file,
                                total,
                                part: part.index + 1,
                                parts: part.count,
                            });
                            let before_part_recovered = scope.recovered();
                            let part_started = std::time::Instant::now();
                            let mut part_failed = false;
                            let sent = match scope
                                .deliver_resilient(t, c, row, path, part, digest, async |pause| {
                                    match pause {
                                        upload_resume::RetryPause::FloodWait { seconds } => {
                                            crate::diag::warn("upload", |b| {
                                                use std::fmt::Write as _;
                                                let _ = write!(
                                                    b,
                                                    "event=pause_wait file={current_file} total={total} seconds={seconds}"
                                                );
                                            });
                                            sleep_countdown(seconds, COOLDOWN_MARGIN, |rem| {
                                                progress(
                                                    native_folder::FolderProgress::WaitToResume {
                                                        number: current_file,
                                                        total,
                                                        seconds: rem,
                                                    },
                                                );
                                            })
                                            .await;
                                        }
                                        upload_resume::RetryPause::Transient {
                                            attempt,
                                            max_attempts,
                                            seconds,
                                        } => {
                                            crate::diag::warn("upload", |b| {
                                                use std::fmt::Write as _;
                                                let _ = write!(
                                                    b,
                                                    "event=pause_retry file={current_file} total={total} attempt={attempt} max={max_attempts} seconds={seconds}"
                                                );
                                            });
                                            progress(native_folder::FolderProgress::Retrying {
                                                number: current_file,
                                                total,
                                                attempt,
                                                max_attempts,
                                                seconds,
                                            });
                                            tokio::time::sleep(Duration::from_secs(seconds)).await;
                                        }
                                    }
                                })
                                .await
                            {
                                Ok(id) => id,
                                Err(err) if upload_resume::is_global_upload_stop(&err) => {
                                    return Err(err);
                                }
                                Err(err) if upload_resume::is_uncertain_upload_error(&err) => {
                                    let code = Self::upload_error_code(&err);
                                    if let Some(msg_id) = scope
                                        .reconcile_uncertain(t, c, row, part, digest)
                                        .await?
                                    {
                                        Some(msg_id)
                                    } else {
                                        scope.abandon_uncertain(row, digest);
                                        crate::diag::warn("upload", |b| {
                                            use std::fmt::Write as _;
                                            let _ = write!(
                                                b,
                                                "event=file_uncertain_skipped file={current_file} total={total} diag={code}"
                                            );
                                        });
                                        part_failed = true;
                                        None
                                    }
                                }
                                Err(err) => {
                                    let code = Self::upload_error_code(&err);
                                    crate::diag::warn("upload", |b| {
                                        use std::fmt::Write as _;
                                        let _ = write!(
                                            b,
                                            "event=file_failed_skipped file={current_file} total={total} diag={code}"
                                        );
                                    });
                                    part_failed = true;
                                    None
                                }
                            };
                            let (outcome, file_outcome) = if sent.is_none() {
                                if part_failed {
                                    ("failed", native_folder::FolderFileOutcome::Failed)
                                } else {
                                    ("skipped", native_folder::FolderFileOutcome::Skipped)
                                }
                            } else if scope.recovered() != before_part_recovered {
                                ("recovered", native_folder::FolderFileOutcome::Recovered)
                            } else {
                                ("sent", native_folder::FolderFileOutcome::Sent)
                            };
                            crate::diag::info("upload", |b| {
                                use std::fmt::Write as _;
                                let _ = write!(
                                    b,
                                    "event=part_done file={current_file} total={total} part={} parts={} bytes={} outcome={outcome} elapsed_ms={}",
                                    part.index + 1,
                                    part.count,
                                    row.number("size"),
                                    part_started.elapsed().as_millis()
                                );
                            });
                            if sent.is_none() || part.index + 1 == part.count {
                                progress(native_folder::FolderProgress::FileDone {
                                    number: current_file,
                                    total,
                                    outcome: file_outcome,
                                });
                            }
                            if outcome == "sent" {
                                tokio::time::sleep(UPLOAD_PACING).await;
                            }
                            Ok(sent)
                        },
                    )
                    .await;
                // visit includes source preparation failures that never called deliver.
                let stopped_at = completed_attempts + delivery.visited;
                completed_attempts = stopped_at;
                let stopped_send = delivery.stop.is_some();
                let conflicts = scope.conflicts() - before_conflicts;
                let mut counts = LocalFolderImportReport {
                    unverified: delivery.skipped.saturating_sub(conflicts),
                    conflicts,
                    recovered: scope.recovered() - before,
                    ..Default::default()
                };
                let (added, stop) = {
                    let progress_slot = std::sync::Mutex::new(&mut progress);
                    let emit = |event: native_folder::FolderProgress| {
                        progress_slot
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())(event);
                    };
                    delivery
                        .finish(
                            async |seconds, files| {
                                emit(native_folder::FolderProgress::WaitToIndex { seconds, files });
                                tokio::time::sleep(Duration::from_secs(seconds) + COOLDOWN_MARGIN)
                                    .await;
                            },
                            async |rows| {
                                // Revalidate complete base + original scope after transfer (and
                                // after any cooldown), then use the normal checked COW publish.
                                if stopped_send {
                                    self.recheck_upload_catalog_with_progress(
                                        emit,
                                        stopped_at.min(total),
                                        total,
                                    )
                                    .await?;
                                }
                                let t = self.telegram.as_ref().ok_or("not connected")?.clone();
                                let c =
                                    fetch_owned_channel(&t, id, stopped_at.min(total), total, emit)
                                        .await?;
                                if fetch_account_id(&t, stopped_at.min(total), total, emit).await?
                                    != scope.account()
                                {
                                    return Err(LocalFolderImportError::RemoteUnverified.into());
                                }
                                let mut next = self.files.clone();
                                next.extend_from_slice(rows);
                                let file_rows = rows.iter().filter(|r| !r.is_dir()).count();
                                emit(native_folder::FolderProgress::SavingCatalog {
                                    files: file_rows,
                                });
                                let save_started = std::time::Instant::now();
                                crate::diag::info("upload", |b| {
                                    use std::fmt::Write as _;
                                    let _ = write!(b, "event=catalog_save_start files={file_rows}");
                                });
                                let mut flood_attempts = 0usize;
                                let mut transient_attempts = 0usize;
                                let saved_snapshot = loop {
                                    self.loaded = false; // only an attempted index write makes our head unknown
                                    match crate::commit::save(&t, &c, &self.snapshot, &next).await {
                                        Ok(snapshot) => {
                                            crate::diag::info("upload", |b| {
                                                use std::fmt::Write as _;
                                                let _ = write!(
                                                    b,
                                                    "event=catalog_save_done files={file_rows} elapsed_ms={}",
                                                    save_started.elapsed().as_millis()
                                                );
                                            });
                                            break snapshot;
                                        }
                                        Err(err) => {
                                            let pre_anchor_transport = matches!(
                                                err.downcast_ref::<cat::CommitError>(),
                                                Some(cat::CommitError::Transport(_))
                                            );
                                            let code = Self::upload_error_code(&err);
                                            crate::diag::warn("upload", |b| {
                                                use std::fmt::Write as _;
                                                let _ = write!(
                                                    b,
                                                    "event=catalog_save_err files={file_rows} diag={code} retryable={pre_anchor_transport} elapsed_ms={}",
                                                    save_started.elapsed().as_millis()
                                                );
                                            });
                                            if !pre_anchor_transport {
                                                return Err(err);
                                            }
                                            // Pre-anchor transport failure: base snapshot is untouched.
                                            self.loaded = true;
                                            if let Some(wait) = t.remaining_cooldown() {
                                                let seconds = upload_resume::wait_seconds(wait);
                                                if seconds <= upload_resume::MAX_AUTO_WAIT_SECS
                                                    && flood_attempts
                                                        < upload_resume::MAX_FLOOD_RETRIES
                                                {
                                                    flood_attempts += 1;
                                                    crate::diag::warn("upload", |b| {
                                                        use std::fmt::Write as _;
                                                        let _ = write!(
                                                            b,
                                                            "event=catalog_save_wait files={file_rows} seconds={seconds} attempt={flood_attempts}"
                                                        );
                                                    });
                                                    sleep_countdown(
                                                        seconds,
                                                        COOLDOWN_MARGIN,
                                                        |rem| {
                                                            emit(
                                                                native_folder::FolderProgress::WaitToIndex {
                                                                    seconds: rem,
                                                                    files: file_rows,
                                                                },
                                                            );
                                                        },
                                                    )
                                                    .await;
                                                    continue;
                                                }
                                                return Err(
                                                    LocalFolderImportError::Wait { seconds }.into()
                                                );
                                            }
                                            if transient_attempts
                                                < upload_resume::MAX_TRANSIENT_RETRIES
                                            {
                                                let seconds = upload_resume::TRANSIENT_BACKOFF_SECS
                                                    [transient_attempts];
                                                transient_attempts += 1;
                                                crate::diag::warn("upload", |b| {
                                                    use std::fmt::Write as _;
                                                    let _ = write!(
                                                        b,
                                                        "event=catalog_save_retry files={file_rows} attempt={transient_attempts} seconds={seconds}"
                                                    );
                                                });
                                                emit(native_folder::FolderProgress::Retrying {
                                                    number: stopped_at.min(total),
                                                    total,
                                                    attempt: transient_attempts,
                                                    max_attempts:
                                                        upload_resume::MAX_TRANSIENT_RETRIES,
                                                    seconds,
                                                });
                                                tokio::time::sleep(Duration::from_secs(seconds))
                                                    .await;
                                                continue;
                                            }
                                            return Err(err);
                                        }
                                    }
                                };
                                self.snapshot = saved_snapshot;
                                self.files = next;
                                self.loaded = true;
                                scope.committed(rows);
                                Ok(())
                            },
                        )
                        .await
                };
                for row in added {
                    if row.is_dir() {
                        counts.folders += 1;
                    } else {
                        counts.files += 1;
                        counts.bytes = counts
                            .bytes
                            .checked_add(row.number("size"))
                            .ok_or("byte count overflow")?;
                    }
                }
                if let Some(reason) = stop {
                    // Report catalog-confirmed rows, separately from durable receipts.
                    completed.files += counts.files;
                    completed.folders += counts.folders;
                    let reason = if stopped_send && stopped_at != 0 {
                        LocalFolderImportError::AtFile {
                            number: stopped_at,
                            total,
                            reason: Box::new(reason),
                        }
                    } else {
                        reason
                    };
                    return Err(reason.into());
                }
                Ok(counts)
            }
            .await;
            match result {
                Ok(c) => {
                    completed.files += c.files;
                    completed.folders += c.folders;
                    completed.unverified += c.unverified;
                    completed.recovered += c.recovered;
                    completed.conflicts += c.conflicts;
                    completed.bytes = completed
                        .bytes
                        .checked_add(c.bytes)
                        .ok_or("byte count overflow")?;
                }
                Err(e) => {
                    if completed.files == 0 && completed.folders == 0 {
                        return Err(e);
                    }
                    // Never expose source paths, channel names or raw transport text in a notice.
                    let reason = Box::new(
                        e.downcast_ref::<LocalFolderImportError>()
                            .cloned()
                            .unwrap_or(LocalFolderImportError::RemoteUnverified),
                    );
                    return Err(LocalFolderImportError::Partial {
                        files: completed.files,
                        folders: completed.folders,
                        reason,
                    }
                    .into());
                }
            }
        }
        Ok(completed)
    }
    pub(crate) async fn native_import_local_folder(
        &mut self,
        tree: LocalFolderTree,
        folder_id: Option<&str>,
    ) -> Result<LocalFolderImportReport, E> {
        if self.live_requested
            || self.telegram.is_some()
            || self.writable
            || self.auth != "ready"
            || !self.loaded
        {
            return Err("folder import is available only in the offline local drive".into());
        }
        let mut plan = native_folder::resume_plan(&self.files, folder_id, tree, now(), "local")?;
        self.verify_duplicate_candidates(&mut plan, None).await?;
        if plan.is_empty() {
            return Ok(plan.report);
        }
        plan.check_local_catalog(&self.files)?;
        let stage = plan.stage(&self.profile).await?;
        let mut next = self.files.clone();
        next.try_reserve_exact(stage.count())?;
        let (records, report) = stage.into_catalog_additions();
        next.extend(records);
        if self.save(next).await.is_err() {
            return Err(LocalFolderImportError::PublicationUnverified.into());
        }
        Ok(report)
    }

    async fn save(&mut self, next: Vec<cat::TeleFile>) -> Result<(), E> {
        if let Some(t) = &self.telegram {
            if !self.writable {
                return Err("remote is read-only".into());
            }
            if let Some(binding) = self.native_write_binding
                && (self.auth != "ready"
                    || !self
                        .channel
                        .as_ref()
                        .is_some_and(|c| c.id == binding.channel_id))
            {
                self.revoke_native_write_access();
                self.loaded = false;
                return Err(NativeWriteIssue::StaleOffer.into());
            }
            let c = self.channel.as_ref().ok_or("no channel")?;
            if let Some(binding) = self.native_write_binding
                && binding.level != NativeWriteLevel::Full
            {
                if !crate::commit::is_native_folder_append(
                    &self.snapshot,
                    &next,
                    binding.channel_id,
                ) {
                    return Err("only one new ordinary folder is allowed in this catalog".into());
                }
                let current = tokio::time::timeout(NATIVE_WRITE_VERIFY_LIMIT, t.account_identity())
                    .await
                    .map_err(|_| NativeWriteIssue::VerificationUnavailable)?
                    .map_err(|_| NativeWriteIssue::VerificationUnavailable)?;
                if current.id != binding.account_id {
                    self.revoke_native_write_access();
                    self.loaded = false;
                    return Err(NativeWriteIssue::StaleOffer.into());
                }
            }
            match crate::commit::save(t, c, &self.snapshot, &next).await {
                Ok(s) => self.snapshot = s,
                Err(e) => {
                    self.loaded = false;
                    return Err(e);
                }
            }
        } else {
            storage::file_json(&self.profile, "catalog.json", &serde_json::to_value(&next)?)?;
        }
        self.files = next;
        Ok(())
    }
}
async fn fetch_account_id(
    t: &Telegram,
    number: usize,
    total: usize,
    mut progress: impl FnMut(native_folder::FolderProgress),
) -> Result<i64, E> {
    let mut flood_attempts = 0usize;
    let mut transient_attempts = 0usize;
    loop {
        match t.account_identity().await {
            Ok(identity) => return Ok(identity.id),
            Err(err) => {
                let wait = err
                    .retry_after()
                    .or_else(|| t.remaining_cooldown())
                    .map(upload_resume::wait_seconds);
                if let Some(seconds) = wait {
                    if seconds <= upload_resume::MAX_AUTO_WAIT_SECS
                        && flood_attempts < upload_resume::MAX_FLOOD_RETRIES
                    {
                        flood_attempts += 1;
                        progress(native_folder::FolderProgress::WaitToResume {
                            number,
                            total,
                            seconds,
                        });
                        tokio::time::sleep(Duration::from_secs(seconds) + COOLDOWN_MARGIN).await;
                        continue;
                    }
                    return Err(LocalFolderImportError::Wait { seconds }.into());
                }
                if err.is_transient_upload_error()
                    && transient_attempts < upload_resume::MAX_TRANSIENT_RETRIES
                {
                    let seconds = upload_resume::TRANSIENT_BACKOFF_SECS[transient_attempts];
                    transient_attempts += 1;
                    progress(native_folder::FolderProgress::Retrying {
                        number,
                        total,
                        attempt: transient_attempts,
                        max_attempts: upload_resume::MAX_TRANSIENT_RETRIES,
                        seconds,
                    });
                    tokio::time::sleep(Duration::from_secs(seconds)).await;
                    continue;
                }
                return Err(err.into());
            }
        }
    }
}
async fn fetch_owned_channel(
    t: &Telegram,
    id: i64,
    number: usize,
    total: usize,
    mut progress: impl FnMut(native_folder::FolderProgress),
) -> Result<StorageChannel, E> {
    let mut flood_attempts = 0usize;
    let mut transient_attempts = 0usize;
    loop {
        match crate::commit::owned_native_channel(t, id).await {
            Ok(channel) => return Ok(channel),
            Err(NativeWriteIssue::VerificationUnavailable) => {
                if let Some(wait) = t.remaining_cooldown() {
                    let seconds = upload_resume::wait_seconds(wait);
                    if seconds <= upload_resume::MAX_AUTO_WAIT_SECS
                        && flood_attempts < upload_resume::MAX_FLOOD_RETRIES
                    {
                        flood_attempts += 1;
                        progress(native_folder::FolderProgress::WaitToResume {
                            number,
                            total,
                            seconds,
                        });
                        tokio::time::sleep(Duration::from_secs(seconds) + COOLDOWN_MARGIN).await;
                        continue;
                    }
                    return Err(LocalFolderImportError::Wait { seconds }.into());
                }
                if transient_attempts < upload_resume::MAX_TRANSIENT_RETRIES {
                    let seconds = upload_resume::TRANSIENT_BACKOFF_SECS[transient_attempts];
                    transient_attempts += 1;
                    progress(native_folder::FolderProgress::Retrying {
                        number,
                        total,
                        attempt: transient_attempts,
                        max_attempts: upload_resume::MAX_TRANSIENT_RETRIES,
                        seconds,
                    });
                    tokio::time::sleep(Duration::from_secs(seconds)).await;
                    continue;
                }
                return Err(NativeWriteIssue::VerificationUnavailable.into());
            }
            Err(issue) => return Err(issue.into()),
        }
    }
}
async fn api(
    State(s): State<Shared>,
    Json(q): Json<Value>,
) -> Result<Json<Value>, (StatusCode, &'static str)> {
    let mut a = s.lock().await;
    a.run(&q).await.map(Json).map_err(|_| {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            "Operation could not be confirmed. Refresh before retrying.",
        )
    })
}
const MOBILE_LAUNCH: &str = "/__retd_launch";

pub(crate) struct MobileAccess {
    launch_key: String,
    cookie_name: String,
    session_key: String,
    claimed: std::sync::atomic::AtomicBool,
}
impl MobileAccess {
    pub(crate) fn new() -> Arc<Self> {
        let key = || uuid::Uuid::new_v4().simple().to_string();
        Arc::new(Self {
            launch_key: key(),
            cookie_name: format!("retd_{}", key()),
            session_key: key(),
            claimed: std::sync::atomic::AtomicBool::new(false),
        })
    }
    pub(crate) fn launch_url(&self, origin: &str) -> String {
        format!("{origin}{MOBILE_LAUNCH}?key={}", self.launch_key)
    }
    fn has_cookie(&self, headers: &HeaderMap) -> bool {
        headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(';'))
            .filter_map(|cookie| cookie.trim().split_once('='))
            .any(|(name, key)| name == self.cookie_name && key == self.session_key)
    }
    fn claim(&self, req: &axum::http::Request<Body>) -> Result<Response, StatusCode> {
        use std::sync::atomic::Ordering;
        if req.method() != axum::http::Method::GET
            || req.uri().query().and_then(|q| q.strip_prefix("key=")) != Some(&self.launch_key)
            || self.claimed.swap(true, Ordering::AcqRel)
        {
            return Err(StatusCode::FORBIDDEN);
        }
        let mut r = Response::builder()
            .status(StatusCode::SEE_OTHER)
            .header(header::LOCATION, "/")
            .header(
                header::SET_COOKIE,
                format!(
                    "{}={}; Path=/; HttpOnly; SameSite=Strict",
                    self.cookie_name, self.session_key
                ),
            )
            .body(Body::empty())
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        protection(r.headers_mut());
        Ok(r)
    }
}

struct HostGuard {
    authority: String,
    mobile: Option<Arc<MobileAccess>>,
}
async fn guard(
    State(state): State<Arc<HostGuard>>,
    req: axum::http::Request<Body>,
    next: Next,
) -> Result<Response, StatusCode> {
    let h = req.headers();
    let auth = &state.authority;
    if h.get(header::HOST).and_then(|x| x.to_str().ok()) != Some(auth) {
        return Err(StatusCode::FORBIDDEN);
    }
    if let Some(mobile) = &state.mobile {
        if req.uri().path() == MOBILE_LAUNCH {
            return mobile.claim(&req);
        }
        if !mobile.has_cookie(h) {
            return Err(StatusCode::FORBIDDEN);
        }
    }
    if matches!(req.uri().path(), "/api" | "/upload") {
        if !valid_origin(h, auth) {
            return Err(StatusCode::FORBIDDEN);
        }
    } else if req.uri().path().starts_with("/files/") || req.uri().path().starts_with("/media/") {
        if h.get("sec-fetch-site").is_some_and(|x| x != "same-origin") {
            return Err(StatusCode::FORBIDDEN);
        }
    } else if !allowed_asset(req.uri().path()) {
        return Err(StatusCode::NOT_FOUND);
    }
    let mut r = next.run(req).await;
    protection(r.headers_mut());
    Ok(r)
}
fn protection(h: &mut HeaderMap) {
    for (k, v) in [
        ("x-content-type-options", "nosniff"),
        ("cache-control", "no-store"),
        ("referrer-policy", "no-referrer"),
        ("x-frame-options", "DENY"),
        ("cross-origin-resource-policy", "same-origin"),
        (
            "content-security-policy",
            "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; media-src 'self'; connect-src 'self'; font-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'",
        ),
    ] {
        h.insert(
            axum::http::HeaderName::from_static(k),
            axum::http::HeaderValue::from_static(v),
        );
    }
}
fn valid_origin(h: &HeaderMap, authority: &str) -> bool {
    h.get("x-re-teledrive").is_some_and(|x| x == "1")
        && h.get(header::ORIGIN)
            .and_then(|x| x.to_str().ok())
            .is_some_and(|s| s.strip_prefix("http://") == Some(authority))
        && h.get("sec-fetch-site").is_none_or(|x| x == "same-origin")
}
fn allowed_asset(p: &str) -> bool {
    if matches!(p, "/" | "/index.html") {
        return true;
    }
    let Some(n) = p.strip_prefix('/') else {
        return false;
    };
    !n.is_empty()
        && n.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
        && !n.starts_with('.')
        && [".wasm", ".js", ".css", ".png", ".ico", ".woff2"]
            .iter()
            .any(|e| n.ends_with(e))
}
fn native_source_changed(before: &std::fs::Metadata, after: &std::fs::Metadata) -> bool {
    before.len() != after.len()
        || matches!((before.modified(),after.modified()),(Ok(a),Ok(b)) if a!=b)
}
async fn ordinary_native_file(path: &Path) -> Result<tokio::fs::File, E> {
    let meta = tokio::fs::symlink_metadata(path).await?;
    if !meta.is_file() || meta.file_type().is_symlink() {
        return Err("source must be a regular non-symlink file".into());
    }
    let f = tokio::fs::File::open(path).await?;
    if !f.metadata().await?.is_file() {
        return Err("source was replaced".into());
    }
    Ok(f)
}
pub(crate) async fn prepare(
    profile: PathBuf,
    assets: PathBuf,
    port: u16,
    live: bool,
    writable: bool,
    mobile: Option<Arc<MobileAccess>>,
) -> Result<(tokio::net::TcpListener, Router), E> {
    if mobile.is_some() && (live || writable || port != 0) {
        return Err(
            "the in-process host requires a private offline profile and ephemeral port".into(),
        );
    }
    let assets = assets.canonicalize()?;
    if !assets.join("index.html").is_file() {
        return Err("build the Rust/WASM UI (Trunk) and specify its dist directory".into());
    }
    let shared = Arc::new(Mutex::new(App::open(profile, live, writable).await?));
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).await?;
    let address = listener.local_addr()?.to_string();
    let r = Router::new()
        .route("/api", post(api))
        .route("/upload", post(blobs::upload))
        .route("/files/{ticket}", axum::routing::get(blobs::download))
        .route("/media/{ticket}", axum::routing::get(media::get))
        .fallback_service(ServeDir::new(assets))
        .with_state(shared)
        .layer(DefaultBodyLimit::max(16 * 1024))
        .layer(middleware::from_fn_with_state(
            Arc::new(HostGuard {
                authority: address,
                mobile,
            }),
            guard,
        ));
    Ok((listener, r))
}
pub async fn serve(
    profile: PathBuf,
    assets: PathBuf,
    port: u16,
    live: bool,
    writable: bool,
    stop_stdin: bool,
) -> Result<(), E> {
    let (listener, r) = prepare(profile, assets, port, live, writable, None).await?;
    let address = listener.local_addr()?;
    println!("Open http://{address}/ in a local browser. Press Ctrl-C to stop.");
    axum::serve(listener, r)
        .with_graceful_shutdown(async move {
            if stop_stdin {
                let (tx, rx) = tokio::sync::oneshot::channel();
                std::thread::spawn(move || {
                    use std::io::Read;
                    let mut buf = [0u8; 128];
                    let mut stdin = std::io::stdin().lock();
                    while matches!(stdin.read(&mut buf),Ok(n) if n>0) {}
                    let _ = tx.send(());
                });
                tokio::select! {_=rx=>{},_=tokio::signal::ctrl_c()=>{}}
            } else {
                let _ = tokio::signal::ctrl_c().await;
            }
        })
        .await?;
    Ok(())
}
pub async fn fetch(profile: PathBuf, id: &str, out: &Path) -> Result<(), E> {
    storage::session_dir(&profile)?;
    let _lock = storage::lock(&profile)?;
    let t = remote::open(&profile)?;
    if !t.is_authorized().await? {
        return Err("sign in from the native preview first".into());
    }
    let (c, files) = remote::catalog(&t).await?;
    let f = files
        .iter()
        .find(|f| f.id() == id)
        .ok_or("catalog entry not found")?;
    if out.try_exists()? {
        return Err("destination already exists".into());
    }
    let parent = out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let tmp = tempfile::NamedTempFile::new_in(parent)?;
    let mut file = tokio::fs::File::from_std(tmp.reopen()?);
    remote::stream_item(&t, &c, f, &mut file, None).await?;
    file.flush().await?;
    file.sync_all().await?;
    drop(file);
    tmp.persist_noclobber(out)?;
    Ok(())
}
pub async fn export_local(profile: &Path, id: &str, output: &Path, stage: &Path) -> Result<(), E> {
    use re_teledrive_transfer::stream::ResumableDownload;
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let profile = profile.canonicalize()?;
    let _profile_lock = storage::lock(&profile)?;
    let files = storage::files(&profile)?;
    let item = files
        .iter()
        .find(|f| f.id() == id && !f.is_dir())
        .ok_or("offline item not found")?;
    let path = blobs::path(&profile, item)?;
    let total = item.number("size");
    let meta = std::fs::symlink_metadata(&path)?;
    if !meta.is_file() || meta.len() != total {
        return Err("local payload no longer matches its metadata".into());
    }
    // Local objects are immutable UUID files in a profile locked for this export.
    let identity = path
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    let mut state = ResumableDownload::open(stage, output, &identity, total)?;
    let mut src = tokio::fs::File::open(&path).await?;
    src.seek(std::io::SeekFrom::Start(state.durable_bytes()))
        .await?;
    const BATCH: u64 = 8 * 1024 * 1024;
    while state.durable_bytes() < total {
        let old = state.durable_bytes();
        let size = BATCH.min(total - old);
        let mut part = (&mut src).take(size);
        let mut dst = tokio::fs::File::from_std(state.writer()?);
        if tokio::io::copy(&mut part, &mut dst).await? != size {
            return Err("source ended before this checkpoint".into());
        }
        dst.flush().await?;
        drop(dst);
        state.checkpoint(old + size)?;
        eprintln!("Saved {} / {} bytes", state.durable_bytes(), total);
    }
    state.publish()?;
    Ok(())
}
pub fn print_preview(path: &Path) -> Result<(), E> {
    let data = storage::read_limited(path, re_teledrive_content::archive::MAX_BYTES as u64)?;
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or("invalid file name")?;
    let p = match re_teledrive_content::preview::render_markup(name, &data)? {
        Some(html) => re_teledrive_content::preview::Preview::Document { html },
        None => re_teledrive_content::preview::preview(name, &data)?,
    };
    println!("{}", serde_json::to_string_pretty(&p)?);
    Ok(())
}

/// StorageChannel carries the signed Bot API dialog ID learned from the SDK,
/// not the underlying positive MTProto channel ID. Accept only the ordinary
/// broadcast/supergroup ID domain and keep the exact ID for the separate
/// owner/private-broadcast verification in commit::owned_native_channel.
fn native_broadcast_dialog_id(id: i64) -> Option<i64> {
    // https://core.telegram.org/api/bots/ids#supergroup-channel-ids
    (-1_997_852_516_352..=-1_000_000_000_001)
        .contains(&id)
        .then_some(id)
}

#[cfg(test)]
mod route_tests {
    use super::*;

    #[test]
    fn native_write_preflight_preserves_the_exact_signed_sdk_channel() {
        use re_teledrive_telegram::{ChannelTarget, parse_channel_target};
        for id in [
            -1_000_000_000_001i64,
            -1_123_456_789_012,
            -1_997_852_516_352,
        ] {
            assert_eq!(native_broadcast_dialog_id(id), Some(id));
            assert_eq!(
                parse_channel_target(&id.to_string()).unwrap(),
                ChannelTarget::Id(id)
            );
        }
        // Positive bare IDs, the empty channel sentinel, small groups,
        // secret chats, and monoforums do not enter this write preflight.
        for invalid in [
            0,
            123_456_789_012i64,
            -999_999_999_999,
            -1_000_000_000_000,
            -1_997_852_516_353,
            -2_002_147_483_649,
            i64::MIN,
        ] {
            assert_eq!(native_broadcast_dialog_id(invalid), None);
        }
    }

    #[tokio::test]
    async fn native_phone_navigation_changes_phase_only_after_a_code_challenge_is_discarded() {
        for mut auth in ["ready", "phone", "password", "unavailable"] {
            let before = auth;
            assert!(
                return_to_phone(&mut auth, async { panic!("not in code phase") })
                    .await
                    .is_err()
            );
            assert_eq!(auth, before);
        }
        let mut auth = "code";
        assert!(
            return_to_phone(&mut auth, async { Err("pending code missing".into()) })
                .await
                .is_err()
        );
        assert_eq!(auth, "code");
        return_to_phone(&mut auth, std::future::ready(Ok(())))
            .await
            .unwrap();
        assert_eq!(auth, "phone");
        assert!(
            return_to_phone(&mut auth, async { panic!("already abandoned") })
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn configured_auth_probe_keeps_normal_auth_states_and_times_out_without_io() {
        let instant = Duration::from_millis(25);
        assert_eq!(
            bounded_auth(instant, std::future::ready(Ok::<_, ()>(true))).await,
            Some("ready")
        );
        assert_eq!(
            bounded_auth(instant, std::future::ready(Ok::<_, ()>(false))).await,
            Some("phone")
        );
        assert_eq!(
            bounded_auth(instant, std::future::ready(Err::<bool, _>(()))).await,
            None
        );
        assert_eq!(
            bounded_auth(Duration::ZERO, std::future::pending::<Result<bool, ()>>()).await,
            None
        );
    }

    #[test]
    fn countdown_steps_ticks_every_five_seconds_down_to_zero() {
        assert_eq!(countdown_steps(0), Vec::<u64>::new());
        assert_eq!(countdown_steps(3), vec![3]);
        assert_eq!(countdown_steps(12), vec![12, 7, 2]);
        assert_eq!(countdown_steps(10), vec![10, 5]);
    }
}
