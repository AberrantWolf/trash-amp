//! Collector transport, local persistence and media access. No UI dependencies.
mod playback;
mod playlists;
mod presentation;
mod source;
pub use playback::PlaybackFormat;
pub use playlists::{
    AppendScope, PlaylistAction, PlaylistChange, PlaylistOutcome, apply_list_change, by_recent_use,
    patch_lists, track_collection,
};
pub use presentation::{CatalogView, PlaylistTracks, SourceView};
pub use source::source_id;

use amp_core::{Album, ItemId, Library, MediaAccess, Track};
use anyhow::{Context, Result, bail};
pub use collector_client::{
    ConnectionKey, EnrolledCredential, NativeCredentialStorage, ServerUrl,
    collector_api_types as api, collector_core as ids,
};
use collector_client::{EnrolledClient, MediaCancellation, Pairing, PendingEnrollment};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
};

/// Shared Tokio runtime for Collector I/O so pooled HTTP/TLS connections stay
/// alive across catalog refreshes, album loads, artwork fetches, and playback.
pub fn runtime() -> Result<&'static tokio::runtime::Handle> {
    static RUNTIME: OnceLock<std::result::Result<tokio::runtime::Handle, String>> = OnceLock::new();
    match RUNTIME.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel::<std::result::Result<tokio::runtime::Handle, String>>(1);
        std::thread::Builder::new()
            .name("amp-collector-io".into())
            .spawn(move || {
                match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => {
                        let handle = rt.handle().clone();
                        let _ = tx.send(Ok(handle));
                        rt.block_on(std::future::pending::<()>());
                    }
                    Err(error) => {
                        let _ = tx.send(Err(error.to_string()));
                    }
                }
            })
            .map_err(|error| format!("Start Collector async runtime: {error}"))?;
        rx.recv()
            .map_err(|_| "Collector async runtime exited during startup".to_owned())?
    }) {
        Ok(handle) => Ok(handle),
        Err(message) => bail!("{message}"),
    }
}

/// The platform credential store, named for user-facing messages.
const CREDENTIAL_STORE: &str = if cfg!(any(target_os = "macos", target_os = "ios")) {
    "Keychain"
} else if cfg!(target_os = "windows") {
    "Windows Credential Manager"
} else {
    "the system keyring"
};

/// Open a credential-store entry. keyring silently substitutes an in-memory
/// mock store on platforms without an enabled backend, where saves appear to
/// succeed but are never read back, so refuse it instead.
fn credential_entry(account: &str) -> std::result::Result<keyring::Entry, String> {
    let entry = keyring::Entry::new("trash-amp.collector", account)
        .map_err(|error| credential_error("open", &error))?;
    if entry.get_credential().is::<keyring::mock::MockCredential>() {
        return Err("This build has no credential store for this platform".into());
    }
    Ok(entry)
}

fn credential_error(action: &str, error: &keyring::Error) -> String {
    let mut message = format!("Could not {action} the Collector credential in {CREDENTIAL_STORE}");
    if cfg!(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "windows"
    ))) && matches!(
        error,
        keyring::Error::NoStorageAccess(_) | keyring::Error::PlatformFailure(_)
    ) {
        message.push_str(
            ". Make sure a Secret Service password manager, such as KWallet or GNOME Keyring, is running and unlocked",
        );
    }
    message
}

pub struct Keychain;
impl Keychain {
    fn entry(key: ConnectionKey) -> ids::Result<keyring::Entry> {
        credential_entry(&format!("{}/{}", key.server_id, key.user_id))
            .map_err(ids::Error::Unavailable)
    }
}
impl NativeCredentialStorage for Keychain {
    fn save(&self, value: &EnrolledCredential) -> ids::Result<()> {
        let key = ConnectionKey {
            server_id: value.server_id,
            user_id: value.user_id.ok_or(ids::Error::Unauthenticated)?,
        };
        Self::entry(key)?
            .set_password(
                &serde_json::to_string(value)
                    .map_err(|_| ids::Error::Invalid("Invalid credential".into()))?,
            )
            .map_err(|error| ids::Error::Unavailable(credential_error("save", &error)))
    }
    fn load(&self, key: ConnectionKey) -> ids::Result<Option<EnrolledCredential>> {
        match Self::entry(key)?.get_password() {
            Ok(value) => serde_json::from_str(&value)
                .map(Some)
                .map_err(|_| ids::Error::Invalid("Invalid saved Collector credential".into())),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(error) => Err(ids::Error::Unavailable(credential_error("read", &error))),
        }
    }
    fn remove(&self, key: ConnectionKey) -> ids::Result<()> {
        match Self::entry(key)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(ids::Error::Unavailable(credential_error("remove", &error))),
        }
    }
    fn load_legacy(&self, _: ids::ServerId) -> ids::Result<Option<EnrolledCredential>> {
        Ok(None)
    }
    fn remove_legacy(&self, _: ids::ServerId) -> ids::Result<()> {
        Ok(())
    }
}
#[derive(Clone, Serialize, Deserialize)]
pub struct SavedConnection {
    pub key: ConnectionKey,
    pub name: String,
    pub endpoint: String,
    pub removed: bool,
}
/// Verified media capability for the selected server, independent of cached audio.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionState {
    Disconnected,
    AuthExpired,
    AuthRevoked,
    Connected,
    Public,
    Lan,
    Direct,
    StreamingUnavailable,
}
impl ConnectionState {
    pub fn is_online(self) -> bool {
        !matches!(
            self,
            Self::Disconnected | Self::AuthExpired | Self::AuthRevoked
        )
    }
    pub fn needs_auth(self) -> bool {
        matches!(self, Self::AuthExpired | Self::AuthRevoked)
    }
}
#[derive(Clone, Serialize, Deserialize)]
pub struct Snapshot {
    pub library: Library,
    pub collections: Vec<api::ClientCollection>,
    pub lists: Vec<api::CollectionListView>,
    pub artwork: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub album_collections: std::collections::BTreeMap<String, ids::CollectionId>,
    #[serde(default)]
    pub album_revisions: BTreeMap<String, String>,
    #[serde(default)]
    pub track_revisions: BTreeMap<String, String>,
    #[serde(default)]
    pub artwork_descriptors: BTreeMap<String, (ids::CollectionId, ids::AssetId, ids::Revision)>,
    #[serde(default)]
    pub summaries_pending: bool,
    pub updated: u64,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct RemoteTrack {
    pub key: ConnectionKey,
    pub item: ids::ItemId,
    pub collection: ids::CollectionId,
    pub source: ids::RepresentationId,
    pub capture: ids::CaptureId,
    pub position: u16,
    pub audio: Option<api::MusicTrackAvailability>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DownloadStatus {
    Pending,
    Complete,
    Failed,
    Cancelled,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct Download {
    pub id: String,
    pub track: Track,
    pub remote: RemoteTrack,
    pub bytes: u64,
    pub status: DownloadStatus,
    pub error: Option<String>,
    pub digest: String,
}
impl Download {
    fn reserved_bytes(&self) -> u64 {
        match self.status {
            DownloadStatus::Pending | DownloadStatus::Complete => self.bytes,
            DownloadStatus::Failed | DownloadStatus::Cancelled => 0,
        }
    }
}
#[derive(Clone, Serialize, Deserialize)]
pub struct ListCommand {
    pub key: ConnectionKey,
    pub collection: ids::CollectionId,
    pub list: Option<ids::CollectionListId>,
    pub create: Option<api::CreateCollectionList>,
    pub update: Option<api::UpdateCollectionList>,
    pub receipt: String,
}
type LoadedAlbumTracks = BTreeMap<(ConnectionKey, String), (String, Vec<Track>)>;
const RENEWAL_RETRY_BACKOFF: std::time::Duration = std::time::Duration::from_secs(600);
const PLAYBACK_ROUTES_TTL: std::time::Duration = std::time::Duration::from_secs(300);

struct CachedRoutes {
    fetched_at: std::time::Instant,
    descriptor: Option<api::LocalPlaybackDescriptor>,
}

#[derive(Default)]
struct RouteSlot {
    version: u64,
    warming: bool,
    cached: Option<CachedRoutes>,
}

#[derive(Default)]
struct RenewalGate {
    lock: tokio::sync::Mutex<()>,
    last_failed: Mutex<Option<std::time::Instant>>,
}

pub struct Adapter {
    _profile_lock: std::fs::File,
    secrets: Arc<dyn NativeCredentialStorage>,
    root: PathBuf,
    db: Mutex<Connection>,
    media: Mutex<Vec<(ConnectionKey, MediaCancellation)>>,
    downloads_cancel: AtomicBool,
    source_observer: Mutex<Option<amp_app::sources::SourceObserver>>,
    loaded_tracks: Mutex<LoadedAlbumTracks>,
    refresh_epoch: AtomicU64,
    staged: Mutex<BTreeMap<ConnectionKey, (u64, Snapshot)>>,
    download_token: Mutex<Option<MediaCancellation>>,
    renewals: Mutex<BTreeMap<ConnectionKey, Arc<RenewalGate>>>,
    clients: Mutex<HashMap<(ConnectionKey, tokio::runtime::Id), Arc<EnrolledClient>>>,
    routes: Arc<Mutex<BTreeMap<ConnectionKey, RouteSlot>>>,
    playback_format_cache: Mutex<(u64, Option<PlaybackFormat>)>,
    completed_downloads_cache: Mutex<(u64, Option<Vec<Download>>)>,
}
impl amp_app::downloads::Backend for Adapter {
    fn pending(&self) -> Result<Vec<Track>> {
        Ok(self
            .downloads()?
            .into_iter()
            .filter(|d| d.status == DownloadStatus::Pending)
            .map(|d| d.track)
            .collect())
    }
    fn reset_cancel(&self) {
        self.reset_download_cancel();
    }
    fn cancelled(&self) -> bool {
        self.downloads_cancel.load(Ordering::Acquire)
    }
    fn interrupt(&self) {
        self.downloads_cancel.store(true, Ordering::Release);
        if let Ok(token) = self.download_token.try_lock()
            && let Some(token) = token.as_ref()
        {
            token.cancel();
        }
    }
    fn cancel(&self) -> Result<()> {
        self.cancel_downloads()
    }
    fn schedule(&self, tracks: &[Track]) -> Result<()> {
        self.schedule(tracks)
    }
    fn download(&self, track: Track) -> Result<()> {
        self.download(track)
    }
    fn remove(&self, track: &Track) -> Result<()> {
        self.remove_download(track)
    }
    fn remove_record(&self, track: &Track) -> Result<()> {
        let remote = parse_remote(track)?;
        self.remove_download_id(&download_id(&remote)?, remote.key)
    }
}

fn connection_id(key: ConnectionKey) -> String {
    format!("{}/{}", key.server_id, key.user_id)
}
fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn check(cancelled: &dyn Fn() -> bool) -> Result<()> {
    if cancelled() {
        bail!("Cancelled")
    }
    Ok(())
}
impl Adapter {
    pub fn open(root: &Path) -> Result<Arc<Self>> {
        Self::with_credentials(root, Arc::new(Keychain))
    }
    pub fn with_credentials(
        root: &Path,
        secrets: Arc<dyn NativeCredentialStorage>,
    ) -> Result<Arc<Self>> {
        std::fs::create_dir_all(root.join("audio"))?;
        std::fs::create_dir_all(root.join("art"))?;
        let profile_lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(root.join("profile.lock"))?;
        fs2::FileExt::try_lock_exclusive(&profile_lock)
            .context("This Trash Amp profile is already open in another process")?;
        let db = Connection::open(root.join("collector.sqlite3"))?;
        db.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE IF NOT EXISTS records(kind TEXT, id TEXT, value TEXT, PRIMARY KEY(kind,id));")?;
        Ok(Arc::new(Self {
            _profile_lock: profile_lock,
            secrets,
            root: root.to_owned(),
            db: Mutex::new(db),
            media: Mutex::new(vec![]),
            downloads_cancel: AtomicBool::new(false),
            source_observer: Mutex::new(None),
            loaded_tracks: Mutex::new(BTreeMap::new()),
            refresh_epoch: AtomicU64::new(0),
            staged: Mutex::new(BTreeMap::new()),
            download_token: Mutex::new(None),
            renewals: Mutex::new(BTreeMap::new()),
            clients: Mutex::new(HashMap::new()),
            routes: Arc::new(Mutex::new(BTreeMap::new())),
            playback_format_cache: Mutex::new((0, None)),
            completed_downloads_cache: Mutex::new((0, None)),
        }))
    }
    fn invalidate_downloads_cache(&self) {
        let mut cache = self.completed_downloads_cache.lock().unwrap();
        cache.0 = cache.0.wrapping_add(1);
        cache.1 = None;
    }
    fn invalidate_playback_format_cache(&self) {
        let mut cache = self.playback_format_cache.lock().unwrap();
        cache.0 = cache.0.wrapping_add(1);
        cache.1 = None;
    }
    fn put(&self, kind: &str, id: &str, value: &impl Serialize) -> Result<()> {
        self.db.lock().unwrap().execute("INSERT INTO records VALUES (?1,?2,?3) ON CONFLICT(kind,id) DO UPDATE SET value=excluded.value", params![kind,id,serde_json::to_string(value)?])?;
        if kind == "download" {
            self.invalidate_downloads_cache();
        } else if kind == "settings" && id == "playback-format" {
            self.invalidate_playback_format_cache();
        }
        Ok(())
    }
    fn commit_refresh(
        &self,
        key: ConnectionKey,
        epoch: u64,
        mut snapshot: Snapshot,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Snapshot> {
        use rusqlite::OptionalExtension;
        let staged = self.staged.lock().unwrap();
        anyhow::ensure!(
            staged
                .get(&key)
                .is_some_and(|(current, _)| *current == epoch),
            "Refresh superseded"
        );
        let db = self.db.lock().unwrap();
        let previous: Option<String> = db
            .query_row(
                "SELECT value FROM records WHERE kind='snapshot' AND id=?",
                [connection_id(key)],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(raw) = previous {
            let latest: Snapshot = serde_json::from_str(&raw)?;
            let latest_albums: HashMap<(&str, &str, &str), usize> = latest
                .library
                .albums
                .iter()
                .enumerate()
                .map(|(index, album)| {
                    (
                        (
                            album.id.library.as_str(),
                            album.id.provider.as_str(),
                            album.id.item.as_str(),
                        ),
                        index,
                    )
                })
                .collect();
            for album in &mut snapshot.library.albums {
                if latest.album_revisions.get(&album.id.item)
                    == snapshot.album_revisions.get(&album.id.item)
                {
                    if let Some(&index) = latest_albums.get(&(
                        album.id.library.as_str(),
                        album.id.provider.as_str(),
                        album.id.item.as_str(),
                    )) {
                        album.tracks = latest.library.albums[index].tracks.clone();
                    }
                    if let Some(revision) = latest.track_revisions.get(&album.id.item) {
                        snapshot
                            .track_revisions
                            .insert(album.id.item.clone(), revision.clone());
                    }
                }
            }
            for (id, path) in latest.artwork {
                if latest.artwork_descriptors.get(&id) == snapshot.artwork_descriptors.get(&id) {
                    snapshot.artwork.insert(id, path);
                }
            }
            for list in &mut snapshot.lists {
                if let Some(current) = latest.lists.iter().find(|current| {
                    current.list.id == list.list.id && current.list.revision == list.list.revision
                }) {
                    *list = current.clone();
                }
            }
        }
        // Album-open work can finish after the final page callback but before
        // the first complete manifest exists. Merge it at the commit boundary.
        {
            let loaded = self.loaded_tracks.lock().unwrap();
            for album in &mut snapshot.library.albums {
                if let Some((revision, tracks)) = loaded.get(&(key, album.id.item.clone())) {
                    album.tracks = tracks.clone();
                    snapshot
                        .track_revisions
                        .insert(album.id.item.clone(), revision.clone());
                }
            }
        }
        check(cancelled)?;
        db.execute("INSERT INTO records VALUES ('snapshot',?1,?2) ON CONFLICT(kind,id) DO UPDATE SET value=excluded.value",params![connection_id(key),serde_json::to_string(&snapshot)?])?;
        Ok(snapshot)
    }
    fn update_snapshot(
        &self,
        key: ConnectionKey,
        update: impl FnOnce(&mut Snapshot) -> Result<()>,
    ) -> Result<Snapshot> {
        let db = self.db.lock().unwrap();
        let raw: String = db.query_row(
            "SELECT value FROM records WHERE kind='snapshot' AND id=?",
            [connection_id(key)],
            |r| r.get(0),
        )?;
        let mut snapshot: Snapshot = serde_json::from_str(&raw)?;
        update(&mut snapshot)?;
        db.execute(
            "UPDATE records SET value=? WHERE kind='snapshot' AND id=?",
            params![serde_json::to_string(&snapshot)?, connection_id(key)],
        )?;
        Ok(snapshot)
    }
    fn get<T: serde::de::DeserializeOwned>(&self, kind: &str, id: &str) -> Result<Option<T>> {
        use rusqlite::OptionalExtension;
        let value: Option<String> = self
            .db
            .lock()
            .unwrap()
            .query_row(
                "SELECT value FROM records WHERE kind=?1 AND id=?2",
                params![kind, id],
                |r| r.get(0),
            )
            .optional()?;
        value
            .map(|s| serde_json::from_str(&s).map_err(Into::into))
            .transpose()
    }
    fn all_album_tracks(
        &self,
        key: ConnectionKey,
    ) -> Result<HashMap<String, (String, Vec<Track>)>> {
        let base = connection_id(key);
        let prefix = format!("{base}/");
        // '/' is ASCII 47 and '0' is ASCII 48, so [prefix, upper) bounds all keys with this prefix.
        let upper = format!("{base}0");
        let db = self.db.lock().unwrap();
        let mut stmt = db.prepare(
            "SELECT id, value FROM records WHERE kind='album_tracks' AND id >= ?1 AND id < ?2",
        )?;
        let rows = stmt.query_map(params![prefix, upper], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut tracks = HashMap::new();
        for row in rows {
            let (id, value) = row?;
            if let Some(item) = id.strip_prefix(&prefix) {
                tracks.insert(item.to_owned(), serde_json::from_str(&value)?);
            }
        }
        Ok(tracks)
    }
    fn all<T: serde::de::DeserializeOwned>(&self, kind: &str) -> Result<Vec<T>> {
        let db = self.db.lock().unwrap();
        let mut statement = db.prepare("SELECT value FROM records WHERE kind=? ORDER BY id")?;
        let rows = statement.query_map([kind], |r| r.get::<_, String>(0))?;
        rows.map(|r| Ok(serde_json::from_str(&r?)?)).collect()
    }
    fn prune_artwork(&self, incoming: u64) -> Result<()> {
        let mut entries = std::fs::read_dir(self.root.join("art"))?
            .map(|e| {
                let e = e?;
                let m = e.metadata()?;
                Ok((m.modified().ok(), m.len(), e.path()))
            })
            .collect::<Result<Vec<_>>>()?;
        entries.sort_by_key(|e| e.0);
        let mut total = entries.iter().map(|e| e.1).sum::<u64>() + incoming;
        for (_, size, path) in entries {
            if total <= 128 * 1024 * 1024 {
                break;
            }
            std::fs::remove_file(path)?;
            total = total.saturating_sub(size);
        }
        Ok(())
    }
    pub fn connections(&self) -> Result<Vec<SavedConnection>> {
        self.all("connection")
    }
    pub fn selected(&self) -> Result<Option<ConnectionKey>> {
        Ok(self
            .get::<Option<ConnectionKey>>("setting", "selected")?
            .flatten())
    }
    pub fn select(&self, key: Option<ConnectionKey>) -> Result<()> {
        self.put("setting", "selected", &key)
    }
    pub fn display_snapshot(&self, key: ConnectionKey) -> Result<Option<Snapshot>> {
        if let Some((_, snapshot)) = self.staged.lock().unwrap().get(&key) {
            return Ok(Some(snapshot.clone()));
        }
        self.snapshot(key)
    }
    pub fn snapshot(&self, key: ConnectionKey) -> Result<Option<Snapshot>> {
        self.get("snapshot", &connection_id(key))
    }
    pub fn save_connection(
        &self,
        credential: &EnrolledCredential,
        endpoint: String,
    ) -> Result<ConnectionKey> {
        self.secrets.save(credential)?;
        let key = ConnectionKey {
            server_id: credential.server_id,
            user_id: credential.user_id.context("Missing account identity")?,
        };
        self.put(
            "connection",
            &connection_id(key),
            &SavedConnection {
                key,
                name: format!("{} · {}", endpoint, credential.display_name),
                endpoint,
                removed: false,
            },
        )?;
        self.renewals.lock().unwrap().remove(&key);
        self.clients.lock().unwrap().retain(|(k, _), _| *k != key);
        self.invalidate_routes(key);
        Ok(key)
    }
    pub fn remove(&self, key: ConnectionKey) -> Result<()> {
        self.secrets.remove(key)?;
        self.renewals.lock().unwrap().remove(&key);
        self.clients.lock().unwrap().retain(|(k, _), _| *k != key);
        self.invalidate_routes(key);
        for (connection, token) in self.media.lock().unwrap().iter() {
            if *connection == key {
                token.cancel()
            }
        }
        let mut c: SavedConnection = self
            .get("connection", &connection_id(key))?
            .context("Unknown connection")?;
        c.removed = true;
        c.name = format!("{} (offline)", c.name);
        self.put("connection", &connection_id(key), &c)?;
        self.notify_availability(key);
        Ok(())
    }
    pub fn client(&self, key: ConnectionKey) -> Result<EnrolledClient> {
        Ok(EnrolledClient::from_storage(self.secrets.as_ref(), key)?)
    }
    /// Return a cached `EnrolledClient` scoped to the active Tokio runtime so
    /// pooled HTTP/TLS connections are reused without crossing runtime boundaries.
    pub(crate) fn cached_client(&self, key: ConnectionKey) -> Result<Arc<EnrolledClient>> {
        let runtime_id = tokio::runtime::Handle::try_current()
            .map(|handle| handle.id())
            .or_else(|_| crate::runtime().map(|handle| handle.id()))?;
        let cache_key = (key, runtime_id);
        if let Some(client) = self.clients.lock().unwrap().get(&cache_key).cloned() {
            return Ok(client);
        }
        let client = Arc::new(EnrolledClient::from_storage(self.secrets.as_ref(), key)?);
        let mut clients = self.clients.lock().unwrap();
        Ok(clients.entry(cache_key).or_insert(client).clone())
    }
    pub(crate) fn cached_routes(
        &self,
        key: ConnectionKey,
    ) -> Option<Option<api::LocalPlaybackDescriptor>> {
        let routes = self.routes.lock().unwrap();
        routes
            .get(&key)
            .and_then(|slot| slot.cached.as_ref())
            .filter(|entry| entry.fetched_at.elapsed() < PLAYBACK_ROUTES_TTL)
            .map(|entry| entry.descriptor.clone())
    }
    pub(crate) fn cache_routes(
        &self,
        key: ConnectionKey,
        descriptor: Option<api::LocalPlaybackDescriptor>,
    ) {
        let mut routes = self.routes.lock().unwrap();
        let slot = routes.entry(key).or_default();
        slot.version = slot.version.wrapping_add(1);
        slot.cached = Some(CachedRoutes {
            fetched_at: std::time::Instant::now(),
            descriptor,
        });
    }
    pub(crate) fn invalidate_routes(&self, key: ConnectionKey) {
        let mut routes = self.routes.lock().unwrap();
        let slot = routes.entry(key).or_default();
        slot.version = slot.version.wrapping_add(1);
        slot.cached = None;
    }
    /// Spawn a best-effort background warm of `/api/v1/playback/routes` so first
    /// playback does not pay a serial round-trip, without ever blocking refresh,
    /// album opening, or cancellation. Version-fenced so a late response cannot
    /// resurrect routes invalidated by a playback error or credential change.
    fn spawn_warm_playback_routes(&self, key: ConnectionKey, client: &Arc<EnrolledClient>) {
        let expected_version = {
            let mut routes = self.routes.lock().unwrap();
            let slot = routes.entry(key).or_default();
            if slot.warming
                || slot
                    .cached
                    .as_ref()
                    .is_some_and(|entry| entry.fetched_at.elapsed() < PLAYBACK_ROUTES_TTL)
            {
                return;
            }
            slot.warming = true;
            slot.version
        };
        let routes = Arc::clone(&self.routes);
        let client = Arc::clone(client);
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            if let Some(slot) = routes.lock().unwrap().get_mut(&key) {
                slot.warming = false;
            }
            return;
        };
        handle.spawn(async move {
            struct WarmGuard {
                routes: Arc<Mutex<BTreeMap<ConnectionKey, RouteSlot>>>,
                key: ConnectionKey,
            }
            impl Drop for WarmGuard {
                fn drop(&mut self) {
                    if let Some(slot) = self.routes.lock().unwrap().get_mut(&self.key) {
                        slot.warming = false;
                    }
                }
            }
            let _guard = WarmGuard {
                routes: Arc::clone(&routes),
                key,
            };
            let Ok(url) = client.api_url("api/v1/playback/routes") else {
                return;
            };
            let Ok(request) = client.get(url) else {
                return;
            };
            let started = std::time::Instant::now();
            let fetched =
                match tokio::time::timeout(std::time::Duration::from_secs(5), request.send()).await
                {
                    Ok(Ok(response)) if response.status() == reqwest::StatusCode::NOT_FOUND => {
                        Some(None)
                    }
                    Ok(Ok(response)) => tokio::time::timeout(
                        std::time::Duration::from_secs(5),
                        playback::playback_descriptor(response, key),
                    )
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .map(Some),
                    _ => None,
                };
            if let Some(descriptor) = fetched {
                let mut map = routes.lock().unwrap();
                if let Some(slot) = map.get_mut(&key)
                    && slot.version == expected_version
                {
                    slot.cached = Some(CachedRoutes {
                        fetched_at: std::time::Instant::now(),
                        descriptor,
                    });
                    log::debug!(
                        "collector warmed playback routes in {}ms",
                        started.elapsed().as_millis()
                    );
                }
            }
        });
    }
    /// Return the saved server URL and, for pinned LAN servers, the saved pairing JSON
    /// so the UI can re-enroll an expired or revoked connection in one step.
    pub fn reconnect_target(&self, key: ConnectionKey) -> Result<(ServerUrl, Option<String>)> {
        let connection: SavedConnection = self
            .get("connection", &connection_id(key))?
            .context("Unknown connection")?;
        let url = connection.endpoint.parse()?;
        let trust = match self.secrets.load(key)? {
            Some(credential)
                if credential.trust == collector_client::ConnectionTrust::PinnedCertificate =>
            {
                Some(serde_json::to_string(&credential.pairing)?)
            }
            _ => None,
        };
        Ok((url, trust))
    }
    /// Serialize credential renewal per connection across concurrent workers.
    /// `EnrolledClient::renew_if_needed` re-checks storage under the lock, so a
    /// concurrent caller that waited sees the freshly persisted credential and
    /// skips issuing a duplicate renewal request. After a failed renewal, back off
    /// so repeated flaky attempts do not rotate past the server's previous-token
    /// grace slot.
    pub async fn renew_if_needed(
        &self,
        key: ConnectionKey,
        client: &EnrolledClient,
    ) -> ids::Result<bool> {
        if !client.needs_renewal(EnrolledClient::DEFAULT_RENEWAL_THRESHOLD) {
            return Ok(false);
        }
        let gate = self
            .renewals
            .lock()
            .unwrap()
            .entry(key)
            .or_insert_with(|| Arc::new(RenewalGate::default()))
            .clone();
        if gate
            .last_failed
            .lock()
            .unwrap()
            .is_some_and(|at| at.elapsed() < RENEWAL_RETRY_BACKOFF)
        {
            return Ok(false);
        }
        let _guard = gate.lock.lock().await;
        if gate
            .last_failed
            .lock()
            .unwrap()
            .is_some_and(|at| at.elapsed() < RENEWAL_RETRY_BACKOFF)
        {
            return Ok(false);
        }
        let result = client
            .renew_if_needed(
                self.secrets.as_ref(),
                EnrolledClient::DEFAULT_RENEWAL_THRESHOLD,
            )
            .await;
        match &result {
            Ok(_) => *gate.last_failed.lock().unwrap() = None,
            Err(ids::Error::CredentialRevoked | ids::Error::Unauthenticated) => {}
            Err(_) => *gate.last_failed.lock().unwrap() = Some(std::time::Instant::now()),
        }
        result
    }
    /// Run on a worker. Uses the shared client's trust and fallback policy and a
    /// media HEAD request; no audio is downloaded or prepared by this probe.
    pub fn connection_state(&self, key: ConnectionKey) -> ConnectionState {
        self.connection_status(key).0
    }
    /// Probe the connection, silently renew credentials within the SDK's renewal
    /// window, and report remaining credential lifetime (in whole days, rounded up)
    /// when a valid credential is stored.
    pub fn connection_status(&self, key: ConnectionKey) -> (ConnectionState, Option<i64>) {
        let mut expires_in_days = match self.secrets.load(key) {
            Ok(Some(credential)) => {
                // If storage was updated externally (e.g. re-enrollment), drop any stale cached client.
                let stale = self.clients.lock().unwrap().iter().any(|((k, _), cached)| {
                    *k == key && {
                        let current = cached.credential();
                        current.credential_id != credential.credential_id
                            || current.credential != credential.credential
                    }
                });
                if stale {
                    self.clients.lock().unwrap().retain(|(k, _), _| *k != key);
                    self.invalidate_routes(key);
                }
                let remaining = credential.expires_at.timestamp() - now() as i64;
                if remaining <= 0 {
                    return (ConnectionState::AuthExpired, Some(0));
                }
                Some((remaining + 86_399) / 86_400)
            }
            Ok(None) | Err(_) => {
                self.clients.lock().unwrap().retain(|(k, _), _| *k != key);
                self.invalidate_routes(key);
                return (ConnectionState::Disconnected, None);
            }
        };
        let Ok(client) = self.cached_client(key) else {
            return (ConnectionState::Disconnected, expires_in_days);
        };
        let Ok(runtime) = crate::runtime() else {
            return (ConnectionState::Disconnected, expires_in_days);
        };
        match runtime.block_on(client.collections()) {
            Ok(_) => {}
            Err(ids::Error::CredentialRevoked | ids::Error::Unauthenticated) => {
                return (ConnectionState::AuthRevoked, None);
            }
            Err(_) => return (ConnectionState::Disconnected, expires_in_days),
        }
        match runtime.block_on(self.renew_if_needed(key, &client)) {
            Ok(_) => {
                let remaining = client.credential().expires_at.timestamp() - now() as i64;
                if remaining > 0 {
                    expires_in_days = Some((remaining + 86_399) / 86_400);
                }
            }
            Err(ids::Error::CredentialRevoked | ids::Error::Unauthenticated) => {
                return (ConnectionState::AuthRevoked, None);
            }
            Err(_) => {}
        }
        let Some(snapshot) = self.snapshot(key).ok().flatten() else {
            return (ConnectionState::Connected, expires_in_days);
        };
        let candidate = snapshot
            .library
            .albums
            .iter()
            .flat_map(|a| &a.tracks)
            .filter_map(|track| parse_remote(track).ok())
            .find_map(|remote| match remote.audio.as_ref().map(|a| &a.state) {
                Some(api::MusicTrackAvailabilityState::Available {
                    representation_id,
                    file_index,
                    ..
                }) => Some((remote.item, *representation_id, *file_index)),
                _ => None,
            });
        let Some((item, representation, file)) = candidate else {
            return (ConnectionState::Connected, expires_in_days);
        };
        let state =
            match client.media_reader(item, representation, file, MediaCancellation::default()) {
                Ok(reader) if reader.is_local() => ConnectionState::Lan,
                Ok(_) => runtime
                    .block_on(async {
                        // RangeReader exposes only is_local(). The shared client's
                        // nonlocal policy selects advertised direct HTTPS before public
                        // fallback, and fails if that direct endpoint cannot be verified.
                        // Classify only after a successful media HEAD, never from an
                        // advertisement alone. An unreadable descriptor leaves the label
                        // unconfirmed rather than guessing which nonlocal route worked.
                        let response = client
                            .get(client.api_url("api/v1/playback/routes")?)?
                            .send()
                            .await?;
                        let descriptor = playback::playback_descriptor(response, key).await?;
                        self.cache_routes(key, Some(descriptor.clone()));
                        Ok::<_, anyhow::Error>(if descriptor.remote_media.is_some() {
                            ConnectionState::Direct
                        } else if descriptor.remote_media_allowed {
                            ConnectionState::Public
                        } else {
                            ConnectionState::Connected
                        })
                    })
                    .unwrap_or(ConnectionState::Connected),
                Err(_) => ConnectionState::StreamingUnavailable,
            };
        (state, expires_in_days)
    }
    pub async fn enroll(
        &self,
        url: ServerUrl,
        trust: Option<String>,
        cancelled: &dyn Fn() -> bool,
        progress: &mut dyn FnMut(String),
    ) -> Result<ConnectionKey> {
        let endpoint = url.to_string();
        let entry = credential_entry("enrollment").map_err(anyhow::Error::msg)?;
        #[derive(Serialize, Deserialize)]
        struct Attempt {
            endpoint: String,
            pending: PendingEnrollment,
            completed: Option<EnrolledCredential>,
        }
        let saved = match entry.get_password() {
            Ok(raw) => Some(serde_json::from_str::<Attempt>(&raw)?),
            Err(keyring::Error::NoEntry) => None,
            Err(error) => bail!(credential_error("read", &error)),
        };
        if let Some(attempt) = saved.as_ref().filter(|a| a.endpoint == endpoint)
            && let Some(credential) = &attempt.completed
        {
            let key = self.save_connection(credential, endpoint)?;
            entry
                .delete_credential()
                .map_err(|error| anyhow::anyhow!(credential_error("remove", &error)))?;
            return Ok(key);
        }
        async fn start_enrollment(
            url: ServerUrl,
            trust: Option<&str>,
        ) -> Result<PendingEnrollment> {
            if let Some(material) = trust {
                let mut pairing: Pairing =
                    serde_json::from_str(material).unwrap_or_else(|_| Pairing {
                        server_id: ids::ServerId::new(),
                        certificate_sha256: ids::Digest::sha256(material.as_bytes()).hex,
                        certificate_pem: material.to_owned(),
                        endpoints: vec![],
                    });
                let client = pairing.lan_client()?;
                let mut pending = PendingEnrollment::start(&client, url, "Trash Amp").await?;
                pairing.server_id = pending.server_id();
                pending.pin(pairing)?;
                Ok(pending)
            } else {
                let client = collector_client::system_https_client()?;
                Ok(PendingEnrollment::start_system_https(&client, url, "Trash Amp").await?)
            }
        }
        let (mut pending, mut resumed) = match saved.filter(|a| a.endpoint == endpoint) {
            Some(attempt) if attempt.pending.start.expires_at.timestamp() > now() as i64 => {
                (attempt.pending, true)
            }
            Some(_) => {
                let _ = entry.delete_credential();
                (
                    start_enrollment(url.clone(), trust.as_deref()).await?,
                    false,
                )
            }
            None => (
                start_enrollment(url.clone(), trust.as_deref()).await?,
                false,
            ),
        };
        let mut client = pending.client()?;
        entry
            .set_password(&serde_json::to_string(&Attempt {
                endpoint: endpoint.clone(),
                pending: pending.clone(),
                completed: None,
            })?)
            .map_err(|error| anyhow::anyhow!(credential_error("save", &error)))?;
        progress(pending.start.verification_url.clone());
        loop {
            if cancelled() {
                let _ = pending.status(&client, true).await;
                let _ = entry.delete_credential();
                bail!("Enrollment cancelled")
            }
            if pending.start.expires_at.timestamp() <= now() as i64 {
                let _ = entry.delete_credential();
                bail!("Enrollment expired or cancelled")
            }
            match pending.status(&client, false).await {
                Ok(status) => match status.phase {
                    api::EnrollmentPhase::Approved | api::EnrollmentPhase::Issued => break,
                    api::EnrollmentPhase::Cancelled | api::EnrollmentPhase::Expired => {
                        let _ = entry.delete_credential();
                        if resumed {
                            pending = start_enrollment(url.clone(), trust.as_deref()).await?;
                            client = pending.client()?;
                            entry
                                .set_password(&serde_json::to_string(&Attempt {
                                    endpoint: endpoint.clone(),
                                    pending: pending.clone(),
                                    completed: None,
                                })?)
                                .map_err(|error| {
                                    anyhow::anyhow!(credential_error("save", &error))
                                })?;
                            progress(pending.start.verification_url.clone());
                            resumed = false;
                            continue;
                        }
                        bail!("Enrollment expired or cancelled")
                    }
                    _ => {
                        resumed = false;
                        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    }
                },
                Err(
                    ids::Error::EnrollmentExpired
                    | ids::Error::EnrollmentCancelled
                    | ids::Error::Unauthenticated
                    | ids::Error::NotFound,
                ) => {
                    let _ = entry.delete_credential();
                    if resumed {
                        pending = start_enrollment(url.clone(), trust.as_deref()).await?;
                        client = pending.client()?;
                        entry
                            .set_password(&serde_json::to_string(&Attempt {
                                endpoint: endpoint.clone(),
                                pending: pending.clone(),
                                completed: None,
                            })?)
                            .map_err(|error| anyhow::anyhow!(credential_error("save", &error)))?;
                        progress(pending.start.verification_url.clone());
                        resumed = false;
                        continue;
                    }
                    bail!("Enrollment expired or cancelled")
                }
                // Mobile browsers background the app during approval and can drop
                // in-flight sockets; retry transient transport errors until approved,
                // expired, or cancelled.
                Err(ids::Error::Unavailable(_)) => {
                    resumed = false;
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                }
                Err(error) => {
                    let _ = entry.delete_credential();
                    return Err(error.into());
                }
            }
        }
        let credential = pending.clone().complete(&client).await?;
        entry
            .set_password(&serde_json::to_string(&Attempt {
                endpoint: endpoint.clone(),
                pending,
                completed: Some(credential.clone()),
            })?)
            .map_err(|error| anyhow::anyhow!(credential_error("save", &error)))?;
        let key = self.save_connection(&credential, endpoint)?;
        entry
            .delete_credential()
            .map_err(|error| anyhow::anyhow!(credential_error("remove", &error)))?;
        Ok(key)
    }
    pub async fn refresh(
        &self,
        key: ConnectionKey,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Snapshot> {
        self.refresh_with_progress(key, cancelled, &|_| {}).await
    }
    pub async fn refresh_with_progress(
        &self,
        key: ConnectionKey,
        cancelled: &dyn Fn() -> bool,
        progress: &dyn Fn(amp_app::sources::SourceProgress),
    ) -> Result<Snapshot> {
        self.refresh_catalog(key, cancelled, progress, &|_| {})
            .await
    }
    async fn prepare_refresh(
        &self,
        key: ConnectionKey,
        cancelled: &dyn Fn() -> bool,
        progress: &dyn Fn(amp_app::sources::SourceProgress),
    ) -> Result<(Arc<EnrolledClient>, Vec<api::ClientCollection>)> {
        progress(amp_app::sources::SourceProgress {
            completed: 0,
            total: None,
            message: "Checking login…".into(),
        });
        let client = self.cached_client(key)?;
        remote_read(cancelled, client.principal()).await?;
        check(cancelled)?;
        match remote_read(cancelled, self.renew_if_needed(key, &client)).await {
            Ok(_) => {}
            Err(error)
                if matches!(
                    error.downcast_ref::<ids::Error>(),
                    Some(ids::Error::CredentialRevoked | ids::Error::Unauthenticated)
                ) =>
            {
                return Err(error);
            }
            Err(_) => {}
        }
        check(cancelled)?;
        self.spawn_warm_playback_routes(key, &client);
        let collections = remote_read(cancelled, client.collections()).await?;
        Ok((client, collections))
    }
    pub async fn refresh_catalog(
        &self,
        key: ConnectionKey,
        cancelled: &dyn Fn() -> bool,
        progress: &dyn Fn(amp_app::sources::SourceProgress),
        publish: &dyn Fn(&Snapshot),
    ) -> Result<Snapshot> {
        let (client, collections) = self.prepare_refresh(key, cancelled, progress).await?;
        let started = std::time::Instant::now();
        loop {
            match self
                .refresh_pass(
                    key,
                    &client,
                    &collections,
                    false,
                    cancelled,
                    progress,
                    publish,
                )
                .await
            {
                Ok(snapshot) if !snapshot.summaries_pending => return Ok(snapshot),
                Ok(snapshot) => {
                    anyhow::ensure!(
                        started.elapsed() < std::time::Duration::from_secs(20),
                        "Album details are still updating; titles are available. Refresh again shortly"
                    );
                    progress(amp_app::sources::SourceProgress {
                        completed: snapshot.library.albums.len(),
                        total: None,
                        message: "Album titles loaded; updating details…".into(),
                    });
                }
                Err(error)
                    if matches!(
                        error.downcast_ref::<ids::Error>(),
                        Some(ids::Error::Conflict)
                    ) && started.elapsed() < std::time::Duration::from_secs(20) =>
                {
                    progress(amp_app::sources::SourceProgress {
                        completed: 0,
                        total: None,
                        message: "Library changed; refreshing album count…".into(),
                    });
                }
                Err(error) => return Err(error),
            }
            remote_read(cancelled, async {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                Ok(())
            })
            .await?;
        }
    }
    pub async fn refresh_incremental(
        &self,
        key: ConnectionKey,
        cancelled: &dyn Fn() -> bool,
        progress: &dyn Fn(amp_app::sources::SourceProgress),
        publish: &dyn Fn(&Snapshot),
    ) -> Result<Snapshot> {
        let (client, collections) = self.prepare_refresh(key, cancelled, progress).await?;
        self.refresh_pass(
            key,
            &client,
            &collections,
            true,
            cancelled,
            progress,
            publish,
        )
        .await
    }
    #[allow(clippy::too_many_arguments)]
    async fn refresh_pass(
        &self,
        key: ConnectionKey,
        client: &EnrolledClient,
        collections: &[api::ClientCollection],
        fetch_lists_when_pending: bool,
        cancelled: &dyn Fn() -> bool,
        progress: &dyn Fn(amp_app::sources::SourceProgress),
        publish: &dyn Fn(&Snapshot),
    ) -> Result<Snapshot> {
        let epoch = self.refresh_epoch.fetch_add(1, Ordering::AcqRel) + 1;
        let previous = self.snapshot(key)?;
        self.staged.lock().unwrap().insert(
            key,
            (
                epoch,
                previous.clone().unwrap_or(Snapshot {
                    library: Library::default(),
                    collections: Vec::new(),
                    lists: Vec::new(),
                    artwork: BTreeMap::new(),
                    album_collections: BTreeMap::new(),
                    album_revisions: BTreeMap::new(),
                    track_revisions: BTreeMap::new(),
                    artwork_descriptors: BTreeMap::new(),
                    summaries_pending: false,
                    updated: now(),
                }),
            ),
        );
        struct Stage<'a>(&'a Adapter, ConnectionKey, u64);
        impl Drop for Stage<'_> {
            fn drop(&mut self) {
                let mut staged = self.0.staged.lock().unwrap();
                if staged
                    .get(&self.1)
                    .is_some_and(|(epoch, _)| *epoch == self.2)
                {
                    staged.remove(&self.1);
                }
            }
        }
        let _stage = Stage(self, key, epoch);
        check(cancelled)?;
        let summary = remote_read(
            cancelled,
            client.library_summary(&ids::BrowseQuery::default()),
        )
        .await?;
        let cached_tracks = self.all_album_tracks(key)?;
        let previous_albums: HashMap<&str, usize> = previous
            .as_ref()
            .map(|p| {
                p.library
                    .albums
                    .iter()
                    .enumerate()
                    .map(|(index, album)| (album.id.item.as_str(), index))
                    .collect()
            })
            .unwrap_or_default();
        let collection_names: HashMap<ids::CollectionId, &str> = collections
            .iter()
            .map(|c| (c.id, c.name.as_str()))
            .collect();
        let mut snapshot = Snapshot {
            library: Library {
                id: connection_id(key),
                root: connection_id(key),
                ..Default::default()
            },
            collections: collections.to_vec(),
            lists: Vec::new(),
            artwork: BTreeMap::new(),
            album_collections: BTreeMap::new(),
            album_revisions: BTreeMap::new(),
            track_revisions: BTreeMap::new(),
            artwork_descriptors: BTreeMap::new(),
            summaries_pending: false,
            updated: now(),
        };
        let total = summary.total_items as usize;
        progress(amp_app::sources::SourceProgress {
            completed: 0,
            total: Some(total),
            message: format!("Loading albums · 0 / {total}"),
        });
        let mut cursor = None;
        let mut seen = BTreeSet::new();
        loop {
            check(cancelled)?;
            let page = remote_read(
                cancelled,
                client.albums(&ids::BrowseQuery {
                    revision: Some(summary.catalog_revision.clone()),
                    cursor,
                    limit: Some(200),
                    ..Default::default()
                }),
            )
            .await?;
            check(cancelled)?;
            anyhow::ensure!(
                page.catalog_revision == summary.catalog_revision,
                "Library changed; refresh again"
            );
            for row in page.items {
                snapshot.summaries_pending |= row.summary_pending;
                let id = row.id.to_string();
                anyhow::ensure!(
                    !snapshot.album_revisions.contains_key(&id),
                    "Repeated album in catalog"
                );
                let old = previous_albums
                    .get(id.as_str())
                    .and_then(|&index| previous.as_ref().map(|p| &p.library.albums[index]));
                let cached = cached_tracks.get(&id);
                let tracks = cached
                    .map(|(_, tracks)| tracks.clone())
                    .unwrap_or_else(|| old.map(|a| a.tracks.clone()).unwrap_or_default());
                if let Some((revision, _)) = cached {
                    snapshot
                        .track_revisions
                        .insert(id.clone(), revision.clone());
                }
                if let Some(revision) = previous.as_ref().and_then(|p| p.track_revisions.get(&id)) {
                    snapshot
                        .track_revisions
                        .insert(id.clone(), revision.clone());
                }
                snapshot
                    .album_collections
                    .insert(id.clone(), row.collection_id);
                snapshot
                    .album_revisions
                    .insert(id.clone(), row.row_revision);
                if let (Some(asset), Some(revision)) = (row.artwork, row.artwork_revision) {
                    let descriptor = (row.collection_id, asset, revision);
                    snapshot.artwork_descriptors.insert(id.clone(), descriptor);
                    if let Some(old) = previous
                        .as_ref()
                        .filter(|p| p.artwork_descriptors.get(&id) == Some(&descriptor))
                        .and_then(|p| p.artwork.get(&id))
                        .filter(|path| std::path::Path::new(path).is_file())
                    {
                        snapshot.artwork.insert(id.clone(), old.clone());
                    }
                }
                let label = collection_names
                    .get(&row.collection_id)
                    .copied()
                    .unwrap_or_default()
                    .to_owned();
                snapshot.library.albums.push(Album {
                    metadata: Default::default(),
                    id: ItemId {
                        library: connection_id(key),
                        provider: "collector".into(),
                        item: id,
                    },
                    title: row.title,
                    artist: row.artist,
                    tracks,
                    source_label: label,
                });
            }
            {
                let loaded = self.loaded_tracks.lock().unwrap();
                for album in &mut snapshot.library.albums {
                    if let Some((revision, tracks)) = loaded.get(&(key, album.id.item.clone())) {
                        album.tracks = tracks.clone();
                        snapshot
                            .track_revisions
                            .insert(album.id.item.clone(), revision.clone());
                    }
                }
            }
            {
                let mut staged = self.staged.lock().unwrap();
                anyhow::ensure!(
                    staged
                        .get(&key)
                        .is_some_and(|(current, _)| *current == epoch),
                    "Refresh superseded"
                );
                staged.insert(key, (epoch, snapshot.clone()));
            }
            publish(&snapshot);
            progress(amp_app::sources::SourceProgress {
                completed: snapshot.library.albums.len(),
                total: Some(total),
                message: format!(
                    "Loading albums · {} / {total}",
                    snapshot.library.albums.len()
                ),
            });
            cursor = page.next_cursor;
            if let Some(c) = &cursor {
                anyhow::ensure!(
                    seen.insert(c.clone()) && seen.len() <= 10000,
                    "Invalid album pagination"
                );
            } else {
                break;
            }
        }
        anyhow::ensure!(
            snapshot.library.albums.len() == total,
            "Incomplete album catalog"
        );
        if !snapshot.summaries_pending || fetch_lists_when_pending {
            for collection in snapshot.collections.iter().filter(|c| c.can_browse) {
                let mut cursor = None;
                let mut seen = BTreeSet::new();
                loop {
                    check(cancelled)?;
                    let page = remote_read(
                        cancelled,
                        client.lists(
                            collection.id,
                            &api::CollectionListsQuery {
                                search: None,
                                cursor,
                                limit: Some(100),
                            },
                        ),
                    )
                    .await?;
                    for list in page
                        .items
                        .into_iter()
                        .filter(|l| l.kind == ids::CollectionListKind::MusicTracks)
                    {
                        let cached = previous.as_ref().and_then(|p| {
                            p.lists
                                .iter()
                                .find(|l| l.list.id == list.id && l.list.revision == list.revision)
                        });
                        snapshot
                            .lists
                            .push(cached.cloned().unwrap_or(api::CollectionListView {
                                list,
                                entries: ids::Page {
                                    items: Vec::new(),
                                    next_cursor: None,
                                },
                            }));
                    }
                    cursor = page.next_cursor.map(|c| c.parse()).transpose()?;
                    if let Some(c) = &cursor {
                        anyhow::ensure!(
                            seen.insert(*c) && seen.len() <= 10000,
                            "Invalid list pagination"
                        );
                    } else {
                        break;
                    }
                }
            }
        } else if let Some(prev) = previous {
            snapshot.lists = prev.lists;
        }
        check(cancelled)?;
        self.commit_refresh(key, epoch, snapshot, cancelled)
    }
    /// Album-open work; the manifest refresh never calls this method.
    pub async fn load_album(
        &self,
        key: ConnectionKey,
        item: ids::ItemId,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Album> {
        let client = self.cached_client(key)?;
        self.spawn_warm_playback_routes(key, &client);
        let started = std::time::Instant::now();
        let summary = loop {
            let summary = remote_read(cancelled, client.track_summary(item)).await?;
            if !summary.pending {
                break summary;
            }
            anyhow::ensure!(
                started.elapsed() < std::time::Duration::from_secs(20),
                "Album tracks are still updating; reopen or refresh to retry"
            );
            remote_read(cancelled, async {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                Ok(())
            })
            .await?;
        };
        check(cancelled)?;
        let id = item.to_string();
        let snapshot = self
            .display_snapshot(key)?
            .context("Refresh library first")?;
        let mut album = snapshot
            .library
            .albums
            .iter()
            .find(|album| album.id.item == id)
            .cloned()
            .context("Album no longer in library")?;
        if snapshot.track_revisions.get(&id) == Some(&summary.tracks_revision) {
            self.project_tracks(&mut album.tracks, true)?;
            return Ok(album);
        }
        let mut query = api::TrackPageQuery {
            revision: Some(summary.tracks_revision.clone()),
            ..Default::default()
        };
        let mut tracks = Vec::new();
        let mut coordinates = BTreeSet::new();
        loop {
            let page = remote_read(cancelled, client.track_page(item, &query)).await?;
            check(cancelled)?;
            anyhow::ensure!(
                !page.summary.pending && page.summary.tracks_revision == summary.tracks_revision,
                "Album changed; reopen to retry"
            );
            for row in page.items.iter().filter(|t| {
                t.primary_playback() && t.album_selection == api::MusicAlbumSelection::Included
            }) {
                if coordinates.insert((
                    row.capture_id,
                    row.source_representation_id,
                    row.track_position,
                )) {
                    let artist = snapshot
                        .library
                        .albums
                        .iter()
                        .find(|a| a.id.item == id)
                        .map(|a| a.artist.as_str())
                        .unwrap_or("");
                    tracks.push(remote_track(
                        key,
                        item,
                        *snapshot
                            .album_collections
                            .get(&id)
                            .context("Album collection missing")?,
                        artist,
                        row,
                    ));
                }
            }
            if let Some(cursor) = page.next_cursor {
                anyhow::ensure!(Some(cursor) > query.cursor, "Invalid track pagination");
                query.cursor = Some(cursor);
            } else {
                break;
            }
        }
        tracks.sort_by_key(|t| (t.disc, t.number));
        check(cancelled)?;
        let revision = summary.tracks_revision;
        self.put(
            "album_tracks",
            &format!("{}/{id}", connection_id(key)),
            &(revision.clone(), tracks.clone()),
        )?;
        self.loaded_tracks
            .lock()
            .unwrap()
            .insert((key, id.clone()), (revision.clone(), tracks.clone()));
        album.tracks = tracks.clone();
        if self.snapshot(key)?.is_some() {
            self.update_snapshot(key, |current| {
                check(cancelled)?;
                if let Some(row) = current
                    .library
                    .albums
                    .iter_mut()
                    .find(|row| row.id.item == id)
                {
                    row.tracks = tracks.clone();
                    current.track_revisions.insert(id.clone(), revision.clone());
                }
                Ok(())
            })?;
        }
        if let Some((_, stage)) = self.staged.lock().unwrap().get_mut(&key)
            && let Some(row) = stage
                .library
                .albums
                .iter_mut()
                .find(|row| row.id.item == id)
        {
            row.tracks = tracks;
            stage.track_revisions.insert(id, revision);
        }
        self.project_tracks(&mut album.tracks, true)?;
        Ok(album)
    }
    pub async fn load_list(
        &self,
        key: ConnectionKey,
        list: ids::CollectionListId,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<api::CollectionListView> {
        let snapshot = self.snapshot(key)?.context("Library unavailable")?;
        let index = snapshot
            .lists
            .iter()
            .position(|l| l.list.id == list)
            .context("List unavailable")?;
        let original_revision = snapshot.lists[index].list.revision;
        let client = self.cached_client(key)?;
        let value = remote_read(
            cancelled,
            client.list_snapshot(snapshot.lists[index].list.collection_id, list),
        )
        .await?;
        check(cancelled)?;
        self.update_snapshot(key, |snapshot| {
            check(cancelled)?;
            if let Some(row) = snapshot.lists.iter_mut().find(|l| l.list.id == list) {
                anyhow::ensure!(
                    row.list.revision == original_revision
                        || row.list.revision == value.list.revision,
                    "Playlist changed; reopen to retry"
                );
                *row = value.clone();
            }
            Ok(())
        })?;
        self.notify_availability(key);
        Ok(value)
    }
    pub fn list_tracks(&self, key: ConnectionKey, list: &api::CollectionListView) -> Vec<Track> {
        PlaylistTracks::new(key, list, &self.downloads().unwrap_or_default())
            .tracks_from(0)
            .collect()
    }
    /// Resolve a displayed entry without shifting positions past unavailable entries.
    pub fn list_track(
        &self,
        key: ConnectionKey,
        list: &api::CollectionListView,
        index: usize,
    ) -> Option<Track> {
        PlaylistTracks::new(key, list, &self.downloads().unwrap_or_default()).get(index)
    }
    pub async fn submit(&self, command: ListCommand) -> Result<api::CollectionListSummary> {
        self.put("command", &command.receipt, &command)?;
        let client = self.cached_client(command.key)?;
        let result = if let Some(create) = &command.create {
            client
                .create_list(command.collection, create, &command.receipt)
                .await?
        } else {
            client
                .update_list(
                    command.collection,
                    command.list.context("Missing list")?,
                    command.update.as_ref().context("Missing change")?,
                    &command.receipt,
                )
                .await?
        };
        self.db.lock().unwrap().execute(
            "DELETE FROM records WHERE kind='command' AND id=?",
            [command.receipt],
        )?;
        Ok(result)
    }
    pub fn discard_commands(&self, key: ConnectionKey) -> Result<()> {
        for c in self.pending_commands(key)? {
            self.db.lock().unwrap().execute(
                "DELETE FROM records WHERE kind='command' AND id=?",
                [c.receipt],
            )?;
        }
        Ok(())
    }
    pub fn pending_commands(&self, key: ConnectionKey) -> Result<Vec<ListCommand>> {
        Ok(self
            .all::<ListCommand>("command")?
            .into_iter()
            .filter(|c| c.key == key)
            .collect())
    }
    fn retained_download(&self, remote: &RemoteTrack) -> Result<Option<Download>> {
        let matches = |d: &Download| {
            d.status == DownloadStatus::Complete
                && d.remote.key == remote.key
                && d.remote.collection == remote.collection
                && d.remote.capture == remote.capture
                && d.remote.source == remote.source
                && d.remote.position == remote.position
        };
        let version = {
            let cache = self.completed_downloads_cache.lock().unwrap();
            if let Some(cached) = cache.1.as_ref() {
                return Ok(cached.iter().find(|d| matches(d)).cloned());
            }
            cache.0
        };
        let completed: Vec<Download> = self
            .downloads()?
            .into_iter()
            .filter(|d| d.status == DownloadStatus::Complete)
            .collect();
        let found = completed.iter().find(|d| matches(d)).cloned();
        let mut cache = self.completed_downloads_cache.lock().unwrap();
        if cache.0 == version {
            cache.1 = Some(completed);
        }
        Ok(found)
    }
    pub fn downloaded(&self, track: &Track) -> bool {
        parse_remote(track)
            .ok()
            .and_then(|r| self.retained_download(&r).ok().flatten())
            .is_some()
    }
    pub fn can_play(&self, track: &Track) -> bool {
        if self.downloaded(track) {
            return true;
        }
        let Ok(remote) = parse_remote(track) else {
            return false;
        };
        self.cached_client(remote.key).is_ok()
            && playback::online_availability(&remote) == amp_core::Availability::Available
    }
    pub fn downloads(&self) -> Result<Vec<Download>> {
        self.all("download")
    }
    pub fn budget(&self) -> Result<u64> {
        Ok(self
            .get("setting", "budget")?
            .unwrap_or(10 * 1024 * 1024 * 1024))
    }
    pub fn set_budget(&self, bytes: u64) -> Result<()> {
        self.put("setting", "budget", &bytes)
    }
    pub fn cancel_downloads(&self) -> Result<()> {
        // Stop the transfer before waiting for persistence. The same database lock
        // orders cancellation against reservation and final completion writes.
        self.downloads_cancel.store(true, Ordering::Release);
        if let Some(token) = self.download_token.lock().unwrap().as_ref() {
            token.cancel()
        }
        let mut db = self.db.lock().unwrap();
        let transaction = db.transaction()?;
        let mut pending = Vec::new();
        {
            let mut stmt =
                transaction.prepare("SELECT value FROM records WHERE kind='download'")?;
            for row in stmt.query_map([], |r| r.get::<_, String>(0))? {
                let mut record: Download = serde_json::from_str(&row?)?;
                if record.status == DownloadStatus::Pending {
                    record.status = DownloadStatus::Cancelled;
                    record.error = Some("Download cancelled".into());
                    pending.push(record);
                }
            }
        }
        for record in pending {
            transaction.execute(
                "UPDATE records SET value=?1 WHERE kind='download' AND id=?2",
                params![serde_json::to_string(&record)?, record.id],
            )?;
        }
        transaction.commit()?;
        self.invalidate_downloads_cache();
        Ok(())
    }
    pub fn reset_download_cancel(&self) {
        self.downloads_cancel.store(false, Ordering::Release)
    }
    pub fn schedule(&self, tracks: &[Track]) -> Result<()> {
        let mut planned = Vec::new();
        for track in tracks {
            let remote = parse_remote(track)?;
            let Some(audio) = remote.audio.as_ref() else {
                continue;
            };
            let api::MusicTrackAvailabilityState::Available { length, digest, .. } = &audio.state
            else {
                continue;
            };
            if digest.algorithm != ids::HashAlgorithm::Sha256 {
                bail!("Unsupported download digest")
            }
            let id = download_id(&remote)?;
            planned.push(Download {
                id,
                track: track.clone(),
                remote: remote.clone(),
                bytes: length.0,
                status: DownloadStatus::Pending,
                error: None,
                digest: digest.hex.clone(),
            });
        }
        if planned.is_empty() {
            bail!("No prepared tracks to download")
        }
        let mut db = self.db.lock().unwrap();
        let transaction = db.transaction()?;
        if self.downloads_cancel.load(Ordering::Acquire) {
            bail!("Download cancelled")
        }
        use rusqlite::OptionalExtension;
        let mut existing = std::collections::BTreeMap::new();
        {
            let mut stmt =
                transaction.prepare("SELECT value FROM records WHERE kind='download'")?;
            for row in stmt.query_map([], |r| r.get::<_, String>(0))? {
                let d: Download = serde_json::from_str(&row?)?;
                existing.insert(d.id.clone(), d);
            }
        }
        for record in planned {
            if existing
                .get(&record.id)
                .is_none_or(|d| d.status != DownloadStatus::Complete)
            {
                existing.insert(record.id.clone(), record);
            }
        }
        let total = existing.values().try_fold(0u64, |n, d| {
            n.checked_add(d.reserved_bytes())
                .context("Download size overflow")
        })?;
        let budget: Option<String> = transaction
            .query_row(
                "SELECT value FROM records WHERE kind='setting' AND id='budget'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        let budget = budget
            .map(|s| serde_json::from_str::<u64>(&s))
            .transpose()?
            .unwrap_or(10 * 1024 * 1024 * 1024);
        if total > budget {
            bail!("Download budget full; remove downloads or raise the limit")
        }
        for record in existing.values() {
            transaction.execute("INSERT INTO records VALUES ('download',?1,?2) ON CONFLICT(kind,id) DO UPDATE SET value=excluded.value",params![record.id,serde_json::to_string(record)?])?;
        }
        if fs2::available_space(&self.root)?
            < existing
                .values()
                .filter(|d| d.status == DownloadStatus::Pending)
                .map(|d| d.bytes)
                .sum::<u64>()
                .saturating_add(256 * 1024 * 1024)
        {
            bail!("Insufficient free disk space; leave at least 256 MiB available")
        }
        transaction.commit()?;
        self.invalidate_downloads_cache();
        Ok(())
    }
    pub fn download(&self, track: Track) -> Result<()> {
        if self.downloads_cancel.load(Ordering::Acquire) {
            bail!("Download cancelled")
        };
        let remote = parse_remote(&track)?;
        let audio = remote.audio.as_ref().context("No prepared audio")?;
        let api::MusicTrackAvailabilityState::Available { length, digest, .. } = &audio.state
        else {
            bail!("Audio needs preparation")
        };
        if digest.algorithm != ids::HashAlgorithm::Sha256 {
            bail!("Unsupported download digest")
        };
        let id = download_id(&remote)?;
        let record = Download {
            id: id.clone(),
            track,
            remote: remote.clone(),
            bytes: length.0,
            status: DownloadStatus::Pending,
            error: None,
            digest: digest.hex.clone(),
        };
        // Serialize reservation with every other admission; explicit downloads are never evicted.
        {
            let db = self.db.lock().unwrap();
            if self.downloads_cancel.load(Ordering::Acquire) {
                bail!("Download cancelled")
            }
            use rusqlite::OptionalExtension;
            let old: Option<String> = db
                .query_row(
                    "SELECT value FROM records WHERE kind='download' AND id=?",
                    [&id],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(old) = old {
                let old: Download = serde_json::from_str(&old)?;
                if old.status == DownloadStatus::Complete {
                    return Ok(());
                }
            }
            let mut stmt =
                db.prepare("SELECT value FROM records WHERE kind='download' AND id<>?")?;
            let mut total = record.bytes;
            for value in stmt.query_map([&id], |r| r.get::<_, String>(0))? {
                let d: Download = serde_json::from_str(&value?)?;
                total = total
                    .checked_add(d.reserved_bytes())
                    .context("Download size overflow")?;
            }
            let budget: Option<String> = db
                .query_row(
                    "SELECT value FROM records WHERE kind='setting' AND id='budget'",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            let budget = budget
                .map(|s| serde_json::from_str::<u64>(&s))
                .transpose()?
                .unwrap_or(10 * 1024 * 1024 * 1024);
            if total > budget {
                bail!("Download budget full; remove downloads or raise the limit")
            }
            db.execute("INSERT INTO records VALUES ('download',?1,?2) ON CONFLICT(kind,id) DO UPDATE SET value=excluded.value",params![id,serde_json::to_string(&record)?])?;
        }
        let temp = self.root.join("audio").join(format!("{id}.part"));
        let result = (|| -> Result<()> {
            let client = self.cached_client(remote.key)?;
            let api::MusicTrackAvailabilityState::Available {
                representation_id,
                file_index,
                ..
            } = &audio.state
            else {
                unreachable!()
            };
            let cancel = MediaCancellation::default();
            *self.download_token.lock().unwrap() = Some(cancel.clone());
            if self.downloads_cancel.load(Ordering::Acquire) {
                cancel.cancel();
                bail!("Download cancelled")
            };
            let mut reader = client.media_reader(
                remote.item,
                *representation_id,
                *file_index,
                cancel.clone(),
            )?;
            if reader.length() != record.bytes {
                bail!("Media length changed")
            }
            let mut file = std::fs::File::create(&temp)?;
            let mut hash = Sha256::new();
            let mut buffer = [0; 65536];
            let mut read = 0u64;
            loop {
                if self.downloads_cancel.load(Ordering::Acquire) {
                    cancel.cancel();
                    bail!("Download cancelled")
                }
                let n = reader.read(&mut buffer)?;
                if n == 0 {
                    break;
                }
                read += n as u64;
                if read > record.bytes {
                    bail!("Oversized download")
                }
                hash.update(&buffer[..n]);
                file.write_all(&buffer[..n])?;
            }
            if read != record.bytes || hex::encode(hash.finalize()) != record.digest {
                bail!("Download integrity check failed")
            }
            if self.downloads_cancel.load(Ordering::Acquire) {
                bail!("Download cancelled")
            }
            file.sync_all()?;
            std::fs::rename(&temp, self.root.join("audio").join(&id))?;
            Ok(())
        })();
        *self.download_token.lock().unwrap() = None;
        self.finish_download(record, &temp, result)?;
        self.notify_availability(remote.key);
        Ok(())
    }
    fn finish_download(&self, mut record: Download, temp: &Path, result: Result<()>) -> Result<()> {
        // Cancellation and successful completion linearize under this lock. If
        // cancellation won, even a just-renamed file must not become complete.
        let db = self.db.lock().unwrap();
        let result = if self.downloads_cancel.load(Ordering::Acquire) {
            record.status = DownloadStatus::Cancelled;
            Err(anyhow::anyhow!("Download cancelled"))
        } else {
            record.status = if result.is_ok() {
                DownloadStatus::Complete
            } else {
                DownloadStatus::Failed
            };
            result
        };
        record.error = result.as_ref().err().map(ToString::to_string);
        if result.is_err() {
            let _ = std::fs::remove_file(temp);
            let _ = std::fs::remove_file(self.root.join("audio").join(&record.id));
        }
        db.execute("INSERT INTO records VALUES ('download',?1,?2) ON CONFLICT(kind,id) DO UPDATE SET value=excluded.value",params![record.id,serde_json::to_string(&record)?])?;
        drop(db);
        self.invalidate_downloads_cache();
        result
    }
    pub fn remove_download(&self, track: &Track) -> Result<()> {
        let remote = parse_remote(track)?;
        let id = self
            .retained_download(&remote)?
            .map(|d| d.id)
            .map(Ok)
            .unwrap_or_else(|| download_id(&remote))?;
        self.remove_download_id(&id, remote.key)
    }
    fn remove_download_id(&self, id: &str, key: ConnectionKey) -> Result<()> {
        for path in [
            self.root.join("audio").join(id),
            self.root.join("audio").join(format!("{id}.part")),
        ] {
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        self.db
            .lock()
            .unwrap()
            .execute("DELETE FROM records WHERE kind='download' AND id=?", [id])?;
        self.invalidate_downloads_cache();
        self.notify_availability(key);
        Ok(())
    }
}
fn remote_track(
    key: ConnectionKey,
    item: ids::ItemId,
    collection: ids::CollectionId,
    artist: &str,
    row: &api::MusicTrackAvailability,
) -> Track {
    let remote = RemoteTrack {
        key,
        item,
        collection,
        source: row.source_representation_id,
        capture: row.capture_id,
        position: row.track_position,
        audio: Some(row.clone()),
    };
    Track {
        scan_status: None,
        blocked_reason: None,
        availability: match row.state {
            api::MusicTrackAvailabilityState::Available { .. } => amp_core::Availability::Available,
            api::MusicTrackAvailabilityState::Preparing => amp_core::Availability::Preparing,
            _ => amp_core::Availability::Unavailable,
        },
        source: Some(amp_core::SourceCoordinates {
            connection: connection_id(key),
            collection: collection.to_string(),
            item: item.to_string(),
            capture: row.capture_id.to_string(),
            representation: row.source_representation_id.to_string(),
            track: row.track_position,
        }),
        id: ItemId {
            library: connection_id(key),
            provider: "collector".into(),
            item: format!(
                "{item}/{}/{}/{}",
                row.capture_id, row.source_representation_id, row.track_position
            ),
        },
        title: row.title.clone(),
        artist: artist.into(),
        number: row.display_position.unwrap_or(row.track_position).into(),
        disc: row.disc_position.unwrap_or(1).into(),
        duration_seconds: row.frame_count.0 as f64 / f64::from(row.sample_rate()),
        access: MediaAccess::Managed {
            provider: "collector".into(),
            item: serde_json::to_string(&remote).expect("serializable remote track"),
        },
    }
}
fn parse_remote(track: &Track) -> Result<RemoteTrack> {
    match &track.access {
        MediaAccess::Managed { provider, item } if provider == "collector" => {
            Ok(serde_json::from_str(item)?)
        }
        _ => bail!("Not a Collector track"),
    }
}
fn download_id(remote: &RemoteTrack) -> Result<String> {
    let audio = remote.audio.as_ref().context("No audio metadata")?;
    let api::MusicTrackAvailabilityState::Available {
        representation_id,
        file_index,
        digest,
        ..
    } = &audio.state
    else {
        bail!("No prepared audio")
    };
    Ok(hex::encode(Sha256::digest(
        format!(
            "{}/{}/{}/{}/{}/{representation_id}/{file_index}/{}",
            connection_id(remote.key),
            remote.collection,
            remote.item,
            remote.capture,
            remote.source,
            digest.hex
        )
        .as_bytes(),
    )))
}
struct CachedReader {
    file: std::fs::File,
    length: u64,
    cancellation: MediaCancellation,
}
impl Read for CachedReader {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        if self.cancellation.is_cancelled() {
            return Err(std::io::Error::other("Playback cancelled"));
        };
        use std::io::Seek;
        let position = self.file.stream_position()?;
        let wanted = bytes
            .len()
            .min(self.length.saturating_sub(position) as usize);
        if wanted == 0 {
            return Ok(0);
        }
        let count = self.file.read(&mut bytes[..wanted])?;
        if count == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "Downloaded audio ended before its recorded length",
            ));
        }
        Ok(count)
    }
}
impl std::io::Seek for CachedReader {
    fn seek(&mut self, position: std::io::SeekFrom) -> std::io::Result<u64> {
        if self.cancellation.is_cancelled() {
            return Err(std::io::Error::other("Playback cancelled"));
        };
        self.file.seek(position)
    }
}
impl Drop for CachedReader {
    fn drop(&mut self) {
        self.cancellation.cancel()
    }
}
impl Adapter {
    fn media_cancellation(&self, key: ConnectionKey) -> MediaCancellation {
        let cancellation = MediaCancellation::default();
        let mut media = self.media.lock().unwrap();
        media.retain(|(_, c)| !c.is_cancelled());
        media.push((key, cancellation.clone()));
        cancellation
    }
}
impl amp_audio::MediaResolver for Adapter {
    fn resolve(&self, track: &Track) -> Result<amp_audio::ByteSource> {
        playback::record_connection(false);
        let remote = parse_remote(track)?;
        let cancellation = self.media_cancellation(remote.key);
        if let Some(record) = self.retained_download(&remote)? {
            let file = std::fs::File::open(self.root.join("audio").join(&record.id))?;
            let length = file.metadata()?.len();
            if length != record.bytes {
                bail!(
                    "Downloaded audio has a different recorded length; remove and download again"
                );
            }
            return Ok(amp_audio::ByteSource::new(
                CachedReader {
                    file,
                    cancellation,
                    length,
                },
                record
                    .remote
                    .audio
                    .as_ref()
                    .map(|audio| media_hint(Some(length), &audio.state))
                    .unwrap_or_else(|| amp_audio::MediaHint::new(Some(length), None, None)),
            ));
        }
        // The shared client prefers pinned private media, then advertised direct
        // HTTPS with scoped grants. It owns retries and public fallback policy;
        // the enrolled account and offline-cache identity stay unchanged.
        let client = self.cached_client(remote.key)?;
        let audio = remote
            .audio
            .as_ref()
            .context("Track media information is missing; reopen the album")?;
        let api::MusicTrackAvailabilityState::Available {
            representation_id,
            file_index,
            length,
            ..
        } = &audio.state
        else {
            bail!("Track is preparing or unavailable")
        };
        let reader = client
            .media_reader(
                remote.item,
                *representation_id,
                *file_index,
                cancellation.clone(),
            )
            .map_err(anyhow::Error::from)
            .inspect_err(|error| {
                playback::record_connection(
                    !cancellation.is_cancelled() && playback::is_connection_error(error),
                )
            })?;
        Ok(amp_audio::ByteSource::new(
            RecordedReader {
                reader,
                cancellation,
            },
            media_hint(Some(length.0), &audio.state),
        ))
    }
    fn open(&self, track: &Track) -> Result<amp_audio::MediaInput> {
        self.open_at(track, std::time::Duration::ZERO)
    }
    fn open_at(
        &self,
        track: &Track,
        position: std::time::Duration,
    ) -> Result<amp_audio::MediaInput> {
        playback::record_connection(false);
        let remote = parse_remote(track)?;
        if self.retained_download(&remote)?.is_none()
            && let Some(input) = self.open_stream(&remote, self.playback_format()?, position)?
        {
            return Ok(input);
        }
        self.resolve(track).map(amp_audio::MediaInput::Encoded)
    }
    fn cancel(&self) {
        for (_, token) in self.media.lock().unwrap().drain(..) {
            token.cancel()
        }
    }
    fn connection_lost(&self, _track: &Track) -> bool {
        playback::connection_lost()
    }
}

/// Records each outcome of collector-client's range reader for
/// [`amp_audio::MediaResolver::connection_lost`]; its own retries stay in place.
struct RecordedReader<R> {
    reader: R,
    cancellation: MediaCancellation,
}
impl<R> RecordedReader<R> {
    fn record<T>(&self, result: std::io::Result<T>) -> std::io::Result<T> {
        playback::record_connection(
            !self.cancellation.is_cancelled()
                && result
                    .as_ref()
                    .err()
                    .is_some_and(playback::io_connection_error),
        );
        result
    }
}
impl<R: Read> Read for RecordedReader<R> {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        let result = self.reader.read(bytes);
        self.record(result)
    }
}
impl<R: std::io::Seek> std::io::Seek for RecordedReader<R> {
    fn seek(&mut self, position: std::io::SeekFrom) -> std::io::Result<u64> {
        let result = self.reader.seek(position);
        self.record(result)
    }
}

fn media_hint(
    length: Option<u64>,
    state: &api::MusicTrackAvailabilityState,
) -> amp_audio::MediaHint {
    let media_type = match state {
        api::MusicTrackAvailabilityState::Available { media_type, .. } => Some(media_type.as_str()),
        _ => None,
    };
    let extension = match media_type {
        Some("audio/flac") => Some("flac"),
        Some("audio/mpeg") => Some("mp3"),
        _ => None,
    };
    amp_audio::MediaHint::new(length, extension, media_type)
}

async fn remote_read<T>(
    cancelled: &dyn Fn() -> bool,
    request: impl std::future::Future<Output = ids::Result<T>>,
) -> Result<T> {
    tokio::select! {
        result=request => Ok(result?),
        _=async { loop { if cancelled() {break;} tokio::time::sleep(std::time::Duration::from_millis(20)).await; } } => bail!("Cancelled"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_store_is_a_real_platform_backend() {
        // keyring falls back to a non-persistent mock store when no backend
        // feature matches the target. Opening an entry does not touch the store.
        credential_entry("backend-check").expect("credential store backend");
    }

    /// Writes to the user's real credential store; run with `--ignored`.
    #[test]
    #[ignore = "uses the system credential store"]
    fn credential_store_round_trips_between_entries() {
        let account = format!("test/{}", uuid::Uuid::new_v4());
        credential_entry(&account)
            .unwrap()
            .set_password("secret")
            .unwrap();
        // A separate entry must see the value, as Keychain::entry creates one per call.
        let read = credential_entry(&account).unwrap().get_password();
        credential_entry(&account)
            .unwrap()
            .delete_credential()
            .unwrap();
        assert_eq!(read.unwrap(), "secret");
        assert!(matches!(
            credential_entry(&account).unwrap().get_password(),
            Err(keyring::Error::NoEntry)
        ));
    }

    #[derive(Default)]
    struct MemorySecrets(Mutex<Vec<EnrolledCredential>>);
    impl NativeCredentialStorage for MemorySecrets {
        fn save(&self, c: &EnrolledCredential) -> ids::Result<()> {
            self.0.lock().unwrap().push(c.clone());
            Ok(())
        }
        fn load(&self, key: ConnectionKey) -> ids::Result<Option<EnrolledCredential>> {
            Ok(self
                .0
                .lock()
                .unwrap()
                .iter()
                .rev()
                .find(|c| c.server_id == key.server_id && c.user_id == Some(key.user_id))
                .cloned())
        }
        fn remove(&self, key: ConnectionKey) -> ids::Result<()> {
            self.0
                .lock()
                .unwrap()
                .retain(|c| c.server_id != key.server_id || c.user_id != Some(key.user_id));
            Ok(())
        }
        fn load_legacy(&self, _: ids::ServerId) -> ids::Result<Option<EnrolledCredential>> {
            Ok(None)
        }
        fn remove_legacy(&self, _: ids::ServerId) -> ids::Result<()> {
            Ok(())
        }
    }
    fn key() -> ConnectionKey {
        ConnectionKey {
            server_id: ids::ServerId::new(),
            user_id: ids::UserId::new(),
        }
    }
    #[test]
    fn cleared_selection_can_be_read_and_restored_after_reopening() {
        let root = tempfile::tempdir().unwrap();
        let secrets = Arc::new(MemorySecrets::default());
        let adapter = Adapter::with_credentials(root.path(), secrets.clone()).unwrap();
        let key = key();
        assert_eq!(adapter.selected().unwrap(), None);
        adapter.select(Some(key)).unwrap();
        assert_eq!(adapter.selected().unwrap(), Some(key));
        adapter.select(None).unwrap();
        assert_eq!(adapter.selected().unwrap(), None);
        drop(adapter);
        let adapter = Adapter::with_credentials(root.path(), secrets).unwrap();
        assert_eq!(adapter.selected().unwrap(), None);
        adapter.select(Some(key)).unwrap();
        assert_eq!(adapter.selected().unwrap(), Some(key));
    }
    #[test]
    fn playback_format_defaults_to_high_bandwidth_and_keeps_the_last_valid_setting() {
        let root = tempfile::tempdir().unwrap();
        let secrets = Arc::new(MemorySecrets::default());
        let adapter = Adapter::with_credentials(root.path(), secrets.clone()).unwrap();
        assert_eq!(
            adapter.playback_format().unwrap(),
            PlaybackFormat::HighBandwidth
        );
        let format = PlaybackFormat::LowBandwidth { bitrate_kbps: 113 };
        adapter
            .put(
                "settings",
                "playback-format",
                &serde_json::json!({"opus": {"bitrate_kbps": 113}}),
            )
            .unwrap();
        assert_eq!(adapter.playback_format().unwrap(), format);
        adapter.set_playback_format(format).unwrap();
        for bitrate_kbps in [5, 257] {
            assert!(
                adapter
                    .set_playback_format(PlaybackFormat::LowBandwidth { bitrate_kbps })
                    .is_err()
            );
        }
        drop(adapter);
        let adapter = Adapter::with_credentials(root.path(), secrets).unwrap();
        assert_eq!(adapter.playback_format().unwrap(), format);
    }
    fn track(key: ConnectionKey, data: &[u8]) -> Track {
        let row = api::MusicTrackAvailability {
            can_stream_original: false,
            album_selection: api::MusicAlbumSelection::Included,
            display_position: None,
            audio_format: None,
            capture_id: ids::CaptureId::new(),
            source_label: "fixture".into(),
            disc_position: Some(1),
            source_representation_id: ids::RepresentationId::new(),
            track_position: 1,
            start_frame: ids::PcmFrame(0),
            frame_count: ids::PcmFrame(588),
            title: "Fixture".into(),
            profile: Some(ids::ConversionProfile::Flac),
            state: api::MusicTrackAvailabilityState::Available {
                representation_id: ids::RepresentationId::new(),
                file_id: ids::PackageFileId::new(),
                file_index: 0,
                length: ids::ByteLength(data.len() as u64),
                media_type: "audio/flac".into(),
                digest: ids::Digest::sha256(data),
            },
            can_prepare: false,
        };
        remote_track(
            key,
            ids::ItemId::new(),
            ids::CollectionId::new(),
            "Artist",
            &row,
        )
    }
    #[test]
    fn list_track_positions_include_unavailable_entries_and_repeated_tracks() {
        let root = tempfile::tempdir().unwrap();
        let adapter =
            Adapter::with_credentials(root.path(), Arc::new(MemorySecrets::default())).unwrap();
        let key = key();
        let first = track(key, b"first");
        let second = track(key, b"second");
        let remote = parse_remote(&first).unwrap();
        let entry = |track: Option<&Track>, position| {
            let remote = track.map(|t| parse_remote(t).unwrap());
            api::PresentedListEntry {
                source: None,
                audio: remote.as_ref().and_then(|r| r.audio.clone()),
                id: ids::ListEntryId::new(),
                position,
                item_id: remote.map(|r| r.item),
                title: "Track".into(),
                album: None,
                artist: None,
                disc_position: None,
                track_position: None,
                artwork: None,
                availability: api::ListEntryAvailability::Entry,
            }
        };
        let mut list = api::CollectionListView {
            list: api::CollectionListSummary {
                id: ids::CollectionListId::new(),
                collection_id: remote.collection,
                revision: ids::Revision(1),
                name: "Playlist".into(),
                kind: ids::CollectionListKind::MusicTracks,
                entry_count: 5,
                can_edit: true,
            },
            entries: ids::Page {
                items: vec![
                    entry(None, 0),
                    entry(Some(&first), 1),
                    entry(None, 2),
                    entry(Some(&second), 3),
                    entry(Some(&first), 4),
                ],
                next_cursor: None,
            },
        };
        assert!(adapter.list_track(key, &list, 0).is_none());
        assert!(adapter.list_track(key, &list, 2).is_none());
        assert!(adapter.list_track(key, &list, 5).is_none());
        let resolved = adapter.list_tracks(key, &list);
        assert_eq!(resolved.len(), 3);
        assert_eq!(
            adapter.list_track(key, &list, 3).unwrap().id,
            resolved[1].id
        );
        assert_eq!(
            adapter.list_track(key, &list, 4).unwrap().id,
            resolved[0].id
        );
        assert_eq!(resolved[0].id, resolved[2].id);
        assert_ne!(resolved[0].id, resolved[1].id);

        let historical = &mut list.entries.items[4];
        historical.audio = None;
        historical.source = Some(ids::ListTarget::MusicTrack {
            item_id: remote.item,
            capture_id: remote.capture,
            source_representation_id: remote.source,
            track_position: remote.position,
        });
        adapter.schedule(std::slice::from_ref(&first)).unwrap();
        let mut download = adapter.downloads().unwrap().pop().unwrap();
        let pending = [download.clone()];
        assert!(PlaylistTracks::new(key, &list, &pending).get(4).is_none());
        download.status = DownloadStatus::Complete;
        let mut unrelated = download.clone();
        unrelated.remote.item = ids::ItemId::new();
        let mismatched_item = [unrelated];
        assert!(
            PlaylistTracks::new(key, &list, &mismatched_item)
                .get(4)
                .is_none()
        );
        let inventory = [download];
        let other_account = ConnectionKey {
            user_id: ids::UserId::new(),
            ..key
        };
        assert!(
            PlaylistTracks::new(other_account, &list, &inventory)
                .get(4)
                .is_none()
        );
        let playable = PlaylistTracks::new(key, &list, &inventory).get(4).unwrap();
        assert_eq!(playable.id, first.id);
        assert_eq!(playable.availability, amp_core::Availability::Downloaded);
    }
    #[test]
    fn snapshots_isolate_servers_accounts_and_survive_restart() {
        let root = tempfile::tempdir().unwrap();
        let secrets = Arc::new(MemorySecrets::default());
        let a = Adapter::with_credentials(root.path(), secrets.clone()).unwrap();
        let first = key();
        let second = ConnectionKey {
            server_id: first.server_id,
            user_id: ids::UserId::new(),
        };
        let third = ConnectionKey {
            server_id: ids::ServerId::new(),
            user_id: first.user_id,
        };
        for (key, name) in [(first, "one"), (second, "two"), (third, "three")] {
            let snapshot = Snapshot {
                library: Library {
                    scan: None,
                    id: connection_id(key),
                    root: name.into(),
                    ..Default::default()
                },
                collections: vec![],
                lists: vec![],
                artwork: Default::default(),
                album_collections: Default::default(),
                album_revisions: Default::default(),
                track_revisions: Default::default(),
                artwork_descriptors: Default::default(),
                summaries_pending: false,
                updated: 7,
            };
            a.put("snapshot", &connection_id(key), &snapshot).unwrap();
        }
        a.select(Some(second)).unwrap();
        drop(a);
        let a = Adapter::with_credentials(root.path(), secrets).unwrap();
        assert_eq!(a.selected().unwrap(), Some(second));
        assert_eq!(a.snapshot(first).unwrap().unwrap().library.root, "one");
        assert_eq!(a.snapshot(second).unwrap().unwrap().library.root, "two");
        assert_eq!(a.snapshot(third).unwrap().unwrap().library.root, "three");
    }
    #[test]
    fn download_scope_reservation_is_atomic_durable_and_never_evicts() {
        let root = tempfile::tempdir().unwrap();
        let a = Adapter::with_credentials(root.path(), Arc::new(MemorySecrets::default())).unwrap();
        let t = track(key(), b"1234");
        let other = track(key(), b"12345");
        a.set_budget(8).unwrap();
        assert!(a.schedule(&[t.clone(), other.clone()]).is_err());
        assert!(a.downloads().unwrap().is_empty());
        a.schedule(std::slice::from_ref(&t)).unwrap();
        assert_eq!(a.downloads().unwrap()[0].status, DownloadStatus::Pending);
        assert!(a.schedule(&[other]).is_err());
        assert_eq!(a.downloads().unwrap().len(), 1);
        a.remove_download(&t).unwrap();
        assert!(a.downloads().unwrap().is_empty());
    }
    #[test]
    fn clearing_a_failed_download_record_keeps_other_saved_audio_for_the_same_track() {
        let root = tempfile::tempdir().unwrap();
        let a = Adapter::with_credentials(root.path(), Arc::new(MemorySecrets::default())).unwrap();
        let saved = track(key(), b"saved");
        let mut failed = saved.clone();
        let mut remote = parse_remote(&saved).unwrap();
        let api::MusicTrackAvailabilityState::Available { digest, .. } =
            &mut remote.audio.as_mut().unwrap().state
        else {
            unreachable!()
        };
        *digest = ids::Digest::sha256(b"other");
        failed.access = MediaAccess::Managed {
            provider: "collector".into(),
            item: serde_json::to_string(&remote).unwrap(),
        };
        a.schedule(std::slice::from_ref(&saved)).unwrap();
        let mut record = a.downloads().unwrap().pop().unwrap();
        record.status = DownloadStatus::Complete;
        std::fs::write(a.root.join("audio").join(&record.id), b"saved").unwrap();
        a.put("download", &record.id, &record).unwrap();
        assert!(a.download(failed.clone()).is_err());
        assert_eq!(a.downloads().unwrap().len(), 2);

        amp_app::downloads::Backend::remove_record(a.as_ref(), &failed).unwrap();
        let remaining = a.downloads().unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, record.id);
        assert!(a.downloaded(&saved));
    }

    #[test]
    fn cancelled_and_failed_downloads_release_capacity_and_retry_reserves_it_again() {
        let root = tempfile::tempdir().unwrap();
        let a = Adapter::with_credentials(root.path(), Arc::new(MemorySecrets::default())).unwrap();
        a.set_budget(8).unwrap();
        let cancelled = track(key(), b"12345678");
        let failed = track(key(), b"abcdefgh");
        let replacement = track(key(), b"87654321");
        a.schedule(std::slice::from_ref(&cancelled)).unwrap();
        a.cancel_downloads().unwrap();
        a.reset_download_cancel();

        // There are no enrolled credentials, so this admitted transfer fails.
        assert!(a.download(failed.clone()).is_err());
        a.schedule(std::slice::from_ref(&replacement)).unwrap();
        assert!(a.schedule(std::slice::from_ref(&cancelled)).is_err());
        let records = a.downloads().unwrap();
        for (track, expected) in [
            (&cancelled, DownloadStatus::Cancelled),
            (&failed, DownloadStatus::Failed),
            (&replacement, DownloadStatus::Pending),
        ] {
            assert_eq!(
                records
                    .iter()
                    .find(|d| d.track.id == track.id)
                    .unwrap()
                    .status,
                expected
            );
        }
        a.remove_download(&replacement).unwrap();
        a.schedule(std::slice::from_ref(&cancelled)).unwrap();
        assert_eq!(
            amp_app::downloads::Backend::pending(a.as_ref()).unwrap()[0].id,
            cancelled.id
        );
    }

    #[test]
    fn cancellation_is_durable_for_the_whole_batch_and_late_completion_cannot_revive_it() {
        let root = tempfile::tempdir().unwrap();
        let secrets = Arc::new(MemorySecrets::default());
        let a = Adapter::with_credentials(root.path(), secrets.clone()).unwrap();
        let complete = track(key(), b"complete");
        let active = track(key(), b"active");
        let tail = track(key(), b"tail");
        a.schedule(&[complete.clone(), active.clone(), tail.clone()])
            .unwrap();
        let mut completed = a
            .downloads()
            .unwrap()
            .into_iter()
            .find(|d| d.track.id == complete.id)
            .unwrap();
        completed.status = DownloadStatus::Complete;
        a.put("download", &completed.id, &completed).unwrap();
        let active_record = a
            .downloads()
            .unwrap()
            .into_iter()
            .find(|d| d.track.id == active.id)
            .unwrap();
        // A successful transfer that has just renamed its file still loses to an
        // earlier cancel, and must neither revive its record nor leave an orphan.
        let final_path = a.root.join("audio").join(&active_record.id);
        std::fs::write(&final_path, b"active").unwrap();
        a.cancel_downloads().unwrap();
        assert!(
            a.finish_download(active_record, &root.path().join("unused.part"), Ok(()))
                .is_err()
        );
        assert!(!final_path.exists());
        assert!(a.download(tail.clone()).is_err());
        drop(a);
        let a = Adapter::with_credentials(root.path(), secrets).unwrap();
        let records = a.downloads().unwrap();
        assert_eq!(
            records
                .iter()
                .filter(|d| d.status == DownloadStatus::Cancelled)
                .count(),
            2
        );
        assert_eq!(
            records
                .iter()
                .filter(|d| d.status == DownloadStatus::Complete)
                .count(),
            1
        );
        assert!(
            amp_app::downloads::Backend::pending(a.as_ref())
                .unwrap()
                .is_empty()
        );
        // Only an explicit retry schedules cancelled work again.
        a.reset_download_cancel();
        a.schedule(std::slice::from_ref(&tail)).unwrap();
        assert_eq!(
            amp_app::downloads::Backend::pending(a.as_ref())
                .unwrap()
                .len(),
            1
        );
    }
    #[test]
    fn offline_playback_uses_recorded_length_without_whole_file_verification() {
        use amp_audio::MediaResolver;
        let root = tempfile::tempdir().unwrap();
        let a = Adapter::with_credentials(root.path(), Arc::new(MemorySecrets::default())).unwrap();
        let data = b"downloaded fixture bytes";
        let t = track(key(), data);
        a.schedule(std::slice::from_ref(&t)).unwrap();
        let mut d = a.downloads().unwrap().pop().unwrap();
        std::fs::write(a.root.join("audio").join(&d.id), data).unwrap();
        d.status = DownloadStatus::Complete;
        a.put("download", &d.id, &d).unwrap();
        let mut reader = a.resolve(&t).unwrap();
        let mut actual = vec![];
        reader.reader_mut().read_to_end(&mut actual).unwrap();
        assert_eq!(actual, data);
        // Same-length changes are consumed directly; playback is not an integrity scan.
        let changed = vec![b'x'; data.len()];
        std::fs::write(a.root.join("audio").join(&d.id), &changed).unwrap();
        let mut reader = a.resolve(&t).unwrap();
        let mut first = [0; 1];
        reader.reader_mut().read_exact(&mut first).unwrap();
        assert_eq!(first, [b'x']);
        // A real length/read failure remains visible to the caller.
        std::fs::OpenOptions::new()
            .write(true)
            .open(a.root.join("audio").join(&d.id))
            .unwrap()
            .set_len(0)
            .unwrap();
        assert_eq!(
            reader.reader_mut().read(&mut first).unwrap_err().kind(),
            std::io::ErrorKind::UnexpectedEof
        );
        std::fs::write(a.root.join("audio").join(&d.id), b"corrupt").unwrap();
        assert!(a.resolve(&t).is_err());
        a.remove_download(&t).unwrap();
        assert!(!a.can_play(&t) || a.client(d.remote.key).is_err());
    }
    #[test]
    fn unresolved_list_command_preserves_exact_receipt_and_input() {
        let root = tempfile::tempdir().unwrap();
        let a = Adapter::with_credentials(root.path(), Arc::new(MemorySecrets::default())).unwrap();
        let key = key();
        let command = ListCommand {
            key,
            collection: ids::CollectionId::new(),
            list: None,
            create: Some(api::CreateCollectionList {
                kind: None,
                name: "Original".into(),
            }),
            update: None,
            receipt: "receipt".into(),
        };
        a.put("command", "receipt", &command).unwrap();
        drop(a);
        let a = Adapter::with_credentials(root.path(), Arc::new(MemorySecrets::default())).unwrap();
        let saved = a.pending_commands(key).unwrap().pop().unwrap();
        assert_eq!(saved.receipt, "receipt");
        assert_eq!(saved.create.unwrap().name, "Original");
        a.discard_commands(key).unwrap();
        assert!(a.pending_commands(key).unwrap().is_empty());
    }
    #[test]
    fn canceled_cached_reads_are_terminal_errors_not_retry_signals() {
        let file = tempfile::tempfile().unwrap();
        let cancellation = MediaCancellation::default();
        cancellation.cancel();
        let mut reader = CachedReader {
            file,
            cancellation,
            length: 0,
        };
        assert_ne!(
            reader.read(&mut [0u8; 1]).unwrap_err().kind(),
            std::io::ErrorKind::Interrupted
        );
        assert!(reader.read_exact(&mut [0u8; 1]).is_err());
        assert_ne!(
            std::io::Seek::seek(&mut reader, std::io::SeekFrom::Start(0))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::Interrupted
        );
    }
}
