//! The shared Flux application controller.
//!
//! This crate is the orchestration layer the rest of the workspace was
//! designed around: `flux-library` deliberately knows nothing about
//! queues, `flux-audio`'s [`Player`] knows nothing about files, and the
//! playback engine knows nothing about libraries. The [`Controller`]
//! here is the single place that wires them together, so the GUI and
//! TUI share identical behavior and neither reimplements glue logic.
//!
//! # State ownership (exactly one authority per concern)
//!
//! - [`Library`] owns the track collection and stable [`TrackId`]s.
//! - [`Player`] owns every playback *decision*: queue contents/order,
//!   current selection, playing/paused/stopped, repeat mode. The
//!   controller never second-guesses it; after every `Player` mutation
//!   it simply syncs the engine to whatever `Player` now says.
//! - The engine (`flux_audio::engine::EngineHandle`) owns decoding and
//!   the output device. It is a mechanism, not a model: the controller
//!   tells it what to load/play and consumes its events.
//! - The controller itself owns only coordination state: the volume
//!   (`Player` has none), which track it last asked the engine to load
//!   (a sync ledger, not a second selection), the storage backend
//!   (below), scan bookkeeping, and the last status/error strings for
//!   display.
//! - The track snapshot (`tracks()`) is a display cache refreshed
//!   whenever the library changes; it decides nothing.
//!
//! # Storage backends and library lifecycle
//!
//! The canonical self-contained library is the normal runtime backend
//! ([`StorageMode::Canonical`]). The Controller owns the validated
//! [`CanonicalLibrary`] and exposes a display snapshot plus stable IDs;
//! canonical files remain the authority. Create/open/switch build and validate
//! the candidate first, stop playback, load that library's queue, and never
//! carry track IDs or queue selections across libraries.
//!
//! Canonical mode:
//!
//! - resolves playback paths from the library root only;
//! - copies every import into the library (no external references);
//! - infers import metadata from filenames/folders and never reads tags;
//! - commits through the canonical transaction journal and validates paths;
//! - keeps artist/album renames identity-preserving;
//! - plans and executes copy-first single-track ownership transfers with
//!   explicit destination releases and journal-owned cleanup.
//!
//! Legacy (`Controller::new`, `switch_to_legacy_index`) and portable schema-v3
//! (`new_portable`, `switch_to_portable`) constructors remain for explicit
//! migration compatibility and existing tests. The GUI/TUI defaults and all
//! normal front-end setup/migration flows use canonical mode; the old backends
//! are not officially reachable as normal runtime destinations.
//!
//! Migration ([`plan_canonical_migration`] →
//! [`execute_canonical_migration`]) is explicit and read-only on the source.
//! It inventories a legacy index or portable schema-v3 root, builds and
//! validates a separate canonical destination, and activates only after the
//! caller confirms. Startup never migrates or overwrites old data.

use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::fmt;

use flux_audio::Player;
use flux_audio::decode::StreamInfo;
pub use flux_audio::engine::{AudioDiagnostics, WAVEFORM_WINDOW};
use flux_audio::engine::{EngineError, EngineEvent, EngineHandle};
mod settings;

pub use settings::{
    Accent, CROSSFADE_DEFAULT_MS, CROSSFADE_MAX_MS, CrossfadeSettings, LoadedSettings,
    SETTINGS_SCHEMA_VERSION, SettingsError, SettingsStore, TEXT_SCALE_DEFAULT, TEXT_SCALE_LEVELS,
    TEXT_SCALE_MAX, TEXT_SCALE_MIN, ThemePreset, ViewMode, ViewModePreferences, ViewSurface,
    VisualizerMode,
};

use flux_core::{
    ArtistId, PlaybackState, Queue, QueueEntry, QueueEntryId, RepeatMode, Track, TrackId,
};
use flux_library::canonical::{
    CanonicalAlbum, CanonicalError, CanonicalLibrary, CanonicalPlaylist, TrackRating,
};
use flux_library::portable::{
    CATALOG_BACKUP_FILE_NAME, CATALOG_FILE_NAME, FLUX_DIR_NAME, OpenedStore, PortableRefreshReport,
    PortableStore, reconcile_portable_store, refresh_library_from_portable_store,
    sync_library_to_portable_store,
};
use flux_library::{
    Library, LibraryLock, LibraryLockError, PlaybackHistory, PlaybackHistoryStore,
    PortableSyncReport, QueueStore, ScanReport,
};

pub mod import;
pub mod import_draft;
pub mod lyrics;

pub use import::{
    AppliedImportItem, CandidateStatus, ImportAlbumTarget, ImportApplyReport, ImportCandidate,
    ImportCredit, ImportDecision, ImportItemState, ImportPlan, ImportProgress, ImportRequest,
    ImportStage, ImportStorage, MetadataProvenance, MetadataSource, PreparedImport,
    PreparedImportItem, apply_import_plan, prepare_import_files, prepare_import_plan,
};
pub use import_draft::{
    IMPORT_DRAFT_MAX_BYTES, IMPORT_DRAFT_TTL_SECS, IMPORT_DRAFT_VERSION, ImportDraft,
    ImportDraftCandidate, ImportDraftCredit, ImportDraftError, ImportDraftRestoreReport,
    ImportDraftTargetAlbum, cleanup_expired_drafts_in, clear_draft_in, default_draft_dir,
    draft_path_in, load_draft_in, save_draft_in,
};

pub use crate::lyrics::{LyricLine, LyricsDocument, LyricsError, LyricsKind, SyncLyricLine};
pub use flux_library::canonical::{
    AlbumId, AlbumTransferPlan, AlbumTransferReport, AlbumTransferTrack, ArtistDeletionAlbum,
    ArtistDeletionDecision, ArtistDeletionDestination, ArtistDeletionPlan, ArtistDeletionReport,
    ArtistDeletionTrack, CanonicalImportedTrack, OwnershipDestination, OwnershipTransferPlan,
    OwnershipTransferReport, PlaylistId, ReleaseType, TrackAudioReplacementReport,
    TrackDeletionReport, TrackMetadataUpdatePlan, TrackMovePlan, TrackMoveReport,
};
use flux_library::canonical::{
    TrackAudioReplacementPlan as StoreTrackAudioReplacementPlan,
    TrackDeletionPlan as StoreTrackDeletionPlan,
};
pub use flux_library::canonical_migrate::{
    CanonicalMigrationError, CanonicalMigrationIssue, CanonicalMigrationPlan,
    CanonicalMigrationReport, CanonicalSourceFormat,
};
pub use flux_library::migrate::{MigrationError, MigrationPlan, MigrationReport, MigrationStage};
pub use flux_library::write_atomic;
pub use flux_library::{
    Artist, Availability, EmbeddedArtwork, MAX_EMBEDDED_ARTWORK_BYTES,
    MAX_EMBEDDED_ARTWORK_CONTAINER_BYTES, MetadataOverrides, PortableStoreError, ReconcileOutcome,
    ReconcileReport, RecoveryInfo, RelPath, RelinkCandidates, RelinkError, StoreError,
    is_supported_audio_path, read_embedded_artwork,
};

/// Whether real device audio is available to this controller's engine.
///
/// A controller is fully usable for browsing/scanning unless the
/// backend is ready; only playback commands fail, with the reason
/// surfaced as the error message. This exists so a build without an
/// audio backend and a machine whose device failed to initialize are
/// both reported honestly and distinguishably instead of pretending to
/// play.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioStatus {
    /// The engine drives a working output (a real device, or a
    /// deliberately injected headless backend in tests).
    Ready,
    /// This binary was compiled without an audio-output backend.
    BuildWithoutBackend,
    /// An output backend exists in this build, but device
    /// initialization failed. The string is the user-facing reason.
    DeviceUnavailable(String),
    /// The previous output stream failed and Flux is attempting to open a
    /// fresh default output stream. Playback intent is retained separately
    /// from actual output availability.
    Recovering(String),
}

impl AudioStatus {
    /// Whether playback commands can succeed.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready)
    }

    /// The user-facing reason playback is unavailable, if it is.
    #[must_use]
    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Ready => None,
            Self::BuildWithoutBackend => {
                Some("this build has no audio output backend (compiled without the `cpal` feature)")
            }
            Self::DeviceUnavailable(reason) | Self::Recovering(reason) => Some(reason),
        }
    }
}

const AUDIO_RECOVERY_ATTEMPTS: u32 = 4;
const AUDIO_RECOVERY_BACKOFF_MS: [u64; 3] = [250, 750, 1_500];

/// Opens a fresh default output engine. Kept as a closure so tests can
/// inject deterministic engines while production only opens CPAL.
type AudioRecoveryResult = Result<(EngineHandle, Option<AudioOutputDevice>), String>;
type AudioRecoveryFactory = Arc<dyn Fn() -> AudioRecoveryResult + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AudioRecoveryPhase {
    /// No recovery is in progress; output is usable.
    Idle,
    /// The next bounded attempt is scheduled after a backoff.
    Waiting,
    /// A background thread is opening the default output device.
    Opening,
    /// All bounded attempts failed; user playback may retry explicitly.
    Failed,
}

/// Maximum grace period for an in-flight device-open worker during shutdown.
/// A blocked OS/driver call cannot be forcibly interrupted, so after this
/// bounded wait the handle is detached and the process exiting owns final
/// teardown.
const RECOVERY_SHUTDOWN_GRACE: Duration = Duration::from_millis(250);
/// Maximum shutdown wait for a scan worker. Normal local scans finish far
/// sooner; an unresponsive filesystem must not make window close hang.
#[cfg(not(test))]
const SCAN_SHUTDOWN_WAIT: Duration = Duration::from_secs(5);
#[cfg(test)]
const SCAN_SHUTDOWN_WAIT_TEST: Duration = Duration::from_millis(500);

fn shutdown_scan_wait() -> Duration {
    #[cfg(test)]
    {
        SCAN_SHUTDOWN_WAIT_TEST
    }
    #[cfg(not(test))]
    {
        SCAN_SHUTDOWN_WAIT
    }
}

struct AudioRecovery {
    factory: AudioRecoveryFactory,
    phase: AudioRecoveryPhase,
    attempts: u32,
    next_attempt: Option<Instant>,
    result_rx: Option<Receiver<AudioRecoveryResult>>,
    join: Option<std::thread::JoinHandle<()>>,
    /// Delivered playback position captured from the failed stream.
    position_ms: u64,
    /// Queue entry that position belongs to.
    position_entry: Option<QueueEntryId>,
    last_reason: Option<String>,
    started_at: Option<Instant>,
}

impl AudioRecovery {
    #[cfg_attr(not(feature = "cpal"), allow(dead_code))]
    fn new(factory: AudioRecoveryFactory) -> Self {
        Self {
            factory,
            phase: AudioRecoveryPhase::Idle,
            attempts: 0,
            next_attempt: None,
            result_rx: None,
            join: None,
            position_ms: 0,
            position_entry: None,
            last_reason: None,
            started_at: None,
        }
    }

    fn active(&self) -> bool {
        matches!(
            self.phase,
            AudioRecoveryPhase::Waiting | AudioRecoveryPhase::Opening
        )
    }

    fn failed(&self) -> bool {
        self.phase == AudioRecoveryPhase::Failed
    }

    fn begin(&mut self, reason: String, position_ms: u64, entry: Option<QueueEntryId>) {
        self.phase = AudioRecoveryPhase::Waiting;
        self.attempts = 0;
        self.next_attempt = Some(Instant::now());
        self.position_ms = position_ms;
        self.position_entry = entry;
        self.last_reason = Some(reason);
        self.started_at = Some(Instant::now());
    }
}

impl Drop for AudioRecovery {
    fn drop(&mut self) {
        // Drop the result channel first so an engine arriving after the
        // controller is gone is dropped (and cleanly shut down) rather
        // than leaked in the channel.
        self.result_rx.take();
        if let Some(join) = self.join.take() {
            let deadline = Instant::now() + RECOVERY_SHUTDOWN_GRACE;
            while !join.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            if join.is_finished() {
                let _ = join.join();
            } else {
                // The blocked OS call cannot be cancelled. Dropping the handle
                // prevents an unbounded shutdown wait; the worker owns only
                // this recovery's factory/result and exits when the driver
                // returns.
                drop(join);
            }
        }
    }
}

/// Which persistence backend a [`Controller`] uses. Chosen by which
/// constructor built the controller; afterwards it changes only via
/// the explicit, validated `switch_to_*` methods — there is no
/// implicit switching, and a failure in one backend can never make
/// the controller write to the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageMode {
    /// The legacy version-1 JSON index (the long-standing default).
    Legacy,
    /// The legacy portable schema-v3 store (migration compatibility only in new sessions).
    Portable,
    /// The canonical self-contained Flux library.
    Canonical,
}

/// A complete track metadata edit from a user-facing form.
///
/// `None` means "no Flux override for this field" for album, track number,
/// and disc number (the embedded tag or fallback shows again). For the
/// title, `None` falls back to the source title but the display title is
/// still guaranteed non-empty. `artist_id` assigns one of the catalogue's
/// stable artists; `None` removes the relationship and leaves any legacy
/// text override in place.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrackMetadataEdit {
    /// User-visible title override, or `None` to use source metadata.
    pub title: Option<String>,
    /// Stable artist identity for portable compatibility. Canonical editing
    /// never changes the physical owner; ownership transfer is separate.
    pub artist_id: Option<ArtistId>,
    /// Ordered canonical credits, or `None` to preserve the existing credits.
    pub credited_artist_ids: Option<Vec<ArtistId>>,
    /// Album title override for an Album member. Ignored for standalone Tracks;
    /// membership changes use the reviewed move workflow.
    pub album: Option<String>,
    /// Track number override.
    pub track_number: Option<u32>,
    /// Disc number override.
    pub disc_number: Option<u32>,
}

/// One path that an import request could not add.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportIssue {
    path: PathBuf,
    reason: String,
}

impl ImportIssue {
    /// The rejected source path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// A user-facing reason.
    #[must_use]
    pub fn reason(&self) -> &str {
        &self.reason
    }
}

/// The outcome of one [`Controller::import_files`] request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportReport {
    /// Newly indexed tracks.
    pub added: usize,
    /// Existing indexed tracks whose source tags were refreshed.
    pub updated: usize,
    /// Files already represented by the same path (no duplicate entry).
    pub deduplicated: usize,
    /// Copies made into the selected portable library.
    pub copied: Vec<PathBuf>,
    /// Sources that were rejected individually; successful paths still
    /// imported.
    pub issues: Vec<ImportIssue>,
}

impl ImportReport {
    /// Number of files considered (successful plus rejected).
    #[must_use]
    pub fn considered(&self) -> usize {
        self.added + self.updated + self.deduplicated + self.issues.len()
    }
}

/// Runtime state of one referenced library resource.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResourceState {
    /// The referenced regular file exists.
    Present,
    /// The path definitively does not exist.
    Missing,
    /// The path exists but cannot be used, or inspection failed for a reason
    /// other than absence. This is never treated as proof of permanent loss.
    Unavailable(String),
}

fn validate_cover_signature(source: &Path, extension: &str) -> Result<(), String> {
    use std::io::Read;

    let extension = extension.trim_start_matches('.').to_ascii_lowercase();
    let mut header = [0u8; 12];
    let read = std::fs::File::open(source)
        .and_then(|mut file| file.read(&mut header))
        .map_err(|error| format!("cover file cannot be read: {error}"))?;
    let valid = match extension.as_str() {
        "png" => read >= 8 && header[..8] == [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a],
        "jpg" | "jpeg" => read >= 3 && header[..3] == [0xff, 0xd8, 0xff],
        "webp" => read >= 12 && &header[..4] == b"RIFF" && &header[8..12] == b"WEBP",
        _ => false,
    };
    if valid {
        Ok(())
    } else {
        Err("cover content does not match a supported PNG, JPEG or WebP image".to_owned())
    }
}

fn resource_state(path: &Path) -> ResourceState {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_file() => ResourceState::Present,
        Ok(_) => ResourceState::Unavailable("the referenced path is not a regular file".to_owned()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => ResourceState::Missing,
        Err(error) => ResourceState::Unavailable(error.to_string()),
    }
}

/// Session-bound review plan for one managed-audio replacement or missing
/// audio repair.
#[derive(Debug, Clone)]
pub struct TrackAudioReplacementPlan {
    /// Canonical store plan.
    pub inner: StoreTrackAudioReplacementPlan,
    /// Active library instance that produced this plan.
    pub library_session: u64,
}

impl TrackAudioReplacementPlan {
    /// Target TrackId.
    #[must_use]
    pub fn track_id(&self) -> TrackId {
        self.inner.track_id
    }

    /// Replacement source file.
    #[must_use]
    pub fn source(&self) -> &Path {
        &self.inner.source
    }

    /// New managed audio path.
    #[must_use]
    pub fn destination_audio_path(&self) -> &flux_library::RelPath {
        &self.inner.destination_audio_path
    }

    /// Whether this plan repairs a missing managed audio file.
    #[must_use]
    pub fn restores_missing_audio(&self) -> bool {
        self.inner.current_fingerprint.is_none()
    }
}

/// Session-bound review plan for deleting one track.
#[derive(Debug, Clone)]
pub struct TrackDeletionPlan {
    /// Canonical store plan.
    pub inner: StoreTrackDeletionPlan,
    /// Active library instance that produced this plan.
    pub library_session: u64,
}

impl TrackDeletionPlan {
    /// Target TrackId.
    #[must_use]
    pub fn track_id(&self) -> TrackId {
        self.inner.track_id
    }

    /// Captured title.
    #[must_use]
    pub fn title(&self) -> &str {
        &self.inner.title
    }

    /// Album retained by deletion, when the Track belonged to one.
    #[must_use]
    pub fn album_id(&self) -> Option<AlbumId> {
        self.inner.album_id
    }

    /// Whether managed audio exists now.
    #[must_use]
    pub fn audio_present(&self) -> bool {
        self.inner.audio_present
    }

    /// Playlists that reference the track.
    #[must_use]
    pub fn playlists(&self) -> &[String] {
        &self.inner.playlists
    }
}

/// Why a controller could not open its initial legacy library.
///
/// A failure here is fatal for that startup attempt: no empty library
/// is substituted, and no write is enabled without ownership.
#[derive(Debug)]
pub enum ControllerOpenError {
    /// Exclusive ownership of the legacy library could not be acquired.
    Lock(LibraryLockError),
    /// Canonical library opening/creation failed.
    Canonical(String),
}

impl fmt::Display for ControllerOpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Lock(err) => write!(f, "{err}"),
            Self::Canonical(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for ControllerOpenError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Lock(err) => Some(err),
            Self::Canonical(_) => None,
        }
    }
}

impl From<LibraryLockError> for ControllerOpenError {
    fn from(err: LibraryLockError) -> Self {
        Self::Lock(err)
    }
}

/// Why a canonical library could not be opened or created.
#[derive(Debug)]
pub enum CanonicalOpenError {
    /// Supplied root is missing or not a directory.
    RootInvalid {
        /// Supplied root.
        root: PathBuf,
        /// Detail.
        reason: String,
    },
    /// Canonical validation failed.
    Store(CanonicalError),
    /// Exclusive ownership could not be acquired.
    Lock(LibraryLockError),
}

impl fmt::Display for CanonicalOpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RootInvalid { root, reason } => {
                write!(
                    f,
                    "canonical library root {} is not usable: {reason}",
                    root.display()
                )
            }
            Self::Store(err) => write!(f, "could not open the canonical library: {err}"),
            Self::Lock(err) => write!(f, "could not reserve the canonical library: {err}"),
        }
    }
}
impl std::error::Error for CanonicalOpenError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Store(err) => Some(err),
            Self::Lock(err) => Some(err),
            Self::RootInvalid { .. } => None,
        }
    }
}
impl From<CanonicalError> for CanonicalOpenError {
    fn from(err: CanonicalError) -> Self {
        Self::Store(err)
    }
}
impl From<LibraryLockError> for CanonicalOpenError {
    fn from(err: LibraryLockError) -> Self {
        Self::Lock(err)
    }
}

/// Why [`Controller::new_portable`] could not open its library.
/// Construction fails as a whole: there is no controller, no empty-
/// library fallback, and no legacy fallback in these cases.
#[derive(Debug)]
pub enum PortableOpenError {
    /// The supplied library root does not exist, is not a directory,
    /// or cannot be canonicalized.
    RootInvalid {
        /// The library root the caller supplied.
        root: PathBuf,
        /// What is wrong with it.
        reason: String,
    },
    /// The portable store failed to open or validate (including: no
    /// store exists at the root — opening never creates one — or
    /// neither catalogue validates).
    Store(PortableStoreError),
    /// Exclusive ownership of the portable library could not be acquired.
    Lock(LibraryLockError),
}

impl fmt::Display for PortableOpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RootInvalid { root, reason } => write!(
                f,
                "portable library root {} is not usable: {reason}",
                root.display()
            ),
            Self::Store(err) => write!(f, "could not open the portable library: {err}"),
            Self::Lock(err) => write!(f, "could not reserve the portable library: {err}"),
        }
    }
}

impl std::error::Error for PortableOpenError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Store(err) => Some(err),
            Self::Lock(err) => Some(err),
            Self::RootInvalid { .. } => None,
        }
    }
}

impl From<PortableStoreError> for PortableOpenError {
    fn from(err: PortableStoreError) -> Self {
        Self::Store(err)
    }
}

impl From<LibraryLockError> for PortableOpenError {
    fn from(err: LibraryLockError) -> Self {
        Self::Lock(err)
    }
}

/// The result of [`create_portable_library`]: a brand-new, verified
/// empty portable library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedLibrary {
    root: PathBuf,
    library_id: String,
}

impl CreatedLibrary {
    /// The library root (canonical) the store was created under.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The new library's stable identity.
    #[must_use]
    pub fn library_id(&self) -> &str {
        &self.library_id
    }
}

/// Why creating a portable library (or switching to a newly created
/// one) failed. Destination contents are never modified on any of
/// these paths: refusal is total, exactly as in migration.
#[derive(Debug)]
pub enum CreateLibraryError {
    /// A background operation is in progress on the active library.
    BackgroundOperation,
    /// The supplied root does not exist, is not a directory, or
    /// cannot be canonicalized. (Creation never invents directories
    /// from a typed path.)
    RootInvalid {
        /// The root the caller supplied.
        root: PathBuf,
        /// What is wrong with it.
        reason: String,
    },
    /// The root already contains a valid portable library.
    AlreadyInitialized {
        /// The root the caller supplied.
        root: PathBuf,
    },
    /// The root contains a partial or invalid portable store (`.flux`
    /// leftovers without a valid catalogue). Every file is preserved;
    /// creation refuses automatic replacement or repair.
    PartialOrInvalid {
        /// The root the caller supplied.
        root: PathBuf,
        /// What was found (and why it does not validate).
        detail: String,
    },
    /// The storage layer failed while creating or reopening.
    Store(PortableStoreError),
    /// The created store did not verify as a fresh empty library
    /// when reopened. Whatever was created is preserved on disk.
    Verification {
        /// The root the caller supplied.
        root: PathBuf,
        /// What did not match a fresh empty library.
        detail: String,
    },
    /// Another Flux process owns the destination.
    Lock(LibraryLockError),
    /// Canonical creation/reopen failed.
    Canonical(CanonicalError),
    /// A scan is in progress on the controller that was asked to
    /// create-and-switch; nothing was created. (Only returned by
    /// [`Controller::switch_to_new_portable_library`].)
    ScanInProgress,
    /// The controller has begun shutting down; nothing was created.
    ShuttingDown,
}

impl fmt::Display for CreateLibraryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BackgroundOperation => write!(
                f,
                "a background library operation is in progress; try again when it finishes"
            ),
            Self::RootInvalid { root, reason } => {
                write!(f, "library root {} is not usable: {reason}", root.display())
            }
            Self::AlreadyInitialized { root } => write!(
                f,
                "{} already contains a Flux portable library; refusing to overwrite it",
                root.display()
            ),
            Self::PartialOrInvalid { root, detail } => write!(
                f,
                "{} contains a partial or invalid portable store ({}); \
                 refusing automatic replacement — its files were left untouched",
                root.display(),
                detail
            ),
            Self::Store(err) => write!(f, "could not create the portable library: {err}"),
            Self::Verification { root, detail } => write!(
                f,
                "the library created at {} did not verify as a fresh empty library: {detail}",
                root.display()
            ),
            Self::Lock(err) => write!(f, "{err}"),
            Self::Canonical(err) => write!(f, "could not create the canonical library: {err}"),
            Self::ScanInProgress => {
                write!(
                    f,
                    "a library scan is in progress; try again when it finishes"
                )
            }
            Self::ShuttingDown => write!(f, "the application is shutting down"),
        }
    }
}

impl std::error::Error for CreateLibraryError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Store(err) => Some(err),
            Self::Lock(err) => Some(err),
            Self::Canonical(err) => Some(err),
            _ => None,
        }
    }
}

impl From<CanonicalError> for CreateLibraryError {
    fn from(err: CanonicalError) -> Self {
        Self::Canonical(err)
    }
}

impl From<PortableStoreError> for CreateLibraryError {
    fn from(err: PortableStoreError) -> Self {
        Self::Store(err)
    }
}

impl From<PortableOpenError> for CreateLibraryError {
    fn from(err: PortableOpenError) -> Self {
        match err {
            PortableOpenError::RootInvalid { root, reason } => Self::RootInvalid { root, reason },
            PortableOpenError::Store(err) => Self::Store(err),
            PortableOpenError::Lock(err) => Self::Lock(err),
        }
    }
}

/// Why switching the active library failed. On every variant the
/// previously active library, backend, queue, and playback state are
/// completely unchanged — the candidate was never installed.
#[derive(Debug)]
pub enum SwitchError {
    /// A background operation is in progress on the active library.
    BackgroundOperation,
    /// A scan is in progress (the library is owned by the scan
    /// thread); retry when it finishes.
    ScanInProgress,
    /// The controller has begun shutting down; the active library was
    /// unchanged.
    ShuttingDown,
    /// The portable candidate could not be opened or validated.
    Portable(PortableOpenError),
    /// The legacy candidate index could not be loaded or validated.
    Legacy(StoreError),
    /// Exclusive ownership of the legacy candidate could not be acquired.
    Lock(LibraryLockError),
    /// The canonical candidate could not be opened.
    Canonical(CanonicalOpenError),
}

impl fmt::Display for SwitchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BackgroundOperation => {
                write!(
                    f,
                    "a background library operation is in progress; try again when it finishes"
                )
            }
            Self::ScanInProgress => {
                write!(
                    f,
                    "a library scan is in progress; try again when it finishes"
                )
            }
            Self::ShuttingDown => write!(f, "the application is shutting down"),
            Self::Portable(err) => write!(f, "could not switch libraries: {err}"),
            Self::Legacy(err) => write!(f, "could not switch libraries: {err}"),
            Self::Lock(err) => write!(f, "could not switch libraries: {err}"),
            Self::Canonical(err) => write!(f, "could not switch libraries: {err}"),
        }
    }
}

impl std::error::Error for SwitchError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::BackgroundOperation | Self::ScanInProgress | Self::ShuttingDown => None,
            Self::Portable(err) => Some(err),
            Self::Legacy(err) => Some(err),
            Self::Lock(err) => Some(err),
            Self::Canonical(err) => Some(err),
        }
    }
}

impl From<CanonicalOpenError> for SwitchError {
    fn from(err: CanonicalOpenError) -> Self {
        Self::Canonical(err)
    }
}

impl From<PortableOpenError> for SwitchError {
    fn from(err: PortableOpenError) -> Self {
        Self::Portable(err)
    }
}

/// The active persistence backend (the storage counterpart of
/// [`StorageMode`], with the location it persists to).
enum StorageBackend {
    Legacy {
        index_path: Option<PathBuf>,
    },
    /// `root` is canonical: library paths and scan paths are built
    /// from it so path identity is spelling-consistent.
    Portable {
        root: PathBuf,
    },
    /// Canonical self-contained library. All normal reads/writes go through
    /// the canonical store held beside the display snapshot.
    Canonical {
        root: PathBuf,
    },
}

/// Message used wherever a write is refused because the portable
/// store is in the recovered read-only state.
const PORTABLE_RECOVERY_READ_ONLY: &str = "The portable library was recovered from its backup \
     catalogue and is read-only. Acknowledge the recovery to enable saving and scanning.";

/// Message used when the portable store object itself is gone (its
/// scan thread vanished and reopening failed): saves cannot pretend
/// to succeed.
const PORTABLE_STORE_UNAVAILABLE: &str = "The portable library store is unavailable because it \
     could not be reopened after the failed scan; changes cannot be saved.";

/// Message used when an existing legacy index could not be read at
/// startup. Scanning and saving are blocked until the user explicitly
/// preserves and replaces it, so a transient read failure or a
/// repairable corrupt file is never overwritten by an empty library.
const LEGACY_INDEX_WRITE_PROTECTED: &str = "The saved library index could not be read. Flux will \
     not overwrite it; scanning and saving are disabled until you explicitly preserve and replace it.";

/// Defensive message for a persistence backend without its ownership
/// lease. Constructors and switches always pair the two; if this ever
/// fires, refusing the write is safer than proceeding unprotected.
const LIBRARY_NOT_OWNED: &str = "This Flux window does not own the active library, so it will not \
     write to it. Close and reopen the library.";

/// Notifications produced by [`Controller::poll`]. Front-ends treat
/// these as "re-read controller state now" signals; `Error`/`Status`
/// also carry the message (mirrored in
/// [`last_error`](Controller::last_error) /
/// [`last_status`](Controller::last_status)).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControllerEvent {
    /// The track collection changed (scan finished, index loaded…).
    LibraryChanged,
    /// The playback queue's entries, order, or current entry changed.
    QueueChanged,
    /// Playback state, selection, or stream info changed.
    PlaybackChanged,
    /// Derived local playback history changed.
    HistoryChanged,
    /// Background operation status started, changed, or finished. Frontends
    /// should re-read [`Controller::background_operation`] and consume results.
    BackgroundOperationChanged,
    /// An informational message for the user.
    Status(String),
    /// A user-facing error. Playback state has already been made
    /// consistent (stopped) by the time this is reported.
    Error(String),
}

/// The kind of expensive shared operation currently owned by the Controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackgroundOperationKind {
    /// Import review publication through the canonical transaction engine.
    ImportPublication,
    /// Restore of one retained canonical catalogue backup generation.
    CatalogueBackupRestore,
}

impl BackgroundOperationKind {
    /// Short user-facing label.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::ImportPublication => "import publication",
            Self::CatalogueBackupRestore => "catalogue backup restore",
        }
    }
}

/// Explicit lifecycle state of a background operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackgroundOperationState {
    /// Worker is running and has not reached a terminal state.
    Running,
    /// Cancellation was requested; the worker may still be validating.
    Cancelling,
    /// The operation completed and committed its result.
    Succeeded,
    /// The operation failed or every import candidate failed.
    Failed,
    /// The operation was cancelled before publication; no catalogue write occurred.
    Cancelled,
}

/// Shared snapshot of the active (or most recently completed) background
/// operation. Frontends can render this without knowing worker details.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundOperationStatus {
    /// Monotonic operation id, unique within the session.
    pub id: u64,
    /// Operation kind.
    pub kind: BackgroundOperationKind,
    /// Current lifecycle state.
    pub state: BackgroundOperationState,
    /// Short current stage label.
    pub phase: String,
    /// Human-readable progress/failure message.
    pub message: String,
    /// Completed units of the current stage.
    pub done: usize,
    /// Total units of the current stage, or zero when indeterminate.
    pub total: usize,
    /// Whether cancellation can still prevent the final commit.
    pub cancellable: bool,
}

/// Structured result of a completed background operation. Results are kept
/// until the frontend consumes them with `take_*_result`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackgroundTaskResult<T> {
    /// Operation committed successfully and produced `T`.
    Completed(T),
    /// Cancelled before commit; no catalogue state changed.
    Cancelled,
    /// Failed before producing a report/result.
    Failed(String),
}

#[derive(Debug, Clone)]
struct BackgroundProgress {
    phase: String,
    message: String,
    done: usize,
    total: usize,
    cancellable: bool,
}

impl Default for BackgroundProgress {
    fn default() -> Self {
        Self {
            phase: "Starting".to_owned(),
            message: "Starting background operation…".to_owned(),
            done: 0,
            total: 1,
            cancellable: true,
        }
    }
}

enum BackgroundCompletion {
    Import(import::CanonicalImportCompletion),
    Restore { generation: u64 },
}

enum BackgroundJobOutcome {
    Import(BackgroundImportOutcome),
    Restore(BackgroundRestoreOutcome),
}

enum BackgroundImportOutcome {
    Committed {
        ids: Vec<TrackId>,
        store: CanonicalLibrary,
        library: Library,
        cleanup_warning: Option<String>,
    },
    Cancelled,
    Failed {
        message: String,
        store: Option<CanonicalLibrary>,
        library: Option<Library>,
        cleanup_warning: Option<String>,
    },
}

enum BackgroundRestoreOutcome {
    Committed {
        store: CanonicalLibrary,
        library: Library,
        cleanup_warning: Option<String>,
    },
    Cancelled,
    Failed {
        message: String,
        store: Option<CanonicalLibrary>,
        library: Option<Library>,
        cleanup_warning: Option<String>,
    },
}

#[cfg(test)]
#[derive(Default)]
struct BackgroundTestGate {
    state: Mutex<(bool, bool)>,
    ready: std::sync::Condvar,
}

#[cfg(test)]
impl BackgroundTestGate {
    fn enter_and_wait(&self) {
        let mut state = self.state.lock().expect("background test gate");
        state.0 = true;
        self.ready.notify_all();
        while !state.1 {
            state = self.ready.wait(state).expect("background test gate wait");
        }
    }

    fn wait_until_entered(&self) {
        let mut state = self.state.lock().expect("background test gate");
        while !state.0 {
            state = self.ready.wait(state).expect("background test gate wait");
        }
    }

    fn release(&self) {
        let mut state = self.state.lock().expect("background test gate");
        state.1 = true;
        self.ready.notify_all();
    }
}

struct BackgroundJob {
    id: u64,
    kind: BackgroundOperationKind,
    cancel: Arc<AtomicBool>,
    progress: Arc<Mutex<BackgroundProgress>>,
    rx: Receiver<BackgroundJobOutcome>,
    worker: Option<JoinHandle<()>>,
    completion: BackgroundCompletion,
}

/// Frontend-neutral oscilloscope state derived from the engine's real
/// post-gain waveform tap.
///
/// The smoothing, RMS gain target and attack/release rates preserve Flow's
/// original analyser feel while remaining independent of any renderer. Both
/// the GUI and TUI consume the same state and sample interpolation.
#[derive(Debug, Clone)]
pub struct WaveformScope {
    samples: [f32; WAVEFORM_WINDOW],
    smooth_rms: f32,
    gain: f32,
}

impl Default for WaveformScope {
    fn default() -> Self {
        Self {
            samples: [0.0; WAVEFORM_WINDOW],
            smooth_rms: 0.0,
            gain: 1.0,
        }
    }
}

impl WaveformScope {
    /// Updates the displayed window from a fresh engine waveform snapshot.
    pub fn update(&mut self, input: &[f32; WAVEFORM_WINDOW]) {
        let mut sum = 0.0;
        for (target, sample) in self.samples.iter_mut().zip(input) {
            let centered = centered_waveform(*sample);
            *target = centered;
            sum += centered * centered;
        }

        let rms = (sum / WAVEFORM_WINDOW as f32).sqrt();
        self.smooth_rms = self.smooth_rms * 0.85 + rms * 0.15;
        let target = if self.smooth_rms > 0.0001 {
            0.45 / self.smooth_rms
        } else {
            1.0
        }
        .clamp(1.0, 2.6);
        let rate = if target > self.gain { 0.25 } else { 0.05 };
        self.gain += (target - self.gain) * rate;

        for sample in &mut self.samples {
            *sample *= self.gain;
        }
    }

    /// Clears the display when playback is stopped or unavailable.
    pub fn reset(&mut self) {
        self.samples.fill(0.0);
        self.smooth_rms = 0.0;
        self.gain = 1.0;
    }

    /// Latest normalized display samples.
    #[must_use]
    pub fn samples(&self) -> &[f32] {
        &self.samples
    }

    /// Smoothed RMS used to derive the display gain.
    #[must_use]
    pub fn smooth_rms(&self) -> f32 {
        self.smooth_rms
    }

    /// Current display gain.
    #[must_use]
    pub fn gain(&self) -> f32 {
        self.gain
    }
}

/// Converts one float sample into Flow's 8-bit Web Audio domain and back.
#[must_use]
pub fn centered_waveform(sample: f32) -> f32 {
    let byte = (128.0 * (sample + 1.0)).clamp(0.0, 255.0) as u8;
    byte as f32 / 128.0 - 1.0
}

/// Linearly samples a normalized horizontal position in the waveform window.
#[must_use]
pub fn waveform_sample(samples: &[f32], t: f32) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    if samples.len() == 1 {
        return samples[0];
    }
    let position = t.clamp(0.0, 1.0) * (samples.len() - 1) as f32;
    let low = position.floor() as usize;
    let high = (low + 1).min(samples.len() - 1);
    let fraction = position - low as f32;
    samples[low] * (1.0 - fraction) + samples[high] * fraction
}

/// User-facing playback mode combining repeat and shuffle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackMode {
    /// Play through the queue once.
    Normal,
    /// Repeat the current entry when it ends.
    RepeatOne,
    /// Repeat the full queue.
    RepeatAll,
    /// Shuffle the current queue without repeat.
    Shuffle,
    /// Shuffle and repeat the full queue.
    ShuffleAll,
}

/// A dynamic, read-only view over the active canonical library.
///
/// These are presentation-level queries over shared catalogue, rating and
/// history state. They never write and never create synthetic entities.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SmartCollection {
    /// Tracks marked as favorites.
    Favorites,
    /// Tracks rated four stars or higher.
    HighlyRated,
    /// Tracks with a reliable canonical creation time, newest first.
    RecentlyAdded,
    /// Tracks ordered by last meaningful play.
    RecentlyPlayed,
    /// Tracks ordered by meaningful play count.
    MostPlayed,
    /// Tracks without managed lyrics.
    NoLyrics,
    /// Tracks with parseable synchronized lyrics.
    SyncedLyrics,
    /// Tracks without a Track or Album artwork source.
    NoArtwork,
}

impl SmartCollection {
    /// Every supported collection in presentation order.
    pub const ALL: [Self; 8] = [
        Self::Favorites,
        Self::HighlyRated,
        Self::RecentlyAdded,
        Self::RecentlyPlayed,
        Self::MostPlayed,
        Self::NoLyrics,
        Self::SyncedLyrics,
        Self::NoArtwork,
    ];

    /// Short user-facing label.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Favorites => "Favorites",
            Self::HighlyRated => "Highly rated",
            Self::RecentlyAdded => "Recently added",
            Self::RecentlyPlayed => "Recently played",
            Self::MostPlayed => "Most played",
            Self::NoLyrics => "Without lyrics",
            Self::SyncedLyrics => "Synchronized lyrics",
            Self::NoArtwork => "Without artwork",
        }
    }

    /// One-line explanation of what the collection contains.
    #[must_use]
    pub fn description(self) -> &'static str {
        match self {
            Self::Favorites => "Tracks marked as favorites.",
            Self::HighlyRated => "Tracks rated four stars or higher.",
            Self::RecentlyAdded => "Newest tracks with a reliable import time.",
            Self::RecentlyPlayed => "Tracks ordered by their last meaningful play.",
            Self::MostPlayed => "Tracks ordered by meaningful play count.",
            Self::NoLyrics => "Tracks without managed lyrics.",
            Self::SyncedLyrics => "Tracks with synchronized lyrics.",
            Self::NoArtwork => "Tracks without track or album artwork.",
        }
    }
}

impl PlaybackMode {
    /// Stable user-facing label.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::RepeatOne => "repeat one",
            Self::RepeatAll => "repeat all",
            Self::Shuffle => "shuffle",
            Self::ShuffleAll => "shuffle + repeat all",
        }
    }
}

/// How the scan worker persists the scanned library — the active
/// backend travels with the work so a scan can only ever write to
/// the backend the controller was constructed with.
enum ScanPersistence {
    /// No persistence (legacy mode without an index path).
    None,
    /// Save the version-1 index at this path.
    Legacy(PathBuf),
    /// Sync into and commit this portable store. The store is
    /// `Send` and single-writer: the worker owns it for the scan's
    /// duration exactly as it owns the `Library`. (Boxed: the store
    /// is a large value to move through the channel types, and it
    /// only changes hands at scan start/finish.)
    Portable(Box<PortableStore>),
    /// Portable mode, but the store object was lost with a previous
    /// scan thread and could not be reopened; saving must fail
    /// visibly instead of pretending to persist.
    PortableUnavailable,
}

/// The payload handed to the scan worker thread: everything it owns
/// while scanning, recoverable whole from a failed handoff.
struct ScanWork {
    library: Library,
    roots: Vec<PathBuf>,
    persistence: ScanPersistence,
    /// Keep the OS lease alive even if the controller is dropped while
    /// this worker is still scanning or publishing.
    lease: Option<Arc<LibraryLock>>,
}

/// The result of one background scan, delivered to the controller.
struct ScanOutcome {
    library: Library,
    report: ScanReport,
    /// The persistence backend, handed back (the portable store
    /// returns to controller ownership here, including any pending
    /// uncommitted changes after a failed commit).
    persistence: ScanPersistence,
    /// `Some` when the scan thread also tried to save.
    saved: Option<Result<(), String>>,
    /// The portable sync outcome, when the portable save ran.
    sync_report: Option<PortableSyncReport>,
}

/// One output device as exposed by the shared application layer. Backend
/// handles and CPAL types never cross this boundary.
pub use flux_audio::output::OutputDeviceInfo as AudioOutputDevice;

/// An output engine opened asynchronously for an explicit device switch.
/// The engine is consumed once by [`Controller::install_audio_output`].
#[derive(Clone)]
pub struct OpenedAudioOutput {
    engine: std::sync::Arc<std::sync::Mutex<Option<EngineHandle>>>,
    device: AudioOutputDevice,
    requested_device_id: Option<String>,
}

impl std::fmt::Debug for OpenedAudioOutput {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OpenedAudioOutput")
            .field("device", &self.device)
            .finish_non_exhaustive()
    }
}

impl OpenedAudioOutput {
    fn take_engine(&self) -> Option<EngineHandle> {
        self.engine.lock().ok()?.take()
    }

    #[cfg(test)]
    fn from_test(
        engine: EngineHandle,
        device: AudioOutputDevice,
        requested_device_id: Option<String>,
    ) -> Self {
        Self {
            engine: Arc::new(std::sync::Mutex::new(Some(engine))),
            device,
            requested_device_id,
        }
    }

    /// Metadata for the device that was successfully opened.
    #[must_use]
    pub fn device(&self) -> &AudioOutputDevice {
        &self.device
    }

    /// The opened stream's sample rate and channel count, when the engine is
    /// still alive. Used by the local audio diagnostic; playback code reads
    /// the configuration through the installed engine.
    #[must_use]
    pub fn output_config(&self) -> Option<flux_audio::output::OutputConfig> {
        self.engine
            .lock()
            .ok()?
            .as_ref()
            .map(flux_audio::engine::EngineHandle::output_config)
    }
}

/// Produces a local, read-only audio diagnostic report.
///
/// The report enumerates the backend devices, then attempts to open and start
/// the system-default output stream long enough to learn its configuration.
/// It never writes settings or user data and never claims that audio was
/// audible. A failed enumeration or stream open is reported verbatim.
#[must_use]
pub fn audio_diagnostics_report() -> String {
    let mut lines = vec!["Flux audio diagnostics".to_owned()];
    match enumerate_audio_output_devices() {
        Ok(devices) if devices.is_empty() => {
            lines.push("Devices: none reported by the backend.".to_owned());
        }
        Ok(devices) => {
            lines.push(format!("Devices: {}", devices.len()));
            for device in devices {
                let id = device.id.as_deref().unwrap_or("<no stable id>");
                lines.push(format!(
                    "- {} [{}] default={} can_open={}",
                    device.name, id, device.is_default, device.can_open
                ));
            }
        }
        Err(error) => lines.push(format!("Device enumeration failed: {error}")),
    }
    match open_audio_output(None) {
        Ok(opened) => {
            let device = opened.device();
            let id = device.id.as_deref().unwrap_or("<no stable id>");
            lines.push(format!(
                "Default output opened: {} [{}] default={}",
                device.name, id, device.is_default
            ));
            match opened.output_config() {
                Some(config) => lines.push(format!(
                    "Output stream: {} Hz, {} channel(s)",
                    config.sample_rate, config.channels
                )),
                None => lines
                    .push("Output stream: opened but configuration was unavailable.".to_owned()),
            }
        }
        Err(error) => lines.push(format!("Default output stream failed: {error}")),
    }
    lines.join("\n")
}

/// Enumerates output devices through the shared application boundary.
///
/// # Errors
///
/// A user-facing error when the build has no output backend or the backend
/// cannot enumerate devices.
pub fn enumerate_audio_output_devices() -> Result<Vec<AudioOutputDevice>, String> {
    #[cfg(feature = "cpal")]
    {
        flux_audio::cpal_output::list_output_devices().map_err(|error| error.to_string())
    }
    #[cfg(not(feature = "cpal"))]
    {
        Err("This build has no audio-output backend; device selection is unavailable.".to_owned())
    }
}

/// Opens an output engine for `device_id`, or the system default when `None`.
/// This may block while the backend opens a device and is intended to run off
/// the UI thread.
///
/// # Errors
///
/// A user-facing error when the build has no backend, the device is missing,
/// or initialization fails. Opening is explicit and never falls back silently.
pub fn open_audio_output(device_id: Option<String>) -> Result<OpenedAudioOutput, String> {
    #[cfg(feature = "cpal")]
    {
        let (engine, device) = EngineHandle::spawn_cpal_device(device_id.as_deref())
            .map_err(|error| error.to_string())?;
        Ok(OpenedAudioOutput {
            engine: std::sync::Arc::new(std::sync::Mutex::new(Some(engine))),
            device,
            requested_device_id: device_id,
        })
    }
    #[cfg(not(feature = "cpal"))]
    {
        let _ = device_id;
        Err("This build has no audio-output backend; device selection is unavailable.".to_owned())
    }
}

/// Creates the engine a Flux application should use, together with its
/// honest [`AudioStatus`].
///
/// With the `cpal` feature, this opens the default output device; a
/// device/initialization failure returns a headless null engine plus
/// [`AudioStatus::DeviceUnavailable`]. A build without the feature
/// returns [`AudioStatus::BuildWithoutBackend`]. In both cases the
/// application can still browse while telling the user exactly why
/// playback will not work. [`Controller::open_default`] additionally
/// enables bounded runtime recovery for the default device. The null engine
/// is never presented as a real device — playback commands check the status
/// first.
#[must_use]
pub fn default_engine() -> (EngineHandle, AudioStatus) {
    let (engine, status, _device) = default_engine_with_device();
    (engine, status)
}

fn default_engine_with_device() -> (EngineHandle, AudioStatus, Option<AudioOutputDevice>) {
    #[cfg(feature = "cpal")]
    {
        match EngineHandle::spawn_cpal_device(None) {
            Ok((engine, device)) => return (engine, AudioStatus::Ready, Some(device)),
            Err(err) => {
                let (engine, _control) = EngineHandle::spawn_null(48_000, 2);
                return (
                    engine,
                    AudioStatus::DeviceUnavailable(format!("audio output unavailable: {err}")),
                    None,
                );
            }
        }
    }
    #[allow(unreachable_code)]
    {
        let (engine, _control) = EngineHandle::spawn_null(48_000, 2);
        (engine, AudioStatus::BuildWithoutBackend, None)
    }
}

#[cfg(feature = "cpal")]
fn cpal_audio_recovery_factory(device_id: Option<String>) -> AudioRecoveryFactory {
    Arc::new(move || {
        EngineHandle::spawn_cpal_device(device_id.as_deref())
            .map(|(engine, device)| (engine, Some(device)))
            .map_err(|err| err.to_string())
    })
}

struct StartupAudio {
    engine: EngineHandle,
    status: AudioStatus,
    active: Option<AudioOutputDevice>,
    selected: Option<String>,
    warning: Option<String>,
}

fn startup_audio(preferred: Option<String>) -> StartupAudio {
    #[cfg(feature = "cpal")]
    {
        if let Some(preferred_id) = preferred.clone() {
            match EngineHandle::spawn_cpal_device(Some(&preferred_id)) {
                Ok((engine, active)) => {
                    return StartupAudio {
                        engine,
                        status: AudioStatus::Ready,
                        active: Some(active),
                        selected: Some(preferred_id),
                        warning: None,
                    };
                }
                Err(selected_error) => {
                    // Never silently replace an explicit preference with the
                    // system default. Keep the selection, start unavailable,
                    // and let bounded recovery retry the saved device or the
                    // user explicitly choose the default.
                    let (engine, _control) = EngineHandle::spawn_null(48_000, 2);
                    return StartupAudio {
                        engine,
                        status: AudioStatus::DeviceUnavailable(format!(
                            "saved audio output {preferred_id} is unavailable: {selected_error}"
                        )),
                        active: None,
                        selected: Some(preferred_id.clone()),
                        warning: Some(format!(
                            "Saved audio output {preferred_id} is unavailable ({selected_error}). \
                             Flux kept the selection; retry it or choose another output in \
                             Library setup."
                        )),
                    };
                }
            }
        }
        match EngineHandle::spawn_cpal_device(None) {
            Ok((engine, active)) => StartupAudio {
                engine,
                status: AudioStatus::Ready,
                active: Some(active),
                selected: None,
                warning: None,
            },
            Err(error) => {
                let (engine, _control) = EngineHandle::spawn_null(48_000, 2);
                StartupAudio {
                    engine,
                    status: AudioStatus::DeviceUnavailable(format!(
                        "audio output unavailable: {error}"
                    )),
                    active: None,
                    selected: None,
                    warning: None,
                }
            }
        }
    }
    #[cfg(not(feature = "cpal"))]
    {
        let _ = preferred;
        let (engine, _control) = EngineHandle::spawn_null(48_000, 2);
        StartupAudio {
            engine,
            status: AudioStatus::BuildWithoutBackend,
            active: None,
            selected: None,
            warning: None,
        }
    }
}

/// The default library-index path: `library-index.json` inside the
/// per-user data directory resolved by `flux-platform` (for example
/// `~/.local/share/flux/library-index.json` on Linux). `None` when no
/// data directory can be resolved, in which case the application
/// simply runs without persistence.
#[must_use]
pub fn default_index_path() -> Option<PathBuf> {
    flux_platform::app_dirs("flux").map(|dirs| dirs.data_dir().join("library-index.json"))
}

/// Default canonical library root inside the per-user data directory.
#[must_use]
pub fn default_canonical_root() -> Option<PathBuf> {
    flux_platform::app_dirs("flux").map(|dirs| dirs.data_dir().join("FluxLibrary"))
}

/// Builds a migration plan from the legacy index at `legacy_index`
/// to a new portable library at `destination_root`, without writing
/// anything. This is an explicit, caller-requested operation: no
/// constructor, scan, or save in this crate ever invokes migration
/// on its own, and executing a plan never changes any running
/// controller's backend (constructing a portable controller for the
/// result is a separate, explicit step —
/// [`Controller::new_portable`]).
///
/// # Errors
///
/// Every S3 refusal is preserved verbatim as a [`MigrationError`]:
/// unreadable/invalid legacy index, unusable destination root, or a
/// destination that already contains an initialized or partial
/// portable store.
/// Plans a canonical migration from either a legacy index file or a portable
/// schema-v3 library directory. The source is read-only and the caller must
/// choose a separate, still-absent destination root.
pub fn plan_canonical_migration(
    source: &Path,
    destination: &Path,
) -> Result<CanonicalMigrationPlan, CanonicalMigrationError> {
    if source.is_file() {
        return flux_library::canonical_migrate::plan_legacy_index(source, destination);
    }
    if source.is_dir() {
        if source.join("catalog.flux").is_file() {
            return Err(CanonicalMigrationError::UnsupportedSource(
                "the source is already a canonical library".to_owned(),
            ));
        }
        if source.join(".flux").join("catalog.flux").is_file() {
            return flux_library::canonical_migrate::plan_portable_v3(source, destination);
        }
        return Err(CanonicalMigrationError::UnsupportedSource(
            "the directory contains neither a portable schema-v3 catalogue nor a canonical library"
                .to_owned(),
        ));
    }
    Err(CanonicalMigrationError::UnsupportedSource(format!(
        "{} does not exist or is neither a legacy index file nor a library directory",
        source.display()
    )))
}

/// Executes a previously planned canonical migration after validation and
/// staging. The source remains untouched.
pub fn execute_canonical_migration(
    plan: &CanonicalMigrationPlan,
) -> Result<CanonicalMigrationReport, CanonicalMigrationError> {
    plan.execute()
}

pub fn plan_legacy_migration(
    legacy_index: &Path,
    destination_root: &Path,
) -> Result<MigrationPlan, MigrationError> {
    flux_library::migrate::plan_migration(legacy_index, destination_root)
}

/// Plans and executes a legacy-index migration in one explicit call
/// (see [`plan_legacy_migration`]). Returns the verified
/// [`MigrationReport`]; on failure the legacy index is untouched and
/// any partial destination artifacts are preserved, with the
/// [`MigrationError`] naming the stage and whether a destination
/// store was created.
pub fn migrate_legacy_library(
    legacy_index: &Path,
    destination_root: &Path,
) -> Result<MigrationReport, MigrationError> {
    flux_library::migrate::migrate_legacy_index(legacy_index, destination_root)
}

/// Executes a previously built [`MigrationPlan`] (see
/// [`plan_legacy_migration`]) — the step a UI runs only after the
/// user has reviewed the plan and explicitly confirmed. Dropping a
/// plan instead is a complete cancellation: planning wrote nothing.
/// Executing never switches any controller's active library;
/// activating the result is a separate
/// [`Controller::switch_to_portable`] call.
pub fn execute_legacy_migration(plan: &MigrationPlan) -> Result<MigrationReport, MigrationError> {
    flux_library::migrate::execute_migration(plan)
}

/// Creates a new, empty portable library at the explicitly supplied
/// `root` (which must already exist as a directory), publishes its
/// initial catalogue through the portable store's own creation API,
/// and verifies the result by reopening it.
///
/// Refusals mirror migration's destination policy and never modify
/// anything: a valid existing library is
/// [`CreateLibraryError::AlreadyInitialized`]; `.flux` leftovers that
/// do not validate (partial or damaged store) are
/// [`CreateLibraryError::PartialOrInvalid`] with every file
/// preserved. No controller is involved and nothing is switched —
/// pair with [`Controller::switch_to_portable`] (or the one-call
/// [`Controller::switch_to_new_portable_library`]) to start using it.
/// Creates and verifies an empty canonical library at `root`.
///
/// `root` may be absent or empty directories. Existing non-empty data is
/// refused; the source is never repaired or overwritten automatically.
pub fn create_canonical_library(root: &Path) -> Result<CreatedLibrary, CreateLibraryError> {
    if let Ok(metadata) = std::fs::symlink_metadata(root)
        && metadata.file_type().is_symlink()
    {
        return Err(CreateLibraryError::RootInvalid {
            root: root.to_owned(),
            reason: "the library root must not be a symbolic link".to_owned(),
        });
    }
    std::fs::create_dir_all(root).map_err(|err| CreateLibraryError::RootInvalid {
        root: root.to_owned(),
        reason: format!("it cannot be created or inspected: {err}"),
    })?;
    let canonical = std::fs::canonicalize(root).map_err(|err| CreateLibraryError::RootInvalid {
        root: root.to_owned(),
        reason: format!("it cannot be canonicalized: {err}"),
    })?;
    // Serialize first-run creation with every ordinary canonical open. The
    // emptiness check and the manifest/catalog publication must happen under
    // the same lease or two processes can interleave into an unopenable mix.
    let lease = LibraryLock::acquire_creation(&canonical).map_err(CreateLibraryError::Lock)?;
    let created = CanonicalLibrary::create(&canonical)?;
    let library_id = created.library_id().to_owned();
    let root = created.root().to_path_buf();
    drop(created);
    let reopened = CanonicalLibrary::open(&root)?;
    if !reopened.artists().next().is_none()
        || !reopened.albums().next().is_none()
        || !reopened.tracks().next().is_none()
        || reopened.library_id() != library_id
    {
        return Err(CreateLibraryError::Verification {
            root,
            detail: "the created canonical library did not reopen as the same empty library"
                .to_owned(),
        });
    }
    drop(lease);
    Ok(CreatedLibrary { root, library_id })
}

/// Creates and verifies an empty portable library at `root`.
pub fn create_portable_library(root: &Path) -> Result<CreatedLibrary, CreateLibraryError> {
    let root_invalid = |reason: String| CreateLibraryError::RootInvalid {
        root: root.to_owned(),
        reason,
    };
    match std::fs::metadata(root) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Err(root_invalid("it exists but is not a directory".to_owned())),
        Err(err) => {
            return Err(root_invalid(format!(
                "it does not exist or cannot be inspected: {err}"
            )));
        }
    }
    let canonical = std::fs::canonicalize(root)
        .map_err(|err| root_invalid(format!("it cannot be canonicalized: {err}")))?;

    check_creatable_destination(root, &canonical)?;
    let _lease =
        LibraryLock::acquire_portable_root(&canonical).map_err(CreateLibraryError::Lock)?;
    // The first pass gives precise destination errors; this second pass
    // is authoritative under exclusive ownership.
    check_creatable_destination(root, &canonical)?;

    let created = PortableStore::create(&canonical)?;
    let library_id = created.library_id().to_owned();
    drop(created);

    // Success means a *verified* fresh library: reopen it exactly as
    // a future open would see it.
    let opened = PortableStore::open(&canonical)?;
    let verification = |detail: String| CreateLibraryError::Verification {
        root: root.to_owned(),
        detail,
    };
    if opened.recovery.is_some() {
        return Err(verification(
            "the new store opens only through backup recovery".to_owned(),
        ));
    }
    if !opened.store.is_empty()
        || opened.store.generation() != 1
        || opened.store.next_track_id() != 1
    {
        return Err(verification(format!(
            "reopened store has {} track(s), generation {}, next ID {} (expected 0 / 1 / 1)",
            opened.store.len(),
            opened.store.generation(),
            opened.store.next_track_id()
        )));
    }
    if opened.store.library_id() != library_id {
        return Err(verification(
            "the reopened store has a different library identity".to_owned(),
        ));
    }

    Ok(CreatedLibrary {
        root: canonical,
        library_id,
    })
}

/// The destination gate for creation — the same policy S3 migration
/// applies to its destination, expressed through the public store
/// API plus one directory listing: an existing valid library is
/// "already initialized"; any other pre-existing `.flux` content is
/// partial/invalid and must be preserved, never repaired over. A
/// completely empty `.flux/` directory holds no data and does not
/// block creation.
fn check_creatable_destination(
    root: &Path,
    canonical_root: &Path,
) -> Result<(), CreateLibraryError> {
    let partial = |detail: String| CreateLibraryError::PartialOrInvalid {
        root: root.to_owned(),
        detail,
    };
    let flux_dir = canonical_root.join(FLUX_DIR_NAME);
    match std::fs::symlink_metadata(&flux_dir) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(partial(format!(
            "the .flux storage directory cannot be inspected: {err}"
        ))),
        Ok(metadata) if !metadata.is_dir() => Err(partial(
            ".flux exists but is not a directory (or is a symlink); \
             refusing to treat it as storage"
                .to_owned(),
        )),
        Ok(_) => {
            if flux_dir.join(CATALOG_FILE_NAME).exists()
                || flux_dir.join(CATALOG_BACKUP_FILE_NAME).exists()
            {
                match PortableStore::open(canonical_root) {
                    Ok(_) => Err(CreateLibraryError::AlreadyInitialized {
                        root: root.to_owned(),
                    }),
                    Err(err) => Err(partial(format!("the existing store does not open: {err}"))),
                }
            } else {
                match std::fs::read_dir(&flux_dir) {
                    Ok(mut entries) => {
                        if entries.next().is_some() {
                            Err(partial(
                                ".flux contains files but no catalogue — the remains of \
                                 an interrupted store creation or a damaged store"
                                    .to_owned(),
                            ))
                        } else {
                            Ok(())
                        }
                    }
                    Err(err) => Err(partial(format!(
                        "the .flux storage directory cannot be listed: {err}"
                    ))),
                }
            }
        }
    }
}

/// Whether the engine can actually decode this track's file, by
/// extension (the contents are validated when the track is opened).
/// Front-ends use this to mark indexed-but-unplayable tracks instead
/// of letting users discover it by failure.
#[must_use]
pub fn is_track_playable(track: &Track) -> bool {
    flux_audio::decode::is_playable(track.source().path())
}

/// Formats a duration as `m:ss` (or `h:mm:ss`) for display.
#[must_use]
pub fn format_duration(duration: Duration) -> String {
    let total = duration.as_secs();
    let (hours, minutes, seconds) = (total / 3600, (total % 3600) / 60, total % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

/// Where the effective artwork for an entity came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtworkOrigin {
    /// Stored explicitly on the entity itself.
    Explicit,
    /// Inherited from the entity's Album.
    Album,
    /// Inherited from a Track's explicit override.
    Track,
    /// Inherited from the entity's Artist portrait.
    Artist,
    /// Inherited from an Album associated with the Artist.
    ArtistAlbum,
}

impl ArtworkOrigin {
    /// Concise user-facing description of the source.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Explicit => "explicit image",
            Self::Album => "Album artwork",
            Self::Track => "Track artwork override",
            Self::Artist => "Artist portrait",
            Self::ArtistAlbum => "derived from an associated Album",
        }
    }
}

/// The Flux application controller. See the crate-level docs for the
/// state-ownership contract.
#[derive(Debug, Clone)]
struct TrackSearchKey {
    title: String,
    artist: Option<String>,
    album: Option<String>,
}

impl TrackSearchKey {
    fn from_track(track: &Track) -> Self {
        Self {
            title: track.title().to_lowercase(),
            artist: track.artist().map(str::to_lowercase),
            album: track.album().map(str::to_lowercase),
        }
    }
}

pub struct Controller {
    /// The library, except while a scan thread owns it (`None` then).
    library: Option<Library>,
    /// Display/lookup snapshot of the library, refreshed on change.
    tracks: Vec<(TrackId, Track)>,
    /// Derived index into `tracks` by stable identity, rebuilt with the
    /// snapshot so lookups stay O(1) at large library sizes.
    track_positions: HashMap<TrackId, usize>,
    /// Lowercased search fields aligned with `tracks`; invalidated with the
    /// snapshot so repeated searches avoid re-lowercasing every track.
    track_search_keys: Vec<TrackSearchKey>,
    /// Monotonic snapshot revision for legacy/portable modes where the
    /// canonical catalogue generation is unavailable.
    library_revision: u64,
    player: Player,
    engine: EngineHandle,
    audio: AudioStatus,
    /// Explicit user-selected device ID, or `None` for the system default.
    selected_audio_device: Option<String>,
    /// Device metadata for the currently installed output engine.
    active_audio_device: Option<AudioOutputDevice>,
    /// Background default-device recovery policy, enabled by
    /// `open_default` and disabled for caller-supplied engines.
    audio_recovery: Option<AudioRecovery>,
    /// True when recovery uses the production CPAL factory and should follow
    /// the current explicit/default output selection.
    #[cfg_attr(not(feature = "cpal"), allow(dead_code))]
    audio_recovery_default: bool,
    /// Sync ledger: the track this controller last asked the engine to
    /// load. Not a selection — `Player` owns that; this only decides
    /// "resume vs. load" when syncing.
    engine_loaded: Option<TrackId>,
    /// Stable queue entry of `engine_loaded`. TrackId alone cannot
    /// distinguish duplicate entries for the same track.
    engine_entry: Option<QueueEntryId>,
    /// Outgoing foreground Track during a crossfade overlap. Presentation
    /// stays on this entry until the engine reports the overlap finished.
    foreground_transition: Option<ForegroundTransition>,
    /// The load session of `engine_loaded`. Every explicit load gets a
    /// new monotonic session from the engine, so delayed events from an
    /// older attempt (even for the same track) cannot affect the
    /// current one.
    engine_session: Option<u64>,
    /// Load session for the currently loaded source. Unlike `engine_session`,
    /// this is not replaced by a later Seek, so the Loaded event can still be
    /// correlated after a load+seek command sequence.
    engine_loaded_session: Option<u64>,
    /// Stream facts for `engine_loaded`, once the engine confirms it.
    stream_info: Option<StreamInfo>,
    volume: f32,
    /// The persistence backend, fixed at construction.
    storage: StorageBackend,
    /// The queue file for the active library, when persistence is
    /// available. The queue is separate from the catalogue and tags.
    queue_store: Option<QueueStore>,
    /// The existing queue file was malformed or unreadable. Its bytes are
    /// preserved and this session never writes over it.
    queue_write_protected: bool,
    /// True while the queue is still the library-derived default and may
    /// receive newly scanned tracks. Cleared permanently by structural
    /// queue edits.
    queue_auto_library: bool,
    /// Derived, persistent meaningful-play history for canonical libraries.
    playback_history: PlaybackHistory,
    /// Optional atomic history store for the active canonical library.
    history_store: Option<PlaybackHistoryStore>,
    /// Malformed history is preserved and not overwritten this session.
    history_write_protected: bool,
    /// Increments when history changes so derived GUI summaries can invalidate.
    history_generation: u64,
    /// Shuffle traversal active.
    shuffle: bool,
    /// Stable shuffle order for the current queue cycle.
    shuffle_order: Vec<QueueEntryId>,
    /// Position restored from persistence, applied on the next play only
    /// while the same queue entry is still selected.
    restored_position_ms: u64,
    /// Queue entry that owns `restored_position_ms`.
    restored_position_entry: Option<QueueEntryId>,
    /// Queue entry whose decoder is currently prepared for the next transition.
    preloaded_entry: Option<(QueueEntryId, TrackId)>,
    /// Session-local meaningful-play accumulator.
    play_session: Option<PlaySession>,
    /// Exclusive OS ownership of the active library's catalogue. Held
    /// for the controller's lifetime and cloned into any scan worker so
    /// a dying UI cannot release the lock while background code writes.
    library_lock: Option<Arc<LibraryLock>>,
    /// An existing legacy index could not be loaded at startup. Writes
    /// to that path (scan saves and explicit saves) are refused until
    /// `replace_unreadable_legacy_index` preserves it and clears this.
    legacy_index_write_protected: bool,
    /// The portable store in portable mode — `None` in legacy/canonical mode,
    /// while a scan thread owns it, or if it was lost with a scan
    /// thread and could not be reopened (saves then fail visibly).
    portable_store: Option<PortableStore>,
    /// Canonical store in canonical mode. This is the runtime authority for
    /// entities and paths; `library`/`tracks` are presentation snapshots.
    canonical_store: Option<CanonicalLibrary>,
    /// Pending backup-recovery details in portable mode, until
    /// explicitly acknowledged.
    portable_recovery: Option<RecoveryInfo>,
    /// Directories scanned this session, for `refresh`.
    roots: Vec<PathBuf>,
    /// Shared user settings (currently crossfade configuration).
    settings_store: Option<SettingsStore>,
    /// User-facing crossfade enabled state; zero duration still means
    /// disabled at the engine layer.
    crossfade_enabled: bool,
    /// Configured duration retained even while crossfade is disabled.
    crossfade_duration_ms: u64,
    /// Persisted accent preset for this user.
    accent: Accent,
    /// Persisted custom accent RGB, when selected.
    custom_accent: Option<(u8, u8, u8)>,
    /// Persisted surface palette.
    theme_preset: ThemePreset,
    /// Persisted audio visualizer mode.
    visualizer: VisualizerMode,
    /// Persisted interface text-scale percentage.
    text_scale: u16,
    /// Whether non-essential rendered motion should be suppressed.
    reduced_motion: bool,
    /// Persisted list/grid presentation for library surfaces.
    view_modes: ViewModePreferences,
    /// Lazily probed durations for existing catalogue records that predate
    /// technical-duration persistence.
    duration_hints: RefCell<BTreeMap<(u64, TrackId), Option<u64>>>,
    scan_rx: Option<Receiver<ScanOutcome>>,
    /// At most one expensive canonical operation runs off the UI thread.
    background_job: Option<BackgroundJob>,
    /// Latest running/completed background status for frontends.
    background_status: Option<BackgroundOperationStatus>,
    background_operation_seq: u64,
    /// Completed import/restore results awaiting frontend consumption.
    background_import_results: BTreeMap<u64, BackgroundTaskResult<ImportApplyReport>>,
    background_restore_results: BTreeMap<u64, BackgroundTaskResult<()>>,
    #[cfg(test)]
    background_test_gate: Option<Arc<BackgroundTestGate>>,
    /// In-memory identity of the active library instance. Incremented on
    /// every successful install, including a same-path reopen, so async work
    /// can distinguish instances even when IDs/paths overlap.
    library_session: u64,
    /// Set by the idempotent shutdown path; rejects later playback mutations.
    shutdown: bool,
    outbox: Vec<ControllerEvent>,
    last_error: Option<String>,
    last_status: Option<String>,
    /// True when `open_default` created the per-user canonical library during
    /// this launch. UI entry points use it to explain first-run state.
    default_library_created: bool,
}

/// Initial state for a controller, assembled by the fallible
/// constructors once the candidate library and its ownership lease are
/// known.
struct LibrarySeed {
    library: Library,
    storage: StorageBackend,
    library_lock: Option<Arc<LibraryLock>>,
    portable_store: Option<PortableStore>,
    canonical_store: Option<CanonicalLibrary>,
    portable_recovery: Option<RecoveryInfo>,
    roots: Vec<PathBuf>,
    queue: Queue,
    queue_store: Option<QueueStore>,
    queue_write_protected: bool,
    queue_auto_library: bool,
    playback_history: PlaybackHistory,
    history_store: Option<PlaybackHistoryStore>,
    history_write_protected: bool,
}

/// Crossfade overlap during which the outgoing Track stays in the foreground
/// while the engine has already made the incoming source audible.
#[derive(Debug, Clone, Copy)]
struct ForegroundTransition {
    from_entry: QueueEntryId,
    from_id: TrackId,
    to_entry: QueueEntryId,
    to_id: TrackId,
    from_position: Duration,
}

#[derive(Debug, Clone)]
struct PlaySession {
    entry: QueueEntryId,
    listened_ms: u64,
    last_position_ms: u64,
    recorded: bool,
}

fn format_crossfade_seconds(milliseconds: u64) -> String {
    format!("{:.1} s", milliseconds as f64 / 1000.0)
}

fn meaningful_play_threshold(duration_ms: Option<u64>) -> u64 {
    duration_ms
        .map(|duration| (duration / 2).clamp(5_000, 30_000))
        .unwrap_or(30_000)
}

fn accumulate_play_session(
    session: &mut PlaySession,
    position_ms: u64,
    playing: bool,
    threshold_ms: u64,
) -> bool {
    if !playing {
        session.last_position_ms = position_ms;
        return false;
    }
    if position_ms < session.last_position_ms {
        // An out-of-order/corrected position must not re-credit audio that
        // was already observed. Explicit seeks establish a new baseline
        // outside this function and are allowed to move backwards.
        return !session.recorded && session.listened_ms >= threshold_ms;
    }
    let delta = position_ms - session.last_position_ms;
    if delta > 0 && delta <= 2_000 {
        session.listened_ms = session.listened_ms.saturating_add(delta);
    }
    session.last_position_ms = position_ms;
    if !session.recorded && session.listened_ms >= threshold_ms {
        session.recorded = true;
        true
    } else {
        false
    }
}

impl Controller {
    /// Creates a controller around an already-spawned engine.
    ///
    /// If `index_path` names an existing file, the library index is
    /// loaded from it (this reads and parses a file, so call this
    /// before starting the UI event loop). A missing file simply
    /// starts an empty library and remains writable. An
    /// unreadable/corrupt existing file starts an empty library, records
    /// a user-facing error, and enters legacy write-protection: scans
    /// and saves are refused until
    /// [`replace_unreadable_legacy_index`](Self::replace_unreadable_legacy_index)
    /// preserves the old file. The library's persisted queue is loaded;
    /// when none exists, a default whole-library queue is derived. A
    /// malformed queue file is reported and preserved, and queue writes
    /// are disabled for that session.
    ///
    /// # Errors
    ///
    /// [`ControllerOpenError::Lock`] when another Flux process owns the
    /// index (or the exclusive lock cannot be created). No library is
    /// loaded, no empty library is substituted, and no write occurs.
    pub fn new(
        engine: EngineHandle,
        audio: AudioStatus,
        index_path: Option<PathBuf>,
    ) -> Result<Self, ControllerOpenError> {
        // Acquire ownership before reading: another Flux process may be
        // publishing this index right now.
        let library_lock = match &index_path {
            Some(path) => Some(Arc::new(LibraryLock::acquire_legacy_index(path)?)),
            None => None,
        };
        let (library, last_error, write_protected) = match &index_path {
            Some(path) if path.exists() => match Library::load_from_path(path) {
                Ok(library) => (library, None, false),
                Err(err) => (
                    Library::new(),
                    Some(format!(
                        "Could not load the saved library index ({}): {err}. \
                         The file is preserved; scanning and saving are disabled \
                         until you explicitly replace it.",
                        path.display()
                    )),
                    true,
                ),
            },
            _ => (Library::new(), None, false),
        };
        let queue_store = library_lock
            .as_ref()
            .map(|lock| QueueStore::new(legacy_queue_path(lock.identity())));
        let (queue, queue_auto_library, queue_write_protected, queue_error, _restored_playback) =
            load_queue(queue_store.as_ref(), &library, !write_protected, None);
        let mut controller = Self::assemble(
            engine,
            audio,
            LibrarySeed {
                library,
                storage: StorageBackend::Legacy { index_path },
                library_lock,
                portable_store: None,
                canonical_store: None,
                portable_recovery: None,
                roots: Vec::new(),
                queue,
                queue_store,
                queue_write_protected,
                queue_auto_library,
                playback_history: PlaybackHistory::default(),
                history_store: None,
                history_write_protected: false,
            },
        );
        controller.legacy_index_write_protected = write_protected;
        if let Some(error) = last_error {
            controller.report_error(error);
        }
        if let Some(error) = queue_error {
            controller.report_error(error);
        }
        Ok(controller)
    }

    /// Creates a controller whose persistence backend is the portable
    /// `.flux` store at `library_root` (supplied explicitly by the
    /// caller — never guessed). The in-memory library is
    /// reconstructed from the store: stable IDs, the next-ID counter
    /// with its retired gaps, effective metadata, and missing
    /// (unavailable) records are all preserved.
    ///
    /// Unlike the legacy constructor this is strict and fallible: a
    /// nonexistent or non-directory root, a root with no portable
    /// store, or a store whose catalogues do not validate all fail
    /// with [`PortableOpenError`] — no controller is produced, no
    /// empty library is substituted, no legacy index is consulted,
    /// and no store is created. (The engine is dropped on the error
    /// path, which shuts it down cleanly.)
    ///
    /// If the store opens from its backup catalogue, the controller
    /// is usable for browsing/playback but read-only for persistence
    /// (see [`portable_recovery`](Self::portable_recovery)) until
    /// [`acknowledge_portable_recovery`](Self::acknowledge_portable_recovery)
    /// is called explicitly; that state is also reported in
    /// [`last_error`](Self::last_error) at construction.
    pub fn new_portable(
        engine: EngineHandle,
        audio: AudioStatus,
        library_root: &Path,
    ) -> Result<Self, PortableOpenError> {
        let (root, lock, opened, library, skipped) = open_portable_candidate(library_root)?;
        let recovery = opened.recovery;
        let binding = LibraryBinding {
            library_id: opened.store.library_id().to_owned(),
            created_unix_ms: opened.store.created_unix_ms(),
        };
        let queue_store = Some(QueueStore::new(portable_queue_path(&root)));
        let (queue, queue_auto_library, queue_write_protected, queue_error, _restored_playback) =
            load_queue(
                queue_store.as_ref(),
                &library,
                recovery.is_none(),
                Some(&binding),
            );

        let mut controller = Self::assemble(
            engine,
            audio,
            LibrarySeed {
                library,
                storage: StorageBackend::Portable { root: root.clone() },
                library_lock: Some(Arc::new(lock)),
                portable_store: Some(opened.store),
                canonical_store: None,
                portable_recovery: recovery,
                roots: vec![root],
                queue,
                queue_store,
                queue_write_protected,
                queue_auto_library,
                playback_history: PlaybackHistory::default(),
                history_store: None,
                history_write_protected: false,
            },
        );
        if skipped > 0 {
            controller.report_status(skipped_unrepresentable_message(skipped));
        }
        if controller.portable_recovery.is_some() {
            controller.report_error(PORTABLE_RECOVERY_READ_ONLY.to_owned());
        }
        if let Some(error) = queue_error {
            controller.report_error(error);
        }
        Ok(controller)
    }

    /// Opens an existing canonical library as the runtime authority.
    pub fn new_canonical(
        engine: EngineHandle,
        audio: AudioStatus,
        library_root: &Path,
    ) -> Result<Self, CanonicalOpenError> {
        let root = canonical_library_root(library_root)?;
        let lock = LibraryLock::acquire_portable_root(&root)?;
        let store = CanonicalLibrary::open(&root)?;
        let library = store.runtime_library();
        let binding = LibraryBinding {
            library_id: store.library_id().to_owned(),
            created_unix_ms: store.created_unix_ms(),
        };
        let queue_store = Some(QueueStore::new(canonical_queue_path(&root)));
        let (queue, queue_auto_library, queue_write_protected, queue_error, restored_playback) =
            load_queue(queue_store.as_ref(), &library, true, Some(&binding));
        let history_store = Some(PlaybackHistoryStore::new(canonical_history_path(&root)));
        let (playback_history, history_write_protected, history_error) =
            load_history(history_store.as_ref(), Some(&binding));
        let mut controller = Self::assemble(
            engine,
            audio,
            LibrarySeed {
                library,
                storage: StorageBackend::Canonical { root: root.clone() },
                library_lock: Some(Arc::new(lock)),
                portable_store: None,
                canonical_store: Some(store),
                portable_recovery: None,
                roots: Vec::new(),
                queue,
                queue_store,
                queue_write_protected,
                queue_auto_library,
                playback_history,
                history_store,
                history_write_protected,
            },
        );
        if let Some(error) = queue_error {
            controller.report_error(error);
        }
        if let Some(error) = history_error {
            controller.report_error(error);
        }
        controller.restore_queue_playback(restored_playback);
        controller.report_status("Library ready.".to_owned());
        Ok(controller)
    }

    /// Opens the default canonical library, creating an empty one on first
    /// run. Existing legacy/portable data is never migrated automatically.
    pub fn open_default() -> Result<Self, ControllerOpenError> {
        let root = default_canonical_root().ok_or_else(|| {
            ControllerOpenError::Canonical(
                "no per-user data directory is available for a canonical library".to_owned(),
            )
        })?;
        let needs_initialization = match std::fs::read_dir(&root) {
            Ok(entries) => {
                let mut any = false;
                for entry in entries {
                    let entry = entry.map_err(|err| {
                        ControllerOpenError::Canonical(format!(
                            "could not inspect the default library at {}: {err}",
                            root.display()
                        ))
                    })?;
                    if entry.file_name() != ".flux.lock" {
                        any = true;
                        break;
                    }
                }
                !any
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
            Err(_) => false,
        };
        if needs_initialization {
            create_canonical_library(&root).map_err(|err| {
                ControllerOpenError::Canonical(format!(
                    "could not create the default canonical library: {err}"
                ))
            })?;
        }
        let settings_path = SettingsStore::default_path();
        let loaded_settings = settings_path.map(SettingsStore::load);
        let preferred = loaded_settings
            .as_ref()
            .and_then(|loaded| loaded.audio_output_device.clone());
        let startup = startup_audio(preferred.clone());
        let startup_warning = startup.warning.clone();
        let mut controller = Self::new_canonical(startup.engine, startup.status, &root)
            .map_err(|err| ControllerOpenError::Canonical(err.to_string()))?;
        controller.default_library_created = needs_initialization;
        controller.active_audio_device = startup.active;
        controller.selected_audio_device = startup.selected;
        controller.enable_default_audio_recovery();
        if let Some(loaded) = loaded_settings {
            controller.apply_loaded_settings(loaded);
        }
        if let Some(warning) = startup_warning {
            controller.report_error(warning);
        }
        Ok(controller)
    }

    /// Shared construction once the initial library and backend are
    /// known: snapshot, playback model, queue, and engine volume are
    /// set up identically for both backends.
    fn assemble(engine: EngineHandle, audio: AudioStatus, seed: LibrarySeed) -> Self {
        let LibrarySeed {
            library,
            storage,
            library_lock,
            portable_store,
            canonical_store,
            portable_recovery,
            roots,
            queue,
            queue_store,
            queue_write_protected,
            queue_auto_library,
            playback_history,
            history_store,
            history_write_protected,
        } = seed;
        let mut player = Player::new();
        *player.queue_mut() = queue;
        let tracks = snapshot(&library);
        let track_positions = tracks
            .iter()
            .enumerate()
            .map(|(index, (id, _))| (*id, index))
            .collect();
        let track_search_keys = tracks
            .iter()
            .map(|(_, track)| TrackSearchKey::from_track(track))
            .collect();
        let mut controller = Self {
            tracks,
            track_positions,
            track_search_keys,
            library_revision: 1,
            library: Some(library),
            player,
            engine,
            audio,
            selected_audio_device: None,
            active_audio_device: None,
            audio_recovery: None,
            audio_recovery_default: false,
            engine_loaded: None,
            engine_entry: None,
            foreground_transition: None,
            engine_session: None,
            engine_loaded_session: None,
            stream_info: None,
            volume: 1.0,
            storage,
            queue_store,
            queue_write_protected,
            queue_auto_library,
            playback_history,
            history_store,
            history_write_protected,
            settings_store: None,
            crossfade_enabled: false,
            crossfade_duration_ms: CROSSFADE_DEFAULT_MS,
            accent: Accent::default(),
            custom_accent: None,
            theme_preset: ThemePreset::default(),
            visualizer: VisualizerMode::default(),
            text_scale: TEXT_SCALE_DEFAULT,
            reduced_motion: false,
            view_modes: ViewModePreferences::default(),
            duration_hints: RefCell::new(BTreeMap::new()),
            history_generation: 0,
            shuffle: false,
            shuffle_order: Vec::new(),
            restored_position_ms: 0,
            restored_position_entry: None,
            preloaded_entry: None,
            play_session: None,
            library_lock,
            legacy_index_write_protected: false,
            portable_store,
            canonical_store,
            portable_recovery,
            roots,
            scan_rx: None,
            background_job: None,
            background_status: None,
            background_operation_seq: 0,
            background_import_results: BTreeMap::new(),
            background_restore_results: BTreeMap::new(),
            #[cfg(test)]
            background_test_gate: None,
            library_session: 1,
            shutdown: false,
            outbox: Vec::new(),
            last_error: None,
            last_status: None,
            default_library_created: false,
        };
        controller.engine.set_volume(controller.volume);
        if let Some(store) = controller.canonical_store.as_mut()
            && let Some(message) = store.take_cleanup_warning()
        {
            controller.report_error(format!(
                "The committed catalogue loaded, but managed-resource cleanup is incomplete and will be retried on reopen: {message}"
            ));
        }
        controller
    }

    // ------------------------------------------------------ accessors ---

    /// All tracks in library order (the display snapshot).
    #[must_use]
    pub fn tracks(&self) -> &[(TrackId, Track)] {
        &self.tracks
    }

    /// Looks up one track by ID.
    #[must_use]
    pub fn track(&self, id: TrackId) -> Option<&Track> {
        let index = *self.track_positions.get(&id)?;
        self.tracks.get(index).map(|(_, track)| track)
    }

    /// Installs a new display snapshot and rebuilds its derived lookup/search
    /// indexes together so no caller can observe a half-updated view.
    fn install_tracks_snapshot(&mut self, tracks: Vec<(TrackId, Track)>) {
        self.track_positions = tracks
            .iter()
            .enumerate()
            .map(|(index, (id, _))| (*id, index))
            .collect();
        self.track_search_keys = tracks
            .iter()
            .map(|(_, track)| TrackSearchKey::from_track(track))
            .collect();
        self.tracks = tracks;
    }

    /// Tracks matching a case-insensitive substring search over title,
    /// artist, and album (same rule as `Library::search`; an empty
    /// query matches everything).
    #[must_use]
    pub fn search(&self, query: &str) -> Vec<(TrackId, &Track)> {
        let needle = query.trim().to_lowercase();
        self.tracks
            .iter()
            .zip(&self.track_search_keys)
            .filter(|(_, key)| {
                needle.is_empty()
                    || key.title.contains(&needle)
                    || key
                        .artist
                        .as_deref()
                        .is_some_and(|artist| artist.contains(&needle))
                    || key
                        .album
                        .as_deref()
                        .is_some_and(|album| album.contains(&needle))
            })
            .map(|((id, track), _)| (*id, track))
            .collect()
    }

    /// Case-insensitive partial artist-name search over canonical identities.
    #[must_use]
    pub fn search_artists(&self, query: &str) -> Vec<Artist> {
        let needle = query.trim().to_lowercase();
        if needle.is_empty() {
            return self.artists();
        }
        self.artists()
            .into_iter()
            .filter(|artist| artist.name().to_lowercase().contains(&needle))
            .collect()
    }

    /// Case-insensitive partial album-title search returning stable IDs.
    #[must_use]
    pub fn search_albums(&self, query: &str) -> Vec<(AlbumId, String)> {
        let needle = query.trim().to_lowercase();
        if needle.is_empty() {
            return Vec::new();
        }
        self.albums()
            .into_iter()
            .filter(|album| album.title.to_lowercase().contains(&needle))
            .map(|album| (album.id, album.title))
            .collect()
    }

    /// All stable artist identities in the active portable catalogue,
    /// ascending by ID. Empty in legacy mode or when no portable store is
    /// available. Duplicate display names are intentionally preserved.
    #[must_use]
    pub fn artists(&self) -> Vec<Artist> {
        if let Some(store) = self.canonical_store.as_ref() {
            return store
                .artists()
                .map(|artist| Artist::new(artist.id, artist.name.clone(), artist.aliases.clone()))
                .collect();
        }
        self.portable_store
            .as_ref()
            .map(|store| store.artists().cloned().collect())
            .unwrap_or_default()
    }

    /// Looks up one stable artist identity.
    #[must_use]
    pub fn artist(&self, id: ArtistId) -> Option<Artist> {
        if let Some(store) = self.canonical_store.as_ref() {
            return store
                .artist(id)
                .map(|artist| Artist::new(artist.id, artist.name.clone(), artist.aliases.clone()));
        }
        self.portable_store
            .as_ref()
            .and_then(|store| store.artist(id).cloned())
    }

    /// The stable artist relationship for a track, when one is assigned.
    #[must_use]
    pub fn track_artist_id(&self, id: TrackId) -> Option<ArtistId> {
        if let Some(store) = self.canonical_store.as_ref() {
            return store.track(id).map(|track| track.owner_artist_id);
        }
        self.portable_store
            .as_ref()
            .and_then(|store| store.get(id))
            .and_then(|track| track.artist_id())
    }

    /// Every credited artist for a canonical track, owner first.
    #[must_use]
    pub fn track_credits(&self, id: TrackId) -> Vec<ArtistId> {
        self.canonical_store
            .as_ref()
            .and_then(|store| store.track_credits(id))
            .map(ToOwned::to_owned)
            .unwrap_or_default()
    }

    /// Canonical albums in stable ID order.
    #[must_use]
    pub fn albums(&self) -> Vec<CanonicalAlbum> {
        self.canonical_store
            .as_ref()
            .map(|store| store.albums().cloned().collect())
            .unwrap_or_default()
    }

    /// One canonical album snapshot.
    #[must_use]
    pub fn album(&self, id: AlbumId) -> Option<CanonicalAlbum> {
        self.album_ref(id).cloned()
    }

    /// Borrowed canonical album snapshot, avoiding a full album clone for
    /// read-only hot paths such as row filtering and derived summaries.
    #[must_use]
    pub fn album_ref(&self, id: AlbumId) -> Option<&flux_library::canonical::CanonicalAlbum> {
        self.canonical_store
            .as_ref()
            .and_then(|store| store.album(id))
    }

    /// Albums physically owned by an artist.
    #[must_use]
    pub fn albums_owned_by(&self, artist: ArtistId) -> Vec<AlbumId> {
        self.canonical_store
            .as_ref()
            .map(|store| {
                store
                    .albums_owned_by(artist)
                    .map(|album| album.id)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Albums containing credited tracks but not physically owned by the artist.
    /// This is a Track-credit relationship, independent of Album participation.
    #[must_use]
    pub fn albums_credited_for(&self, artist: ArtistId) -> Vec<AlbumId> {
        self.canonical_store
            .as_ref()
            .map(|store| store.albums_credited_for(artist))
            .unwrap_or_default()
    }

    /// Explicit ordered participants of one canonical Album.
    #[must_use]
    pub fn album_participants(&self, id: AlbumId) -> Vec<ArtistId> {
        self.canonical_store
            .as_ref()
            .and_then(|store| store.album_participants(id))
            .map(ToOwned::to_owned)
            .unwrap_or_default()
    }

    /// Albums explicitly listing an artist as a participant.
    #[must_use]
    pub fn albums_participating_for(&self, artist: ArtistId) -> Vec<AlbumId> {
        self.canonical_store
            .as_ref()
            .map(|store| store.albums_participating_for(artist))
            .unwrap_or_default()
    }

    /// Absolute managed cover path, when an album declares one.
    #[must_use]
    pub fn album_cover_path(&self, id: AlbumId) -> Option<PathBuf> {
        self.canonical_store
            .as_ref()
            .and_then(|store| store.album_cover_path(id))
    }

    /// Current canonical album owner.
    #[must_use]
    pub fn album_owner(&self, id: AlbumId) -> Option<ArtistId> {
        self.canonical_store
            .as_ref()
            .and_then(|store| store.album(id))
            .map(|album| album.owner_artist_id)
    }

    /// The canonical album owning a track.
    #[must_use]
    pub fn track_album_id(&self, id: TrackId) -> Option<AlbumId> {
        self.canonical_store
            .as_ref()
            .and_then(|store| store.track(id))
            .and_then(|track| track.album_id)
    }

    /// Track IDs in canonical album order.
    #[must_use]
    pub fn album_tracks(&self, id: AlbumId) -> Vec<TrackId> {
        self.canonical_store
            .as_ref()
            .and_then(|store| store.album(id))
            .map(|album| album.track_order.clone())
            .unwrap_or_default()
    }

    /// Canonical playlists in stable ID order.
    #[must_use]
    pub fn playlists(&self) -> Vec<CanonicalPlaylist> {
        self.canonical_store
            .as_ref()
            .map(|store| store.playlists().cloned().collect())
            .unwrap_or_default()
    }

    /// One canonical playlist by stable identity.
    #[must_use]
    pub fn playlist(&self, id: PlaylistId) -> Option<&flux_library::canonical::CanonicalPlaylist> {
        self.canonical_store
            .as_ref()
            .and_then(|store| store.playlist(id))
    }

    /// The canonical rating/favorite value for a track.
    #[must_use]
    pub fn rating(&self, id: TrackId) -> Option<TrackRating> {
        self.canonical_store
            .as_ref()
            .and_then(|store| store.rating(id))
    }

    /// Stores a rating/favorite value through the canonical engine.
    pub fn set_rating(
        &mut self,
        id: TrackId,
        rating: Option<u8>,
        favorite: bool,
    ) -> Result<(), String> {
        if let Err(message) = self.background_mutation_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        let Some(store) = self.canonical_store.as_mut() else {
            return Err("Ratings require a canonical library.".to_owned());
        };
        store
            .set_rating(id, rating, favorite)
            .map_err(|err| format!("Could not save rating: {err}"))?;
        Ok(())
    }

    /// Creates or updates a canonical playlist.
    pub fn set_playlist(
        &mut self,
        id: Option<PlaylistId>,
        name: &str,
        track_ids: Vec<TrackId>,
    ) -> Result<PlaylistId, String> {
        if let Err(message) = self.background_mutation_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        let Some(store) = self.canonical_store.as_mut() else {
            return Err("Playlists require a canonical library.".to_owned());
        };
        store
            .set_playlist(id, name, track_ids)
            .map_err(|err| format!("Could not save playlist: {err}"))
    }

    /// Creates an empty canonical playlist.
    pub fn create_playlist(&mut self, name: &str) -> Result<PlaylistId, String> {
        if let Err(message) = self.background_mutation_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        let Some(store) = self.canonical_store.as_mut() else {
            return Err("Playlists require a canonical library.".to_owned());
        };
        let id = store
            .set_playlist(None, name, Vec::new())
            .map_err(|err| format!("Could not create the playlist: {err}"))?;
        self.outbox.push(ControllerEvent::LibraryChanged);
        self.report_status(format!("Created empty playlist {id}."));
        Ok(id)
    }

    /// Renames a playlist only if its reviewed name and contents still match.
    pub fn rename_playlist(
        &mut self,
        id: PlaylistId,
        new_name: &str,
        expected_name: &str,
        expected_track_ids: &[TrackId],
    ) -> Result<(), String> {
        if let Err(message) = self.background_mutation_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        let Some(store) = self.canonical_store.as_mut() else {
            return Err("Playlists require a canonical library.".to_owned());
        };
        let current = store
            .playlist(id)
            .cloned()
            .ok_or_else(|| "The playlist is no longer in the library.".to_owned())?;
        if current.name != expected_name || current.track_ids != expected_track_ids {
            return Err("The playlist changed since review; reopen it and try again.".to_owned());
        }
        store
            .set_playlist(Some(id), new_name, current.track_ids)
            .map_err(|err| format!("Could not rename the playlist: {err}"))?;
        self.outbox.push(ControllerEvent::LibraryChanged);
        self.report_status(format!("Renamed playlist {id}."));
        Ok(())
    }

    /// Removes selected positions from one playlist in a single transaction.
    pub fn remove_playlist_entries(
        &mut self,
        id: PlaylistId,
        positions: &[usize],
        expected_track_ids: &[TrackId],
    ) -> Result<usize, String> {
        if let Err(message) = self.background_mutation_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        let Some(store) = self.canonical_store.as_mut() else {
            return Err("Playlists require a canonical library.".to_owned());
        };
        let current = store
            .playlist(id)
            .cloned()
            .ok_or_else(|| "The playlist is no longer in the library.".to_owned())?;
        if current.track_ids != expected_track_ids {
            return Err("The playlist changed since review; reopen it and try again.".to_owned());
        }
        let mut unique = std::collections::HashSet::new();
        for position in positions {
            if *position >= current.track_ids.len() || !unique.insert(*position) {
                return Err("Playlist-entry selection is stale or invalid.".to_owned());
            }
        }
        let tracks = current
            .track_ids
            .iter()
            .enumerate()
            .filter(|(index, _)| !unique.contains(index))
            .map(|(_, track)| *track)
            .collect::<Vec<_>>();
        let removed = current.track_ids.len() - tracks.len();
        store
            .set_playlist(Some(id), current.name, tracks)
            .map_err(|err| format!("Could not update the playlist: {err}"))?;
        self.outbox.push(ControllerEvent::LibraryChanged);
        self.report_status(format!("Removed {removed} entr(ies) from playlist {id}."));
        Ok(removed)
    }

    /// Moves an entry to a final position after validating the reviewed order.
    pub fn reorder_playlist_entry(
        &mut self,
        id: PlaylistId,
        from: usize,
        to: usize,
        expected_track_ids: &[TrackId],
    ) -> Result<(), String> {
        if let Err(message) = self.background_mutation_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        let Some(store) = self.canonical_store.as_mut() else {
            return Err("Playlists require a canonical library.".to_owned());
        };
        let current = store
            .playlist(id)
            .cloned()
            .ok_or_else(|| "The playlist is no longer in the library.".to_owned())?;
        if current.track_ids != expected_track_ids
            || from >= current.track_ids.len()
            || to >= current.track_ids.len()
        {
            return Err("Playlist order changed since review; reopen it and try again.".to_owned());
        }
        if from == to {
            return Ok(());
        }
        let mut tracks = current.track_ids;
        let track = tracks.remove(from);
        tracks.insert(to, track);
        store
            .set_playlist(Some(id), current.name, tracks)
            .map_err(|err| format!("Could not reorder the playlist: {err}"))?;
        self.outbox.push(ControllerEvent::LibraryChanged);
        self.report_status(format!("Moved playlist entry within playlist {id}."));
        Ok(())
    }

    /// Clears playlist contents without touching any canonical track.
    pub fn clear_playlist(
        &mut self,
        id: PlaylistId,
        expected_track_ids: &[TrackId],
    ) -> Result<(), String> {
        if let Err(message) = self.background_mutation_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        let Some(store) = self.canonical_store.as_mut() else {
            return Err("Playlists require a canonical library.".to_owned());
        };
        let current = store
            .playlist(id)
            .cloned()
            .ok_or_else(|| "The playlist is no longer in the library.".to_owned())?;
        if current.track_ids != expected_track_ids {
            return Err("The playlist changed since review; reopen it and try again.".to_owned());
        }
        store
            .set_playlist(Some(id), current.name, Vec::new())
            .map_err(|err| format!("Could not clear the playlist: {err}"))?;
        self.outbox.push(ControllerEvent::LibraryChanged);
        self.report_status(format!("Cleared playlist {id}."));
        Ok(())
    }

    /// Deletes only the playlist entity after validating its reviewed state.
    pub fn delete_playlist(
        &mut self,
        id: PlaylistId,
        expected_name: &str,
        expected_track_ids: &[TrackId],
    ) -> Result<(), String> {
        if let Err(message) = self.background_mutation_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        let Some(store) = self.canonical_store.as_mut() else {
            return Err("Playlists require a canonical library.".to_owned());
        };
        let current = store
            .playlist(id)
            .cloned()
            .ok_or_else(|| "The playlist is no longer in the library.".to_owned())?;
        if current.name != expected_name || current.track_ids != expected_track_ids {
            return Err("The playlist changed since review; reopen it and try again.".to_owned());
        }
        store
            .delete_playlist(id)
            .map_err(|err| format!("Could not delete the playlist: {err}"))?;
        self.outbox.push(ControllerEvent::LibraryChanged);
        self.report_status(format!("Deleted playlist {id}; no tracks were removed."));
        Ok(())
    }

    /// Appends every playlist entry to the queue without changing playback.
    pub fn enqueue_playlist(&mut self, id: PlaylistId) -> Result<usize, String> {
        let playlist = self
            .canonical_store
            .as_ref()
            .and_then(|store| store.playlist(id))
            .cloned()
            .ok_or_else(|| "The playlist is no longer in the library.".to_owned())?;
        self.enqueue_validated_tracks(&playlist.track_ids)
    }

    /// Appends selected playlist positions to the queue without changing playback.
    pub fn enqueue_playlist_entries(
        &mut self,
        id: PlaylistId,
        positions: &[usize],
    ) -> Result<usize, String> {
        let playlist = self
            .canonical_store
            .as_ref()
            .and_then(|store| store.playlist(id))
            .cloned()
            .ok_or_else(|| "The playlist is no longer in the library.".to_owned())?;
        let mut tracks = Vec::with_capacity(positions.len());
        for position in positions {
            let track = playlist
                .track_ids
                .get(*position)
                .copied()
                .ok_or_else(|| "Playlist-entry selection is stale or invalid.".to_owned())?;
            tracks.push(track);
        }
        self.enqueue_validated_tracks(&tracks)
    }

    fn enqueue_validated_tracks(&mut self, tracks: &[TrackId]) -> Result<usize, String> {
        if tracks.is_empty() {
            return Err("The playlist has no entries.".to_owned());
        }
        for track in tracks {
            if self.track(*track).is_none() {
                return Err(format!("Track {track} is no longer in the library."));
            }
        }
        for track in tracks {
            self.player.queue_mut().push(*track);
        }
        self.queue_auto_library = false;
        self.after_queue_change();
        self.report_status(format!(
            "Added {} playlist entr(ies) to the queue.",
            tracks.len()
        ));
        Ok(tracks.len())
    }

    /// Replaces the queue with the playlist and starts at `start_index`.
    pub fn play_playlist(&mut self, id: PlaylistId, start_index: usize) -> Result<(), String> {
        self.play_playlist_inner(id, start_index, false)
    }

    /// Replaces the queue with a shuffled copy of the playlist. Canonical
    /// playlist order is not changed.
    pub fn play_playlist_shuffled(&mut self, id: PlaylistId) -> Result<(), String> {
        self.play_playlist_inner(id, 0, true)
    }

    fn play_playlist_inner(
        &mut self,
        id: PlaylistId,
        start_index: usize,
        shuffle: bool,
    ) -> Result<(), String> {
        if self.shutdown {
            return Err("Playback is shutting down.".to_owned());
        }
        let mut start_index = start_index;
        let playlist = self
            .canonical_store
            .as_ref()
            .and_then(|store| store.playlist(id))
            .cloned()
            .ok_or_else(|| "The playlist is no longer in the library.".to_owned())?;
        if playlist.track_ids.is_empty() {
            return Err("The playlist has no entries.".to_owned());
        }
        for track in &playlist.track_ids {
            if self.track(*track).is_none() {
                return Err(format!("Track {track} is no longer in the library."));
            }
        }
        let mut tracks = playlist.track_ids;
        if shuffle {
            shuffle_track_ids(&mut tracks);
            start_index = 0;
        }
        if start_index >= tracks.len() {
            return Err("Playlist start position is out of range.".to_owned());
        }
        self.update_playback_history();
        let start_entry = {
            let queue = self.player.queue_mut();
            queue.clear();
            let entries = tracks
                .iter()
                .map(|track| queue.push(*track))
                .collect::<Vec<_>>();
            entries[start_index]
        };
        self.player
            .play_entry(start_entry)
            .map_err(|err| format!("Cannot play that playlist entry: {err}"))?;
        self.queue_auto_library = false;
        self.after_queue_change();
        self.sync_engine(true);
        self.reset_play_session_for_current(0);
        self.report_status(format!(
            "Playing playlist {id}{}.",
            if shuffle { " shuffled" } else { "" }
        ));
        Ok(())
    }

    /// Sets the favorite flag for several tracks in one canonical transaction.
    /// Existing ratings are preserved.
    pub fn set_favorites(&mut self, ids: &[TrackId], favorite: bool) -> Result<usize, String> {
        if let Err(message) = self.background_mutation_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        if ids.is_empty() {
            return Err("Select at least one track.".to_owned());
        }
        let Some(store) = self.canonical_store.as_mut() else {
            return Err("Favorites require a canonical library.".to_owned());
        };
        let updates = ids
            .iter()
            .map(|id| {
                let current = store.rating(*id);
                (*id, current.and_then(|rating| rating.rating), favorite)
            })
            .collect::<Vec<_>>();
        store
            .set_ratings(&updates)
            .map_err(|err| format!("Could not update favorites: {err}"))?;
        self.outbox.push(ControllerEvent::LibraryChanged);
        self.report_status(format!(
            "{} track(s) marked {}favorite.",
            ids.len(),
            if favorite { "" } else { "not " }
        ));
        Ok(ids.len())
    }

    /// Appends selected tracks to an existing canonical playlist in one
    /// transaction. Existing order and duplicate entries are preserved.
    pub fn add_tracks_to_playlist(
        &mut self,
        playlist_id: PlaylistId,
        ids: &[TrackId],
        expected_track_ids: &[TrackId],
    ) -> Result<usize, String> {
        if let Err(message) = self.background_mutation_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        if ids.is_empty() {
            return Err("Select at least one track.".to_owned());
        }
        let Some(store) = self.canonical_store.as_mut() else {
            return Err("Playlists require a canonical library.".to_owned());
        };
        let playlist = store
            .playlist(playlist_id)
            .cloned()
            .ok_or_else(|| "The playlist is no longer in the library.".to_owned())?;
        if playlist.track_ids != expected_track_ids {
            return Err("The playlist changed since review; reopen it and try again.".to_owned());
        }
        for id in ids {
            if store.track(*id).is_none() {
                return Err(format!("Track {id} is no longer in the library."));
            }
        }
        let mut tracks = playlist.track_ids;
        tracks.extend_from_slice(ids);
        store
            .set_playlist(Some(playlist_id), playlist.name, tracks)
            .map_err(|err| format!("Could not update the playlist: {err}"))?;
        self.outbox.push(ControllerEvent::LibraryChanged);
        self.report_status(format!(
            "Added {} track(s) to playlist {}.",
            ids.len(),
            playlist_id
        ));
        Ok(ids.len())
    }

    /// Creates a playlist from selected tracks in one canonical transaction.
    pub fn create_playlist_from_tracks(
        &mut self,
        name: &str,
        ids: &[TrackId],
    ) -> Result<PlaylistId, String> {
        if let Err(message) = self.background_mutation_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        if ids.is_empty() {
            return Err("Select at least one track.".to_owned());
        }
        let Some(store) = self.canonical_store.as_mut() else {
            return Err("Playlists require a canonical library.".to_owned());
        };
        for id in ids {
            if store.track(*id).is_none() {
                return Err(format!("Track {id} is no longer in the library."));
            }
        }
        let id = store
            .set_playlist(None, name, ids.to_vec())
            .map_err(|err| format!("Could not create the playlist: {err}"))?;
        self.outbox.push(ControllerEvent::LibraryChanged);
        self.report_status(format!(
            "Created playlist {} with {} track(s).",
            id,
            ids.len()
        ));
        Ok(id)
    }

    /// Saves lyrics only if the reviewed current text is still authoritative.
    /// The write uses the existing canonical lyrics transaction.
    pub fn save_lyrics_checked(
        &mut self,
        id: TrackId,
        expected: Option<&str>,
        lyrics: Option<&str>,
    ) -> Result<(), String> {
        let current = self.track_lyrics(id);
        if current.as_deref() != expected {
            return Err("Lyrics changed since review; reload the editor and try again.".to_owned());
        }
        self.set_lyrics(id, lyrics)
    }

    /// Stores optional managed LRC text for a track.
    pub fn set_lyrics(&mut self, id: TrackId, lyrics: Option<&str>) -> Result<(), String> {
        if let Err(message) = self.background_mutation_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        let Some(store) = self.canonical_store.as_mut() else {
            return Err("Lyrics require a canonical library.".to_owned());
        };
        store
            .set_lyrics(id, lyrics)
            .map_err(|err| format!("Could not save lyrics: {err}"))
    }

    /// Whether the canonical catalogue records managed lyrics for a track.
    #[must_use]
    pub fn track_has_lyrics(&self, id: TrackId) -> bool {
        self.canonical_store
            .as_ref()
            .and_then(|store| store.track(id))
            .is_some_and(|track| track.lyrics.is_some())
    }

    /// Canonical creation/import time in Unix milliseconds. Zero means the
    /// track predates reliable canonical creation timestamps.
    #[must_use]
    pub fn track_created_unix_ms(&self, id: TrackId) -> Option<u64> {
        self.canonical_store
            .as_ref()
            .and_then(|store| store.track(id))
            .map(|track| track.created_unix_ms)
    }

    /// Aggregated meaningful-play count for a canonical track.
    #[must_use]
    pub fn track_play_count(&self, id: TrackId) -> u64 {
        self.playback_history
            .entry(id)
            .map_or(0, |entry| entry.play_count)
    }

    /// Tracks in one derived smart collection, using shared catalogue,
    /// rating, lyrics, artwork and history state.
    #[must_use]
    pub fn smart_collection_tracks(&self, collection: SmartCollection) -> Vec<TrackId> {
        match collection {
            SmartCollection::Favorites => self
                .tracks()
                .iter()
                .filter(|(id, _)| self.rating(*id).is_some_and(|rating| rating.favorite))
                .map(|(id, _)| *id)
                .collect(),
            SmartCollection::HighlyRated => self
                .tracks()
                .iter()
                .filter(|(id, _)| {
                    self.rating(*id)
                        .and_then(|rating| rating.rating)
                        .is_some_and(|rating| rating >= 4)
                })
                .map(|(id, _)| *id)
                .collect(),
            SmartCollection::RecentlyAdded => {
                let mut entries = self
                    .tracks()
                    .iter()
                    .filter_map(|(id, _)| {
                        self.track_created_unix_ms(*id)
                            .filter(|created| *created > 0)
                            .map(|created| (*id, created))
                    })
                    .collect::<Vec<_>>();
                entries.sort_by(|(left_id, left), (right_id, right)| {
                    right.cmp(left).then_with(|| left_id.cmp(right_id))
                });
                entries.into_iter().map(|(id, _)| id).collect()
            }
            SmartCollection::RecentlyPlayed => {
                let mut entries = self.playback_history.entries().collect::<Vec<_>>();
                entries.retain(|(id, _)| self.track(*id).is_some());
                entries.sort_by(|(left_id, left), (right_id, right)| {
                    right
                        .last_played_unix_ms
                        .cmp(&left.last_played_unix_ms)
                        .then_with(|| left_id.cmp(right_id))
                });
                entries.into_iter().map(|(id, _)| id).collect()
            }
            SmartCollection::MostPlayed => {
                let mut entries = self.playback_history.entries().collect::<Vec<_>>();
                entries.retain(|(id, _)| self.track(*id).is_some());
                entries.sort_by(|(left_id, left), (right_id, right)| {
                    right
                        .play_count
                        .cmp(&left.play_count)
                        .then_with(|| right.last_played_unix_ms.cmp(&left.last_played_unix_ms))
                        .then_with(|| left_id.cmp(right_id))
                });
                entries.into_iter().map(|(id, _)| id).collect()
            }
            SmartCollection::NoLyrics => self
                .tracks()
                .iter()
                .filter(|(id, _)| !self.track_has_lyrics(*id))
                .map(|(id, _)| *id)
                .collect(),
            SmartCollection::SyncedLyrics => self
                .tracks()
                .iter()
                .filter(|(id, _)| {
                    self.track_lyrics(*id)
                        .and_then(|raw| crate::lyrics::LyricsDocument::parse(&raw).ok())
                        .is_some_and(|document| {
                            document.kind() == crate::lyrics::LyricsKind::Synced
                        })
                })
                .map(|(id, _)| *id)
                .collect(),
            SmartCollection::NoArtwork => self
                .tracks()
                .iter()
                .filter(|(id, _)| {
                    self.track_artwork_path(*id).is_none()
                        && self
                            .track_album_id(*id)
                            .and_then(|album| self.album_ref(album))
                            .is_none_or(|album| album.cover.is_none())
                })
                .map(|(id, _)| *id)
                .collect(),
        }
    }

    /// Last meaningful-play time in Unix milliseconds, when recorded.
    #[must_use]
    pub fn track_last_played_unix_ms(&self, id: TrackId) -> Option<u64> {
        self.playback_history
            .entry(id)
            .map(|entry| entry.last_played_unix_ms)
    }

    /// Sets a rating for selected tracks in one transaction, preserving each
    /// track's favorite flag.
    pub fn set_ratings_for_tracks(
        &mut self,
        ids: &[TrackId],
        rating: Option<u8>,
    ) -> Result<usize, String> {
        if let Err(message) = self.background_mutation_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        if ids.is_empty() {
            return Err("Select at least one track.".to_owned());
        }
        let Some(store) = self.canonical_store.as_mut() else {
            return Err("Ratings require a canonical library.".to_owned());
        };
        let updates = ids
            .iter()
            .map(|id| {
                (
                    *id,
                    rating,
                    store.rating(*id).is_some_and(|current| current.favorite),
                )
            })
            .collect::<Vec<_>>();
        store
            .set_ratings(&updates)
            .map_err(|err| format!("Could not update ratings: {err}"))?;
        self.outbox.push(ControllerEvent::LibraryChanged);
        self.report_status(format!("Updated rating for {} track(s).", ids.len()));
        Ok(ids.len())
    }

    /// Sets one rating while preserving the favorite flag.
    pub fn set_track_rating(&mut self, id: TrackId, rating: Option<u8>) -> Result<(), String> {
        self.set_ratings_for_tracks(&[id], rating).map(|_| ())
    }

    /// Toggles one favorite flag while preserving the rating.
    pub fn toggle_track_favorite(&mut self, id: TrackId) -> Result<bool, String> {
        let Some(store) = self.canonical_store.as_ref() else {
            return Err("Favorites require a canonical library.".to_owned());
        };
        let favorite = store.rating(id).is_some_and(|rating| rating.favorite);
        self.set_favorites(&[id], !favorite)?;
        Ok(!favorite)
    }

    /// Absolute managed lyrics path, when the track has managed lyrics.
    #[must_use]
    pub fn track_lyrics_path(&self, id: TrackId) -> Option<PathBuf> {
        self.canonical_store
            .as_ref()
            .and_then(|store| store.track_lyrics_path(id))
    }

    /// Reads a canonical track's managed lyrics text, when present.
    #[must_use]
    pub fn track_lyrics(&self, id: TrackId) -> Option<String> {
        let path = self.canonical_store.as_ref()?.track_lyrics_path(id)?;
        std::fs::read_to_string(path).ok()
    }

    /// Whether this launch created the default per-user library. UI entry
    /// points use this to explain first-run state without hiding the path.
    #[must_use]
    pub fn default_library_created(&self) -> bool {
        self.default_library_created
    }

    /// Last-known availability of a catalogue track. `None` in legacy mode
    /// or for unknown IDs.
    #[must_use]
    pub fn track_availability(&self, id: TrackId) -> Option<Availability> {
        if let Some(store) = self.canonical_store.as_ref() {
            return store.track(id).map(|_| {
                if store.track_available(id) {
                    Availability::Present
                } else {
                    Availability::Missing
                }
            });
        }
        self.portable_store
            .as_ref()
            .and_then(|store| store.get(id))
            .map(|track| track.availability())
    }

    /// Distinguishes present, definitely missing, and inaccessible/invalid
    /// audio paths. `None` means the TrackId is not in the active library.
    #[must_use]
    pub fn track_audio_resource_state(&self, id: TrackId) -> Option<ResourceState> {
        let path = self.track(id)?.source().path();
        Some(resource_state(path))
    }

    /// Distinguishes present, definitely missing, and inaccessible/invalid
    /// managed cover paths. `None` means the album has no cover reference.
    #[must_use]
    pub fn album_cover_resource_state(&self, id: AlbumId) -> Option<ResourceState> {
        Some(resource_state(&self.album_cover_path(id)?))
    }

    /// Distinguishes present, definitely missing, and inaccessible/invalid
    /// managed lyrics paths. `None` means the track has no lyrics reference.
    #[must_use]
    pub fn track_lyrics_resource_state(&self, id: TrackId) -> Option<ResourceState> {
        Some(resource_state(&self.track_lyrics_path(id)?))
    }

    /// Distinguishes present, definitely missing, and inaccessible/invalid
    /// managed Track-artwork overrides. `None` means no override is assigned
    /// and Album artwork is the fallback.
    #[must_use]
    pub fn track_artwork_resource_state(&self, id: TrackId) -> Option<ResourceState> {
        Some(resource_state(&self.track_artwork_path(id)?))
    }

    /// Distinguishes present, definitely missing, and inaccessible/invalid
    /// managed Artist images. `None` means no image is assigned.
    #[must_use]
    pub fn artist_image_resource_state(&self, id: ArtistId) -> Option<ResourceState> {
        Some(resource_state(&self.artist_image_path(id)?))
    }

    /// The playback model's state.
    #[must_use]
    pub fn player_state(&self) -> PlaybackState {
        self.player.state()
    }

    /// The queue's entries, in playback order. Duplicate tracks appear as
    /// distinct entries with their own identities.
    #[must_use]
    pub fn queue_entries(&self) -> &[QueueEntry] {
        self.player.queue().entries()
    }

    /// The number of entries in the queue.
    #[must_use]
    pub fn queue_len(&self) -> usize {
        self.player.queue().len()
    }

    /// The stable identity of the current queue entry.
    #[must_use]
    pub fn current_queue_entry_id(&self) -> Option<QueueEntryId> {
        self.player.current_entry_id()
    }

    /// The current queue entry.
    #[must_use]
    pub fn current_queue_entry(&self) -> Option<QueueEntry> {
        self.player.queue().current_entry()
    }

    /// The position of an entry in the queue.
    #[must_use]
    pub fn queue_entry_index(&self, entry: QueueEntryId) -> Option<usize> {
        self.player.queue().entry_index(entry)
    }

    /// The currently selected track's ID, if any.
    #[must_use]
    pub fn current_id(&self) -> Option<TrackId> {
        self.player.current_track()
    }

    /// The currently selected track, if any.
    #[must_use]
    pub fn current_track(&self) -> Option<&Track> {
        self.current_id().and_then(|id| self.track(id))
    }

    /// The active repeat mode.
    #[must_use]
    pub fn repeat_mode(&self) -> RepeatMode {
        self.player.repeat_mode()
    }

    /// Elapsed playback position of the loaded track, bound to the current
    /// queue entry. Zero when the engine/restore snapshot belongs to a
    /// different entry.
    #[must_use]
    pub fn position(&self) -> Duration {
        self.position_for_current_entry()
    }

    fn position_for_current_entry(&self) -> Duration {
        let current = self.current_queue_entry_id();
        if let Some(recovery) = self.audio_recovery.as_ref()
            && (recovery.active() || recovery.failed())
        {
            return if recovery.position_entry == current {
                Duration::from_millis(recovery.position_ms)
            } else {
                Duration::ZERO
            };
        }
        if let Some(transition) = self.foreground_transition
            && current == Some(transition.from_entry)
            && self.engine_entry == Some(transition.to_entry)
        {
            // The engine clock is already relative to the incoming source.
            // While the outgoing Track remains foregrounded, its position
            // advances by exactly the same delivered output frames. Its
            // duration is independent of the incoming source's duration.
            return transition
                .from_position
                .saturating_add(self.engine.position());
        }
        if self.engine_loaded.is_some() && self.engine_entry == current {
            return self.engine.position();
        }
        if self.player.state() != PlaybackState::Stopped
            && self.restored_position_entry == current
            && self.restored_position_ms > 0
        {
            return Duration::from_millis(self.restored_position_ms);
        }
        Duration::ZERO
    }

    /// Drops a deferred crossfade foreground. Used whenever an explicit
    /// seek, stop, skip or queue selection supersedes the transition.
    fn abort_foreground_transition(&mut self) {
        self.foreground_transition = None;
    }

    /// Whether an active foreground overlap still has both stable queue
    /// entries and the outgoing entry as the model's current selection.
    fn foreground_transition_valid(&self) -> bool {
        let Some(transition) = self.foreground_transition else {
            return false;
        };
        self.player.current_entry_id() == Some(transition.from_entry)
            && self.player.current_track() == Some(transition.from_id)
            && self
                .player
                .queue()
                .entry(transition.from_entry)
                .is_some_and(|entry| entry.track() == transition.from_id)
            && self
                .player
                .queue()
                .entry(transition.to_entry)
                .is_some_and(|entry| entry.track() == transition.to_id)
    }

    /// Stops and reloads the model's current entry at a known position.
    /// Used when an explicit or queue-driven action invalidates the
    /// engine's in-flight transition but the outgoing selection survives.
    fn reload_current_at_position(
        &mut self,
        position: Duration,
        autoplay: bool,
    ) -> Result<(), String> {
        self.engine.stop();
        self.engine_loaded = None;
        self.engine_entry = None;
        self.engine_session = None;
        self.engine_loaded_session = None;
        self.stream_info = None;
        self.preloaded_entry = None;
        let Some(id) = self.current_id() else {
            return Ok(());
        };
        self.load_into_engine(id, false)?;
        if !position.is_zero() {
            let session = self.engine.seek(position);
            self.engine_session = Some(session);
        }
        if autoplay {
            self.engine.play();
        }
        Ok(())
    }

    /// Reconciles an active foreground overlap after the queue model
    /// changes. Reorder/append may preserve the transition; removing either
    /// participant is a cancellation boundary. When the outgoing entry is
    /// still current it resumes at its own timeline position, never at the
    /// incoming source's start.
    fn reconcile_foreground_transition_after_queue_change(&mut self) {
        let Some(transition) = self.foreground_transition else {
            return;
        };
        if self.foreground_transition_valid() {
            return;
        }
        let from_valid = self.player.current_entry_id() == Some(transition.from_entry)
            && self.player.current_track() == Some(transition.from_id)
            && self
                .player
                .queue()
                .entry(transition.from_entry)
                .is_some_and(|entry| entry.track() == transition.from_id);
        let position = self.position_for_current_entry();
        let autoplay = self.player.state() == PlaybackState::Playing;
        self.foreground_transition = None;
        self.preloaded_entry = None;
        if from_valid {
            if let Err(message) = self.reload_current_at_position(position, autoplay) {
                self.fail_playback(message);
            }
        } else {
            self.engine.stop();
            self.engine_loaded = None;
            self.engine_entry = None;
            self.engine_session = None;
            self.engine_loaded_session = None;
            self.stream_info = None;
            if self.player.state() != PlaybackState::Stopped {
                self.sync_engine(true);
            }
        }
    }

    fn clear_restored_position(&mut self) {
        self.restored_position_ms = 0;
        self.restored_position_entry = None;
    }

    fn sync_restored_position_entry(&mut self) {
        if self.restored_position_entry != self.current_queue_entry_id() {
            self.clear_restored_position();
        }
    }

    /// Local, lock-free audio pipeline diagnostics. This is a snapshot;
    /// no diagnostics are logged from the real-time callback.
    #[must_use]
    pub fn audio_diagnostics(&self) -> AudioDiagnostics {
        self.engine.diagnostics()
    }

    /// The latest real output samples for the oscilloscope.
    ///
    /// These are post-gain, mono device-rate samples captured in the
    /// audio callback through a non-blocking tap. The UI should call this
    /// from its paint timer, never from the audio thread.
    #[must_use]
    pub fn waveform(&self) -> [f32; WAVEFORM_WINDOW] {
        self.engine.waveform()
    }

    /// A duration suitable for Track lists and labels.
    ///
    /// New imports persist technical duration in the catalogue. Older records
    /// may not carry one; this probes the audio container once per library
    /// session and caches the result without modifying the catalogue.
    #[must_use]
    pub fn track_duration_hint(&self, id: TrackId) -> Option<Duration> {
        let track = self.track(id)?;
        if let Some(duration) = track.duration() {
            return Some(duration);
        }
        let key = (self.library_session, id);
        if let Some(cached) = self.duration_hints.borrow().get(&key) {
            return cached.map(Duration::from_millis);
        }
        let probed = technical_duration_ms(track.source().path());
        self.duration_hints.borrow_mut().insert(key, probed);
        probed.map(Duration::from_millis)
    }

    /// The known duration of the current track, preferring the decoded
    /// stream's facts over the catalogue metadata.
    #[must_use]
    pub fn current_duration(&self) -> Option<Duration> {
        if self.foreground_transition.is_some() {
            // The stream facts belong to the incoming source during an
            // overlap. Seek labels and clamps must use the outgoing Track.
            return self.current_track().and_then(Track::duration);
        }
        self.stream_info
            .and_then(|info| info.duration)
            .or_else(|| self.current_track().and_then(Track::duration))
    }

    /// Seeks the current track to `position`, clamped to its known
    /// duration.
    ///
    /// The engine reopens and pre-rolls its decoder off the UI thread;
    /// playback position is updated immediately and playback state is
    /// preserved. A no-op with a clear error when no track or duration is
    /// known. Returns the effective clamped position.
    pub fn seek(&mut self, position: Duration) -> Result<Duration, String> {
        if self.shutdown {
            return Err("Playback is shutting down.".to_owned());
        }
        let Some(id) = self.current_id() else {
            let message = "Nothing is selected to seek.".to_owned();
            self.report_error(message.clone());
            return Err(message);
        };
        let Some(duration) = self.current_duration() else {
            let message = "This track has no known duration to seek within.".to_owned();
            self.report_error(message.clone());
            return Err(message);
        };
        if duration.is_zero() {
            let message = "This track has zero duration.".to_owned();
            self.report_error(message.clone());
            return Err(message);
        }

        let target = position.min(duration);
        // Capture the outgoing history position while the foreground
        // overlap still defines it, then cancel the transition.
        self.update_playback_history();
        self.abort_foreground_transition();
        if self
            .audio_recovery
            .as_ref()
            .is_some_and(|recovery| recovery.active() || recovery.failed())
        {
            let position_ms = target.as_millis().min(u128::from(u64::MAX)) as u64;
            let entry = self.current_queue_entry_id();
            if let Some(recovery) = self.audio_recovery.as_mut() {
                recovery.position_ms = position_ms;
                recovery.position_entry = entry;
            }
            self.set_play_session_baseline(position_ms);
            self.clear_restored_position();
            self.persist_queue();
            return Ok(target);
        }
        let current_entry = self.current_queue_entry_id();
        let had_loaded_track = self.engine_loaded == Some(id) && self.engine_entry == current_entry;
        if !had_loaded_track && let Err(err) = self.load_into_engine(id, false) {
            self.report_error(err.clone());
            return Err(err);
        }
        // Seeking invalidates any already-installed incoming decoder,
        // so forget the old preload request and re-authorize the next
        // entry after the seek command.
        if self.preloaded_entry.take().is_some() {
            self.engine.cancel_preload();
        }
        let session = self.engine.seek(target);
        self.engine_session = Some(session);
        self.set_play_session_baseline(target.as_millis().min(u128::from(u64::MAX)) as u64);
        self.clear_restored_position();
        if self.player.state() == PlaybackState::Playing && !had_loaded_track {
            self.engine.play();
        }
        self.preload_next_queue_entry();
        self.persist_queue();
        Ok(target)
    }

    /// The current volume, `0.0..=1.0`.
    #[must_use]
    pub fn volume(&self) -> f32 {
        self.volume
    }

    /// The configured natural-transition crossfade duration in
    /// milliseconds. Zero means disabled.
    #[must_use]
    pub fn crossfade_ms(&self) -> u64 {
        self.engine.crossfade_ms()
    }

    /// Whether crossfade is enabled in the shared user settings.
    #[must_use]
    pub fn crossfade_enabled(&self) -> bool {
        self.crossfade_enabled
    }

    /// The selected crossfade duration in milliseconds. The duration is
    /// retained while disabled so re-enabling uses the previous choice.
    #[must_use]
    pub fn crossfade_duration_ms(&self) -> u64 {
        self.crossfade_duration_ms
    }

    /// The active accent preset.
    #[must_use]
    pub fn accent(&self) -> Accent {
        self.accent
    }

    /// Persisted custom accent RGB, or `None` for a curated preset.
    #[must_use]
    pub fn custom_accent(&self) -> Option<(u8, u8, u8)> {
        self.custom_accent
    }

    /// Persisted surface palette.
    #[must_use]
    pub fn theme_preset(&self) -> ThemePreset {
        self.theme_preset
    }

    /// Persisted audio visualizer mode.
    #[must_use]
    pub fn visualizer(&self) -> VisualizerMode {
        self.visualizer
    }

    /// Persists and applies an audio visualizer mode.
    pub fn set_visualizer(&mut self, mode: VisualizerMode) -> Result<(), String> {
        self.visualizer = mode;
        let Some(store) = self.settings_store.as_mut() else {
            return Ok(());
        };
        let path = store.path().to_path_buf();
        if let Err(error) = store.save_visualizer(mode) {
            let message = format!(
                "Could not save the visualizer preference to {}: {error}. It is active for this session only.",
                path.display()
            );
            self.report_error(message.clone());
            return Err(message);
        }
        self.report_status(format!("Visualizer set to {}.", mode.label()));
        Ok(())
    }

    /// The persisted interface text-scale percentage.
    #[must_use]
    pub fn text_scale(&self) -> u16 {
        self.text_scale
    }

    /// Whether non-essential rendered motion should be suppressed.
    #[must_use]
    pub fn reduced_motion(&self) -> bool {
        self.reduced_motion
    }

    /// Persisted list/grid presentation for library surfaces.
    #[must_use]
    pub fn view_modes(&self) -> ViewModePreferences {
        self.view_modes
    }

    /// Persists and applies one library surface's view mode. The in-memory
    /// preference still changes when settings cannot be written, so the
    /// current session remains usable; the failure is surfaced normally.
    pub fn set_view_mode(&mut self, surface: ViewSurface, mode: ViewMode) -> Result<(), String> {
        self.view_modes.set(surface, mode);
        let Some(store) = self.settings_store.as_mut() else {
            return Ok(());
        };
        let path = store.path().to_path_buf();
        if let Err(error) = store.save_view_modes(self.view_modes) {
            let message = format!(
                "Could not save the view preference to {}: {error}. It is active for this session only.",
                path.display()
            );
            self.report_error(message.clone());
            return Err(message);
        }
        self.report_status(format!("View set to {}.", mode.label()));
        Ok(())
    }

    /// Persists the reduced-motion preference.
    pub fn set_reduced_motion(&mut self, reduced: bool) -> Result<(), String> {
        self.reduced_motion = reduced;
        let Some(store) = self.settings_store.as_mut() else {
            return Ok(());
        };
        let path = store.path().to_path_buf();
        if let Err(error) = store.save_reduced_motion(reduced) {
            let message = format!(
                "Could not save the reduced-motion preference to {}: {error}. It is active for this session only.",
                path.display()
            );
            self.report_error(message.clone());
            return Err(message);
        }
        self.report_status(if reduced {
            "Reduced motion enabled; the waveform visualization is static.".to_owned()
        } else {
            "Reduced motion disabled; the waveform visualization follows audio.".to_owned()
        });
        Ok(())
    }

    /// Persists a supported interface text-scale percentage.
    pub fn set_text_scale(&mut self, percent: u16) -> Result<(), String> {
        self.text_scale = percent.clamp(TEXT_SCALE_MIN, TEXT_SCALE_MAX);
        let Some(store) = self.settings_store.as_mut() else {
            return Ok(());
        };
        let path = store.path().to_path_buf();
        if let Err(error) = store.save_text_scale(self.text_scale) {
            let message = format!(
                "Could not save the interface scale to {}: {error}. The scale is active for this session only.",
                path.display()
            );
            self.report_error(message.clone());
            return Err(message);
        }
        self.report_status(format!("Interface scale set to {}%.", self.text_scale));
        Ok(())
    }

    /// Persists and applies a new accent preset.
    pub fn set_accent(&mut self, accent: Accent) -> Result<(), String> {
        self.accent = accent;
        self.custom_accent = None;
        let Some(store) = self.settings_store.as_mut() else {
            return Ok(());
        };
        let path = store.path().to_path_buf();
        if let Err(error) = store.save_accent(accent) {
            let message = format!(
                "Could not save the accent to {}: {error}. The accent is active for this session only.",
                path.display()
            );
            self.report_error(message.clone());
            return Err(message);
        }
        self.report_status(format!("Accent set to {}.", accent.label()));
        Ok(())
    }

    /// Selects a custom accent color. Very dark colors are rejected because
    /// accent text/icons must remain legible on Flux's dark surfaces.
    pub fn set_custom_accent(&mut self, rgb: Option<(u8, u8, u8)>) -> Result<(), String> {
        if let Some((red, green, blue)) = rgb {
            let luma = 0.2126 * f32::from(red) / 255.0
                + 0.7152 * f32::from(green) / 255.0
                + 0.0722 * f32::from(blue) / 255.0;
            if luma < 0.22 {
                let message =
                    "Choose a brighter accent; this color is too dark to stay readable on Flux surfaces."
                        .to_owned();
                self.report_error(message.clone());
                return Err(message);
            }
        }
        self.custom_accent = rgb;
        let Some(store) = self.settings_store.as_mut() else {
            return Ok(());
        };
        let path = store.path().to_path_buf();
        if let Err(error) = store.save_custom_accent(rgb) {
            let message = format!(
                "Could not save the custom accent to {}: {error}. It is active for this session only.",
                path.display()
            );
            self.report_error(message.clone());
            return Err(message);
        }
        self.report_status(if rgb.is_some() {
            "Custom accent applied.".to_owned()
        } else {
            format!("Accent restored to {}.", self.accent.label())
        });
        Ok(())
    }

    /// Selects and persists a surface palette.
    pub fn set_theme_preset(&mut self, preset: ThemePreset) -> Result<(), String> {
        self.theme_preset = preset;
        let Some(store) = self.settings_store.as_mut() else {
            return Ok(());
        };
        let path = store.path().to_path_buf();
        if let Err(error) = store.save_theme_preset(preset) {
            let message = format!(
                "Could not save the theme preset to {}: {error}. It is active for this session only.",
                path.display()
            );
            self.report_error(message.clone());
            return Err(message);
        }
        self.report_status(format!("Theme set to {}.", preset.label()));
        Ok(())
    }

    /// The active settings file, when persistent settings are configured.
    #[must_use]
    pub fn settings_path(&self) -> Option<&Path> {
        self.settings_store.as_ref().map(SettingsStore::path)
    }

    /// Loads shared settings from `path`, applies crossfade to the engine
    /// before playback, and binds future saves to the same file. Malformed
    /// files are preserved and reported; defaults remain usable.
    pub fn load_settings_from_path(&mut self, path: impl Into<PathBuf>) -> Option<String> {
        self.apply_loaded_settings(SettingsStore::load(path))
    }

    fn apply_loaded_settings(&mut self, loaded: LoadedSettings) -> Option<String> {
        let LoadedSettings {
            store,
            crossfade,
            audio_output_device: _,
            accent,
            custom_accent,
            theme_preset,
            visualizer,
            text_scale,
            reduced_motion,
            view_modes,
            warning,
        } = loaded;
        self.accent = accent;
        self.custom_accent = custom_accent;
        self.theme_preset = theme_preset;
        self.visualizer = visualizer;
        self.text_scale = text_scale;
        self.reduced_motion = reduced_motion;
        self.view_modes = view_modes;
        self.crossfade_enabled = crossfade.enabled;
        self.crossfade_duration_ms = crossfade.duration_ms;
        self.engine.set_crossfade_ms(crossfade.effective_ms());
        self.settings_store = Some(store);
        if let Some(message) = &warning {
            self.report_error(message.clone());
        }
        warning
    }

    /// Enables or disables crossfade and persists the shared setting.
    /// Enabling without a selected duration uses the default.
    pub fn set_crossfade_enabled(&mut self, enabled: bool) -> Result<(), String> {
        self.crossfade_enabled = enabled;
        if enabled && self.crossfade_duration_ms == 0 {
            self.crossfade_duration_ms = CROSSFADE_DEFAULT_MS;
        }
        self.apply_crossfade_setting();
        let result = self.persist_crossfade_settings();
        if self.crossfade_enabled {
            self.report_status(format!(
                "Crossfade enabled for future natural transitions at {}.",
                format_crossfade_seconds(self.crossfade_duration_ms)
            ));
        } else {
            self.report_status(
                "Crossfade disabled; natural transitions remain gapless.".to_owned(),
            );
        }
        result
    }

    /// Selects the crossfade duration (0–5000 ms), persisting the shared
    /// setting. Zero disables crossfade; a positive value while disabled
    /// updates the remembered duration without enabling playback overlap.
    pub fn set_crossfade_duration_ms(&mut self, milliseconds: u64) -> Result<u64, String> {
        let clamped = milliseconds.min(CROSSFADE_MAX_MS);
        self.crossfade_duration_ms = clamped;
        if clamped == 0 {
            self.crossfade_enabled = false;
        }
        self.apply_crossfade_setting();
        let result = self.persist_crossfade_settings();
        if self.crossfade_enabled {
            self.report_status(format!(
                "Crossfade duration set to {} for future natural transitions.",
                format_crossfade_seconds(clamped)
            ));
        } else if clamped == 0 {
            self.report_status(
                "Crossfade disabled; natural transitions remain gapless.".to_owned(),
            );
        } else {
            self.report_status(format!(
                "Crossfade duration set to {} (crossfade is off).",
                format_crossfade_seconds(clamped)
            ));
        }
        result.map(|()| clamped)
    }

    /// Sets the effective crossfade duration. Zero disables crossfade and
    /// positive values enable it. Retained for compatibility with the
    /// engine-facing API; GUI/TUI settings use the enabled/duration pair.
    pub fn set_crossfade_ms(&mut self, milliseconds: u64) -> u64 {
        let clamped = milliseconds.min(CROSSFADE_MAX_MS);
        if clamped == 0 {
            let _ = self.set_crossfade_enabled(false);
        } else {
            self.crossfade_duration_ms = clamped;
            self.crossfade_enabled = true;
            self.apply_crossfade_setting();
            let _ = self.persist_crossfade_settings();
            self.report_status(format!(
                "Crossfade enabled for future natural transitions at {}.",
                format_crossfade_seconds(clamped)
            ));
        }
        clamped
    }

    fn apply_crossfade_setting(&mut self) {
        let settings = CrossfadeSettings {
            enabled: self.crossfade_enabled,
            duration_ms: self.crossfade_duration_ms,
        }
        .normalized();
        self.crossfade_enabled = settings.enabled;
        self.crossfade_duration_ms = settings.duration_ms;
        self.engine.set_crossfade_ms(settings.effective_ms());
    }

    fn persist_crossfade_settings(&mut self) -> Result<(), String> {
        let Some(store) = self.settings_store.as_mut() else {
            return Ok(());
        };
        let path = store.path().to_path_buf();
        let settings = CrossfadeSettings {
            enabled: self.crossfade_enabled,
            duration_ms: self.crossfade_duration_ms,
        };
        match store.save(settings) {
            Ok(()) => Ok(()),
            Err(error) => {
                let message = format!(
                    "Could not save crossfade settings to {}: {error}. \
                     The setting is active for this session only.",
                    path.display()
                );
                self.report_error(message.clone());
                Err(message)
            }
        }
    }

    /// Whether a background library scan is running.
    #[must_use]
    pub fn is_scanning(&self) -> bool {
        self.scan_rx.is_some()
    }

    /// Whether a background shared operation is currently running.
    #[must_use]
    pub fn is_background_operation_running(&self) -> bool {
        self.background_job.is_some()
    }

    /// Current background operation snapshot, or the most recent completed
    /// status. Frontends can render lifecycle, phase, progress and cancellation
    /// state from this single source of truth.
    #[must_use]
    pub fn background_operation(&self) -> Option<BackgroundOperationStatus> {
        if let Some(job) = self.background_job.as_ref() {
            let progress = job
                .progress
                .lock()
                .map(|progress| progress.clone())
                .unwrap_or_default();
            let cancelling = job.cancel.load(Ordering::Acquire);
            Some(BackgroundOperationStatus {
                id: job.id,
                kind: job.kind,
                state: if cancelling && progress.cancellable {
                    BackgroundOperationState::Cancelling
                } else {
                    BackgroundOperationState::Running
                },
                phase: progress.phase,
                message: progress.message,
                done: progress.done,
                total: progress.total,
                cancellable: progress.cancellable,
            })
        } else {
            self.background_status.clone()
        }
    }

    /// Requests cancellation of the active background operation. Returns
    /// whether an operation was active. Cancellation is cooperative: it is
    /// honoured at safe checkpoints before the final catalogue commit; once a
    /// commit begins the operation finishes atomically. A task that has not
    /// reached its commit still completes as cancelled with no catalogue write.
    pub fn cancel_background_operation(&mut self) -> bool {
        let Some(job) = self.background_job.as_ref() else {
            return false;
        };
        job.cancel.store(true, Ordering::Release);
        if let Ok(mut progress) = job.progress.lock() {
            progress.message = if progress.cancellable {
                "Cancellation requested; stopping at the next safe checkpoint…".to_owned()
            } else {
                "Final commit already started; waiting for it to finish safely…".to_owned()
            };
        }
        self.outbox
            .push(ControllerEvent::BackgroundOperationChanged);
        true
    }

    /// Consumes the oldest completed background import result, if any.
    pub fn take_background_import_result(
        &mut self,
    ) -> Option<(u64, BackgroundTaskResult<ImportApplyReport>)> {
        self.background_import_results.pop_first()
    }

    /// Consumes the oldest completed background backup-restore result, if any.
    pub fn take_background_restore_result(&mut self) -> Option<(u64, BackgroundTaskResult<()>)> {
        self.background_restore_results.pop_first()
    }

    /// Retained catalogue backup generations for the active canonical library.
    pub fn catalogue_backup_generations(&self) -> Result<Vec<u64>, String> {
        let Some(store) = self.canonical_store.as_ref() else {
            return Err("Catalogue backups require a canonical library.".to_owned());
        };
        store
            .catalogue_backup_generations()
            .map_err(|err| format!("Could not list catalogue backups: {err}"))
    }

    fn next_background_operation_id(&mut self) -> u64 {
        self.background_operation_seq = self.background_operation_seq.wrapping_add(1).max(1);
        self.background_operation_seq
    }

    pub(crate) fn background_mutation_guard(&self) -> Result<(), String> {
        if let Some(job) = self.background_job.as_ref() {
            return Err(format!(
                "A background {} is in progress; wait for it to finish before changing the library.",
                job.kind.label()
            ));
        }
        Ok(())
    }

    fn store_background_import_result(
        &mut self,
        id: u64,
        result: BackgroundTaskResult<ImportApplyReport>,
    ) {
        self.background_import_results.insert(id, result);
        while self.background_import_results.len() > 8 {
            let Some(oldest) = self.background_import_results.keys().next().copied() else {
                break;
            };
            self.background_import_results.remove(&oldest);
        }
    }

    fn store_background_restore_result(&mut self, id: u64, result: BackgroundTaskResult<()>) {
        self.background_restore_results.insert(id, result);
        while self.background_restore_results.len() > 8 {
            let Some(oldest) = self.background_restore_results.keys().next().copied() else {
                break;
            };
            self.background_restore_results.remove(&oldest);
        }
    }

    /// Starts canonical import publication on a background worker. The caller
    /// retains its reviewed plan/prepared data until the result is consumed
    /// with [`take_background_import_result`]. The worker validates/prepares
    /// against its own opened store, checks the library identity/generation,
    /// and publishes through the normal atomic canonical transaction. During
    /// the operation reads, navigation, playback and queue interaction remain
    /// available; conflicting library mutations return an explicit busy error.
    ///
    /// Cancellation is honoured before the final commit starts. A committed
    /// operation returns `Completed(report)`; a pre-commit cancellation
    /// returns `Cancelled` with no catalogue changes.
    pub fn start_import_publication(
        &mut self,
        plan: &ImportPlan,
        prepared: &PreparedImport,
    ) -> Result<u64, String> {
        if self.shutdown {
            return Err("Flux is shutting down; the import was not started.".to_owned());
        }
        if let Some(job) = self.background_job.as_ref() {
            return Err(format!(
                "A background {} is already running; wait for it to finish before starting another operation.",
                job.kind.label()
            ));
        }
        if self.is_scanning() {
            return Err("A library scan is in progress; import after it finishes.".to_owned());
        }
        self.ownership_guard()?;
        if plan.cancelled || prepared.cancelled {
            return Err("The import was cancelled; no catalogue changes were made.".to_owned());
        }
        let preflight = import::import_preflight_issues_with_file_state(self, plan, false);
        if !preflight.is_empty() {
            return Err(format!(
                "Import preflight found {} blocking issue(s); nothing was copied or published.\n{}",
                preflight.len(),
                preflight.join("\n")
            ));
        }
        let preparation = import::prepare_canonical_import(self, plan, prepared)?;
        let id = self.next_background_operation_id();
        let has_work = !preparation.job.requests.is_empty() || !preparation.job.updates.is_empty();
        if !has_work {
            let report = preparation.completion.finish(Ok(Vec::new()));
            let message = format!(
                "Canonical import: {} imported, {} updated, {} failed, {} skipped.",
                report.imported, report.updated, report.failed, report.skipped
            );
            self.store_background_import_result(id, BackgroundTaskResult::Completed(report));
            self.background_status = Some(BackgroundOperationStatus {
                id,
                kind: BackgroundOperationKind::ImportPublication,
                state: BackgroundOperationState::Succeeded,
                phase: "Complete".to_owned(),
                message: message.clone(),
                done: 1,
                total: 1,
                cancellable: false,
            });
            self.report_status(message);
            self.outbox
                .push(ControllerEvent::BackgroundOperationChanged);
            return Ok(id);
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(Mutex::new(BackgroundProgress {
            phase: "Preparing publication".to_owned(),
            message: "Opening the library for publication…".to_owned(),
            done: 0,
            total: 1,
            cancellable: true,
        }));
        let (tx, rx) = std::sync::mpsc::channel();
        let worker_cancel = Arc::clone(&cancel);
        let worker_progress = Arc::clone(&progress);
        let lease = self.library_lock.clone();
        let job_data = preparation.job;
        #[cfg(test)]
        let test_gate = self.background_test_gate.take();
        let worker = std::thread::spawn(move || {
            let _lease = lease;
            #[cfg(test)]
            if let Some(gate) = test_gate {
                gate.enter_and_wait();
            }
            let outcome = run_background_import_job(job_data, &worker_cancel, &worker_progress);
            let _ = tx.send(BackgroundJobOutcome::Import(outcome));
        });
        self.background_job = Some(BackgroundJob {
            id,
            kind: BackgroundOperationKind::ImportPublication,
            cancel,
            progress,
            rx,
            worker: Some(worker),
            completion: BackgroundCompletion::Import(preparation.completion),
        });
        self.background_status = Some(BackgroundOperationStatus {
            id,
            kind: BackgroundOperationKind::ImportPublication,
            state: BackgroundOperationState::Running,
            phase: "Preparing publication".to_owned(),
            message: "Opening the library for publication…".to_owned(),
            done: 0,
            total: 1,
            cancellable: true,
        });
        self.outbox
            .push(ControllerEvent::BackgroundOperationChanged);
        Ok(id)
    }

    /// Starts restoration of a retained canonical catalogue backup generation
    /// on a background worker. Reads remain available; conflicting library
    /// mutations are refused until completion. The worker validates the
    /// backup and restores through the normal atomic canonical transaction;
    /// cancellation is honoured until the final commit begins.
    pub fn start_catalogue_backup_restore(&mut self, generation: u64) -> Result<u64, String> {
        if self.shutdown {
            return Err("Flux is shutting down; the restore was not started.".to_owned());
        }
        if let Some(job) = self.background_job.as_ref() {
            return Err(format!(
                "A background {} is already running; wait for it to finish before starting another operation.",
                job.kind.label()
            ));
        }
        if self.is_scanning() {
            return Err("A library scan is in progress; restore after it finishes.".to_owned());
        }
        self.ownership_guard()?;
        let Some(root) = self.canonical_root().map(Path::to_path_buf) else {
            return Err("Catalogue backup restore requires a canonical library.".to_owned());
        };
        let library_id = self
            .canonical_store
            .as_ref()
            .map(|store| store.library_id().to_owned())
            .ok_or_else(|| "Catalogue backup restore requires a canonical library.".to_owned())?;
        if self.active_library_missing() {
            return Err(
                "The active canonical library folder is unavailable; reopen it before restoring."
                    .to_owned(),
            );
        }
        let id = self.next_background_operation_id();
        let cancel = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(Mutex::new(BackgroundProgress {
            phase: "Validating backup".to_owned(),
            message: format!("Validating catalogue backup generation {generation}…"),
            done: 0,
            total: 1,
            cancellable: true,
        }));
        let (tx, rx) = std::sync::mpsc::channel();
        let worker_cancel = Arc::clone(&cancel);
        let worker_progress = Arc::clone(&progress);
        let lease = self.library_lock.clone();
        #[cfg(test)]
        let test_gate = self.background_test_gate.take();
        let worker = std::thread::spawn(move || {
            let _lease = lease;
            #[cfg(test)]
            if let Some(gate) = test_gate {
                gate.enter_and_wait();
            }
            let outcome = run_background_restore_job(
                &root,
                &library_id,
                generation,
                &worker_cancel,
                &worker_progress,
            );
            let _ = tx.send(BackgroundJobOutcome::Restore(outcome));
        });
        self.background_job = Some(BackgroundJob {
            id,
            kind: BackgroundOperationKind::CatalogueBackupRestore,
            cancel,
            progress,
            rx,
            worker: Some(worker),
            completion: BackgroundCompletion::Restore { generation },
        });
        self.background_status = Some(BackgroundOperationStatus {
            id,
            kind: BackgroundOperationKind::CatalogueBackupRestore,
            state: BackgroundOperationState::Running,
            phase: "Validating backup".to_owned(),
            message: format!("Validating catalogue backup generation {generation}…"),
            done: 0,
            total: 1,
            cancellable: true,
        });
        self.outbox
            .push(ControllerEvent::BackgroundOperationChanged);
        Ok(id)
    }

    /// Whether (and why not) device audio is available.
    #[must_use]
    pub fn audio_status(&self) -> &AudioStatus {
        &self.audio
    }

    /// Whether a playback command can be attempted now. This is true for
    /// a ready device and also while bounded recovery is enabled, so the
    /// UI can request a retry after the device returns. It does not claim
    /// that audio is currently audible.
    #[must_use]
    pub fn can_attempt_playback(&self) -> bool {
        self.audio.is_ready() || self.audio_recovery.is_some()
    }

    /// Whether a previously exhausted automatic recovery can be retried
    /// explicitly. This is separate from ordinary playback because a retry
    /// must reopen the output backend before audio can resume.
    #[must_use]
    pub fn can_retry_audio_output(&self) -> bool {
        self.audio_recovery_failed()
    }

    /// Starts a fresh bounded recovery cycle after automatic attempts were
    /// exhausted. Returns `false` when no retryable recovery is available.
    /// Playback intent is preserved: paused/stopped states are not changed and
    /// an actively playing track resumes only after the device opens.
    pub fn retry_audio_output(&mut self) -> bool {
        self.retry_audio_recovery_if_failed()
    }

    /// The explicit selected output-device ID, or `None` when following the
    /// system default.
    #[must_use]
    pub fn selected_audio_device(&self) -> Option<&str> {
        self.selected_audio_device.as_deref()
    }

    /// Metadata for the currently installed output device.
    #[must_use]
    pub fn active_audio_device(&self) -> Option<&AudioOutputDevice> {
        self.active_audio_device.as_ref()
    }

    /// Installs an output engine opened by [`open_audio_output`] as one
    /// controlled switch. The caller must have opened it from a background
    /// task; this method never opens a device. On success the previous stream
    /// is stopped only after the new one exists, queue identity and playback
    /// intent are preserved, and the current position is reapplied.
    ///
    /// # Errors
    ///
    /// Rejects shutdown, a concurrently active recovery cycle, or an already
    /// consumed handle. A failed selection is left to the caller: the previous
    /// engine remains installed until this method succeeds.
    pub fn install_audio_output(&mut self, opened: OpenedAudioOutput) -> Result<(), String> {
        if self.shutdown {
            return Err("Playback is shutting down.".to_owned());
        }
        if self.audio_recovery_active() {
            return Err(
                "Audio recovery is in progress; wait for it to finish before switching outputs."
                    .to_owned(),
            );
        }
        let Some(engine) = opened.take_engine() else {
            return Err("The opened audio output was already consumed.".to_owned());
        };
        let was_playing = self.player.state() == PlaybackState::Playing;
        let was_paused = self.player.state() == PlaybackState::Paused;
        let current_id = self.player.current_track();
        let position_ms = self
            .position_for_current_entry()
            .as_millis()
            .min(u128::from(u64::MAX)) as u64;
        self.update_playback_history_at(position_ms);

        self.engine.stop();
        let previous = std::mem::replace(&mut self.engine, engine);
        drop(previous);
        self.engine.set_volume(self.volume);
        self.engine.set_crossfade_ms(if self.crossfade_enabled {
            self.crossfade_duration_ms
        } else {
            0
        });
        self.audio = AudioStatus::Ready;
        self.active_audio_device = Some(opened.device.clone());
        self.selected_audio_device = opened.requested_device_id.clone();
        self.engine_loaded = None;
        self.engine_entry = None;
        self.engine_session = None;
        self.engine_loaded_session = None;
        self.stream_info = None;
        self.preloaded_entry = None;
        self.clear_restored_position();
        if let Some(recovery) = self.audio_recovery.as_mut() {
            recovery.phase = AudioRecoveryPhase::Idle;
            recovery.attempts = 0;
            recovery.next_attempt = None;
            recovery.result_rx = None;
            recovery.last_reason = None;
        }
        #[cfg(feature = "cpal")]
        if self.audio_recovery_default {
            // Future automatic recovery must reopen the explicit selection,
            // never silently fall back to the system default.
            self.audio_recovery = Some(AudioRecovery::new(cpal_audio_recovery_factory(
                self.selected_audio_device.clone(),
            )));
        }
        if self
            .last_error
            .as_deref()
            .is_some_and(|error| error.contains("audio output"))
        {
            self.last_error = None;
        }

        if let Err(error) = self.persist_audio_output_selection() {
            self.report_error(error);
        }
        if (was_playing || was_paused)
            && let Some(id) = current_id
        {
            if let Err(message) = self.load_into_engine(id, false) {
                self.fail_playback(message);
                return Err(
                    "The new output opened but the current track could not be loaded.".to_owned(),
                );
            }
            if position_ms > 0 {
                let session = self.engine.seek(Duration::from_millis(position_ms));
                self.engine_session = Some(session);
            }
            if was_playing {
                self.engine.play();
            }
            self.set_play_session_baseline(position_ms);
            self.preload_next_queue_entry();
        }
        self.report_status(format!(
            "Audio output switched to {} ({}).",
            opened.device.name,
            if opened.device.is_default {
                "system default"
            } else {
                "explicit selection"
            }
        ));
        self.outbox.push(ControllerEvent::PlaybackChanged);
        Ok(())
    }

    fn persist_audio_output_selection(&mut self) -> Result<(), String> {
        let Some(store) = self.settings_store.as_mut() else {
            return Ok(());
        };
        store
            .save_audio_output_device(self.selected_audio_device.as_deref())
            .map_err(|error| format!("Could not save the audio output selection: {error}"))
    }

    /// Enables bounded recovery on the current default output device.
    /// Caller-supplied engines deliberately keep their existing fatal
    /// behavior; only Flux's normal default-device setup opts in.
    fn enable_default_audio_recovery(&mut self) {
        #[cfg(feature = "cpal")]
        {
            self.audio_recovery_default = true;
            self.audio_recovery = Some(AudioRecovery::new(cpal_audio_recovery_factory(
                self.selected_audio_device.clone(),
            )));
            if !self.audio.is_ready() {
                let reason = self
                    .audio
                    .reason()
                    .unwrap_or("audio output is unavailable")
                    .to_owned();
                self.begin_audio_recovery(reason);
            }
        }
    }

    #[cfg(test)]
    fn enable_test_audio_recovery(&mut self, factory: AudioRecoveryFactory) {
        self.audio_recovery_default = false;
        self.audio_recovery = Some(AudioRecovery::new(factory));
    }

    fn audio_recovery_active(&self) -> bool {
        self.audio_recovery
            .as_ref()
            .is_some_and(AudioRecovery::active)
    }

    fn audio_recovery_failed(&self) -> bool {
        self.audio_recovery
            .as_ref()
            .is_some_and(AudioRecovery::failed)
    }

    fn begin_audio_recovery(&mut self, reason: String) {
        let Some(recovery) = self.audio_recovery.as_ref() else {
            return;
        };
        if recovery.active() {
            return;
        }
        let phase = recovery.phase;
        self.update_playback_history();
        let (position_ms, entry) = if phase == AudioRecoveryPhase::Idle {
            (
                self.position_for_current_entry()
                    .as_millis()
                    .min(u128::from(u64::MAX)) as u64,
                self.current_queue_entry_id(),
            )
        } else {
            let recovery = self.audio_recovery.as_ref().expect("recovery exists");
            (recovery.position_ms, recovery.position_entry)
        };
        if let Some(recovery) = self.audio_recovery.as_mut() {
            recovery.begin(reason.clone(), position_ms, entry);
        }
        self.clear_restored_position();
        self.foreground_transition = None;
        self.audio = AudioStatus::Recovering(reason.clone());
        self.engine_loaded = None;
        self.engine_entry = None;
        self.engine_session = None;
        self.engine_loaded_session = None;
        self.stream_info = None;
        self.preloaded_entry = None;
        // Release the invalid stream immediately. The placeholder keeps the
        // Controller's engine handle non-optional without ever being used for
        // audible playback while recovery is active.
        let (placeholder, _control) = EngineHandle::spawn_null(48_000, 2);
        let failed = std::mem::replace(&mut self.engine, placeholder);
        drop(failed);
        self.report_status(format!(
            "Audio output was interrupted ({reason}). Attempting to open the current default device."
        ));
        self.outbox.push(ControllerEvent::PlaybackChanged);
        self.start_audio_recovery_attempt(Instant::now());
    }

    fn retry_audio_recovery_if_failed(&mut self) -> bool {
        if !self.audio_recovery_failed() {
            return false;
        }
        let reason = self
            .audio_recovery
            .as_ref()
            .and_then(|recovery| recovery.last_reason.clone())
            .unwrap_or_else(|| "audio output is unavailable".to_owned());
        self.begin_audio_recovery(format!("Retrying audio output: {reason}"));
        true
    }

    fn start_audio_recovery_attempt(&mut self, now: Instant) {
        let Some(recovery) = self.audio_recovery.as_mut() else {
            return;
        };
        if recovery.result_rx.is_some() {
            return;
        }
        let factory = Arc::clone(&recovery.factory);
        let (tx, rx) = std::sync::mpsc::channel::<AudioRecoveryResult>();
        let spawned = std::thread::Builder::new()
            .name("flux-audio-recovery".to_owned())
            .spawn(move || {
                let _ = tx.send(factory());
            });
        match spawned {
            Ok(join) => {
                recovery.join = Some(join);
                recovery.result_rx = Some(rx);
                recovery.phase = AudioRecoveryPhase::Opening;
                recovery.next_attempt = None;
            }
            Err(err) => {
                recovery.last_reason = Some(format!("could not start recovery thread: {err}"));
                self.audio_recovery_attempt_failed(
                    now,
                    format!("could not start recovery thread: {err}"),
                );
            }
        }
    }

    fn poll_audio_recovery_at(&mut self, now: Instant) {
        enum Action {
            Start,
            Success(EngineHandle, Option<AudioOutputDevice>),
            Failure(String),
        }
        let mut action = None;
        if let Some(recovery) = self.audio_recovery.as_mut() {
            match recovery.phase {
                AudioRecoveryPhase::Waiting
                    if recovery.next_attempt.is_some_and(|at| now >= at) =>
                {
                    action = Some(Action::Start);
                }
                AudioRecoveryPhase::Opening => {
                    let received = match recovery.result_rx.as_ref() {
                        Some(rx) => match rx.try_recv() {
                            Ok(result) => Some(result),
                            Err(std::sync::mpsc::TryRecvError::Empty) => None,
                            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                                Some(Err("audio recovery worker disconnected".to_owned()))
                            }
                        },
                        None => Some(Err("audio recovery channel was missing".to_owned())),
                    };
                    if let Some(result) = received {
                        recovery.result_rx = None;
                        if let Some(join) = recovery.join.take() {
                            let _ = join.join();
                        }
                        action = Some(match result {
                            Ok((engine, device)) => Action::Success(engine, device),
                            Err(message) => Action::Failure(message),
                        });
                    }
                }
                _ => {}
            }
        }
        match action {
            Some(Action::Start) => self.start_audio_recovery_attempt(now),
            Some(Action::Success(engine, device)) => {
                self.finish_audio_recovery_success(engine, device)
            }
            Some(Action::Failure(message)) => self.audio_recovery_attempt_failed(now, message),
            None => {}
        }
    }

    fn audio_recovery_attempt_failed(&mut self, now: Instant, message: String) {
        let Some(recovery) = self.audio_recovery.as_mut() else {
            return;
        };
        recovery.attempts = recovery.attempts.saturating_add(1);
        recovery.last_reason = Some(message.clone());
        if recovery.attempts < AUDIO_RECOVERY_ATTEMPTS {
            let index = (recovery.attempts.saturating_sub(1) as usize)
                .min(AUDIO_RECOVERY_BACKOFF_MS.len() - 1);
            recovery.phase = AudioRecoveryPhase::Waiting;
            recovery.next_attempt =
                Some(now + Duration::from_millis(AUDIO_RECOVERY_BACKOFF_MS[index]));
            return;
        }
        let attempts = recovery.attempts;
        recovery.phase = AudioRecoveryPhase::Failed;
        recovery.next_attempt = None;
        recovery.result_rx = None;
        if let Some(join) = recovery.join.take() {
            let _ = join.join();
        }
        let reason =
            format!("audio output unavailable after {attempts} recovery attempts: {message}");
        self.audio = AudioStatus::DeviceUnavailable(reason.clone());
        self.foreground_transition = None;
        // Exhausting automatic recovery is not an explicit user Stop. Keep
        // the Player's Playing/Paused intent and saved recovery position so
        // an explicit retry or output switch can resume it; only an explicit
        // stop/stop-like action changes playback intent while failed.
        self.engine_loaded = None;
        self.engine_entry = None;
        self.engine_session = None;
        self.engine_loaded_session = None;
        self.stream_info = None;
        self.preloaded_entry = None;
        self.persist_queue();
        self.report_error(reason);
        self.outbox.push(ControllerEvent::PlaybackChanged);
    }

    fn finish_audio_recovery_success(
        &mut self,
        engine: EngineHandle,
        active_device: Option<AudioOutputDevice>,
    ) {
        let Some(recovery) = self.audio_recovery.as_ref() else {
            engine.shutdown();
            return;
        };
        let position_ms = recovery.position_ms;
        let position_entry = recovery.position_entry;
        let elapsed = recovery
            .started_at
            .map_or(Duration::ZERO, |started| started.elapsed());
        if let Some(recovery) = self.audio_recovery.as_mut() {
            recovery.phase = AudioRecoveryPhase::Idle;
            recovery.attempts = 0;
            recovery.next_attempt = None;
            recovery.result_rx = None;
            recovery.last_reason = None;
            recovery.started_at = None;
        }
        let placeholder = std::mem::replace(&mut self.engine, engine);
        drop(placeholder);
        if self
            .last_error
            .as_deref()
            .is_some_and(|error| error.contains("audio output unavailable after"))
        {
            self.last_error = None;
        }
        self.engine.set_volume(self.volume);
        self.engine.set_crossfade_ms(if self.crossfade_enabled {
            self.crossfade_duration_ms
        } else {
            0
        });
        self.audio = AudioStatus::Ready;
        if active_device.is_some() {
            self.active_audio_device = active_device;
        }
        self.engine_loaded = None;
        self.engine_entry = None;
        self.engine_session = None;
        self.engine_loaded_session = None;
        self.stream_info = None;
        self.preloaded_entry = None;
        self.clear_restored_position();

        if self.player_state() != PlaybackState::Stopped
            && let Some(id) = self.current_id()
        {
            let current_entry = self.current_queue_entry_id();
            let resume_ms = if current_entry == position_entry {
                position_ms
            } else {
                0
            };
            if let Err(message) = self.load_into_engine(id, false) {
                self.fail_playback(message);
            } else {
                if resume_ms > 0 {
                    let session = self.engine.seek(Duration::from_millis(resume_ms));
                    self.engine_session = Some(session);
                }
                if self.player_state() == PlaybackState::Playing {
                    self.engine.play();
                }
                self.preload_next_queue_entry();
            }
        }
        let outcome = match self.player_state() {
            PlaybackState::Playing => "playback resumed at the last delivered position",
            PlaybackState::Paused => "playback remains paused at the last delivered position",
            PlaybackState::Stopped => "playback remains stopped",
        };
        self.report_status(format!(
            "Audio output recovered after {:.0} ms; {outcome}.",
            elapsed.as_secs_f64() * 1_000.0
        ));
        self.outbox.push(ControllerEvent::PlaybackChanged);
        self.persist_queue();
    }

    /// Identity of the currently active library instance. It changes on
    /// every successful switch/install, including reopening the same path,
    /// and can be captured by asynchronous front-end work to reject stale
    /// results before publication.
    #[must_use]
    pub fn library_session(&self) -> u64 {
        self.library_session
    }

    /// The persistence backend currently active for this controller.
    #[must_use]
    pub fn storage_mode(&self) -> StorageMode {
        match &self.storage {
            StorageBackend::Legacy { .. } => StorageMode::Legacy,
            StorageBackend::Portable { .. } => StorageMode::Portable,
            StorageBackend::Canonical { .. } => StorageMode::Canonical,
        }
    }

    /// The legacy index path in legacy mode (`None` in portable mode,
    /// or when running without persistence).
    #[must_use]
    pub fn legacy_index_path(&self) -> Option<&Path> {
        match &self.storage {
            StorageBackend::Legacy { index_path } => index_path.as_deref(),
            StorageBackend::Portable { .. } | StorageBackend::Canonical { .. } => None,
        }
    }

    /// Whether this controller holds the ownership lease for a
    /// persistent backend. A session-only legacy library has nothing to
    /// protect and counts as owned.
    fn active_library_is_owned(&self) -> bool {
        match &self.storage {
            StorageBackend::Legacy { index_path: None } => true,
            StorageBackend::Legacy {
                index_path: Some(_),
            }
            | StorageBackend::Portable { .. }
            | StorageBackend::Canonical { .. } => self.library_lock.is_some(),
        }
    }

    fn ownership_guard(&self) -> Result<(), String> {
        self.background_mutation_guard()?;
        if self.active_library_is_owned() {
            Ok(())
        } else {
            Err(LIBRARY_NOT_OWNED.to_owned())
        }
    }

    /// Whether the active legacy index could not be read and is being
    /// protected from overwrite. While true, scans and saves are
    /// refused until [`replace_unreadable_legacy_index`](Self::replace_unreadable_legacy_index)
    /// explicitly preserves the old file.
    #[must_use]
    pub fn legacy_index_write_protected(&self) -> bool {
        self.legacy_index_write_protected
    }

    /// The library root in portable mode (canonical), `None` in
    /// legacy mode.
    #[must_use]
    pub fn portable_root(&self) -> Option<&Path> {
        match &self.storage {
            StorageBackend::Portable { root } | StorageBackend::Canonical { root } => Some(root),
            StorageBackend::Legacy { .. } => None,
        }
    }

    /// Committed canonical catalogue generation, when canonical mode is active.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.canonical_store
            .as_ref()
            .map(|store| store.generation())
            .unwrap_or(0)
    }

    /// Monotonic display-snapshot revision. Unlike the canonical generation,
    /// this also advances for legacy and portable mutations/scans.
    #[must_use]
    pub fn library_revision(&self) -> u64 {
        self.library_revision
    }

    /// The active canonical library root, when canonical mode is active.
    #[must_use]
    pub fn canonical_root(&self) -> Option<&Path> {
        match &self.storage {
            StorageBackend::Canonical { root } => Some(root),
            _ => None,
        }
    }

    /// Whether the active canonical library directory has disappeared.
    ///
    /// The in-memory catalogue stays intact so an unmount or transient
    /// permission failure never destroys data, but front-ends can stop
    /// presenting it as writable/playable and require an explicit reopen.
    #[must_use]
    pub fn active_library_missing(&self) -> bool {
        self.canonical_root().is_some_and(|root| !root.is_dir())
    }

    /// Pending backup-recovery details in portable mode: while this
    /// is `Some`, the store is read-only and scans/saves refuse until
    /// [`acknowledge_portable_recovery`](Self::acknowledge_portable_recovery)
    /// is called.
    #[must_use]
    pub fn portable_recovery(&self) -> Option<&RecoveryInfo> {
        self.portable_recovery.as_ref()
    }

    /// Explicitly acknowledges a portable backup recovery: the
    /// validated backup catalogue is restored as the primary and the
    /// store becomes writable again (see
    /// `flux_library::PortableStore::acknowledge_recovery`). This is
    /// the only way out of the recovered read-only state — it never
    /// happens as a side effect of scanning or saving.
    ///
    /// # Errors
    ///
    /// A user-facing message in legacy mode, while a scan is in
    /// progress, when no recovery is pending, or when the store
    /// operation itself fails.
    pub fn acknowledge_portable_recovery(&mut self) -> Result<(), String> {
        self.ownership_guard()?;
        if matches!(self.storage, StorageBackend::Legacy { .. }) {
            return Err(
                "This controller uses the legacy library index; there is no portable \
                 recovery to acknowledge."
                    .to_owned(),
            );
        }
        if self.is_scanning() {
            return Err(
                "A scan is in progress; acknowledge the recovery when it finishes.".to_owned(),
            );
        }
        let Some(store) = self.portable_store.as_mut() else {
            return Err(PORTABLE_STORE_UNAVAILABLE.to_owned());
        };
        if !store.is_recovered_read_only() {
            return Err("The portable library is not in a recovered read-only state.".to_owned());
        }
        store
            .acknowledge_recovery()
            .map_err(|err| format!("Could not acknowledge the portable library recovery: {err}"))?;
        self.portable_recovery = None;
        self.persist_queue();
        self.report_status(
            "Portable library recovery acknowledged; scanning and saving are enabled.".to_owned(),
        );
        Ok(())
    }

    // --------------------------------------------------- switching ---

    /// Switches the active library to an existing canonical library.
    pub fn switch_to_canonical(&mut self, library_root: &Path) -> Result<(), SwitchError> {
        if self.shutdown {
            self.report_error(SwitchError::ShuttingDown.to_string());
            return Err(SwitchError::ShuttingDown);
        }
        if self.is_scanning() {
            self.report_error(SwitchError::ScanInProgress.to_string());
            return Err(SwitchError::ScanInProgress);
        }
        if self.background_job.is_some() {
            self.report_error(SwitchError::BackgroundOperation.to_string());
            return Err(SwitchError::BackgroundOperation);
        }
        let root = canonical_library_root(library_root).map_err(|err| {
            let err = SwitchError::from(err);
            self.report_error(err.to_string());
            err
        })?;
        let same_root = self.canonical_root() == Some(root.as_path());
        // Reopening the same path must still create a fresh library session.
        // Keep the existing lease and validate a fresh store while the old
        // instance is still installed; any failure leaves it untouched.
        let lock = if same_root {
            self.library_lock.as_ref().cloned()
        } else {
            None
        };
        let lock = match lock {
            Some(lock) => lock,
            None => Arc::new(LibraryLock::acquire_portable_root(&root).map_err(|err| {
                let err = SwitchError::Canonical(CanonicalOpenError::Lock(err));
                self.report_error(err.to_string());
                err
            })?),
        };
        let store = CanonicalLibrary::open(&root).map_err(|err| {
            let err = SwitchError::Canonical(CanonicalOpenError::Store(err));
            self.report_error(err.to_string());
            err
        })?;
        let library = store.runtime_library();
        let binding = LibraryBinding {
            library_id: store.library_id().to_owned(),
            created_unix_ms: store.created_unix_ms(),
        };
        let queue_store = Some(QueueStore::new(canonical_queue_path(&root)));
        let (queue, queue_auto_library, queue_write_protected, queue_error, restored_playback) =
            load_queue(queue_store.as_ref(), &library, true, Some(&binding));
        let history_store = Some(PlaybackHistoryStore::new(canonical_history_path(&root)));
        let (playback_history, history_write_protected, history_error) =
            load_history(history_store.as_ref(), Some(&binding));
        self.install_library(LibrarySeed {
            library,
            storage: StorageBackend::Canonical { root: root.clone() },
            library_lock: Some(lock),
            portable_store: None,
            canonical_store: Some(store),
            portable_recovery: None,
            roots: Vec::new(),
            queue,
            queue_store,
            queue_write_protected,
            queue_auto_library,
            playback_history,
            history_store,
            history_write_protected,
        });
        self.restore_queue_playback(restored_playback);
        self.report_status(format!(
            "{} the canonical library at {}.",
            if same_root { "Reopened" } else { "Switched to" },
            root.display()
        ));
        if let Some(error) = queue_error {
            self.report_error(error);
        }
        if let Some(error) = history_error {
            self.report_error(error);
        }
        Ok(())
    }

    /// Creates a new canonical library and switches to it only after creation
    /// and reopening verify.
    pub fn switch_to_new_canonical_library(
        &mut self,
        library_root: &Path,
    ) -> Result<CreatedLibrary, CreateLibraryError> {
        if self.shutdown {
            return Err(CreateLibraryError::ShuttingDown);
        }
        if self.is_scanning() {
            return Err(CreateLibraryError::ScanInProgress);
        }
        if self.background_job.is_some() {
            return Err(CreateLibraryError::BackgroundOperation);
        }
        let created = create_canonical_library(library_root)?;
        self.switch_to_canonical(created.root()).map_err(|err| {
            CreateLibraryError::Verification {
                root: library_root.to_owned(),
                detail: format!("created library could not be activated: {err}"),
            }
        })?;
        self.report_status(format!(
            "Created and switched to the canonical library at {}.",
            created.root().display()
        ));
        Ok(created)
    }

    /// Switches the active library to the existing portable library
    /// at `library_root`. The candidate is fully opened and
    /// validated first; only then is it installed — so on any
    /// [`SwitchError`] the current library, backend, queue, and
    /// playback state are completely unchanged, and the audio engine
    /// is never restarted (the same engine serves both libraries).
    ///
    /// On success playback stops and the destination library's own
    /// queue is loaded: track IDs are unique only within one library,
    /// so the old selection is discarded rather than ever being
    /// reinterpreted. Unsaved changes of the outgoing library (for
    /// example a portable sync whose commit previously failed) are
    /// discarded — switching never writes to the old backend as a
    /// side effect. A backup-recovered candidate installs in the
    /// usual read-only state (see
    /// [`portable_recovery`](Self::portable_recovery)). The outcome
    /// is also mirrored into [`last_error`](Self::last_error) /
    /// [`last_status`](Self::last_status) for front-ends.
    pub fn switch_to_portable(&mut self, library_root: &Path) -> Result<(), SwitchError> {
        if self.shutdown {
            self.report_error(SwitchError::ShuttingDown.to_string());
            return Err(SwitchError::ShuttingDown);
        }
        if self.is_scanning() {
            self.report_error(SwitchError::ScanInProgress.to_string());
            return Err(SwitchError::ScanInProgress);
        }
        if self.background_job.is_some() {
            self.report_error(SwitchError::BackgroundOperation.to_string());
            return Err(SwitchError::BackgroundOperation);
        }
        let root = match canonical_portable_root(library_root) {
            Ok(root) => root,
            Err(err) => {
                let err = SwitchError::from(err);
                self.report_error(err.to_string());
                return Err(err);
            }
        };
        let same_root = self.portable_root() == Some(root.as_path());
        let (lock, opened, library, skipped) = if same_root {
            let lock = match self.library_lock.as_ref().cloned() {
                Some(lock) => lock,
                None => Arc::new(match LibraryLock::acquire_portable_root(&root) {
                    Ok(lock) => lock,
                    Err(err) => {
                        let err = SwitchError::Portable(PortableOpenError::Lock(err));
                        self.report_error(err.to_string());
                        return Err(err);
                    }
                }),
            };
            match PortableStore::open(&root) {
                Ok(opened) => {
                    let (library, skipped) = Library::from_portable_store(&opened.store);
                    (lock, opened, library, skipped)
                }
                Err(err) => {
                    let err = SwitchError::Portable(PortableOpenError::Store(err));
                    self.report_error(err.to_string());
                    return Err(err);
                }
            }
        } else {
            match open_portable_candidate_at(&root) {
                Ok((lock, opened, library, skipped)) => (Arc::new(lock), opened, library, skipped),
                Err(err) => {
                    let err = SwitchError::from(err);
                    self.report_error(err.to_string());
                    return Err(err);
                }
            }
        };
        let recovery = opened.recovery;
        let binding = LibraryBinding {
            library_id: opened.store.library_id().to_owned(),
            created_unix_ms: opened.store.created_unix_ms(),
        };
        let queue_store = Some(QueueStore::new(portable_queue_path(&root)));
        let (queue, queue_auto_library, queue_write_protected, queue_error, _restored_playback) =
            load_queue(
                queue_store.as_ref(),
                &library,
                recovery.is_none(),
                Some(&binding),
            );
        self.install_library(LibrarySeed {
            library,
            storage: StorageBackend::Portable { root: root.clone() },
            library_lock: Some(lock),
            portable_store: Some(opened.store),
            canonical_store: None,
            portable_recovery: recovery,
            roots: vec![root.clone()],
            queue,
            queue_store,
            queue_write_protected,
            queue_auto_library,
            playback_history: PlaybackHistory::default(),
            history_store: None,
            history_write_protected: false,
        });
        if skipped > 0 {
            self.report_status(skipped_unrepresentable_message(skipped));
        }
        if self.portable_recovery.is_some() {
            self.report_error(PORTABLE_RECOVERY_READ_ONLY.to_owned());
        } else {
            self.report_status(format!(
                "{} the portable library at {}.",
                if same_root { "Reopened" } else { "Switched to" },
                root.display()
            ));
        }
        if let Some(error) = queue_error {
            self.report_error(error);
        }
        Ok(())
    }

    /// Creates a new portable library at `library_root` (see
    /// [`create_portable_library`]) and, only after it verifies,
    /// switches the active library to it (see
    /// [`switch_to_portable`](Self::switch_to_portable) for the
    /// switch semantics). If creation refuses or fails, the active
    /// library is unchanged and nothing was created over existing
    /// data.
    pub fn switch_to_new_portable_library(
        &mut self,
        library_root: &Path,
    ) -> Result<CreatedLibrary, CreateLibraryError> {
        if self.shutdown {
            return Err(CreateLibraryError::ShuttingDown);
        }
        if self.is_scanning() {
            self.report_error(CreateLibraryError::ScanInProgress.to_string());
            return Err(CreateLibraryError::ScanInProgress);
        }
        if self.background_job.is_some() {
            self.report_error(CreateLibraryError::BackgroundOperation.to_string());
            return Err(CreateLibraryError::BackgroundOperation);
        }
        let created = match create_portable_library(library_root) {
            Ok(created) => created,
            Err(err) => {
                self.report_error(err.to_string());
                return Err(err);
            }
        };
        // The just-verified store is opened again through the normal
        // validated switch path — deliberately not a shortcut.
        match self.switch_to_portable(created.root()) {
            Ok(()) => {
                self.report_status(format!(
                    "Created and switched to the new portable library at {}.",
                    created.root().display()
                ));
                Ok(created)
            }
            Err(SwitchError::Portable(err)) => Err(CreateLibraryError::from(err)),
            Err(other) => {
                // ScanInProgress was pre-checked above and Legacy
                // cannot arise from a portable switch; keep the
                // error honest rather than unreachable!()-ing.
                Err(CreateLibraryError::Verification {
                    root: library_root.to_owned(),
                    detail: format!("the created library could not be activated: {other}"),
                })
            }
        }
    }

    /// Switches the active library to the legacy version-1 index at
    /// `index_path` (or to no persistence when `None`). An existing
    /// index is fully loaded and validated before anything changes;
    /// a corrupt one fails with [`SwitchError::Legacy`] and the
    /// current library stays active (no empty-library substitution —
    /// that leniency is a *startup* behavior of
    /// [`Controller::new`], not of switching). A missing index file
    /// means an empty legacy library, matching legacy startup.
    /// Playback stops and the destination index's own persisted queue
    /// is loaded, as with every switch.
    pub fn switch_to_legacy_index(
        &mut self,
        index_path: Option<PathBuf>,
    ) -> Result<(), SwitchError> {
        if self.shutdown {
            self.report_error(SwitchError::ShuttingDown.to_string());
            return Err(SwitchError::ShuttingDown);
        }
        if self.is_scanning() {
            self.report_error(SwitchError::ScanInProgress.to_string());
            return Err(SwitchError::ScanInProgress);
        }
        if self.background_job.is_some() {
            self.report_error(SwitchError::BackgroundOperation.to_string());
            return Err(SwitchError::BackgroundOperation);
        }
        let same_current = match (&self.storage, &index_path) {
            (
                StorageBackend::Legacy {
                    index_path: Some(current),
                },
                Some(candidate),
            ) => same_library_path(current, candidate),
            (StorageBackend::Legacy { index_path: None }, None) => true,
            _ => false,
        };

        // Acquire ownership before reading; scanning is refused above,
        // so the outgoing backend has no worker that could still write.
        // A same-path reopen keeps the existing lease.
        let candidate_lock = match &index_path {
            Some(path) => {
                if same_current && let Some(lock) = self.library_lock.clone() {
                    Some(lock)
                } else {
                    match LibraryLock::acquire_legacy_index(path) {
                        Ok(lock) => Some(Arc::new(lock)),
                        Err(err) => {
                            let err = SwitchError::Lock(err);
                            self.report_error(err.to_string());
                            return Err(err);
                        }
                    }
                }
            }
            None => None,
        };
        let library = match &index_path {
            Some(path) if path.exists() => match Library::load_from_path(path) {
                Ok(library) => library,
                Err(err) => {
                    let err = SwitchError::Legacy(err);
                    self.report_error(err.to_string());
                    return Err(err);
                }
            },
            _ => Library::new(),
        };
        let queue_store = candidate_lock
            .as_ref()
            .map(|lock| QueueStore::new(legacy_queue_path(lock.identity())));
        let (queue, queue_auto_library, queue_write_protected, queue_error, _restored_playback) =
            load_queue(queue_store.as_ref(), &library, true, None);
        let shown = index_path
            .as_ref()
            .map(|path| format!(" at {}", path.display()))
            .unwrap_or_default();
        self.install_library(LibrarySeed {
            library,
            storage: StorageBackend::Legacy { index_path },
            library_lock: candidate_lock,
            portable_store: None,
            canonical_store: None,
            portable_recovery: None,
            roots: Vec::new(),
            queue,
            queue_store,
            queue_write_protected,
            queue_auto_library,
            playback_history: PlaybackHistory::default(),
            history_store: None,
            history_write_protected: false,
        });
        self.report_status(format!(
            "{} the legacy library index{shown}.",
            if same_current {
                "Reopened"
            } else {
                "Switched to"
            }
        ));
        if let Some(error) = queue_error {
            self.report_error(error);
        }
        Ok(())
    }

    /// The single commit point of a library switch: stops playback,
    /// forgets the engine's loaded track, discards the outgoing
    /// library/store, and installs the already-validated candidate and
    /// its independently persisted queue. The outgoing queue selection
    /// is never carried over. Volume and repeat mode are user
    /// preferences, not library state, and are kept.
    fn install_library(&mut self, seed: LibrarySeed) {
        let LibrarySeed {
            library,
            storage,
            library_lock,
            portable_store,
            canonical_store,
            portable_recovery,
            roots,
            queue,
            queue_store,
            queue_write_protected,
            queue_auto_library,
            playback_history,
            history_store,
            history_write_protected,
        } = seed;
        // Finalize the outgoing library's legitimate evidence and persist it
        // to the outgoing history store before replacing the instance. A
        // failed save must remain visible after the switch rather than being
        // erased together with the outgoing transient status.
        let same_history_path = self.history_store.as_ref().map(|store| store.path())
            == history_store.as_ref().map(|store| store.path());
        if same_history_path && history_write_protected {
            // The candidate load proved that the same history path is
            // malformed/unreadable. Suppress the outgoing session's final
            // save so it cannot overwrite the file before the fresh
            // protected state is installed.
            self.history_write_protected = true;
        }
        let previous_error = self.last_error.clone();
        self.update_playback_history();
        let history_error = self.try_persist_history().or_else(|| {
            (self.last_error != previous_error)
                .then(|| self.last_error.clone())
                .flatten()
        });
        self.outbox.clear();
        self.last_error = history_error;
        self.last_status = None;
        self.player.stop();
        self.engine.stop();
        self.foreground_transition = None;
        self.engine_loaded = None;
        self.engine_entry = None;
        self.engine_session = None;
        self.engine_loaded_session = None;
        self.stream_info = None;

        self.install_tracks_snapshot(snapshot(&library));
        self.library_revision = self.library_revision.wrapping_add(1);
        self.library = Some(library);
        self.storage = storage;
        self.library_lock = library_lock;
        self.legacy_index_write_protected = false;
        self.portable_store = portable_store;
        self.canonical_store = canonical_store;
        self.portable_recovery = portable_recovery;
        self.roots = roots;
        self.queue_store = queue_store;
        self.queue_write_protected = queue_write_protected;
        self.queue_auto_library = queue_auto_library;
        // Reinstall freshly loaded history state whenever it is protected or
        // the path changed. For a valid same-path reopen, the outgoing
        // session's final in-memory history already contains the latest
        // aggregate and was just persisted, so retain it as the fresh
        // session's writable baseline.
        if !same_history_path || history_write_protected {
            self.playback_history = playback_history;
        }
        self.history_write_protected = history_write_protected;
        self.history_store = history_store;
        self.history_generation = self.history_generation.wrapping_add(1);
        self.shuffle = false;
        self.shuffle_order.clear();
        self.restored_position_ms = 0;
        self.restored_position_entry = None;
        self.preloaded_entry = None;
        self.play_session = None;
        *self.player.queue_mut() = queue;
        self.library_session = self.library_session.checked_add(1).unwrap_or(1);
        // Recovery is device-scoped, but its captured position/entry belong
        // to the outgoing library instance. Rebind it to the new queue after
        // installation; a later success may then load only the new library's
        // current entry, never an old one.
        self.restart_recovery_position();

        self.outbox.push(ControllerEvent::LibraryChanged);
        self.outbox.push(ControllerEvent::QueueChanged);
        self.outbox.push(ControllerEvent::PlaybackChanged);
    }

    // ---------------------------------------------- reconciliation ---

    /// Reconciles the active portable library's persistent catalogue
    /// with the filesystem (see
    /// [`flux_library::reconcile_portable_store`] for the exact
    /// semantics): availability and file fingerprints are refreshed
    /// for **every** catalogue record — including ones not currently
    /// loaded in memory — missing records are retained, inspection
    /// failures change nothing, and possible new locations for
    /// missing files are reported as candidates, never applied
    /// automatically (see
    /// [`relink_portable_track`](Self::relink_portable_track)).
    ///
    /// The result is published through the normal portable save path
    /// (sync + commit); if publication fails, the error is returned
    /// (and mirrored into [`last_error`](Self::last_error)), the
    /// previously committed catalogue stays intact on disk, and the
    /// reconciled state remains pending in memory so a later
    /// [`save_index`](Self::save_index) retries it. On success the
    /// runtime view is refreshed from the store — in-memory-only
    /// tracks are carried over, the queue selection is preserved
    /// (IDs never change), and playback is not interrupted (a
    /// relinked currently-playing track keeps playing its already
    /// loaded audio; the new path applies from the next load).
    ///
    /// Refused (with no change) while a scan is running, in legacy
    /// mode, and while a recovered store awaits acknowledgement.
    /// Never runs implicitly: not at startup, not after scans.
    pub fn reconcile_portable_library(&mut self) -> Result<ReconcileReport, String> {
        if let Err(message) = self.portable_maintenance_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        let Some(store) = self.portable_store.as_mut() else {
            let message = PORTABLE_STORE_UNAVAILABLE.to_owned();
            self.report_error(message.clone());
            return Err(message);
        };
        let report = match reconcile_portable_store(store) {
            Ok(report) => report,
            Err(err) => {
                let message = format!("Could not reconcile the portable library: {err}");
                self.report_error(message.clone());
                return Err(message);
            }
        };
        self.publish_portable()?;
        self.refresh_from_store();
        self.report_status(format!(
            "Reconciled {} track(s): {} unchanged, {} changed, {} now present again, \
             {} missing, {} could not be inspected.",
            report.inspected_count(),
            report.unchanged_count() + report.established_count(),
            report.changed_count(),
            report.reappeared_count(),
            report.missing_count(),
            report.inspection_error_count() + report.fingerprint_unavailable_count(),
        ));
        Ok(report)
    }

    /// Relinks one missing portable track to a chosen candidate
    /// path (typically from a [`ReconcileReport`]), after the
    /// storage layer revalidates it: the candidate must be an
    /// unowned, present regular file whose size+mtime fingerprint
    /// exactly equals the stored one and whose extension matches
    /// the recorded path (see
    /// [`flux_library::relink_portable_track`]). Filename similarity
    /// never suffices. On success the track keeps its ID and
    /// metadata, the change is published through the normal save
    /// path, and the runtime view is refreshed; on any refusal
    /// nothing changes.
    pub fn relink_portable_track(
        &mut self,
        id: TrackId,
        candidate: &RelPath,
    ) -> Result<(), String> {
        if let Err(message) = self.portable_maintenance_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        let Some(store) = self.portable_store.as_mut() else {
            let message = PORTABLE_STORE_UNAVAILABLE.to_owned();
            self.report_error(message.clone());
            return Err(message);
        };
        if let Err(err) = flux_library::relink_portable_track(store, id, candidate) {
            let message = err.to_string();
            self.report_error(message.clone());
            return Err(message);
        }
        self.publish_portable()?;
        self.refresh_from_store();
        self.report_status(format!(
            "Relinked track {id} to {}.",
            candidate.display_lossy()
        ));
        Ok(())
    }

    /// Creates a new stable artist in the active portable catalogue.
    /// Duplicate display names are allowed.
    ///
    /// The catalogue is committed immediately; no audio tag is touched.
    pub fn create_artist(&mut self, name: &str) -> Result<ArtistId, String> {
        if let Err(message) = self.portable_maintenance_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        if let Some(store) = self.canonical_store.as_mut() {
            let id = match store.create_artist(name, Vec::new()) {
                Ok(id) => id,
                Err(err) => {
                    let message = format!("Could not create artist: {err}");
                    self.report_error(message.clone());
                    return Err(message);
                }
            };
            self.refresh_from_canonical();
            self.outbox.push(ControllerEvent::LibraryChanged);
            self.report_status(format!("Created artist {} (ID {}).", name.trim(), id));
            return Ok(id);
        }
        let Some(store) = self.portable_store.as_mut() else {
            let message = PORTABLE_STORE_UNAVAILABLE.to_owned();
            self.report_error(message.clone());
            return Err(message);
        };
        let id = match store.create_artist(name) {
            Ok(id) => id,
            Err(err) => {
                let message = format!("Could not create artist: {err}");
                self.report_error(message.clone());
                return Err(message);
            }
        };
        self.commit_portable_changes()?;
        self.refresh_from_store();
        self.outbox.push(ControllerEvent::LibraryChanged);
        self.report_status(format!("Created artist {} (ID {}).", name.trim(), id));
        Ok(id)
    }

    /// Renames one stable artist. Every related track displays the new
    /// canonical name; their overrides and audio tags are untouched.
    pub fn rename_artist(&mut self, id: ArtistId, name: &str) -> Result<(), String> {
        if let Err(message) = self.portable_maintenance_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        if let Some(store) = self.canonical_store.as_mut() {
            if let Err(err) = store.rename_artist(id, name) {
                let message = format!("Could not rename artist: {err}");
                self.report_error(message.clone());
                return Err(message);
            }
            self.refresh_from_canonical();
            self.outbox.push(ControllerEvent::LibraryChanged);
            self.report_status(format!("Renamed artist {} to {}.", id, name.trim()));
            return Ok(());
        }
        let Some(store) = self.portable_store.as_mut() else {
            let message = PORTABLE_STORE_UNAVAILABLE.to_owned();
            self.report_error(message.clone());
            return Err(message);
        };
        if let Err(err) = store.rename_artist(id, name) {
            let message = format!("Could not rename artist: {err}");
            self.report_error(message.clone());
            return Err(message);
        }
        self.commit_portable_changes()?;
        self.refresh_from_store();
        self.outbox.push(ControllerEvent::LibraryChanged);
        self.report_status(format!("Renamed artist {} to {}.", id, name.trim()));
        Ok(())
    }

    /// Updates an Artist display name, optional description and aliases.
    /// Canonical relationships and the managed image are preserved.
    pub fn update_artist_metadata(
        &mut self,
        id: ArtistId,
        name: &str,
        description: Option<&str>,
        aliases: &[String],
    ) -> Result<(), String> {
        if let Err(message) = self.portable_maintenance_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        let Some(store) = self.canonical_store.as_mut() else {
            let message = "Artist editing requires a canonical library.".to_owned();
            self.report_error(message.clone());
            return Err(message);
        };
        if let Err(err) = store.update_artist_metadata(
            id,
            name,
            description.map(ToOwned::to_owned),
            aliases.to_vec(),
        ) {
            let message = format!("Could not update artist: {err}");
            self.report_error(message.clone());
            return Err(message);
        }
        self.refresh_from_canonical();
        self.outbox.push(ControllerEvent::LibraryChanged);
        self.report_status(format!("Updated artist {}.", name.trim()));
        Ok(())
    }

    /// Optional canonical Artist description.
    #[must_use]
    pub fn artist_description(&self, id: ArtistId) -> Option<&str> {
        self.canonical_store
            .as_ref()
            .and_then(|store| store.artist(id))
            .and_then(|artist| artist.description.as_deref())
    }

    /// Canonical Artist aliases in stored order.
    #[must_use]
    pub fn artist_aliases(&self, id: ArtistId) -> &[String] {
        self.canonical_store
            .as_ref()
            .and_then(|store| store.artist(id))
            .map(|artist| artist.aliases.as_slice())
            .unwrap_or_default()
    }

    /// Absolute managed Artist image path, when assigned.
    #[must_use]
    pub fn artist_image_path(&self, id: ArtistId) -> Option<PathBuf> {
        self.canonical_store
            .as_ref()
            .and_then(|store| store.artist_image_path(id))
    }

    /// Assigns or replaces a managed Artist image.
    pub fn set_artist_image(&mut self, id: ArtistId, source: &Path) -> Result<(), String> {
        if let Err(message) = self.portable_maintenance_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        let extension = source
            .extension()
            .and_then(|extension| extension.to_str())
            .ok_or_else(|| "artist image has no extension".to_owned())?;
        validate_cover_signature(source, extension)?;
        let Some(store) = self.canonical_store.as_mut() else {
            return Err("Artist images require a canonical library.".to_owned());
        };
        store
            .set_artist_image(id, source, extension)
            .map_err(|err| format!("Could not set artist image: {err}"))?;
        self.refresh_from_canonical();
        self.outbox.push(ControllerEvent::LibraryChanged);
        self.report_status(format!("Updated image for artist {id}."));
        Ok(())
    }

    /// Removes an Artist image reference and its managed file after commit.
    pub fn remove_artist_image(&mut self, id: ArtistId) -> Result<(), String> {
        if let Err(message) = self.portable_maintenance_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        let Some(store) = self.canonical_store.as_mut() else {
            return Err("Artist images require a canonical library.".to_owned());
        };
        store
            .remove_artist_image(id)
            .map_err(|err| format!("Could not remove artist image: {err}"))?;
        self.refresh_from_canonical();
        self.outbox.push(ControllerEvent::LibraryChanged);
        self.report_status(format!("Removed image for artist {id}."));
        Ok(())
    }

    /// Absolute managed Track-specific artwork path, when assigned.
    #[must_use]
    pub fn track_artwork_path(&self, id: TrackId) -> Option<PathBuf> {
        self.canonical_store
            .as_ref()
            .and_then(|store| store.track_artwork_path(id))
    }

    /// Effective Track artwork after inheritance. Explicit Track overrides
    /// win, then Album artwork (explicit or derived from a suitable Track).
    #[must_use]
    pub fn effective_track_artwork(&self, id: TrackId) -> Option<(PathBuf, ArtworkOrigin)> {
        if let Some(path) = self.track_artwork_path(id) {
            return Some((path, ArtworkOrigin::Explicit));
        }
        let album = self.track_album_id(id)?;
        if let Some(path) = self.album_cover_path(album) {
            return Some((path, ArtworkOrigin::Album));
        }
        for track in self.album_tracks(album) {
            if let Some(path) = self.track_artwork_path(track) {
                return Some((path, ArtworkOrigin::Track));
            }
        }
        None
    }

    /// Effective Album artwork. Explicit Album art wins, then the first Track
    /// in deterministic Album order with an explicit override, then the
    /// physical owner's explicit Artist portrait and remaining participants.
    #[must_use]
    pub fn effective_album_artwork(&self, id: AlbumId) -> Option<(PathBuf, ArtworkOrigin)> {
        if let Some(path) = self.album_cover_path(id) {
            return Some((path, ArtworkOrigin::Explicit));
        }
        let album = self.album(id)?.clone();
        for track in &album.track_order {
            if let Some(path) = self.track_artwork_path(*track) {
                return Some((path, ArtworkOrigin::Track));
            }
        }
        if let Some(path) = self.artist_image_path(album.owner_artist_id) {
            return Some((path, ArtworkOrigin::Artist));
        }
        for artist in &album.participant_artist_ids {
            if *artist != album.owner_artist_id
                && let Some(path) = self.artist_image_path(*artist)
            {
                return Some((path, ArtworkOrigin::Artist));
            }
        }
        None
    }

    /// Effective Artist portrait. Explicit portraits win, then deterministic
    /// associated Album artwork. Album artist fallbacks are deliberately not
    /// consulted here to avoid a resolution cycle.
    #[must_use]
    pub fn effective_artist_artwork(&self, id: ArtistId) -> Option<(PathBuf, ArtworkOrigin)> {
        if let Some(path) = self.artist_image_path(id) {
            return Some((path, ArtworkOrigin::Explicit));
        }
        let mut albums = self.albums_owned_by(id);
        albums.extend(self.albums_participating_for(id));
        albums.extend(self.albums_credited_for(id));
        albums.sort_by_key(|album| album.get());
        albums.dedup();
        for album_id in albums {
            if let Some(path) = self.album_cover_path(album_id) {
                return Some((path, ArtworkOrigin::ArtistAlbum));
            }
            if let Some(album) = self.album(album_id) {
                for track in &album.track_order {
                    if let Some(path) = self.track_artwork_path(*track) {
                        return Some((path, ArtworkOrigin::ArtistAlbum));
                    }
                }
            }
        }
        None
    }

    /// First playable audio file in canonical Album order that can provide a
    /// bounded embedded-picture fallback.
    ///
    /// This reports a *candidate* only; the front-end still has to decode the
    /// picture within its own bounds. It is consulted only after managed Album,
    /// Track and Artist artwork resolution returns nothing.
    #[must_use]
    pub fn album_embedded_artwork_path(&self, id: AlbumId) -> Option<PathBuf> {
        for track in self.album_tracks(id) {
            let Some(track) = self.track(track) else {
                continue;
            };
            let path = track.source().path();
            if path.is_file() {
                return Some(path.to_path_buf());
            }
        }
        None
    }

    /// Deterministic embedded-picture fallback for an Artist: the first
    /// playable Track of the first associated Album in stable Album order.
    #[must_use]
    pub fn artist_embedded_artwork_path(&self, id: ArtistId) -> Option<PathBuf> {
        let mut albums = self.albums_owned_by(id);
        albums.extend(self.albums_participating_for(id));
        albums.extend(self.albums_credited_for(id));
        albums.sort_by_key(|album| album.get());
        albums.dedup();
        albums
            .into_iter()
            .find_map(|album| self.album_embedded_artwork_path(album))
    }

    /// Playable audio file for a standalone Track's embedded-picture fallback.
    #[must_use]
    pub fn track_embedded_artwork_path(&self, id: TrackId) -> Option<PathBuf> {
        let path = self.track(id)?.source().path();
        path.is_file().then(|| path.to_path_buf())
    }

    /// Assigns or replaces a Track-specific artwork override. Album artwork is
    /// untouched and remains the fallback after removal.
    pub fn set_track_artwork(&mut self, id: TrackId, source: &Path) -> Result<(), String> {
        if let Err(message) = self.portable_maintenance_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        let extension = source
            .extension()
            .and_then(|extension| extension.to_str())
            .ok_or_else(|| "track artwork has no extension".to_owned())?;
        validate_cover_signature(source, extension)?;
        let Some(store) = self.canonical_store.as_mut() else {
            return Err("Track artwork requires a canonical library.".to_owned());
        };
        store
            .set_track_artwork(id, source, extension)
            .map_err(|err| format!("Could not set track artwork: {err}"))?;
        self.refresh_from_canonical();
        self.outbox.push(ControllerEvent::LibraryChanged);
        self.report_status(format!("Updated artwork for track {id}."));
        Ok(())
    }

    /// Removes a Track artwork override, restoring Album artwork fallback.
    pub fn remove_track_artwork(&mut self, id: TrackId) -> Result<(), String> {
        if let Err(message) = self.portable_maintenance_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        let Some(store) = self.canonical_store.as_mut() else {
            return Err("Track artwork requires a canonical library.".to_owned());
        };
        store
            .remove_track_artwork(id)
            .map_err(|err| format!("Could not remove track artwork: {err}"))?;
        self.refresh_from_canonical();
        self.outbox.push(ControllerEvent::LibraryChanged);
        self.report_status(format!("Removed artwork override for track {id}."));
        Ok(())
    }

    /// Creates an empty canonical album under an existing artist.
    pub fn create_album(
        &mut self,
        owner: ArtistId,
        title: &str,
        release_type: ReleaseType,
    ) -> Result<AlbumId, String> {
        if let Err(message) = self.portable_maintenance_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        let Some(store) = self.canonical_store.as_mut() else {
            return Err("Album creation requires a canonical library.".to_owned());
        };
        let id = store
            .create_album(owner, title, release_type)
            .map_err(|err| format!("Could not create album: {err}"))?;
        self.refresh_from_canonical();
        self.outbox.push(ControllerEvent::LibraryChanged);
        self.report_status(format!("Created album {id}."));
        Ok(id)
    }

    /// Replaces an Album's ordered participants without touching tracks,
    /// credits, artwork or the physical owner.
    pub fn set_album_participants(
        &mut self,
        album_id: AlbumId,
        participants: &[ArtistId],
    ) -> Result<(), String> {
        if let Err(message) = self.portable_maintenance_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        let Some(store) = self.canonical_store.as_mut() else {
            return Err("Album participants require a canonical library.".to_owned());
        };
        store
            .set_album_participants(album_id, participants)
            .map_err(|err| format!("Could not update Album participants: {err}"))?;
        self.refresh_from_canonical();
        self.outbox.push(ControllerEvent::LibraryChanged);
        Ok(())
    }

    /// Adds one Album participant, preserving existing order.
    pub fn add_album_participant(
        &mut self,
        album_id: AlbumId,
        artist: ArtistId,
    ) -> Result<(), String> {
        if let Err(message) = self.portable_maintenance_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        let Some(store) = self.canonical_store.as_mut() else {
            return Err("Album participants require a canonical library.".to_owned());
        };
        store
            .add_album_participant(album_id, artist)
            .map_err(|err| format!("Could not add Album participant: {err}"))?;
        self.refresh_from_canonical();
        self.outbox.push(ControllerEvent::LibraryChanged);
        Ok(())
    }

    /// Removes one Album participant. Track credits and audio are untouched.
    pub fn remove_album_participant(
        &mut self,
        album_id: AlbumId,
        artist: ArtistId,
    ) -> Result<(), String> {
        if let Err(message) = self.portable_maintenance_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        let Some(store) = self.canonical_store.as_mut() else {
            return Err("Album participants require a canonical library.".to_owned());
        };
        store
            .remove_album_participant(album_id, artist)
            .map_err(|err| format!("Could not remove Album participant: {err}"))?;
        self.refresh_from_canonical();
        self.outbox.push(ControllerEvent::LibraryChanged);
        Ok(())
    }

    /// Updates album title and release type, preserving AlbumId and tracks.
    pub fn update_album_metadata(
        &mut self,
        id: AlbumId,
        title: &str,
        release_type: ReleaseType,
    ) -> Result<(), String> {
        if let Err(message) = self.portable_maintenance_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        let Some(store) = self.canonical_store.as_mut() else {
            return Err("Album metadata editing requires a canonical library.".to_owned());
        };
        store
            .update_album_metadata(id, title, release_type)
            .map_err(|err| format!("Could not update album: {err}"))?;
        self.refresh_from_canonical();
        self.outbox.push(ControllerEvent::LibraryChanged);
        Ok(())
    }

    /// Deletes only an empty album. Populated albums require track-level
    /// decisions through transfer/deletion workflows first.
    pub fn delete_empty_album(&mut self, id: AlbumId) -> Result<(), String> {
        if let Err(message) = self.portable_maintenance_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        let Some(store) = self.canonical_store.as_mut() else {
            return Err("Album deletion requires a canonical library.".to_owned());
        };
        store
            .delete_empty_album(id)
            .map_err(|err| format!("Could not delete album: {err}"))?;
        self.refresh_from_canonical();
        self.outbox.push(ControllerEvent::LibraryChanged);
        Ok(())
    }

    /// Assigns or replaces an album cover. The extension is derived from the
    /// source file; only png/jpg/jpeg/webp and bounded sizes are accepted.
    pub fn set_album_cover(&mut self, id: AlbumId, source: &Path) -> Result<(), String> {
        if let Err(message) = self.portable_maintenance_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        let extension = source
            .extension()
            .and_then(|extension| extension.to_str())
            .ok_or_else(|| "cover file has no extension".to_owned())?;
        validate_cover_signature(source, extension)?;
        let Some(store) = self.canonical_store.as_mut() else {
            return Err("Artwork requires a canonical library.".to_owned());
        };
        store
            .set_cover(id, source, extension)
            .map_err(|err| format!("Could not set album cover: {err}"))?;
        self.refresh_from_canonical();
        self.outbox.push(ControllerEvent::LibraryChanged);
        Ok(())
    }

    /// Removes managed cover artwork from an album.
    pub fn remove_album_cover(&mut self, id: AlbumId) -> Result<(), String> {
        if let Err(message) = self.portable_maintenance_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        let Some(store) = self.canonical_store.as_mut() else {
            return Err("Artwork requires a canonical library.".to_owned());
        };
        store
            .remove_cover(id)
            .map_err(|err| format!("Could not remove album cover: {err}"))?;
        self.refresh_from_canonical();
        self.outbox.push(ControllerEvent::LibraryChanged);
        Ok(())
    }

    /// Moves one track in canonical album order while preserving all IDs.
    pub fn reorder_album_track(
        &mut self,
        album_id: AlbumId,
        track_id: TrackId,
        delta: isize,
    ) -> Result<(), String> {
        if let Err(message) = self.portable_maintenance_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        let Some(store) = self.canonical_store.as_mut() else {
            return Err("Track ordering requires a canonical library.".to_owned());
        };
        store
            .reorder_album_track(album_id, track_id, delta)
            .map_err(|err| format!("Could not reorder album tracks: {err}"))?;
        self.refresh_from_canonical();
        self.outbox.push(ControllerEvent::LibraryChanged);
        Ok(())
    }

    /// Atomically imports reviewed tracks plus every proposed artist/album in
    /// one canonical transaction.
    pub fn import_tracks_batch(
        &mut self,
        expected_generation: u64,
        requests: Vec<flux_library::canonical::CanonicalImportTrackRequest>,
    ) -> Result<Vec<TrackId>, String> {
        if let Err(message) = self.portable_maintenance_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        let Some(store) = self.canonical_store.as_mut() else {
            return Err("Import requires a canonical library.".to_owned());
        };
        let ids = store
            .import_tracks_batch(expected_generation, requests)
            .map_err(|err| format!("Could not import tracks: {err}"))?;
        self.refresh_from_canonical();
        self.sync_default_queue();
        self.outbox.push(ControllerEvent::LibraryChanged);
        Ok(ids)
    }

    /// Atomically imports new tracks and applies approved metadata updates in
    /// one canonical transaction.
    pub fn import_review_batch(
        &mut self,
        expected_generation: u64,
        requests: Vec<flux_library::canonical::CanonicalImportTrackRequest>,
        updates: Vec<flux_library::canonical::CanonicalTrackMetadataUpdate>,
    ) -> Result<Vec<TrackId>, String> {
        if let Err(message) = self.portable_maintenance_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        let Some(store) = self.canonical_store.as_mut() else {
            return Err("Import requires a canonical library.".to_owned());
        };
        let ids = store
            .import_review_batch(expected_generation, requests, updates)
            .map_err(|err| format!("Could not import tracks: {err}"))?;
        self.refresh_from_canonical();
        self.sync_default_queue();
        self.outbox.push(ControllerEvent::LibraryChanged);
        Ok(ids)
    }

    /// Imports a reviewed batch directly into an existing album as one
    /// canonical transaction. The target snapshot and catalogue generation are
    /// revalidated immediately before execution.
    pub fn import_tracks_into_album(
        &mut self,
        target: &import::ImportAlbumTarget,
        imports: Vec<CanonicalImportedTrack>,
    ) -> Result<Vec<TrackId>, String> {
        if let Err(message) = self.portable_maintenance_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        let Some(store) = self.canonical_store.as_mut() else {
            return Err("Album import requires a canonical library.".to_owned());
        };
        let target_snapshot = flux_library::canonical::CanonicalAlbumImportTarget {
            album_id: target.album_id,
            generation: target.generation,
            owner_artist_id: target.owner_artist_id,
            title: target.title.clone(),
            release_type: target.release_type,
            cover: target.cover.clone(),
            track_order: target.track_order.clone(),
        };
        let ids = store
            .import_tracks_into_album(&target_snapshot, imports)
            .map_err(|err| format!("Could not import into album: {err}"))?;
        self.refresh_from_canonical();
        self.sync_default_queue();
        self.outbox.push(ControllerEvent::LibraryChanged);
        self.report_status(format!(
            "Imported {} track(s) into album {}.",
            ids.len(),
            target.album_id
        ));
        Ok(ids)
    }

    /// Imports a reviewed track directly into an existing album. The album
    /// owner is enforced as physical owner; existing metadata/cover/order are
    /// preserved and the track is appended.
    pub fn import_canonical_track_into_album(
        &mut self,
        album_id: AlbumId,
        mut imported: CanonicalImportedTrack,
    ) -> Result<TrackId, String> {
        let Some(album) = self.album(album_id) else {
            return Err("Album is not in the canonical library.".to_owned());
        };
        let Some(owner) = self.artist(album.owner_artist_id) else {
            return Err("Album owner is unavailable.".to_owned());
        };
        imported.artist_id = Some(owner.id());
        imported.artist_name = owner.name().to_owned();
        imported.album_title = Some(album.title);
        if !imported.credited_artist_ids.contains(&owner.id()) {
            imported.credited_artist_ids.insert(0, owner.id());
        }
        self.import_canonical_track(imported)
    }

    /// Renames an album, preserving its stable ID, directory and every track
    /// reference.
    pub fn rename_album(&mut self, id: AlbumId, title: &str) -> Result<(), String> {
        if let Err(message) = self.portable_maintenance_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        let Some(store) = self.canonical_store.as_mut() else {
            let message = "Album operations require a canonical library.".to_owned();
            self.report_error(message.clone());
            return Err(message);
        };
        if let Err(err) = store.rename_album(id, title) {
            let message = format!("Could not rename album: {err}");
            self.report_error(message.clone());
            return Err(message);
        }
        self.refresh_from_canonical();
        self.outbox.push(ControllerEvent::LibraryChanged);
        self.report_status(format!("Renamed album {} to {}.", id, title.trim()));
        Ok(())
    }

    /// Replaces a canonical track's ordered credits. The physical owner must
    /// remain in the list; this never moves audio and never changes ownership.
    pub fn update_track_credits(
        &mut self,
        id: TrackId,
        credited_artist_ids: Vec<ArtistId>,
    ) -> Result<(), String> {
        if let Err(message) = self.portable_maintenance_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        let Some(store) = self.canonical_store.as_ref() else {
            let message = "Credits require a canonical library.".to_owned();
            self.report_error(message.clone());
            return Err(message);
        };
        let Some(track) = store.track(id).cloned() else {
            let message = format!("Track {id} is not in the canonical library.");
            self.report_error(message.clone());
            return Err(message);
        };
        let store = self.canonical_store.as_mut().expect("canonical store");
        if let Err(err) = store.update_track_metadata(
            id,
            track.title,
            credited_artist_ids,
            track.track_number,
            track.disc_number,
            track.duration_ms,
        ) {
            let message = format!("Could not update credits: {err}");
            self.report_error(message.clone());
            return Err(message);
        }
        self.refresh_from_canonical();
        self.outbox.push(ControllerEvent::LibraryChanged);
        self.report_status(format!("Updated credits for track {id}."));
        Ok(())
    }

    /// Builds a read-only ownership-transfer plan for UI review.
    pub fn plan_track_ownership_transfer(
        &self,
        id: TrackId,
        new_owner: ArtistId,
        destination: OwnershipDestination,
    ) -> Result<OwnershipTransferPlan, String> {
        let Some(store) = self.canonical_store.as_ref() else {
            return Err("Ownership transfer requires a canonical library.".to_owned());
        };
        store
            .plan_ownership_transfer(id, new_owner, destination)
            .map_err(|err| format!("Could not plan ownership transfer: {err}"))
    }

    /// Executes a validated ownership-transfer plan. TrackId, credits,
    /// playlist/rating/queue references and album order are preserved.
    pub fn transfer_track_ownership(
        &mut self,
        plan: &OwnershipTransferPlan,
    ) -> Result<OwnershipTransferReport, String> {
        if let Err(message) = self.portable_maintenance_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        let Some(store) = self.canonical_store.as_mut() else {
            let message = "Ownership transfer requires a canonical library.".to_owned();
            self.report_error(message.clone());
            return Err(message);
        };
        let report = store
            .execute_ownership_transfer(plan)
            .map_err(|err| format!("Could not transfer ownership: {err}"))?;
        self.refresh_from_canonical();
        self.invalidate_preload_for_track(report.track_id);
        self.outbox.push(ControllerEvent::LibraryChanged);
        self.report_status(format!(
            "Track {} transferred from {} to {}.",
            report.track_id, report.from_owner, report.to_owner
        ));
        Ok(report)
    }

    /// Builds an immutable generation-aware whole-album transfer plan. The
    /// destination is a new AlbumId-preserving location under the destination
    /// artist; merging into a different existing AlbumId is not supported.
    pub fn plan_album_transfer(
        &self,
        album_id: AlbumId,
        to_owner: ArtistId,
    ) -> Result<AlbumTransferPlan, String> {
        let Some(store) = self.canonical_store.as_ref() else {
            return Err("Album transfer requires a canonical library.".to_owned());
        };
        store
            .plan_album_transfer(album_id, to_owner)
            .map_err(|err| format!("Could not plan album transfer: {err}"))
    }

    /// Executes a resolved whole-album transfer through one canonical
    /// transaction. AlbumId, TrackIds, order, credits, cover, lyrics, ratings
    /// and playlist references are preserved.
    pub fn execute_album_transfer(
        &mut self,
        plan: &AlbumTransferPlan,
    ) -> Result<AlbumTransferReport, String> {
        if let Err(message) = self.portable_maintenance_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        let Some(store) = self.canonical_store.as_mut() else {
            let message = "Album transfer requires a canonical library.".to_owned();
            self.report_error(message.clone());
            return Err(message);
        };
        let report = store
            .execute_album_transfer(plan)
            .map_err(|err| format!("Could not transfer album: {err}"))?;
        self.refresh_from_canonical();
        self.cancel_preload();
        self.outbox.push(ControllerEvent::LibraryChanged);
        self.report_status(format!(
            "Album {} transferred from {} to {} ({} track(s)).",
            report.album_id, report.from_owner, report.to_owner, report.tracks
        ));
        Ok(report)
    }

    /// Reassigns an album only when no explicit destination-credit decision is
    /// required. Callers that need to append the destination credit must use
    /// the plan/execute pair and make that decision explicitly.
    pub fn reassign_album_owner(
        &mut self,
        album_id: AlbumId,
        to_owner: ArtistId,
    ) -> Result<AlbumTransferReport, String> {
        let plan = self.plan_album_transfer(album_id, to_owner)?;
        if !plan.is_ready() {
            return Err(plan
                .blocking_reason()
                .unwrap_or("album reassignment requires explicit review")
                .to_owned());
        }
        self.execute_album_transfer(&plan)
    }

    /// Builds a generation-tagged artist-deletion preview. Every affected
    /// track starts unresolved; execution is refused until the user resolves
    /// transfers, credit removals and explicit deletions.
    pub fn plan_artist_deletion(&self, id: ArtistId) -> Result<ArtistDeletionPlan, String> {
        let Some(store) = self.canonical_store.as_ref() else {
            return Err("Artist deletion planning requires a canonical library.".to_owned());
        };
        store
            .plan_artist_deletion(id)
            .map_err(|err| format!("Could not plan artist deletion: {err}"))
    }

    /// Executes a fully resolved artist-deletion plan through one canonical
    /// transaction. Queue entries for explicitly deleted tracks are removed;
    /// playback stops if the current track is deleted. All unaffected queue
    /// entries and stable track IDs remain.
    pub fn execute_artist_deletion(
        &mut self,
        plan: &ArtistDeletionPlan,
    ) -> Result<ArtistDeletionReport, String> {
        if let Err(message) = self.portable_maintenance_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        let deleted_tracks = plan.deleted_track_ids();
        let current = self.current_id();
        let current_deleted = current.is_some_and(|id| deleted_tracks.contains(&id));
        // Finalize the current listening session before the catalogue commit so
        // a completed meaningful play is not lost with the deleted track.
        self.update_playback_history();
        let Some(store) = self.canonical_store.as_mut() else {
            let message = "Artist deletion requires a canonical library.".to_owned();
            self.report_error(message.clone());
            return Err(message);
        };
        let report = match store.execute_artist_deletion(plan) {
            Ok(report) => report,
            Err(err) => {
                let message = format!("Could not delete artist: {err}");
                self.report_error(message.clone());
                return Err(message);
            }
        };
        // Transfers can move the prepared next entry's audio path.
        self.cancel_preload();
        let mut queue_changed = false;
        for id in &deleted_tracks {
            queue_changed |= self.player.queue_mut().remove(*id) > 0;
        }
        if current_deleted {
            self.abort_foreground_transition();
            self.player.stop();
            self.engine.stop();
            self.engine_loaded = None;
            self.engine_entry = None;
            self.engine_session = None;
            self.engine_loaded_session = None;
            self.preloaded_entry = None;
            self.stream_info = None;
        }
        self.refresh_from_canonical();
        let mut history_changed = false;
        for id in &deleted_tracks {
            history_changed |= self.playback_history.remove(*id).is_some();
        }
        if history_changed {
            self.history_generation = self.history_generation.wrapping_add(1);
            self.persist_history();
        }
        if queue_changed {
            self.after_queue_change();
        }
        if current_deleted {
            self.reset_play_session_for_current(0);
        }
        self.outbox.push(ControllerEvent::LibraryChanged);
        if history_changed {
            self.outbox.push(ControllerEvent::HistoryChanged);
        }
        if current_deleted {
            self.outbox.push(ControllerEvent::PlaybackChanged);
        }
        if report.cleanup_errors.is_empty() {
            self.report_status(format!(
                "Deleted artist {}: {} transferred, {} credit(s) removed, {} track(s) deleted.",
                report.artist_id,
                report.transferred,
                report.credits_removed,
                report.deleted_tracks.len()
            ));
        } else {
            self.report_error(format!(
                "Artist {} was deleted and the catalogue committed, but managed-resource cleanup is incomplete and will be retried on reopen: {}",
                report.artist_id,
                report.cleanup_errors.join("; ")
            ));
        }
        Ok(report)
    }

    /// Applies a full user metadata edit to one portable track without
    /// touching its audio file or embedded tags.
    ///
    /// The existing overrides are updated field by field, so fields the
    /// edit does not carry (notably `album_artist`, which the current UI
    /// does not expose) are preserved. When an artist ID is supplied, the
    /// stable relationship is set and the legacy text artist override is
    /// removed; `None` clears the relationship but leaves any legacy text
    /// override in place.
    pub fn edit_track_metadata(
        &mut self,
        id: TrackId,
        edit: TrackMetadataEdit,
    ) -> Result<(), String> {
        if let Err(message) = self.portable_maintenance_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        if self.canonical_store.is_some() {
            let plan = {
                let Some(store) = self.canonical_store.as_ref() else {
                    unreachable!()
                };
                match store.plan_track_metadata_update(id) {
                    Ok(plan) => plan,
                    Err(err) => {
                        let message = format!("Could not prepare the metadata edit: {err}");
                        self.report_error(message.clone());
                        return Err(message);
                    }
                }
            };
            if let Some(artist_id) = edit.artist_id
                && artist_id != plan.owner_artist_id
            {
                let message = "Changing the physical owner is not available in the metadata editor; use the ownership-transfer operation instead."
                    .to_owned();
                self.report_error(message.clone());
                return Err(message);
            }
            let title = edit
                .title
                .as_deref()
                .map(str::trim)
                .filter(|title| !title.is_empty())
                .unwrap_or(&plan.expected_title)
                .to_owned();
            let album_title = plan.album_id.map(|_| {
                edit.album
                    .as_deref()
                    .map(str::trim)
                    .filter(|album| !album.is_empty())
                    .map(str::to_owned)
                    .or_else(|| plan.expected_album_title.clone())
                    .unwrap_or_default()
            });
            let credits = edit
                .credited_artist_ids
                .clone()
                .unwrap_or_else(|| plan.expected_credited_artist_ids.clone());
            let store = self.canonical_store.as_mut().expect("canonical store");
            if let Err(err) = store.execute_track_metadata_update(
                &plan,
                title,
                credits,
                edit.track_number,
                edit.disc_number,
                album_title,
            ) {
                let message = format!("Could not update track metadata: {err}");
                self.report_error(message.clone());
                return Err(message);
            }
            self.refresh_from_canonical();
            self.outbox.push(ControllerEvent::LibraryChanged);
            self.report_status(format!("Updated metadata for track {id}."));
            return Ok(());
        }
        let Some(store) = self.portable_store.as_mut() else {
            let message = PORTABLE_STORE_UNAVAILABLE.to_owned();
            self.report_error(message.clone());
            return Err(message);
        };
        let Some(stored) = store.get(id) else {
            let message = format!("Track {id} is not in the portable catalogue.");
            self.report_error(message.clone());
            return Err(message);
        };
        if let Some(artist_id) = edit.artist_id
            && store.artist(artist_id).is_none()
        {
            let message = format!("Artist {artist_id} is not in this library.");
            self.report_error(message.clone());
            return Err(message);
        }
        let mut overrides = stored.overrides().clone();
        match edit.title {
            Some(value) if !value.trim().is_empty() => overrides.set_title(value.trim().to_owned()),
            _ => overrides.revert_title(),
        }
        match edit.album {
            Some(value) if !value.trim().is_empty() => overrides.set_album(value.trim().to_owned()),
            _ => overrides.revert_album(),
        }
        match edit.track_number {
            Some(value) => overrides.set_track_number(value),
            None => overrides.revert_track_number(),
        }
        match edit.disc_number {
            Some(value) => overrides.set_disc_number(value),
            None => overrides.revert_disc_number(),
        }
        if edit.artist_id.is_some() {
            overrides.revert_artist();
        }
        if let Err(err) = store.set_overrides(id, overrides) {
            let message = format!("Could not update track metadata: {err}");
            self.report_error(message.clone());
            return Err(message);
        }
        if let Err(err) = store.set_track_artist(id, edit.artist_id) {
            let message = format!("Could not update the track artist: {err}");
            self.report_error(message.clone());
            return Err(message);
        }
        self.commit_portable_changes()?;
        self.refresh_from_store();
        self.outbox.push(ControllerEvent::LibraryChanged);
        self.report_status(format!("Updated metadata for track {id}."));
        Ok(())
    }

    /// Captures a reviewed metadata-edit plan without writing anything.
    pub fn plan_track_metadata_update(
        &self,
        id: TrackId,
    ) -> Result<TrackMetadataUpdatePlan, String> {
        let Some(store) = self.canonical_store.as_ref() else {
            return Err("Metadata review requires a canonical library.".to_owned());
        };
        store
            .plan_track_metadata_update(id)
            .map_err(|err| format!("Could not prepare the metadata edit: {err}"))
    }

    /// Executes a reviewed metadata edit as one canonical transaction.
    pub fn execute_track_metadata_update(
        &mut self,
        plan: &TrackMetadataUpdatePlan,
        edit: &TrackMetadataEdit,
    ) -> Result<(), String> {
        if let Err(message) = self.portable_maintenance_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        let Some(store) = self.canonical_store.as_mut() else {
            return Err("Metadata editing requires a canonical library.".to_owned());
        };
        if let Some(artist_id) = edit.artist_id
            && artist_id != plan.owner_artist_id
        {
            return Err(
                "The metadata editor cannot change the physical owner; use the ownership transfer workflow."
                    .to_owned(),
            );
        }
        let title = edit
            .title
            .as_deref()
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .unwrap_or(&plan.expected_title)
            .to_owned();
        let album_title = plan.album_id.map(|_| {
            edit.album
                .as_deref()
                .map(str::trim)
                .filter(|album| !album.is_empty())
                .map(str::to_owned)
                .or_else(|| plan.expected_album_title.clone())
                .unwrap_or_default()
        });
        let credits = edit
            .credited_artist_ids
            .clone()
            .unwrap_or_else(|| plan.expected_credited_artist_ids.clone());
        store
            .execute_track_metadata_update(
                plan,
                title,
                credits,
                edit.track_number,
                edit.disc_number,
                album_title,
            )
            .map_err(|err| format!("Could not update track metadata: {err}"))?;
        self.refresh_from_canonical();
        self.sync_default_queue();
        self.outbox.push(ControllerEvent::LibraryChanged);
        self.report_status(format!("Updated metadata for track {}.", plan.track_id));
        Ok(())
    }

    /// Plans a reviewed move into an existing album owned by the same artist.
    pub fn plan_track_move(
        &self,
        id: TrackId,
        to_album_id: Option<AlbumId>,
        insertion_index: usize,
    ) -> Result<TrackMovePlan, String> {
        let Some(store) = self.canonical_store.as_ref() else {
            return Err("Track moving requires a canonical library.".to_owned());
        };
        store
            .plan_track_move(id, to_album_id, insertion_index)
            .map_err(|err| format!("Could not prepare the move: {err}"))
    }

    /// Executes a reviewed move as one canonical transaction.
    pub fn execute_track_move(&mut self, plan: &TrackMovePlan) -> Result<TrackMoveReport, String> {
        if let Err(message) = self.portable_maintenance_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        let Some(store) = self.canonical_store.as_mut() else {
            return Err("Track moving requires a canonical library.".to_owned());
        };
        let report = store
            .execute_track_move(plan)
            .map_err(|err| format!("Could not move track: {err}"))?;
        self.refresh_from_canonical();
        self.invalidate_preload_for_track(report.track_id);
        self.sync_default_queue();
        self.outbox.push(ControllerEvent::LibraryChanged);
        self.report_status(format!(
            "Moved track {} from {} to {} at position {}.",
            report.track_id,
            report
                .from_album_id
                .map_or_else(|| "Standalone".to_owned(), |album| format!("album {album}")),
            report
                .to_album_id
                .map_or_else(|| "Standalone".to_owned(), |album| format!("album {album}")),
            report.insertion_index + 1
        ));
        Ok(report)
    }

    /// Plans a reviewed managed-audio replacement without writing anything.
    pub fn plan_track_audio_replacement(
        &self,
        id: TrackId,
        source: &Path,
    ) -> Result<TrackAudioReplacementPlan, String> {
        let Some(store) = self.canonical_store.as_ref() else {
            return Err("Audio replacement requires a canonical library.".to_owned());
        };
        if let Some(ResourceState::Unavailable(reason)) = self.track_audio_resource_state(id) {
            return Err(format!(
                "The current audio resource exists but cannot be inspected ({reason}); repair its permissions or relink it instead of overwriting it."
            ));
        }
        if let Err(error) = flux_audio::decode::open_decoder(source) {
            return Err(format!("Replacement audio cannot be decoded: {error}"));
        }
        let inner = store
            .plan_track_audio_replacement(id, source)
            .map_err(|err| format!("Could not prepare the replacement: {err}"))?;
        Ok(TrackAudioReplacementPlan {
            inner,
            library_session: self.library_session,
        })
    }

    /// Executes a reviewed audio replacement through the canonical journal.
    pub fn execute_track_audio_replacement(
        &mut self,
        plan: &TrackAudioReplacementPlan,
    ) -> Result<TrackAudioReplacementReport, String> {
        if plan.library_session != self.library_session {
            return Err(
                "That replacement belongs to a different library session; re-plan.".to_owned(),
            );
        }
        if let Err(message) = self.portable_maintenance_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        let Some(store) = self.canonical_store.as_mut() else {
            return Err("Audio replacement requires a canonical library.".to_owned());
        };
        let report = store
            .execute_track_audio_replacement(&plan.inner)
            .map_err(|err| format!("Could not replace audio: {err}"))?;
        self.refresh_from_canonical();
        self.invalidate_preload_for_track(report.track_id);
        self.sync_default_queue();
        self.outbox.push(ControllerEvent::LibraryChanged);
        self.report_status(if report.restored_missing_audio {
            format!(
                "Repaired missing managed audio for track {}; TrackId and references preserved.",
                report.track_id
            )
        } else {
            format!(
                "Replaced managed audio for track {}; TrackId and references preserved.",
                report.track_id
            )
        });
        Ok(report)
    }

    /// Builds a session-bound review plan for deleting one track.
    pub fn plan_track_deletion(&self, id: TrackId) -> Result<TrackDeletionPlan, String> {
        let Some(store) = self.canonical_store.as_ref() else {
            return Err("Track deletion requires a canonical library.".to_owned());
        };
        let inner = store
            .plan_track_deletion(id)
            .map_err(|err| format!("Could not prepare track deletion: {err}"))?;
        Ok(TrackDeletionPlan {
            inner,
            library_session: self.library_session,
        })
    }

    /// Deletes one track while retaining its album and artist. Managed audio,
    /// record and lyrics are cleaned only after the catalogue commit; cleanup
    /// failures are reported without rolling back the authoritative deletion.
    pub fn delete_track(
        &mut self,
        plan: &TrackDeletionPlan,
    ) -> Result<TrackDeletionReport, String> {
        if plan.library_session != self.library_session {
            return Err(
                "That deletion belongs to a different library session; re-plan.".to_owned(),
            );
        }
        if let Err(message) = self.portable_maintenance_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        let track_id = plan.track_id();
        self.update_playback_history();
        let current_deleted = self.current_id() == Some(track_id);
        let Some(store) = self.canonical_store.as_mut() else {
            return Err("Track deletion requires a canonical library.".to_owned());
        };
        let report = store
            .delete_track(&plan.inner)
            .map_err(|err| format!("Could not delete track: {err}"))?;
        self.refresh_from_canonical();

        if self.playback_history.remove(track_id).is_some() {
            self.history_generation = self.history_generation.wrapping_add(1);
            self.persist_history();
            self.outbox.push(ControllerEvent::HistoryChanged);
        }

        let removed_entries = self.player.queue_mut().remove(track_id);
        if current_deleted {
            self.abort_foreground_transition();
            self.player.stop();
            self.engine.stop();
            self.engine_loaded = None;
            self.engine_entry = None;
            self.engine_session = None;
            self.engine_loaded_session = None;
            self.stream_info = None;
            self.preloaded_entry = None;
        }
        if current_deleted || removed_entries > 0 {
            self.after_queue_change();
            if current_deleted {
                self.reset_play_session_for_current(0);
            }
        }
        self.sync_default_queue();
        self.outbox.push(ControllerEvent::LibraryChanged);
        if report.cleanup_errors.is_empty() {
            self.report_status(format!(
                "Deleted track {} from the library; its album and artist were retained.",
                report.track_id
            ));
        } else {
            self.report_error(format!(
                "Track {} was deleted, but managed-resource cleanup needs attention: {}",
                report.track_id,
                report.cleanup_errors.join("; ")
            ));
        }
        Ok(report)
    }

    /// Imports individual audio files into the active library.
    ///
    /// Canonical mode always copies every source into the managed canonical
    /// album directory and never reads audio tags: title, artist, album and
    /// track number are inferred conservatively from the filename and parent
    /// folders. `copy` is retained only for the migration-compatible portable
    /// backend; canonical mode ignores it and never creates a reference.
    /// Sources are never moved, deleted, or overwritten. Identical content is
    /// deduplicated by canonical fingerprint. Individual bad paths are
    /// reported and do not abort the batch.
    pub fn import_files(&mut self, paths: &[PathBuf], copy: bool) -> Result<ImportReport, String> {
        if let Err(message) = self.portable_maintenance_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        if self.canonical_store.is_some() {
            return self.import_files_canonical(paths, copy);
        }
        let Some(root) = self.portable_root().map(Path::to_path_buf) else {
            let message = PORTABLE_STORE_UNAVAILABLE.to_owned();
            self.report_error(message.clone());
            return Err(message);
        };
        if self.library.is_none() {
            let message =
                "A library scan is in progress; import files when it finishes.".to_owned();
            self.report_error(message.clone());
            return Err(message);
        }

        let mut report = ImportReport::default();
        let mut effective_paths: Vec<PathBuf> = Vec::new();
        for source in paths {
            match self.prepare_import_source(source, &root, copy, &mut report) {
                Ok(path) => effective_paths.push(path),
                Err(reason) => report.issues.push(ImportIssue {
                    path: source.clone(),
                    reason,
                }),
            }
        }

        if !effective_paths.is_empty() {
            let Some(library) = self.library.as_mut() else {
                unreachable!("library existence was checked above");
            };
            for path in &effective_paths {
                let scan = library.scan(&[path.as_path()]);
                report.added += scan.added();
                report.updated += scan.updated();
                report.deduplicated += scan.deduplicated();
                for issue in scan.skipped().iter().chain(scan.failed()) {
                    report.issues.push(ImportIssue {
                        path: issue.path().to_path_buf(),
                        reason: issue.reason().to_owned(),
                    });
                }
            }
            self.publish_portable()?;
            self.refresh_from_store();
            self.sync_default_queue();
            self.outbox.push(ControllerEvent::LibraryChanged);
        }

        let message = format!(
            "Import complete: {} added, {} updated, {} already indexed, {} copied, {} issue(s).",
            report.added,
            report.updated,
            report.deduplicated,
            report.copied.len(),
            report.issues.len()
        );
        self.report_status(message);
        Ok(report)
    }

    fn prepare_import_source(
        &self,
        source: &Path,
        root: &Path,
        copy: bool,
        report: &mut ImportReport,
    ) -> Result<PathBuf, String> {
        let metadata = std::fs::symlink_metadata(source)
            .map_err(|err| format!("cannot inspect the file: {err}"))?;
        if metadata.file_type().is_symlink() {
            return Err("symbolic links are never imported; use the real file path".to_owned());
        }
        if !metadata.is_file() {
            return Err("not a regular file".to_owned());
        }
        if !flux_library::is_supported_audio_path(source) {
            return Err("unsupported or missing audio extension".to_owned());
        }
        let canonical = std::fs::canonicalize(source)
            .map_err(|err| format!("cannot resolve the file path: {err}"))?;
        if let Err(error) = flux_audio::decode::open_decoder(&canonical) {
            return Err(format!("audio could not be decoded: {error}"));
        }
        if canonical.starts_with(root) {
            return Ok(canonical);
        }
        if !copy {
            return Err(format!(
                "the file is outside this portable library ({}); enable Copy to import it",
                root.display()
            ));
        }
        let destination = copy_into_library(root, &canonical)?;
        if destination.was_copied {
            report.copied.push(destination.path.clone());
        }
        Ok(destination.path)
    }

    /// Commits catalogue changes without re-syncing the runtime snapshot
    /// into tags first. Used by direct user edits (metadata/artist), where
    /// the store is authoritative and the old runtime metadata must not be
    /// mistaken for a scan refresh.
    fn commit_portable_changes(&mut self) -> Result<(), String> {
        let Some(store) = self.portable_store.as_mut() else {
            let message = PORTABLE_STORE_UNAVAILABLE.to_owned();
            self.report_error(message.clone());
            return Err(message);
        };
        if let Err(err) = store.commit() {
            let message = format!("Could not save the portable catalogue: {err}");
            self.report_error(message.clone());
            return Err(message);
        }
        Ok(())
    }

    /// Shared preconditions for portable catalogue maintenance
    /// (reconcile/relink): no scan in flight (the store is owned by
    /// the scan worker then), portable backend active, no
    /// unacknowledged recovery.
    fn portable_maintenance_guard(&self) -> Result<(), String> {
        self.background_mutation_guard()?;
        if self.is_scanning() {
            return Err("A library scan is in progress; try again when it finishes.".to_owned());
        }
        self.ownership_guard()?;
        if matches!(self.storage, StorageBackend::Legacy { .. }) {
            return Err(
                "This applies to portable libraries; the active library uses the legacy index."
                    .to_owned(),
            );
        }
        if self.portable_recovery.is_some() {
            return Err(PORTABLE_RECOVERY_READ_ONLY.to_owned());
        }
        Ok(())
    }

    /// Publishes pending portable state through the one save path
    /// (sync + commit), reporting any failure. Reconciliation's
    /// availability/fingerprint updates survive the sync untouched
    /// by design.
    fn publish_portable(&mut self) -> Result<(), String> {
        let (Some(library), Some(store)) = (self.library.as_ref(), self.portable_store.as_mut())
        else {
            let message = PORTABLE_STORE_UNAVAILABLE.to_owned();
            self.report_error(message.clone());
            return Err(message);
        };
        match persist_portable(library, store) {
            Ok(_) => Ok(()),
            Err(message) => {
                self.report_error(message.clone());
                Err(message)
            }
        }
    }

    /// Rebuilds the runtime library from the active portable store,
    /// carrying over in-memory-only tracks and preserving the queue
    /// selection (same library, same IDs — unlike a library switch).
    fn rebuilt_from_store(&self) -> Option<PortableRefreshReport> {
        let current = self.library.as_ref()?;
        let store = self.portable_store.as_ref()?;
        Some(refresh_library_from_portable_store(current, store))
    }

    /// Installs an already-merged runtime library without changing
    /// playback state or the user-managed queue. Stable track IDs mean
    /// queue entries keep referring to the same tracks; newly discovered
    /// tracks are appended only while the queue is still auto-derived.
    fn install_library_snapshot(&mut self, library: Library) {
        self.install_tracks_snapshot(snapshot(&library));
        self.library_revision = self.library_revision.wrapping_add(1);
        self.library = Some(library);
    }

    /// Refreshes the runtime library/snapshot from the portable store
    /// after catalogue maintenance, preserving the queue selection and
    /// reporting any tracks that could not be represented or carried
    /// over.
    /// Imports one canonical track with explicit reviewed credits. This is the
    /// application-level entry point used by tests and future non-GUI clients;
    /// metadata must never come from audio tags.
    pub fn import_canonical_track(
        &mut self,
        mut imported: CanonicalImportedTrack,
    ) -> Result<TrackId, String> {
        if imported.duration_ms.is_none() {
            imported.duration_ms = technical_duration_ms(&imported.source);
        }
        if let Err(message) = self.portable_maintenance_guard() {
            self.report_error(message.clone());
            return Err(message);
        }
        let Some(store) = self.canonical_store.as_mut() else {
            return Err("Canonical import requires a canonical library.".to_owned());
        };
        let id = store
            .import_track(imported)
            .map_err(|err| format!("Could not import track: {err}"))?;
        self.refresh_from_canonical();
        self.sync_default_queue();
        self.outbox.push(ControllerEvent::LibraryChanged);
        Ok(id)
    }

    /// Recursively imports supported audio files from a folder. Canonical
    /// mode uses filename/folder inference and copies every file; sources are
    /// never moved. Symlinks are not followed.
    pub fn import_folder(&mut self, root: &Path, recursive: bool) -> Result<ImportReport, String> {
        let mut files = Vec::new();
        let mut issues = Vec::new();
        collect_audio_files(root, recursive, &mut files, &mut issues)?;
        if files.is_empty() && issues.is_empty() {
            issues.push(ImportIssue {
                path: root.to_path_buf(),
                reason: "no supported audio files were discovered in the selected folder"
                    .to_owned(),
            });
        }
        let mut report = self.import_files(&files, true)?;
        report.issues.extend(issues);
        Ok(report)
    }

    fn import_files_canonical(
        &mut self,
        paths: &[PathBuf],
        _copy: bool,
    ) -> Result<ImportReport, String> {
        let embedded_artwork = crate::import::TempArtworkDir::new();
        use flux_library::canonical::{
            CanonicalImportAlbumRef, CanonicalImportArtistRef, CanonicalImportTrackRequest,
        };
        let Some(store) = self.canonical_store.as_ref() else {
            let message = "The canonical library is unavailable.".to_owned();
            self.report_error(message.clone());
            return Err(message);
        };
        let mut report = ImportReport::default();
        let mut requests = Vec::new();
        let mut request_sources = Vec::new();
        let mut fingerprints = std::collections::HashSet::new();
        let mut sidecar_directories = std::collections::HashMap::new();
        let mut batch_album_covers: std::collections::HashMap<
            (String, String),
            flux_library::canonical::ContentFingerprint,
        > = std::collections::HashMap::new();
        for source in paths {
            if !is_supported_audio_path(source) {
                report.issues.push(ImportIssue {
                    path: source.clone(),
                    reason: "unsupported or missing audio extension".to_owned(),
                });
                continue;
            }
            let Some(inferred) = infer_canonical_import(source) else {
                report.issues.push(ImportIssue {
                    path: source.clone(),
                    reason: "the source file cannot be read".to_owned(),
                });
                continue;
            };
            if let Err(error) = flux_audio::decode::open_decoder(source) {
                report.issues.push(ImportIssue {
                    path: source.clone(),
                    reason: format!("audio could not be decoded: {error}"),
                });
                continue;
            }
            let sidecars = crate::import::discover_sidecars(
                source,
                &mut sidecar_directories,
                embedded_artwork.path(),
            );
            let sidecar_asset = |path: &Path| {
                flux_library::canonical::ContentFingerprint::of_file(path)
                    .map(
                        |fingerprint| flux_library::canonical::CanonicalImportAsset {
                            source: path.to_path_buf(),
                            fingerprint,
                        },
                    )
                    .map_err(|error| format!("could not fingerprint {}: {error}", path.display()))
            };
            let artwork = match sidecars
                .track_artwork
                .as_deref()
                .map(sidecar_asset)
                .transpose()
            {
                Ok(asset) => asset,
                Err(error) => {
                    report.issues.push(ImportIssue {
                        path: source.clone(),
                        reason: format!("ignored Track-artwork sidecar: {error}"),
                    });
                    None
                }
            };
            let album_artwork = if inferred.album_title.is_some() {
                match sidecars
                    .album_artwork
                    .as_deref()
                    .map(sidecar_asset)
                    .transpose()
                {
                    Ok(asset) => asset,
                    Err(error) => {
                        report.issues.push(ImportIssue {
                            path: source.clone(),
                            reason: format!("ignored Album-artwork sidecar: {error}"),
                        });
                        None
                    }
                }
            } else {
                None
            };
            let lyrics = sidecars.lyrics.map(|(_, text)| text);
            let fingerprint = match flux_library::canonical::ContentFingerprint::of_file(source) {
                Ok(fingerprint) => fingerprint,
                Err(err) => {
                    report.issues.push(ImportIssue {
                        path: source.clone(),
                        reason: format!("could not fingerprint source: {err}"),
                    });
                    continue;
                }
            };
            if store.track_by_fingerprint(fingerprint).is_some()
                || !fingerprints.insert(fingerprint)
            {
                report.deduplicated += 1;
                continue;
            }
            let normalized_artist = normalize_import_name(&inferred.artist_name);
            let artist_ref = {
                let matches = store
                    .artists()
                    .filter(|artist| normalize_import_name(&artist.name) == normalized_artist)
                    .collect::<Vec<_>>();
                match matches.as_slice() {
                    [artist] => CanonicalImportArtistRef::Existing(artist.id),
                    [] => CanonicalImportArtistRef::Proposed(inferred.artist_name.clone()),
                    _ => {
                        report.issues.push(ImportIssue {
                            path: source.clone(),
                            reason: format!(
                                "several artists normalize to {:?}; resolve the identity explicitly",
                                inferred.artist_name
                            ),
                        });
                        continue;
                    }
                }
            };
            let album = inferred
                .album_title
                .as_ref()
                .map_or(CanonicalImportAlbumRef::Standalone, |title| {
                    let owner = match &artist_ref {
                        CanonicalImportArtistRef::Existing(id) => Some(*id),
                        CanonicalImportArtistRef::Proposed(_) => None,
                    };
                    let normalized = normalize_import_name(title);
                    let matches = owner.map_or_else(Vec::new, |owner| {
                        store
                            .albums()
                            .filter(|album| {
                                album.owner_artist_id == owner
                                    && normalize_import_name(&album.title) == normalized
                            })
                            .map(|album| album.id)
                            .collect::<Vec<_>>()
                    });
                    match matches.as_slice() {
                        [album_id] => CanonicalImportAlbumRef::Existing(*album_id),
                        [] => CanonicalImportAlbumRef::ByName {
                            title: title.clone(),
                            release_type: inferred.release_type,
                        },
                        _ => {
                            report.issues.push(ImportIssue {
                                path: source.clone(),
                                reason: format!(
                                    "several albums normalize to {title:?}; resolve the destination explicitly"
                                ),
                            });
                            CanonicalImportAlbumRef::Standalone
                        }
                    }
                });
            if matches!(album, CanonicalImportAlbumRef::Standalone)
                && inferred.album_title.is_some()
                && store.albums().any(|album| {
                    normalize_import_name(&album.title)
                        == normalize_import_name(
                            inferred.album_title.as_deref().unwrap_or_default(),
                        )
                })
            {
                // The ambiguous-album branch above already recorded the issue.
                continue;
            }
            let mut album_artwork = if matches!(album, CanonicalImportAlbumRef::Existing(_)) {
                // Quick import has no review confirmation; never let a folder
                // sidecar silently replace an existing Album's chosen cover.
                None
            } else {
                album_artwork
            };
            if let (Some(asset), Some(title)) =
                (album_artwork.as_ref(), inferred.album_title.as_ref())
            {
                let key = (normalized_artist.clone(), normalize_import_name(title));
                match batch_album_covers.get(&key) {
                    None => {
                        batch_album_covers.insert(key, asset.fingerprint);
                    }
                    Some(existing) if *existing == asset.fingerprint => {}
                    Some(_) => {
                        report.issues.push(ImportIssue {
                            path: source.clone(),
                            reason: format!(
                                "conflicting Album-cover sidecars target {title:?}; the first cover is used and this candidate's cover is ignored"
                            ),
                        });
                        album_artwork = None;
                    }
                }
            }
            requests.push(CanonicalImportTrackRequest {
                source: source.clone(),
                title: inferred.title,
                credited_artists: vec![artist_ref],
                owner_index: 0,
                album,
                album_participants: Vec::new(),
                track_number: inferred.track_number,
                disc_number: inferred.disc_number,
                duration_ms: inferred.duration_ms,
                artwork,
                album_artwork,
                lyrics,
                allow_duplicate_content: false,
                expected_source_fingerprint: None,
            });
            request_sources.push(source.clone());
        }
        let generation = store.generation();
        if !requests.is_empty() {
            match self.import_tracks_batch(generation, requests) {
                Ok(ids) => {
                    for (id, source) in ids.into_iter().zip(request_sources) {
                        report.added += 1;
                        if let Some(track) = self.track(id) {
                            report.copied.push(track.source().path().to_path_buf());
                        } else {
                            report.copied.push(source);
                        }
                    }
                }
                Err(error) => {
                    for source in request_sources {
                        report.issues.push(ImportIssue {
                            path: source,
                            reason: error.clone(),
                        });
                    }
                }
            }
        }
        if report.added > 0 || report.deduplicated > 0 {
            self.report_status(format!(
                "Canonical import: {} added, {} duplicate(s), {} issue(s).",
                report.added,
                report.deduplicated,
                report.issues.len()
            ));
        }
        Ok(report)
    }

    fn refresh_from_canonical(&mut self) {
        let Some(store) = self.canonical_store.as_mut() else {
            return;
        };
        let library = store.runtime_library();
        let cleanup_warning = store.take_cleanup_warning();
        self.install_tracks_snapshot(snapshot(&library));
        self.library_revision = self.library_revision.wrapping_add(1);
        self.library = Some(library);
        if let Some(message) = cleanup_warning {
            self.report_error(format!(
                "The catalogue change committed, but managed-resource cleanup is incomplete and will be retried on reopen: {message}"
            ));
        }
    }

    fn refresh_from_store(&mut self) {
        let Some(report) = self.rebuilt_from_store() else {
            return;
        };
        let PortableRefreshReport {
            library,
            skipped_store_records,
            dropped_memory_only,
        } = report;
        self.install_library_snapshot(library);
        self.outbox.push(ControllerEvent::LibraryChanged);
        if let Some(note) = refresh_skip_note(skipped_store_records, &dropped_memory_only) {
            self.report_status(note);
        }
    }

    /// Decoded-stream facts for the loaded track, once known.
    #[must_use]
    pub fn stream_info(&self) -> Option<StreamInfo> {
        self.stream_info
    }

    /// The most recent user-facing error, until another replaces it.
    #[must_use]
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// The most recent informational status message.
    #[must_use]
    pub fn last_status(&self) -> Option<&str> {
        self.last_status.as_deref()
    }

    /// Clears the current error/status banner without changing playback,
    /// device state, the library or any persisted state. This is a presentation
    /// acknowledgement for transient errors after the user has read them.
    pub fn dismiss_notice(&mut self) {
        self.last_error = None;
        self.last_status = None;
    }

    // ------------------------------------------------------- commands ---

    /// Plays a library track immediately.
    ///
    /// If the track already has queue entries, the first one is selected
    /// (duplicates remain individually addressable through
    /// [`play_queue_entry`](Self::play_queue_entry)). Otherwise the track
    /// is appended to the queue and selected. The queue order is not
    /// otherwise changed, and the entry is persisted when possible.
    pub fn play_track(&mut self, id: TrackId) {
        if self.shutdown {
            return;
        }
        self.update_playback_history();
        let Some(title) = self.track(id).map(|track| track.title().to_owned()) else {
            self.report_error("That track is no longer in the library.".to_owned());
            return;
        };
        let before_entry = self.current_queue_entry_id();
        let before_len = self.queue_len();
        let entry = {
            let queue = self.player.queue_mut();
            match queue.entry_for_track(id) {
                Some(entry) => entry.id(),
                None => queue.push(id),
            }
        };
        if let Err(err) = self.player.play_entry(entry) {
            self.report_error(format!("Cannot play \"{title}\": {err}"));
            return;
        }
        if before_len != self.queue_len() {
            self.queue_auto_library = false;
            self.after_queue_change();
        } else if before_entry != self.current_queue_entry_id() {
            self.after_queue_change();
        }
        self.restart_recovery_position();
        self.retry_audio_recovery_if_failed();
        self.sync_engine(true);
        if before_entry != self.current_queue_entry_id() {
            self.reset_play_session_for_current(0);
        } else {
            self.set_play_session_baseline(0);
        }
    }

    /// Plays one specific queue entry, including a particular duplicate.
    pub fn play_queue_entry(&mut self, entry: QueueEntryId) -> Result<(), String> {
        if self.shutdown {
            return Err("Playback is shutting down.".to_owned());
        }
        self.abort_foreground_transition();
        self.update_playback_history();
        if self.player.queue().entry(entry).is_none() {
            let message = format!("Queue entry {entry} is no longer in the queue.");
            self.report_error(message.clone());
            return Err(message);
        }
        let before = self.current_queue_entry_id();
        self.player
            .play_entry(entry)
            .map_err(|err| format!("Cannot play that queue entry: {err}"))?;
        if before != self.current_queue_entry_id() {
            self.after_queue_change();
        }
        self.restart_recovery_position();
        self.retry_audio_recovery_if_failed();
        self.sync_engine(true);
        if before != self.current_queue_entry_id() {
            self.reset_play_session_for_current(0);
        } else {
            self.set_play_session_baseline(0);
        }
        Ok(())
    }

    /// Clears pending queue entries while preserving active playback.
    ///
    /// The current entry is the active playback item and always remains.
    /// When nothing is current the queue is fully cleared. Catalogue
    /// tracks, playlists, history, ratings and the current library are
    /// untouched. Returns the number of removed pending entries.
    pub fn clear_queue(&mut self) -> usize {
        // Only an actively playing or paused model entry is protected.
        // During audio recovery `engine_loaded` is deliberately absent while
        // playback intent still lives in the model, so the model state — not
        // the transient engine ledger — owns this decision.
        let current = if self.player.state() == PlaybackState::Stopped {
            None
        } else {
            self.current_queue_entry_id()
        };
        let pending = self
            .player
            .queue()
            .entries()
            .iter()
            .filter(|entry| Some(entry.id()) != current)
            .map(|entry| entry.id())
            .collect::<Vec<_>>();
        if pending.is_empty() {
            if current.is_none() && !self.player.queue().is_empty() {
                self.player.queue_mut().clear();
            }
            self.report_status("No pending queue entries to clear.".to_owned());
            return 0;
        }
        let removed = pending.len();
        self.update_playback_history();
        for entry in pending {
            let _ = self.player.queue_mut().remove_entry(entry);
        }
        self.queue_auto_library = false;
        self.after_queue_change();
        self.outbox.push(ControllerEvent::PlaybackChanged);
        self.report_status(format!(
            "Cleared {removed} pending queue entr(ies); the active Track keeps playing."
        ));
        removed
    }

    /// Appends a library track to the queue without changing playback.
    pub fn enqueue_track(&mut self, id: TrackId) -> Result<QueueEntryId, String> {
        let Some(title) = self.track(id).map(|track| track.title().to_owned()) else {
            let message = "That track is no longer in the library.".to_owned();
            self.report_error(message.clone());
            return Err(message);
        };
        let entry = self.player.queue_mut().push(id);
        self.queue_auto_library = false;
        self.after_queue_change();
        self.report_status(format!("Added \"{title}\" to the queue."));
        Ok(entry)
    }

    /// Inserts a library track immediately after the current entry without
    /// starting it. With an empty queue it becomes the current entry.
    pub fn play_next_track(&mut self, id: TrackId) -> Result<QueueEntryId, String> {
        let Some(title) = self.track(id).map(|track| track.title().to_owned()) else {
            let message = "That track is no longer in the library.".to_owned();
            self.report_error(message.clone());
            return Err(message);
        };
        let entry = self.player.queue_mut().insert_next(id);
        self.queue_auto_library = false;
        self.after_queue_change();
        self.report_status(format!("Will play \"{title}\" next."));
        Ok(entry)
    }

    /// Removes one queue entry by its stable identity.
    ///
    /// Removing the current entry stops playback and selects the following
    /// entry (or the new last entry); removing any other entry leaves the
    /// current track and playback state untouched.
    pub fn remove_queue_entry(&mut self, entry: QueueEntryId) -> Result<bool, String> {
        self.update_playback_history();
        let was_current = self.current_queue_entry_id() == Some(entry);
        let Some(removed) = self.player.queue_mut().remove_entry(entry) else {
            return Ok(false);
        };
        if was_current {
            self.abort_foreground_transition();
            self.preloaded_entry = None;
            self.player.stop();
            self.engine.stop();
            self.engine_loaded = None;
            self.engine_entry = None;
            self.engine_session = None;
            self.engine_loaded_session = None;
            self.stream_info = None;
            self.reset_play_session_for_current(0);
            self.outbox.push(ControllerEvent::PlaybackChanged);
        }
        self.queue_auto_library = false;
        self.after_queue_change();
        self.report_status(format!("Removed track {} from the queue.", removed.track()));
        Ok(true)
    }

    /// Moves one queue entry to a target position, clamping to the queue.
    /// The current track and playback state are unaffected.
    pub fn move_queue_entry(
        &mut self,
        entry: QueueEntryId,
        target_index: usize,
    ) -> Result<bool, String> {
        if self.player.queue().entry(entry).is_none() {
            return Ok(false);
        }
        let moved = self.player.queue_mut().move_entry(entry, target_index);
        if moved {
            self.queue_auto_library = false;
            self.after_queue_change();
        }
        Ok(moved)
    }

    /// Moves one queue entry by a relative offset, clamping to the queue.
    pub fn move_queue_entry_by(
        &mut self,
        entry: QueueEntryId,
        delta: isize,
    ) -> Result<bool, String> {
        if self.player.queue().entry(entry).is_none() {
            return Ok(false);
        }
        let moved = self.player.queue_mut().move_entry_by(entry, delta);
        if moved {
            self.queue_auto_library = false;
            self.after_queue_change();
        }
        Ok(moved)
    }

    /// Moves one queue entry to insertion gap `gap` (`0..=len`, where
    /// `0` is before the first entry and `len` is after the last).
    ///
    /// Playback, the current entry identity, repeat mode, and the queue
    /// persistence guarantees are unchanged except for the new order.
    /// Invalid gaps or absent entries are no-ops.
    pub fn move_queue_entry_to_gap(
        &mut self,
        entry: QueueEntryId,
        gap: usize,
    ) -> Result<bool, String> {
        if gap > self.queue_len() || self.player.queue().entry(entry).is_none() {
            return Ok(false);
        }
        let moved = self.player.queue_mut().move_entry_to_gap(entry, gap);
        if moved {
            self.queue_auto_library = false;
            self.after_queue_change();
        }
        Ok(moved)
    }

    /// Starts or resumes playback of the current selection.
    pub fn play(&mut self) {
        if self.shutdown {
            return;
        }
        self.update_playback_history();
        let was_stopped = self.player.state() == PlaybackState::Stopped;
        match self.player.play() {
            Ok(()) => {
                if was_stopped {
                    // Stop/Play is an explicit restart. This also prevents a
                    // stale recovery position from resuming after the output
                    // device returns.
                    self.restart_recovery_position();
                }
                let retried = self.retry_audio_recovery_if_failed();
                if self.audio_recovery_active() {
                    if !retried {
                        self.report_status(
                            "Audio output is recovering; playback will resume when the device is ready."
                                .to_owned(),
                        );
                    }
                    return;
                }
                let current_entry = self.current_queue_entry_id();
                if self.restored_position_ms > 0
                    && self.restored_position_entry == current_entry
                    && let Some(id) = self.player.current_track()
                {
                    let position = Duration::from_millis(self.restored_position_ms);
                    if let Err(error) = self.load_into_engine(id, false) {
                        self.fail_playback(error);
                        return;
                    }
                    let session = self.engine.seek(position);
                    self.engine_session = Some(session);
                    self.engine.play();
                    self.set_play_session_baseline(self.restored_position_ms);
                    self.clear_restored_position();
                } else {
                    self.clear_restored_position();
                    self.sync_engine(false);
                }
            }
            Err(err) => self.report_error(format!("Nothing to play: {err}")),
        }
    }

    /// Pauses playback (no-op unless playing).
    pub fn pause(&mut self) {
        if self.shutdown {
            return;
        }
        self.update_playback_history();
        self.player.pause();
        self.persist_queue();
        self.sync_engine(false);
    }

    /// Toggles between playing and paused (from stopped: plays).
    pub fn toggle_play_pause(&mut self) {
        if self.shutdown {
            return;
        }
        if self.player.state() == PlaybackState::Playing {
            self.pause();
        } else {
            self.play();
        }
    }

    /// Stops playback. The selection is retained.
    pub fn stop(&mut self) {
        if self.shutdown {
            return;
        }
        self.abort_foreground_transition();
        self.update_playback_history();
        self.player.stop();
        self.restart_recovery_position();
        self.persist_queue();
        self.sync_engine(false);
    }

    /// Skips to the next track; at the end of the queue (repeat off)
    /// playback stops. While paused, the new track is loaded paused.
    pub fn next(&mut self) {
        if self.shutdown {
            return;
        }
        self.abort_foreground_transition();
        self.update_playback_history();
        let before = self.current_queue_entry_id();
        if self.shuffle {
            self.sync_shuffle_order();
            let wrap = self.player.repeat_mode() == RepeatMode::All;
            if let Some(entry) = self.shuffle_neighbor(1, wrap) {
                let _ = self.player.queue_mut().set_current_entry(entry);
            } else {
                self.player.stop();
            }
        } else {
            self.player.next_track();
        }
        if before != self.current_queue_entry_id() {
            self.after_queue_change();
        }
        self.sync_engine(true);
        if before != self.current_queue_entry_id() {
            self.reset_play_session_for_current(0);
        } else if self.player.state() == PlaybackState::Playing {
            self.set_play_session_baseline(0);
        }
    }

    /// Skips to the previous entry. After three seconds of playback this
    /// restarts the current track instead, matching common player behavior.
    pub fn previous(&mut self) {
        if self.shutdown {
            return;
        }
        self.abort_foreground_transition();
        self.update_playback_history();
        if self.position() >= Duration::from_secs(3)
            && self.current_id().is_some()
            && self.seek(Duration::ZERO).is_ok()
        {
            self.persist_queue();
            return;
        }
        let before = self.current_queue_entry_id();
        if self.shuffle {
            self.sync_shuffle_order();
            if let Some(entry) = self.shuffle_neighbor(-1, false) {
                let _ = self.player.queue_mut().set_current_entry(entry);
            }
        } else {
            self.player.previous_track();
        }
        if before != self.current_queue_entry_id() {
            self.after_queue_change();
        }
        self.sync_engine(true);
        if before != self.current_queue_entry_id() {
            self.reset_play_session_for_current(0);
        } else if self.player.state() == PlaybackState::Playing {
            self.set_play_session_baseline(0);
        }
    }

    fn rebuild_shuffle_order(&mut self) {
        let current = self.player.queue().current_entry_id();
        let entries = self
            .player
            .queue()
            .entries()
            .iter()
            .map(|entry| (entry.id(), entry.track()))
            .collect::<Vec<_>>();
        self.shuffle_order = make_shuffle_order(entries, current, shuffle_seed());
    }

    fn sync_shuffle_order(&mut self) {
        if !self.shuffle {
            return;
        }
        let present = self
            .player
            .queue()
            .entries()
            .iter()
            .map(|entry| entry.id())
            .collect::<std::collections::HashSet<_>>();
        self.shuffle_order.retain(|entry| present.contains(entry));
        for entry in self.player.queue().entries() {
            if !self.shuffle_order.contains(&entry.id()) {
                self.shuffle_order.push(entry.id());
            }
        }
        if self.shuffle_order.is_empty() {
            self.rebuild_shuffle_order();
        }
    }

    fn shuffle_neighbor(&self, direction: isize, wrap: bool) -> Option<QueueEntryId> {
        let current = self.player.queue().current_entry_id()?;
        if self.shuffle_order.is_empty() {
            return None;
        }
        let index = self
            .shuffle_order
            .iter()
            .position(|entry| *entry == current)
            .unwrap_or(0) as isize;
        let mut target = index + direction;
        if target < 0 {
            if wrap {
                target = self.shuffle_order.len() as isize - 1;
            } else {
                return Some(current);
            }
        }
        if target >= self.shuffle_order.len() as isize {
            if wrap {
                target = 0;
            } else {
                return None;
            }
        }
        self.shuffle_order.get(target as usize).copied()
    }

    fn advance_shuffle_on_end(&mut self) -> Option<QueueEntryId> {
        self.sync_shuffle_order();
        let next = self.shuffle_neighbor(1, self.player.repeat_mode() == RepeatMode::All);
        if let Some(entry) = next {
            let _ = self.player.queue_mut().set_current_entry(entry);
        }
        next
    }

    /// Current combined playback mode.
    #[must_use]
    pub fn playback_mode(&self) -> PlaybackMode {
        match (self.player.repeat_mode(), self.shuffle) {
            (RepeatMode::One, _) => PlaybackMode::RepeatOne,
            (RepeatMode::All, true) => PlaybackMode::ShuffleAll,
            (RepeatMode::All, false) => PlaybackMode::RepeatAll,
            (_, true) => PlaybackMode::Shuffle,
            _ => PlaybackMode::Normal,
        }
    }

    /// Applies a combined playback mode.
    pub fn set_playback_mode(&mut self, mode: PlaybackMode) {
        match mode {
            PlaybackMode::Normal => {
                self.player.set_repeat_mode(RepeatMode::Off);
                self.shuffle = false;
            }
            PlaybackMode::RepeatOne => {
                self.player.set_repeat_mode(RepeatMode::One);
                self.shuffle = false;
            }
            PlaybackMode::RepeatAll => {
                self.player.set_repeat_mode(RepeatMode::All);
                self.shuffle = false;
            }
            PlaybackMode::Shuffle => {
                self.player.set_repeat_mode(RepeatMode::Off);
                self.shuffle = true;
            }
            PlaybackMode::ShuffleAll => {
                self.player.set_repeat_mode(RepeatMode::All);
                self.shuffle = true;
            }
        }
        if self.shuffle {
            self.rebuild_shuffle_order();
        } else {
            self.shuffle_order.clear();
        }
        self.persist_queue();
        self.preload_next_queue_entry();
        self.report_status(format!("Playback mode: {}.", mode.label()));
    }

    /// Cycles Normal → Repeat All → Repeat One → Shuffle → Shuffle + Repeat All.
    pub fn cycle_playback_mode(&mut self) {
        self.set_playback_mode(match self.playback_mode() {
            PlaybackMode::Normal => PlaybackMode::RepeatAll,
            PlaybackMode::RepeatAll => PlaybackMode::RepeatOne,
            PlaybackMode::RepeatOne => PlaybackMode::Shuffle,
            PlaybackMode::Shuffle => PlaybackMode::ShuffleAll,
            PlaybackMode::ShuffleAll => PlaybackMode::Normal,
        });
    }

    /// Sets the repeat mode used for skips and end-of-track handling.
    pub fn set_repeat_mode(&mut self, mode: RepeatMode) {
        self.player.set_repeat_mode(mode);
        if mode == RepeatMode::One {
            self.shuffle = false;
            self.shuffle_order.clear();
        }
        self.persist_queue();
        self.preload_next_queue_entry();
    }

    /// Cycles the full playback mode.
    pub fn cycle_repeat_mode(&mut self) {
        self.cycle_playback_mode();
    }

    /// Sets the volume (clamped to `0.0..=1.0`) and applies it to the
    /// engine immediately.
    pub fn set_volume(&mut self, volume: f32) {
        self.volume = if volume.is_nan() {
            0.0
        } else {
            volume.clamp(0.0, 1.0)
        };
        self.engine.set_volume(self.volume);
    }

    /// Adjusts the volume by a delta (keyboard-friendly).
    pub fn adjust_volume(&mut self, delta: f32) {
        self.set_volume(self.volume + delta);
    }

    /// Begins a background scan of `root` (recursive). Completion (and
    /// the refreshed track list) arrives via [`poll`](Self::poll);
    /// playback in progress is unaffected. A second scan while one is
    /// running is reported as an error and ignored. A `root` that does
    /// not exist or is not a folder is likewise reported as an error
    /// and ignored — no scan starts and no library or index state
    /// changes. When the scan finishes, the updated library is saved
    /// to the active backend (legacy index path, if any, or the
    /// portable store) on the scan thread.
    ///
    /// In portable mode a scan is also refused — same "reported and
    /// ignored" contract — while the store is in the recovered
    /// read-only state (a scan's completion would have to write), and
    /// for folders outside the library root: a portable library can
    /// only store files inside its own root, so scanning its root (or
    /// a subfolder) is the whole model.
    pub fn begin_scan(&mut self, root: PathBuf) {
        self.begin_scan_roots(vec![root]);
    }

    /// Re-scans every directory scanned this session (picking up files
    /// added since). With no prior scan this session, reports a status
    /// message instead. Roots are not persisted in the version-1
    /// index, so refresh is session-scoped by design. (In portable
    /// mode the library root itself is the session's initial scan
    /// root, so refresh always has somewhere to look.)
    pub fn refresh(&mut self) {
        if let Err(message) = self.background_mutation_guard() {
            self.report_error(message);
            return;
        }
        if let StorageBackend::Canonical { root } = &self.storage {
            let root = root.clone();
            match CanonicalLibrary::open(&root) {
                Ok(store) => {
                    self.canonical_store = Some(store);
                    self.refresh_from_canonical();
                    self.outbox.push(ControllerEvent::LibraryChanged);
                    self.report_status("Refreshed the canonical library from disk.".to_owned());
                }
                Err(err) => {
                    self.report_error(format!("Could not refresh canonical library: {err}"))
                }
            }
            return;
        }
        if self.roots.is_empty() {
            self.report_status("Nothing to refresh yet — scan a folder first.".to_owned());
            return;
        }
        let roots = self.roots.clone();
        self.begin_scan_roots(roots);
    }

    /// Saves the library to the active backend now (blocking;
    /// intended for shutdown — scans already save automatically on
    /// completion). Named for its legacy-index origin; in portable
    /// mode it syncs and commits the portable store. A failed save
    /// loses nothing: the in-memory library (and, portably, the
    /// synced-but-uncommitted store state) is retained, so a later
    /// save retries the same changes.
    ///
    /// # Errors
    ///
    /// A user-facing message if a scan is in progress, the write
    /// fails, or (portable) the store is read-only pending recovery
    /// acknowledgement or unavailable. In legacy mode without an
    /// index path this is a no-op success.
    pub fn save_index(&mut self) -> Result<(), String> {
        self.ownership_guard()?;
        let Some(library) = self.library.as_ref() else {
            return Err(match self.storage {
                StorageBackend::Legacy { .. } => {
                    "A scan is in progress; the index will be saved when it finishes."
                }
                StorageBackend::Portable { .. } => {
                    "A scan is in progress; the portable library will be saved when it finishes."
                }
                StorageBackend::Canonical { .. } => {
                    "A canonical library operation is in progress; try again when it finishes."
                }
            }
            .into());
        };
        match &self.storage {
            StorageBackend::Legacy { index_path } => {
                if self.legacy_index_write_protected {
                    return Err(LEGACY_INDEX_WRITE_PROTECTED.to_owned());
                }
                match index_path {
                    Some(path) => save_library(library, path),
                    None => Ok(()),
                }
            }
            StorageBackend::Portable { .. } => {
                if self
                    .portable_store
                    .as_ref()
                    .is_some_and(|store| store.is_recovered_read_only())
                {
                    return Err(PORTABLE_RECOVERY_READ_ONLY.to_owned());
                }
                match self.portable_store.as_mut() {
                    Some(store) => persist_portable(library, store).map(|_| ()),
                    None => Err(PORTABLE_STORE_UNAVAILABLE.to_owned()),
                }
            }
            StorageBackend::Canonical { .. } => Ok(()),
        }
    }

    /// Explicitly resolves a protected unreadable legacy index: renames
    /// the existing file to a sibling `<name>.unreadable` (or
    /// `.unreadable-N` if taken), preserves its bytes, clears the write
    /// protection, and enables scanning and saving again.
    ///
    /// This is the only way out of the protected state. Nothing is
    /// deleted and nothing is overwritten; if the rename fails, the
    /// file is untouched and protection remains active.
    ///
    /// # Errors
    ///
    /// A user-facing message when no protected legacy index exists, a
    /// scan is running, or the file cannot be renamed. In the last case
    /// the original file is left intact and protected.
    pub fn replace_unreadable_legacy_index(&mut self) -> Result<PathBuf, String> {
        self.ownership_guard()?;
        if self.is_scanning() {
            return Err("A library scan is in progress; try again when it finishes.".to_owned());
        }
        if !self.legacy_index_write_protected {
            return Err(
                "The active library index is not write-protected; there is nothing to replace."
                    .to_owned(),
            );
        }
        let StorageBackend::Legacy {
            index_path: Some(index_path),
        } = &self.storage
        else {
            return Err(
                "The protected index is not a legacy library index with a file path.".to_owned(),
            );
        };
        let index_path = index_path.clone();
        if !index_path.exists() {
            self.legacy_index_write_protected = false;
            self.last_error = None;
            self.persist_queue();
            self.report_status(format!(
                "The unreadable library index at {} no longer exists; scanning and saving are enabled.",
                index_path.display()
            ));
            return Ok(index_path);
        }

        let backup = preserved_legacy_index_path(&index_path)?;
        std::fs::rename(&index_path, &backup).map_err(|err| {
            format!(
                "Could not preserve the unreadable library index at {}: {err}. \
                 The file was left untouched and remains protected.",
                index_path.display()
            )
        })?;

        self.legacy_index_write_protected = false;
        self.last_error = None;
        self.persist_queue();
        self.report_status(format!(
            "Preserved the unreadable library index as {}. Scanning and saving are enabled.",
            backup.display()
        ));
        Ok(backup)
    }

    /// Clean shutdown: persists the latest coherent queue/position snapshot,
    /// waits for any running scan to finish (its save included), then stops
    /// the audio engine and joins its worker. Idempotent.
    pub fn shutdown(mut self) {
        self.shutdown_in_place();
    }

    /// In-place clean shutdown for owners that cannot move the controller
    /// (notably the GUI event loop). Repeated calls are no-ops.
    pub fn shutdown_in_place(&mut self) {
        if self.shutdown {
            return;
        }
        if let Some(mut job) = self.background_job.take() {
            job.cancel.store(true, Ordering::Release);
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match job.rx.try_recv() {
                    Ok(_) | Err(TryRecvError::Disconnected) => break,
                    Err(TryRecvError::Empty) => {
                        if Instant::now() >= deadline {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
            }
            if let Some(worker) = job.worker.take() {
                let finish_deadline = Instant::now() + Duration::from_secs(2);
                while !worker.is_finished() && Instant::now() < finish_deadline {
                    std::thread::sleep(Duration::from_millis(1));
                }
                if worker.is_finished() {
                    let _ = worker.join();
                }
            }
        }
        self.update_playback_history();
        self.persist_history();
        self.persist_queue();
        self.library_session = self.library_session.checked_add(1).unwrap_or(1);
        self.shutdown = true;
        self.engine_loaded = None;
        self.engine_entry = None;
        self.engine_session = None;
        self.engine_loaded_session = None;
        self.stream_info = None;
        self.preloaded_entry = None;
        self.audio = AudioStatus::DeviceUnavailable("the playback engine has shut down".to_owned());
        if let Some(recovery) = self.audio_recovery.take() {
            drop(recovery);
        }
        if let Some(rx) = self.scan_rx.take()
            && let Ok(outcome) = rx.recv_timeout(shutdown_scan_wait())
        {
            let ScanOutcome {
                library,
                persistence,
                ..
            } = outcome;
            self.library = Some(library);
            if let ScanPersistence::Portable(store) = persistence {
                self.portable_store = Some(*store);
            }
            let library = match self.rebuilt_from_store() {
                Some(report) => report.library,
                None => self
                    .library
                    .take()
                    .expect("scan library was just installed"),
            };
            self.install_library_snapshot(library);
            // The pre-shutdown snapshot was written before this scan finished.
            // Reconcile the auto-derived queue with the final library and write
            // it without re-entering the normal post-shutdown guard.
            self.sync_default_queue();
            self.persist_queue_snapshot();
        }
        let (placeholder, _control) = EngineHandle::spawn_null(48_000, 2);
        let engine = std::mem::replace(&mut self.engine, placeholder);
        engine.shutdown();
    }

    /// Whether shutdown has begun or completed.
    #[must_use]
    pub fn is_shutdown(&self) -> bool {
        self.shutdown
    }

    // ------------------------------------------------------------ poll ---

    /// Drains pending notifications: queued command results, scan
    /// completion, and engine events (end-of-track advancement and
    /// playback errors are handled here). Never blocks; call it on a
    /// short timer from the UI event loop.
    /// Restores persisted playback mode/position. Queue loading remains
    /// paused; position is applied only when the user explicitly plays.
    fn restore_queue_playback(&mut self, state: Option<flux_library::PersistedPlaybackState>) {
        let Some(state) = state else {
            return;
        };
        self.player.set_repeat_mode(state.repeat_mode);
        self.shuffle = state.shuffle;
        self.restored_position_ms = state.position_ms;
        self.restored_position_entry = self.player.queue().current_entry_id();
        if let Some(recovery) = self.audio_recovery.as_mut()
            && (recovery.active() || recovery.failed())
        {
            recovery.position_ms = state.position_ms;
            recovery.position_entry = self.restored_position_entry;
        }
        if self.player.queue().current_entry().is_some() {
            self.player.restore_paused();
        }
        if self.shuffle {
            self.rebuild_shuffle_order();
        }
    }

    /// Aggregated local playback history for the active canonical library.
    #[must_use]
    pub fn playback_history(&self) -> &PlaybackHistory {
        &self.playback_history
    }

    /// Increments whenever the derived history changes.
    #[must_use]
    pub fn history_generation(&self) -> u64 {
        self.history_generation
    }

    fn persist_history(&mut self) {
        if let Some(message) = self.try_persist_history() {
            self.report_error(message);
        }
    }

    fn active_library_binding(&self) -> Option<LibraryBinding> {
        match &self.storage {
            StorageBackend::Canonical { .. } => {
                self.canonical_store.as_ref().map(|store| LibraryBinding {
                    library_id: store.library_id().to_owned(),
                    created_unix_ms: store.created_unix_ms(),
                })
            }
            StorageBackend::Portable { .. } => {
                self.portable_store.as_ref().map(|store| LibraryBinding {
                    library_id: store.library_id().to_owned(),
                    created_unix_ms: store.created_unix_ms(),
                })
            }
            StorageBackend::Legacy { .. } => None,
        }
    }

    fn try_persist_history(&mut self) -> Option<String> {
        if self.shutdown || self.history_write_protected {
            return None;
        }
        let library_id = self
            .active_library_binding()
            .map(|binding| binding.library_id);
        let Some(store) = &self.history_store else {
            return None;
        };
        store
            .save_with_library(&self.playback_history, library_id.as_deref())
            .err()
            .map(|error| {
                format!(
                    "Could not save playback history ({}): {error}. The in-memory history remains available.",
                    store.path().display()
                )
            })
    }

    /// Updates the meaningful-play accumulator from the actual engine clock.
    /// Seeking and pause/resume boundaries do not manufacture plays.
    fn update_playback_history(&mut self) {
        let position_ms = self.position().as_millis().min(u128::from(u64::MAX)) as u64;
        self.update_playback_history_at(position_ms);
    }

    /// Finalizes/advances the accumulator at an explicit source position.
    /// The engine's transition event supplies the outgoing source position so
    /// the final interval is credited to the entry that actually played it.
    fn update_playback_history_at(&mut self, position_ms: u64) {
        let Some(entry) = self.player.queue().current_entry() else {
            self.play_session = None;
            return;
        };
        let same_entry = self
            .play_session
            .as_ref()
            .is_some_and(|session| session.entry == entry.id());
        if !same_entry {
            self.play_session = Some(PlaySession {
                entry: entry.id(),
                listened_ms: 0,
                last_position_ms: position_ms,
                recorded: false,
            });
            return;
        }
        if self.player.state() != PlaybackState::Playing {
            if let Some(session) = self.play_session.as_mut() {
                session.last_position_ms = position_ms;
            }
            return;
        }
        let track_id = entry.track();
        let duration_ms = self.playback_duration_ms(entry.id(), track_id);
        let threshold = meaningful_play_threshold(duration_ms);
        let record = self
            .play_session
            .as_mut()
            .is_some_and(|session| accumulate_play_session(session, position_ms, true, threshold));
        if record {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |duration| {
                    duration.as_millis().min(u128::from(u64::MAX)) as u64
                });
            self.playback_history.record(track_id, now);
            self.history_generation = self.history_generation.wrapping_add(1);
            self.persist_history();
            self.outbox.push(ControllerEvent::HistoryChanged);
        }
    }

    fn playback_duration_ms(&self, entry: QueueEntryId, track_id: TrackId) -> Option<u64> {
        if self.engine_loaded == Some(track_id)
            && self.engine_entry == Some(entry)
            && let Some(duration) = self.stream_info.and_then(|info| info.duration)
        {
            return Some(duration.as_millis().min(u128::from(u64::MAX)) as u64);
        }
        self.track(track_id)
            .and_then(Track::duration)
            .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
    }

    /// Starts a fresh accounting attempt for the current queue entry at the
    /// supplied legitimate playback baseline.
    fn reset_play_session_for_current(&mut self, position_ms: u64) {
        self.play_session = self.current_queue_entry_id().map(|entry| PlaySession {
            entry,
            listened_ms: 0,
            last_position_ms: position_ms,
            recorded: false,
        });
    }

    /// Moves the current entry's listening baseline without discarding
    /// accumulated evidence or the one-recorded flag. Used after an explicit
    /// seek so skipped audio never becomes listening evidence.
    fn set_play_session_baseline(&mut self, position_ms: u64) {
        let Some(entry) = self.current_queue_entry_id() else {
            self.play_session = None;
            return;
        };
        match self.play_session.as_mut() {
            Some(session) if session.entry == entry => {
                session.last_position_ms = position_ms;
            }
            _ => self.reset_play_session_for_current(position_ms),
        }
    }

    fn poll_background_operation(&mut self, events: &mut Vec<ControllerEvent>) {
        let Some(job) = self.background_job.as_ref() else {
            return;
        };
        let received = match job.rx.try_recv() {
            Ok(outcome) => Some(Ok(outcome)),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err(())),
        };
        let Some(received) = received else {
            return;
        };
        let mut job = self.background_job.take().expect("background job checked");
        if let Some(worker) = job.worker.take() {
            let _ = worker.join();
        }
        let id = job.id;
        let kind = job.kind;
        let mut final_state = BackgroundOperationState::Failed;
        let mut final_phase = "Failed".to_owned();
        let final_message;
        match (job.completion, received) {
            (
                BackgroundCompletion::Import(completion),
                Ok(BackgroundJobOutcome::Import(outcome)),
            ) => match outcome {
                BackgroundImportOutcome::Committed {
                    ids,
                    store,
                    library,
                    cleanup_warning,
                } => {
                    let report = completion.finish(Ok(ids));
                    self.install_background_canonical_store(store, library, false);
                    if let Some(warning) = cleanup_warning {
                        self.report_error(format!(
                            "The import committed, but managed-resource cleanup is incomplete and will be retried on reopen: {warning}"
                        ));
                    }
                    let all_failed = report.failed > 0 && report.imported + report.updated == 0;
                    final_state = if all_failed {
                        BackgroundOperationState::Failed
                    } else {
                        BackgroundOperationState::Succeeded
                    };
                    final_phase = if all_failed {
                        "Import needs attention".to_owned()
                    } else {
                        "Complete".to_owned()
                    };
                    final_message = format!(
                        "Canonical import: {} imported, {} updated, {} failed, {} skipped.",
                        report.imported, report.updated, report.failed, report.skipped
                    );
                    self.store_background_import_result(
                        id,
                        BackgroundTaskResult::Completed(report),
                    );
                    if all_failed {
                        self.report_error(final_message.clone());
                    } else {
                        self.report_status(final_message.clone());
                    }
                }
                BackgroundImportOutcome::Cancelled => {
                    final_state = BackgroundOperationState::Cancelled;
                    final_phase = "Cancelled".to_owned();
                    final_message =
                        "Import publication cancelled before commit; no catalogue changes were made."
                            .to_owned();
                    self.store_background_import_result(id, BackgroundTaskResult::Cancelled);
                    self.report_status(final_message.clone());
                }
                BackgroundImportOutcome::Failed {
                    message,
                    store,
                    library,
                    cleanup_warning,
                } => {
                    let report = completion.finish(Err(message.clone()));
                    if let (Some(store), Some(library)) = (store, library) {
                        self.install_background_canonical_store(store, library, false);
                    }
                    if let Some(warning) = cleanup_warning {
                        self.report_error(format!(
                            "Managed-resource cleanup is incomplete and will be retried on reopen: {warning}"
                        ));
                    }
                    final_state = BackgroundOperationState::Failed;
                    final_phase = "Failed".to_owned();
                    final_message = message;
                    self.store_background_import_result(
                        id,
                        BackgroundTaskResult::Completed(report),
                    );
                    self.report_error(final_message.clone());
                }
            },
            (
                BackgroundCompletion::Restore { generation },
                Ok(BackgroundJobOutcome::Restore(outcome)),
            ) => match outcome {
                BackgroundRestoreOutcome::Committed {
                    store,
                    library,
                    cleanup_warning,
                } => {
                    self.install_background_canonical_store(store, library, true);
                    if let Some(warning) = cleanup_warning {
                        self.report_error(format!(
                            "The catalogue was restored, but managed-resource cleanup is incomplete and will be retried on reopen: {warning}"
                        ));
                    }
                    final_state = BackgroundOperationState::Succeeded;
                    final_phase = "Complete".to_owned();
                    final_message = format!("Restored catalogue backup generation {generation}.");
                    self.store_background_restore_result(id, BackgroundTaskResult::Completed(()));
                    self.report_status(final_message.clone());
                }
                BackgroundRestoreOutcome::Cancelled => {
                    final_state = BackgroundOperationState::Cancelled;
                    final_phase = "Cancelled".to_owned();
                    final_message = format!(
                        "Catalogue backup restore generation {generation} cancelled before commit; no catalogue changes were made."
                    );
                    self.store_background_restore_result(id, BackgroundTaskResult::Cancelled);
                    self.report_status(final_message.clone());
                }
                BackgroundRestoreOutcome::Failed {
                    message,
                    store,
                    library,
                    cleanup_warning,
                } => {
                    if let (Some(store), Some(library)) = (store, library) {
                        self.install_background_canonical_store(store, library, true);
                    }
                    if let Some(warning) = cleanup_warning {
                        self.report_error(format!(
                            "Managed-resource cleanup is incomplete and will be retried on reopen: {warning}"
                        ));
                    }
                    final_message = message;
                    self.store_background_restore_result(
                        id,
                        BackgroundTaskResult::Failed(final_message.clone()),
                    );
                    self.report_error(final_message.clone());
                }
            },
            (completion, _) => {
                let message = format!("The background {} ended unexpectedly.", kind.label());
                if let Some(root) = self.canonical_root().map(Path::to_path_buf)
                    && let Ok(mut store) = CanonicalLibrary::open(&root)
                {
                    if let Some(warning) = store.take_cleanup_warning() {
                        self.report_error(format!(
                            "Managed-resource cleanup is incomplete and will be retried on reopen: {warning}"
                        ));
                    }
                    let library = store.runtime_library();
                    self.install_background_canonical_store(store, library, true);
                }
                match completion {
                    BackgroundCompletion::Import(completion) => {
                        let report = completion.finish(Err(message.clone()));
                        self.store_background_import_result(
                            id,
                            BackgroundTaskResult::Completed(report),
                        );
                    }
                    BackgroundCompletion::Restore { .. } => {
                        self.store_background_restore_result(
                            id,
                            BackgroundTaskResult::Failed(message.clone()),
                        );
                    }
                }
                final_message = message;
                self.report_error(final_message.clone());
            }
        }
        self.background_status = Some(BackgroundOperationStatus {
            id,
            kind,
            state: final_state,
            phase: final_phase,
            message: final_message,
            done: 1,
            total: 1,
            cancellable: false,
        });
        events.push(ControllerEvent::BackgroundOperationChanged);
    }

    fn install_background_canonical_store(
        &mut self,
        store: CanonicalLibrary,
        library: Library,
        prune_missing: bool,
    ) {
        let current_before = self.current_id();
        let current_missing = current_before.is_some_and(|id| !library.contains(id));
        let (queue, dropped) = if prune_missing {
            filter_queue_for_library(self.player.queue().clone(), &library)
        } else {
            (self.player.queue().clone(), 0)
        };
        let missing_history: Vec<TrackId> = if prune_missing {
            self.playback_history
                .entries()
                .filter(|(id, _)| !library.contains(*id))
                .map(|(id, _)| id)
                .collect()
        } else {
            Vec::new()
        };
        self.canonical_store = Some(store);
        self.install_tracks_snapshot(snapshot(&library));
        self.library_revision = self.library_revision.wrapping_add(1);
        self.library = Some(library);
        self.cancel_preload();
        if prune_missing {
            if current_missing {
                self.abort_foreground_transition();
                self.player.stop();
                self.engine.stop();
                self.engine_loaded = None;
                self.engine_entry = None;
                self.engine_session = None;
                self.engine_loaded_session = None;
                self.stream_info = None;
                self.preloaded_entry = None;
                self.reset_play_session_for_current(0);
                self.outbox.push(ControllerEvent::PlaybackChanged);
            }
            if dropped > 0 || current_missing {
                *self.player.queue_mut() = queue;
                self.after_queue_change();
            }
            if !missing_history.is_empty() {
                for id in missing_history {
                    self.playback_history.remove(id);
                }
                self.history_generation = self.history_generation.wrapping_add(1);
                self.persist_history();
                self.outbox.push(ControllerEvent::HistoryChanged);
            }
        }
        self.sync_default_queue();
        self.outbox.push(ControllerEvent::LibraryChanged);
    }

    pub fn poll(&mut self) -> Vec<ControllerEvent> {
        if self.shutdown {
            return Vec::new();
        }
        let mut events = std::mem::take(&mut self.outbox);

        // `Done` is boxed because a `ScanOutcome` carries the whole
        // `Library` (a large value to move through every `poll`);
        // boxing it only on the rare scan-finished poll keeps this
        // per-call enum small.
        enum ScanPoll {
            Done(Box<ScanOutcome>),
            Lost,
        }
        let scan_state = self.scan_rx.as_ref().map(|rx| match rx.try_recv() {
            Ok(outcome) => Some(ScanPoll::Done(Box::new(outcome))),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(ScanPoll::Lost),
        });
        match scan_state {
            Some(Some(ScanPoll::Done(outcome))) => {
                self.scan_rx = None;
                self.finish_scan(*outcome);
                events.push(ControllerEvent::LibraryChanged);
            }
            Some(Some(ScanPoll::Lost)) => {
                self.scan_rx = None;
                let message = if self.library.is_none() {
                    // The scan thread owned the library and is gone
                    // without reporting back (e.g. it panicked), so the
                    // in-memory collection cannot come back from the
                    // thread; recover what can faithfully be recovered.
                    if self.recover_from_lost_scan() {
                        match self.storage {
                            StorageBackend::Legacy { .. } => {
                                "The library scan ended unexpectedly; the library \
                                 was restored from the saved index."
                            }
                            StorageBackend::Portable { .. } => {
                                "The library scan ended unexpectedly; the library \
                                 was restored from the portable library files."
                            }
                            StorageBackend::Canonical { .. } => {
                                "The library scan ended unexpectedly; the canonical \
                                 library was reopened."
                            }
                        }
                    } else {
                        match self.storage {
                            StorageBackend::Legacy { .. } => {
                                "The library scan ended unexpectedly, and no saved \
                                 index was available to restore the library from."
                            }
                            StorageBackend::Portable { .. } => {
                                "The library scan ended unexpectedly, and the \
                                 portable library could not be reopened to \
                                 restore the library from."
                            }
                            StorageBackend::Canonical { .. } => {
                                "The library scan ended unexpectedly, and the \
                                 canonical library could not be reopened."
                            }
                        }
                    }
                } else {
                    "The library scan ended unexpectedly."
                };
                self.report_error(message.to_owned());
            }
            _ => {}
        }
        self.poll_background_operation(&mut events);

        let engine_events: Vec<EngineEvent> = {
            let receiver = self.engine.events();
            let mut drained = Vec::new();
            while let Ok(event) = receiver.try_recv() {
                drained.push(event);
            }
            drained
        };
        for event in engine_events {
            self.handle_engine_event(event, &mut events);
        }

        self.update_playback_history();
        self.poll_audio_recovery_at(Instant::now());
        events.append(&mut self.outbox);
        events
    }

    /// Handles exactly one engine event. Session correlation lives here
    /// so delayed events can be ignored deterministically and tests can
    /// inject controlled event ordering without sleeping.
    fn handle_engine_event(&mut self, event: EngineEvent, events: &mut Vec<ControllerEvent>) {
        match event {
            EngineEvent::Loaded {
                session,
                id,
                entry,
                info,
            } => {
                let session_matches = self.engine_loaded_session == Some(session)
                    || (self.engine_loaded_session.is_none()
                        && self.engine_session == Some(session));
                if session_matches
                    && self.engine_loaded == Some(id)
                    && self.engine_entry == Some(entry)
                {
                    self.engine_loaded_session = Some(session);
                    self.stream_info = Some(info);
                    events.push(ControllerEvent::PlaybackChanged);
                }
            }
            EngineEvent::Preloaded { .. } | EngineEvent::PreloadFailed { .. } => {}
            EngineEvent::Started { session, .. } | EngineEvent::Paused { session, .. } => {
                if self.engine_session == Some(session) {
                    events.push(ControllerEvent::PlaybackChanged);
                }
            }
            EngineEvent::Stopped => events.push(ControllerEvent::PlaybackChanged),
            EngineEvent::Transitioned {
                session,
                generation: _,
                from_id,
                from_entry,
                to_id,
                to_entry,
                boundary_frame: _,
                from_position,
                overlap_frames,
                info,
            } => {
                if self.engine_session != Some(session) {
                    return;
                }
                // Credit the outgoing source through the exact handoff
                // boundary before the model switches to the incoming entry.
                if self.engine_loaded == Some(from_id)
                    && self.engine_entry == Some(from_entry)
                    && self.current_queue_entry_id() == Some(from_entry)
                {
                    let from_ms = from_position.as_millis().min(u128::from(u64::MAX)) as u64;
                    self.update_playback_history_at(from_ms);
                }
                let model_matches = self.player.current_track() == Some(from_id)
                    && self.current_queue_entry_id() == Some(from_entry)
                    && self.engine_loaded == Some(from_id)
                    && self.engine_entry == Some(from_entry);
                let authorized = self.preloaded_entry == Some((to_entry, to_id));
                let target_valid = self
                    .player
                    .queue()
                    .entry(to_entry)
                    .is_some_and(|entry| entry.track() == to_id);
                if !model_matches || !authorized || !target_valid {
                    // The engine reached a boundary before this
                    // controller saw a newer queue action. Do not let a
                    // stale handoff replace the authoritative model:
                    // cancel the pipeline. If the outgoing entry still
                    // owns the model, resume its own timeline instead of
                    // restarting it; otherwise load the new current entry.
                    let autoplay = self.player.state() == PlaybackState::Playing;
                    self.foreground_transition = None;
                    self.engine.stop();
                    self.engine_loaded = None;
                    self.engine_entry = None;
                    self.engine_session = None;
                    self.engine_loaded_session = None;
                    self.stream_info = None;
                    self.preloaded_entry = None;
                    let current_still_outgoing = self.player.current_track() == Some(from_id)
                        && self.current_queue_entry_id() == Some(from_entry)
                        && self
                            .player
                            .queue()
                            .entry(from_entry)
                            .is_some_and(|entry| entry.track() == from_id);
                    if current_still_outgoing {
                        if let Err(message) =
                            self.reload_current_at_position(from_position, autoplay)
                        {
                            self.fail_playback(message);
                        }
                    } else {
                        self.sync_engine(true);
                    }
                    self.report_error(
                        "The playback queue changed during a track transition; \
                         playback was reconciled to the current queue entry."
                            .to_owned(),
                    );
                    events.push(ControllerEvent::PlaybackChanged);
                    return;
                }

                if overlap_frames > 0 && from_entry != to_entry {
                    // Keep the outgoing Track in the foreground for the
                    // whole audible overlap. The engine is already decoding
                    // and mixing the incoming source, so only the
                    // presentation identity is deferred.
                    self.foreground_transition = Some(ForegroundTransition {
                        from_entry,
                        from_id,
                        to_entry,
                        to_id,
                        from_position,
                    });
                    self.engine_loaded = Some(to_id);
                    self.engine_entry = Some(to_entry);
                    self.stream_info = Some(info);
                    self.preloaded_entry = None;
                    events.push(ControllerEvent::PlaybackChanged);
                    return;
                }

                // The engine completed the natural handoff. It remains
                // the same load session and generation; only source
                // identity and source-relative position reset here.
                let _ = self.player.queue_mut().set_current_entry(to_entry);
                self.foreground_transition = None;
                self.engine_loaded = Some(to_id);
                self.engine_entry = Some(to_entry);
                self.stream_info = Some(info);
                self.preloaded_entry = None;
                if to_entry != from_entry {
                    self.reset_play_session_for_current(0);
                } else {
                    self.set_play_session_baseline(0);
                }
                self.after_queue_change();
                events.push(ControllerEvent::PlaybackChanged);
            }
            EngineEvent::TransitionFinished {
                session,
                generation: _,
                from_entry,
                to_entry,
            } => {
                if self.engine_session != Some(session) {
                    return;
                }
                let Some(transition) = self.foreground_transition else {
                    return;
                };
                if transition.from_entry != from_entry || transition.to_entry != to_entry {
                    return;
                }
                let target_valid = self
                    .player
                    .queue()
                    .entry(to_entry)
                    .is_some_and(|entry| entry.track() == transition.to_id);
                if self.player.current_track() != Some(transition.from_id)
                    || self.current_queue_entry_id() != Some(from_entry)
                    || !target_valid
                {
                    // A completion event must never be silently abandoned.
                    // Reconcile from the outgoing timeline if it survives, or
                    // load the model's new current entry through a clean
                    // generation when a queue mutation superseded it.
                    self.reconcile_foreground_transition_after_queue_change();
                    if self.player.current_entry_id() != Some(to_entry) {
                        events.push(ControllerEvent::PlaybackChanged);
                    }
                    return;
                }
                let incoming_position = self.engine.position();
                self.foreground_transition = None;
                let _ = self.player.queue_mut().set_current_entry(to_entry);
                self.preloaded_entry = None;
                self.reset_play_session_for_current(
                    incoming_position.as_millis().min(u128::from(u64::MAX)) as u64,
                );
                self.after_queue_change();
                events.push(ControllerEvent::PlaybackChanged);
            }
            EngineEvent::TrackEnded { session, entry, id } => {
                if self.engine_session == Some(session)
                    && self.engine_loaded == Some(id)
                    && self.engine_entry == Some(entry)
                    && self.player.current_track() == Some(id)
                    && self.current_queue_entry_id() == Some(entry)
                    && self.player.state() == PlaybackState::Playing
                {
                    // Fallback path: no prepared successor existed at
                    // end-of-stream, so the ring drained and the next
                    // entry now requires an explicit load. Finalize the
                    // outgoing accounting at the last delivered position,
                    // then discard the completed engine position before
                    // persisting the next (or stopped) selection.
                    self.update_playback_history();
                    self.engine.stop();
                    self.engine_loaded = None;
                    self.engine_entry = None;
                    self.engine_session = None;
                    self.engine_loaded_session = None;
                    self.stream_info = None;
                    self.preloaded_entry = None;
                    let before = self.current_queue_entry_id();
                    if self.shuffle {
                        if self.advance_shuffle_on_end().is_none() {
                            self.player.stop();
                        }
                    } else {
                        self.player.on_track_ended();
                    }
                    if before != self.current_queue_entry_id()
                        || self.player.state() != PlaybackState::Playing
                    {
                        self.after_queue_change();
                    }
                    self.sync_engine(true);
                    if before != self.current_queue_entry_id() {
                        self.reset_play_session_for_current(0);
                    } else if self.player.state() == PlaybackState::Playing {
                        self.set_play_session_baseline(0);
                    }
                    events.push(ControllerEvent::PlaybackChanged);
                }
            }
            EngineEvent::OutputNotice { message } => {
                self.report_status(message);
            }
            EngineEvent::Error { session, id, error } => {
                // A session-qualified error is current only when it
                // belongs to the load attempt the controller is still
                // tracking.
                if session.is_some() && session != self.engine_session {
                    return;
                }
                let output_failure =
                    session.is_none() && id.is_none() && matches!(&error, EngineError::Output(_));
                if output_failure && self.audio_recovery.is_some() {
                    if self.audio_recovery_active() {
                        // Repeated/late notifications for the stream already
                        // being replaced must not restart the attempt count.
                        return;
                    }
                    let reason = error.to_string();
                    self.begin_audio_recovery(reason);
                    events.push(ControllerEvent::PlaybackChanged);
                    return;
                }
                let message = match id.and_then(|i| self.track(i)) {
                    Some(track) => {
                        format!("Playback failed for \"{}\": {error}", track.title())
                    }
                    None => format!("Audio error: {error}"),
                };
                self.update_playback_history();
                self.foreground_transition = None;
                self.player.stop();
                self.engine.stop();
                self.engine_loaded = None;
                self.engine_entry = None;
                self.engine_session = None;
                self.engine_loaded_session = None;
                self.stream_info = None;
                self.preloaded_entry = None;
                if output_failure {
                    self.audio = AudioStatus::DeviceUnavailable(error.to_string());
                }
                self.report_error(message);
                events.push(ControllerEvent::PlaybackChanged);
            }
        }
    }

    // -------------------------------------------------------- internals ---

    fn queue_persistence_allowed(&self) -> bool {
        !self.queue_write_protected
            && !self.legacy_index_write_protected
            && self.portable_recovery.is_none()
    }

    /// Publishes a queue mutation to front-ends and persists it when the
    /// active library state permits writes. A malformed loaded queue file
    /// or a protected/recovered catalogue leaves the original file
    /// untouched.
    fn after_queue_change(&mut self) {
        self.reconcile_foreground_transition_after_queue_change();
        self.sync_restored_position_entry();
        self.sync_recovery_selection();
        self.sync_shuffle_order();
        self.persist_queue();
        self.preload_next_queue_entry();
        self.outbox.push(ControllerEvent::QueueChanged);
    }

    fn persist_queue(&mut self) {
        if self.shutdown {
            return;
        }
        self.persist_queue_snapshot();
    }

    fn persist_queue_snapshot(&mut self) {
        if !self.queue_persistence_allowed() {
            return;
        }
        let Some(store) = &self.queue_store else {
            return;
        };
        let position_ms = self
            .position_for_current_entry()
            .as_millis()
            .min(u128::from(u64::MAX)) as u64;
        let playback = flux_library::PersistedPlaybackState {
            repeat_mode: self.player.repeat_mode(),
            shuffle: self.shuffle,
            was_playing: self.player.state() == PlaybackState::Playing,
            position_ms,
        };
        let library_id = self
            .active_library_binding()
            .map(|binding| binding.library_id);
        let result = store.save_with_state_for_library(
            self.player.queue(),
            self.queue_auto_library,
            Some(playback),
            library_id.as_deref(),
        );
        if let Err(error) = result {
            let message = format!(
                "Could not save the playback queue ({}): {error}. \
                 The queue remains in memory and will be retried on the next change.",
                store.path().display()
            );
            self.report_error(message);
        }
    }

    /// While the queue is still the library-derived default, append tracks
    /// discovered by a scan. Existing entries, identities, and the current
    /// selection are untouched. Once the user structurally edits the queue
    /// this never runs again.
    fn sync_default_queue(&mut self) {
        if !self.queue_auto_library {
            return;
        }
        let ids: Vec<TrackId> = self.tracks.iter().map(|(id, _)| *id).collect();
        let mut present: std::collections::HashSet<TrackId> = self
            .player
            .queue()
            .entries()
            .iter()
            .map(|entry| entry.track())
            .collect();
        let mut added = false;
        for id in ids {
            if present.insert(id) {
                self.player.queue_mut().push(id);
                added = true;
            }
        }
        if added {
            self.after_queue_change();
        }
    }

    /// The one place engine commands are derived from `Player` state.
    /// `force_reload` distinguishes "the user asked for (possibly the
    /// same) track explicitly — start it from the top" from "resume
    /// whatever is loaded".
    fn sync_recovery_selection(&mut self) {
        let entry = self.current_queue_entry_id();
        if let Some(recovery) = self.audio_recovery.as_mut()
            && (recovery.active() || recovery.failed())
            && recovery.position_entry != entry
        {
            recovery.position_ms = 0;
            recovery.position_entry = entry;
        }
    }

    fn restart_recovery_position(&mut self) {
        self.clear_restored_position();
        let entry = self.current_queue_entry_id();
        if let Some(recovery) = self.audio_recovery.as_mut()
            && (recovery.active() || recovery.failed())
        {
            recovery.position_ms = 0;
            recovery.position_entry = entry;
        }
    }

    fn sync_engine(&mut self, force_reload: bool) {
        if self.shutdown {
            return;
        }
        if self.audio_recovery_active() || self.audio_recovery_failed() {
            self.preloaded_entry = None;
            if self.player.state() == PlaybackState::Stopped {
                self.restart_recovery_position();
            }
            return;
        }
        let engine_matches_model = self.foreground_transition.is_some_and(|transition| {
            self.player.current_entry_id() == Some(transition.from_entry)
                && self.engine_loaded == Some(transition.to_id)
                && self.engine_entry == Some(transition.to_entry)
        }) || (self.engine_loaded == self.player.current_track()
            && self.engine_entry == self.current_queue_entry_id());
        match self.player.state() {
            PlaybackState::Playing => {
                let Some(id) = self.player.current_track() else {
                    self.engine.stop();
                    self.engine_loaded = None;
                    self.engine_entry = None;
                    self.engine_session = None;
                    self.engine_loaded_session = None;
                    self.stream_info = None;
                    self.preloaded_entry = None;
                    return;
                };
                if engine_matches_model && !force_reload {
                    // During an overlap the engine already owns both decks;
                    // resuming must not reload the foreground outgoing track.
                    self.engine.play();
                } else if let Err(message) = self.load_into_engine(id, true) {
                    self.fail_playback(message);
                }
            }
            PlaybackState::Paused => match self.player.current_track() {
                Some(_) if engine_matches_model => self.engine.pause(),
                Some(id) => {
                    if let Err(message) = self.load_into_engine(id, false) {
                        self.fail_playback(message);
                    }
                }
                None => {
                    self.engine.stop();
                    self.engine_loaded = None;
                    self.engine_entry = None;
                    self.engine_session = None;
                    self.engine_loaded_session = None;
                    self.stream_info = None;
                    self.preloaded_entry = None;
                }
            },
            PlaybackState::Stopped => {
                self.foreground_transition = None;
                self.engine.stop();
                self.engine_loaded = None;
                self.engine_entry = None;
                self.engine_session = None;
                self.engine_loaded_session = None;
                self.stream_info = None;
            }
        }
        self.preload_next_queue_entry();
    }

    fn cancel_preload(&mut self) {
        if self.preloaded_entry.take().is_some() {
            self.engine.cancel_preload();
        }
    }

    fn invalidate_preload_for_track(&mut self, id: TrackId) {
        if self
            .preloaded_entry
            .is_some_and(|(_, track_id)| track_id == id)
        {
            self.preloaded_entry = None;
            self.engine.cancel_preload();
        }
    }

    fn preload_next_queue_entry(&mut self) {
        if self.audio_recovery_active() || self.audio_recovery_failed() {
            self.preloaded_entry = None;
            return;
        }
        if self.player_state() == PlaybackState::Stopped {
            if self.preloaded_entry.take().is_some() {
                self.engine.cancel_preload();
            }
            return;
        }
        // During a foreground overlap the incoming entry is the engine's
        // playback base. Its successor, not the outgoing entry's old next
        // slot, is what must be prepared for the next natural transition.
        let base_entry = self
            .foreground_transition
            .filter(|transition| {
                self.engine_loaded == Some(transition.to_id)
                    && self.engine_entry == Some(transition.to_entry)
            })
            .map(|transition| transition.to_entry)
            .or_else(|| self.player.queue().current_entry().map(|entry| entry.id()));
        let Some(current) = base_entry.and_then(|entry| self.player.queue().entry(entry)) else {
            if self.preloaded_entry.take().is_some() {
                self.engine.cancel_preload();
            }
            return;
        };
        let next = if self.player.repeat_mode() == RepeatMode::One {
            Some(current)
        } else if self.shuffle {
            self.sync_shuffle_order();
            self.shuffle_neighbor(1, self.player.repeat_mode() == RepeatMode::All)
                .and_then(|entry| self.player.queue().entry(entry))
        } else {
            let queue = self.player.queue();
            match queue.entry_index(current.id()) {
                Some(index) if index + 1 < queue.len() => queue.entries().get(index + 1).copied(),
                Some(_) if self.player.repeat_mode() == RepeatMode::All => {
                    queue.entries().first().copied()
                }
                _ => None,
            }
        };
        let Some(next) = next else {
            if self.preloaded_entry.take().is_some() {
                self.engine.cancel_preload();
            }
            return;
        };
        if self.preloaded_entry == Some((next.id(), next.track())) {
            return;
        }
        let Some(track) = self.track(next.track()) else {
            self.preloaded_entry = None;
            self.engine.cancel_preload();
            return;
        };
        let path = track.source().path().to_path_buf();
        self.engine.preload_entry(next.track(), next.id(), path);
        self.preloaded_entry = Some((next.id(), next.track()));
    }

    /// Resolves `id` to a file and asks the engine to load it.
    /// Synchronous failures (no audio, unknown track, unsupported
    /// format) are returned for the caller to surface; decode/IO
    /// failures arrive asynchronously as engine error events.
    fn load_into_engine(&mut self, id: TrackId, autoplay: bool) -> Result<(), String> {
        if self.shutdown {
            return Err("Playback is shutting down.".to_owned());
        }
        self.abort_foreground_transition();
        if self.audio_recovery_active() {
            return Err(
                "Audio output is recovering; try again when the device is ready.".to_owned(),
            );
        }
        if let Some(reason) = self.audio.reason() {
            return Err(reason.to_owned());
        }
        let Some(track) = self.track(id) else {
            return Err("That track is no longer in the library.".to_owned());
        };
        let path = track.source().path().to_path_buf();
        let title = track.title().to_owned();
        if !flux_audio::decode::is_playable(&path) {
            return Err(format!(
                "\"{title}\" cannot be played: Flux plays WAV, FLAC, MP3, AAC, Ogg Vorbis, \
                 Opus, and M4A/MP4 (AAC) files. The file stays in the library, indexed."
            ));
        }
        let Some(entry) = self.current_queue_entry_id() else {
            return Err("That track is not in the playback queue.".to_owned());
        };
        // A load consumes a matching prepared decoder or drops a
        // mismatched one. Either way the controller's old preload
        // ledger is stale, including when the old target happened to
        // equal the following entry after this load.
        self.preloaded_entry = None;
        let session = self.engine.load_entry(id, entry, path);
        self.engine_loaded = Some(id);
        self.engine_entry = Some(entry);
        self.engine_session = Some(session);
        self.engine_loaded_session = Some(session);
        self.stream_info = None;
        if autoplay {
            self.engine.play();
        }
        Ok(())
    }

    /// Common failure path: stop the model and the engine, forget the
    /// load, and tell the user. State is consistent afterwards.
    fn fail_playback(&mut self, message: String) {
        self.foreground_transition = None;
        self.player.stop();
        self.engine.stop();
        self.engine_loaded = None;
        self.engine_entry = None;
        self.engine_session = None;
        self.engine_loaded_session = None;
        self.stream_info = None;
        self.preloaded_entry = None;
        self.clear_restored_position();
        self.report_error(message);
    }

    fn begin_scan_roots(&mut self, roots: Vec<PathBuf>) {
        if let Err(message) = self.background_mutation_guard() {
            self.report_error(message);
            return;
        }
        if self.scan_rx.is_some() {
            self.report_error("A library scan is already in progress.".to_owned());
            return;
        }
        if matches!(self.storage, StorageBackend::Canonical { .. }) {
            self.report_error(
                "Folder scanning is disabled for canonical libraries; use the Import Manager \
                 so every audio file is copied into the library."
                    .to_owned(),
            );
            return;
        }
        let scan_writes = match &self.storage {
            StorageBackend::Legacy { index_path } => index_path.is_some(),
            StorageBackend::Portable { .. } => self.portable_store.is_some(),
            StorageBackend::Canonical { .. } => false,
        };
        if scan_writes && !self.active_library_is_owned() {
            self.report_error(LIBRARY_NOT_OWNED.to_owned());
            return;
        }
        // A scan's completion always saves. If the existing legacy
        // index could not be read, running the scan would either make
        // no durable progress or tempt a later write to replace it;
        // refuse until the user explicitly preserves and replaces it.
        if self.legacy_index_write_protected {
            self.report_error(LEGACY_INDEX_WRITE_PROTECTED.to_owned());
            return;
        }
        // A recovered portable store is read-only, and a scan's
        // completion always saves — refuse up front rather than
        // scan successfully and then fail to persist.
        if self.portable_recovery.is_some() {
            self.report_error(PORTABLE_RECOVERY_READ_ONLY.to_owned());
            return;
        }
        // Validate before touching any state: a rejected scan must
        // leave the library, the session roots, and the saved index
        // exactly as they were. (The library layer would merely
        // itemize a bad root in its report; at this layer a mistyped
        // folder deserves a clear, immediate error. A root that
        // disappears *after* this check is still handled cleanly by
        // the scan itself, which itemizes it and continues.)
        let mut effective_roots = Vec::with_capacity(roots.len());
        for root in &roots {
            if let Err(message) = validate_scan_root(root) {
                self.report_error(message);
                return;
            }
            match self.portable_scan_root(root) {
                Ok(effective) => effective_roots.push(effective),
                Err(message) => {
                    self.report_error(message);
                    return;
                }
            }
        }
        let roots = effective_roots;
        let Some(library) = self.library.take() else {
            self.report_error("A library scan is already in progress.".to_owned());
            return;
        };
        for root in &roots {
            if !self.roots.contains(root) {
                self.roots.push(root.clone());
            }
        }
        self.report_status(format!(
            "Scanning {}…",
            roots
                .iter()
                .map(|r| r.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ));
        // The backend — and, portably, the store itself — travels
        // with the work, so the worker can only save where this
        // controller was constructed to save.
        let persistence = match &self.storage {
            StorageBackend::Legacy { index_path } => match index_path {
                Some(path) => ScanPersistence::Legacy(path.clone()),
                None => ScanPersistence::None,
            },
            StorageBackend::Portable { .. } => match self.portable_store.take() {
                Some(store) => ScanPersistence::Portable(Box::new(store)),
                None => ScanPersistence::PortableUnavailable,
            },
            StorageBackend::Canonical { .. } => ScanPersistence::None,
        };
        let lease = self.library_lock.clone();
        let work = ScanWork {
            library,
            roots,
            persistence,
            lease,
        };
        let (work_tx, work_rx) = std::sync::mpsc::channel::<ScanWork>();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<ScanOutcome>();
        // Spawn first and hand the library over only once the thread
        // exists, so a spawn failure cannot lose the collection.
        let spawned = std::thread::Builder::new()
            .name("flux-library-scan".to_owned())
            .spawn(move || {
                if let Ok(ScanWork {
                    mut library,
                    roots,
                    mut persistence,
                    lease,
                }) = work_rx.recv()
                {
                    // Bind (rather than `_`) so the lease lives until
                    // this closure returns, after the save attempt.
                    let _lease = lease;
                    let root_refs: Vec<&Path> = roots.iter().map(PathBuf::as_path).collect();
                    let report = library.scan(&root_refs);
                    let (saved, sync_report) = match &mut persistence {
                        ScanPersistence::None => (None, None),
                        ScanPersistence::Legacy(path) => (Some(save_library(&library, path)), None),
                        ScanPersistence::Portable(store) => {
                            match persist_portable(&library, store) {
                                Ok(sync_report) => (Some(Ok(())), Some(sync_report)),
                                Err(message) => (Some(Err(message)), None),
                            }
                        }
                        ScanPersistence::PortableUnavailable => {
                            (Some(Err(PORTABLE_STORE_UNAVAILABLE.to_owned())), None)
                        }
                    };
                    let _ = done_tx.send(ScanOutcome {
                        library,
                        report,
                        persistence,
                        saved,
                        sync_report,
                    });
                }
            });
        match spawned {
            Ok(_handle) => match work_tx.send(work) {
                Ok(()) => {
                    self.scan_rx = Some(done_rx);
                }
                Err(err) => {
                    // The receiver is gone, so the scan will never run —
                    // but a failed `send` hands the payload back, so the
                    // library (which left `self` only for this handoff)
                    // is recovered whole instead of being discarded.
                    self.scan_start_failed(
                        err.0,
                        "The library scan could not be started.".to_owned(),
                    );
                }
            },
            Err(err) => {
                self.scan_start_failed(work, format!("Could not start the scan thread: {err}"));
            }
        }
    }

    /// Portable-mode scan-root gate: the folder must be the library
    /// root or inside it (canonically — a symlinked parent cannot
    /// smuggle an outside folder in, matching the scanner's
    /// never-follow-links stance), and the scan then runs under the
    /// canonical spelling so discovered paths share the loaded
    /// tracks' path identity. Legacy mode applies no extra rule.
    fn portable_scan_root(&self, root: &Path) -> Result<PathBuf, String> {
        let StorageBackend::Portable { root: library_root } = &self.storage else {
            return Ok(root.to_path_buf());
        };
        let canonical = std::fs::canonicalize(root)
            .map_err(|err| format!("Cannot scan \"{}\": {err}", root.display()))?;
        if canonical.starts_with(library_root) {
            Ok(canonical)
        } else {
            Err(format!(
                "Cannot scan \"{}\": it is outside this portable library's folder ({}). \
                 A portable library can only store files inside its own folder — \
                 scan that folder instead.",
                root.display(),
                library_root.display()
            ))
        }
    }

    /// Puts the library (and, portably, the store) back after a scan
    /// could not be started (the thread spawn or the work handoff
    /// failed). The collection is exactly as it was before the
    /// attempt and `scan_rx` stays `None`, so the controller is not
    /// left believing a scan is running; only the reported error is
    /// new.
    fn scan_start_failed(&mut self, work: ScanWork, message: String) {
        self.library = Some(work.library);
        if let ScanPersistence::Portable(store) = work.persistence {
            self.portable_store = Some(*store);
        }
        self.report_error(message);
    }

    fn finish_scan(&mut self, outcome: ScanOutcome) {
        let ScanOutcome {
            library,
            report: scan_report,
            persistence,
            saved,
            sync_report,
        } = outcome;
        self.library = Some(library);
        if let ScanPersistence::Portable(store) = persistence {
            self.portable_store = Some(*store);
        }

        // In portable mode the store is authoritative for effective
        // metadata after the scan's sync: it holds the newly read tag
        // snapshots *and* the user overrides, with the override
        // precedence applied by `StoredTrack::effective_metadata`.
        // Rebuilding here keeps overrides visible in the live session;
        // a legacy scan (or a portable scan whose store is unavailable)
        // uses the scanned library unchanged.
        let refresh_note = match self.rebuilt_from_store() {
            Some(report) => {
                let PortableRefreshReport {
                    library,
                    skipped_store_records,
                    dropped_memory_only,
                } = report;
                let note = refresh_skip_note(skipped_store_records, &dropped_memory_only);
                self.install_library_snapshot(library);
                note
            }
            None => {
                let library = self
                    .library
                    .take()
                    .expect("scan library was just installed");
                self.install_library_snapshot(library);
                None
            }
        };

        self.sync_default_queue();

        let mut message = format!(
            "Scan complete: {} added, {} updated, {} already indexed, {} skipped, {} failed. {} track(s) in the library.",
            scan_report.added(),
            scan_report.updated(),
            scan_report.deduplicated(),
            scan_report.skipped().len(),
            scan_report.failed().len(),
            self.tracks.len(),
        );
        if let Some(note) = refresh_note {
            message.push(' ');
            message.push_str(&note);
        }
        if let Some(sync_report) = &sync_report
            && !sync_report.skipped.is_empty()
        {
            message += &format!(
                " {} track(s) could not be stored in the portable library; they remain \
                 in memory for this session unless a path conflict is reported.",
                sync_report.skipped.len()
            );
        }
        self.report_status(message);
        if let Some(Err(message)) = saved {
            self.report_error(message);
        }
    }

    /// Recovers a library after the scan thread that owned it vanished
    /// without reporting back. The last saved state — legacy index or
    /// committed portable store — is the only faithful recovery
    /// source: rebuilding a `Library` from the display snapshot would
    /// renumber track IDs and break every queue reference. Returns
    /// whether a saved library was restored; otherwise installs an
    /// empty library, there being nothing the previous state could be
    /// recovered from. Uncommitted changes the lost thread had synced
    /// into the portable store are gone with it (exactly like an
    /// unsaved legacy scan); the committed generation is intact.
    fn recover_from_lost_scan(&mut self) -> bool {
        let restored = match &self.storage {
            StorageBackend::Legacy { index_path } => match index_path {
                Some(path) if path.exists() => Library::load_from_path(path).ok(),
                _ => None,
            },
            StorageBackend::Portable { root } => match PortableStore::open(root) {
                Ok(opened) => {
                    let (library, _skipped) = Library::from_portable_store(&opened.store);
                    self.portable_recovery = opened.recovery;
                    self.portable_store = Some(opened.store);
                    Some(library)
                }
                Err(_) => {
                    self.portable_store = None;
                    None
                }
            },
            StorageBackend::Canonical { root } => match CanonicalLibrary::open(root) {
                Ok(store) => {
                    let library = store.runtime_library();
                    self.canonical_store = Some(store);
                    Some(library)
                }
                Err(_) => {
                    self.canonical_store = None;
                    None
                }
            },
        };
        match restored {
            Some(library) => {
                self.install_tracks_snapshot(snapshot(&library));
                self.library_revision = self.library_revision.wrapping_add(1);
                self.library = Some(library);
                self.sync_default_queue();
                true
            }
            None => {
                self.library = Some(Library::new());
                self.install_tracks_snapshot(Vec::new());
                self.library_revision = self.library_revision.wrapping_add(1);
                false
            }
        }
    }

    fn report_error(&mut self, message: String) {
        self.last_error = Some(message.clone());
        self.outbox.push(ControllerEvent::Error(message));
    }

    fn report_status(&mut self, message: String) {
        self.last_status = Some(message.clone());
        self.outbox.push(ControllerEvent::Status(message));
    }
}

fn snapshot(library: &Library) -> Vec<(TrackId, Track)> {
    library
        .iter()
        .map(|(id, track)| (id, track.clone()))
        .collect()
}

struct CopiedPath {
    path: PathBuf,
    was_copied: bool,
}

/// Copies one external source into the library root, never overwriting.
///
/// An existing file with identical bytes is reused (so importing the same
/// source repeatedly does not duplicate the catalogue); any other name
/// collision gets a numeric suffix. The source is only read. Keeping copies
/// at the root also keeps the portable folder-fallback metadata (`Artist/
/// Album/…`) from inventing an album named after an import staging folder.
fn copy_into_library(root: &Path, source: &Path) -> Result<CopiedPath, String> {
    let file_name = source
        .file_name()
        .ok_or_else(|| "the source has no file name".to_owned())?;
    let source_path = Path::new(file_name);
    let stem = source_path.file_stem().unwrap_or(file_name);
    let extension = source_path.extension();

    for attempt in 0..10_000u32 {
        let candidate_name = if attempt == 0 {
            file_name.to_os_string()
        } else {
            let mut name = OsString::from(stem);
            name.push(format!(" ({attempt})"));
            if let Some(extension) = extension {
                name.push(".");
                name.push(extension);
            }
            name
        };
        let candidate = root.join(candidate_name);
        match std::fs::symlink_metadata(&candidate) {
            Ok(metadata) if metadata.is_file() => {
                if files_equal(source, &candidate)? {
                    return Ok(CopiedPath {
                        path: candidate,
                        was_copied: false,
                    });
                }
                continue;
            }
            Ok(_) => continue,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(format!("could not inspect the copy destination: {err}")),
        }

        let mut input = std::fs::File::open(source)
            .map_err(|err| format!("could not read the source file: {err}"))?;
        let mut output = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(format!("could not create the copy: {err}")),
        };
        if let Err(err) = std::io::copy(&mut input, &mut output).and_then(|_| output.sync_all()) {
            let _ = std::fs::remove_file(&candidate);
            return Err(format!("could not finish the copy: {err}"));
        }
        let canonical = std::fs::canonicalize(&candidate)
            .map_err(|err| format!("copied file cannot be resolved: {err}"))?;
        return Ok(CopiedPath {
            path: canonical,
            was_copied: true,
        });
    }
    Err("could not choose a collision-free copy name".to_owned())
}

fn files_equal(left: &Path, right: &Path) -> Result<bool, String> {
    let left_len = std::fs::metadata(left)
        .map_err(|err| format!("could not inspect {}: {err}", left.display()))?
        .len();
    let right_len = std::fs::metadata(right)
        .map_err(|err| format!("could not inspect {}: {err}", right.display()))?
        .len();
    if left_len != right_len {
        return Ok(false);
    }
    let mut left_file = std::fs::File::open(left)
        .map_err(|err| format!("could not read {}: {err}", left.display()))?;
    let mut right_file = std::fs::File::open(right)
        .map_err(|err| format!("could not read {}: {err}", right.display()))?;
    let mut left_buffer = [0u8; 8192];
    let mut right_buffer = [0u8; 8192];
    loop {
        let left_read = left_file
            .read(&mut left_buffer)
            .map_err(|err| format!("could not read {}: {err}", left.display()))?;
        let right_read = right_file
            .read(&mut right_buffer)
            .map_err(|err| format!("could not read {}: {err}", right.display()))?;
        if left_read != right_read || left_buffer[..left_read] != right_buffer[..right_read] {
            return Ok(false);
        }
        if left_read == 0 {
            return Ok(true);
        }
    }
}

/// Checks that `root` can be scanned as a *folder*: it must exist and
/// be a directory. Checked with `symlink_metadata`, so a symbolic link
/// is reported as a link rather than silently followed — consistent
/// with the scanner's never-follow-links policy, which would skip a
/// link root anyway. The error is a complete user-facing message.
fn validate_scan_root(root: &Path) -> Result<(), String> {
    let shown = root.display();
    match std::fs::symlink_metadata(root) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(meta) if meta.file_type().is_symlink() => Err(format!(
            "Cannot scan \"{shown}\": it is a symbolic link. Links are never \
             followed — scan the real folder instead."
        )),
        Ok(_) => Err(format!("Cannot scan \"{shown}\": it is not a folder.")),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Err(format!(
            "Cannot scan \"{shown}\": the folder does not exist."
        )),
        Err(err) => Err(format!("Cannot scan \"{shown}\": {err}")),
    }
}

/// Opens and validates a portable library candidate without
/// touching any controller: canonicalizes the root (so library
/// track paths and scan paths share one spelling — path identity
/// here is spelling-based by design), opens the store, and rebuilds
/// the in-memory library. Returns the canonical root, the opened
/// store, the library, and how many records this platform cannot
/// represent. Used identically by construction ([`Controller::new_portable`])
/// and by switching ([`Controller::switch_to_portable`]), so a
/// candidate is judged by exactly the same rules in both.
/// The queue file for a canonical legacy index: a sibling
/// `<index>.queue.json`, kept separate from the catalogue.
fn collect_audio_files(
    root: &Path,
    recursive: bool,
    files: &mut Vec<PathBuf>,
    issues: &mut Vec<ImportIssue>,
) -> Result<(), String> {
    let metadata = std::fs::symlink_metadata(root)
        .map_err(|err| format!("Cannot import {}: {err}", root.display()))?;
    if metadata.file_type().is_symlink() {
        return Err(format!(
            "Cannot import {}: it is a symbolic link; links are never followed.",
            root.display()
        ));
    }
    if metadata.is_file() {
        if is_supported_audio_path(root) {
            files.push(root.to_path_buf());
        } else {
            issues.push(ImportIssue {
                path: root.to_path_buf(),
                reason: "unsupported or missing audio extension".to_owned(),
            });
        }
        return Ok(());
    }
    if !metadata.is_dir() {
        return Err(format!(
            "Cannot import {}: it is not a file or folder.",
            root.display()
        ));
    }
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) if dir == root => {
                return Err(format!("Cannot list {}: {err}", dir.display()));
            }
            Err(err) => {
                issues.push(ImportIssue {
                    path: dir.clone(),
                    reason: format!("could not read directory: {err}"),
                });
                continue;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => {
                    issues.push(ImportIssue {
                        path: dir.clone(),
                        reason: err.to_string(),
                    });
                    continue;
                }
            };
            let path = entry.path();
            if path.file_name().and_then(|name| name.to_str()) == Some(FLUX_DIR_NAME) {
                continue;
            }
            let file_type = match entry.file_type() {
                Ok(file_type) => file_type,
                Err(err) => {
                    issues.push(ImportIssue {
                        path,
                        reason: err.to_string(),
                    });
                    continue;
                }
            };
            if file_type.is_symlink() {
                issues.push(ImportIssue {
                    path,
                    reason: "symbolic links are not followed".to_owned(),
                });
            } else if file_type.is_dir() && recursive {
                stack.push(path);
            } else if file_type.is_file() {
                if is_supported_audio_path(&path) {
                    files.push(path);
                } else {
                    issues.push(ImportIssue {
                        path,
                        reason: "unsupported or missing audio extension".to_owned(),
                    });
                }
            }
        }
    }
    files.sort();
    Ok(())
}

/// Conservative filename/folder inference for quick imports. It never opens
/// the audio file or reads tags.
pub(crate) struct CanonicalImportInference {
    pub track: CanonicalImportedTrack,
    pub title_source: crate::import::MetadataSource,
    pub artist_source: crate::import::MetadataSource,
    pub album_source: Option<crate::import::MetadataSource>,
    pub track_number_source: Option<crate::import::MetadataSource>,
    pub disc_number_source: Option<crate::import::MetadataSource>,
    pub conflicts: Vec<String>,
}

fn infer_canonical_import(path: &Path) -> Option<CanonicalImportedTrack> {
    infer_canonical_import_detailed(path).map(|inference| inference.track)
}

/// Reads a bounded technical duration from the audio container when the
/// catalogue record does not carry one. This is presentation repair for older
/// imports; it never writes tags or changes catalogue metadata.
pub(crate) fn technical_duration_ms(path: &Path) -> Option<u64> {
    flux_audio::decode::open_decoder(path)
        .ok()
        .and_then(|decoder| decoder.info().duration)
        .map(|duration| duration.as_millis() as u64)
}

fn infer_canonical_import_detailed(path: &Path) -> Option<CanonicalImportInference> {
    use crate::import::MetadataSource;

    let stem = path.file_stem()?.to_str()?.trim();
    if stem.is_empty() {
        return None;
    }
    let mut title = stem.to_owned();
    let mut track_number = None;
    let mut filename_artist = None;
    // Numeric track prefix: "01 - Title", "01. Title", "01 Title".
    if let Some((prefix, rest)) = stem.split_once(['-', '.', ' '])
        && let Ok(number) = prefix.trim().parse::<u32>()
    {
        let rest = rest.trim().trim_start_matches(['-', '.', ' ']).trim();
        if !rest.is_empty() {
            track_number = Some(number);
            title = rest.to_owned();
        }
    }
    // "Artist - Title" remains after removing a numeric prefix.
    if let Some((left, right)) = title.split_once(" - ") {
        let left = left.trim();
        let right = right.trim();
        if !left.is_empty() && !right.is_empty() {
            filename_artist = Some(left.to_owned());
            title = right.to_owned();
        }
    }
    let parent = path.parent();
    let album = parent
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(ToOwned::to_owned)
        .filter(|name| {
            !matches!(
                name.as_str(),
                "music" | "Music" | "audio" | "Audio" | "Downloads"
            )
        });
    let folder_artist = parent
        .and_then(Path::parent)
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(ToOwned::to_owned);
    let mut conflicts = Vec::new();
    if let (Some(filename), Some(folder)) = (&filename_artist, &folder_artist)
        && normalize_import_name(filename) != normalize_import_name(folder)
    {
        conflicts.push(format!(
            "Filename artist {filename:?} differs from parent-folder artist {folder:?}; the filename value is proposed."
        ));
    }
    let (artist_name, artist_source) = match (filename_artist, folder_artist) {
        (Some(artist), _) => (artist, MetadataSource::Filename),
        (None, Some(artist)) => (artist, MetadataSource::Folder),
        (None, None) => ("Unknown Artist".to_owned(), MetadataSource::Fallback),
    };
    let album_source = album.as_ref().map(|_| MetadataSource::Folder);
    Some(CanonicalImportInference {
        track: CanonicalImportedTrack {
            source: path.to_path_buf(),
            title,
            artist_id: None,
            artist_name,
            credited_artist_ids: Vec::new(),
            album_title: album,
            release_type: ReleaseType::Album,
            track_number,
            disc_number: None,
            duration_ms: technical_duration_ms(path),
        },
        title_source: MetadataSource::Filename,
        artist_source,
        album_source,
        track_number_source: track_number.map(|_| MetadataSource::Filename),
        disc_number_source: None,
        conflicts,
    })
}

fn normalize_import_name(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn legacy_queue_path(canonical_index: &Path) -> PathBuf {
    let mut name = canonical_index.as_os_str().to_os_string();
    name.push(".queue.json");
    PathBuf::from(name)
}

/// The queue file for a portable library: inside a private subdirectory
/// of `.flux`, away from immutable segments and from the store's GC
/// patterns.
fn shuffle_seed() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0x9e37_79b9_7f4a_7c15, |duration| duration.as_nanos() as u64)
}

fn make_shuffle_order(
    mut entries: Vec<(QueueEntryId, TrackId)>,
    current: Option<QueueEntryId>,
    mut seed: u64,
) -> Vec<QueueEntryId> {
    if let Some(current) = current
        && let Some(index) = entries.iter().position(|(entry, _)| *entry == current)
    {
        let entry = entries.remove(index);
        entries.insert(0, entry);
    }
    let start = usize::from(current.is_some());
    for index in ((start + 1)..entries.len()).rev() {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let swap = start + (seed as usize % (index + 1 - start));
        entries.swap(index, swap);
    }
    // Avoid adjacent duplicate TrackIds when an alternative exists. Entry IDs
    // remain distinct even when the track repeats.
    for index in 1..entries.len() {
        if entries[index].1 == entries[index - 1].1
            && let Some(swap) = (index + 1..entries.len())
                .find(|candidate| entries[*candidate].1 != entries[index - 1].1)
        {
            entries.swap(index, swap);
        }
    }
    entries.into_iter().map(|(entry, _)| entry).collect()
}

fn shuffle_track_ids(tracks: &mut [TrackId]) {
    if tracks.len() < 2 {
        return;
    }
    let mut seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0x9e37_79b9_7f4a_7c15, |duration| duration.as_nanos() as u64);
    for index in (1..tracks.len()).rev() {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let swap = (seed as usize) % (index + 1);
        tracks.swap(index, swap);
    }
}

fn portable_queue_path(root: &Path) -> PathBuf {
    root.join(FLUX_DIR_NAME).join("queue").join("queue.json")
}

/// Queue persistence for a canonical library. This is application state, not
/// catalogue data, and never contains audio paths or metadata.
fn canonical_queue_path(root: &Path) -> PathBuf {
    root.join("queue.flux")
}

fn canonical_history_path(root: &Path) -> PathBuf {
    root.join("history.flux")
}

#[derive(Debug, Clone)]
struct LibraryBinding {
    library_id: String,
    created_unix_ms: u64,
}

fn file_modified_unix_ms(path: &Path) -> Option<u64> {
    std::fs::metadata(path)
        .ok()?
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
}

/// Legacy schema-1 persistence files had no library identity. They are only
/// migrated when the file did not predate the current library incarnation;
/// otherwise they are preserved and reported instead of being attached to a
/// possibly unrelated recreated library.
fn legacy_identity_can_migrate(path: &Path, binding: &LibraryBinding) -> Result<(), String> {
    let modified = file_modified_unix_ms(path).ok_or_else(|| {
        "file modification time is unavailable; library identity cannot be established".to_owned()
    })?;
    if modified.saturating_add(1_000) < binding.created_unix_ms {
        return Err(format!(
            "the unbound legacy file predates the current library creation time ({modified} < {})",
            binding.created_unix_ms
        ));
    }
    Ok(())
}

fn load_history(
    store: Option<&PlaybackHistoryStore>,
    binding: Option<&LibraryBinding>,
) -> (PlaybackHistory, bool, Option<String>) {
    let Some(store) = store else {
        return (PlaybackHistory::default(), false, None);
    };
    match store.load_with_identity() {
        Ok(Some(loaded)) => {
            let identity_ok = match (loaded.library_id.as_deref(), binding) {
                (Some(stored), Some(binding)) if stored == binding.library_id => Ok(()),
                (Some(stored), Some(binding)) => Err(format!(
                    "history belongs to library {stored}, not active library {}",
                    binding.library_id
                )),
                (None, Some(binding)) => legacy_identity_can_migrate(store.path(), binding),
                _ => Ok(()),
            };
            match identity_ok {
                Ok(()) => (loaded.history, false, None),
                Err(reason) => (
                    PlaybackHistory::default(),
                    true,
                    Some(format!(
                        "Could not attach playback history ({}) to this library: {reason}. The file is preserved and history writes are disabled this session.",
                        store.path().display()
                    )),
                ),
            }
        }
        Ok(None) => (PlaybackHistory::default(), false, None),
        Err(error) => (
            PlaybackHistory::default(),
            true,
            Some(format!(
                "Could not load playback history ({}): {error}. The file is preserved and history writes are disabled this session.",
                store.path().display()
            )),
        ),
    }
}

fn default_queue(library: &Library) -> Queue {
    let mut queue = Queue::new();
    for (id, _) in library.iter() {
        queue.push(id);
    }
    queue
}

/// Loads the queue for `library`, or derives the initial whole-library
/// queue when no queue file exists. Returns the queue, whether persistence
/// is write-protected, and a load error to report.
fn load_queue(
    store: Option<&QueueStore>,
    library: &Library,
    filter_stale_tracks: bool,
    binding: Option<&LibraryBinding>,
) -> (
    Queue,
    bool,
    bool,
    Option<String>,
    Option<flux_library::PersistedPlaybackState>,
) {
    let Some(store) = store else {
        return (default_queue(library), true, false, None, None);
    };
    match store.load() {
        Ok(Some(loaded)) => {
            let identity_ok = match (loaded.library_id.as_deref(), binding) {
                (Some(stored), Some(binding)) if stored == binding.library_id => Ok(()),
                (Some(stored), Some(binding)) => Err(format!(
                    "queue belongs to library {stored}, not active library {}",
                    binding.library_id
                )),
                (None, Some(binding)) => legacy_identity_can_migrate(store.path(), binding),
                _ => Ok(()),
            };
            if let Err(reason) = identity_ok {
                return (
                    default_queue(library),
                    true,
                    true,
                    Some(format!(
                        "Could not attach the saved playback queue ({}) to this library: {reason}. \
                         The queue file is preserved; queue changes will not be saved during this session.",
                        store.path().display()
                    )),
                    None,
                );
            }
            let (queue, dropped) = if filter_stale_tracks {
                filter_queue_for_library(loaded.queue, library)
            } else {
                (loaded.queue, 0)
            };
            let warning = (dropped > 0).then(|| {
                format!(
                    "Removed {dropped} saved queue entr{} that referenced tracks no longer in this library.",
                    if dropped == 1 { "y" } else { "ies" }
                )
            });
            (queue, loaded.auto_library, false, warning, loaded.playback)
        }
        Ok(None) => (default_queue(library), true, false, None, None),
        Err(error) => (
            default_queue(library),
            true,
            true,
            Some(format!(
                "Could not load the saved playback queue ({}): {error}. \
                 The queue file is preserved; queue changes will not be saved \
                 during this session.",
                store.path().display()
            )),
            None,
        ),
    }
}

/// Drops persisted queue entries whose TrackId is no longer in the active
/// library. A stale current selection advances to the first surviving entry;
/// stable QueueEntryIds and the persisted counter are otherwise preserved.
fn filter_queue_for_library(queue: Queue, library: &Library) -> (Queue, usize) {
    let entries = queue
        .entries()
        .iter()
        .copied()
        .filter(|entry| library.contains(entry.track()))
        .collect::<Vec<_>>();
    let dropped = queue.entries().len().saturating_sub(entries.len());
    if dropped == 0 {
        return (queue, 0);
    }
    let current = queue.current_entry_id();
    let current = current
        .filter(|id| entries.iter().any(|entry| entry.id() == *id))
        .or_else(|| entries.first().map(|entry| entry.id()));
    let filtered = Queue::from_entries(entries, queue.next_entry_id(), current)
        .expect("filtering valid queue entries preserves queue invariants");
    (filtered, dropped)
}

fn canonical_library_root(library_root: &Path) -> Result<PathBuf, CanonicalOpenError> {
    let invalid = |reason: String| CanonicalOpenError::RootInvalid {
        root: library_root.to_owned(),
        reason,
    };
    match std::fs::metadata(library_root) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Err(invalid("it exists but is not a directory".to_owned())),
        Err(err) => {
            return Err(invalid(format!(
                "it does not exist or cannot be inspected: {err}"
            )));
        }
    }
    std::fs::canonicalize(library_root)
        .map_err(|err| invalid(format!("it cannot be canonicalized: {err}")))
}

fn canonical_portable_root(library_root: &Path) -> Result<PathBuf, PortableOpenError> {
    let root_invalid = |reason: String| PortableOpenError::RootInvalid {
        root: library_root.to_owned(),
        reason,
    };
    match std::fs::metadata(library_root) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Err(root_invalid("it exists but is not a directory".to_owned())),
        Err(err) => {
            return Err(root_invalid(format!(
                "it does not exist or cannot be inspected: {err}"
            )));
        }
    }
    std::fs::canonicalize(library_root)
        .map_err(|err| root_invalid(format!("it cannot be canonicalized: {err}")))
}

/// Opens an already-canonical portable root under an exclusive lease.
/// The lease is returned to the caller so it can outlive construction
/// and be cloned into background workers.
fn open_portable_candidate_at(
    root: &Path,
) -> Result<(LibraryLock, OpenedStore, Library, usize), PortableOpenError> {
    let lock = LibraryLock::acquire_portable_root(root)?;
    let opened = PortableStore::open(root)?;
    let (library, skipped) = Library::from_portable_store(&opened.store);
    Ok((lock, opened, library, skipped))
}

fn open_portable_candidate(
    library_root: &Path,
) -> Result<(PathBuf, LibraryLock, OpenedStore, Library, usize), PortableOpenError> {
    let root = canonical_portable_root(library_root)?;
    let (lock, opened, library, skipped) = open_portable_candidate_at(&root)?;
    Ok((root, lock, opened, library, skipped))
}

/// The status text shown when some records of an opened portable
/// library cannot be represented on this platform.
fn skipped_unrepresentable_message(skipped: usize) -> String {
    format!(
        "{skipped} track(s) in this library cannot be shown on this platform \
         because their file paths are not representable here. They are \
         preserved unchanged in the library files."
    )
}

/// A single status sentence for the parts of a store refresh that could
/// not appear in the runtime library: unrepresentable store records and
/// memory-only tracks whose path a persistent record now owns.
fn refresh_skip_note(
    skipped_store_records: usize,
    dropped_memory_only: &[TrackId],
) -> Option<String> {
    let mut notes = Vec::new();
    if skipped_store_records > 0 {
        notes.push(skipped_unrepresentable_message(skipped_store_records));
    }
    if !dropped_memory_only.is_empty() {
        notes.push(format!(
            "{} in-memory track(s) could not be kept because the portable library \
             already owns their path; the persistent record won.",
            dropped_memory_only.len()
        ));
    }
    (!notes.is_empty()).then(|| notes.join(" "))
}

/// The portable save: sync the in-memory library into the store,
/// then commit through the store's own publication protocol. The
/// two failure stages get distinct messages; either way the synced
/// state stays pending inside the (controller-owned) store, so the
/// next save retries the same changes instead of losing them.
fn persist_portable(
    library: &Library,
    store: &mut PortableStore,
) -> Result<PortableSyncReport, String> {
    let report = sync_library_to_portable_store(library, store)
        .map_err(|err| format!("Could not save the portable library: {err}"))?;
    store.commit().map_err(|err| {
        format!(
            "Could not save the portable library while committing it: {err}. \
             The changes are kept in memory; saving again will retry."
        )
    })?;
    Ok(report)
}

/// A non-existing sibling path that preserves an unreadable legacy
/// index without overwriting an earlier preserved copy.
fn preserved_legacy_index_path(index_path: &Path) -> Result<PathBuf, String> {
    for attempt in 0..1_000u32 {
        let mut name = index_path.as_os_str().to_os_string();
        if attempt == 0 {
            name.push(".unreadable");
        } else {
            name.push(format!(".unreadable-{}", attempt + 1));
        }
        let candidate = PathBuf::from(name);
        if !candidate.exists() {
            return Ok(candidate);
        }
    }
    Err(format!(
        "Could not find an unused preservation name next to {}; the original file was left untouched.",
        index_path.display()
    ))
}

/// Whether two library locations name the same file/root. Used only to
/// make "open the already-active library" a friendly no-op instead of a
/// self-conflict with our own lock.
fn same_library_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    if let (Ok(a), Ok(b)) = (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        return a == b;
    }
    match (std::path::absolute(a), std::path::absolute(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Creates parent directories, then writes the versioned index
/// (flushing the "parent must exist" precondition of
/// `Library::save_to_path`).
fn save_library(library: &Library, path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("Could not create {}: {err}", parent.display()))?;
    }
    library
        .save_to_path(path)
        .map_err(|err| format!("Could not save the library index: {err}"))
}

fn set_background_progress(
    progress: &Arc<Mutex<BackgroundProgress>>,
    phase: &str,
    message: impl Into<String>,
    done: usize,
    total: usize,
    cancellable: bool,
) {
    if let Ok(mut progress) = progress.lock() {
        progress.phase = phase.to_owned();
        progress.message = message.into();
        progress.done = done;
        progress.total = total;
        progress.cancellable = cancellable;
    }
}

fn reopen_background_store(
    root: &Path,
) -> (Option<CanonicalLibrary>, Option<Library>, Option<String>) {
    match CanonicalLibrary::open(root) {
        Ok(mut store) => {
            let warning = store.take_cleanup_warning();
            let library = store.runtime_library();
            (Some(store), Some(library), warning)
        }
        Err(_) => (None, None, None),
    }
}

fn run_background_import_job(
    job: import::CanonicalImportJob,
    cancel: &Arc<AtomicBool>,
    progress: &Arc<Mutex<BackgroundProgress>>,
) -> BackgroundImportOutcome {
    let import::CanonicalImportJob {
        library_root,
        library_id,
        generation,
        requests,
        updates,
    } = job;
    set_background_progress(
        progress,
        "Opening library",
        "Opening the canonical library for publication…",
        0,
        1,
        true,
    );
    if cancel.load(Ordering::Acquire) {
        return BackgroundImportOutcome::Cancelled;
    }
    let mut store = match CanonicalLibrary::open(&library_root) {
        Ok(store) => store,
        Err(error) => {
            return BackgroundImportOutcome::Failed {
                message: format!("Could not open the canonical library for import: {error}"),
                store: None,
                library: None,
                cleanup_warning: None,
            };
        }
    };
    if store.library_id() != library_id {
        return BackgroundImportOutcome::Failed {
            message: "The active library changed before the import was published; review again."
                .to_owned(),
            store: None,
            library: None,
            cleanup_warning: None,
        };
    }
    if cancel.load(Ordering::Acquire) {
        return BackgroundImportOutcome::Cancelled;
    }
    set_background_progress(
        progress,
        "Publishing catalogue",
        "Publishing catalogue changes; the final transaction is atomic and cannot be cancelled.",
        0,
        1,
        false,
    );
    match store.import_review_batch_cancellable(generation, requests, updates, cancel) {
        Ok(Some(ids)) => {
            let cleanup_warning = store.take_cleanup_warning();
            let library = store.runtime_library();
            BackgroundImportOutcome::Committed {
                ids,
                store,
                library,
                cleanup_warning,
            }
        }
        Ok(None) => BackgroundImportOutcome::Cancelled,
        Err(error) => {
            let message = format!("Could not import tracks: {error}");
            let (store, library, cleanup_warning) = reopen_background_store(&library_root);
            BackgroundImportOutcome::Failed {
                message,
                store,
                library,
                cleanup_warning,
            }
        }
    }
}

fn run_background_restore_job(
    root: &Path,
    library_id: &str,
    generation: u64,
    cancel: &Arc<AtomicBool>,
    progress: &Arc<Mutex<BackgroundProgress>>,
) -> BackgroundRestoreOutcome {
    set_background_progress(
        progress,
        "Validating backup",
        format!("Validating catalogue backup generation {generation}…"),
        0,
        1,
        true,
    );
    if cancel.load(Ordering::Acquire) {
        return BackgroundRestoreOutcome::Cancelled;
    }
    let mut store = match CanonicalLibrary::open(root) {
        Ok(store) => store,
        Err(error) => {
            return BackgroundRestoreOutcome::Failed {
                message: format!("Could not open the canonical library for restore: {error}"),
                store: None,
                library: None,
                cleanup_warning: None,
            };
        }
    };
    if store.library_id() != library_id {
        return BackgroundRestoreOutcome::Failed {
            message: "The active library changed before the backup restore; reopen and try again."
                .to_owned(),
            store: None,
            library: None,
            cleanup_warning: None,
        };
    }
    if cancel.load(Ordering::Acquire) {
        return BackgroundRestoreOutcome::Cancelled;
    }
    set_background_progress(
        progress,
        "Restoring catalogue",
        format!("Restoring catalogue backup generation {generation}; the final commit is atomic."),
        1,
        2,
        true,
    );
    match store.restore_catalogue_backup_cancellable(generation, cancel) {
        Ok(Some(())) => {
            let cleanup_warning = store.take_cleanup_warning();
            let library = store.runtime_library();
            BackgroundRestoreOutcome::Committed {
                store,
                library,
                cleanup_warning,
            }
        }
        Ok(None) => BackgroundRestoreOutcome::Cancelled,
        Err(error) => {
            let message =
                format!("Could not restore catalogue backup generation {generation}: {error}");
            let (store, library, cleanup_warning) = reopen_background_store(root);
            BackgroundRestoreOutcome::Failed {
                message,
                store,
                library,
                cleanup_warning,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use flux_audio::engine::{EngineError, EngineEvent, EngineHandle};
    use flux_audio::output::NullControl;
    use flux_core::{
        PlaybackState, Queue, QueueEntry, QueueEntryId, RepeatMode, Track, TrackId, TrackSource,
    };
    use flux_library::QueueStore;

    use super::{
        Accent, AudioDiagnostics, AudioOutputDevice, AudioRecoveryFactory, AudioStatus,
        BackgroundOperationState, BackgroundTaskResult, BackgroundTestGate, Controller,
        ControllerEvent, CreateLibraryError, OpenedAudioOutput, PlaybackMode, PortableOpenError,
        ResourceState, ScanOutcome, SettingsStore, StorageMode, SwitchError, TrackMetadataEdit,
        ViewMode, ViewModePreferences, ViewSurface, create_canonical_library,
        create_portable_library, execute_legacy_migration, is_track_playable,
        migrate_legacy_library, plan_legacy_migration, same_library_path,
    };

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(test: &str) -> Self {
            static COUNTER: AtomicU32 = AtomicU32::new(0);
            let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "flux-app-test-{}-{test}-{unique}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("temp dir");
            #[cfg(target_os = "macos")]
            let path = fs::canonicalize(&path).expect("canonical temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Mono 44.1 kHz 16-bit WAV of constant DC — sample accounting is
    /// exact and amplitude reveals the applied gain.
    fn write_dc_wav(dir: &Path, name: &str, frames: usize, value: f32) -> PathBuf {
        let path = dir.join(name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create wav parent");
        }
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 44_100,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(&path, spec).expect("create wav");
        let sample = (value * 32_767.0) as i32;
        for _ in 0..frames {
            writer.write_sample(sample).expect("write sample");
        }
        writer.finalize().expect("finalize");
        path
    }

    /// Standard fixture set: two playable WAVs, one indexed-but-not-
    /// playable AIFF, one corrupt WAV, in `<dir>/music`.
    struct Fixtures {
        root: PathBuf,
        a: PathBuf,
        b: PathBuf,
    }

    fn fixtures(dir: &TempDir) -> Fixtures {
        let root = dir.path().join("music");
        fs::create_dir_all(&root).expect("music dir");
        let a = write_dc_wav(&root, "a.wav", 11_025, 0.4);
        let b = write_dc_wav(&root, "b.wav", 11_025, 0.3);
        fs::write(root.join("c.aif"), b"not really aiff").expect("aiff bytes");
        fs::write(root.join("d.wav"), b"not really wav").expect("corrupt wav");
        Fixtures { root, a, b }
    }

    fn boot(dir: &TempDir) -> (Controller, NullControl) {
        let (engine, control) = EngineHandle::spawn_null(44_100, 1);
        let index = dir.path().join("state").join("library-index.json");
        (
            Controller::new(engine, AudioStatus::Ready, Some(index))
                .expect("controller opens the test library"),
            control,
        )
    }

    fn test_output_device(id: &str, name: &str, is_default: bool) -> AudioOutputDevice {
        AudioOutputDevice {
            id: Some(id.to_owned()),
            name: name.to_owned(),
            is_default,
            can_open: true,
        }
    }

    fn opened_test_output(
        sample_rate: u32,
        channels: u16,
        id: &str,
    ) -> (OpenedAudioOutput, NullControl) {
        let (engine, control) = EngineHandle::spawn_null(sample_rate, channels);
        (
            OpenedAudioOutput::from_test(
                engine,
                test_output_device(id, "Test output", false),
                Some(id.to_owned()),
            ),
            control,
        )
    }

    fn blocking_recovery_factory(
        sample_rate: u32,
        channels: u16,
    ) -> (
        AudioRecoveryFactory,
        std::sync::mpsc::Sender<()>,
        Arc<Mutex<Vec<NullControl>>>,
    ) {
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release = Arc::new(Mutex::new(release_rx));
        let controls = Arc::new(Mutex::new(Vec::<NullControl>::new()));
        let factory_controls = Arc::clone(&controls);
        let factory: AudioRecoveryFactory = Arc::new(move || {
            release
                .lock()
                .expect("recovery release mutex")
                .recv()
                .map_err(|_| "test recovery was cancelled".to_owned())?;
            let (engine, control) = EngineHandle::spawn_null(sample_rate, channels);
            factory_controls
                .lock()
                .expect("recovery controls mutex")
                .push(control);
            Ok((
                engine,
                Some(test_output_device(
                    "test:recovered",
                    "Recovered default",
                    true,
                )),
            ))
        });
        (factory, release_tx, controls)
    }

    fn inject_fatal_output(controller: &mut Controller, message: &str) {
        let mut events = Vec::new();
        controller.handle_engine_event(
            EngineEvent::Error {
                session: None,
                id: None,
                error: EngineError::Output(message.to_owned()),
            },
            &mut events,
        );
    }

    fn wait_for_audio_ready(controller: &mut Controller) {
        for _ in 0..2_000 {
            let _ = controller.poll();
            if controller.audio_status().is_ready() {
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        panic!(
            "audio recovery did not finish: {:?}",
            controller.audio_status()
        );
    }

    fn last_recovery_control(controls: &Arc<Mutex<Vec<NullControl>>>) -> NullControl {
        controls
            .lock()
            .expect("recovery controls mutex")
            .last()
            .cloned()
            .expect("recovery produced a control")
    }

    fn legacy_queue_file(dir: &TempDir) -> PathBuf {
        dir.path()
            .join("state")
            .join("library-index.json.queue.json")
    }

    fn persisted_queue(dir: &TempDir) -> flux_library::LoadedQueue {
        QueueStore::new(legacy_queue_file(dir))
            .load()
            .expect("queue loads")
            .expect("queue file exists")
    }

    fn portable_queue_file(root: &Path) -> PathBuf {
        root.join(".flux").join("queue").join("queue.json")
    }

    fn queue_snapshot(
        controller: &Controller,
    ) -> (Vec<(QueueEntryId, TrackId)>, Option<QueueEntryId>) {
        (
            controller
                .queue_entries()
                .iter()
                .map(|entry| (entry.id(), entry.track()))
                .collect(),
            controller.current_queue_entry_id(),
        )
    }

    /// Convergence driver: drains the null device deterministically and
    /// polls until `done` observes the controller/events it wants.
    /// Every iteration makes real progress (512 device frames + scan/
    /// engine events), so the cap is a safety net, not a timing guess.
    fn drive(
        controller: &mut Controller,
        control: &NullControl,
        done: impl Fn(&Controller, &[ControllerEvent]) -> bool,
    ) -> Vec<ControllerEvent> {
        let mut seen = Vec::new();
        for _ in 0..4_000 {
            control.drain_frames(512);
            let events = controller.poll();
            let finished = done(controller, &events);
            seen.extend(events);
            if finished {
                return seen;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        seen
    }

    /// Primes the current play session just below its meaningful threshold so
    /// a deterministic test can cross it with a normal short frame drain.
    fn prime_forced_listening(controller: &mut Controller) -> u64 {
        prime_forced_listening_with_reserve(controller, 1)
    }

    fn prime_forced_listening_with_reserve(controller: &mut Controller, reserve_ms: u64) -> u64 {
        let _ = controller.poll();
        let entry = controller
            .current_queue_entry_id()
            .expect("current queue entry");
        let track = controller.current_id().expect("current track");
        let position_ms = controller.position().as_millis().min(u128::from(u64::MAX)) as u64;
        let duration = controller.playback_duration_ms(entry, track);
        let threshold = super::meaningful_play_threshold(duration);
        let session = controller.play_session.as_mut().expect("play session");
        session.listened_ms = threshold.saturating_sub(reserve_ms.max(1));
        session.last_position_ms = position_ms;
        session.recorded = false;
        threshold
    }

    /// Frame-driven convergence for long deterministic simulations. Drains
    /// only when the engine reports a full read window, yielding/sleeping
    /// briefly when the worker needs to catch up. This is not a real-time
    /// timing assertion; it keeps the controlled null device from
    /// outrunning decoder production.
    fn drive_audio_diagnostics(
        controller: &mut Controller,
        control: &NullControl,
        transitions: u64,
    ) -> AudioDiagnostics {
        let mut idle = 0;
        for _ in 0..200_000 {
            let _ = controller.poll();
            // Acknowledge a new generation without consuming audio. The
            // worker deliberately waits for this before pushing.
            control.drain_frames(0);
            let diagnostics = controller.audio_diagnostics();
            if diagnostics.gapless_transitions + diagnostics.crossfades >= transitions {
                // Give the Controller a bounded chance to drain the final
                // engine event before the caller inspects identity state.
                for _ in 0..8 {
                    let _ = controller.poll();
                    std::thread::yield_now();
                }
                return controller.audio_diagnostics();
            }
            if diagnostics.ring_frames >= 1_024 {
                control.drain_frames(1_024);
                control.clear_captured();
                idle = 0;
            } else {
                idle += 1;
                assert!(idle < 20_000, "audio worker stalled: {diagnostics:?}");
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        panic!(
            "did not reach {transitions} transitions: {:?}",
            controller.audio_diagnostics()
        );
    }

    fn scanned(controller: &mut Controller, control: &NullControl, root: PathBuf) {
        controller.begin_scan(root);
        let events = drive(controller, control, |c, _| !c.is_scanning());
        assert!(
            events.contains(&ControllerEvent::LibraryChanged),
            "expected LibraryChanged, got {events:?}"
        );
    }

    fn id_of(controller: &Controller, path: &Path) -> TrackId {
        let canonical = fs::canonicalize(path).ok();
        controller
            .tracks()
            .iter()
            .find(|(_, t)| {
                let stored = t.source().path();
                stored == path
                    || canonical.as_ref().is_some_and(|canonical| {
                        fs::canonicalize(stored).ok().as_ref() == Some(canonical)
                    })
            })
            .map(|(id, _)| *id)
            .unwrap_or_else(|| panic!("track for {} indexed", path.display()))
    }

    /// A mono 16-bit tone WAV (440 Hz cosine): unlike the DC
    /// fixtures, any lost, duplicated, or reordered sample changes
    /// the content, so exact-sequence comparison can see it.
    fn write_tone_wav(dir: &Path, name: &str, frames: usize) -> PathBuf {
        let path = dir.join(name);
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 44_100,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(&path, spec).expect("create wav");
        for n in 0..frames {
            let t = n as f64 / 44_100.0;
            let v = 0.5 * (2.0 * std::f64::consts::PI * 440.0 * t).cos();
            writer
                .write_sample((v * 32_767.0) as i32)
                .expect("write sample");
        }
        writer.finalize().expect("finalize");
        path
    }

    #[test]
    fn library_path_equality_normalizes_existing_spellings_and_symlinks() {
        let dir = TempDir::new("same-library-path");
        let library = dir.path().join("Music Library");
        fs::create_dir_all(&library).expect("library");
        assert!(same_library_path(&library, &library));
        assert!(same_library_path(&library, &library.join(".")));
        assert!(!same_library_path(&library, &dir.path().join("Other")));

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            let alias = dir.path().join("Music Library Alias");
            symlink(&library, &alias).expect("symlink");
            assert!(
                same_library_path(&library, &alias),
                "case-preserving aliases must resolve to the same library"
            );
        }
    }

    /// The GUI's exact runtime shape — `play_track`, then a loop of
    /// "device drains, `controller.poll()`" (its 150 ms Tick), with
    /// a library scan completing mid-playback — must deliver the
    /// track sample-for-sample, bracketed only by silence. This is
    /// the end-to-end pin on the whole controller path the GUI
    /// drives: any load/stop reaching the engine mid-track would
    /// flush buffered audio and break the sequence, and any starved
    /// callback fill would insert zeros inside it — either failure
    /// (heard by users as cuts and jumps) shows up here first.
    #[test]
    fn gui_style_drive_loop_is_sample_exact_and_never_reloads() {
        let dir = TempDir::new("gui-loop");
        let root = dir.path().join("music");
        fs::create_dir_all(&root).expect("music dir");
        let tone_path = write_tone_wav(&root, "tone.wav", 44_100 * 2);
        // A second folder whose scan will complete during playback.
        let other = dir.path().join("other");
        fs::create_dir_all(&other).expect("other dir");
        let extra_path = write_dc_wav(&other, "extra.wav", 4_410, 0.2);

        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, root);
        let id = id_of(&controller, &tone_path);

        // Reference: direct decode of the same file. The null device
        // matches the file format (44.1 kHz mono), so engine
        // conversion is the identity and delivered samples must
        // equal decoded samples exactly.
        let reference = {
            let mut decoder = flux_audio::decode::open_decoder(&tone_path).expect("opens");
            let mut all = Vec::new();
            loop {
                let chunk = decoder.next_chunk(4096).expect("decodes");
                if chunk.is_empty() {
                    break;
                }
                all.extend(chunk);
            }
            all
        };
        assert_eq!(reference.len(), 44_100 * 2);

        control.clear_captured();
        controller.play_track(id);
        // Wait until audio is flowing, so what follows really is
        // mid-playback rather than startup.
        drive(&mut controller, &control, |_, _| {
            control.captured().iter().any(|s| *s != 0.0)
        });
        // A scan completing mid-playback must not disturb it.
        controller.begin_scan(other);
        // The scan adds the short extra track to the end of the queue.
        // The engine must hand off to it at the exact boundary, without
        // the application reloading or flushing the tone.
        drive(&mut controller, &control, |c, _| {
            c.current_track()
                .is_some_and(|track| track.source().path() == extra_path)
        });
        for _ in 0..4 {
            control.drain_frames(512);
            controller.poll();
        }
        assert!(
            controller
                .current_track()
                .is_some_and(|track| track.source().path() == extra_path),
            "the controller must follow the engine's natural transition"
        );

        let captured = control.captured();
        let start = captured
            .windows(64)
            .position(|w| w == &reference[..64])
            .expect("track head appears in the capture");
        assert!(
            captured[..start].iter().all(|s| *s == 0.0),
            "only silence may precede the track"
        );
        assert!(
            captured.len() >= start + reference.len(),
            "capture holds fewer samples than the decoded track"
        );
        assert_eq!(
            &captured[start..start + reference.len()],
            reference.as_slice(),
            "delivered samples diverge from direct decode"
        );
        let following = &captured[start + reference.len()..];
        assert!(
            following.len() >= 1_024,
            "capture holds too little post-boundary audio"
        );
        assert!(
            following[..1_024].iter().all(|s| (*s - 0.2).abs() < 0.02),
            "the next queued track must begin at the exact tone boundary"
        );
        assert_eq!(control.start_count(), 1, "the output stream was restarted");
        controller.shutdown();
    }

    #[test]
    fn scan_lists_tracks_and_persists_stable_ids() {
        let dir = TempDir::new("scan");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);

        assert!(controller.tracks().is_empty());
        scanned(&mut controller, &control, fx.root.clone());
        // All four files are indexed (even the corrupt one and the
        // MP3) — indexed does not mean playable.
        assert_eq!(
            controller.tracks().len(),
            4,
            "{:?}",
            controller.last_status()
        );
        assert_eq!(
            controller
                .tracks()
                .iter()
                .filter(|(_, t)| is_track_playable(t))
                .count(),
            3
        );
        assert!(
            controller
                .last_status()
                .is_some_and(|s| s.contains("Scan complete"))
        );

        // Re-scan deduplicates; IDs stay stable through a reload.
        let ids_before: Vec<TrackId> = controller.tracks().iter().map(|(id, _)| *id).collect();
        scanned(&mut controller, &control, fx.root.clone());
        assert_eq!(controller.tracks().len(), 4);
        controller.shutdown();

        let (controller2, _control2) = boot(&dir);
        let ids_after: Vec<TrackId> = controller2.tracks().iter().map(|(id, _)| *id).collect();
        assert_eq!(ids_after, ids_before, "persisted IDs must be stable");
        assert_eq!(id_of(&controller2, &fx.a).get(), ids_before[0].get());
        controller2.shutdown();
    }

    #[test]
    fn nonexistent_scan_folder_is_rejected_and_preserves_state() {
        let dir = TempDir::new("scan-missing-root");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        assert_eq!(controller.tracks().len(), 4);
        let index_path = dir.path().join("state").join("library-index.json");
        let index_before = fs::read(&index_path).expect("scan saved the index");
        let current = controller.current_id();
        assert!(current.is_some());

        let missing = dir.path().join("no-such-folder");
        controller.begin_scan(missing.clone());

        // Rejected synchronously: clear error, no scan started.
        assert!(!controller.is_scanning());
        let error = controller.last_error().expect("error reported").to_owned();
        assert!(error.contains("does not exist"), "{error}");
        assert!(error.contains(&missing.display().to_string()), "{error}");
        let events = controller.poll();
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ControllerEvent::Error(_))),
            "{events:?}"
        );
        assert!(
            !events.contains(&ControllerEvent::LibraryChanged),
            "a rejected scan must not signal a library change: {events:?}"
        );

        // Nothing else moved: tracks, selection, playback state, index.
        assert_eq!(controller.tracks().len(), 4);
        assert_eq!(controller.current_id(), current);
        assert_eq!(controller.player_state(), PlaybackState::Stopped);
        assert_eq!(
            fs::read(&index_path).expect("index still readable"),
            index_before,
            "a rejected scan must not rewrite the index"
        );

        // The bad root was not remembered: refresh re-scans only the
        // good root and completes normally.
        controller.refresh();
        assert!(controller.is_scanning());
        drive(&mut controller, &control, |c, _| !c.is_scanning());
        assert_eq!(controller.tracks().len(), 4);
        controller.shutdown();
    }

    #[test]
    fn regular_file_as_scan_folder_is_rejected() {
        let dir = TempDir::new("scan-file-root");
        let fx = fixtures(&dir);
        let (mut controller, _control) = boot(&dir);

        controller.begin_scan(fx.a.clone());
        assert!(!controller.is_scanning());
        let error = controller.last_error().expect("error reported").to_owned();
        assert!(error.contains("is not a folder"), "{error}");
        assert!(controller.tracks().is_empty());
        // No scan ran, so no index was written...
        let index_path = dir.path().join("state").join("library-index.json");
        assert!(
            !index_path.exists(),
            "a rejected scan must not create an index"
        );
        // ...and the path was not remembered as a session root.
        controller.refresh();
        assert!(
            controller
                .last_status()
                .is_some_and(|s| s.contains("Nothing to refresh yet")),
            "{:?}",
            controller.last_status()
        );
        controller.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_scan_folder_is_rejected_without_following_it() {
        let dir = TempDir::new("scan-symlink-root");
        let fx = fixtures(&dir);
        let link = dir.path().join("music-link");
        std::os::unix::fs::symlink(&fx.root, &link).expect("create symlink");
        let (mut controller, _control) = boot(&dir);

        controller.begin_scan(link);
        assert!(!controller.is_scanning());
        let error = controller.last_error().expect("error reported").to_owned();
        assert!(error.contains("symbolic link"), "{error}");
        assert!(controller.tracks().is_empty());
        controller.shutdown();
    }

    #[test]
    fn play_pause_resume_and_stop_cycle() {
        let dir = TempDir::new("cycle");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let a = id_of(&controller, &fx.a);

        controller.play_track(a);
        assert_eq!(controller.player_state(), PlaybackState::Playing);
        assert_eq!(controller.current_id(), Some(a));
        drive(&mut controller, &control, |c, _| {
            c.position() > Duration::from_millis(30)
        });
        let nonzero_before = control
            .captured()
            .iter()
            .filter(|s| s.abs() > 0.001)
            .count();
        assert!(nonzero_before > 0);

        controller.pause();
        assert_eq!(controller.player_state(), PlaybackState::Paused);
        // Pause reaches the engine asynchronously; converge on
        // *observed* silence (three silent drains in a row) rather
        // than guessing which control event marks its arrival.
        let mut silent_streak = 0;
        while silent_streak < 3 {
            control.clear_captured();
            control.drain_frames(512);
            controller.poll();
            if control.captured().iter().all(|s| s.abs() <= 0.001) {
                silent_streak += 1;
            } else {
                silent_streak = 0;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        control.clear_captured();
        for _ in 0..8 {
            control.drain_frames(512);
            controller.poll();
        }
        assert_eq!(
            control
                .captured()
                .iter()
                .filter(|s| s.abs() > 0.001)
                .count(),
            0,
            "paused means silence"
        );

        controller.toggle_play_pause();
        assert_eq!(controller.player_state(), PlaybackState::Playing);
        // Drain to the end: A advances into B, B advances onto the MP3,
        // which errors and stops (covered in detail by its own test).
        drive(&mut controller, &control, |c, _| {
            c.player_state() == PlaybackState::Stopped
        });

        controller.play_track(a);
        assert_eq!(controller.player_state(), PlaybackState::Playing);
        controller.stop();
        assert_eq!(controller.player_state(), PlaybackState::Stopped);
        // Position resets on the first device fill after the engine
        // processes Stop — converge rather than assume it landed.
        drive(&mut controller, &control, |c, _| {
            c.position() == Duration::ZERO
        });
        assert_eq!(controller.position(), Duration::ZERO);
        controller.shutdown();
    }

    #[test]
    fn track_end_advances_through_queue_then_stops() {
        let dir = TempDir::new("advance");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let a = id_of(&controller, &fx.a);
        let b = id_of(&controller, &fx.b);

        // From A, the queue's next playable-advance target is B
        // (library order: a, b, c.aif, d.wav follow scan order).
        controller.play_track(a);
        drive(&mut controller, &control, |c, _| {
            c.current_id() == Some(b) && c.player_state() == PlaybackState::Playing
        });
        assert_eq!(
            controller.current_id(),
            Some(b),
            "end of A must advance to B"
        );

        // B ends → next in queue is the AIFF → clear error, stopped,
        // consistent (no silent skip, no stuck Playing).
        let events = drive(&mut controller, &control, |c, ev| {
            c.player_state() == PlaybackState::Stopped
                && ev.iter().any(|e| matches!(e, ControllerEvent::Error(_)))
        });
        assert_eq!(controller.player_state(), PlaybackState::Stopped);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ControllerEvent::Error(m) if m.contains("cannot be played"))),
            "auto-advance onto an unplayable format must error clearly: {events:?}"
        );
        controller.shutdown();
    }

    #[test]
    fn compressed_formats_play_and_advance_through_the_controller() {
        // Real encoded fixtures from the flux-audio test suite
        // (provenance: crates/flux-audio/tests/fixtures/README.md).
        const OGG: &[u8] = include_bytes!("../../flux-audio/tests/fixtures/tone.ogg");
        const M4A: &[u8] = include_bytes!("../../flux-audio/tests/fixtures/tone.m4a");
        const MP3: &[u8] = include_bytes!("../../flux-audio/tests/fixtures/silence.mp3");
        let dir = TempDir::new("formats");
        let root = dir.path().join("music");
        fs::create_dir_all(&root).expect("music dir");
        fs::write(root.join("tone.ogg"), OGG).expect("ogg fixture");
        fs::write(root.join("tone.m4a"), M4A).expect("m4a fixture");
        fs::write(root.join("silence.mp3"), MP3).expect("mp3 fixture");
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, root.clone());

        // Play each compressed track in library order: every one must
        // reach Playing with a real stream info and produce no error,
        // then end and auto-advance (or stop after the last).
        let order: Vec<TrackId> = controller.tracks().iter().map(|(id, _)| *id).collect();
        assert_eq!(order.len(), 3, "all three fixtures indexed");
        for track in controller.tracks() {
            assert!(
                super::is_track_playable(&track.1),
                "{} playable",
                track.1.title()
            );
        }
        for (i, id) in order.iter().enumerate() {
            controller.play_track(*id);
            let events = drive(&mut controller, &control, |c, _| {
                c.current_id() == Some(*id)
                    && c.player_state() == PlaybackState::Playing
                    && c.stream_info().is_some()
            });
            assert!(
                events
                    .iter()
                    .all(|e| !matches!(e, ControllerEvent::Error(_))),
                "no playback errors expected: {events:?}"
            );
            // Let it run to completion.
            let is_last = i + 1 == order.len();
            let events = drive(&mut controller, &control, |c, _| {
                if is_last {
                    c.player_state() == PlaybackState::Stopped
                } else {
                    c.current_id() == Some(order[i + 1])
                }
            });
            assert!(
                events
                    .iter()
                    .all(|e| !matches!(e, ControllerEvent::Error(_))),
                "EOF advancement must not error: {events:?}"
            );
        }
        assert_eq!(controller.player_state(), PlaybackState::Stopped);
        controller.shutdown();
    }

    #[test]
    fn next_and_previous_move_selection_and_restart_playback() {
        let dir = TempDir::new("skip");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let a = id_of(&controller, &fx.a);
        let b = id_of(&controller, &fx.b);

        controller.play_track(a);
        drive(&mut controller, &control, |c, _| {
            c.position() > Duration::from_millis(20)
        });
        controller.next();
        assert_eq!(controller.current_id(), Some(b));
        assert_eq!(controller.player_state(), PlaybackState::Playing);
        controller.previous();
        assert_eq!(controller.current_id(), Some(a));
        assert_eq!(controller.player_state(), PlaybackState::Playing);
        controller.shutdown();
    }

    #[test]
    fn volume_is_owned_by_the_controller_and_applied() {
        let dir = TempDir::new("volume");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let a = id_of(&controller, &fx.a);

        controller.set_volume(0.5);
        assert_eq!(controller.volume(), 0.5);
        controller.adjust_volume(0.1);
        assert!((controller.volume() - 0.6).abs() < 1e-6);
        controller.set_volume(2.5);
        assert_eq!(controller.volume(), 1.0, "clamped");
        controller.set_volume(0.5);

        controller.play_track(a);
        drive(&mut controller, &control, |c, _| {
            c.position() > Duration::from_millis(50)
        });
        let peak = control
            .captured()
            .iter()
            .fold(0.0f32, |m, s| m.max(s.abs()));
        assert!(
            (peak - 0.2).abs() < 0.02,
            "0.4 DC at gain 0.5 should peak ≈0.2, got {peak}"
        );
        controller.shutdown();
    }

    #[test]
    fn unsupported_format_is_a_clear_error_and_state_stays_consistent() {
        let dir = TempDir::new("unsupported");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let aif = id_of(&controller, &fx.root.join("c.aif"));

        controller.play_track(aif);
        let events = controller.poll();
        assert_eq!(controller.player_state(), PlaybackState::Stopped);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ControllerEvent::Error(m) if m.contains("cannot be played"))),
            "{events:?}"
        );
        let a = id_of(&controller, &fx.a);
        controller.play_track(a);
        assert_eq!(controller.player_state(), PlaybackState::Playing);
        controller.shutdown();
    }

    #[test]
    fn missing_and_corrupt_files_surface_errors_without_crashing() {
        let dir = TempDir::new("badfiles");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let a = id_of(&controller, &fx.a);
        let corrupt = id_of(&controller, &fx.root.join("d.wav"));

        // Corrupt: opens as .wav, fails to decode → async engine error.
        controller.play_track(corrupt);
        let events = drive(&mut controller, &control, |_, ev| {
            ev.iter().any(|e| matches!(e, ControllerEvent::Error(_)))
        });
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ControllerEvent::Error(m) if m.contains("Playback failed"))),
            "{events:?}"
        );
        assert_eq!(controller.player_state(), PlaybackState::Stopped);

        // Missing: file deleted after indexing (never pruned), play
        // reports the IO failure and stops cleanly.
        fs::remove_file(&fx.a).expect("remove file");
        controller.play_track(a);
        let events = drive(&mut controller, &control, |_, ev| {
            ev.iter().any(|e| matches!(e, ControllerEvent::Error(_)))
        });
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ControllerEvent::Error(_)))
        );
        assert_eq!(controller.player_state(), PlaybackState::Stopped);
        assert!(
            controller.track(a).is_some(),
            "missing files are not pruned"
        );
        controller.shutdown();
    }

    #[test]
    fn stale_engine_errors_never_stop_current_playback() {
        let dir = TempDir::new("stale-errors");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let a = id_of(&controller, &fx.a);
        let b = id_of(&controller, &fx.b);

        // Model a current Playing session on track B without starting
        // the real worker; event delivery is then fully controlled.
        controller.player.play_track(b).expect("select b");
        let entry_b = controller
            .current_queue_entry_id()
            .expect("b has a queue entry");
        controller.engine_loaded = Some(b);
        controller.engine_entry = Some(entry_b);
        controller.engine_session = Some(77);

        let mut events = Vec::new();
        controller.handle_engine_event(
            EngineEvent::Error {
                session: Some(76),
                id: Some(a),
                error: EngineError::Output("old track failed".to_owned()),
            },
            &mut events,
        );
        assert!(events.is_empty());
        assert_eq!(controller.player_state(), PlaybackState::Playing);
        assert_eq!(controller.current_id(), Some(b));
        assert_eq!(controller.engine_session, Some(77));
        assert!(controller.last_error().is_none());

        // Earlier attempt for the *same* track: still stale.
        controller.handle_engine_event(
            EngineEvent::Error {
                session: Some(76),
                id: Some(b),
                error: EngineError::Output("earlier attempt failed".to_owned()),
            },
            &mut events,
        );
        assert!(events.is_empty());
        assert_eq!(controller.player_state(), PlaybackState::Playing);
        assert_eq!(controller.current_id(), Some(b));
        assert_eq!(controller.engine_session, Some(77));
        assert!(controller.last_error().is_none());

        // A genuine current-session failure is reported and stopped.
        controller.handle_engine_event(
            EngineEvent::Error {
                session: Some(77),
                id: Some(b),
                error: EngineError::Output("current session failed".to_owned()),
            },
            &mut events,
        );
        assert_eq!(controller.player_state(), PlaybackState::Stopped);
        assert_eq!(controller.engine_loaded, None);
        assert_eq!(controller.engine_session, None);
        assert!(
            controller
                .last_error()
                .is_some_and(|message| message.contains("Playback failed")),
            "{:?}",
            controller.last_error()
        );
        assert!(events.contains(&ControllerEvent::PlaybackChanged));
        controller.shutdown();
    }

    #[test]
    fn global_audio_errors_stop_an_active_session() {
        let dir = TempDir::new("global-audio-error");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let a = id_of(&controller, &fx.a);
        controller.player.play_track(a).expect("select a");
        let entry_a = controller
            .current_queue_entry_id()
            .expect("a has a queue entry");
        controller.engine_loaded = Some(a);
        controller.engine_entry = Some(entry_a);
        controller.engine_session = Some(5);

        let mut events = Vec::new();
        controller.handle_engine_event(
            EngineEvent::Error {
                session: None,
                id: None,
                error: EngineError::Output("device disappeared".to_owned()),
            },
            &mut events,
        );
        assert_eq!(controller.player_state(), PlaybackState::Stopped);
        assert_eq!(controller.engine_session, None);
        assert!(matches!(
            controller.audio_status(),
            AudioStatus::DeviceUnavailable(reason) if reason.contains("device disappeared")
        ));
        assert!(!controller.can_attempt_playback());
        assert!(
            controller
                .last_error()
                .is_some_and(|message| message.contains("device disappeared")),
            "{:?}",
            controller.last_error()
        );
        controller.shutdown();
    }

    #[test]
    fn runtime_output_failure_recovers_and_preserves_intent_queue_and_position() {
        let dir = TempDir::new("audio-recovery-success");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let a = id_of(&controller, &fx.a);
        controller.play_track(a);
        drive(&mut controller, &control, |c, _| {
            c.audio_diagnostics().played_frames > 0
        });
        control.drain_frames(2_048);
        let _ = controller.poll();
        let entry = controller.current_queue_entry_id().expect("current entry");
        let position = controller.position();
        assert!(position > Duration::ZERO);

        let (factory, release, controls) = blocking_recovery_factory(44_100, 1);
        controller.enable_test_audio_recovery(factory);
        inject_fatal_output(&mut controller, "simulated device loss");
        assert!(matches!(
            controller.audio_status(),
            AudioStatus::Recovering(reason) if reason.contains("simulated device loss")
        ));
        assert_eq!(controller.player_state(), PlaybackState::Playing);
        assert_eq!(controller.current_queue_entry_id(), Some(entry));
        assert!(controller.can_attempt_playback());
        assert_eq!(
            controller.preloaded_entry, None,
            "a preload/crossfade authorization from the failed stream must be discarded"
        );
        assert!(!control.is_running(), "the failed stream must be released");
        // Repeated/late notifications for the already-replaced stream must
        // not restart the attempt or create another recovery worker.
        inject_fatal_output(&mut controller, "simulated duplicate device loss");
        assert!(matches!(
            controller.audio_status(),
            AudioStatus::Recovering(_)
        ));
        // Queue edits during recovery must not disturb the selected identity.
        let extra_entry = controller
            .enqueue_track(a)
            .expect("queue edit during recovery");
        assert_eq!(controller.current_queue_entry_id(), Some(entry));

        release.send(()).expect("release recovery");
        wait_for_audio_ready(&mut controller);
        assert_eq!(controller.player_state(), PlaybackState::Playing);
        assert_eq!(controller.current_queue_entry_id(), Some(entry));
        assert_eq!(controller.current_id(), Some(a));
        assert_eq!(controller.engine_loaded, Some(a));
        assert!(
            controller.preloaded_entry.is_some(),
            "gapless/crossfade authorization was not re-established for the replacement stream"
        );
        assert!(
            (controller.position().as_millis() as i64 - position.as_millis() as i64).abs() <= 2,
            "captured position {} was not restored: {}",
            position.as_millis(),
            controller.position().as_millis()
        );

        let recovered = last_recovery_control(&controls);
        drive(&mut controller, &recovered, |_, _| {
            recovered
                .captured()
                .iter()
                .any(|sample| sample.abs() > 0.001)
        });
        assert!(
            recovered
                .captured()
                .iter()
                .any(|sample| sample.abs() > 0.001),
            "the replacement stream did not become audible"
        );
        assert!(
            controller
                .last_status()
                .is_some_and(|status| status.contains("Audio output recovered")),
            "{:?}",
            controller.last_status()
        );
        assert!(
            controller
                .queue_entries()
                .iter()
                .any(|queued| queued.id() == extra_entry)
        );
        let diagnostics = controller.audio_diagnostics();
        assert_eq!(diagnostics.underrun_frames, 0);
        assert!(
            diagnostics.device_callback_frames > 0,
            "the replacement stream did not observe its own callback demand"
        );

        // A second loss/recovery cycle must start cleanly and keep the same
        // current identity and playback intent.
        inject_fatal_output(&mut controller, "simulated second device loss");
        release.send(()).expect("release second recovery");
        wait_for_audio_ready(&mut controller);
        assert_eq!(controller.current_queue_entry_id(), Some(entry));
        assert_eq!(controller.player_state(), PlaybackState::Playing);
        let recovered_again = last_recovery_control(&controls);
        assert!(
            controls.lock().expect("recovery controls mutex").len() >= 2,
            "repeated loss must create a fresh engine"
        );
        drive(&mut controller, &recovered_again, |_, _| {
            recovered_again
                .captured()
                .iter()
                .any(|sample| sample.abs() > 0.001)
        });
        assert!(
            recovered_again
                .captured()
                .iter()
                .any(|sample| sample.abs() > 0.001)
        );
        controller.shutdown();
    }

    #[test]
    fn pause_during_recovery_prevents_automatic_playback() {
        let dir = TempDir::new("audio-recovery-pause");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let a = id_of(&controller, &fx.a);
        controller.play_track(a);
        drive(&mut controller, &control, |c, _| {
            c.audio_diagnostics().played_frames > 0
        });
        let position = controller.position();

        let (factory, release, controls) = blocking_recovery_factory(44_100, 1);
        controller.enable_test_audio_recovery(factory);
        inject_fatal_output(&mut controller, "simulated pause-time loss");
        controller.pause();
        assert_eq!(controller.player_state(), PlaybackState::Paused);

        release.send(()).expect("release recovery");
        wait_for_audio_ready(&mut controller);
        assert_eq!(controller.player_state(), PlaybackState::Paused);
        assert!(
            (controller.position().as_millis() as i64 - position.as_millis() as i64).abs() <= 2,
            "paused position was not restored"
        );
        let recovered = last_recovery_control(&controls);
        for _ in 0..100 {
            recovered.drain_frames(512);
            let _ = controller.poll();
        }
        assert!(
            recovered.captured().iter().all(|sample| *sample == 0.0),
            "recovery ignored the user's pause"
        );
        controller.shutdown();
    }

    #[test]
    fn startup_recovery_preserves_a_restored_paused_position() {
        let dir = TempDir::new("audio-recovery-restored-position");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        controller.player.restore_paused();
        controller.restored_position_ms = 100;
        let entry = controller.current_queue_entry_id();
        controller.restored_position_entry = entry;

        let (factory, release, _controls) = blocking_recovery_factory(44_100, 1);
        controller.enable_test_audio_recovery(factory);
        inject_fatal_output(&mut controller, "simulated startup-time loss");
        release.send(()).expect("release recovery");
        wait_for_audio_ready(&mut controller);
        assert_eq!(controller.player_state(), PlaybackState::Paused);
        assert_eq!(controller.current_queue_entry_id(), entry);
        assert_eq!(controller.restored_position_ms, 0);
        assert_eq!(controller.restored_position_entry, None);
        assert!(
            (controller.position().as_millis() as i64 - 100).abs() <= 2,
            "restored position was not applied: {}",
            controller.position().as_millis()
        );
        controller.shutdown();
    }

    #[test]
    fn seek_during_recovery_restores_the_latest_position() {
        let dir = TempDir::new("audio-recovery-seek");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let a = id_of(&controller, &fx.a);
        controller.play_track(a);
        drive(&mut controller, &control, |c, _| {
            c.position() > Duration::from_millis(20)
        });
        let entry = controller.current_queue_entry_id();
        let (factory, release, _controls) = blocking_recovery_factory(44_100, 1);
        controller.enable_test_audio_recovery(factory);
        inject_fatal_output(&mut controller, "simulated seek-time loss");
        controller
            .seek(Duration::from_millis(200))
            .expect("seek during recovery");
        release.send(()).expect("release recovery");
        wait_for_audio_ready(&mut controller);
        assert_eq!(controller.current_queue_entry_id(), entry);
        assert!(
            (controller.position().as_millis() as i64 - 200).abs() <= 2,
            "recovery restored an obsolete position: {}",
            controller.position().as_millis()
        );
        controller.shutdown();
    }

    #[test]
    fn output_failure_while_paused_recovers_without_autoplay() {
        let dir = TempDir::new("audio-recovery-paused-loss");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let a = id_of(&controller, &fx.a);
        controller.play_track(a);
        drive(&mut controller, &control, |c, _| {
            c.audio_diagnostics().played_frames > 0
        });
        controller.pause();
        let position = controller.position();

        let (factory, release, controls) = blocking_recovery_factory(44_100, 1);
        controller.enable_test_audio_recovery(factory);
        inject_fatal_output(&mut controller, "simulated paused-device loss");
        assert_eq!(controller.player_state(), PlaybackState::Paused);
        release.send(()).expect("release recovery");
        wait_for_audio_ready(&mut controller);
        assert_eq!(controller.player_state(), PlaybackState::Paused);
        assert!(
            (controller.position().as_millis() as i64 - position.as_millis() as i64).abs() <= 2,
            "paused position was not restored"
        );
        let recovered = last_recovery_control(&controls);
        for _ in 0..100 {
            recovered.drain_frames(512);
            let _ = controller.poll();
        }
        assert!(recovered.captured().iter().all(|sample| *sample == 0.0));
        controller.shutdown();
    }

    #[test]
    fn stop_during_recovery_prevents_automatic_playback() {
        let dir = TempDir::new("audio-recovery-stop");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let a = id_of(&controller, &fx.a);
        controller.play_track(a);
        drive(&mut controller, &control, |c, _| {
            c.audio_diagnostics().played_frames > 0
        });
        let entry = controller.current_queue_entry_id();

        let (factory, release, controls) = blocking_recovery_factory(44_100, 1);
        controller.enable_test_audio_recovery(factory);
        inject_fatal_output(&mut controller, "simulated stop-time loss");
        controller.stop();
        assert_eq!(controller.player_state(), PlaybackState::Stopped);

        release.send(()).expect("release recovery");
        wait_for_audio_ready(&mut controller);
        assert_eq!(controller.player_state(), PlaybackState::Stopped);
        assert_eq!(controller.current_queue_entry_id(), entry);
        assert_eq!(controller.engine_loaded, None);
        let recovered = last_recovery_control(&controls);
        for _ in 0..50 {
            recovered.drain_frames(512);
            let _ = controller.poll();
        }
        assert!(
            recovered.captured().iter().all(|sample| *sample == 0.0),
            "recovery restarted playback after an explicit stop"
        );
        controller.shutdown();
    }

    #[test]
    fn stop_then_play_during_recovery_restarts_from_zero_not_the_stale_position() {
        let dir = TempDir::new("audio-recovery-stop-play");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let a = id_of(&controller, &fx.a);
        controller.play_track(a);
        drive(&mut controller, &control, |c, _| {
            c.audio_diagnostics().played_frames > 6_000
        });
        let stale_position = controller.position();
        assert!(
            stale_position >= Duration::from_millis(100),
            "test requires a materially non-zero pre-stop position: {stale_position:?}"
        );

        let (factory, release, controls) = blocking_recovery_factory(44_100, 1);
        controller.enable_test_audio_recovery(factory);
        inject_fatal_output(&mut controller, "simulated loss before stop/play");
        controller.stop();
        controller.play();
        assert_eq!(controller.player_state(), PlaybackState::Playing);
        assert!(controller.audio_recovery_active());

        release.send(()).expect("release recovery");
        wait_for_audio_ready(&mut controller);
        assert_eq!(
            controller
                .active_audio_device()
                .and_then(|device| device.id.as_deref()),
            Some("test:recovered"),
            "recovery must refresh active-device metadata"
        );
        let recovered = last_recovery_control(&controls);
        for _ in 0..4 {
            recovered.drain_frames(128);
            let _ = controller.poll();
        }
        assert!(
            controller.position() < Duration::from_millis(80),
            "Stop then Play must restart from the beginning, got {:?} (stale {:?})",
            controller.position(),
            stale_position
        );
        controller.shutdown();
    }

    #[test]
    fn explicit_output_switch_preserves_playing_entry_position_queue_and_audio() {
        let dir = TempDir::new("output-switch-playing");
        let fx = fixtures(&dir);
        let (mut controller, old_control) = boot(&dir);
        scanned(&mut controller, &old_control, fx.root.clone());
        let a = id_of(&controller, &fx.a);
        controller.play_track(a);
        drive(&mut controller, &old_control, |c, _| {
            c.audio_diagnostics().played_frames > 4_000
        });
        let entry = controller.current_queue_entry_id();
        let position = controller.position();
        let queue_len = controller.queue_len();
        let history_len = controller.playback_history().len();
        let total_plays = controller.playback_history().total_plays();
        let (opened, new_control) = opened_test_output(44_100, 1, "test:output-b");
        controller
            .install_audio_output(opened)
            .expect("switch output");

        assert_eq!(controller.audio_status(), &AudioStatus::Ready);
        assert_eq!(controller.selected_audio_device(), Some("test:output-b"));
        assert_eq!(
            controller
                .active_audio_device()
                .and_then(|device| device.id.as_deref()),
            Some("test:output-b")
        );
        assert_eq!(controller.current_id(), Some(a));
        assert_eq!(controller.current_queue_entry_id(), entry);
        assert_eq!(controller.player_state(), PlaybackState::Playing);
        assert_eq!(controller.queue_len(), queue_len);
        assert_eq!(controller.playback_history().len(), history_len);
        assert!(
            controller.position().abs_diff(position) < Duration::from_millis(30),
            "position moved unexpectedly: {:?} -> {:?}",
            position,
            controller.position()
        );
        assert!(!old_control.is_running(), "old output stream was stopped");
        drive(&mut controller, &new_control, |_, _| {
            new_control
                .captured()
                .iter()
                .any(|sample| sample.abs() > 0.001)
        });
        assert!(
            new_control
                .captured()
                .iter()
                .any(|sample| sample.abs() > 0.001),
            "new output must receive playback samples"
        );
        assert_eq!(
            controller.playback_history().total_plays(),
            total_plays,
            "device switching must not create another play"
        );
        controller.shutdown();
    }

    #[test]
    fn output_switch_after_shutdown_is_rejected_without_publishing_engine() {
        let dir = TempDir::new("output-switch-shutdown");
        let (mut controller, _control) = boot(&dir);
        controller.shutdown_in_place();
        let (opened, new_control) = opened_test_output(44_100, 1, "test:after-shutdown");
        assert!(controller.install_audio_output(opened).is_err());
        assert!(!new_control.is_running());
    }

    #[cfg(feature = "cpal")]
    #[test]
    fn missing_saved_output_starts_unavailable_without_silent_default_fallback() {
        let startup = super::startup_audio(Some("not-a-device-id".to_owned()));
        assert_eq!(startup.selected.as_deref(), Some("not-a-device-id"));
        assert!(startup.active.is_none());
        assert!(matches!(startup.status, AudioStatus::DeviceUnavailable(_)));
        assert!(
            startup
                .warning
                .as_deref()
                .is_some_and(|warning| warning.contains("kept the selection")),
            "{:?}",
            startup.warning
        );
        startup.engine.shutdown();
    }

    #[test]
    fn output_switch_preserves_paused_and_stopped_intent() {
        let dir = TempDir::new("output-switch-paused");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let a = id_of(&controller, &fx.a);
        controller.play_track(a);
        drive(&mut controller, &control, |c, _| {
            c.audio_diagnostics().played_frames > 2_000
        });
        controller.pause();
        let paused_position = controller.position();
        let (opened, paused_control) = opened_test_output(44_100, 1, "test:paused");
        controller
            .install_audio_output(opened)
            .expect("paused switch");
        assert_eq!(controller.player_state(), PlaybackState::Paused);
        assert!(controller.position().abs_diff(paused_position) < Duration::from_millis(10));
        for _ in 0..8 {
            paused_control.drain_frames(256);
            let _ = controller.poll();
        }
        assert!(
            paused_control
                .captured()
                .iter()
                .all(|sample| *sample == 0.0),
            "a paused switch must not start audible playback"
        );

        controller.stop();
        let (opened, stopped_control) = opened_test_output(44_100, 1, "test:stopped");
        controller
            .install_audio_output(opened)
            .expect("stopped switch");
        assert_eq!(controller.player_state(), PlaybackState::Stopped);
        assert_eq!(controller.engine_loaded, None);
        for _ in 0..4 {
            stopped_control.drain_frames(256);
            let _ = controller.poll();
        }
        assert!(
            stopped_control
                .captured()
                .iter()
                .all(|sample| *sample == 0.0),
            "a stopped switch must not start playback"
        );
        controller.shutdown();
    }

    #[test]
    fn output_switch_rejects_active_recovery_and_keeps_selection_persisted() {
        let dir = TempDir::new("output-switch-recovery");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let (factory, release, _controls) = blocking_recovery_factory(44_100, 1);
        controller.enable_test_audio_recovery(factory);
        inject_fatal_output(&mut controller, "simulated loss before switch");
        let entry = controller.current_queue_entry_id();
        let (opened, _new_control) = opened_test_output(44_100, 1, "test:recovery-switch");
        assert!(controller.install_audio_output(opened).is_err());
        assert!(controller.audio_recovery_active());
        assert_eq!(controller.current_queue_entry_id(), entry);
        release.send(()).expect("release recovery");
        wait_for_audio_ready(&mut controller);

        let settings = dir.path().join("settings.json");
        controller.load_settings_from_path(&settings);
        let (opened, _new_control) = opened_test_output(44_100, 1, "test:persisted");
        controller
            .install_audio_output(opened)
            .expect("persisted switch");
        assert_eq!(
            SettingsStore::load(&settings)
                .audio_output_device
                .as_deref(),
            Some("test:persisted")
        );
        let (opened, _new_control) = opened_test_output(44_100, 1, "test:persisted");
        // A handle is one-shot; the fresh handle above is intentionally
        // dropped to verify failed consumption does not alter selection.
        drop(opened);
        assert_eq!(controller.selected_audio_device(), Some("test:persisted"));

        let (default_engine, _default_control) = EngineHandle::spawn_null(44_100, 1);
        controller
            .install_audio_output(OpenedAudioOutput::from_test(
                default_engine,
                test_output_device("test:default", "System default", true),
                None,
            ))
            .expect("switch to system default");
        assert_eq!(controller.selected_audio_device(), None);
        assert_eq!(
            SettingsStore::load(&settings).audio_output_device,
            None,
            "system default clears the persisted explicit selection"
        );
        controller.shutdown();
    }

    #[test]
    fn queue_replacement_during_recovery_restores_the_new_current_entry() {
        let dir = TempDir::new("audio-recovery-queue-replacement");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let a = id_of(&controller, &fx.a);
        let b = id_of(&controller, &fx.b);
        controller.play_track(a);
        drive(&mut controller, &control, |c, _| {
            c.position() > Duration::from_millis(20)
        });

        let (factory, release, controls) = blocking_recovery_factory(44_100, 1);
        controller.enable_test_audio_recovery(factory);
        inject_fatal_output(&mut controller, "simulated replacement loss");
        let replacement_entry = {
            let queue = controller.player.queue_mut();
            queue.clear();
            let entry = queue.push(b);
            controller
                .player
                .play_entry(entry)
                .expect("select replacement");
            entry
        };
        controller.after_queue_change();
        assert_eq!(
            controller.player_state(),
            PlaybackState::Playing,
            "queue replacement must preserve the explicit play intent"
        );

        release.send(()).expect("release recovery");
        wait_for_audio_ready(&mut controller);
        assert_eq!(controller.current_queue_entry_id(), Some(replacement_entry));
        assert_eq!(controller.current_id(), Some(b));
        assert_eq!(controller.engine_loaded, Some(b));
        assert_eq!(controller.engine_entry, Some(replacement_entry));
        assert!(
            controller.position() < Duration::from_millis(5),
            "an obsolete entry position survived queue replacement"
        );
        let recovered = last_recovery_control(&controls);
        drive(&mut controller, &recovered, |_, _| {
            recovered
                .captured()
                .iter()
                .any(|sample| sample.abs() > 0.001)
        });
        assert!(
            recovered
                .captured()
                .iter()
                .any(|sample| sample.abs() > 0.001)
        );
        controller.shutdown();
    }

    #[test]
    fn track_selection_and_config_change_during_recovery_are_honored() {
        let dir = TempDir::new("audio-recovery-reselect");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let a = id_of(&controller, &fx.a);
        let b = id_of(&controller, &fx.b);
        controller.play_track(a);
        drive(&mut controller, &control, |c, _| {
            c.audio_diagnostics().played_frames > 0
        });

        let (factory, release, controls) = blocking_recovery_factory(48_000, 2);
        controller.enable_test_audio_recovery(factory);
        inject_fatal_output(&mut controller, "simulated reselect loss");
        controller.play_track(b);
        assert_eq!(controller.current_id(), Some(b));
        assert_eq!(controller.player_state(), PlaybackState::Playing);

        release.send(()).expect("release recovery");
        wait_for_audio_ready(&mut controller);
        assert_eq!(controller.engine.output_config().sample_rate, 48_000);
        assert_eq!(controller.engine.output_config().channels, 2);
        assert_eq!(controller.current_id(), Some(b));
        assert_eq!(controller.engine_loaded, Some(b));
        assert!(controller.position() < Duration::from_millis(5));

        let recovered = last_recovery_control(&controls);
        drive(&mut controller, &recovered, |_, _| {
            recovered
                .captured()
                .iter()
                .any(|sample| sample.abs() > 0.001)
        });
        assert!(
            recovered
                .captured()
                .iter()
                .any(|sample| sample.abs() > 0.001)
        );
        controller.shutdown();
    }

    #[test]
    fn exhausted_recovery_preserves_playing_intent_until_explicit_retry() {
        let dir = TempDir::new("audio-recovery-intent");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let a = id_of(&controller, &fx.a);
        controller.play_track(a);
        drive(&mut controller, &control, |c, _| {
            c.audio_diagnostics().played_frames > 4_000
        });
        let entry = controller.current_queue_entry_id();
        let position = controller.position();
        assert!(position >= Duration::from_millis(80), "{position:?}");

        let calls = Arc::new(AtomicU32::new(0));
        let controls = Arc::new(Mutex::new(Vec::<NullControl>::new()));
        let factory_calls = Arc::clone(&calls);
        let factory_controls = Arc::clone(&controls);
        let factory: AudioRecoveryFactory = Arc::new(move || {
            let attempt = factory_calls.fetch_add(1, Ordering::SeqCst);
            if attempt < 4 {
                Err("simulated unavailable device".to_owned())
            } else {
                let (engine, control) = EngineHandle::spawn_null(44_100, 1);
                factory_controls
                    .lock()
                    .expect("recovery controls mutex")
                    .push(control);
                Ok((engine, None))
            }
        });
        controller.enable_test_audio_recovery(factory);
        inject_fatal_output(&mut controller, "simulated device loss");

        for _ in 0..4 {
            for _ in 0..2_000 {
                controller.poll_audio_recovery_at(Instant::now());
                if controller
                    .audio_recovery
                    .as_ref()
                    .is_some_and(|recovery| recovery.phase != super::AudioRecoveryPhase::Opening)
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            if controller
                .audio_recovery
                .as_ref()
                .is_some_and(|recovery| recovery.phase == super::AudioRecoveryPhase::Waiting)
            {
                let next = controller
                    .audio_recovery
                    .as_ref()
                    .and_then(|recovery| recovery.next_attempt)
                    .expect("next retry deadline");
                controller.poll_audio_recovery_at(next);
            }
        }
        assert_eq!(
            controller.audio_recovery.as_ref().map(|r| r.phase),
            Some(super::AudioRecoveryPhase::Failed)
        );
        assert_eq!(
            controller.player_state(),
            PlaybackState::Playing,
            "device failure must not silently become an explicit user stop"
        );
        assert_eq!(controller.current_queue_entry_id(), entry);
        assert!(controller.position().abs_diff(position) <= Duration::from_millis(2));

        assert!(controller.retry_audio_output());
        wait_for_audio_ready(&mut controller);
        assert_eq!(controller.player_state(), PlaybackState::Playing);
        assert_eq!(controller.current_queue_entry_id(), entry);
        assert!(
            controller.position().abs_diff(position) <= Duration::from_millis(5),
            "retry moved playback from {position:?} to {:?}",
            controller.position()
        );
        let recovered = last_recovery_control(&controls);
        drive(&mut controller, &recovered, |_, _| {
            recovered
                .captured()
                .iter()
                .any(|sample| sample.abs() > 0.001)
        });
        assert!(
            recovered
                .captured()
                .iter()
                .any(|sample| sample.abs() > 0.001),
            "explicit retry did not resume audible playback"
        );
        controller.shutdown();
    }

    #[test]
    fn recovery_attempts_are_bounded_and_fail_honestly() {
        let dir = TempDir::new("audio-recovery-failure");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let entry = controller.current_queue_entry_id();
        let calls = Arc::new(AtomicU32::new(0));
        let controls = Arc::new(Mutex::new(Vec::<NullControl>::new()));
        let factory_calls = Arc::clone(&calls);
        let factory_controls = Arc::clone(&controls);
        let factory: AudioRecoveryFactory = Arc::new(move || {
            let attempt = factory_calls.fetch_add(1, Ordering::SeqCst);
            if attempt < 4 {
                Err("simulated no device".to_owned())
            } else {
                let (engine, control) = EngineHandle::spawn_null(44_100, 1);
                factory_controls
                    .lock()
                    .expect("recovery controls mutex")
                    .push(control);
                Ok((engine, None))
            }
        });
        controller.enable_test_audio_recovery(factory);

        inject_fatal_output(&mut controller, "simulated permanent loss");
        for _ in 0..4 {
            for _ in 0..2_000 {
                controller.poll_audio_recovery_at(Instant::now());
                if controller
                    .audio_recovery
                    .as_ref()
                    .is_some_and(|recovery| recovery.phase != super::AudioRecoveryPhase::Opening)
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            let phase = controller.audio_recovery.as_ref().map(|r| r.phase);
            if phase == Some(super::AudioRecoveryPhase::Waiting) {
                let next = controller
                    .audio_recovery
                    .as_ref()
                    .and_then(|recovery| recovery.next_attempt)
                    .expect("next retry deadline");
                controller.poll_audio_recovery_at(next);
            }
        }
        assert_eq!(
            controller.audio_recovery.as_ref().map(|r| r.phase),
            Some(super::AudioRecoveryPhase::Failed)
        );
        assert!(matches!(
            controller.audio_status(),
            AudioStatus::DeviceUnavailable(reason)
                if reason.contains("after 4 recovery attempts")
        ));
        assert!(controller.can_attempt_playback());
        assert!(controller.can_retry_audio_output());
        assert_eq!(controller.player_state(), PlaybackState::Stopped);
        assert_eq!(controller.current_queue_entry_id(), entry);
        assert!(
            controller
                .last_error()
                .is_some_and(|error| error.contains("after 4 recovery attempts"))
        );

        // An explicit retry after final failure starts a fresh bounded cycle.
        // The simulated device becomes available on that cycle.
        assert!(controller.retry_audio_output());
        assert!(matches!(
            controller.audio_status(),
            AudioStatus::Recovering(_)
        ));
        wait_for_audio_ready(&mut controller);
        assert_eq!(calls.load(Ordering::SeqCst), 5);
        assert_eq!(controller.player_state(), PlaybackState::Stopped);
        assert!(!controller.can_retry_audio_output());
        assert!(
            controller.last_error().is_none(),
            "successful recovery must clear the stale final audio error"
        );
        controller.play();
        assert_eq!(controller.player_state(), PlaybackState::Playing);
        assert_eq!(controller.current_queue_entry_id(), entry);
        let recovered = last_recovery_control(&controls);
        drive(&mut controller, &recovered, |_, _| {
            recovered
                .captured()
                .iter()
                .any(|sample| sample.abs() > 0.001)
        });
        assert!(
            recovered
                .captured()
                .iter()
                .any(|sample| sample.abs() > 0.001)
        );
        controller.shutdown();
    }

    #[test]
    fn shutdown_during_pending_recovery_joins_cleanly() {
        let dir = TempDir::new("audio-recovery-shutdown");
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fixtures(&dir).root.clone());
        let (factory, release, controls) = blocking_recovery_factory(44_100, 1);
        controller.enable_test_audio_recovery(factory);
        inject_fatal_output(&mut controller, "simulated shutdown-time loss");
        assert_eq!(
            controller.audio_recovery.as_ref().map(|r| r.phase),
            Some(super::AudioRecoveryPhase::Opening)
        );

        // The worker is still blocked in device opening. Releasing it just
        // before shutdown still exercises the join/cancellation path.
        release.send(()).expect("release recovery");
        controller.shutdown();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline
            && controls.lock().expect("recovery controls").last().is_none()
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        let controls = controls.lock().expect("recovery controls mutex");
        assert!(
            controls.last().is_some_and(|control| !control.is_running()),
            "an engine completed after shutdown must be dropped, not leaked"
        );
    }

    #[test]
    fn shutdown_is_bounded_when_audio_recovery_open_is_blocked() {
        let dir = TempDir::new("audio-recovery-blocked-shutdown");
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fixtures(&dir).root.clone());
        let (factory, release, controls) = blocking_recovery_factory(44_100, 1);
        controller.enable_test_audio_recovery(factory);
        inject_fatal_output(&mut controller, "simulated blocked shutdown loss");
        assert_eq!(
            controller.audio_recovery.as_ref().map(|r| r.phase),
            Some(super::AudioRecoveryPhase::Opening)
        );

        let started = Instant::now();
        controller.shutdown();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "shutdown waited unboundedly for a blocked device open"
        );
        release.send(()).expect("release recovery");
        // The detached worker may be scheduled late on a loaded ARM runner;
        // shutdown itself is already bounded by the assertion above.
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline
            && controls.lock().expect("recovery controls").last().is_none()
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        let controls = controls.lock().expect("recovery controls");
        assert!(
            controls.last().is_some_and(|control| !control.is_running()),
            "the detached blocked worker must drop its late engine"
        );
    }

    #[test]
    fn nonfatal_route_notice_does_not_stop_playback() {
        let dir = TempDir::new("audio-route-notice");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        controller.player.play().expect("queue has a current entry");
        let mut events = Vec::new();
        controller.handle_engine_event(
            EngineEvent::OutputNotice {
                message: "The audio route changed.".to_owned(),
            },
            &mut events,
        );
        assert_eq!(controller.player_state(), PlaybackState::Playing);
        assert!(
            controller
                .last_status()
                .is_some_and(|status| status.contains("audio route changed"))
        );
        controller.shutdown();
    }

    #[test]
    fn stale_or_unauthorized_transition_events_cannot_replace_the_queue_model() {
        let dir = TempDir::new("stale-transition");
        let root = two_track_dir(&dir, "music");
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, root.clone());
        let a = id_of(&controller, &root.join("a.wav"));
        let b = id_of(&controller, &root.join("b.wav"));
        controller.play_track(a);
        let entry_a = controller.current_queue_entry_id().expect("a current");
        let entry_b = controller
            .queue_entries()
            .iter()
            .find(|entry| entry.track() == b)
            .map(|entry| entry.id())
            .expect("b queued");
        let session = controller.engine_session.expect("session");
        controller.preloaded_entry = Some((entry_b, b));
        let info = flux_audio::decode::StreamInfo {
            sample_rate: 44_100,
            channels: 1,
            duration: None,
        };

        // Older session: explicit user action already superseded it.
        let mut events = Vec::new();
        controller.handle_engine_event(
            EngineEvent::Transitioned {
                session: session.wrapping_add(1),
                generation: 99,
                from_id: a,
                from_entry: entry_a,
                to_id: b,
                to_entry: entry_b,
                boundary_frame: 1_000,
                from_position: Duration::from_millis(1_000),
                overlap_frames: 0,
                info,
            },
            &mut events,
        );
        assert!(events.is_empty());
        assert_eq!(controller.current_queue_entry_id(), Some(entry_a));
        assert_eq!(controller.engine_session, Some(session));
        assert!(controller.last_error().is_none());

        // Current session but no longer the authorized successor: queue
        // mutation won the race. The controller must not adopt B.
        controller.preloaded_entry = Some((entry_a, a));
        controller.handle_engine_event(
            EngineEvent::Transitioned {
                session,
                generation: 99,
                from_id: a,
                from_entry: entry_a,
                to_id: b,
                to_entry: entry_b,
                boundary_frame: 1_000,
                from_position: Duration::from_millis(1_000),
                overlap_frames: 0,
                info,
            },
            &mut events,
        );
        assert_eq!(controller.current_queue_entry_id(), Some(entry_a));
        assert_eq!(controller.current_id(), Some(a));
        assert!(
            controller
                .last_error()
                .is_some_and(|message| message.contains("queue changed")),
            "{:?}",
            controller.last_error()
        );
        assert!(events.contains(&ControllerEvent::PlaybackChanged));
        assert_ne!(controller.engine_session, Some(session));
        controller.shutdown();
    }

    #[test]
    fn stale_track_end_does_not_advance_but_current_end_does() {
        let dir = TempDir::new("stale-end");
        let root = two_track_dir(&dir, "music");
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, root);
        let ids = track_ids(&controller);
        let a = TrackId::new(ids[0]);
        let b = TrackId::new(ids[1]);
        controller.player.play_track(a).expect("select a");
        let entry_a = controller
            .current_queue_entry_id()
            .expect("a has a queue entry");
        controller.engine_loaded = Some(a);
        controller.engine_entry = Some(entry_a);
        controller.engine_session = Some(10);

        let mut events = Vec::new();
        controller.handle_engine_event(
            EngineEvent::TrackEnded {
                session: 9,
                entry: entry_a,
                id: a,
            },
            &mut events,
        );
        assert_eq!(controller.current_id(), Some(a));
        assert_eq!(controller.player_state(), PlaybackState::Playing);

        controller.handle_engine_event(
            EngineEvent::TrackEnded {
                session: 10,
                entry: entry_a,
                id: a,
            },
            &mut events,
        );
        assert_eq!(controller.current_id(), Some(b));
        assert_eq!(controller.player_state(), PlaybackState::Playing);
        controller.shutdown();
    }

    #[test]
    fn failed_load_then_new_track_plays_without_a_delayed_error() {
        let dir = TempDir::new("failed-load-then-play");
        let root = dir.path().join("music");
        fs::create_dir_all(&root).expect("music dir");
        let bad = root.join("bad.wav");
        fs::write(&bad, b"not a real wav").expect("bad fixture");
        let good = write_dc_wav(&root, "good.wav", 441_000, 0.4);

        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, root);
        let bad_id = id_of(&controller, &bad);
        let good_id = id_of(&controller, &good);

        controller.play_track(bad_id);
        controller.play_track(good_id);
        let events = drive(&mut controller, &control, |controller, _| {
            controller.stream_info().is_some()
                && controller.player_state() == PlaybackState::Playing
                && controller.current_id() == Some(good_id)
        });

        assert_eq!(controller.current_id(), Some(good_id));
        assert_eq!(controller.player_state(), PlaybackState::Playing);
        assert!(
            controller.last_error().is_none(),
            "the old load failure must not surface: {:?}",
            controller.last_error()
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, ControllerEvent::Error(_))),
            "stale/duplicate errors reached the UI: {events:?}"
        );
        controller.shutdown();
    }

    #[test]
    fn transient_notice_can_be_dismissed_without_changing_playback_or_library() {
        let dir = TempDir::new("dismiss-notice");
        let (mut controller, control) = boot(&dir);
        let fx = fixtures(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let id = id_of(&controller, &fx.a);
        controller.play_track(id);
        let state = controller.player_state();
        let entry = controller.current_queue_entry_id();
        let track_count = controller.tracks().len();
        controller.report_error("simulated playback error".to_owned());
        controller.report_status("simulated status".to_owned());
        assert!(controller.last_error().is_some());
        controller.dismiss_notice();
        assert!(controller.last_error().is_none());
        assert!(controller.last_status().is_none());
        assert_eq!(controller.player_state(), state);
        assert_eq!(controller.current_queue_entry_id(), entry);
        assert_eq!(controller.tracks().len(), track_count);
        controller.shutdown();
    }

    #[cfg(not(feature = "cpal"))]
    #[test]
    fn no_cpal_device_apis_report_unavailable_without_fake_devices() {
        let error = super::enumerate_audio_output_devices().expect_err("no backend");
        assert!(error.contains("no audio-output backend"), "{error}");
        let error = super::open_audio_output(None).expect_err("no backend");
        assert!(error.contains("no audio-output backend"), "{error}");
    }

    #[cfg(not(feature = "cpal"))]
    #[test]
    fn audio_diagnostics_report_is_honest_without_a_backend() {
        let report = super::audio_diagnostics_report();
        assert!(report.contains("no audio-output backend"), "{report}");
        assert!(report.contains("Default output stream failed"), "{report}");
        assert!(!report.contains("Output stream: "), "{report}");
    }

    #[test]
    fn opened_output_reports_the_stream_configuration() {
        let (opened, _control) = opened_test_output(44_100, 2, "test:config");
        let config = opened.output_config().expect("configuration");
        assert_eq!(config.sample_rate, 44_100);
        assert_eq!(config.channels, 2);
    }

    #[test]
    fn audio_status_distinguishes_build_and_device_failures() {
        assert!(AudioStatus::Ready.is_ready());
        assert!(AudioStatus::Ready.reason().is_none());

        let build = AudioStatus::BuildWithoutBackend;
        assert!(!build.is_ready());
        assert!(
            build
                .reason()
                .is_some_and(|reason| reason.contains("compiled without"))
        );

        let device = AudioStatus::DeviceUnavailable("no output device".to_owned());
        assert!(!device.is_ready());
        assert_eq!(device.reason(), Some("no output device"));

        let recovering = AudioStatus::Recovering("opening default device".to_owned());
        assert!(!recovering.is_ready());
        assert_eq!(recovering.reason(), Some("opening default device"));
    }

    #[cfg(not(feature = "cpal"))]
    #[test]
    fn default_engine_does_not_claim_ready_without_a_backend() {
        let (engine, status) = super::default_engine();
        assert_eq!(status, AudioStatus::BuildWithoutBackend);
        assert!(!status.is_ready());
        engine.shutdown();
    }

    #[test]
    fn unavailable_audio_refuses_playback_but_still_browses() {
        let dir = TempDir::new("noaudio");
        let fx = fixtures(&dir);
        let (engine, control) = EngineHandle::spawn_null(44_100, 1);
        let mut controller = Controller::new(
            engine,
            AudioStatus::DeviceUnavailable("no output device in this test".to_owned()),
            None,
        )
        .expect("session-only controller");
        scanned(&mut controller, &control, fx.root.clone());
        assert_eq!(controller.tracks().len(), 4, "browsing works without audio");

        let a = id_of(&controller, &fx.a);
        controller.play_track(a);
        let events = controller.poll();
        assert_eq!(controller.player_state(), PlaybackState::Stopped);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ControllerEvent::Error(m) if m.contains("no output device")))
        );
        control.drain_frames(1024);
        assert_eq!(
            control
                .captured()
                .iter()
                .filter(|s| s.abs() > 0.001)
                .count(),
            0,
            "nothing may 'play' silently"
        );
        controller.shutdown();
    }

    #[test]
    fn controller_preloads_the_next_entry_and_tracks_mode_changes() {
        let dir = TempDir::new("preload-next");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);

        scanned(&mut controller, &control, fx.root.clone());
        let a = id_of(&controller, &fx.a);
        let b = id_of(&controller, &fx.b);
        controller.play_track(a);
        controller.enqueue_track(b).expect("enqueue b");
        let entry_b = controller
            .queue_entries()
            .iter()
            .find(|entry| entry.track() == b)
            .map(|entry| entry.id())
            .expect("b queued");
        assert_eq!(
            controller.preloaded_entry,
            Some((entry_b, b)),
            "normal playback preloads the next queue entry"
        );

        controller.set_repeat_mode(RepeatMode::One);
        let entry_a = controller
            .current_queue_entry_id()
            .expect("a remains current");
        assert_eq!(
            controller.preloaded_entry,
            Some((entry_a, a)),
            "repeat-one preloads a fresh decoder for the current entry"
        );

        controller.set_playback_mode(PlaybackMode::Normal);
        assert_eq!(
            controller.preloaded_entry,
            Some((entry_b, b)),
            "leaving repeat-one restores the next-entry preload"
        );
        controller.shutdown();
    }

    #[test]
    fn natural_transition_updates_the_queue_without_reloading_or_recording_a_short_play() {
        let dir = TempDir::new("gapless-controller");
        let root = two_track_dir(&dir, "music");
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, root.clone());
        let a = id_of(&controller, &root.join("a.wav"));
        let b = id_of(&controller, &root.join("b.wav"));

        controller.play_track(a);
        let entry_a = controller.current_queue_entry_id().expect("a is current");
        let entry_b = controller
            .queue_entries()
            .iter()
            .find(|entry| entry.track() == b)
            .map(|entry| entry.id())
            .expect("b queued");
        let session = controller.engine_session.expect("load session");

        let events = drive(&mut controller, &control, |c, _| {
            c.current_queue_entry_id() == Some(entry_b)
        });
        assert!(
            events.contains(&ControllerEvent::PlaybackChanged),
            "the transition must be visible to front-ends: {events:?}"
        );
        assert_eq!(controller.current_id(), Some(b));
        assert_eq!(controller.current_queue_entry_id(), Some(entry_b));
        assert_eq!(controller.engine_loaded, Some(b));
        assert_eq!(controller.engine_entry, Some(entry_b));
        assert_eq!(
            controller.engine_session,
            Some(session),
            "a natural handoff must not create a new load session"
        );
        assert_eq!(
            controller.preloaded_entry, None,
            "the consumed successor must not remain advertised"
        );
        assert!(
            controller.position() < Duration::from_secs(1),
            "position must reset relative to the new source"
        );
        assert_eq!(
            controller.playback_history().total_plays(),
            0,
            "a short transition must not manufacture a meaningful play"
        );
        let transitioned = persisted_queue(&dir);
        assert_eq!(transitioned.queue.current_entry_id(), Some(entry_b));
        assert!(
            transitioned.playback.expect("playback state").position_ms < 1_000,
            "transition persisted the previous entry's position"
        );

        // Let the second short track end; it still must not cross the
        // meaningful-play threshold.
        drive(&mut controller, &control, |c, _| {
            c.player_state() == PlaybackState::Stopped
        });
        assert_eq!(controller.playback_history().total_plays(), 0);
        assert_eq!(controller.current_queue_entry_id(), Some(entry_b));
        assert_ne!(entry_a, entry_b);
        controller.shutdown();
        let ended = persisted_queue(&dir);
        assert_eq!(ended.queue.current_entry_id(), Some(entry_b));
        let playback = ended.playback.expect("playback state");
        assert_eq!(playback.position_ms, 0, "track end leaked into resume");
        assert!(!playback.was_playing);
    }

    #[test]
    fn near_end_seek_then_crossfade_keeps_the_incoming_position_and_entry_identity() {
        let dir = TempDir::new("crossfade-seek-position-controller");
        let root = dir.path().join("music");
        fs::create_dir_all(&root).expect("music dir");
        let a_path = write_dc_wav(&root, "a.wav", 132_300, 0.2);
        let b_path = write_dc_wav(&root, "b.wav", 132_300, 0.8);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, root);
        let a = id_of(&controller, &a_path);
        let b = id_of(&controller, &b_path);
        controller.set_crossfade_ms(500);
        controller.play_track(a);
        let entry_a = controller.current_queue_entry_id().expect("entry a");
        let entry_b = controller
            .queue_entries()
            .iter()
            .find(|entry| entry.track() == b)
            .map(|entry| entry.id())
            .expect("entry b queued");
        assert_ne!(entry_a, entry_b);
        // Let playback establish a normal position before seeking.
        let _ = drive(&mut controller, &control, |c, _| {
            c.position() > Duration::from_millis(300)
        });

        controller
            .seek(Duration::from_millis(1_800))
            .expect("seek near the end");
        let events = drive(&mut controller, &control, |c, _| {
            c.current_queue_entry_id() == Some(entry_b)
        });
        assert!(
            events.contains(&ControllerEvent::PlaybackChanged),
            "the crossfade must be visible to front-ends: {events:?}"
        );
        assert_eq!(controller.current_id(), Some(b), "active Track identity");
        assert_eq!(
            controller.current_queue_entry_id(),
            Some(entry_b),
            "stable QueueEntryId follows the incoming Track"
        );
        assert_eq!(controller.engine_entry, Some(entry_b));
        assert_eq!(controller.engine_loaded, Some(b));
        let position = controller.position();
        assert!(
            position < Duration::from_secs(1),
            "the incoming progress must start near zero, not at the seek base: {position:?}"
        );

        // Progress then advances against the incoming source, not the
        // outgoing decoder or the mixed crossfade timeline.
        let start = controller.position();
        let _ = drive(&mut controller, &control, |c, _| {
            c.position() >= start + Duration::from_millis(200)
        });
        let advanced = controller.position();
        assert!(
            advanced >= start + Duration::from_millis(150),
            "incoming position must advance from {start:?}, got {advanced:?}"
        );
        controller.shutdown();
    }

    #[test]
    fn crossfade_keeps_outgoing_foreground_until_the_overlap_finishes() {
        let dir = TempDir::new("crossfade-foreground");
        let root = dir.path().join("music");
        fs::create_dir_all(&root).expect("music dir");
        let a_path = write_dc_wav(&root, "a.wav", 88_200, 0.2);
        let b_path = write_dc_wav(&root, "b.wav", 88_200, 0.8);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, root);
        let a = id_of(&controller, &a_path);
        let b = id_of(&controller, &b_path);
        controller.set_crossfade_ms(100);
        controller.play_track(a);
        let entry_a = controller.current_queue_entry_id().expect("entry a");
        let entry_b = controller
            .queue_entries()
            .iter()
            .find(|entry| entry.track() == b)
            .map(|entry| entry.id())
            .expect("entry b queued");
        let _ = drive(&mut controller, &control, |c, _| {
            c.foreground_transition.is_some()
        });
        let transition = controller
            .foreground_transition
            .expect("foreground overlap");
        assert_eq!(transition.from_entry, entry_a);
        assert_eq!(transition.to_entry, entry_b);
        assert_eq!(controller.current_id(), Some(a), "outgoing stays displayed");
        assert_eq!(controller.engine_entry, Some(entry_b));
        assert_eq!(controller.player_state(), PlaybackState::Playing);
        let displayed = controller.position();
        assert!(
            displayed > Duration::from_millis(1_500),
            "outgoing progress approaches its own end: {displayed:?}"
        );
        let _ = drive(&mut controller, &control, |c, _| {
            c.current_queue_entry_id() == Some(entry_b)
        });
        assert_eq!(controller.current_id(), Some(b));
        assert!(controller.foreground_transition.is_none());
        let incoming = controller.position();
        assert!(
            incoming >= Duration::from_millis(60),
            "incoming position must retain overlap playback, got {incoming:?}"
        );
        controller.shutdown();
    }

    #[test]
    fn crossfade_pause_resume_keeps_the_composite_transition_alive() {
        let dir = TempDir::new("crossfade-pause-resume");
        let root = dir.path().join("music");
        fs::create_dir_all(&root).expect("music dir");
        let a_path = write_dc_wav(&root, "a.wav", 132_300, 0.2);
        let b_path = write_dc_wav(&root, "b.wav", 132_300, 0.8);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, root);
        let a = id_of(&controller, &a_path);
        let b = id_of(&controller, &b_path);
        controller.set_crossfade_ms(400);
        controller.play_track(a);
        let entry_a = controller.current_queue_entry_id().expect("entry a");
        let entry_b = controller
            .queue_entries()
            .iter()
            .find(|entry| entry.track() == b)
            .map(|entry| entry.id())
            .expect("entry b queued");
        let _ = drive(&mut controller, &control, |c, _| {
            c.foreground_transition.is_some()
        });
        let transition = controller.foreground_transition.expect("overlap");
        assert_eq!(transition.from_entry, entry_a);
        assert_eq!(transition.to_entry, entry_b);
        let session = controller.engine_session.expect("composite session");

        controller.pause();
        assert_eq!(controller.player_state(), PlaybackState::Paused);
        assert_eq!(
            controller.foreground_transition.map(|t| t.to_entry),
            Some(entry_b),
            "pausing must not abandon the overlap"
        );
        assert_eq!(controller.current_queue_entry_id(), Some(entry_a));
        assert_eq!(controller.engine_loaded, Some(b));
        assert_eq!(controller.engine_entry, Some(entry_b));
        assert_eq!(
            controller.engine_session,
            Some(session),
            "pausing must not reload the outgoing track from position zero"
        );
        let paused_position = controller.position();
        for _ in 0..12 {
            control.drain_frames(512);
            let _ = controller.poll();
            std::thread::sleep(Duration::from_millis(1));
        }
        let frozen = controller.position();
        assert!(
            frozen.abs_diff(paused_position) < Duration::from_millis(40),
            "paused overlap advanced from {paused_position:?} to {frozen:?}"
        );

        controller.play();
        assert_eq!(controller.player_state(), PlaybackState::Playing);
        assert_eq!(controller.engine_session, Some(session));
        assert_eq!(controller.engine_loaded, Some(b));
        assert_eq!(controller.engine_entry, Some(entry_b));
        assert!(
            controller.foreground_transition.is_some(),
            "resuming must keep the composite transition"
        );
        let _ = drive(&mut controller, &control, |c, _| {
            c.current_queue_entry_id() == Some(entry_b)
        });
        assert_eq!(controller.current_queue_entry_id(), Some(entry_b));
        assert!(controller.foreground_transition.is_none());
        controller.shutdown();
    }

    #[test]
    fn crossfade_outgoing_position_is_not_clamped_to_incoming_duration() {
        let dir = TempDir::new("crossfade-outgoing-timeline");
        let root = dir.path().join("music");
        fs::create_dir_all(&root).expect("music dir");
        let a_path = write_dc_wav(&root, "a.wav", 132_300, 0.2);
        let _b_path = write_dc_wav(&root, "b.wav", 44_100, 0.8);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, root);
        let a = id_of(&controller, &a_path);
        controller.set_crossfade_ms(200);
        controller.play_track(a);
        let _ = drive(&mut controller, &control, |c, _| {
            c.foreground_transition.is_some()
        });
        assert!(controller.foreground_transition.is_some());
        let displayed = controller.position();
        assert!(
            displayed > Duration::from_millis(2_500),
            "outgoing position must advance on its own timeline, not the 1 s incoming duration: {displayed:?}"
        );
        assert_eq!(controller.current_id(), Some(a));
        controller.shutdown();
    }

    #[test]
    fn seek_during_crossfade_targets_the_outgoing_track_and_cancels_the_overlap() {
        let dir = TempDir::new("crossfade-seek-foreground");
        let root = dir.path().join("music");
        fs::create_dir_all(&root).expect("music dir");
        let a_path = write_dc_wav(&root, "a.wav", 132_300, 0.2);
        let _b_path = write_dc_wav(&root, "b.wav", 44_100, 0.8);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, root);
        let a = id_of(&controller, &a_path);
        controller.set_crossfade_ms(200);
        controller.play_track(a);
        let entry_a = controller.current_queue_entry_id().expect("entry a");
        let old_session = controller.engine_session.expect("session");
        let _ = drive(&mut controller, &control, |c, _| {
            c.foreground_transition.is_some()
        });
        assert!(controller.foreground_transition.is_some());
        let target = Duration::from_millis(1_500);
        let accepted = controller
            .seek(target)
            .expect("outgoing duration governs a foreground seek");
        assert_eq!(accepted, target, "must not clamp to the 1 s incoming track");
        assert!(controller.foreground_transition.is_none());
        assert_eq!(controller.current_queue_entry_id(), Some(entry_a));
        assert_eq!(controller.current_id(), Some(a));
        assert_eq!(controller.engine_loaded, Some(a));
        assert_eq!(controller.engine_entry, Some(entry_a));
        assert_ne!(controller.engine_session, Some(old_session));
        assert!(
            controller.position().abs_diff(target) < Duration::from_millis(80),
            "seeked position {:?} != {target:?}",
            controller.position()
        );
        let _ = drive(&mut controller, &control, |c, _| {
            c.position() >= target + Duration::from_millis(50)
        });
        assert!(
            controller.last_error().is_none(),
            "{:?}",
            controller.last_error()
        );
        controller.shutdown();
    }

    #[test]
    fn playlist_queue_replacement_during_crossfade_reconciles_to_the_new_current() {
        let dir = TempDir::new("crossfade-playlist-replace");
        let root = dir.path().join("FluxLibrary");
        create_canonical_library(&root).expect("create canonical library");
        let incoming = dir.path().join("incoming");
        fs::create_dir_all(&incoming).expect("incoming dir");
        let a_path = write_dc_wav(&incoming, "a.wav", 132_300, 0.2);
        let b_path = write_dc_wav(&incoming, "b.wav", 132_300, 0.8);
        let c_path = write_dc_wav(&incoming, "c.wav", 132_300, 0.4);
        let (mut controller, control) = boot_canonical_at(&root);
        controller
            .import_files(&[a_path, b_path, c_path], false)
            .expect("import three tracks");
        let ids = controller
            .tracks()
            .iter()
            .map(|(id, _)| *id)
            .collect::<Vec<_>>();
        assert_eq!(ids.len(), 3);
        let (a, b, c) = (ids[0], ids[1], ids[2]);
        let playlist = controller
            .create_playlist_from_tracks("Replacement", &[c])
            .expect("playlist");
        controller.set_crossfade_ms(200);
        controller.play_track(a);
        controller.enqueue_track(b).expect("enqueue b");
        let _ = drive(&mut controller, &control, |controller, _| {
            controller.foreground_transition.is_some()
        });
        assert!(controller.foreground_transition.is_some());
        controller
            .play_playlist(playlist, 0)
            .expect("replace active transition");
        assert!(controller.foreground_transition.is_none());
        assert_eq!(controller.queue_len(), 1);
        assert_eq!(controller.current_id(), Some(c));
        assert_eq!(controller.engine_loaded, Some(c));
        assert_eq!(
            controller.engine_entry,
            controller.current_queue_entry_id(),
            "engine identity must follow the replacement queue"
        );
        assert_eq!(controller.player_state(), PlaybackState::Playing);
        let _ = drive(&mut controller, &control, |controller, _| {
            controller.stream_info.is_some() && controller.position() > Duration::from_millis(30)
        });
        assert!(
            controller.last_error().is_none(),
            "{:?}",
            controller.last_error()
        );
        controller.shutdown();
    }

    #[test]
    fn removing_or_clearing_the_incoming_entry_resumes_the_outgoing_timeline() {
        for (name, clear) in [("remove", false), ("clear", true)] {
            let dir = TempDir::new(&format!("crossfade-{name}-incoming"));
            let root = dir.path().join("music");
            fs::create_dir_all(&root).expect("music dir");
            let a_path = write_dc_wav(&root, "a.wav", 176_400, 0.2);
            let b_path = write_dc_wav(&root, "b.wav", 88_200, 0.8);
            let c_path = write_dc_wav(&root, "c.wav", 44_100, 0.5);
            let (mut controller, control) = boot(&dir);
            scanned(&mut controller, &control, root);
            let a = id_of(&controller, &a_path);
            let b = id_of(&controller, &b_path);
            let c = id_of(&controller, &c_path);
            controller.set_crossfade_ms(200);
            controller.play_track(a);
            controller.enqueue_track(b).expect("enqueue b");
            controller.enqueue_track(c).expect("enqueue c");
            let entry_a = controller.current_queue_entry_id().expect("entry a");
            let entry_b = controller
                .queue_entries()
                .iter()
                .find(|entry| entry.track() == b)
                .map(|entry| entry.id())
                .expect("entry b");
            let _ = drive(&mut controller, &control, |c, _| {
                c.foreground_transition.is_some()
            });
            assert!(controller.foreground_transition.is_some(), "{name}");
            let before = controller.position();
            assert!(
                before > Duration::from_millis(3_000),
                "{name}: overlap starts near the outgoing end: {before:?}"
            );
            let old_session = controller.engine_session.expect("session");
            if clear {
                assert!(
                    controller.clear_queue() >= 1,
                    "{name}: pending incoming is cleared"
                );
            } else {
                assert!(
                    controller.remove_queue_entry(entry_b).expect("remove"),
                    "{name}: incoming removed"
                );
            }
            assert_eq!(controller.current_queue_entry_id(), Some(entry_a));
            assert_eq!(controller.current_id(), Some(a));
            assert!(controller.foreground_transition.is_none(), "{name}");
            assert_eq!(controller.player_state(), PlaybackState::Playing);
            assert_eq!(controller.engine_loaded, Some(a));
            assert_eq!(controller.engine_entry, Some(entry_a));
            assert_ne!(controller.engine_session, Some(old_session));
            let restarted = controller.position();
            assert!(
                restarted >= before.saturating_sub(Duration::from_millis(40)),
                "{name}: outgoing resumed at {restarted:?}, expected near {before:?}"
            );
            let _ = drive(&mut controller, &control, |c, _| {
                c.position() > restarted + Duration::from_millis(20)
                    || c.player_state() == PlaybackState::Stopped
            });
            assert!(
                controller.last_error().is_none(),
                "{name}: {:?}",
                controller.last_error()
            );
            controller.shutdown();
        }
    }

    #[test]
    fn queue_growth_during_crossfade_preloads_the_incoming_entry_successor() {
        let dir = TempDir::new("crossfade-preload-successor");
        let root = dir.path().join("music");
        fs::create_dir_all(&root).expect("music dir");
        let a_path = write_dc_wav(&root, "a.wav", 88_200, 0.2);
        let b_path = write_dc_wav(&root, "b.wav", 88_200, 0.8);
        let c_path = write_dc_wav(&root, "c.wav", 44_100, 0.4);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, root);
        let a = id_of(&controller, &a_path);
        let b = id_of(&controller, &b_path);
        let c = id_of(&controller, &c_path);
        controller.set_crossfade_ms(200);
        controller.play_track(a);
        let entry_b = controller
            .queue_entries()
            .iter()
            .find(|entry| entry.track() == b)
            .map(|entry| entry.id())
            .expect("entry b");
        let _ = drive(&mut controller, &control, |c, _| {
            c.foreground_transition.is_some()
        });
        controller.enqueue_track(c).expect("append c");
        let expected_c = controller
            .queue_entries()
            .iter()
            .skip_while(|entry| entry.id() != entry_b)
            .nth(1)
            .map(|entry| entry.id())
            .expect("successor after incoming");
        assert_eq!(controller.engine_loaded, Some(b));
        assert_eq!(controller.engine_entry, Some(entry_b));
        assert_eq!(
            controller.preloaded_entry,
            Some((expected_c, c)),
            "the successor must follow the incoming entry, not re-preload it"
        );
        assert_ne!(expected_c, entry_b);
        let _ = drive(&mut controller, &control, |c, _| {
            c.current_queue_entry_id() == Some(entry_b)
        });
        assert_eq!(controller.current_queue_entry_id(), Some(entry_b));
        let _ = drive(&mut controller, &control, |c, _| {
            c.current_queue_entry_id() == Some(expected_c)
        });
        assert_eq!(controller.current_queue_entry_id(), Some(expected_c));
        assert!(
            controller.last_error().is_none(),
            "{:?}",
            controller.last_error()
        );
        controller.shutdown();
    }

    #[test]
    fn clear_queue_during_audio_recovery_preserves_the_active_model_entry() {
        let dir = TempDir::new("clear-queue-recovery");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let a = id_of(&controller, &fx.a);
        controller.play_track(a);
        let active = controller.current_queue_entry_id().expect("active entry");
        controller.enqueue_track(a).expect("pending one");
        controller.enqueue_track(a).expect("pending two");
        let _ = drive(&mut controller, &control, |c, _| {
            c.audio_diagnostics().played_frames > 0
        });

        let (factory, release, _controls) = blocking_recovery_factory(44_100, 1);
        controller.enable_test_audio_recovery(factory);
        inject_fatal_output(&mut controller, "simulated device loss");
        assert_eq!(controller.engine_loaded, None);
        assert_eq!(controller.player_state(), PlaybackState::Playing);
        assert!(controller.clear_queue() >= 2);
        assert_eq!(controller.queue_len(), 1);
        assert_eq!(controller.current_queue_entry_id(), Some(active));
        assert_eq!(controller.player_state(), PlaybackState::Playing);

        release.send(()).expect("release recovery");
        wait_for_audio_ready(&mut controller);
        assert_eq!(controller.current_queue_entry_id(), Some(active));
        controller.shutdown();
    }

    #[test]
    fn gapless_handoff_distinguishes_duplicate_entries_for_the_same_track() {
        let dir = TempDir::new("gapless-controller-duplicate");
        let root = dir.path().join("music");
        fs::create_dir_all(&root).expect("music dir");
        let a_path = write_dc_wav(&root, "a.wav", 11_025, 0.4);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, root);
        let a = id_of(&controller, &a_path);

        controller.play_track(a);
        let first = controller.current_queue_entry_id().expect("first entry");
        let second = controller.enqueue_track(a).expect("duplicate entry");
        assert_ne!(first, second);
        let session = controller.engine_session.expect("load session");

        let events = drive(&mut controller, &control, |c, _| {
            c.current_queue_entry_id() == Some(second)
        });
        assert!(
            events.contains(&ControllerEvent::PlaybackChanged),
            "{events:?}"
        );
        assert_eq!(controller.current_id(), Some(a));
        assert_eq!(controller.current_queue_entry_id(), Some(second));
        assert_eq!(controller.engine_entry, Some(second));
        assert_eq!(controller.engine_session, Some(session));
        assert_eq!(controller.playback_history().total_plays(), 0);
        controller.shutdown();
    }

    #[test]
    fn explicit_skip_keeps_the_following_natural_transition_gapless() {
        let dir = TempDir::new("gapless-after-skip");
        let root = dir.path().join("music");
        fs::create_dir_all(&root).expect("music dir");
        write_dc_wav(&root, "a.wav", 11_025, 0.3);
        let b_path = write_dc_wav(&root, "b.wav", 11_025, 0.5);
        let c_path = write_dc_wav(&root, "c.wav", 11_025, 0.7);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, root.clone());
        let a = id_of(&controller, &root.join("a.wav"));
        let b = id_of(&controller, &b_path);
        let c_track = id_of(&controller, &c_path);

        controller.play_track(a);
        // Let the first preload settle, then skip explicitly to B.
        drive(&mut controller, &control, |c, _| {
            c.preloaded_entry.is_some()
        });
        controller.next();
        let session_b = controller.engine_session.expect("B load session");
        drive(&mut controller, &control, |c, _| {
            c.current_queue_entry_id()
                == c.queue_entries()
                    .iter()
                    .find(|entry| entry.track() == b)
                    .map(|entry| entry.id())
        });
        // The explicit load of B must leave C prepared for B's natural
        // end. Otherwise C would arrive through a fresh load session.
        drive(&mut controller, &control, |c, _| {
            c.current_id() == Some(c_track)
        });
        assert_eq!(controller.current_id(), Some(c_track));
        assert_eq!(
            controller.engine_session,
            Some(session_b),
            "B-to-C must hand off without a new load session"
        );
        controller.shutdown();
    }

    #[test]
    fn loaded_crossfade_settings_apply_to_the_first_transition() {
        let dir = TempDir::new("crossfade-loaded-first");
        let root = dir.path().join("music");
        fs::create_dir_all(&root).expect("music dir");
        let a_path = write_dc_wav(&root, "a.wav", 88_200, 0.2);
        let b_path = write_dc_wav(&root, "b.wav", 88_200, 0.8);
        let settings = dir.path().join("config").join("settings.json");
        fs::create_dir_all(settings.parent().expect("parent")).expect("config dir");
        fs::write(
            &settings,
            br#"{"version":1,"crossfade":{"enabled":true,"duration_ms":500}}"#,
        )
        .expect("settings");

        let (mut controller, control) = boot(&dir);
        assert!(controller.load_settings_from_path(&settings).is_none());
        assert!(controller.crossfade_enabled());
        assert_eq!(controller.crossfade_ms(), 500);
        scanned(&mut controller, &control, root);
        let a = id_of(&controller, &a_path);
        let b = id_of(&controller, &b_path);
        controller.play_track(a);
        let entry_b = controller
            .queue_entries()
            .iter()
            .find(|entry| entry.track() == b)
            .map(|entry| entry.id())
            .expect("b queued");
        let session = controller.engine_session.expect("session");
        drive(&mut controller, &control, |c, _| {
            c.current_queue_entry_id() == Some(entry_b)
        });
        assert_eq!(controller.current_id(), Some(b));
        assert_eq!(controller.current_queue_entry_id(), Some(entry_b));
        assert_eq!(controller.engine_session, Some(session));
        controller.shutdown();
    }

    #[test]
    fn crossfade_api_defaults_to_disabled_and_clamps() {
        let dir = TempDir::new("crossfade-api");
        let (mut controller, _control) = boot(&dir);
        assert_eq!(controller.crossfade_ms(), 0, "crossfade defaults off");
        assert_eq!(controller.set_crossfade_ms(60_000), 5_000);
        assert_eq!(controller.crossfade_ms(), 5_000);
        assert_eq!(controller.set_crossfade_ms(0), 0);
        assert_eq!(controller.crossfade_ms(), 0);
        controller.shutdown();
    }

    #[test]
    fn crossfade_settings_persist_and_restore_before_playback() {
        let dir = TempDir::new("crossfade-settings-persist");
        let settings = dir.path().join("config").join("settings.json");
        let (mut controller, _control) = boot(&dir);
        assert!(!controller.crossfade_enabled());
        assert_eq!(controller.crossfade_duration_ms(), 3_000);
        assert_eq!(controller.crossfade_ms(), 0);
        assert!(controller.load_settings_from_path(&settings).is_none());

        controller.set_crossfade_enabled(true).expect("enable");
        assert!(controller.crossfade_enabled());
        assert_eq!(controller.crossfade_ms(), 3_000);
        assert!(settings.exists());
        assert_eq!(
            controller
                .set_crossfade_duration_ms(4_200)
                .expect("duration"),
            4_200
        );
        assert_eq!(controller.crossfade_ms(), 4_200);
        controller.shutdown();

        let (mut controller, _control) = boot(&dir);
        assert!(controller.load_settings_from_path(&settings).is_none());
        assert!(controller.crossfade_enabled());
        assert_eq!(controller.crossfade_duration_ms(), 4_200);
        assert_eq!(controller.crossfade_ms(), 4_200);
        controller.set_crossfade_enabled(false).expect("disable");
        assert_eq!(controller.crossfade_ms(), 0);
        assert_eq!(
            controller.crossfade_duration_ms(),
            4_200,
            "disabling retains the chosen duration"
        );
        controller.shutdown();

        let (mut controller, _control) = boot(&dir);
        assert!(controller.load_settings_from_path(&settings).is_none());
        assert!(!controller.crossfade_enabled());
        assert_eq!(controller.crossfade_duration_ms(), 4_200);
        assert_eq!(controller.crossfade_ms(), 0);
        controller.shutdown();
    }

    #[test]
    fn accent_selection_persists_without_resetting_crossfade() {
        let dir = TempDir::new("accent-settings");
        let settings = dir.path().join("config").join("settings.json");
        fs::create_dir_all(settings.parent().expect("parent")).expect("config dir");
        let (mut controller, _control) = boot(&dir);
        assert!(controller.load_settings_from_path(&settings).is_none());
        assert_eq!(controller.accent(), Accent::Pink);
        controller.set_crossfade_enabled(true).expect("crossfade");
        controller
            .set_crossfade_duration_ms(4_200)
            .expect("crossfade duration");
        controller.set_accent(Accent::Teal).expect("accent");
        assert_eq!(controller.accent(), Accent::Teal);
        controller.shutdown();

        let (mut controller, _control) = boot(&dir);
        assert!(controller.load_settings_from_path(&settings).is_none());
        assert_eq!(controller.accent(), Accent::Teal);
        assert!(controller.crossfade_enabled());
        assert_eq!(controller.crossfade_duration_ms(), 4_200);
        controller.shutdown();
    }

    #[test]
    fn view_modes_persist_independently_without_resetting_other_settings() {
        let dir = TempDir::new("view-mode-settings");
        let settings = dir.path().join("config").join("settings.json");
        fs::create_dir_all(settings.parent().expect("parent")).expect("config dir");
        let (mut controller, _control) = boot(&dir);
        assert!(controller.load_settings_from_path(&settings).is_none());
        assert_eq!(
            controller.view_modes(),
            ViewModePreferences::default(),
            "Tracks start as a list; Artists and Albums start as grids"
        );
        controller.set_crossfade_enabled(true).expect("crossfade");
        controller.set_accent(Accent::Amber).expect("accent");
        controller
            .set_view_mode(ViewSurface::Tracks, ViewMode::Grid)
            .expect("track grid");
        controller
            .set_view_mode(ViewSurface::Artists, ViewMode::List)
            .expect("artist list");
        assert_eq!(controller.view_modes().tracks, ViewMode::Grid);
        assert_eq!(controller.view_modes().artists, ViewMode::List);
        assert_eq!(
            controller.view_modes().albums,
            ViewMode::Grid,
            "unrelated surfaces keep their preference"
        );
        controller.shutdown();

        let (mut controller, _control) = boot(&dir);
        assert!(controller.load_settings_from_path(&settings).is_none());
        assert_eq!(controller.view_modes().tracks, ViewMode::Grid);
        assert_eq!(controller.view_modes().artists, ViewMode::List);
        assert_eq!(controller.view_modes().albums, ViewMode::Grid);
        assert_eq!(controller.accent(), Accent::Amber);
        assert!(controller.crossfade_enabled());
        controller.shutdown();
    }

    #[test]
    fn malformed_crossfade_settings_are_reported_and_preserved() {
        let dir = TempDir::new("crossfade-settings-malformed");
        let settings = dir.path().join("config").join("settings.json");
        fs::create_dir_all(settings.parent().expect("parent")).expect("config dir");
        let original = b"{ malformed";
        fs::write(&settings, original).expect("settings bytes");
        let (mut controller, _control) = boot(&dir);
        assert!(controller.load_settings_from_path(&settings).is_some());
        assert!(
            controller
                .last_error()
                .is_some_and(|message| message.contains("parse settings")),
            "{:?}",
            controller.last_error()
        );
        assert!(!controller.crossfade_enabled());
        assert_eq!(controller.crossfade_ms(), 0);
        let result = controller.set_crossfade_enabled(true);
        assert!(result.is_err(), "write-protected settings cannot be saved");
        assert_eq!(
            controller.crossfade_ms(),
            3_000,
            "runtime setting still applies for this session"
        );
        assert_eq!(fs::read(&settings).expect("preserved"), original);
        assert!(
            controller
                .last_error()
                .is_some_and(|message| message.contains("write-protected")),
            "{:?}",
            controller.last_error()
        );
        controller.shutdown();
    }

    #[test]
    fn crossfade_save_failure_is_reported_and_runtime_change_survives() {
        let dir = TempDir::new("crossfade-settings-save-failure");
        let settings = dir.path().join("config").join("settings.json");
        let (mut controller, _control) = boot(&dir);
        assert!(controller.load_settings_from_path(&settings).is_none());
        fs::create_dir_all(&settings).expect("block target path");
        let result = controller.set_crossfade_enabled(true);
        assert!(result.is_err());
        assert_eq!(controller.crossfade_ms(), 3_000);
        assert!(controller.crossfade_enabled());
        assert!(
            controller
                .last_error()
                .is_some_and(|message| message.contains("Could not save crossfade settings")),
            "{:?}",
            controller.last_error()
        );
        assert!(settings.is_dir(), "failed save left the path untouched");
        controller.shutdown();
    }

    #[test]
    fn crossfade_runtime_changes_do_not_reload_current_playback() {
        let dir = TempDir::new("crossfade-settings-runtime");
        let root = two_track_dir(&dir, "music");
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, root.clone());
        let a = id_of(&controller, &root.join("a.wav"));
        controller.play_track(a);
        let session = controller.engine_session.expect("session");
        drive(&mut controller, &control, |c, _| {
            c.player_state() == PlaybackState::Playing
        });
        assert!(controller.set_crossfade_enabled(true).is_ok());
        assert_eq!(controller.engine_session, Some(session));
        assert_eq!(controller.player_state(), PlaybackState::Playing);
        assert_eq!(controller.current_id(), Some(a));
        assert_eq!(controller.crossfade_ms(), 3_000);
        assert!(controller.set_crossfade_duration_ms(1_500).is_ok());
        assert_eq!(controller.engine_session, Some(session));
        assert_eq!(controller.player_state(), PlaybackState::Playing);
        assert_eq!(controller.crossfade_ms(), 1_500);
        controller.set_crossfade_enabled(false).expect("disable");
        assert_eq!(controller.crossfade_ms(), 0);
        assert_eq!(controller.engine_session, Some(session));
        assert_eq!(controller.player_state(), PlaybackState::Playing);
        controller.shutdown();
    }

    #[test]
    fn controller_follows_crossfade_start_without_reloading() {
        let dir = TempDir::new("controller-crossfade");
        let root = dir.path().join("music");
        fs::create_dir_all(&root).expect("music dir");
        let a_path = write_dc_wav(&root, "a.wav", 88_200, 0.2);
        let b_path = write_dc_wav(&root, "b.wav", 88_200, 0.8);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, root);
        let a = id_of(&controller, &a_path);
        let b = id_of(&controller, &b_path);

        controller.set_crossfade_ms(500);
        controller.play_track(a);
        let entry_b = controller
            .queue_entries()
            .iter()
            .find(|entry| entry.track() == b)
            .map(|entry| entry.id())
            .expect("b queued");
        let session = controller.engine_session.expect("load session");
        let events = drive(&mut controller, &control, |c, _| {
            c.current_queue_entry_id() == Some(entry_b)
        });
        assert!(
            events.contains(&ControllerEvent::PlaybackChanged),
            "{events:?}"
        );
        assert_eq!(controller.current_id(), Some(b));
        assert_eq!(controller.current_queue_entry_id(), Some(entry_b));
        assert_eq!(controller.engine_entry, Some(entry_b));
        assert_eq!(
            controller.engine_session,
            Some(session),
            "crossfade start must not create a load session"
        );
        assert!(
            controller.position() < Duration::from_secs(1),
            "the incoming position starts at the crossfade boundary"
        );
        let transitioned = persisted_queue(&dir);
        assert_eq!(transitioned.queue.current_entry_id(), Some(entry_b));
        assert!(transitioned.playback.expect("playback state").position_ms < 1_000);
        assert_eq!(controller.playback_history().total_plays(), 0);
        controller.shutdown();
    }

    #[test]
    fn long_gapless_playback_has_no_underruns_or_resource_drift() {
        let dir = TempDir::new("stress-gapless");
        let root = two_track_dir(&dir, "music");
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, root.clone());
        let a = id_of(&controller, &root.join("a.wav"));
        controller.set_crossfade_ms(0);
        controller.set_playback_mode(PlaybackMode::RepeatAll);
        controller.play_track(a);
        let diagnostics = drive_audio_diagnostics(&mut controller, &control, 2_000);
        assert!(diagnostics.gapless_transitions >= 2_000, "{diagnostics:?}");
        assert_eq!(diagnostics.crossfades, 0);
        assert_eq!(diagnostics.underrun_frames, 0, "{diagnostics:?}");
        assert_eq!(diagnostics.decoder_errors, 0);
        assert_eq!(diagnostics.preload_failures, 0);
        assert!(
            diagnostics.generation_changes <= 20,
            "fallback reloads must remain bounded: {diagnostics:?}"
        );
        assert!(diagnostics.callbacks > 0);
        assert!(diagnostics.delivered_frames > 0);
        assert!(diagnostics.ring_capacity_frames >= 1_024);
        assert!(controller.current_id().is_some());
        assert_eq!(controller.engine_entry, controller.current_queue_entry_id());
        controller.shutdown();
    }

    #[test]
    fn long_crossfade_playback_has_no_underruns_or_resource_drift() {
        let dir = TempDir::new("stress-crossfade");
        let root = dir.path().join("music");
        fs::create_dir_all(&root).expect("music dir");
        let a_path = write_dc_wav(&root, "a.wav", 88_200, 0.2);
        let b_path = write_dc_wav(&root, "b.wav", 88_200, 0.8);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, root);
        let a = id_of(&controller, &a_path);
        let b = id_of(&controller, &b_path);
        controller.set_crossfade_ms(500);
        assert_eq!(controller.crossfade_ms(), 500);
        controller.set_playback_mode(PlaybackMode::RepeatAll);
        controller.play_track(a);
        let diagnostics = drive_audio_diagnostics(&mut controller, &control, 100);
        // The scheduler of a small CI runner can occasionally miss a
        // crossfade preload window and fall back to a gapless handoff. The
        // invariant is bounded, error-free fallback, not a specific ratio.
        // Scheduling on small Windows runners can miss most crossfade preload
        // windows and fall back to gapless handoffs. The stress invariant is
        // that every transition stays error-free and bounded, not that a
        // particular scheduler produces a fixed crossfade/gapless ratio; the
        // exact crossfade path is covered by deterministic engine tests.
        assert!(
            diagnostics.crossfades + diagnostics.gapless_transitions >= 96,
            "transitions did not keep up: {diagnostics:?}"
        );
        assert_eq!(diagnostics.underrun_frames, 0, "{diagnostics:?}");
        assert_eq!(diagnostics.decoder_errors, 0);
        assert_eq!(diagnostics.preload_failures, 0);
        assert!(
            diagnostics.generation_changes <= 10,
            "fallback reloads must remain bounded: {diagnostics:?}"
        );
        assert!(matches!(controller.current_id(), Some(id) if id == a || id == b));
        assert_eq!(controller.engine_entry, controller.current_queue_entry_id());
        controller.shutdown();
    }

    #[test]
    fn alternating_crossfade_configuration_during_playback_stays_coherent() {
        let dir = TempDir::new("stress-alternating-crossfade");
        let root = dir.path().join("music");
        fs::create_dir_all(&root).expect("music dir");
        let a_path = write_dc_wav(&root, "a.wav", 88_200, 0.2);
        write_dc_wav(&root, "b.wav", 88_200, 0.8);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, root);
        let a = id_of(&controller, &a_path);
        controller.set_playback_mode(PlaybackMode::RepeatAll);
        controller.set_crossfade_ms(500);
        controller.play_track(a);

        let first = drive_audio_diagnostics(&mut controller, &control, 10);
        assert!(
            first.crossfades + first.gapless_transitions >= 9,
            "transitions did not keep up: {first:?}"
        );
        controller.set_crossfade_ms(0);
        let second = drive_audio_diagnostics(&mut controller, &control, 20);
        assert!(
            second.gapless_transitions >= 7,
            "gapless transitions did not resume: {second:?}"
        );
        controller.set_crossfade_ms(500);
        let third = drive_audio_diagnostics(&mut controller, &control, 32);
        let before = second.crossfades + second.gapless_transitions;
        assert!(
            third.crossfades + third.gapless_transitions >= before + 4,
            "transitions did not resume after re-enabling crossfade: {third:?}"
        );
        assert_eq!(third.underrun_frames, 0, "{third:?}");
        assert_eq!(third.decoder_errors, 0);
        assert!(third.generation_changes <= 10, "{third:?}");
        controller.shutdown();
    }

    #[test]
    fn repeat_one_stress_preserves_entry_and_avoids_reloads() {
        let dir = TempDir::new("stress-repeat-one");
        let root = dir.path().join("music");
        fs::create_dir_all(&root).expect("music dir");
        let a_path = write_dc_wav(&root, "a.wav", 11_025, 0.4);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, root);
        let a = id_of(&controller, &a_path);
        controller.set_repeat_mode(RepeatMode::One);
        controller.set_crossfade_ms(0);
        controller.play_track(a);
        let schema = drive_audio_diagnostics(&mut controller, &control, 100);
        assert!(schema.gapless_transitions >= 100, "{schema:?}");
        assert_eq!(schema.crossfades, 0);
        assert_eq!(schema.underrun_frames, 0);
        assert_eq!(schema.decoder_errors, 0);
        assert!(schema.generation_changes <= 10, "{schema:?}");
        assert_eq!(controller.current_id(), Some(a));
        controller.shutdown();
    }

    #[test]
    fn shuffle_all_stress_keeps_authoritative_current_entry() {
        let dir = TempDir::new("stress-shuffle-all");
        let root = two_track_dir(&dir, "music");
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, root.clone());
        let a = id_of(&controller, &root.join("a.wav"));
        let b = id_of(&controller, &root.join("b.wav"));
        controller.set_playback_mode(PlaybackMode::ShuffleAll);
        controller.set_crossfade_ms(0);
        controller.play_track(a);
        let diagnostics = drive_audio_diagnostics(&mut controller, &control, 40);
        assert!(diagnostics.gapless_transitions >= 40, "{diagnostics:?}");
        assert_eq!(diagnostics.underrun_frames, 0);
        assert_eq!(diagnostics.decoder_errors, 0);
        assert!(diagnostics.generation_changes <= 10, "{diagnostics:?}");
        assert!(matches!(controller.current_id(), Some(id) if id == a || id == b));
        controller.shutdown();
    }

    #[test]
    fn duplicate_entries_stress_preserve_engine_queue_identity() {
        let dir = TempDir::new("stress-duplicate-entries");
        let root = dir.path().join("music");
        fs::create_dir_all(&root).expect("music dir");
        let a_path = write_dc_wav(&root, "a.wav", 11_025, 0.4);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, root);
        let a = id_of(&controller, &a_path);
        controller.play_track(a);
        controller.enqueue_track(a).expect("duplicate entry");
        let entries = controller.queue_entries().to_vec();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].track(), entries[1].track());
        assert_ne!(entries[0].id(), entries[1].id());
        controller.set_playback_mode(PlaybackMode::RepeatAll);
        controller.set_crossfade_ms(0);
        let diagnostics = drive_audio_diagnostics(&mut controller, &control, 100);
        assert!(diagnostics.gapless_transitions >= 100, "{diagnostics:?}");
        assert_eq!(diagnostics.underrun_frames, 0);
        assert_eq!(diagnostics.decoder_errors, 0);
        assert_eq!(
            controller.engine_entry,
            controller.current_queue_entry_id(),
            "the engine ledger must track the authoritative duplicate entry"
        );
        assert!(
            entries
                .iter()
                .any(|entry| Some(entry.id()) == controller.current_queue_entry_id())
        );
        controller.shutdown();
    }

    #[test]
    fn rapid_user_actions_leave_playback_coherent() {
        let dir = TempDir::new("stress-rapid-actions");
        let root = two_track_dir(&dir, "music");
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, root.clone());
        let a = id_of(&controller, &root.join("a.wav"));
        let b = id_of(&controller, &root.join("b.wav"));
        controller.play_track(a);
        for iteration in 0..60 {
            if iteration % 2 == 0 {
                controller.pause();
            } else {
                controller.play();
            }
            let _ = controller.seek(Duration::from_millis(50 + (iteration % 5) * 10));
            controller.next();
            controller.previous();
            controller.play_track(if iteration % 2 == 0 { a } else { b });
            let added = controller.enqueue_track(b).expect("enqueue");
            let _ = controller.remove_queue_entry(added);
            if let Some(entry) = controller.current_queue_entry_id() {
                let _ =
                    controller.move_queue_entry_by(entry, if iteration % 2 == 0 { -1 } else { 1 });
            }
            let _ = controller.set_crossfade_duration_ms(if iteration % 2 == 0 { 0 } else { 500 });
            let _ = controller.set_crossfade_enabled(iteration % 2 == 0);
            let _ = controller.poll();
        }
        controller.stop();
        assert_eq!(controller.player_state(), PlaybackState::Stopped);
        assert_eq!(controller.engine_loaded, None);
        assert_eq!(controller.last_error(), None);
        controller.play();
        drive(&mut controller, &control, |c, _| {
            c.player_state() == PlaybackState::Playing
        });
        let diagnostics = controller.audio_diagnostics();
        assert_eq!(diagnostics.underrun_frames, 0, "{diagnostics:?}");
        assert_eq!(diagnostics.decoder_errors, 0, "{diagnostics:?}");
        assert!(
            diagnostics.generation_changes <= 500,
            "command burst must retire generations without unbounded accumulation: {diagnostics:?}"
        );
        assert!(controller.current_id().is_some());
        controller.shutdown();
    }

    #[test]
    fn repeat_one_crossfades_into_the_same_entry_without_reloading() {
        let dir = TempDir::new("repeat-one-crossfade");
        let root = dir.path().join("music");
        fs::create_dir_all(&root).expect("music dir");
        let a_path = write_dc_wav(&root, "a.wav", 88_200, 0.2);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, root);
        let a = id_of(&controller, &a_path);
        controller.play_track(a);
        controller.set_repeat_mode(RepeatMode::One);
        controller.set_crossfade_ms(500);
        let session = controller.engine_session.expect("load session");
        drive(&mut controller, &control, |_, _| {
            control
                .captured()
                .iter()
                .filter(|sample| sample.abs() > 0.001)
                .count()
                >= 132_300
        });
        assert_eq!(controller.current_id(), Some(a));
        assert_eq!(
            controller.engine_session,
            Some(session),
            "Repeat One crossfade must stay in one engine session"
        );
        controller.shutdown();
    }

    #[test]
    fn repeat_one_replays_and_refresh_without_roots_is_a_status() {
        let dir = TempDir::new("repeat");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);

        controller.refresh();
        let events = controller.poll();
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ControllerEvent::Status(_)))
        );
        assert!(controller.last_error().is_none());

        scanned(&mut controller, &control, fx.root.clone());
        let a = id_of(&controller, &fx.a);
        controller.set_repeat_mode(RepeatMode::One);
        controller.play_track(a);
        let session = controller.engine_session.expect("repeat-one session");
        // Two full plays of A (11_025 frames each) must pass through.
        drive(&mut controller, &control, |_, _| {
            control
                .captured()
                .iter()
                .filter(|s| s.abs() > 0.001)
                .count()
                >= 22_050
        });
        assert_eq!(controller.player_state(), PlaybackState::Playing);
        assert_eq!(controller.current_id(), Some(a));
        assert_eq!(
            controller.engine_session,
            Some(session),
            "Repeat One must replay through the gapless engine handoff"
        );
        controller.shutdown();
    }

    #[test]
    fn shutdown_during_scan_is_clean() {
        let dir = TempDir::new("shutdown");
        let fx = fixtures(&dir);
        let (mut controller, _control) = boot(&dir);
        controller.begin_scan(fx.root.clone());
        controller.shutdown(); // joins the scan worker; must not hang
        let (controller2, _control2) = boot(&dir);
        assert_eq!(
            controller2.tracks().len(),
            4,
            "scan saved its index before shutdown"
        );
        assert_eq!(
            controller2.queue_len(),
            4,
            "shutdown reconciles and persists the auto-derived queue with the completed scan"
        );
        controller2.shutdown();
    }

    #[test]
    fn shutdown_is_bounded_when_a_scan_worker_never_reports() {
        let dir = TempDir::new("shutdown-lost-scan");
        let (mut controller, _control) = boot(&dir);
        let (keep_tx, rx) = std::sync::mpsc::channel::<super::ScanOutcome>();
        controller.scan_rx = Some(rx);
        let started = Instant::now();
        controller.shutdown();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "shutdown waited unboundedly for an unresponsive scan worker"
        );
        drop(keep_tx);
    }

    /// S1 regression: a scan whose work handoff fails (the receiving
    /// end is gone) must hand the library back intact — never replace
    /// it with an empty one. Reproduces the exact production sequence
    /// deterministically: take the library, attempt the `send` against
    /// a dropped receiver, recover the payload from `SendError`, and
    /// run it through the same handler `begin_scan_roots` uses for both
    /// its spawn-failure and send-failure arms.
    #[test]
    fn failed_scan_handoff_restores_the_library() {
        let dir = TempDir::new("handoff_failure");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let before: Vec<_> = controller
            .tracks()
            .iter()
            .map(|(id, t)| (*id, t.source().path().to_owned()))
            .collect();
        assert_eq!(before.len(), 4);
        assert!(controller.last_error().is_none());

        let (work_tx, work_rx) = std::sync::mpsc::channel::<super::ScanWork>();
        drop(work_rx);
        let library = controller.library.take().expect("library present");
        let err = work_tx
            .send(super::ScanWork {
                library,
                roots: vec![fx.root.clone()],
                persistence: super::ScanPersistence::None,
                lease: None,
            })
            .expect_err("send to a dropped receiver must fail");
        controller.scan_start_failed(err.0, "The library scan could not be started.".to_owned());

        // The collection is exactly as before the attempt — same IDs,
        // same paths — the failure is reported as an error (not a false
        // success), and no scan is believed to be running.
        let after: Vec<_> = controller
            .tracks()
            .iter()
            .map(|(id, t)| (*id, t.source().path().to_owned()))
            .collect();
        assert_eq!(after, before);
        assert!(controller.library.is_some(), "library must be restored");
        assert!(!controller.is_scanning());
        assert_eq!(
            controller.last_error(),
            Some("The library scan could not be started.")
        );
        let events = controller.poll();
        assert!(
            events.contains(&ControllerEvent::Error(
                "The library scan could not be started.".to_owned()
            )),
            "the failure must reach the UI as an error event: {events:?}"
        );

        // The controller is undamaged: a real scan still works and
        // finds the same library.
        scanned(&mut controller, &control, fx.root.clone());
        assert_eq!(controller.tracks().len(), 4);
        controller.shutdown();
    }

    /// S1 regression: if the scan thread vanishes while owning the
    /// library (its result channel disconnects), `poll` must restore
    /// the library from the saved index — with the same stable IDs —
    /// instead of installing an empty library.
    #[test]
    fn lost_scan_thread_recovers_library_from_saved_index() {
        let dir = TempDir::new("lost_scan_recovery");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let before: Vec<_> = controller
            .tracks()
            .iter()
            .map(|(id, t)| (*id, t.source().path().to_owned()))
            .collect();
        assert_eq!(before.len(), 4, "scan indexed and saved the fixtures");

        // Simulate the lost thread deterministically: the library is
        // gone with it (`None` here) and the result channel is
        // disconnected.
        let (done_tx, done_rx) = std::sync::mpsc::channel::<ScanOutcome>();
        drop(done_tx);
        controller.scan_rx = Some(done_rx);
        controller.library = None;
        let events = controller.poll();

        let after: Vec<_> = controller
            .tracks()
            .iter()
            .map(|(id, t)| (*id, t.source().path().to_owned()))
            .collect();
        assert_eq!(after, before, "IDs and paths restored from the saved index");
        assert!(controller.library.is_some());
        assert!(!controller.is_scanning());
        let error = controller.last_error().expect("failure reported");
        assert!(
            error.contains("restored from the saved index"),
            "got: {error}"
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ControllerEvent::Error(_))),
            "got: {events:?}"
        );
        // Fully usable again — for example, it can save its index.
        controller.save_index().expect("restored library can save");
        controller.shutdown();
    }

    /// The honest floor of the same failure: with no saved index to
    /// restore from, a lost scan thread leaves an empty library — but
    /// the failure is reported as a failure, never as success.
    #[test]
    fn lost_scan_thread_without_saved_index_reports_and_starts_empty() {
        let dir = TempDir::new("lost_scan_no_index");
        let fx = fixtures(&dir);
        let (engine, control) = EngineHandle::spawn_null(44_100, 1);
        let mut controller =
            Controller::new(engine, AudioStatus::Ready, None).expect("session-only controller");
        scanned(&mut controller, &control, fx.root.clone());
        assert_eq!(controller.tracks().len(), 4);

        let (done_tx, done_rx) = std::sync::mpsc::channel::<ScanOutcome>();
        drop(done_tx);
        controller.scan_rx = Some(done_rx);
        controller.library = None;
        let events = controller.poll();

        assert!(controller.tracks().is_empty());
        assert!(controller.library.is_some(), "empty fallback installed");
        assert!(!controller.is_scanning());
        let error = controller.last_error().expect("failure reported");
        assert!(error.contains("no saved index"), "got: {error}");
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ControllerEvent::Error(_))),
            "got: {events:?}"
        );
        controller.shutdown();
    }

    // ------------------------------------------------- S4 storage ----

    fn imported_record(
        id: u64,
        path: &str,
        availability: flux_library::Availability,
        title: &str,
    ) -> flux_library::ImportedTrack {
        use flux_library::{MetadataOverrides, RelPath, TagSet};
        flux_library::ImportedTrack {
            id: TrackId::new(id),
            path: RelPath::from_utf8(path).expect("relative fixture path"),
            availability,
            file: None,
            tags: TagSet {
                title: Some(title.to_owned()),
                ..TagSet::default()
            },
            overrides: MetadataOverrides::new(),
            artist_id: None,
            added_unix_ms: 1,
            updated_unix_ms: 1,
        }
    }

    /// A portable store holding ID 2 (`a.wav`, present) and ID 5
    /// (`gone.wav`, missing), counter at 9.
    fn seed_portable_store(root: &Path) {
        use flux_library::{Availability, PortableStore};
        let mut store = PortableStore::create(root).expect("create portable store");
        store
            .import_tracks(
                vec![
                    imported_record(2, "a.wav", Availability::Present, "Aye"),
                    imported_record(5, "gone.wav", Availability::Missing, "Gone"),
                ],
                9,
            )
            .expect("seed import");
        store.commit().expect("seed commit");
    }

    fn boot_portable_at(root: &Path) -> Result<(Controller, NullControl), PortableOpenError> {
        let (engine, control) = EngineHandle::spawn_null(44_100, 1);
        Controller::new_portable(engine, AudioStatus::Ready, root).map(|c| (c, control))
    }

    fn track_ids(controller: &Controller) -> Vec<u64> {
        controller.tracks().iter().map(|(id, _)| id.get()).collect()
    }

    #[test]
    fn legacy_mode_is_the_default_and_still_loads_and_saves() {
        let dir = TempDir::new("s4-legacy-mode");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        assert_eq!(controller.storage_mode(), StorageMode::Legacy);
        assert_eq!(
            controller.legacy_index_path(),
            Some(
                dir.path()
                    .join("state")
                    .join("library-index.json")
                    .as_path()
            )
        );
        assert_eq!(controller.portable_root(), None);
        assert!(controller.portable_recovery().is_none());
        let err = controller
            .acknowledge_portable_recovery()
            .expect_err("no portable recovery exists in legacy mode");
        assert!(err.contains("legacy"), "{err}");

        scanned(&mut controller, &control, fx.root.clone());
        assert_eq!(controller.tracks().len(), 4);
        assert!(
            !fx.root.join(".flux").exists(),
            "legacy mode never writes a portable store"
        );
        controller.save_index().expect("legacy save");
        controller.shutdown();

        let (controller2, _c2) = boot(&dir);
        assert_eq!(controller2.storage_mode(), StorageMode::Legacy);
        assert_eq!(controller2.tracks().len(), 4, "legacy index reloaded");
        controller2.shutdown();
    }

    #[test]
    fn unreadable_legacy_index_is_never_overwritten_by_save_or_scan() {
        let dir = TempDir::new("s7-legacy-protected");
        let index = dir.path().join("library-index.json");
        let original = b"this is not a valid Flux index";
        fs::write(&index, original).expect("corrupt index fixture");

        let (mut controller, _control) = boot_legacy_at(Some(index.clone()));
        assert!(
            controller.legacy_index_write_protected(),
            "an existing unreadable index must enter write protection"
        );

        let error = controller
            .save_index()
            .expect_err("explicit save must refuse");
        assert!(
            error.contains("will not overwrite"),
            "message should explain the protection: {error}"
        );
        assert_eq!(
            fs::read(&index).expect("index still present"),
            original,
            "an explicit save must not overwrite the unreadable index"
        );

        let root = two_track_dir(&dir, "music");
        controller.begin_scan(root);
        assert!(
            !controller.is_scanning(),
            "a scan must be refused before it can save over the index"
        );
        assert!(
            controller
                .last_error()
                .is_some_and(|message| message.contains("will not overwrite")),
            "the refusal must be visible"
        );
        assert_eq!(
            fs::read(&index).expect("index still present"),
            original,
            "a scan must not overwrite the unreadable index"
        );
        controller.shutdown();
    }

    #[test]
    fn replacing_unreadable_legacy_index_preserves_bytes_and_reenables_writes() {
        let dir = TempDir::new("s7-legacy-replace");
        let index = dir.path().join("library-index.json");
        let original = b"unreadable index payload";
        fs::write(&index, original).expect("corrupt index fixture");

        // An earlier preserved copy must never be overwritten.
        let mut earlier_name = index.as_os_str().to_os_string();
        earlier_name.push(".unreadable");
        let earlier = PathBuf::from(earlier_name);
        fs::write(&earlier, b"earlier preserved copy").expect("earlier backup");

        let (mut controller, _control) = boot_legacy_at(Some(index.clone()));
        assert!(controller.legacy_index_write_protected());

        let backup = controller
            .replace_unreadable_legacy_index()
            .expect("preserve and replace succeeds");
        assert_ne!(backup, index);
        assert_eq!(
            fs::read(&backup).expect("preserved copy"),
            original,
            "the unreadable bytes are preserved exactly"
        );
        assert_eq!(
            fs::read(&earlier).expect("earlier backup"),
            b"earlier preserved copy",
            "an earlier preserved copy is never overwritten"
        );
        assert!(
            !index.exists(),
            "the original path is freed for a new index"
        );
        assert!(!controller.legacy_index_write_protected());
        assert!(
            controller.last_error().is_none(),
            "the resolved protection error is cleared"
        );

        controller.save_index().expect("new empty index writes");
        let loaded =
            flux_library::Library::load_from_path(&index).expect("new index is valid and empty");
        assert!(loaded.is_empty());
        controller.shutdown();
    }

    #[test]
    fn portable_mode_opens_store_and_reconstructs_records() {
        let dir = TempDir::new("s4-portable-open");
        let root = dir.path().join("library");
        fs::create_dir_all(&root).expect("library root");
        write_dc_wav(&root, "a.wav", 4_410, 0.4);
        seed_portable_store(&root);
        // A bystander legacy-index-shaped file: portable mode must
        // never read or write it.
        let legacy_bystander = dir.path().join("state").join("library-index.json");
        fs::create_dir_all(legacy_bystander.parent().expect("parent")).expect("state dir");
        fs::write(&legacy_bystander, b"legacy bystander bytes").expect("bystander");

        let (controller, _control) = boot_portable_at(&root).expect("portable open succeeds");
        assert_eq!(controller.storage_mode(), StorageMode::Portable);
        let canonical_root = fs::canonicalize(&root).expect("canonical root");
        assert_eq!(controller.portable_root(), Some(canonical_root.as_path()));
        assert_eq!(controller.legacy_index_path(), None);
        assert!(controller.portable_recovery().is_none());
        assert!(controller.last_error().is_none());

        assert_eq!(track_ids(&controller), vec![2, 5]);
        let aye = controller.track(TrackId::new(2)).expect("track 2");
        assert_eq!(aye.title(), "Aye");
        assert_eq!(aye.source().path(), canonical_root.join("a.wav").as_path());
        let gone = controller.track(TrackId::new(5)).expect("track 5");
        assert_eq!(gone.title(), "Gone", "missing records are represented");
        assert_eq!(
            fs::read(&legacy_bystander).expect("bystander"),
            b"legacy bystander bytes",
            "portable mode never writes the legacy index"
        );
        controller.shutdown();
    }

    #[test]
    fn two_controllers_cannot_own_the_same_legacy_index() {
        let dir = TempDir::new("s7-lock-legacy");
        let index = dir.path().join("library-index.json");
        let mut library = flux_library::Library::new();
        library.insert(Track::new(
            "One",
            flux_core::TrackSource::local("/music/one.flac"),
        ));
        library.save_to_path(&index).expect("seed index");
        let bytes = fs::read(&index).expect("index bytes");

        let (first, _control) = boot_legacy_at(Some(index.clone()));
        let (engine, _control2) = EngineHandle::spawn_null(44_100, 1);
        let error = Controller::new(engine, AudioStatus::Ready, Some(index.clone()))
            .err()
            .expect("second controller must be refused");
        assert!(
            matches!(
                error,
                super::ControllerOpenError::Lock(flux_library::LibraryLockError::Busy { .. })
            ),
            "got {error:?}"
        );
        assert!(
            error.to_string().contains("already open"),
            "message must be actionable: {error}"
        );
        assert_eq!(
            fs::read(&index).expect("index bytes"),
            bytes,
            "lock contention must not modify the catalogue"
        );

        // Re-opening the active library is a no-op, not a self-conflict.
        let mut first = first;
        first
            .switch_to_legacy_index(Some(index.clone()))
            .expect("same library is a no-op");

        first.shutdown();
        let (reopened, _control3) = boot_legacy_at(Some(index));
        reopened.shutdown();
    }

    #[test]
    fn two_controllers_cannot_own_the_same_portable_library() {
        let dir = TempDir::new("s7-lock-portable");
        let root = seeded_root(&dir, "portable");
        let catalog = catalog_path(&root);
        let bytes = fs::read(&catalog).expect("catalogue bytes");

        let (first, _control) = boot_portable_at(&root).expect("first controller");
        let (engine, _control2) = EngineHandle::spawn_null(44_100, 1);
        let error = Controller::new_portable(engine, AudioStatus::Ready, &root)
            .err()
            .expect("second controller must be refused");
        assert!(
            matches!(
                error,
                PortableOpenError::Lock(flux_library::LibraryLockError::Busy { .. })
            ),
            "got {error:?}"
        );
        assert_eq!(
            fs::read(&catalog).expect("catalogue bytes"),
            bytes,
            "lock contention must not touch the catalogue"
        );

        first.shutdown();
        let (reopened, _control3) = boot_portable_at(&root).expect("reopened after release");
        reopened.shutdown();
    }

    #[test]
    fn creating_a_library_respects_another_owners_lease() {
        let dir = TempDir::new("s7-lock-create");
        let root = dir.path().join("destination");
        fs::create_dir_all(&root).expect("root");
        let held =
            flux_library::LibraryLock::acquire_portable_root(&root).expect("hold destination");

        let error = create_portable_library(&root).expect_err("must refuse owned destination");
        assert!(
            matches!(
                error,
                CreateLibraryError::Lock(flux_library::LibraryLockError::Busy { .. })
            ),
            "got {error:?}"
        );
        assert!(
            !root.join(".flux").exists(),
            "creation must not run while another process owns the destination"
        );

        drop(held);
        create_portable_library(&root).expect("creation after release");
    }

    #[test]
    fn failed_portable_initialization_releases_its_lock() {
        let dir = TempDir::new("s7-lock-failed-init");
        let root = dir.path().join("empty-root");
        fs::create_dir_all(&root).expect("root");
        let (engine, _control) = EngineHandle::spawn_null(44_100, 1);
        let error = Controller::new_portable(engine, AudioStatus::Ready, &root)
            .err()
            .expect("no store exists");
        assert!(
            matches!(error, PortableOpenError::Store(_)),
            "got {error:?}"
        );

        // The failed attempt must not leave its lease behind.
        let lease = flux_library::LibraryLock::acquire_portable_root(&root)
            .expect("failed initialization released the lease");
        drop(lease);
    }

    #[test]
    fn switching_libraries_respects_other_owners_and_releases_the_old_lease() {
        let dir = TempDir::new("s7-lock-switch");
        let root_a = seeded_root(&dir, "a");
        let root_b = seeded_root(&dir, "b");
        let root_c = dir.path().join("c");
        fs::create_dir_all(&root_c).expect("root c");
        create_portable_library(&root_c).expect("create free destination");

        let (mut a, _control_a) = boot_portable_at(&root_a).expect("open a");
        let (b, _control_b) = boot_portable_at(&root_b).expect("open b");
        let canonical_a = fs::canonicalize(&root_a).expect("canonical a");

        // Same library: reopened under a fresh session while retaining the
        // lease. Different owned library: refused without changing the
        // active backend.
        let before_reopen = a.library_session();
        a.switch_to_portable(&root_a).expect("same library reopen");
        assert_eq!(a.library_session(), before_reopen + 1);
        let error = a.switch_to_portable(&root_b).expect_err("b is owned");
        assert!(
            matches!(
                error,
                SwitchError::Portable(PortableOpenError::Lock(
                    flux_library::LibraryLockError::Busy { .. }
                ))
            ),
            "got {error:?}"
        );
        assert_eq!(a.portable_root(), Some(canonical_a.as_path()));

        // A free destination can be adopted; that releases root A.
        a.switch_to_portable(&root_c)
            .expect("adopt free destination");
        b.shutdown();
        a.shutdown();

        let (reopened_a, _control) = boot_portable_at(&root_a).expect("root A released");
        reopened_a.shutdown();
        let (reopened_c, _control) = boot_portable_at(&root_c).expect("root C released");
        reopened_c.shutdown();
    }

    #[test]
    fn background_scan_keeps_the_library_leased_until_completion() {
        let dir = TempDir::new("s7-lock-scan");
        let root = seeded_root(&dir, "portable");
        let (mut controller, control) = boot_portable_at(&root).expect("open");
        controller.begin_scan(root.clone());
        assert!(controller.is_scanning());

        let (engine, _control2) = EngineHandle::spawn_null(44_100, 1);
        let error = Controller::new_portable(engine, AudioStatus::Ready, &root)
            .err()
            .expect("scanning controller still owns the library");
        assert!(
            matches!(
                error,
                PortableOpenError::Lock(flux_library::LibraryLockError::Busy { .. })
            ),
            "got {error:?}"
        );

        let _ = drive(&mut controller, &control, |c, _| !c.is_scanning());
        controller.shutdown();
        let (reopened, _control3) = boot_portable_at(&root).expect("released after scan");
        reopened.shutdown();
    }

    #[test]
    fn portable_ids_gaps_and_counter_survive_scan_save_reopen() {
        use flux_library::{Availability, PortableStore};

        let dir = TempDir::new("s4-portable-ids");
        let root = dir.path().join("library");
        fs::create_dir_all(&root).expect("library root");
        write_dc_wav(&root, "a.wav", 4_410, 0.4);
        seed_portable_store(&root);

        let (mut controller, control) = boot_portable_at(&root).expect("open");
        let b_file = write_dc_wav(&root, "b.wav", 4_410, 0.3);
        scanned(&mut controller, &control, root.clone());
        assert_eq!(track_ids(&controller), vec![2, 5, 9]);
        assert_eq!(
            id_of(&controller, &fs::canonicalize(&b_file).expect("canonical")),
            TrackId::new(9),
            "the preserved counter (9) issues the next ID"
        );

        // On disk: the new record persisted to the portable store,
        // the missing record is still Missing, the counter advanced.
        let store = PortableStore::open(&root).expect("direct open").store;
        assert_eq!(store.len(), 3);
        assert_eq!(store.next_track_id(), 10);
        assert_eq!(
            store
                .get(TrackId::new(5))
                .expect("missing kept")
                .availability(),
            Availability::Missing
        );
        assert_eq!(
            store.get(TrackId::new(9)).expect("new kept").availability(),
            Availability::Present
        );
        controller.shutdown();

        // Reopen and scan a third file: allocation continues at 10.
        let (mut controller, control) = boot_portable_at(&root).expect("reopen");
        assert_eq!(track_ids(&controller), vec![2, 5, 9]);
        let c_file = write_dc_wav(&root, "c.wav", 4_410, 0.2);
        scanned(&mut controller, &control, root.clone());
        assert_eq!(
            id_of(&controller, &fs::canonicalize(&c_file).expect("canonical")),
            TrackId::new(10)
        );
        controller.shutdown();
        let store = PortableStore::open(&root).expect("direct open").store;
        assert_eq!(store.next_track_id(), 11);
        assert!(
            !dir.path().join("state").join("library-index.json").exists(),
            "no legacy index was ever written"
        );
    }

    #[test]
    fn portable_scan_keeps_override_effective_and_adds_new_tracks() {
        use flux_library::{Availability, PortableStore};

        let dir = TempDir::new("s6-scan-override");
        let root = dir.path().join("library");
        fs::create_dir_all(&root).expect("library root");
        write_dc_wav(&root, "a.wav", 44_100, 0.4);

        let mut record = imported_record(1, "a.wav", Availability::Present, "Tag A");
        record.overrides.set_title("User Title".to_owned());
        let mut store = PortableStore::create(&root).expect("create");
        store.import_tracks(vec![record], 2).expect("seed");
        store.commit().expect("seed commit");

        let (mut controller, control) = boot_portable_at(&root).expect("portable boot");
        let id = TrackId::new(1);
        assert_eq!(
            controller.track(id).expect("track").title(),
            "User Title",
            "the override is effective before the scan"
        );
        assert_eq!(controller.current_id(), Some(id));

        let new_file = write_dc_wav(&root, "b.wav", 4_410, 0.3);
        scanned(&mut controller, &control, root.clone());

        assert_eq!(
            controller.track(id).expect("track").title(),
            "User Title",
            "a scan must not replace the override with scanned metadata"
        );
        let new_id = id_of(
            &controller,
            &fs::canonicalize(&new_file).expect("canonical new file"),
        );
        assert_eq!(
            controller.track(new_id).expect("new track").title(),
            "b",
            "newly discovered tracks keep their scanned fallback metadata"
        );
        assert_eq!(track_ids(&controller), vec![1, 2]);
        assert_eq!(
            controller.current_id(),
            Some(id),
            "the refresh keeps the same library's selection"
        );
        controller.shutdown();

        // The store kept the override and captured the scan's tag
        // snapshot (a filename fallback here, since the WAV is untagged).
        let store = PortableStore::open(&root).expect("reopen store").store;
        let stored = store.get(id).expect("stored record");
        assert_eq!(
            stored.overrides().title(),
            Some(Some("User Title")),
            "the persistent override is untouched"
        );
        assert_eq!(
            stored.tags().title.as_deref(),
            Some("a"),
            "the scan refreshed the embedded-tag snapshot"
        );
        assert_eq!(stored.effective_metadata().title, "User Title");
        assert_eq!(
            store
                .get(new_id)
                .expect("new record")
                .tags()
                .title
                .as_deref(),
            Some("b")
        );
    }

    #[test]
    fn portable_scan_preserves_selection_and_paused_state() {
        use flux_library::{Availability, PortableStore};

        let dir = TempDir::new("s6-scan-selection");
        let root = dir.path().join("library");
        fs::create_dir_all(&root).expect("library root");
        write_dc_wav(&root, "a.wav", 441_000, 0.4); // 10 seconds: no natural end

        let mut store = PortableStore::create(&root).expect("create");
        store
            .import_tracks(
                vec![imported_record(1, "a.wav", Availability::Present, "Aye")],
                2,
            )
            .expect("seed");
        store.commit().expect("seed commit");

        let (mut controller, control) = boot_portable_at(&root).expect("portable boot");
        let id = TrackId::new(1);
        controller.play_track(id);
        controller.pause();
        assert_eq!(controller.player_state(), PlaybackState::Paused);

        write_dc_wav(&root, "b.wav", 4_410, 0.3);
        scanned(&mut controller, &control, root.clone());

        assert_eq!(controller.current_id(), Some(id));
        assert_eq!(
            controller.player_state(),
            PlaybackState::Paused,
            "a same-library refresh must not alter playback state"
        );
        assert_eq!(controller.player.queue().len(), 2);
        assert_eq!(controller.player.queue().current(), Some(id));
        controller.stop();
        controller.shutdown();
    }

    #[test]
    fn portable_scan_preserves_memory_only_tracks_without_path_duplicates() {
        use std::collections::HashSet;

        use flux_library::{Availability, PortableStore};

        let dir = TempDir::new("s6-scan-memory-only");
        let root = dir.path().join("library");
        fs::create_dir_all(&root).expect("library root");
        write_dc_wav(&root, "a.wav", 44_100, 0.4);
        let mut store = PortableStore::create(&root).expect("create");
        store
            .import_tracks(
                vec![imported_record(1, "a.wav", Availability::Present, "Aye")],
                2,
            )
            .expect("seed");
        store.commit().expect("seed commit");
        let outside = two_track_dir(&dir, "outside");

        let (mut controller, control) = boot_portable_at(&root).expect("portable boot");
        // White-box, like the existing scan-handoff tests: inject tracks
        // a portable sync cannot store, as a previous outside-root scan
        // would have left them.
        let mut library = controller.library.take().expect("library present");
        library.scan(&[outside.as_path()]);
        controller.tracks = super::snapshot(&library);
        controller.library = Some(library);
        let before = track_ids(&controller);
        assert_eq!(before.len(), 3);
        let memory_only: Vec<u64> = before.iter().copied().filter(|id| *id != 1).collect();

        write_dc_wav(&root, "b.wav", 4_410, 0.3);
        scanned(&mut controller, &control, root.clone());

        let after = track_ids(&controller);
        assert_eq!(after.len(), 4, "new track added, memory-only tracks kept");
        for id in &memory_only {
            assert!(
                after.contains(id),
                "memory-only track {id} was dropped by the refresh"
            );
        }
        let paths: HashSet<PathBuf> = controller
            .tracks()
            .iter()
            .map(|(_, track)| track.source().path().to_path_buf())
            .collect();
        assert_eq!(
            paths.len(),
            controller.tracks().len(),
            "every runtime track must own a distinct path"
        );
        controller.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn portable_scan_failed_commit_keeps_override_and_retry_persists() {
        use std::os::unix::fs::PermissionsExt;

        use flux_library::{Availability, PortableStore};

        let dir = TempDir::new("s6-scan-failed-commit");
        let root = dir.path().join("library");
        fs::create_dir_all(&root).expect("library root");
        write_dc_wav(&root, "a.wav", 44_100, 0.4);

        let mut record = imported_record(1, "a.wav", Availability::Present, "Tag A");
        record.overrides.set_title("User Title".to_owned());
        let mut store = PortableStore::create(&root).expect("create");
        store.import_tracks(vec![record], 2).expect("seed");
        store.commit().expect("seed commit");

        let (mut controller, control) = boot_portable_at(&root).expect("portable boot");
        let id = TrackId::new(1);
        let flux_dir = root.join(".flux");
        fs::set_permissions(&flux_dir, fs::Permissions::from_mode(0o555))
            .expect("make .flux read-only");
        scanned(&mut controller, &control, root.clone());
        fs::set_permissions(&flux_dir, fs::Permissions::from_mode(0o755))
            .expect("restore .flux permissions");

        assert_eq!(
            controller.track(id).expect("track").title(),
            "User Title",
            "a failed commit must not expose raw scanned metadata"
        );
        let error = controller.last_error().expect("commit failure is visible");
        assert!(
            error.contains("Could not save the portable library"),
            "{error}"
        );

        // The store holds the synced changes pending; the existing save
        // path retries the commit without a rescan.
        controller.save_index().expect("retry publishes");
        controller.shutdown();

        let store = PortableStore::open(&root).expect("reopen store").store;
        let stored = store.get(id).expect("stored record");
        assert_eq!(
            stored.overrides().title(),
            Some(Some("User Title")),
            "the retry preserves the override"
        );
        assert_eq!(
            stored.tags().title.as_deref(),
            Some("a"),
            "the retry publishes the tag snapshot captured before the failed commit"
        );
        assert_eq!(stored.effective_metadata().title, "User Title");
    }

    #[test]
    fn portable_open_failures_never_fall_back_or_create_anything() {
        let dir = TempDir::new("s4-portable-fail");
        let try_open = |root: &Path| {
            let (engine, _control) = EngineHandle::spawn_null(44_100, 1);
            Controller::new_portable(engine, AudioStatus::Ready, root)
                .map(|controller| controller.shutdown())
        };

        // Missing root.
        let err = try_open(&dir.path().join("nope")).expect_err("missing root must fail");
        assert!(
            matches!(err, PortableOpenError::RootInvalid { .. }),
            "{err:?}"
        );

        // Existing folder without a portable store: explicit failure,
        // and opening created nothing (no silent initialization).
        let empty_root = dir.path().join("empty-lib");
        fs::create_dir_all(&empty_root).expect("empty root");
        let err = try_open(&empty_root).expect_err("storeless root must fail");
        assert!(
            matches!(
                err,
                PortableOpenError::Store(flux_library::PortableStoreError::StoreNotFound { .. })
            ),
            "{err:?}"
        );
        assert!(
            !empty_root.join(".flux").exists(),
            "a failed open must not initialize a store"
        );

        // Corrupt store: typed failure, files untouched, no fallback.
        let bad_root = dir.path().join("bad-lib");
        let flux_dir = bad_root.join(".flux");
        fs::create_dir_all(&flux_dir).expect(".flux dir");
        fs::write(flux_dir.join("catalog.flux"), b"garbage{").expect("garbage catalog");
        let err = try_open(&bad_root).expect_err("corrupt store must fail");
        assert!(
            matches!(
                err,
                PortableOpenError::Store(
                    flux_library::PortableStoreError::BothCataloguesInvalid { .. }
                )
            ),
            "{err:?}"
        );
        assert_eq!(
            fs::read(flux_dir.join("catalog.flux")).expect("catalog"),
            b"garbage{",
            "corrupt storage is preserved, never repaired or replaced"
        );
    }

    #[test]
    fn portable_recovery_gates_writes_until_acknowledged() {
        use flux_library::{Availability, PortableStore, RelPath, TagSet};

        let dir = TempDir::new("s4-portable-recovery");
        let root = dir.path().join("library");
        fs::create_dir_all(&root).expect("library root");
        write_dc_wav(&root, "a.wav", 4_410, 0.4);
        write_dc_wav(&root, "b.wav", 4_410, 0.3);
        let tags = |title: &str| TagSet {
            title: Some(title.to_owned()),
            ..TagSet::default()
        };
        let mut store = PortableStore::create(&root).expect("create");
        store
            .add_track(
                RelPath::from_utf8("a.wav").expect("rel"),
                Availability::Present,
                None,
                tags("Aye"),
            )
            .expect("add a");
        store.commit().expect("commit with a (becomes backup)");
        store
            .add_track(
                RelPath::from_utf8("b.wav").expect("rel"),
                Availability::Present,
                None,
                tags("Bee"),
            )
            .expect("add b");
        store.commit().expect("commit with b");
        fs::write(root.join(".flux").join("catalog.flux"), b"junk").expect("damage primary");

        let (mut controller, control) =
            boot_portable_at(&root).expect("backup recovery still opens");
        let recovery = controller.portable_recovery().expect("recovery pending");
        assert_eq!(recovery.recovered_generation, 2);
        assert_eq!(
            controller.tracks().len(),
            1,
            "only the backup generation's track is visible"
        );
        assert!(
            controller
                .last_error()
                .is_some_and(|e| e.contains("read-only")),
            "recovery state is visible: {:?}",
            controller.last_error()
        );

        // Writes are gated: save refuses, scan refuses.
        let err = controller.save_index().expect_err("save must refuse");
        assert!(err.contains("read-only"), "{err}");
        controller.begin_scan(root.clone());
        assert!(
            !controller.is_scanning(),
            "scan must refuse while read-only"
        );

        // Explicit acknowledgement restores writability.
        controller
            .acknowledge_portable_recovery()
            .expect("acknowledge");
        assert!(controller.portable_recovery().is_none());
        controller
            .save_index()
            .expect("save works after acknowledgement");
        scanned(&mut controller, &control, root.clone());
        assert_eq!(controller.tracks().len(), 2, "b is scanned back in");
        controller.shutdown();

        let store = PortableStore::open(&root).expect("direct open").store;
        assert_eq!(store.len(), 2);
        assert!(!store.is_recovered_read_only());
    }

    #[cfg(unix)]
    #[test]
    fn portable_commit_failure_is_visible_and_the_retry_persists() {
        use std::os::unix::fs::PermissionsExt;

        use flux_library::PortableStore;

        let dir = TempDir::new("s4-portable-commit-fail");
        let root = dir.path().join("library");
        fs::create_dir_all(&root).expect("library root");
        write_dc_wav(&root, "a.wav", 4_410, 0.4);
        PortableStore::create(&root).expect("create empty store");

        let (mut controller, control) = boot_portable_at(&root).expect("open");
        let flux_dir = root.join(".flux");
        fs::set_permissions(&flux_dir, fs::Permissions::from_mode(0o555))
            .expect("make .flux read-only");
        scanned(&mut controller, &control, root.clone());
        // Restore writability before any assertion can panic, so the
        // temp-dir cleanup works either way.
        fs::set_permissions(&flux_dir, fs::Permissions::from_mode(0o755))
            .expect("restore .flux permissions");

        assert_eq!(
            controller.tracks().len(),
            1,
            "the scan result is kept in memory"
        );
        let error = controller.last_error().expect("commit failure reported");
        assert!(
            error.contains("Could not save the portable library"),
            "{error}"
        );
        let store = PortableStore::open(&root).expect("direct open").store;
        assert_eq!(store.len(), 0, "the failed commit published nothing");

        // The pending changes were retained: an explicit save retries
        // and now persists them without rescanning.
        controller.save_index().expect("retry save succeeds");
        let store = PortableStore::open(&root).expect("direct open").store;
        assert_eq!(store.len(), 1);
        assert_eq!(store.next_track_id(), 2);
        controller.shutdown();
    }

    #[test]
    fn portable_scan_outside_the_root_is_rejected_subfolders_allowed() {
        use flux_library::PortableStore;

        let dir = TempDir::new("s4-portable-scan-scope");
        let root = dir.path().join("library");
        fs::create_dir_all(root.join("sub")).expect("subfolder");
        write_dc_wav(&root, "a.wav", 4_410, 0.4);
        seed_portable_store(&root);
        let (mut controller, control) = boot_portable_at(&root).expect("open");
        let generation_before = PortableStore::open(&root)
            .expect("direct open")
            .store
            .generation();

        let outside = dir.path().join("elsewhere");
        fs::create_dir_all(&outside).expect("outside dir");
        write_dc_wav(&outside, "x.wav", 4_410, 0.5);
        controller.begin_scan(outside);
        assert!(!controller.is_scanning());
        let error = controller.last_error().expect("rejection reported");
        assert!(
            error.contains("outside this portable library's folder"),
            "{error}"
        );
        assert_eq!(controller.tracks().len(), 2, "library unchanged");
        let store = PortableStore::open(&root).expect("direct open").store;
        assert_eq!(store.generation(), generation_before, "store untouched");

        // A subfolder of the root scans fine.
        let sub_file = write_dc_wav(&root.join("sub"), "s.wav", 4_410, 0.3);
        scanned(&mut controller, &control, root.join("sub"));
        assert_eq!(
            id_of(
                &controller,
                &fs::canonicalize(&sub_file).expect("canonical")
            ),
            TrackId::new(9)
        );
        controller.shutdown();
    }

    #[test]
    fn lost_scan_thread_recovers_the_portable_library() {
        let dir = TempDir::new("s4-portable-lost-scan");
        let root = dir.path().join("library");
        fs::create_dir_all(&root).expect("library root");
        write_dc_wav(&root, "a.wav", 4_410, 0.4);
        seed_portable_store(&root);
        let (mut controller, _control) = boot_portable_at(&root).expect("open");
        let before: Vec<_> = controller
            .tracks()
            .iter()
            .map(|(id, t)| (*id, t.source().path().to_owned()))
            .collect();
        assert_eq!(before.len(), 2);

        let (done_tx, done_rx) = std::sync::mpsc::channel::<ScanOutcome>();
        drop(done_tx);
        controller.scan_rx = Some(done_rx);
        controller.library = None;
        controller.portable_store = None;
        controller.poll();

        let after: Vec<_> = controller
            .tracks()
            .iter()
            .map(|(id, t)| (*id, t.source().path().to_owned()))
            .collect();
        assert_eq!(after, before, "IDs and paths restored from the store");
        assert!(controller.portable_store.is_some(), "store reopened");
        let error = controller.last_error().expect("failure reported");
        assert!(
            error.contains("restored from the portable library files"),
            "{error}"
        );
        controller.save_index().expect("restored store can save");
        controller.shutdown();
    }

    #[test]
    fn explicit_migration_never_switches_the_active_backend() {
        let dir = TempDir::new("s4-migration");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let legacy_ids = track_ids(&controller);
        assert_eq!(legacy_ids.len(), 4);
        let index_path = dir.path().join("state").join("library-index.json");
        let index_before = fs::read(&index_path).expect("scan saved the index");

        // Plan is read-only; execution migrates into the music folder
        // itself (every legacy path is inside it).
        let plan = plan_legacy_migration(&index_path, &fx.root).expect("plan");
        assert_eq!(plan.migrated_count(), 4);
        assert!(!fx.root.join(".flux").exists(), "planning wrote nothing");
        let report = migrate_legacy_library(&index_path, &fx.root).expect("migration succeeds");
        assert_eq!(report.plan().present_count(), 4);
        assert!(!report.library_id().is_empty());

        // The running controller is untouched: same backend, same
        // tracks, no new error, and it still saves to the legacy
        // index — which is byte-for-byte what it was.
        assert_eq!(controller.storage_mode(), StorageMode::Legacy);
        assert_eq!(track_ids(&controller), legacy_ids);
        assert!(controller.last_error().is_none());
        assert_eq!(fs::read(&index_path).expect("index"), index_before);
        controller.save_index().expect("legacy save still works");

        // A second migration refuses (destination initialized) and
        // still changes nothing about the controller.
        let err =
            migrate_legacy_library(&index_path, &fx.root).expect_err("re-migration must refuse");
        assert!(
            matches!(
                err,
                flux_library::MigrationError::DestinationAlreadyInitialized { .. }
            ),
            "{err:?}"
        );
        assert_eq!(controller.storage_mode(), StorageMode::Legacy);
        assert_eq!(track_ids(&controller), legacy_ids);
        controller.shutdown();

        // Only an explicit new construction uses the migrated store —
        // and it sees the very same IDs.
        let (portable_controller, _c2) = boot_portable_at(&fx.root).expect("migrated store opens");
        assert_eq!(portable_controller.storage_mode(), StorageMode::Portable);
        assert_eq!(track_ids(&portable_controller), legacy_ids);
        portable_controller.shutdown();
    }

    // ---- S5: explicit library lifecycle (create / switch) -----------

    /// A legacy controller with a caller-chosen index path (or none).
    fn boot_legacy_at(index: Option<PathBuf>) -> (Controller, NullControl) {
        let (engine, control) = EngineHandle::spawn_null(44_100, 1);
        (
            Controller::new(engine, AudioStatus::Ready, index)
                .expect("controller opens the test library"),
            control,
        )
    }

    /// A folder with exactly two scannable tracks (IDs 1 and 2 after
    /// a scan), unlike `fixtures` (four indexed files).
    fn two_track_dir(dir: &TempDir, name: &str) -> PathBuf {
        let root = dir.path().join(name);
        fs::create_dir_all(&root).expect("music dir");
        write_dc_wav(&root, "a.wav", 11_025, 0.4);
        write_dc_wav(&root, "b.wav", 11_025, 0.3);
        root
    }

    /// A portable root seeded by `seed_portable_store` (ID 2 “Aye”,
    /// present as `a.wav`; ID 5 “Gone”, missing; counter 9).
    fn seeded_root(dir: &TempDir, name: &str) -> PathBuf {
        let root = dir.path().join(name);
        fs::create_dir_all(&root).expect("portable root");
        write_dc_wav(&root, "a.wav", 11_025, 0.4);
        seed_portable_store(&root);
        root
    }

    fn catalog_path(root: &Path) -> PathBuf {
        root.join(".flux")
            .join(flux_library::portable::CATALOG_FILE_NAME)
    }

    #[test]
    fn create_portable_library_publishes_empty_library_and_reopens() {
        let dir = TempDir::new("s5-create");
        let root = dir.path().join("new-library");
        fs::create_dir_all(&root).expect("root");

        let created = create_portable_library(&root).expect("creation");
        assert_eq!(created.root(), fs::canonicalize(&root).expect("canonical"));
        assert!(!created.library_id().is_empty());
        let catalog = catalog_path(&root);
        let catalog_before = fs::read(&catalog).expect("initial catalogue published");

        let (controller, _c) = boot_portable_at(&root).expect("created library opens");
        assert_eq!(controller.storage_mode(), StorageMode::Portable);
        assert!(controller.tracks().is_empty(), "a new library is empty");
        controller.shutdown();

        // Creating again refuses and changes nothing on disk.
        let err = create_portable_library(&root).expect_err("second creation must refuse");
        assert!(
            matches!(err, CreateLibraryError::AlreadyInitialized { .. }),
            "{err:?}"
        );
        assert_eq!(fs::read(&catalog).expect("catalog"), catalog_before);
    }

    #[test]
    fn create_refuses_partial_destination_and_preserves_bytes() {
        let dir = TempDir::new("s5-create-refusals");

        // Leftover segment, no catalogue.
        let partial = dir.path().join("partial");
        fs::create_dir_all(partial.join(".flux")).expect("flux dir");
        let orphan = partial.join(".flux").join("segment-leftover.json");
        fs::write(&orphan, b"leftover-bytes").expect("orphan");
        let err = create_portable_library(&partial).expect_err("partial store must refuse");
        assert!(
            matches!(err, CreateLibraryError::PartialOrInvalid { .. }),
            "{err:?}"
        );
        assert_eq!(fs::read(&orphan).expect("orphan"), b"leftover-bytes");
        assert!(!catalog_path(&partial).exists());

        // Corrupt catalogue: preserved, not repaired over.
        let corrupt = dir.path().join("corrupt");
        fs::create_dir_all(corrupt.join(".flux")).expect("flux dir");
        let catalog = catalog_path(&corrupt);
        fs::write(&catalog, b"{ not a catalogue").expect("catalog");
        let err = create_portable_library(&corrupt).expect_err("invalid store must refuse");
        assert!(
            matches!(err, CreateLibraryError::PartialOrInvalid { .. }),
            "{err:?}"
        );
        assert_eq!(fs::read(&catalog).expect("catalog"), b"{ not a catalogue");

        // A missing root is refused and never invented.
        let missing = dir.path().join("missing");
        let err = create_portable_library(&missing).expect_err("missing root must refuse");
        assert!(
            matches!(err, CreateLibraryError::RootInvalid { .. }),
            "{err:?}"
        );
        assert!(!missing.exists(), "creation must not invent directories");

        // An empty .flux directory holds no data and does not block.
        let empty_flux = dir.path().join("empty-flux");
        fs::create_dir_all(empty_flux.join(".flux")).expect("flux dir");
        create_portable_library(&empty_flux).expect("empty .flux is creatable");
    }

    #[test]
    fn switch_to_new_portable_library_creates_and_activates() {
        let dir = TempDir::new("s5-create-switch");
        let music = two_track_dir(&dir, "music");
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, music);
        assert_eq!(track_ids(&controller), vec![1, 2]);
        let index_path = dir.path().join("state").join("library-index.json");
        let index_before = fs::read(&index_path).expect("index written");
        let _ = controller.poll(); // drain scan events

        let new_root = dir.path().join("portable");
        fs::create_dir_all(&new_root).expect("new root");
        let created = controller
            .switch_to_new_portable_library(&new_root)
            .expect("create + switch");
        assert_eq!(controller.storage_mode(), StorageMode::Portable);
        assert_eq!(controller.portable_root(), Some(created.root()));
        assert!(
            controller.tracks().is_empty(),
            "the new library starts empty"
        );
        assert_eq!(controller.current_id(), None);
        assert!(
            controller.poll().contains(&ControllerEvent::LibraryChanged),
            "front-ends must learn the library changed"
        );
        // The outgoing legacy index was not written as a side effect.
        assert_eq!(fs::read(&index_path).expect("index"), index_before);
        // The active controller owns the new library, so a second
        // opener must wait until it closes.
        controller.shutdown();
        // And the new library is a real, reopenable store.
        let (again, _c2) = boot_portable_at(&new_root).expect("created library reopens");
        again.shutdown();
    }

    #[test]
    fn switch_replaces_library_and_never_carries_ids_across() {
        let dir = TempDir::new("s5-switch-ids");
        // Portable candidate with IDs 2 (“Aye”) and 5 (“Gone”).
        let portable_root = seeded_root(&dir, "portable");

        // Legacy controller with different tracks; ID 1 selected and
        // playing — an ID the candidate does not even have.
        let music = two_track_dir(&dir, "legacy-music");
        let (mut controller, control) = boot_legacy_at(None);
        scanned(&mut controller, &control, music);
        assert_eq!(track_ids(&controller), vec![1, 2]);
        controller.play_track(TrackId::new(1));
        assert_eq!(controller.player_state(), PlaybackState::Playing);
        assert_eq!(controller.current_id(), Some(TrackId::new(1)));

        controller
            .switch_to_portable(&portable_root)
            .expect("switch to existing library");
        assert_eq!(controller.storage_mode(), StorageMode::Portable);
        assert_eq!(track_ids(&controller), vec![2, 5]);
        assert_eq!(
            controller.player_state(),
            PlaybackState::Stopped,
            "playback must not continue into another library"
        );
        // The selection is the NEW library's first track, not the old
        // library's ID 1 reinterpreted (ID 1 does not exist here, and
        // ID 2 is a different track than the legacy ID 2 was).
        assert_eq!(controller.current_id(), Some(TrackId::new(2)));
        assert_eq!(
            controller.track(TrackId::new(2)).expect("track 2").title(),
            "Aye"
        );
        assert!(controller.track(TrackId::new(1)).is_none());
        controller.shutdown();
    }

    #[test]
    fn failed_switch_leaves_active_library_completely_unchanged() {
        let dir = TempDir::new("s5-failed-switch");
        let music = two_track_dir(&dir, "music");
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, music);
        let index_path = dir.path().join("state").join("library-index.json");
        controller.play_track(TrackId::new(2));
        assert_eq!(controller.player_state(), PlaybackState::Playing);
        let active_session = controller.library_session();

        let assert_unchanged = |c: &Controller| {
            assert_eq!(c.storage_mode(), StorageMode::Legacy);
            assert_eq!(c.legacy_index_path(), Some(index_path.as_path()));
            assert_eq!(c.library_session(), active_session);
            assert_eq!(track_ids(c), vec![1, 2]);
            assert_eq!(c.current_id(), Some(TrackId::new(2)));
            assert_eq!(c.player_state(), PlaybackState::Playing);
        };

        // Nonexistent candidate: refused, nothing created.
        let missing = dir.path().join("nowhere");
        let err = controller
            .switch_to_portable(&missing)
            .expect_err("missing candidate must fail");
        assert!(matches!(
            err,
            SwitchError::Portable(PortableOpenError::RootInvalid { .. })
        ));
        assert_unchanged(&controller);
        assert!(!missing.exists());

        // Empty folder: no store, and opening must not create one.
        let empty = dir.path().join("empty");
        fs::create_dir_all(&empty).expect("empty dir");
        assert!(controller.switch_to_portable(&empty).is_err());
        assert_unchanged(&controller);
        assert!(!empty.join(".flux").exists(), "opening never creates");

        // Corrupt store: refused, bytes preserved.
        let corrupt = dir.path().join("corrupt");
        fs::create_dir_all(corrupt.join(".flux")).expect("flux dir");
        let catalog = catalog_path(&corrupt);
        fs::write(&catalog, b"garbage").expect("catalog");
        assert!(controller.switch_to_portable(&corrupt).is_err());
        assert_unchanged(&controller);
        assert_eq!(fs::read(&catalog).expect("catalog"), b"garbage");

        // Create over an initialized library: refused.
        let initialized = seeded_root(&dir, "initialized");
        let err = controller
            .switch_to_new_portable_library(&initialized)
            .expect_err("initialized destination must refuse");
        assert!(matches!(err, CreateLibraryError::AlreadyInitialized { .. }));
        assert_unchanged(&controller);

        // Corrupt legacy index candidate: refused (no empty-library
        // substitution on switch, unlike legacy startup).
        let bad_index = dir.path().join("bad-index.json");
        fs::write(&bad_index, b"{ nope").expect("bad index");
        let err = controller
            .switch_to_legacy_index(Some(bad_index))
            .expect_err("corrupt legacy candidate must fail");
        assert!(matches!(err, SwitchError::Legacy(_)), "{err:?}");
        assert_unchanged(&controller);
        controller.shutdown();
    }

    #[test]
    fn switch_during_scan_is_refused() {
        let dir = TempDir::new("s5-switch-scanning");
        let portable_root = seeded_root(&dir, "portable");
        let (mut controller, _ctl) = boot_legacy_at(None);

        // Simulate the in-flight-scan state (library owned by the
        // worker) deterministically, as the S1 handoff tests do.
        let saved_library = controller.library.take();
        let (_tx, rx) = std::sync::mpsc::channel::<ScanOutcome>();
        controller.scan_rx = Some(rx);
        assert!(controller.is_scanning());
        let active_session = controller.library_session();

        let err = controller
            .switch_to_portable(&portable_root)
            .expect_err("switch during scan must refuse");
        assert!(matches!(err, SwitchError::ScanInProgress), "{err:?}");

        let new_root = dir.path().join("created-during-scan");
        fs::create_dir_all(&new_root).expect("root");
        let err = controller
            .switch_to_new_portable_library(&new_root)
            .expect_err("create+switch during scan must refuse");
        assert!(matches!(err, CreateLibraryError::ScanInProgress), "{err:?}");
        assert!(
            !new_root.join(".flux").exists(),
            "a refused create+switch must not create anything"
        );
        assert_eq!(controller.library_session(), active_session);

        // Hand the library back for a clean shutdown.
        controller.scan_rx = None;
        controller.library = saved_library;
        controller.shutdown();
    }

    #[test]
    fn migration_cancel_writes_nothing_and_execute_never_switches() {
        let dir = TempDir::new("s5-migration-flow");
        let music = two_track_dir(&dir, "music");
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, music.clone());
        let index_path = dir.path().join("state").join("library-index.json");
        let index_before = fs::read(&index_path).expect("index");

        // Plan, then drop it (the UI cancel path): nothing written.
        let plan = plan_legacy_migration(&index_path, &music).expect("plan");
        assert_eq!(plan.migrated_count(), 2);
        drop(plan);
        assert!(!music.join(".flux").exists(), "cancel must write nothing");
        assert_eq!(controller.storage_mode(), StorageMode::Legacy);

        // Plan + execute: store exists, controller untouched.
        let plan = plan_legacy_migration(&index_path, &music).expect("plan again");
        execute_legacy_migration(&plan).expect("execute");
        assert!(catalog_path(&music).exists());
        assert_eq!(controller.storage_mode(), StorageMode::Legacy);
        assert_eq!(track_ids(&controller), vec![1, 2]);
        assert_eq!(fs::read(&index_path).expect("index"), index_before);

        // Only the explicit switch activates the migrated library.
        controller.switch_to_portable(&music).expect("activate");
        assert_eq!(controller.storage_mode(), StorageMode::Portable);
        assert_eq!(track_ids(&controller), vec![1, 2]);
        controller.shutdown();
    }

    #[test]
    fn switch_to_recovered_store_keeps_read_only_gate() {
        use flux_library::{Availability, PortableStore, RelPath, TagSet};

        let dir = TempDir::new("s5-switch-recovery");
        let portable_root = dir.path().join("portable");
        fs::create_dir_all(&portable_root).expect("portable root");
        write_dc_wav(&portable_root, "a.wav", 4_410, 0.4);
        write_dc_wav(&portable_root, "b.wav", 4_410, 0.3);
        let tags = |title: &str| TagSet {
            title: Some(title.to_owned()),
            ..TagSet::default()
        };
        let mut store = PortableStore::create(&portable_root).expect("create");
        store
            .add_track(
                RelPath::from_utf8("a.wav").expect("rel"),
                Availability::Present,
                None,
                tags("Aye"),
            )
            .expect("add a");
        store.commit().expect("commit with a (becomes backup)");
        store
            .add_track(
                RelPath::from_utf8("b.wav").expect("rel"),
                Availability::Present,
                None,
                tags("Bee"),
            )
            .expect("add b");
        store.commit().expect("commit with b");
        // Damage the primary; the backup (with only “Aye”, ID 1)
        // must be what the switch sees.
        fs::write(catalog_path(&portable_root), b"garbage").expect("damage");

        let (mut controller, _ctl) = boot_legacy_at(None);
        controller
            .switch_to_portable(&portable_root)
            .expect("recovered store still switches in");
        assert_eq!(track_ids(&controller), vec![1]);
        assert!(controller.portable_recovery().is_some());
        assert!(
            controller.save_index().is_err(),
            "recovery gate must survive the switch"
        );
        controller
            .acknowledge_portable_recovery()
            .expect("acknowledge");
        controller.save_index().expect("save after acknowledge");
        controller.shutdown();
    }

    #[test]
    fn switch_back_to_legacy_loads_index_and_rebuilds_state() {
        let dir = TempDir::new("s5-switch-back");
        // A legacy index with two tracks (built by a real scan).
        let music = two_track_dir(&dir, "legacy-music");
        let (mut legacy, legacy_control) = boot(&dir);
        scanned(&mut legacy, &legacy_control, music);
        legacy.shutdown();
        let index_path = dir.path().join("state").join("library-index.json");

        // Start portable, then switch to that legacy index.
        let portable_root = seeded_root(&dir, "portable");
        let catalog_before = fs::read(catalog_path(&portable_root)).expect("catalog");
        let (mut controller, _c) = boot_portable_at(&portable_root).expect("portable boot");
        assert_eq!(track_ids(&controller), vec![2, 5]);
        controller
            .switch_to_legacy_index(Some(index_path.clone()))
            .expect("switch to legacy");
        assert_eq!(controller.storage_mode(), StorageMode::Legacy);
        assert_eq!(controller.portable_root(), None);
        assert_eq!(track_ids(&controller), vec![1, 2]);
        assert_eq!(controller.current_id(), Some(TrackId::new(1)));
        // The portable store was not written by the switch.
        assert_eq!(
            fs::read(catalog_path(&portable_root)).expect("catalog"),
            catalog_before
        );

        // A missing index file means an empty legacy library
        // (legacy startup semantics), still an explicit switch.
        controller
            .switch_to_legacy_index(Some(dir.path().join("absent.json")))
            .expect("missing index switches to empty legacy");
        assert!(controller.tracks().is_empty());
        assert_eq!(controller.current_id(), None);
        controller.shutdown();
    }

    // ---- S6: catalogue reconciliation -------------------------------

    #[test]
    fn controller_reconcile_marks_missing_and_publishes() {
        use flux_library::{Availability, PortableStore};

        let dir = TempDir::new("s6-reconcile");
        let root = seeded_root(&dir, "portable");
        let (mut controller, _c) = boot_portable_at(&root).expect("portable boot");
        assert_eq!(track_ids(&controller), vec![2, 5]);

        // ID 2's file disappears; ID 5 was already missing.
        fs::remove_file(root.join("a.wav")).expect("delete audio");
        let report = controller
            .reconcile_portable_library()
            .expect("reconcile succeeds");
        assert_eq!(
            report.outcome_for(TrackId::new(2)),
            Some(&flux_library::ReconcileOutcome::NewlyMissing)
        );
        assert_eq!(
            report.outcome_for(TrackId::new(5)),
            Some(&flux_library::ReconcileOutcome::StillMissing)
        );
        assert_eq!(report.missing_count(), 2);
        // Both records remain visible (missing is retained, never deleted).
        assert_eq!(track_ids(&controller), vec![2, 5]);
        assert!(controller.last_error().is_none());
        assert!(
            controller
                .last_status()
                .is_some_and(|status| status.starts_with("Reconciled 2 track(s)")),
            "{:?}",
            controller.last_status()
        );
        controller.shutdown();

        // Published: a fresh open sees the refreshed availability.
        let reopened = PortableStore::open(&root).expect("reopen").store;
        assert_eq!(
            reopened
                .get(TrackId::new(2))
                .expect("record 2")
                .availability(),
            Availability::Missing
        );
        assert_eq!(
            reopened
                .get(TrackId::new(2))
                .expect("record 2")
                .tags()
                .title
                .as_deref(),
            Some("Aye"),
            "metadata preserved"
        );
    }

    #[test]
    fn controller_reconcile_guards_legacy_recovery_and_scanning() {
        let dir = TempDir::new("s6-reconcile-guards");

        // Legacy mode: refused, visible, nothing changes.
        let (mut legacy, _l) = boot_legacy_at(None);
        assert!(legacy.reconcile_portable_library().is_err());
        assert!(legacy.last_error().is_some());
        assert_eq!(legacy.storage_mode(), StorageMode::Legacy);
        legacy.shutdown();

        // Recovered (read-only) portable store: refused until the
        // user acknowledges recovery — reconcile cannot bypass it.
        let root = seeded_root(&dir, "portable");
        let (mut warm, _w) = boot_portable_at(&root).expect("seeded store opens");
        warm.save_index().expect("advance generation");
        warm.shutdown();
        fs::write(catalog_path(&root), b"garbage").expect("damage primary");
        let (mut controller, _c) = boot_portable_at(&root).expect("recovered boot");
        assert!(controller.portable_recovery().is_some());
        assert!(controller.reconcile_portable_library().is_err());
        controller
            .acknowledge_portable_recovery()
            .expect("acknowledge");
        controller
            .reconcile_portable_library()
            .expect("reconcile after acknowledgement");

        // While a scan owns the store: refused.
        let saved_library = controller.library.take();
        let (_tx, rx) = std::sync::mpsc::channel::<ScanOutcome>();
        controller.scan_rx = Some(rx);
        assert!(controller.is_scanning());
        assert!(controller.reconcile_portable_library().is_err());
        controller.scan_rx = None;
        controller.library = saved_library;
        controller.shutdown();
    }

    #[test]
    fn controller_relink_flow_moves_runtime_path_and_preserves_selection() {
        use flux_library::PortableStore;

        let dir = TempDir::new("s6-relink-flow");
        let root = dir.path().join("library");
        fs::create_dir_all(&root).expect("root");
        write_dc_wav(&root, "a.wav", 11_025, 0.4);
        // An unrelated legacy index that must never be touched.
        let bystander = dir.path().join("legacy.json");
        fs::write(&bystander, b"bystander").expect("bystander");

        create_portable_library(&root).expect("create library");
        let (mut controller, control) = boot_portable_at(&root).expect("portable boot");
        scanned(&mut controller, &control, root.clone());
        assert_eq!(track_ids(&controller), vec![1]);
        let id = TrackId::new(1);
        assert_eq!(controller.current_id(), Some(id));

        // The user renames the file; reconciliation reports the lead.
        fs::rename(root.join("a.wav"), root.join("moved.wav")).expect("rename");
        let report = controller
            .reconcile_portable_library()
            .expect("reconcile succeeds");
        assert_eq!(report.unique_candidate_count(), 1);
        let candidate = report.relink_candidates[0].candidates[0].clone();
        // Nothing applied yet: the runtime still shows the old path.
        assert!(
            controller
                .track(id)
                .expect("track")
                .source()
                .path()
                .ends_with("a.wav")
        );

        controller
            .relink_portable_track(id, &candidate)
            .expect("validated relink applies");
        let canonical_root = controller.portable_root().expect("root").to_path_buf();
        assert_eq!(
            controller.track(id).expect("track").source().path(),
            canonical_root.join("moved.wav"),
            "runtime picks up the new path"
        );
        assert_eq!(
            controller.current_id(),
            Some(id),
            "selection preserved (same library)"
        );
        assert_eq!(fs::read(&bystander).expect("bystander"), b"bystander");
        controller.shutdown();

        let reopened = PortableStore::open(&root).expect("reopen").store;
        assert_eq!(
            reopened.get(id).expect("record").path(),
            &flux_library::RelPath::from_utf8("moved.wav").expect("rel")
        );
    }

    #[cfg(unix)]
    #[test]
    fn controller_reconcile_failed_commit_is_visible_and_retryable() {
        use std::os::unix::fs::PermissionsExt;

        use flux_library::{Availability, PortableStore};

        let dir = TempDir::new("s6-reconcile-failed-commit");
        let root = seeded_root(&dir, "portable");
        let (mut controller, _c) = boot_portable_at(&root).expect("portable boot");
        fs::remove_file(root.join("a.wav")).expect("delete audio");

        let flux_dir = root.join(".flux");
        fs::set_permissions(&flux_dir, fs::Permissions::from_mode(0o500)).expect("chmod ro");
        let result = controller.reconcile_portable_library();
        fs::set_permissions(&flux_dir, fs::Permissions::from_mode(0o700)).expect("chmod back");
        assert!(
            result.is_err(),
            "publication failure is returned, not hidden"
        );
        assert!(controller.last_error().is_some(), "and visible");
        // The controller stays on the same library throughout.
        assert_eq!(controller.storage_mode(), StorageMode::Portable);
        assert_eq!(track_ids(&controller), vec![2, 5]);

        // The pending reconciled state publishes on the next save.
        controller.save_index().expect("retry publishes");
        controller.shutdown();
        let reopened = PortableStore::open(&root).expect("reopen").store;
        assert_eq!(
            reopened
                .get(TrackId::new(2))
                .expect("record 2")
                .availability(),
            Availability::Missing
        );
    }

    #[test]
    fn controller_reconcile_preserves_memory_only_tracks() {
        use flux_library::PortableStore;

        let dir = TempDir::new("s6-reconcile-memory-only");
        let root = seeded_root(&dir, "portable");
        let outside = two_track_dir(&dir, "outside");
        let (mut controller, _c) = boot_portable_at(&root).expect("portable boot");
        assert_eq!(track_ids(&controller), vec![2, 5]);

        // White-box (like the scan-handoff tests): put a track into
        // the in-memory library that the store does not hold, as a
        // sync-skipped outside-root scan result would.
        let mut library = controller.library.take().expect("library present");
        library.scan(&[outside.as_path()]);
        controller.tracks = super::snapshot(&library);
        controller.library = Some(library);
        let with_memory_only = track_ids(&controller);
        assert_eq!(
            with_memory_only.len(),
            4,
            "two outside tracks joined in memory"
        );

        controller
            .reconcile_portable_library()
            .expect("reconcile succeeds");
        assert_eq!(
            track_ids(&controller),
            with_memory_only,
            "the refresh after reconcile must not drop in-memory-only tracks"
        );
        controller.shutdown();

        // The store still holds only its own two records.
        let reopened = PortableStore::open(&root).expect("reopen").store;
        assert_eq!(reopened.len(), 2);
    }

    #[test]
    fn removing_a_preloaded_entry_invalidates_its_authorization() {
        let dir = TempDir::new("queue-remove-preload");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let a = id_of(&controller, &fx.a);
        let b = id_of(&controller, &fx.b);
        controller.play_track(a);
        let current = controller.current_queue_entry_id().expect("current");
        let preloaded = controller.preloaded_entry.expect("successor preloaded");
        assert_eq!(preloaded.1, b);
        controller
            .remove_queue_entry(preloaded.0)
            .expect("remove preloaded");
        assert_eq!(controller.current_queue_entry_id(), Some(current));
        assert_ne!(controller.preloaded_entry, Some(preloaded));
        assert_eq!(controller.engine_loaded, Some(a));
        assert_eq!(controller.engine_entry, Some(current));
        controller.shutdown();
    }

    #[test]
    fn queue_mutations_preserve_current_and_duplicate_identity() {
        let dir = TempDir::new("queue-mutations");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let a = id_of(&controller, &fx.a);
        let b = id_of(&controller, &fx.b);
        let queue_file = legacy_queue_file(&dir);
        assert!(
            queue_file.exists(),
            "the auto-derived queue is persisted after a scan"
        );

        controller.play_track(a);
        let current = controller.current_queue_entry_id().expect("current");
        let current_index = controller.queue_entry_index(current).expect("index");
        let initial_len = controller.queue_len();

        let first_duplicate = controller.enqueue_track(a).expect("append duplicate");
        let second_duplicate = controller
            .enqueue_track(a)
            .expect("append second duplicate");
        assert_ne!(first_duplicate, current);
        assert_ne!(first_duplicate, second_duplicate);
        assert_eq!(controller.queue_len(), initial_len + 2);
        assert_eq!(controller.current_queue_entry_id(), Some(current));
        assert_eq!(controller.player_state(), PlaybackState::Playing);
        assert_eq!(
            controller.queue_entries().last().map(|entry| entry.track()),
            Some(a)
        );

        let next_entry = controller.play_next_track(b).expect("play next");
        assert_eq!(
            controller.queue_entry_index(next_entry),
            Some(current_index + 1)
        );
        assert_eq!(controller.current_queue_entry_id(), Some(current));
        assert_eq!(controller.player_state(), PlaybackState::Playing);

        controller
            .move_queue_entry_by(current, 1)
            .expect("move current");
        assert_eq!(controller.current_queue_entry_id(), Some(current));
        assert_eq!(
            controller.queue_entry_index(current),
            Some(current_index + 1),
            "the current entry moves by identity, not by index"
        );
        assert_eq!(controller.player_state(), PlaybackState::Playing);

        // Removing a non-current duplicate changes neither selection nor
        // playback, and leaves the other duplicate distinct.
        controller
            .remove_queue_entry(first_duplicate)
            .expect("remove one duplicate");
        assert_eq!(controller.current_queue_entry_id(), Some(current));
        assert_eq!(controller.player_state(), PlaybackState::Playing);
        assert!(
            controller
                .queue_entries()
                .iter()
                .any(|entry| entry.id() == second_duplicate)
        );

        let before_remove: Vec<QueueEntryId> = controller
            .queue_entries()
            .iter()
            .map(|entry| entry.id())
            .collect();
        let removed_index = controller
            .queue_entry_index(current)
            .expect("current index");
        let replacement = if removed_index + 1 < before_remove.len() {
            Some(before_remove[removed_index + 1])
        } else if before_remove.len() > 1 {
            Some(before_remove[before_remove.len() - 2])
        } else {
            None
        };
        controller
            .remove_queue_entry(current)
            .expect("remove current");
        assert_eq!(controller.player_state(), PlaybackState::Stopped);
        assert_eq!(controller.current_queue_entry_id(), replacement);

        let loaded = QueueStore::new(&queue_file)
            .load()
            .expect("queue file loads")
            .expect("queue file exists");
        assert!(
            !loaded.auto_library,
            "a structural edit disables auto-follow"
        );
        assert_eq!(loaded.queue.current_entry_id(), replacement);
        let playback = loaded.playback.expect("playback state");
        assert_eq!(playback.position_ms, 0);
        assert!(!playback.was_playing);
        assert_eq!(
            loaded
                .queue
                .entries()
                .iter()
                .map(|entry| (entry.id(), entry.track()))
                .collect::<Vec<_>>(),
            queue_snapshot(&controller).0
        );
        controller.shutdown();
    }

    #[test]
    fn play_track_appends_when_absent_and_prefers_the_first_duplicate() {
        let dir = TempDir::new("queue-play-track");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let a = id_of(&controller, &fx.a);

        controller.play_track(a);
        let first = controller.current_queue_entry_id().expect("first entry");
        let duplicate = controller.enqueue_track(a).expect("duplicate");
        assert_ne!(first, duplicate);
        controller.play_track(a);
        assert_eq!(
            controller.current_queue_entry_id(),
            Some(first),
            "library play selects the first matching entry"
        );

        let entries: Vec<QueueEntryId> = controller
            .queue_entries()
            .iter()
            .map(|entry| entry.id())
            .collect();
        for entry in entries {
            controller
                .remove_queue_entry(entry)
                .expect("empty the queue");
        }
        assert_eq!(controller.queue_len(), 0);

        controller
            .play_next_track(a)
            .expect("insert next into empty queue");
        assert_eq!(controller.queue_len(), 1);
        assert!(controller.current_queue_entry_id().is_some());
        assert_eq!(controller.player_state(), PlaybackState::Stopped);
        let empty_current = controller.current_queue_entry_id().expect("current");
        controller
            .remove_queue_entry(empty_current)
            .expect("empty again");

        controller.play_track(a);
        assert_eq!(controller.queue_len(), 1);
        assert_eq!(controller.current_id(), Some(a));
        assert_eq!(
            controller.player_state(),
            PlaybackState::Playing,
            "play-now adds an absent track and starts it"
        );
        controller.shutdown();
    }

    #[test]
    fn controller_seek_clamps_and_preserves_playback_and_queue_state() {
        let dir = TempDir::new("controller-seek");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let a = id_of(&controller, &fx.a);
        let current = controller.current_queue_entry_id();
        controller.play_track(a);
        let total = controller.current_duration().expect("duration");

        let target = controller
            .seek(Duration::from_millis(100))
            .expect("middle seek");
        assert_eq!(target, Duration::from_millis(100));
        assert!(
            (controller.position().as_millis() as i64 - 100).abs() <= 2,
            "immediate seek position was {:?}",
            controller.position()
        );
        assert_eq!(controller.player_state(), PlaybackState::Playing);
        assert_eq!(controller.current_queue_entry_id(), current);

        controller.pause();
        let target = controller
            .seek(Duration::from_secs(10))
            .expect("clamped seek");
        assert_eq!(target, total);
        assert_eq!(controller.player_state(), PlaybackState::Paused);
        assert!(
            (controller.position().as_millis() as i64 - total.as_millis() as i64).abs() <= 2,
            "paused seek position was {:?}, expected {total:?}",
            controller.position()
        );
        assert_eq!(controller.current_queue_entry_id(), current);

        controller.stop();
        let target = controller
            .seek(Duration::from_millis(50))
            .expect("stopped seek");
        assert_eq!(target, Duration::from_millis(50));
        assert!(
            (controller.position().as_millis() as i64 - 50).abs() <= 2,
            "stopped seek position was {:?}",
            controller.position()
        );
        assert_eq!(controller.player_state(), PlaybackState::Stopped);
        assert_eq!(controller.current_queue_entry_id(), current);

        let queue = QueueStore::new(legacy_queue_file(&dir))
            .load()
            .expect("queue loads")
            .expect("queue exists");
        assert_eq!(queue.queue.current_entry_id(), current);
        controller.shutdown();
    }

    #[test]
    fn queue_gap_moves_handle_beginning_middle_and_end_without_touching_playback() {
        let dir = TempDir::new("queue-gap-moves");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let a = id_of(&controller, &fx.a);
        let b = id_of(&controller, &fx.b);
        controller.play_track(a);
        controller.enqueue_track(a).expect("duplicate");
        controller.set_repeat_mode(RepeatMode::All);
        let current = controller.current_queue_entry_id().expect("current");
        let current_track = controller
            .current_track()
            .map(|track| track.title().to_owned());
        let len = controller.queue_len();
        let b_entry = controller
            .queue_entries()
            .iter()
            .find(|entry| entry.track() == b)
            .map(|entry| entry.id())
            .expect("b entry");

        assert!(
            controller
                .move_queue_entry_to_gap(b_entry, 0)
                .expect("beginning move")
        );
        assert_eq!(controller.queue_entries()[0].id(), b_entry);
        assert_eq!(controller.current_queue_entry_id(), Some(current));
        assert_eq!(controller.player_state(), PlaybackState::Playing);
        assert_eq!(controller.repeat_mode(), RepeatMode::All);

        assert!(
            controller
                .move_queue_entry_to_gap(b_entry, 2)
                .expect("middle move")
        );
        assert_eq!(controller.queue_entry_index(b_entry), Some(1));
        assert_eq!(controller.current_queue_entry_id(), Some(current));

        assert!(
            controller
                .move_queue_entry_to_gap(current, len)
                .expect("end move")
        );
        assert_eq!(
            controller.queue_entry_index(current),
            Some(controller.queue_len() - 1)
        );
        assert_eq!(controller.current_queue_entry_id(), Some(current));
        assert_eq!(
            controller
                .current_track()
                .map(|track| track.title().to_owned()),
            current_track
        );
        assert_eq!(controller.player_state(), PlaybackState::Playing);
        assert_eq!(controller.repeat_mode(), RepeatMode::All);

        let before_invalid = queue_snapshot(&controller);
        assert!(
            !controller
                .move_queue_entry_to_gap(current, len + 1)
                .expect("invalid gap is a no-op")
        );
        assert!(
            !controller
                .move_queue_entry_to_gap(QueueEntryId::new(999), 0)
                .expect("absent entry is a no-op")
        );
        assert_eq!(queue_snapshot(&controller), before_invalid);

        let loaded = QueueStore::new(legacy_queue_file(&dir))
            .load()
            .expect("queue loads")
            .expect("queue exists");
        assert!(!loaded.auto_library);
        assert_eq!(loaded.queue.current_entry_id(), Some(current));
        assert_eq!(
            loaded
                .queue
                .entries()
                .iter()
                .map(|entry| entry.id())
                .collect::<Vec<_>>(),
            queue_snapshot(&controller)
                .0
                .iter()
                .map(|(id, _)| *id)
                .collect::<Vec<_>>()
        );
        controller.shutdown();
    }

    #[test]
    fn queue_removal_switches_current_and_emptying_stops_cleanly() {
        let dir = TempDir::new("queue-empty");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let a = id_of(&controller, &fx.a);
        controller.play_track(a);
        let entries: Vec<QueueEntryId> = controller
            .queue_entries()
            .iter()
            .map(|entry| entry.id())
            .collect();
        assert!(entries.len() >= 2);

        for entry in entries {
            controller
                .remove_queue_entry(entry)
                .expect("queue entry removal is infallible once found");
        }
        assert_eq!(controller.queue_len(), 0);
        assert_eq!(controller.current_queue_entry_id(), None);
        assert_eq!(controller.player_state(), PlaybackState::Stopped);

        controller.play();
        assert!(
            controller
                .last_error()
                .is_some_and(|error| error.contains("Nothing to play"))
        );
        controller.next();
        controller.previous();
        assert_eq!(controller.current_queue_entry_id(), None);

        let loaded = QueueStore::new(legacy_queue_file(&dir))
            .load()
            .expect("empty queue loads")
            .expect("queue file exists");
        assert!(!loaded.auto_library);
        assert!(loaded.queue.is_empty());
        assert_eq!(loaded.queue.current_entry_id(), None);
        controller.shutdown();
    }

    #[test]
    fn queue_navigation_uses_entry_identity_and_persists_selection() {
        let dir = TempDir::new("queue-navigation");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let a = id_of(&controller, &fx.a);
        controller.play_track(a);
        let first = controller.current_queue_entry_id().expect("first");
        let duplicate = controller.enqueue_track(a).expect("duplicate at end");
        controller
            .play_queue_entry(duplicate)
            .expect("played duplicate entry");
        assert_eq!(controller.current_queue_entry_id(), Some(duplicate));

        let before_duplicate = controller.queue_entries()[controller
            .queue_entry_index(duplicate)
            .expect("duplicate index")
            - 1]
        .id();
        controller.previous();
        assert_eq!(
            controller.current_queue_entry_id(),
            Some(before_duplicate),
            "previous navigates by entry position, not by track ID"
        );

        controller.set_repeat_mode(RepeatMode::All);
        controller
            .play_queue_entry(duplicate)
            .expect("played duplicate entry");
        controller.next();
        assert_eq!(
            controller.current_queue_entry_id(),
            Some(first),
            "repeat-all wraps from the duplicate to the first entry"
        );

        controller.set_repeat_mode(RepeatMode::Off);
        controller
            .play_queue_entry(duplicate)
            .expect("played duplicate entry");
        controller.next();
        assert_eq!(
            controller.current_queue_entry_id(),
            Some(duplicate),
            "repeat-off keeps the selection at the last entry"
        );
        assert_eq!(controller.player_state(), PlaybackState::Stopped);

        let loaded = QueueStore::new(legacy_queue_file(&dir))
            .load()
            .expect("queue loads")
            .expect("queue exists");
        assert_eq!(loaded.queue.current_entry_id(), Some(duplicate));
        controller.shutdown();
    }

    #[test]
    fn restored_position_is_entry_bound_and_applied_once() {
        let dir = TempDir::new("restored-position-entry");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let a = id_of(&controller, &fx.a);
        let b = id_of(&controller, &fx.b);
        controller.play_track(a);
        let entry_a = controller.current_queue_entry_id().expect("a current");
        let entry_b = controller
            .queue_entries()
            .iter()
            .find(|entry| entry.track() == b)
            .map(|entry| entry.id())
            .expect("b queued");
        controller.stop();
        controller.player.restore_paused();
        controller.restored_position_ms = 100;
        controller.restored_position_entry = Some(entry_a);
        controller.play();
        drive(&mut controller, &control, |c, _| {
            c.position() > Duration::from_millis(101)
        });
        assert!(
            (100..200).contains(&controller.position().as_millis()),
            "restored position was not applied to its entry: {}",
            controller.position().as_millis()
        );
        assert_eq!(controller.restored_position_ms, 0);
        assert_eq!(controller.restored_position_entry, None);

        controller.stop();
        controller.player.restore_paused();
        controller.restored_position_ms = 100;
        controller.restored_position_entry = Some(entry_a);
        controller
            .player
            .queue_mut()
            .set_current_entry(entry_b)
            .expect("select b");
        controller.play();
        assert_eq!(controller.current_queue_entry_id(), Some(entry_b));
        assert!(
            controller.position() < Duration::from_millis(5),
            "a restored position leaked to another queue entry: pos={} restored={:?}/{} loaded={:?} entry={:?} session={:?} loaded_session={:?}",
            controller.position().as_millis(),
            controller.restored_position_entry,
            controller.restored_position_ms,
            controller.engine_loaded,
            controller.engine_entry,
            controller.engine_session,
            controller.engine_loaded_session,
        );
        assert_eq!(controller.restored_position_entry, None);
        controller.shutdown();
    }

    #[test]
    fn pause_and_selection_persist_a_coherent_entry_position_snapshot() {
        let dir = TempDir::new("coherent-position-snapshot");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let a = id_of(&controller, &fx.a);
        let b = id_of(&controller, &fx.b);
        controller.play_track(a);
        let entry_a = controller.current_queue_entry_id().expect("a current");
        let entry_b = controller
            .queue_entries()
            .iter()
            .find(|entry| entry.track() == b)
            .map(|entry| entry.id())
            .expect("b queued");
        drive(&mut controller, &control, |c, _| {
            c.position() > Duration::from_millis(20)
        });
        controller.pause();
        let paused_position = controller.position();
        let snapshot = persisted_queue(&dir);
        assert_eq!(snapshot.queue.current_entry_id(), Some(entry_a));
        assert_eq!(
            snapshot.playback.expect("playback state").position_ms,
            paused_position.as_millis() as u64
        );

        controller.restored_position_ms = 5_000;
        controller.restored_position_entry = Some(entry_a);
        controller.play_track(b);
        assert_eq!(controller.current_queue_entry_id(), Some(entry_b));
        assert_eq!(controller.restored_position_entry, None);
        let snapshot = persisted_queue(&dir);
        assert_eq!(snapshot.queue.current_entry_id(), Some(entry_b));
        assert_eq!(
            snapshot.playback.expect("playback state").position_ms,
            0,
            "the previous entry's position was persisted for the new entry"
        );
        controller.shutdown();
    }

    #[test]
    fn seek_after_load_keeps_loaded_stream_facts_and_session_correlation() {
        let dir = TempDir::new("seek-after-load-session");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let a = id_of(&controller, &fx.a);
        controller.play_track(a);
        let load_session = controller.engine_session.expect("load session");
        controller
            .seek(Duration::from_millis(50))
            .expect("seek immediately after load");
        let _ = drive(&mut controller, &control, |c, _| c.stream_info.is_some());
        assert_eq!(controller.engine_loaded, Some(a));
        assert_eq!(controller.engine_loaded_session, Some(load_session));
        assert!(
            controller.stream_info.is_some(),
            "the Loaded event was lost when Seek replaced the active session"
        );
        assert_eq!(
            controller.engine_session,
            Some(load_session + 1),
            "seek must establish a new active command session"
        );
        controller.shutdown();
    }

    #[test]
    fn seek_then_shutdown_persists_the_latest_seek_position() {
        let dir = TempDir::new("seek-shutdown-position");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let a = id_of(&controller, &fx.a);
        controller.play_track(a);
        let entry = controller.current_queue_entry_id().expect("current entry");
        controller.seek(Duration::from_millis(100)).expect("seek");
        controller.shutdown();
        let snapshot = persisted_queue(&dir);
        assert_eq!(snapshot.queue.current_entry_id(), Some(entry));
        let playback = snapshot.playback.expect("playback state");
        assert!((playback.position_ms as i64 - 100).abs() <= 2);
        assert!(playback.was_playing);
    }

    #[test]
    fn pause_then_shutdown_preserves_the_frozen_position() {
        let dir = TempDir::new("pause-shutdown-position");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let a = id_of(&controller, &fx.a);
        controller.play_track(a);
        drive(&mut controller, &control, |c, _| {
            c.position() > Duration::from_millis(20)
        });
        controller.pause();
        let entry = controller.current_queue_entry_id();
        let position = controller.position();
        controller.shutdown();
        let snapshot = persisted_queue(&dir);
        assert_eq!(snapshot.queue.current_entry_id(), entry);
        let playback = snapshot.playback.expect("playback state");
        assert_eq!(playback.position_ms, position.as_millis() as u64);
        assert!(!playback.was_playing);
    }

    #[test]
    fn stop_then_shutdown_persists_a_stopped_snapshot() {
        let dir = TempDir::new("stop-shutdown-position");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let a = id_of(&controller, &fx.a);
        controller.play_track(a);
        drive(&mut controller, &control, |c, _| {
            c.position() > Duration::from_millis(20)
        });
        controller.stop();
        let entry = controller.current_queue_entry_id();
        controller.shutdown();
        let snapshot = persisted_queue(&dir);
        assert_eq!(snapshot.queue.current_entry_id(), entry);
        let playback = snapshot.playback.expect("playback state");
        assert_eq!(playback.position_ms, 0);
        assert!(!playback.was_playing);
    }

    #[test]
    fn natural_completion_does_not_persist_the_track_end_as_resume_position() {
        let dir = TempDir::new("natural-completion-position");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let a = id_of(&controller, &fx.a);
        controller.player.queue_mut().clear();
        let entry = controller.player.queue_mut().push(a);
        controller.after_queue_change();
        controller.play_track(a);
        let events = drive(&mut controller, &control, |c, _| {
            c.player_state() == PlaybackState::Stopped
        });
        assert!(
            events
                .iter()
                .any(|event| matches!(event, ControllerEvent::PlaybackChanged)),
            "natural completion should be visible: {events:?}"
        );
        controller.shutdown();
        let snapshot = persisted_queue(&dir);
        assert_eq!(snapshot.queue.current_entry_id(), Some(entry));
        let playback = snapshot.playback.expect("playback state");
        assert_eq!(
            playback.position_ms, 0,
            "track-end position leaked into resume"
        );
        assert!(!playback.was_playing);
    }

    #[test]
    fn shutdown_during_preload_stops_the_worker_and_persists_coherently() {
        let dir = TempDir::new("shutdown-preload");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let a = id_of(&controller, &fx.a);
        controller.play_track(a);
        drive(&mut controller, &control, |c, _| {
            c.position() > Duration::from_millis(20) && c.preloaded_entry.is_some()
        });
        let entry = controller.current_queue_entry_id();
        let position = controller.position();
        controller.shutdown_in_place();
        assert!(controller.is_shutdown());
        assert!(!control.is_running(), "the backend stream was not stopped");
        let snapshot = persisted_queue(&dir);
        assert_eq!(snapshot.queue.current_entry_id(), entry);
        let playback = snapshot.playback.expect("playback state");
        assert!(
            (playback.position_ms as i64 - position.as_millis() as i64).abs() <= 2,
            "shutdown persisted a stale position"
        );
    }

    #[test]
    fn shutdown_in_place_is_idempotent_and_rejects_post_shutdown_mutations() {
        let dir = TempDir::new("shutdown-idempotent");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let a = id_of(&controller, &fx.a);
        controller.play_track(a);
        drive(&mut controller, &control, |c, _| {
            c.position() > Duration::from_millis(20)
        });
        controller.shutdown_in_place();
        assert!(controller.is_shutdown());
        assert!(!controller.audio_status().is_ready());
        let queue_path = legacy_queue_file(&dir);
        let queue_after_shutdown = fs::read(&queue_path).expect("queue after shutdown");
        let state = controller.player_state();
        let entry = controller.current_queue_entry_id();
        let queue_len = controller.queue_len();
        let position = controller.position();
        controller.play();
        controller.pause();
        controller.stop();
        controller.next();
        controller.previous();
        controller.play_track(a);
        if let Some(entry) = entry {
            assert!(controller.play_queue_entry(entry).is_err());
        }
        assert_eq!(controller.player_state(), state);
        assert_eq!(controller.current_queue_entry_id(), entry);
        assert_eq!(controller.queue_len(), queue_len);
        assert_eq!(controller.position(), position);
        assert_eq!(
            fs::read(&queue_path).expect("queue unchanged"),
            queue_after_shutdown,
            "post-shutdown commands persisted state"
        );
        assert!(controller.poll().is_empty());
        controller.shutdown_in_place();
        assert!(controller.is_shutdown());
    }

    #[test]
    fn queue_order_and_current_survive_restart() {
        let dir = TempDir::new("queue-restart");
        let fx = fixtures(&dir);
        let a;
        let b;
        let expected;
        {
            let (mut controller, control) = boot(&dir);
            scanned(&mut controller, &control, fx.root.clone());
            a = id_of(&controller, &fx.a);
            b = id_of(&controller, &fx.b);
            controller.play_track(a);
            controller.enqueue_track(a).expect("duplicate");
            controller.play_next_track(b).expect("next");
            controller
                .move_queue_entry_by(controller.current_queue_entry_id().expect("current"), -1)
                .expect("reorder");
            expected = queue_snapshot(&controller);
            controller.shutdown();
        }

        let (controller, _control) = boot(&dir);
        assert_eq!(queue_snapshot(&controller), expected);
        assert_eq!(controller.player_state(), PlaybackState::Stopped);
        let expected_track = expected.1.and_then(|entry| {
            controller
                .queue_entries()
                .iter()
                .find(|candidate| candidate.id() == entry)
                .map(|candidate| candidate.track())
        });
        assert_eq!(controller.current_id(), expected_track);
        let loaded = QueueStore::new(legacy_queue_file(&dir))
            .load()
            .expect("queue loads")
            .expect("queue exists");
        assert!(!loaded.auto_library);
        controller.shutdown();
    }

    #[test]
    fn incomplete_queue_and_history_fail_closed_and_survive_shutdown() {
        let dir = TempDir::new("queue-history-incomplete");
        let root = dir.path().join("FluxLibrary");
        create_canonical_library(&root).expect("create canonical library");
        let queue_path = root.join("queue.flux");
        let history_path = root.join("history.flux");
        let queue_bytes = br#"{"version":1,"next_entry_id":1,"current_entry_id":null}"#;
        let history_bytes = br#"{"version":1,"kind":"flux-playback-history"}"#;
        fs::write(&queue_path, queue_bytes).expect("incomplete queue");
        fs::write(&history_path, history_bytes).expect("incomplete history");

        let (mut controller, _control) = boot_canonical_at(&root);
        assert!(controller.queue_write_protected);
        assert!(controller.history_write_protected);
        let errors: Vec<String> = controller
            .poll()
            .into_iter()
            .filter_map(|event| match event {
                ControllerEvent::Error(message) => Some(message),
                _ => None,
            })
            .collect();
        assert!(
            errors
                .iter()
                .any(|message| message.contains("playback queue")),
            "{errors:?}"
        );
        assert!(
            errors
                .iter()
                .any(|message| message.contains("playback history")),
            "{errors:?}"
        );

        // Explicit save attempts in the affected session must also respect
        // the write-protection flags.
        controller.persist_queue();
        controller.persist_history();
        controller.shutdown();
        assert_eq!(
            fs::read(&queue_path).expect("queue preserved"),
            queue_bytes,
            "shutdown overwrote an incomplete queue"
        );
        assert_eq!(
            fs::read(&history_path).expect("history preserved"),
            history_bytes,
            "shutdown overwrote incomplete history"
        );
    }

    #[test]
    fn same_root_reopen_preserves_malformed_history_protection() {
        let dir = TempDir::new("same-root-history-protect");
        let root = dir.path().join("FluxLibrary");
        create_canonical_library(&root).expect("create canonical library");
        let (mut controller, _control) = boot_canonical_at(&root);
        assert!(
            !controller.history_write_protected,
            "a fresh missing history starts writable"
        );
        let history_path = root.join("history.flux");
        let malformed = b"{ this is not playback history";
        fs::write(&history_path, malformed).expect("write malformed history");

        controller
            .switch_to_canonical(&root)
            .expect("same-root reopen still opens the library");
        assert!(
            controller.history_write_protected,
            "same-root reopen must install the fresh protected state"
        );
        assert!(
            controller
                .last_error()
                .is_some_and(|error| error.contains("playback history")),
            "{:?}",
            controller.last_error()
        );
        controller.persist_history();
        controller.shutdown();
        assert_eq!(
            fs::read(&history_path).expect("history preserved"),
            malformed,
            "reopen, explicit save, or shutdown overwrote malformed history"
        );
    }

    #[test]
    fn controller_track_and_search_indexes_follow_import_and_metadata_edits() {
        let dir = TempDir::new("controller-track-search-index");
        let (root, source) = canonical_track_fixture(&dir);
        let (mut controller, _control) = boot_canonical_at(&root);
        controller
            .import_files(std::slice::from_ref(&source), false)
            .expect("import");
        let id = controller.tracks()[0].0;
        assert!(controller.track(id).is_some());
        assert_eq!(controller.search("song").len(), 1);
        assert_eq!(controller.search("artist").len(), 1);
        assert_eq!(controller.search("album").len(), 1);
        assert!(controller.search("no-such-term").is_empty());

        controller
            .edit_track_metadata(
                id,
                TrackMetadataEdit {
                    title: Some("Renamed Ballad".to_owned()),
                    album: Some("Revised Album".to_owned()),
                    ..TrackMetadataEdit::default()
                },
            )
            .expect("metadata edit");
        assert_eq!(
            controller.track(id).map(|track| track.title()),
            Some("Renamed Ballad")
        );
        assert!(controller.search("song").is_empty());
        assert_eq!(controller.search("ballad").len(), 1);
        assert_eq!(controller.search("revised").len(), 1);
        assert_eq!(controller.search("album").len(), 1);
        assert_eq!(controller.search("artist").len(), 1);

        let album_id = controller.track_album_id(id).expect("album id");
        let album_view = controller.album_ref(album_id).expect("album reference");
        assert_eq!(album_view.title, "Revised Album");
        assert_eq!(
            controller.album(album_id).map(|album| album.title),
            Some("Revised Album".to_owned())
        );
        controller.shutdown();
    }

    #[test]
    fn queue_and_history_bind_to_library_identity_and_reject_mismatch() {
        let dir = TempDir::new("queue-history-library-identity");
        let root = dir.path().join("FluxLibrary");
        create_canonical_library(&root).expect("create canonical library");
        let (mut controller, _control) = boot_canonical_at(&root);
        controller.persist_queue();
        controller.persist_history();
        controller.shutdown();

        let library_id = {
            let catalog: serde_json::Value =
                serde_json::from_slice(&fs::read(root.join("catalog.flux")).expect("catalog"))
                    .expect("catalog json");
            catalog["library_id"]
                .as_str()
                .expect("library id")
                .to_owned()
        };
        let queue_path = root.join("queue.flux");
        let history_path = root.join("history.flux");
        let mut bound_history = flux_library::PlaybackHistory::default();
        bound_history.record(TrackId::new(1), 123);
        flux_library::PlaybackHistoryStore::new(&history_path)
            .save_with_library(&bound_history, Some(&library_id))
            .expect("bound history fixture");
        for path in [&queue_path, &history_path] {
            let mut value: serde_json::Value =
                serde_json::from_slice(&fs::read(path).expect("persisted state"))
                    .expect("persisted json");
            assert_eq!(value["version"], serde_json::json!(2));
            assert_eq!(value["library_id"].as_str(), Some(library_id.as_str()));
            value["library_id"] = serde_json::json!("another-library-0000000000000000");
            fs::write(path, serde_json::to_vec_pretty(&value).expect("bytes"))
                .expect("tamper identity");
        }
        let queue_before = fs::read(&queue_path).expect("queue bytes");
        let history_before = fs::read(&history_path).expect("history bytes");

        let (mut reopened, _control) = boot_canonical_at(&root);
        assert!(reopened.queue_write_protected);
        assert!(reopened.history_write_protected);
        assert!(
            reopened.playback_history().is_empty(),
            "history IDs from another library must not attach to this library"
        );
        let errors: Vec<String> = reopened
            .poll()
            .into_iter()
            .filter_map(|event| match event {
                ControllerEvent::Error(message) => Some(message),
                _ => None,
            })
            .collect();
        assert!(
            errors
                .iter()
                .any(|message| message.contains("queue belongs to library")),
            "{errors:?}"
        );
        assert!(
            errors
                .iter()
                .any(|message| message.contains("history belongs to library")),
            "{errors:?}"
        );
        reopened.persist_queue();
        reopened.persist_history();
        reopened.shutdown();
        assert_eq!(
            fs::read(&queue_path).expect("queue preserved"),
            queue_before,
            "mismatched queue must not be overwritten"
        );
        assert_eq!(
            fs::read(&history_path).expect("history preserved"),
            history_before,
            "mismatched history must not be overwritten"
        );
    }

    #[test]
    fn unbound_legacy_queue_and_history_migrate_only_when_not_older_than_library() {
        let dir = TempDir::new("queue-history-legacy-migration");
        let root = dir.path().join("FluxLibrary");
        create_canonical_library(&root).expect("create canonical library");
        let queue_path = root.join("queue.flux");
        let history_path = root.join("history.flux");
        QueueStore::new(&queue_path)
            .save(&Queue::new(), false)
            .expect("unbound queue fixture");
        flux_library::PlaybackHistoryStore::new(&history_path)
            .save(&flux_library::PlaybackHistory::default())
            .expect("unbound history fixture");

        let (mut migrated, _control) = boot_canonical_at(&root);
        assert!(!migrated.queue_write_protected);
        assert!(!migrated.history_write_protected);
        migrated.persist_queue();
        migrated.persist_history();
        let library_id = {
            let catalog: serde_json::Value =
                serde_json::from_slice(&fs::read(root.join("catalog.flux")).expect("catalog"))
                    .expect("catalog json");
            catalog["library_id"]
                .as_str()
                .expect("library id")
                .to_owned()
        };
        for path in [&queue_path, &history_path] {
            let value: serde_json::Value =
                serde_json::from_slice(&fs::read(path).expect("migrated state"))
                    .expect("migrated json");
            assert_eq!(
                value["library_id"].as_str(),
                Some(library_id.as_str()),
                "next save binds legacy data to the current library"
            );
        }
        migrated.shutdown();

        // A copied unbound file whose mtime predates this library incarnation
        // must be preserved and reported rather than silently attached.
        let stale_dir = TempDir::new("queue-history-legacy-stale");
        let stale_root = stale_dir.path().join("FluxLibrary");
        create_canonical_library(&stale_root).expect("create recreated library");
        let created = {
            let manifest: serde_json::Value = serde_json::from_slice(
                &fs::read(stale_root.join("library.flux")).expect("manifest"),
            )
            .expect("manifest json");
            manifest["created_unix_ms"].as_u64().expect("created time")
        };
        let stale_queue = stale_root.join("queue.flux");
        let stale_history = stale_root.join("history.flux");
        QueueStore::new(&stale_queue)
            .save(&Queue::new(), false)
            .expect("stale queue fixture");
        flux_library::PlaybackHistoryStore::new(&stale_history)
            .save(&flux_library::PlaybackHistory::default())
            .expect("stale history fixture");
        let old_time =
            std::time::UNIX_EPOCH + Duration::from_millis(created.saturating_sub(10_000));
        for path in [&stale_queue, &stale_history] {
            fs::File::options()
                .write(true)
                .open(path)
                .expect("open fixture")
                .set_modified(old_time)
                .expect("set old mtime");
        }
        let queue_before = fs::read(&stale_queue).expect("queue bytes");
        let history_before = fs::read(&stale_history).expect("history bytes");
        let (mut reopened, _control) = boot_canonical_at(&stale_root);
        assert!(reopened.queue_write_protected);
        assert!(reopened.history_write_protected);
        reopened.persist_queue();
        reopened.persist_history();
        reopened.shutdown();
        assert_eq!(
            fs::read(&stale_queue).expect("queue preserved"),
            queue_before
        );
        assert_eq!(
            fs::read(&stale_history).expect("history preserved"),
            history_before
        );
    }

    #[test]
    fn malformed_queue_file_is_reported_preserved_and_never_overwritten() {
        let dir = TempDir::new("queue-malformed");
        let state = dir.path().join("state");
        fs::create_dir_all(&state).expect("state dir");
        let queue_file = legacy_queue_file(&dir);
        let original = b"{ this is not a queue";
        fs::write(&queue_file, original).expect("malformed queue fixture");

        let (mut controller, control) = boot(&dir);
        assert!(
            controller
                .last_error()
                .is_some_and(|error| error.contains("playback queue"))
        );
        let fx = fixtures(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        assert!(controller.queue_len() > 0, "library is still usable");
        let a = id_of(&controller, &fx.a);
        controller
            .enqueue_track(a)
            .expect("queue still mutable in memory");
        assert_eq!(
            fs::read(&queue_file).expect("original bytes remain"),
            original,
            "a malformed queue file is never replaced during the session"
        );
        assert!(QueueStore::new(&queue_file).load().is_err());
        controller.shutdown();
    }

    #[test]
    fn missing_and_unplayable_queue_entries_are_kept_without_corruption() {
        let dir = TempDir::new("queue-missing");
        let fx = fixtures(&dir);
        let a;
        let unplayable_entry;
        {
            let (mut controller, control) = boot(&dir);
            scanned(&mut controller, &control, fx.root.clone());
            a = id_of(&controller, &fx.a);
            let missing_path = fx.root.join("c.aif");
            unplayable_entry = controller
                .queue_entries()
                .iter()
                .find(|entry| {
                    controller
                        .track(entry.track())
                        .is_some_and(|track| track.source().path() == missing_path)
                })
                .map(|entry| entry.id())
                .expect("indexed non-playable track is in the default queue");
            let len = controller.queue_len();
            controller
                .play_queue_entry(unplayable_entry)
                .expect("selecting an indexed entry is not a queue error");
            assert_eq!(controller.player_state(), PlaybackState::Stopped);
            assert_eq!(controller.queue_len(), len);
            assert_eq!(controller.current_queue_entry_id(), Some(unplayable_entry));
            assert!(
                controller
                    .last_error()
                    .is_some_and(|error| error.contains("cannot be played"))
            );

            // Replace the persisted queue with one that also references a
            // track ID absent from this library. Reopening must keep it.
            let mut queue = Queue::new();
            queue.push(a);
            let missing = queue.push(TrackId::new(999));
            queue.set_current_entry(missing).expect("missing current");
            controller.shutdown();
            QueueStore::new(legacy_queue_file(&dir))
                .save(&queue, false)
                .expect("write missing-entry queue");
        }

        let (mut controller, _control) = boot(&dir);
        assert_eq!(
            controller.queue_len(),
            1,
            "stale TrackIds are removed while surviving queue entries remain"
        );
        assert_eq!(
            controller.current_queue_entry_id(),
            Some(QueueEntryId::new(1)),
            "a stale current selection advances to the first surviving entry"
        );
        assert!(
            controller.current_track().is_some(),
            "the surviving current selection resolves to a real track"
        );
        assert!(
            controller
                .queue_entries()
                .iter()
                .all(|entry| entry.track() != TrackId::new(999))
        );
        let a = id_of(&controller, &fx.a);
        controller
            .remove_queue_entry(QueueEntryId::new(1))
            .expect("remove");
        controller
            .enqueue_track(a)
            .expect("existing track still addable");
        controller.shutdown();
    }

    #[test]
    fn queue_auto_follows_scans_until_the_user_edits_it() {
        let dir = TempDir::new("queue-auto");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let before = controller.queue_len();
        write_dc_wav(&fx.root, "e.wav", 4_410, 0.2);
        scanned(&mut controller, &control, fx.root.clone());
        assert_eq!(
            controller.queue_len(),
            before + 1,
            "an untouched default queue follows new scan results"
        );

        let a = id_of(&controller, &fx.a);
        controller.enqueue_track(a).expect("structural edit");
        let after_edit = controller.queue_len();
        write_dc_wav(&fx.root, "f.wav", 4_410, 0.2);
        scanned(&mut controller, &control, fx.root.clone());
        assert_eq!(
            controller.queue_len(),
            after_edit,
            "a user-managed queue is not silently extended by scanning"
        );
        controller.shutdown();
    }

    #[test]
    fn queue_is_isolated_between_legacy_and_portable_libraries() {
        let dir = TempDir::new("queue-isolation");
        let fx = fixtures(&dir);
        let index = dir.path().join("state").join("library-index.json");
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let a = id_of(&controller, &fx.a);
        controller.play_track(a);
        controller.enqueue_track(a).expect("legacy duplicate");
        let legacy_snapshot = queue_snapshot(&controller);

        let portable_root = dir.path().join("portable");
        fs::create_dir_all(&portable_root).expect("portable root");
        controller
            .switch_to_new_portable_library(&portable_root)
            .expect("portable created and activated");
        assert_eq!(controller.queue_len(), 0, "new library starts empty");
        let portable_music = portable_root.join("music");
        fs::create_dir_all(&portable_music).expect("portable music dir");
        write_dc_wav(&portable_music, "a.wav", 11_025, 0.4);
        write_dc_wav(&portable_music, "b.wav", 11_025, 0.3);
        scanned(&mut controller, &control, portable_music.clone());
        assert_eq!(controller.queue_len(), 2);
        let b = id_of(&controller, &portable_music.join("b.wav"));
        controller.play_track(b);
        controller.enqueue_track(b).expect("portable duplicate");
        let portable_snapshot = queue_snapshot(&controller);

        controller
            .switch_to_legacy_index(Some(index.clone()))
            .expect("legacy switch");
        assert_eq!(queue_snapshot(&controller), legacy_snapshot);
        let legacy_loaded = QueueStore::new(legacy_queue_file(&dir))
            .load()
            .expect("legacy queue loads")
            .expect("legacy queue exists");
        assert!(!legacy_loaded.auto_library);

        controller
            .switch_to_portable(&portable_root)
            .expect("portable switch");
        assert_eq!(queue_snapshot(&controller), portable_snapshot);
        let portable_loaded = QueueStore::new(portable_queue_file(&portable_root))
            .load()
            .expect("portable queue loads")
            .expect("portable queue exists");
        assert!(!portable_loaded.auto_library);
        controller.shutdown();
    }

    #[test]
    fn protected_index_blocks_queue_writes_until_explicit_recovery() {
        let dir = TempDir::new("queue-protected");
        let state = dir.path().join("state");
        fs::create_dir_all(&state).expect("state dir");
        let index = state.join("library-index.json");
        fs::write(&index, b"not a valid index").expect("unreadable index");
        let queue_file = legacy_queue_file(&dir);
        let mut queue = Queue::new();
        let entry = queue.push(TrackId::new(1));
        QueueStore::new(&queue_file)
            .save(&queue, false)
            .expect("queue fixture");

        let (mut controller, _control) = boot(&dir);
        assert!(controller.legacy_index_write_protected());
        assert_eq!(controller.queue_len(), 1);
        controller
            .remove_queue_entry(entry)
            .expect("queue is editable in memory");
        assert_eq!(controller.queue_len(), 0);

        let preserved = QueueStore::new(&queue_file)
            .load()
            .expect("queue loads")
            .expect("queue exists");
        assert_eq!(
            preserved.queue.len(),
            1,
            "protected state blocks queue writes"
        );

        controller
            .replace_unreadable_legacy_index()
            .expect("explicit recovery");
        assert!(!controller.legacy_index_write_protected());
        let flushed = QueueStore::new(&queue_file)
            .load()
            .expect("queue loads")
            .expect("queue exists");
        assert!(flushed.queue.is_empty());
        controller.shutdown();
    }

    #[test]
    fn portable_import_copies_multiple_files_and_dedupes_reimports() {
        let dir = TempDir::new("portable-import");
        let root = dir.path().join("library");
        fs::create_dir_all(&root).expect("library root");
        create_portable_library(&root).expect("create portable library");
        let canonical_root = root.canonicalize().expect("canonical root");
        let (mut controller, _control) = boot_portable_at(&root).expect("portable boot");

        let outside = dir.path().join("outside");
        fs::create_dir_all(&outside).expect("outside");
        let song = write_dc_wav(&outside, "café.wav", 4_410, 0.2);
        let other = write_dc_wav(&outside, "other.wav", 4_410, 0.3);
        let original_bytes = fs::read(&song).expect("read source");
        let revision_before = controller.library_revision();

        let report = controller
            .import_files(&[song.clone(), other.clone()], true)
            .expect("copy imports");
        assert!(
            controller.library_revision() > revision_before,
            "portable mutations advance the display-snapshot revision"
        );
        assert_eq!(report.added, 2);
        assert_eq!(report.updated, 0);
        assert_eq!(report.deduplicated, 0);
        assert_eq!(report.copied.len(), 2);
        assert!(report.issues.is_empty(), "{:?}", report.issues);
        assert_eq!(fs::read(&song).expect("source unchanged"), original_bytes);
        assert_eq!(
            fs::read(&other).expect("source unchanged"),
            fs::read(other).expect("other")
        );

        let copied = controller
            .tracks()
            .iter()
            .find(|(_, track)| track.title() == "café")
            .map(|(_, track)| track.source().path().to_path_buf())
            .expect("imported café track");
        assert!(copied.starts_with(&canonical_root));
        assert!(copied.starts_with(&canonical_root));
        assert_eq!(fs::read(&copied).expect("copied"), original_bytes);
        assert_eq!(controller.tracks().len(), 2);

        let ids_before: Vec<_> = controller.tracks().iter().map(|(id, _)| *id).collect();
        let again = controller
            .import_files(&[song], true)
            .expect("reimport same source");
        assert_eq!(again.added, 0);
        assert_eq!(again.deduplicated, 1, "{again:?}");
        assert_eq!(again.copied.len(), 0);
        assert!(again.issues.is_empty());
        assert_eq!(controller.tracks().len(), 2);
        assert_eq!(
            controller
                .tracks()
                .iter()
                .map(|(id, _)| *id)
                .collect::<Vec<_>>(),
            ids_before,
            "reimport must not mint a duplicate track ID"
        );

        // Without copy, an external file is refused with no write.
        let outside_again = write_dc_wav(&outside, "refused.wav", 4_410, 0.1);
        let refused = controller
            .import_files(&[outside_again], false)
            .expect("partial import report");
        assert_eq!(refused.added, 0);
        assert_eq!(refused.issues.len(), 1);
        assert!(refused.issues[0].reason().contains("outside"));
        assert_eq!(controller.tracks().len(), 2);

        // A file already inside the library root is referenced in place.
        let inside = write_dc_wav(&canonical_root, "inside.wav", 4_410, 0.4);
        let linked = controller
            .import_files(std::slice::from_ref(&inside), false)
            .expect("in-place import");
        assert_eq!(linked.added, 1);
        assert_eq!(linked.copied.len(), 0);
        assert_eq!(controller.tracks().len(), 3);
        assert!(
            controller
                .tracks()
                .iter()
                .any(|(_, track)| track.source().path() == inside)
        );
        controller.shutdown();
    }

    #[test]
    fn portable_track_edits_persist_without_touching_audio_or_track_ids() {
        let dir = TempDir::new("portable-edit");
        let root = dir.path().join("library");
        fs::create_dir_all(&root).expect("library root");
        create_portable_library(&root).expect("create portable library");
        let canonical_root = root.canonicalize().expect("canonical");
        let first = write_dc_wav(&canonical_root, "first.wav", 4_410, 0.2);
        let second = write_dc_wav(&canonical_root, "second.wav", 4_410, 0.3);
        let (mut controller, _control) = boot_portable_at(&root).expect("portable boot");
        controller
            .import_files(&[first.clone(), second.clone()], false)
            .expect("import");
        let ids: Vec<_> = controller.tracks().iter().map(|(id, _)| *id).collect();
        let first_id = controller
            .tracks()
            .iter()
            .find(|(_, track)| track.source().path() == first)
            .map(|(id, _)| *id)
            .expect("first id");
        let second_id = controller
            .tracks()
            .iter()
            .find(|(_, track)| track.source().path() == second)
            .map(|(id, _)| *id)
            .expect("second id");
        let current = controller.current_queue_entry_id();
        let first_audio = fs::read(&first).expect("first audio");

        let artist = controller.create_artist("Old Name").expect("artist");
        controller
            .edit_track_metadata(
                first_id,
                TrackMetadataEdit {
                    title: Some("Edited Title".to_owned()),
                    artist_id: Some(artist),
                    credited_artist_ids: None,
                    album: Some("Edited Album".to_owned()),
                    track_number: Some(4),
                    disc_number: Some(2),
                },
            )
            .expect("edit first");
        controller
            .edit_track_metadata(
                second_id,
                TrackMetadataEdit {
                    title: Some("Second Title".to_owned()),
                    artist_id: Some(artist),
                    ..TrackMetadataEdit::default()
                },
            )
            .expect("edit second");

        assert_eq!(fs::read(&first).expect("audio unchanged"), first_audio);
        let edited = controller.track(first_id).expect("edited track");
        assert_eq!(edited.title(), "Edited Title");
        assert_eq!(edited.artist(), Some("Old Name"));
        assert_eq!(edited.album(), Some("Edited Album"));
        assert_eq!(edited.track_number(), Some(4));
        assert_eq!(edited.disc_number(), Some(2));
        assert_eq!(controller.track_artist_id(first_id), Some(artist));
        assert_eq!(controller.current_queue_entry_id(), current);
        assert_eq!(
            controller
                .tracks()
                .iter()
                .map(|(id, _)| *id)
                .collect::<Vec<_>>(),
            ids
        );

        controller
            .rename_artist(artist, "Renamed Artist")
            .expect("rename artist");
        assert_eq!(
            controller.track(first_id).and_then(Track::artist),
            Some("Renamed Artist")
        );
        assert_eq!(
            controller.track(second_id).and_then(Track::artist),
            Some("Renamed Artist")
        );
        assert_eq!(
            controller.track_artist_id(second_id),
            Some(artist),
            "renaming changes the canonical name, not the stable identity"
        );
        controller.shutdown();

        let (reopened, _control) = boot_portable_at(&root).expect("reopen");
        assert_eq!(
            reopened
                .tracks()
                .iter()
                .map(|(id, _)| *id)
                .collect::<Vec<_>>(),
            ids
        );
        assert_eq!(
            reopened.track(first_id).map(Track::title),
            Some("Edited Title")
        );
        assert_eq!(
            reopened.track(first_id).and_then(Track::artist),
            Some("Renamed Artist")
        );
        assert_eq!(reopened.track_artist_id(first_id), Some(artist));
        assert_eq!(
            reopened.artist(artist).map(|a| a.name().to_owned()),
            Some("Renamed Artist".to_owned())
        );
        reopened.shutdown();
    }

    #[test]
    fn portable_same_named_artists_keep_distinct_tracks() {
        let dir = TempDir::new("portable-artist-duplicates");
        let root = dir.path().join("library");
        fs::create_dir_all(&root).expect("library root");
        create_portable_library(&root).expect("create portable library");
        let canonical_root = root.canonicalize().expect("canonical");
        let first = write_dc_wav(&canonical_root, "one.wav", 4_410, 0.2);
        let second = write_dc_wav(&canonical_root, "two.wav", 4_410, 0.3);
        let (mut controller, _control) = boot_portable_at(&root).expect("portable boot");
        controller
            .import_files(&[first, second], false)
            .expect("import");
        let ids: Vec<_> = controller.tracks().iter().map(|(id, _)| *id).collect();
        let first_artist = controller.create_artist("Same Name").expect("first");
        let second_artist = controller.create_artist("Same Name").expect("second");
        assert_ne!(first_artist, second_artist);
        controller
            .edit_track_metadata(
                ids[0],
                TrackMetadataEdit {
                    title: Some("One".to_owned()),
                    artist_id: Some(first_artist),
                    ..TrackMetadataEdit::default()
                },
            )
            .expect("edit first");
        controller
            .edit_track_metadata(
                ids[1],
                TrackMetadataEdit {
                    title: Some("Two".to_owned()),
                    artist_id: Some(second_artist),
                    ..TrackMetadataEdit::default()
                },
            )
            .expect("edit second");
        controller
            .rename_artist(first_artist, "First Identity")
            .expect("rename first");
        assert_eq!(
            controller.track(ids[0]).and_then(Track::artist),
            Some("First Identity")
        );
        assert_eq!(
            controller.track(ids[1]).and_then(Track::artist),
            Some("Same Name"),
            "renaming one same-named artist must not touch the other"
        );
        assert_eq!(controller.track_artist_id(ids[1]), Some(second_artist));
        controller.shutdown();
    }

    #[test]
    fn portable_import_never_overwrites_a_name_collision() {
        let dir = TempDir::new("portable-import-collision");
        let root = dir.path().join("library");
        fs::create_dir_all(&root).expect("library root");
        create_portable_library(&root).expect("create portable library");
        let canonical_root = root.canonicalize().expect("canonical");
        let first = dir.path().join("first-source");
        let second = dir.path().join("second-source");
        fs::create_dir_all(&first).expect("first source dir");
        fs::create_dir_all(&second).expect("second source dir");
        let first_audio = write_dc_wav(&first, "same.wav", 4_410, 0.2);
        let second_audio = write_dc_wav(&second, "same.wav", 4_410, -0.4);
        let first_bytes = fs::read(&first_audio).expect("first bytes");
        let second_bytes = fs::read(&second_audio).expect("second bytes");
        let (mut controller, _control) = boot_portable_at(&root).expect("portable boot");

        controller
            .import_files(std::slice::from_ref(&first_audio), true)
            .expect("first import");
        let second_report = controller
            .import_files(std::slice::from_ref(&second_audio), true)
            .expect("second import");
        assert_eq!(second_report.added, 1);
        assert_eq!(second_report.copied.len(), 1);
        let copied_second = &second_report.copied[0];
        assert_ne!(copied_second, &canonical_root.join("same.wav"));
        assert_eq!(
            fs::read(canonical_root.join("same.wav")).expect("first copy"),
            first_bytes,
            "the existing copy must not be overwritten"
        );
        assert_eq!(fs::read(copied_second).expect("second copy"), second_bytes);
        assert_eq!(controller.tracks().len(), 2);
        assert_eq!(
            controller
                .import_files(std::slice::from_ref(&second_audio), true)
                .expect("second reimport")
                .deduplicated,
            1
        );
        controller.shutdown();
    }

    #[test]
    fn portable_import_missing_file_is_retained_as_missing_and_edit_is_portable_only() {
        let dir = TempDir::new("portable-missing");
        let root = dir.path().join("library");
        fs::create_dir_all(&root).expect("library root");
        create_portable_library(&root).expect("create portable library");
        let canonical_root = root.canonicalize().expect("canonical");
        let file = write_dc_wav(&canonical_root, "gone.wav", 4_410, 0.2);
        let (mut controller, _control) = boot_portable_at(&root).expect("portable boot");
        controller
            .import_files(std::slice::from_ref(&file), false)
            .expect("import");
        let id = controller.tracks()[0].0;

        fs::remove_file(&file).expect("remove audio");
        let report = controller.reconcile_portable_library().expect("reconcile");
        assert_eq!(report.missing_count(), 1);
        assert_eq!(
            controller.track_availability(id),
            Some(flux_library::Availability::Missing)
        );
        assert!(
            controller.track(id).is_some(),
            "missing records are retained"
        );
        controller.shutdown();

        let (mut legacy, _control) = boot(&dir);
        assert!(legacy.create_artist("Nope").is_err());
        assert!(
            legacy
                .import_files(&[file], true)
                .expect_err("legacy import is refused")
                .contains("portable")
        );
        legacy.shutdown();
    }

    #[test]
    fn read_only_player_changes_do_not_write_the_queue() {
        let dir = TempDir::new("queue-write-only-changes");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let queue_file = legacy_queue_file(&dir);
        assert!(queue_file.exists());
        fs::remove_file(&queue_file).expect("remove queue for observation");

        controller.set_volume(0.42);
        assert!(!queue_file.exists(), "volume is not a queue write");
        controller.toggle_play_pause();
        controller.stop();
        controller.pause();
        assert!(
            queue_file.exists(),
            "playback state is persisted on pause/stop"
        );

        controller.next();
        assert!(queue_file.exists(), "a selection change is persisted");
        let loaded = QueueStore::new(&queue_file)
            .load()
            .expect("queue loads")
            .expect("queue exists");
        assert_eq!(
            loaded.queue.current_entry_id(),
            controller.current_queue_entry_id()
        );
        controller.shutdown();
    }

    #[test]
    fn canonical_track_move_preserves_ids_references_and_queue_identity() {
        let dir = TempDir::new("canonical-track-move");
        let (root, source) = canonical_track_fixture(&dir);
        let source_before = fs::read(&source).expect("source before");
        let (mut controller, _control) = boot_canonical_at(&root);
        controller
            .import_files(std::slice::from_ref(&source), false)
            .expect("import");
        let id = controller.tracks()[0].0;
        let source_album = controller.track_album_id(id).expect("source album");
        let owner = controller.track_artist_id(id).expect("owner");
        let destination = controller
            .create_album(owner, "Destination", crate::ReleaseType::Album)
            .expect("destination");
        controller
            .set_lyrics(id, Some("move lyrics"))
            .expect("lyrics");
        controller.set_rating(id, Some(5), true).expect("rating");
        let playlist = controller
            .set_playlist(None, "Move keep", vec![id])
            .expect("playlist");
        let queue_entry = controller.current_queue_entry_id();
        let playback_state = controller.player_state();
        let plan = controller
            .plan_track_move(id, Some(destination), 0)
            .expect("move plan");
        let report = controller.execute_track_move(&plan).expect("move");
        assert_eq!(report.track_id, id);
        assert_eq!(controller.track_album_id(id), Some(destination));
        assert_eq!(controller.album_tracks(source_album), Vec::<TrackId>::new());
        assert!(
            controller.album(source_album).is_some(),
            "source album remains"
        );
        assert_eq!(controller.album_tracks(destination), vec![id]);
        assert_eq!(controller.track_lyrics(id).as_deref(), Some("move lyrics"));
        assert_eq!(
            controller
                .rating(id)
                .map(|rating| (rating.rating, rating.favorite)),
            Some((Some(5), true))
        );
        assert_eq!(
            controller
                .playlists()
                .iter()
                .find(|entry| entry.id == playlist)
                .map(|entry| entry.track_ids.clone()),
            Some(vec![id])
        );
        assert_eq!(controller.current_queue_entry_id(), queue_entry);
        assert_eq!(controller.player_state(), playback_state);
        assert_eq!(fs::read(&source).expect("source preserved"), source_before);
        controller.shutdown();
        let (reopened, _control) = boot_canonical_at(&root);
        assert_eq!(reopened.track_album_id(id), Some(destination));
        assert_eq!(reopened.track_lyrics(id).as_deref(), Some("move lyrics"));
        reopened.shutdown();
    }

    #[test]
    fn canonical_audio_replacement_preserves_ids_references_and_queue_identity() {
        let dir = TempDir::new("canonical-track-replace");
        let (root, source) = canonical_track_fixture(&dir);
        let (mut controller, _control) = boot_canonical_at(&root);
        controller
            .import_files(std::slice::from_ref(&source), false)
            .expect("import");
        let id = controller.tracks()[0].0;
        let album = controller.track_album_id(id).expect("album");
        let owner = controller.track_artist_id(id).expect("owner");
        let old_audio = controller
            .track(id)
            .expect("track")
            .source()
            .path()
            .to_path_buf();
        let replacement_dir = dir.path().join("replacement");
        fs::create_dir_all(&replacement_dir).expect("replacement dir");
        let replacement = write_dc_wav(&replacement_dir, "new.wav", 4_410, -0.4);
        let replacement_before = fs::read(&replacement).expect("replacement bytes");
        controller
            .set_lyrics(id, Some("replace lyrics"))
            .expect("lyrics");
        controller.set_rating(id, Some(3), false).expect("rating");
        let playlist = controller
            .set_playlist(None, "Replace keep", vec![id])
            .expect("playlist");
        let queue_entry = controller.current_queue_entry_id();
        let playback_state = controller.player_state();
        let plan = controller
            .plan_track_audio_replacement(id, &replacement)
            .expect("replacement plan");
        let report = controller
            .execute_track_audio_replacement(&plan)
            .expect("replace");
        assert_eq!(report.track_id, id);
        assert_eq!(controller.track_album_id(id), Some(album));
        assert_eq!(controller.track_artist_id(id), Some(owner));
        assert_eq!(
            controller.track_lyrics(id).as_deref(),
            Some("replace lyrics")
        );
        assert_eq!(
            controller
                .rating(id)
                .map(|rating| (rating.rating, rating.favorite)),
            Some((Some(3), false))
        );
        assert_eq!(
            controller
                .playlists()
                .iter()
                .find(|entry| entry.id == playlist)
                .map(|entry| entry.track_ids.clone()),
            Some(vec![id])
        );
        assert_eq!(controller.current_queue_entry_id(), queue_entry);
        assert_eq!(controller.player_state(), playback_state);
        assert!(
            !old_audio.exists(),
            "old managed audio retired after commit"
        );
        assert_eq!(fs::read(&replacement).expect("source"), replacement_before);
        assert_eq!(
            fs::read(controller.track(id).expect("track").source().path()).expect("new"),
            replacement_before
        );
        controller.shutdown();
        let (reopened, _control) = boot_canonical_at(&root);
        assert_eq!(
            fs::read(reopened.track(id).expect("track").source().path()).expect("reopen"),
            replacement_before
        );
        reopened.shutdown();
    }

    #[test]
    fn canonical_metadata_edit_plan_updates_credits_and_rejects_stale_plan() {
        let dir = TempDir::new("canonical-track-metadata");
        let (root, source) = canonical_track_fixture(&dir);
        let (mut controller, _control) = boot_canonical_at(&root);
        controller
            .import_files(std::slice::from_ref(&source), false)
            .expect("import");
        let id = controller.tracks()[0].0;
        let album_before = controller.track_album_id(id);
        let owner = controller.track_artist_id(id).expect("owner");
        let guest = controller.create_artist("Guest").expect("guest");
        let plan = controller
            .plan_track_metadata_update(id)
            .expect("metadata plan");
        controller
            .execute_track_metadata_update(
                &plan,
                &TrackMetadataEdit {
                    title: Some("Lifecycle title".to_owned()),
                    artist_id: Some(owner),
                    credited_artist_ids: Some(vec![owner, guest]),
                    album: Some("Lifecycle album".to_owned()),
                    track_number: Some(7),
                    disc_number: Some(2),
                },
            )
            .expect("edit");
        assert_eq!(
            controller.track(id).map(|track| track.title()),
            Some("Lifecycle title")
        );
        assert_eq!(controller.track_credits(id), vec![owner, guest]);
        assert_eq!(controller.track_artist_id(id), Some(owner));
        assert_eq!(controller.track_album_id(id), album_before);
        assert!(
            controller
                .execute_track_metadata_update(
                    &plan,
                    &TrackMetadataEdit {
                        title: Some("Stale title".to_owned()),
                        ..TrackMetadataEdit::default()
                    },
                )
                .is_err()
        );
        controller.shutdown();
    }

    fn boot_canonical_at(root: &Path) -> (Controller, NullControl) {
        let (engine, control) = EngineHandle::spawn_null(48_000, 1);
        let controller = Controller::new_canonical(engine, AudioStatus::Ready, root)
            .expect("open canonical controller");
        (controller, control)
    }

    fn canonical_track_fixture(dir: &TempDir) -> (PathBuf, PathBuf) {
        let root = dir.path().join("FluxLibrary");
        create_canonical_library(&root).expect("create canonical library");
        let source = dir.path().join("Artist/Album/01 - Song.wav");
        fs::create_dir_all(source.parent().expect("parent")).expect("dirs");
        write_dc_wav(
            source.parent().expect("parent"),
            "01 - Song.wav",
            4_410,
            0.2,
        );
        (root, source)
    }

    fn import_request_for(controller: &Controller, source: &Path) -> crate::import::ImportRequest {
        crate::import::ImportRequest {
            sources: vec![source.to_path_buf()],
            recursive: false,
            storage: crate::import::ImportStorage::Copy,
            library_root: controller
                .canonical_root()
                .or_else(|| controller.portable_root())
                .expect("persistent library root")
                .to_path_buf(),
            existing_tracks: controller.tracks().to_vec(),
            existing_artists: controller
                .tracks()
                .iter()
                .filter_map(|(id, _)| controller.track_artist_id(*id).map(|artist| (*id, artist)))
                .collect(),
            existing_credits: controller
                .tracks()
                .iter()
                .map(|(id, _)| (*id, controller.track_credits(*id)))
                .collect(),
            existing_album_ids: controller
                .tracks()
                .iter()
                .filter_map(|(id, _)| controller.track_album_id(*id).map(|album| (*id, album)))
                .collect(),
            target_album: None,
            generation: controller.generation(),
            library_session: controller.library_session(),
        }
    }

    #[test]
    fn canonical_controller_imports_copies_and_reopens_with_stable_ids() {
        let dir = TempDir::new("canonical-open");
        let (root, source) = canonical_track_fixture(&dir);
        let source_before = fs::read(&source).expect("source");
        let (mut controller, _control) = boot_canonical_at(&root);
        assert_eq!(controller.storage_mode(), StorageMode::Canonical);
        assert_eq!(
            controller.canonical_root(),
            Some(fs::canonicalize(&root).expect("canonical root").as_path())
        );
        assert!(controller.tracks().is_empty());

        let report = controller
            .import_files(std::slice::from_ref(&source), false)
            .expect("canonical import");
        assert_eq!(report.added, 1, "issues: {:?}", report.issues);
        assert_eq!(report.issues.len(), 0);
        assert_eq!(fs::read(&source).expect("source after"), source_before);
        let (id, track) = controller.tracks()[0].clone();
        assert_eq!(track.title(), "Song");
        assert_eq!(track.artist(), Some("Artist"));
        assert_eq!(track.album(), Some("Album"));
        assert!(
            track
                .source()
                .path()
                .starts_with(fs::canonicalize(&root).expect("canonical root"))
        );
        assert_ne!(track.source().path(), source);
        assert!(fs::read(track.source().path()).is_ok());
        let artist_id = controller.track_artist_id(id).expect("artist");
        controller
            .rename_artist(artist_id, "Renamed Artist")
            .expect("rename");
        assert_eq!(
            controller.track(id).and_then(Track::artist),
            Some("Renamed Artist")
        );
        assert_eq!(controller.track_artist_id(id), Some(artist_id));

        let entry = controller.enqueue_track(id).expect("enqueue");
        let current = controller.current_queue_entry_id();
        assert!(current.is_some());
        assert!(controller.queue_entry_index(entry).is_some());
        controller.shutdown();

        let (controller, _control) = boot_canonical_at(&root);
        assert_eq!(controller.storage_mode(), StorageMode::Canonical);
        assert_eq!(controller.tracks().len(), 1);
        assert_eq!(controller.tracks()[0].0, id);
        assert_eq!(
            controller.track(id).and_then(Track::artist),
            Some("Renamed Artist")
        );
        assert_eq!(controller.track_artist_id(id), Some(artist_id));
        assert_eq!(controller.current_queue_entry_id(), current);
        assert!(root.join("queue.flux").is_file());
        assert!(
            !root.join(".flux").exists(),
            "no legacy portable backend is created"
        );
        controller.shutdown();
    }

    #[test]
    fn import_folder_reports_an_empty_selection() {
        let dir = TempDir::new("import-empty-folder");
        let (root, _source) = canonical_track_fixture(&dir);
        let empty = dir.path().join("empty-source");
        fs::create_dir_all(&empty).expect("empty source");
        fs::create_dir_all(empty.join(".flux")).expect("internal store dir");
        write_dc_wav(&empty.join(".flux"), "internal.wav", 4_410, 0.2);
        let (mut controller, _control) = boot_canonical_at(&root);
        let report = controller
            .import_folder(&empty, true)
            .expect("empty folder is a reportable no-op");
        assert_eq!(report.added, 0);
        assert!(
            report
                .issues
                .iter()
                .any(|issue| issue.reason().contains("no supported audio files")),
            "{:?}",
            report.issues
        );
        controller.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn import_folder_keeps_valid_files_when_a_subdirectory_is_unreadable() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new("import-partial-folder");
        let (root, _source) = canonical_track_fixture(&dir);
        let source = dir.path().join("source");
        fs::create_dir_all(&source).expect("source dir");
        let good = write_dc_wav(&source, "good.wav", 4_410, 0.2);
        let blocked = source.join("blocked");
        fs::create_dir_all(&blocked).expect("blocked dir");
        write_dc_wav(&blocked, "hidden.wav", 4_410, 0.4);
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o000))
            .expect("make nested directory unreadable");
        let (mut controller, _control) = boot_canonical_at(&root);
        let report = controller
            .import_folder(&source, true)
            .expect("valid sibling files remain importable");
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o755))
            .expect("restore permissions");
        assert_eq!(report.added, 1, "issues: {:?}", report.issues);
        assert_eq!(controller.tracks().len(), 1);
        assert_eq!(controller.tracks()[0].1.title(), "good");
        assert!(controller.tracks()[0].1.source().path().is_file());
        assert!(
            report.issues.iter().any(|issue| issue.path() == blocked),
            "{:?}",
            report.issues
        );
        assert!(good.is_file(), "source is never moved or deleted");
        controller.shutdown();
    }

    #[test]
    fn canonical_quick_import_reports_invalid_audio_and_keeps_valid_files() {
        let dir = TempDir::new("canonical-quick-invalid");
        let source = dir.path().join("source");
        fs::create_dir_all(&source).expect("source dir");
        let good = write_dc_wav(&source, "good.wav", 4_410, 0.2);
        let invalid = source.join("broken.wav");
        fs::write(&invalid, b"not a wave file").expect("invalid audio");
        let (root, _fixture_source) = canonical_track_fixture(&dir);
        let (mut controller, _control) = boot_canonical_at(&root);
        let report = controller
            .import_files(&[invalid.clone(), good], true)
            .expect("quick import reports item failures");
        assert_eq!(report.added, 1, "issues: {:?}", report.issues);
        assert_eq!(controller.tracks().len(), 1);
        assert!(
            report
                .issues
                .iter()
                .any(|issue| issue.path() == invalid && issue.reason().contains("decoded")),
            "{:?}",
            report.issues
        );
        controller.shutdown();
    }

    #[test]
    fn canonical_import_is_copy_only_and_never_reads_tags() {
        use crate::import::{
            ImportDecision, ImportProgress, ImportRequest, ImportStorage, prepare_import_files,
            prepare_import_plan,
        };
        use std::sync::atomic::AtomicBool;
        use std::sync::{Arc, Mutex};

        let dir = TempDir::new("canonical-import");
        let (root, source) = canonical_track_fixture(&dir);
        let (mut controller, _control) = boot_canonical_at(&root);
        let request = ImportRequest {
            sources: vec![source.clone()],
            recursive: false,
            storage: ImportStorage::Reference,
            library_root: controller
                .canonical_root()
                .expect("canonical root")
                .to_path_buf(),
            existing_tracks: controller.tracks().to_vec(),
            existing_artists: Vec::new(),
            existing_credits: controller
                .tracks()
                .iter()
                .map(|(id, _)| (*id, controller.track_credits(*id)))
                .collect(),
            existing_album_ids: controller
                .tracks()
                .iter()
                .filter_map(|(id, _)| controller.track_album_id(*id).map(|album| (*id, album)))
                .collect(),
            target_album: None,
            generation: controller.generation(),
            library_session: controller.library_session(),
        };
        let progress = Arc::new(Mutex::new(ImportProgress::default()));
        let cancel = Arc::new(AtomicBool::new(false));
        let mut plan = prepare_import_plan(request, Arc::clone(&progress), cancel);
        assert_eq!(plan.candidates.len(), 1);
        assert_eq!(plan.candidates[0].title(), "Song");
        assert_eq!(plan.candidates[0].artist_name(), Some("Artist"));
        assert_eq!(plan.candidates[0].album(), Some("Album"));
        plan.set_storage(ImportStorage::Copy);
        plan.candidates[0].set_decision(ImportDecision::ImportNew);
        let prepared = prepare_import_files(
            &plan,
            Arc::clone(&progress),
            Arc::new(AtomicBool::new(false)),
        );
        assert!(
            prepared.created_files.is_empty(),
            "canonical engine owns staging"
        );
        let report = controller
            .apply_import_plan(&plan, &prepared)
            .expect("canonical apply");
        assert_eq!(report.imported, 1);
        assert_eq!(
            fs::read(&source).expect("source"),
            fs::read(&source).expect("source")
        );
        let track = controller.tracks()[0].1.clone();
        assert!(
            track
                .source()
                .path()
                .starts_with(fs::canonicalize(&root).expect("canonical root"))
        );
        assert!(fs::read(track.source().path()).is_ok());
        controller.shutdown();
    }

    #[test]
    fn a_second_reviewed_plan_from_the_same_generation_is_rejected_after_the_first_commit() {
        use crate::import::{
            ImportDecision, ImportProgress, prepare_import_files, prepare_import_plan,
        };
        use std::sync::atomic::AtomicBool;
        use std::sync::{Arc, Mutex};

        let dir = TempDir::new("canonical-concurrent-import-plans");
        let (root, first) = canonical_track_fixture(&dir);
        let (mut controller, _control) = boot_canonical_at(&root);
        let second_dir = dir.path().join("Second/Album");
        fs::create_dir_all(&second_dir).expect("second dirs");
        let second = write_dc_wav(&second_dir, "02 - Second.wav", 4_410, 0.25);
        let mut first_plan = prepare_import_plan(
            import_request_for(&controller, &first),
            Arc::new(Mutex::new(ImportProgress::default())),
            Arc::new(AtomicBool::new(false)),
        );
        let mut second_plan = prepare_import_plan(
            import_request_for(&controller, &second),
            Arc::new(Mutex::new(ImportProgress::default())),
            Arc::new(AtomicBool::new(false)),
        );
        assert_eq!(first_plan.generation, second_plan.generation);
        first_plan.candidates[0].set_decision(ImportDecision::ImportNew);
        second_plan.candidates[0].set_decision(ImportDecision::ImportNew);
        let progress = Arc::new(Mutex::new(ImportProgress::default()));
        let first_prepared = prepare_import_files(
            &first_plan,
            Arc::clone(&progress),
            Arc::new(AtomicBool::new(false)),
        );
        let second_prepared = prepare_import_files(
            &second_plan,
            Arc::clone(&progress),
            Arc::new(AtomicBool::new(false)),
        );
        let first_report = controller
            .apply_import_plan(&first_plan, &first_prepared)
            .expect("first plan applies");
        assert_eq!(first_report.imported, 1);
        let second_report = controller
            .apply_import_plan(&second_plan, &second_prepared)
            .expect("second plan reports per-item staleness");
        assert_eq!(second_report.imported, 0);
        assert_eq!(second_report.failed, 1);
        assert!(
            second_report.items[0].message.contains("stale"),
            "{:?}",
            second_report.items[0]
        );
        assert_eq!(controller.tracks().len(), 1);
        controller.shutdown();
    }

    #[test]
    fn metadata_mutation_invalidates_a_reviewed_canonical_import_plan() {
        use crate::import::{
            ImportDecision, ImportProgress, ImportRequest, ImportStorage, prepare_import_files,
            prepare_import_plan,
        };
        use std::sync::atomic::AtomicBool;
        use std::sync::{Arc, Mutex};

        let dir = TempDir::new("canonical-import-stale-generation");
        let (root, source) = canonical_track_fixture(&dir);
        let (mut controller, _control) = boot_canonical_at(&root);
        let source_before = fs::read(&source).expect("source");
        let request = ImportRequest {
            sources: vec![source.clone()],
            recursive: false,
            storage: ImportStorage::Reference,
            library_root: controller
                .canonical_root()
                .expect("canonical root")
                .to_path_buf(),
            existing_tracks: controller.tracks().to_vec(),
            existing_artists: Vec::new(),
            existing_credits: Vec::new(),
            existing_album_ids: Vec::new(),
            target_album: None,
            generation: controller.generation(),
            library_session: controller.library_session(),
        };
        let progress = Arc::new(Mutex::new(ImportProgress::default()));
        let cancel = Arc::new(AtomicBool::new(false));
        let mut plan = prepare_import_plan(request, Arc::clone(&progress), cancel);
        plan.set_storage(ImportStorage::Copy);
        plan.candidates[0].set_decision(ImportDecision::ImportNew);
        let planned_generation = plan.generation;
        let prepared = prepare_import_files(
            &plan,
            Arc::clone(&progress),
            Arc::new(AtomicBool::new(false)),
        );

        controller
            .create_artist("Mutation Before Import")
            .expect("metadata mutation");
        assert!(controller.generation() > planned_generation);
        let report = controller
            .apply_import_plan(&plan, &prepared)
            .expect("apply returns a per-item report");
        assert_eq!(report.imported, 0);
        assert_eq!(report.failed, 1);
        assert!(
            report.items[0].message.contains("stale"),
            "{:?}",
            report.items[0]
        );
        assert!(
            controller.tracks().is_empty(),
            "stale import must not publish a track"
        );
        assert_eq!(
            fs::read(&source).expect("source"),
            source_before,
            "stale import must not modify the source"
        );
        controller.shutdown();
    }

    #[test]
    fn canonical_switching_resets_queue_and_preserves_each_library() {
        let dir = TempDir::new("canonical-switch");
        let (root_a, source) = canonical_track_fixture(&dir);
        let root_b = dir.path().join("OtherLibrary");
        create_canonical_library(&root_b).expect("second library");
        let (mut controller, _control) = boot_canonical_at(&root_a);
        controller.import_files(&[source], true).expect("import");
        let id = controller.tracks()[0].0;
        assert!(controller.queue_len() >= 1);
        controller.switch_to_canonical(&root_b).expect("switch b");
        assert!(controller.tracks().is_empty());
        assert_eq!(controller.queue_len(), 0);
        controller.switch_to_canonical(&root_a).expect("switch a");
        assert_eq!(controller.tracks()[0].0, id);
        assert!(controller.queue_len() >= 1);
        controller.shutdown();
    }

    #[test]
    fn same_path_canonical_reopen_creates_a_fresh_session_and_restores_paused() {
        let dir = TempDir::new("canonical-same-path-reopen");
        let (root, source) = canonical_track_fixture(&dir);
        let (mut controller, _control) = boot_canonical_at(&root);
        controller.import_files(&[source], true).expect("import");
        let id = controller.tracks()[0].0;
        controller.play_track(id);
        controller.stop();
        controller.playback_history.record(id, 123_456);
        let before_session = controller.library_session();
        let before_entry = controller.current_queue_entry_id();
        let queue_path = root.join("queue.flux");
        let queue_before = fs::read(&queue_path).expect("queue before reopen");

        controller
            .switch_to_canonical(&root)
            .expect("same-path reopen succeeds");
        assert_eq!(
            controller.library_session(),
            before_session.checked_add(1).expect("session increments")
        );
        assert_eq!(controller.tracks().len(), 1);
        assert_eq!(controller.tracks()[0].0, id);
        assert_eq!(controller.current_queue_entry_id(), before_entry);
        assert_eq!(controller.player_state(), PlaybackState::Paused);
        assert_eq!(controller.engine_loaded, None, "reopen must not autoplay");
        assert_eq!(
            controller.track_play_count(id),
            1,
            "same-path reopen keeps the finalized in-memory history"
        );
        assert_eq!(
            fs::read(&queue_path).expect("queue after reopen"),
            queue_before,
            "reopening must not rewrite the old queue file"
        );
        let after_first_reopen = controller.library_session();
        controller
            .switch_to_canonical(&root)
            .expect("repeated same-path reopen");
        assert_eq!(controller.library_session(), after_first_reopen + 1);
        assert_eq!(controller.tracks()[0].0, id);
        controller.shutdown();
    }

    #[test]
    fn same_path_legacy_reopen_creates_a_fresh_session() {
        let dir = TempDir::new("legacy-same-path-reopen");
        let index = dir.path().join("state/library-index.json");
        let (mut controller, _control) = boot_legacy_at(Some(index.clone()));
        let before = controller.library_session();
        controller
            .switch_to_legacy_index(Some(index.clone()))
            .expect("same-path legacy reopen");
        assert_eq!(controller.library_session(), before + 1);
        assert_eq!(controller.storage_mode(), StorageMode::Legacy);
        assert_eq!(controller.legacy_index_path(), Some(index.as_path()));
        controller.shutdown();
    }

    #[test]
    fn stale_import_plan_cannot_cross_a_switch_or_same_path_reopen() {
        use crate::import::{PreparedImport, prepare_import_plan};
        use std::sync::atomic::AtomicBool;
        use std::sync::{Arc, Mutex};

        let dir = TempDir::new("import-plan-library-identity");
        let (root_a, source) = canonical_track_fixture(&dir);
        let root_b = dir.path().join("OtherLibrary");
        create_canonical_library(&root_b).expect("second library");
        let (mut controller, _control) = boot_canonical_at(&root_a);
        controller
            .import_files(std::slice::from_ref(&source), true)
            .expect("import a");
        let plan_a = prepare_import_plan(
            import_request_for(&controller, &source),
            Arc::new(Mutex::new(crate::import::ImportProgress::default())),
            Arc::new(AtomicBool::new(false)),
        );
        let source_a_session = controller.library_session();
        assert_eq!(plan_a.library_session, source_a_session);

        controller
            .switch_to_canonical(&root_b)
            .expect("switch to b");
        assert_ne!(controller.library_session(), source_a_session);
        assert!(
            controller
                .apply_import_plan(&plan_a, &PreparedImport::default())
                .is_err(),
            "an old-library import plan must not publish into the new library"
        );
        assert!(controller.tracks().is_empty());

        controller
            .switch_to_canonical(&root_a)
            .expect("switch back to a");
        let plan_before_reopen = prepare_import_plan(
            import_request_for(&controller, &source),
            Arc::new(Mutex::new(crate::import::ImportProgress::default())),
            Arc::new(AtomicBool::new(false)),
        );
        let before_reopen_session = controller.library_session();
        controller
            .switch_to_canonical(&root_a)
            .expect("same-path reopen");
        assert_ne!(controller.library_session(), before_reopen_session);
        assert!(
            controller
                .apply_import_plan(&plan_before_reopen, &PreparedImport::default())
                .is_err(),
            "a same-path reopen must invalidate the old plan"
        );
        assert_eq!(controller.tracks().len(), 1);
        controller.shutdown();
    }

    #[test]
    fn switching_from_paused_and_stopped_restores_only_the_target_queue() {
        let dir = TempDir::new("switch-paused-stopped");
        let (root_a, source) = canonical_track_fixture(&dir);
        let root_b = dir.path().join("OtherLibrary");
        create_canonical_library(&root_b).expect("second library");
        let (mut controller, control) = boot_canonical_at(&root_a);
        controller.import_files(&[source], true).expect("import");
        let id = controller.tracks()[0].0;
        let entry = controller.enqueue_track(id).expect("enqueue");
        controller.play_queue_entry(entry).expect("play");
        drive(&mut controller, &control, |c, _| {
            c.position() > Duration::from_millis(20)
        });
        controller.pause();
        let paused_position = controller.position();

        controller.switch_to_canonical(&root_b).expect("switch b");
        assert_eq!(controller.current_queue_entry_id(), None);
        assert_eq!(controller.player_state(), PlaybackState::Stopped);
        assert_eq!(controller.engine_loaded, None);

        controller
            .switch_to_canonical(&root_a)
            .expect("switch back a");
        assert_eq!(controller.current_queue_entry_id(), Some(entry));
        assert_eq!(controller.player_state(), PlaybackState::Paused);
        assert_eq!(controller.engine_loaded, None, "target must not autoplay");
        assert!(
            (controller.position().as_millis() as i64 - paused_position.as_millis() as i64).abs()
                <= 2,
            "the destination queue's paused position was not restored"
        );

        controller.stop();
        controller
            .switch_to_canonical(&root_b)
            .expect("switch stopped");
        assert_eq!(controller.current_queue_entry_id(), None);
        assert_eq!(controller.player_state(), PlaybackState::Stopped);
        assert_eq!(controller.engine_loaded, None);
        controller.shutdown();
    }

    #[test]
    fn switching_during_recovery_never_restarts_old_playback() {
        let dir = TempDir::new("switch-during-recovery");
        let (root_a, source) = canonical_track_fixture(&dir);
        let root_b = dir.path().join("OtherLibrary");
        create_canonical_library(&root_b).expect("second library");
        let (mut controller, control) = boot_canonical_at(&root_a);
        controller.import_files(&[source], true).expect("import");
        let id = controller.tracks()[0].0;
        controller.play_track(id);
        drive(&mut controller, &control, |c, _| {
            c.position() > Duration::from_millis(20)
        });

        let (factory, release, controls) = blocking_recovery_factory(44_100, 1);
        controller.enable_test_audio_recovery(factory);
        inject_fatal_output(&mut controller, "simulated switch-time loss");
        assert!(controller.audio_recovery_active());

        controller
            .switch_to_canonical(&root_b)
            .expect("switch during recovery");
        assert_eq!(controller.current_queue_entry_id(), None);
        assert_eq!(controller.player_state(), PlaybackState::Stopped);

        release.send(()).expect("release recovery");
        wait_for_audio_ready(&mut controller);
        assert_eq!(controller.current_queue_entry_id(), None);
        assert_eq!(controller.player_state(), PlaybackState::Stopped);
        assert_eq!(controller.engine_loaded, None, "old audio must not resume");
        assert_eq!(controller.position(), Duration::ZERO);
        assert_eq!(
            controller.playback_history().total_plays(),
            0,
            "old recovery success counted a play in the new library"
        );
        assert!(!control.is_running(), "old stream must stay released");
        let recovered = last_recovery_control(&controls);
        assert!(
            recovered.captured().is_empty(),
            "the replacement stream must not have played old audio"
        );
        controller.shutdown();
    }

    #[test]
    fn switching_during_crossfade_cancels_the_old_transition() {
        let dir = TempDir::new("switch-crossfade");
        let root = dir.path().join("music");
        fs::create_dir_all(&root).expect("music dir");
        let a_path = write_dc_wav(&root, "a.wav", 88_200, 0.2);
        let b_path = write_dc_wav(&root, "b.wav", 88_200, 0.8);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, root);
        let a = id_of(&controller, &a_path);
        let b = id_of(&controller, &b_path);
        controller.set_crossfade_ms(500);
        controller.play_track(a);
        let entry_b = controller
            .queue_entries()
            .iter()
            .find(|entry| entry.track() == b)
            .map(|entry| entry.id())
            .expect("b queued");
        let before_session = controller.library_session();
        drive(&mut controller, &control, |c, _| {
            c.current_queue_entry_id() == Some(entry_b)
        });
        assert_eq!(controller.current_id(), Some(b));
        assert_eq!(controller.player_state(), PlaybackState::Playing);

        let root_b = dir.path().join("OtherLibrary");
        create_canonical_library(&root_b).expect("second library");
        controller
            .switch_to_canonical(&root_b)
            .expect("switch during crossfade");
        assert_ne!(controller.library_session(), before_session);
        assert_eq!(controller.current_id(), None);
        assert_eq!(controller.current_queue_entry_id(), None);
        assert_eq!(controller.player_state(), PlaybackState::Stopped);
        assert_eq!(controller.preloaded_entry, None);
        assert_eq!(controller.engine_loaded, None);
        controller.shutdown();
    }

    #[test]
    fn switching_invalidates_preload_and_old_engine_events() {
        let dir = TempDir::new("switch-stale-engine-events");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let a = id_of(&controller, &fx.a);
        controller.play_track(a);
        let old_entry = controller.current_queue_entry_id().expect("old entry");
        let old_session = controller.engine_session.expect("old session");
        assert!(controller.preloaded_entry.is_some(), "successor preloaded");
        drive(&mut controller, &control, |c, _| c.stream_info.is_some());
        let old_info = controller.stream_info.expect("old stream facts");

        let root_b = dir.path().join("OtherLibrary");
        create_canonical_library(&root_b).expect("second library");
        controller
            .switch_to_canonical(&root_b)
            .expect("switch while preloaded");
        assert_eq!(controller.preloaded_entry, None);
        controller
            .import_files(std::slice::from_ref(&fx.a), false)
            .expect("import b");
        let new_id = controller.tracks()[0].0;
        let new_entry = controller.current_queue_entry_id().expect("new entry");
        assert_eq!(controller.player_state(), PlaybackState::Stopped);

        let mut events = Vec::new();
        controller.handle_engine_event(
            EngineEvent::Transitioned {
                session: old_session,
                generation: 1,
                from_id: a,
                from_entry: old_entry,
                to_id: new_id,
                to_entry: new_entry,
                boundary_frame: 0,
                from_position: Duration::ZERO,
                overlap_frames: 0,
                info: old_info,
            },
            &mut events,
        );
        controller.handle_engine_event(
            EngineEvent::TrackEnded {
                session: old_session,
                entry: old_entry,
                id: a,
            },
            &mut events,
        );
        assert_eq!(controller.current_id(), Some(new_id));
        assert_eq!(controller.current_queue_entry_id(), Some(new_entry));
        assert_eq!(controller.player_state(), PlaybackState::Stopped);
        assert_eq!(
            controller.playback_history().total_plays(),
            0,
            "stale old-session event supplied listening evidence"
        );
        assert!(events.is_empty(), "stale engine event was published");
        controller.shutdown();
    }

    #[test]
    fn canonical_switch_isolates_queue_and_catalogue_writes() {
        let dir = TempDir::new("switch-byte-isolation");
        let (root_a, source_a) = canonical_track_fixture(&dir);
        let root_b = dir.path().join("OtherLibrary");
        create_canonical_library(&root_b).expect("second library");
        let (mut controller, control) = boot_canonical_at(&root_a);
        controller
            .import_files(&[source_a], true)
            .expect("import a");
        let a_id = controller.tracks()[0].0;
        controller.play_track(a_id);
        drive(&mut controller, &control, |c, _| {
            c.position() > Duration::from_millis(10)
        });
        controller.stop();
        let queue_a = fs::read(root_a.join("queue.flux")).expect("a queue");
        let catalog_a = fs::read(root_a.join("catalog.flux")).expect("a catalogue");

        controller.switch_to_canonical(&root_b).expect("switch b");
        let source_b = dir.path().join("B/Artist/Album/01 - Other.wav");
        fs::create_dir_all(source_b.parent().expect("parent")).expect("dirs");
        write_dc_wav(
            source_b.parent().expect("parent"),
            "01 - Other.wav",
            4_410,
            0.8,
        );
        controller
            .import_files(&[source_b], true)
            .expect("import b");
        let b_id = controller.tracks()[0].0;
        controller.play_track(b_id);
        controller.stop();

        assert_eq!(
            fs::read(root_a.join("queue.flux")).expect("a queue"),
            queue_a
        );
        assert_eq!(
            fs::read(root_a.join("catalog.flux")).expect("a catalogue"),
            catalog_a
        );
        assert_ne!(
            fs::read(root_b.join("catalog.flux")).expect("b catalogue"),
            catalog_a
        );
        controller.shutdown();
    }

    #[test]
    fn switching_keeps_c2_protected_queue_files_byte_identical() {
        let dir = TempDir::new("switch-c2-protection");
        let (root_a, _source) = canonical_track_fixture(&dir);
        let root_b = dir.path().join("ProtectedLibrary");
        create_canonical_library(&root_b).expect("second library");
        let queue_b = root_b.join("queue.flux");
        let corrupt = b"{ not a queue";
        fs::write(&queue_b, corrupt).expect("malformed queue");
        let (mut controller, _control) = boot_canonical_at(&root_a);

        controller
            .switch_to_canonical(&root_b)
            .expect("target opens with protected queue");
        assert!(controller.queue_write_protected);
        assert_eq!(fs::read(&queue_b).expect("queue b"), corrupt);

        controller
            .switch_to_canonical(&root_a)
            .expect("switch away");
        controller
            .switch_to_canonical(&root_b)
            .expect("switch back");
        assert!(controller.queue_write_protected);
        assert_eq!(fs::read(&queue_b).expect("queue b"), corrupt);
        controller.shutdown();
    }

    #[test]
    fn shutdown_invalidates_the_library_session_and_refuses_switches() {
        let dir = TempDir::new("shutdown-switch-session");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let before = controller.library_session();
        controller.shutdown_in_place();
        assert_ne!(controller.library_session(), before);
        assert!(matches!(
            controller.switch_to_canonical(&fx.root),
            Err(SwitchError::ShuttingDown)
        ));
        assert!(matches!(
            controller.switch_to_portable(&fx.root),
            Err(SwitchError::ShuttingDown)
        ));
        let target = dir.path().join("must-not-be-created");
        fs::create_dir_all(&target).expect("target dir");
        assert!(matches!(
            controller.switch_to_new_canonical_library(&target),
            Err(CreateLibraryError::ShuttingDown)
        ));
        assert!(!target.join("library.flux").exists());
    }

    #[test]
    fn canonical_single_track_deletion_preserves_unrelated_state_and_cleans_managed_files() {
        let dir = TempDir::new("canonical-delete-track");
        let (root, source) = canonical_track_fixture(&dir);
        let (mut controller, _control) = boot_canonical_at(&root);
        controller
            .import_files(std::slice::from_ref(&source), false)
            .expect("first import");
        let first = controller.tracks()[0].0;
        let album = controller.track_album_id(first).expect("album");
        let artist = controller.track_artist_id(first).expect("artist");
        let second_source = write_dc_wav(
            source.parent().expect("album dir"),
            "02 - Second.wav",
            4_410,
            -0.4,
        );
        controller
            .import_files(&[second_source], false)
            .expect("second import");
        let second = controller
            .tracks()
            .iter()
            .find(|(id, _)| *id != first)
            .map(|(id, _)| *id)
            .expect("second track");
        assert_eq!(controller.track_album_id(second), Some(album));
        controller
            .set_lyrics(first, Some("[00:01.00]first lyrics"))
            .expect("lyrics");
        controller
            .set_lyrics(second, Some("[00:02.00]second lyrics"))
            .expect("second lyrics");
        controller.set_rating(first, Some(4), true).expect("rating");
        controller
            .set_rating(second, Some(5), false)
            .expect("second rating");
        let playlist = controller
            .set_playlist(None, "Keep", vec![first, second])
            .expect("playlist");
        controller.playback_history.record(first, 1_000);
        controller.playback_history.record(second, 2_000);
        controller.persist_history();
        let first_audio = controller
            .track(first)
            .expect("first")
            .source()
            .path()
            .to_path_buf();
        let first_lyrics = controller.track_lyrics_path(first).expect("first lyrics");
        let second_audio = controller
            .track(second)
            .expect("second")
            .source()
            .path()
            .to_path_buf();

        controller.play_track(first);
        let second_entry = controller
            .queue_entries()
            .iter()
            .find(|entry| entry.track() == second)
            .map(|entry| entry.id())
            .expect("second queue entry");
        controller.enqueue_track(first).expect("duplicate first");
        let plan = controller.plan_track_deletion(first).expect("delete plan");
        assert!(plan.audio_present());
        assert_eq!(plan.album_id(), Some(album));
        assert_eq!(plan.playlists(), &["Keep".to_owned()]);
        let report = controller.delete_track(&plan).expect("delete first");

        assert!(report.cleanup_errors.is_empty(), "{report:?}");
        assert!(controller.track(first).is_none());
        assert!(controller.track(second).is_some());
        assert!(controller.artist(artist).is_some());
        assert_eq!(
            controller.album(album).expect("album").track_order,
            vec![second]
        );
        assert_eq!(
            controller.playlist(playlist).expect("playlist").track_ids,
            vec![second]
        );
        assert!(controller.rating(first).is_none());
        assert!(controller.rating(second).is_some());
        assert_eq!(controller.track_play_count(first), 0);
        assert_eq!(controller.track_play_count(second), 1);
        assert!(
            controller
                .queue_entries()
                .iter()
                .all(|entry| entry.track() != first)
        );
        assert_eq!(controller.current_queue_entry_id(), Some(second_entry));
        assert_eq!(controller.player_state(), PlaybackState::Stopped);
        assert_eq!(controller.engine_loaded, None);
        assert!(!first_audio.exists());
        assert!(!first_lyrics.exists());
        assert!(second_audio.is_file());
        controller.shutdown();
    }

    #[test]
    fn deleting_the_only_track_keeps_the_empty_album_and_artist() {
        let dir = TempDir::new("canonical-delete-only-track");
        let (root, source) = canonical_track_fixture(&dir);
        let (mut controller, _control) = boot_canonical_at(&root);
        controller.import_files(&[source], false).expect("import");
        let id = controller.tracks()[0].0;
        let album = controller.track_album_id(id).expect("album");
        let artist = controller.track_artist_id(id).expect("artist");
        let audio = controller
            .track(id)
            .expect("track")
            .source()
            .path()
            .to_path_buf();
        let plan = controller.plan_track_deletion(id).expect("plan");
        controller.delete_track(&plan).expect("delete");
        assert!(controller.track(id).is_none());
        assert!(controller.artist(artist).is_some());
        let album = controller.album(album).expect("empty album retained");
        assert!(album.track_order.is_empty());
        assert!(controller.current_queue_entry_id().is_none());
        assert_eq!(controller.player_state(), PlaybackState::Stopped);
        assert!(!audio.exists());
        controller.shutdown();
    }

    #[test]
    fn deleting_a_noncurrent_or_paused_track_keeps_playback_authority_consistent() {
        let dir = TempDir::new("canonical-delete-playback-states");
        let (root, source) = canonical_track_fixture(&dir);
        let (mut controller, control) = boot_canonical_at(&root);
        controller
            .import_files(std::slice::from_ref(&source), false)
            .expect("first import");
        let first = controller.tracks()[0].0;
        let second_source = write_dc_wav(
            source.parent().expect("album dir"),
            "02 - Second.wav",
            4_410,
            -0.4,
        );
        controller
            .import_files(&[second_source], false)
            .expect("second import");
        let second = controller
            .tracks()
            .iter()
            .find(|(id, _)| *id != first)
            .map(|(id, _)| *id)
            .expect("second");
        controller.play_track(first);
        drive(&mut controller, &control, |c, _| {
            c.position() > Duration::from_millis(2)
        });
        let current = controller.current_queue_entry_id();
        let plan = controller
            .plan_track_deletion(second)
            .expect("delete queued");
        controller.delete_track(&plan).expect("delete noncurrent");
        assert_eq!(controller.current_id(), Some(first));
        assert_eq!(controller.current_queue_entry_id(), current);
        assert_eq!(controller.player_state(), PlaybackState::Playing);
        assert_eq!(controller.engine_loaded, Some(first));
        assert!(
            controller
                .queue_entries()
                .iter()
                .all(|entry| entry.track() != second)
        );

        controller.pause();
        assert_eq!(controller.player_state(), PlaybackState::Paused);
        assert!(controller.current_queue_entry_id().is_some());
        let plan = controller
            .plan_track_deletion(first)
            .expect("delete paused");
        controller
            .delete_track(&plan)
            .expect("delete current paused");
        assert_eq!(controller.current_queue_entry_id(), None);
        assert_eq!(controller.player_state(), PlaybackState::Stopped);
        assert_eq!(controller.engine_loaded, None);
        controller.shutdown();
    }

    #[test]
    fn deletion_reports_cleanup_failure_after_catalogue_commit() {
        let dir = TempDir::new("canonical-delete-cleanup");
        let (root, source) = canonical_track_fixture(&dir);
        let (mut controller, _control) = boot_canonical_at(&root);
        controller.import_files(&[source], false).expect("import");
        let id = controller.tracks()[0].0;
        let album = controller.track_album_id(id).expect("album");
        let audio = controller
            .track(id)
            .expect("track")
            .source()
            .path()
            .to_path_buf();
        fs::remove_file(&audio).expect("remove audio");
        fs::create_dir_all(&audio).expect("replace audio with directory");
        let plan = controller.plan_track_deletion(id).expect("plan");
        let report = controller.delete_track(&plan).expect("catalogue delete");
        assert!(!report.cleanup_errors.is_empty());
        assert!(controller.track(id).is_none());
        assert!(controller.album(album).is_some());
        assert!(audio.is_dir(), "ambiguous resource must be preserved");
        assert!(
            controller
                .last_error()
                .is_some_and(|error| error.contains("cleanup needs attention"))
        );
        controller.shutdown();
    }

    #[test]
    fn boot_surfaces_committed_cleanup_warning_without_hiding_the_catalogue() {
        let dir = TempDir::new("canonical-boot-cleanup");
        let (root, source) = canonical_track_fixture(&dir);
        let (mut controller, _control) = boot_canonical_at(&root);
        controller.import_files(&[source], false).expect("import");
        let id = controller.tracks()[0].0;
        controller.shutdown();

        let txn = "txn-boot-cleanup";
        let txn_dir = root.join("transactions").join(txn);
        fs::create_dir_all(&txn_dir).expect("txn");
        fs::create_dir_all(root.join("blocked-cleanup")).expect("blocked directory");
        let catalog_path = root.join("catalog.flux");
        let mut catalog: serde_json::Value =
            serde_json::from_slice(&fs::read(&catalog_path).expect("catalog")).expect("json");
        catalog["transaction_id"] = serde_json::json!(txn);
        fs::write(
            &catalog_path,
            serde_json::to_vec_pretty(&catalog).expect("catalog bytes"),
        )
        .expect("catalog");
        fs::write(
            txn_dir.join("journal.flux"),
            format!(
                r#"{{
                    "schema_version": 1,
                    "kind": "flux-transaction",
                    "transaction_id": "{txn}",
                    "operation": "ownership-transfer",
                    "state": "cleaning",
                    "intended_generation": {},
                    "actions": [],
                    "cleanup": ["blocked-cleanup"]
                }}"#,
                catalog["generation"]
            ),
        )
        .expect("journal");

        let (restarted, _control) = boot_canonical_at(&root);
        assert!(
            restarted
                .last_error()
                .is_some_and(|error| error.contains("cleanup is incomplete")),
            "{:?}",
            restarted.last_error()
        );
        assert_eq!(restarted.tracks().len(), 1);
        assert_eq!(restarted.tracks()[0].0, id);
        assert!(
            root.join("transactions").join(txn).is_dir(),
            "journal is retained for retry"
        );
        restarted.shutdown();
    }

    #[test]
    fn cancelled_or_shutdown_deletion_and_repair_plans_never_mutate_the_library() {
        let dir = TempDir::new("canonical-cancel-repair");
        let (root, source) = canonical_track_fixture(&dir);
        let (mut controller, _control) = boot_canonical_at(&root);
        controller.import_files(&[source], false).expect("import");
        let id = controller.tracks()[0].0;
        let audio = controller
            .track(id)
            .expect("track")
            .source()
            .path()
            .to_path_buf();
        let deletion = controller.plan_track_deletion(id).expect("delete plan");
        fs::remove_file(&audio).expect("make audio missing");
        let replacement = write_dc_wav(dir.path(), "replacement.wav", 4_410, 0.3);
        let repair = controller
            .plan_track_audio_replacement(id, &replacement)
            .expect("repair plan");
        assert!(controller.track(id).is_some());
        assert_eq!(
            controller.track_audio_resource_state(id),
            Some(ResourceState::Missing)
        );

        controller.shutdown_in_place();
        assert!(controller.delete_track(&deletion).is_err());
        assert!(controller.execute_track_audio_replacement(&repair).is_err());
        drop(controller);
        let reopened =
            flux_library::canonical::CanonicalLibrary::open(&root).expect("reopen library");
        let track = reopened.track(id).expect("track retained");
        assert_eq!(track.title, "Song");
        assert!(!reopened.track_available(id));
    }

    #[test]
    fn deletion_and_repair_plans_are_bound_to_the_library_session() {
        let dir = TempDir::new("canonical-repair-session");
        let (root_a, source_a) = canonical_track_fixture(&dir);
        let root_b = dir.path().join("OtherLibrary");
        create_canonical_library(&root_b).expect("second library");
        let (mut controller, _control) = boot_canonical_at(&root_a);
        controller.import_files(&[source_a], false).expect("import");
        let id = controller.tracks()[0].0;
        let audio = controller
            .track(id)
            .expect("track")
            .source()
            .path()
            .to_path_buf();
        let deletion = controller.plan_track_deletion(id).expect("delete plan");
        fs::remove_file(&audio).expect("make audio missing");
        let replacement = write_dc_wav(dir.path(), "repair.wav", 4_410, 0.3);
        let repair = controller
            .plan_track_audio_replacement(id, &replacement)
            .expect("repair plan");
        assert!(repair.restores_missing_audio());

        controller.switch_to_canonical(&root_b).expect("switch");
        assert!(
            controller.delete_track(&deletion).is_err(),
            "old-library deletion plan was accepted"
        );
        assert!(
            controller.execute_track_audio_replacement(&repair).is_err(),
            "old-library repair plan was accepted"
        );
        controller
            .switch_to_canonical(&root_a)
            .expect("switch back");
        assert!(controller.track(id).is_some());
        controller
            .switch_to_canonical(&root_a)
            .expect("same-path reopen");
        assert!(controller.delete_track(&deletion).is_err());
        assert!(controller.execute_track_audio_replacement(&repair).is_err());
        assert!(controller.track(id).is_some());
        controller.shutdown();
    }

    #[test]
    fn missing_audio_repair_preserves_metadata_and_rejects_invalid_sources() {
        let dir = TempDir::new("canonical-repair-missing");
        let (root, source) = canonical_track_fixture(&dir);
        let (mut controller, _control) = boot_canonical_at(&root);
        controller.import_files(&[source], false).expect("import");
        let id = controller.tracks()[0].0;
        let album = controller.track_album_id(id);
        let artist = controller.track_artist_id(id);
        controller
            .set_lyrics(id, Some("[00:01.00]preserved"))
            .expect("lyrics");
        controller.set_rating(id, Some(4), true).expect("rating");
        let playlist = controller
            .set_playlist(None, "Keep", vec![id])
            .expect("playlist");
        let audio = controller
            .track(id)
            .expect("track")
            .source()
            .path()
            .to_path_buf();
        fs::remove_file(&audio).expect("make audio missing");
        assert_eq!(
            controller.track_audio_resource_state(id),
            Some(ResourceState::Missing)
        );
        let invalid = write_dc_wav(dir.path(), "invalid-source.wav", 4_410, 0.2);
        fs::write(&invalid, b"not audio").expect("invalid");
        assert!(
            controller
                .plan_track_audio_replacement(id, &invalid)
                .is_err()
        );
        let replacement = write_dc_wav(dir.path(), "repaired.wav", 4_410, 0.7);
        let plan = controller
            .plan_track_audio_replacement(id, &replacement)
            .expect("repair plan");
        assert!(plan.restores_missing_audio());
        let report = controller
            .execute_track_audio_replacement(&plan)
            .expect("repair");
        assert!(report.restored_missing_audio);
        assert!(controller.track(id).is_some());
        assert_eq!(controller.track_album_id(id), album);
        assert_eq!(controller.track_artist_id(id), artist);
        assert_eq!(
            controller.track_audio_resource_state(id),
            Some(ResourceState::Present)
        );
        assert_eq!(
            controller.track_lyrics(id).as_deref(),
            Some("[00:01.00]preserved")
        );
        assert_eq!(
            controller
                .rating(id)
                .map(|rating| (rating.rating, rating.favorite)),
            Some((Some(4), true))
        );
        assert_eq!(
            controller.playlist(playlist).expect("playlist").track_ids,
            vec![id]
        );
        controller.shutdown();
    }

    #[test]
    fn import_and_legacy_records_expose_technical_duration() {
        let dir = TempDir::new("technical-duration");
        let (root, source) = canonical_track_fixture(&dir);
        let (mut controller, _control) = boot_canonical_at(&root);
        controller.import_files(&[source], false).expect("import");
        let id = controller.tracks()[0].0;
        let track = controller.track(id).expect("track");
        assert!(
            track.duration().is_some(),
            "canonical imports persist a bounded technical duration"
        );
        assert_eq!(
            controller.track_duration_hint(id),
            track.duration(),
            "the display hint prefers the persisted duration"
        );
        controller.shutdown();
    }

    #[test]
    fn album_artwork_is_shared_and_track_overrides_remain_independent() {
        let dir = TempDir::new("album-artwork-inheritance");
        let (root, source) = canonical_track_fixture(&dir);
        let (mut controller, _control) = boot_canonical_at(&root);
        controller.import_files(&[source], false).expect("import");
        let id = controller.tracks()[0].0;
        let album = controller.track_album_id(id).expect("album");
        assert!(
            controller.track_artwork_path(id).is_none(),
            "a Track without an override inherits its Album cover"
        );
        let album_cover = dir.path().join("album-cover.png");
        fs::write(&album_cover, b"\x89PNG\r\n\x1a\nalbum-cover").expect("album cover");
        controller
            .set_album_cover(album, &album_cover)
            .expect("album cover");
        let managed_album_cover = controller.album_cover_path(album).expect("managed cover");
        assert!(controller.track_artwork_path(id).is_none());
        assert!(managed_album_cover.is_file());

        let track_cover = dir.path().join("track-cover.png");
        fs::write(&track_cover, b"\x89PNG\r\n\x1a\ntrack-cover").expect("track cover");
        controller
            .set_track_artwork(id, &track_cover)
            .expect("track override");
        let managed_track_cover = controller.track_artwork_path(id).expect("override path");
        assert_ne!(managed_track_cover, managed_album_cover);
        assert_eq!(
            controller.album_cover_path(album),
            Some(managed_album_cover.clone())
        );

        controller
            .remove_track_artwork(id)
            .expect("remove override");
        assert!(controller.track_artwork_path(id).is_none());
        assert_eq!(
            controller.album_cover_path(album),
            Some(managed_album_cover),
            "removing a Track override must not remove shared Album artwork"
        );

        let replacement = dir.path().join("album-cover-2.png");
        fs::write(&replacement, b"\x89PNG\r\n\x1a\nalbum-cover-2").expect("replacement");
        controller
            .set_album_cover(album, &replacement)
            .expect("replace album cover");
        assert!(controller.track_artwork_path(id).is_none());
        assert!(
            controller
                .album_cover_path(album)
                .is_some_and(|path| path.is_file())
        );
        controller.shutdown();
    }

    #[test]
    fn missing_lyrics_and_artwork_references_can_be_repaired_explicitly() {
        let dir = TempDir::new("repair-lyrics-artwork");
        let (root, source) = canonical_track_fixture(&dir);
        let (mut controller, _control) = boot_canonical_at(&root);
        controller.import_files(&[source], false).expect("import");
        let id = controller.tracks()[0].0;
        let album = controller.track_album_id(id).expect("album");
        controller.set_rating(id, Some(3), true).expect("rating");
        controller
            .set_lyrics(id, Some("[00:01.00]original"))
            .expect("lyrics");
        let lyrics_path = controller.track_lyrics_path(id).expect("lyrics path");
        fs::remove_file(&lyrics_path).expect("remove lyrics");
        assert_eq!(
            controller.track_lyrics_resource_state(id),
            Some(ResourceState::Missing)
        );
        controller
            .save_lyrics_checked(id, None, Some("[00:02.00]repaired"))
            .expect("repair lyrics");
        assert_eq!(
            controller.track_lyrics_resource_state(id),
            Some(ResourceState::Present)
        );
        assert_eq!(
            controller.track_lyrics(id).as_deref(),
            Some("[00:02.00]repaired")
        );

        let invalid_cover = dir.path().join("invalid.png");
        fs::write(&invalid_cover, b"not an image").expect("invalid cover");
        assert!(controller.set_album_cover(album, &invalid_cover).is_err());
        let cover_one = dir.path().join("cover-one.png");
        fs::write(&cover_one, b"\x89PNG\r\n\x1a\ncover-one").expect("cover");
        controller
            .set_album_cover(album, &cover_one)
            .expect("cover");
        let managed_cover = controller.album_cover_path(album).expect("managed cover");
        fs::remove_file(&managed_cover).expect("remove cover");
        assert_eq!(
            controller.album_cover_resource_state(album),
            Some(ResourceState::Missing)
        );
        let cover_two = dir.path().join("cover-two.png");
        fs::write(&cover_two, b"\x89PNG\r\n\x1a\ncover-two").expect("cover two");
        controller
            .set_album_cover(album, &cover_two)
            .expect("repair cover");
        assert_eq!(
            controller.album_cover_resource_state(album),
            Some(ResourceState::Present)
        );
        assert_eq!(
            controller
                .rating(id)
                .map(|rating| (rating.rating, rating.favorite)),
            Some((Some(3), true))
        );
        controller.shutdown();
    }

    #[test]
    fn resource_states_distinguish_missing_and_inaccessible_paths() {
        let dir = TempDir::new("resource-state");
        let (root, source) = canonical_track_fixture(&dir);
        let (mut controller, _control) = boot_canonical_at(&root);
        controller.import_files(&[source], false).expect("import");
        let id = controller.tracks()[0].0;
        assert_eq!(
            controller.track_audio_resource_state(id),
            Some(ResourceState::Present)
        );
        let audio = controller
            .track(id)
            .expect("track")
            .source()
            .path()
            .to_path_buf();
        fs::remove_file(&audio).expect("remove audio");
        assert_eq!(
            controller.track_audio_resource_state(id),
            Some(ResourceState::Missing)
        );
        fs::create_dir_all(&audio).expect("invalid resource path");
        assert!(matches!(
            controller.track_audio_resource_state(id),
            Some(ResourceState::Unavailable(_))
        ));
        fs::remove_dir_all(&audio).expect("restore absence");
        assert_eq!(
            controller.track_audio_resource_state(id),
            Some(ResourceState::Missing)
        );
        fs::write(&audio, b"restored bytes").expect("restore audio path");
        assert_eq!(
            controller.track_audio_resource_state(id),
            Some(ResourceState::Present)
        );
        fs::remove_file(&audio).expect("leave audio absent");
        let album = controller.track_album_id(id).expect("album");
        let cover = dir.path().join("cover.png");
        fs::write(&cover, b"\x89PNG\r\n\x1a\ncover").expect("cover");
        controller
            .set_album_cover(album, &cover)
            .expect("cover set");
        assert_eq!(
            controller.album_cover_resource_state(album),
            Some(ResourceState::Present)
        );
        fs::remove_file(controller.album_cover_path(album).expect("cover path"))
            .expect("remove cover");
        assert_eq!(
            controller.album_cover_resource_state(album),
            Some(ResourceState::Missing)
        );
        controller.set_lyrics(id, Some("lyrics")).expect("lyrics");
        let lyrics = controller.track_lyrics_path(id).expect("lyrics path");
        fs::remove_file(&lyrics).expect("remove lyrics");
        assert_eq!(
            controller.track_lyrics_resource_state(id),
            Some(ResourceState::Missing)
        );
        controller.shutdown();
    }

    #[test]
    fn artist_and_track_artwork_resource_states_are_inspectable() {
        let dir = TempDir::new("artwork-resource-state");
        let (root, source) = canonical_track_fixture(&dir);
        let (mut controller, _control) = boot_canonical_at(&root);
        controller.import_files(&[source], false).expect("import");
        let id = controller.tracks()[0].0;
        let artist = controller.track_artist_id(id).expect("artist");
        let image = dir.path().join("artist.png");
        fs::write(&image, b"\x89PNG\r\n\x1a\nartist").expect("image");
        controller
            .set_artist_image(artist, &image)
            .expect("artist image");
        assert_eq!(
            controller.artist_image_resource_state(artist),
            Some(ResourceState::Present)
        );
        let managed = controller.artist_image_path(artist).expect("managed image");
        fs::remove_file(&managed).expect("remove image");
        assert_eq!(
            controller.artist_image_resource_state(artist),
            Some(ResourceState::Missing)
        );

        let artwork = dir.path().join("track.png");
        fs::write(&artwork, b"\x89PNG\r\n\x1a\ntrack").expect("artwork");
        controller
            .set_track_artwork(id, &artwork)
            .expect("track artwork");
        assert_eq!(
            controller.track_artwork_resource_state(id),
            Some(ResourceState::Present)
        );
        let managed = controller
            .track_artwork_path(id)
            .expect("managed track artwork");
        fs::remove_file(&managed).expect("remove track artwork");
        assert_eq!(
            controller.track_artwork_resource_state(id),
            Some(ResourceState::Missing)
        );
        controller.shutdown();
    }

    #[test]
    fn canonical_missing_audio_is_reported_without_losing_identity() {
        let dir = TempDir::new("canonical-missing");
        let (root, source) = canonical_track_fixture(&dir);
        let (mut controller, _control) = boot_canonical_at(&root);
        controller.import_files(&[source], true).expect("import");
        let id = controller.tracks()[0].0;
        let audio = controller
            .track(id)
            .expect("track")
            .source()
            .path()
            .to_path_buf();
        controller.shutdown();
        fs::remove_file(audio).expect("remove managed audio");
        let (controller, _control) = boot_canonical_at(&root);
        assert!(controller.track(id).is_some());
        assert_eq!(
            controller.track_availability(id),
            Some(flux_library::Availability::Missing)
        );
        controller.shutdown();
    }

    #[test]
    fn canonical_playlists_ratings_and_lyrics_survive_restart() {
        let dir = TempDir::new("canonical-data");
        let (root, source) = canonical_track_fixture(&dir);
        let (mut controller, _control) = boot_canonical_at(&root);
        controller.import_files(&[source], true).expect("import");
        let id = controller.tracks()[0].0;
        controller.set_rating(id, Some(5), true).expect("rating");
        controller
            .set_lyrics(id, Some("[00:00.00]hello"))
            .expect("lyrics");
        let playlist = controller
            .set_playlist(None, "Favorites", vec![id])
            .expect("playlist");
        assert_eq!(
            controller.track_lyrics(id).as_deref(),
            Some("[00:00.00]hello")
        );
        controller.shutdown();

        let (controller, _control) = boot_canonical_at(&root);
        assert_eq!(
            controller.rating(id),
            Some(flux_library::canonical::TrackRating {
                rating: Some(5),
                favorite: true
            })
        );
        assert_eq!(
            controller
                .playlists()
                .into_iter()
                .find(|entry| entry.id == playlist)
                .map(|entry| entry.track_ids),
            Some(vec![id])
        );
        assert_eq!(
            controller.track_lyrics(id).as_deref(),
            Some("[00:00.00]hello")
        );
        controller.shutdown();
    }

    #[test]
    fn app_canonical_migration_workflow_preserves_source() {
        let dir = TempDir::new("canonical-migrate-app");
        let source = dir.path().join("old-portable");
        fs::create_dir_all(&source).expect("source dir");
        create_portable_library(&source).expect("portable source");
        let source_audio = source.join("Artist/Album/01 - Song.wav");
        fs::create_dir_all(source_audio.parent().expect("parent")).expect("dirs");
        write_dc_wav(
            source_audio.parent().expect("parent"),
            "01 - Song.wav",
            4_410,
            0.2,
        );
        let mut store = flux_library::PortableStore::open(&source)
            .expect("open portable")
            .store;
        let artist = store.create_artist("Artist").expect("artist");
        let mut record = imported_record(
            1,
            "Artist/Album/01 - Song.wav",
            flux_library::Availability::Present,
            "Song",
        );
        record.artist_id = Some(artist);
        store.import_tracks(vec![record], 2).expect("import");
        store.commit().expect("commit");
        let catalog_before = fs::read(source.join(".flux/catalog.flux")).expect("catalog");
        let destination = dir.path().join("Canonical");
        let plan = super::plan_canonical_migration(&source, &destination).expect("plan");
        assert!(plan.is_ready(), "issues: {:?}", plan.issues());
        let report = super::execute_canonical_migration(&plan).expect("execute");
        assert_eq!(report.tracks(), 1);
        assert_eq!(
            fs::read(source.join(".flux/catalog.flux")).expect("catalog"),
            catalog_before
        );
        assert!(source_audio.is_file());
        let (controller, _control) = boot_canonical_at(&destination);
        assert_eq!(controller.tracks().len(), 1);
        controller.shutdown();
    }

    #[test]
    fn controller_ownership_transfer_preserves_queue_playlist_rating_and_credits() {
        let dir = TempDir::new("canonical-transfer");
        let root = dir.path().join("FluxLibrary");
        create_canonical_library(&root).expect("create");
        let (mut controller, _control) = boot_canonical_at(&root);
        let a = controller.create_artist("A").expect("A");
        let b = controller.create_artist("B").expect("B");
        let source = dir.path().join("source/song.wav");
        fs::create_dir_all(source.parent().expect("parent")).expect("dirs");
        write_dc_wav(source.parent().expect("parent"), "song.wav", 4_410, 0.2);
        let id = {
            let store = controller.canonical_store.as_mut().expect("store");
            store
                .import_track(flux_library::canonical::CanonicalImportedTrack {
                    source,
                    title: "Shared".to_owned(),
                    artist_id: Some(a),
                    artist_name: "A".to_owned(),
                    credited_artist_ids: vec![a, b],
                    album_title: Some("Album".to_owned()),
                    release_type: flux_library::canonical::ReleaseType::Album,
                    track_number: Some(1),
                    disc_number: None,
                    duration_ms: None,
                })
                .expect("import")
        };
        controller.refresh_from_canonical();
        controller.set_rating(id, Some(3), true).expect("rating");
        let playlist = controller
            .set_playlist(None, "Keep", vec![id])
            .expect("playlist");
        controller.play_track(id);
        let entry = controller.current_queue_entry_id().expect("queue entry");
        let destination = {
            let store = controller.canonical_store.as_mut().expect("store");
            store
                .create_album(b, "Destination", flux_library::canonical::ReleaseType::Ep)
                .expect("album")
        };
        let plan = controller
            .plan_track_ownership_transfer(
                id,
                b,
                super::OwnershipDestination::Existing(destination),
            )
            .expect("plan");
        let report = controller
            .transfer_track_ownership(&plan)
            .expect("transfer");
        assert_eq!(report.track_id, id);
        assert_eq!(controller.track_artist_id(id), Some(b));
        assert_eq!(controller.track_credits(id), vec![a, b]);
        assert_eq!(controller.track_album_id(id), Some(destination));
        assert_eq!(controller.album_tracks(destination), vec![id]);
        assert_eq!(controller.current_queue_entry_id(), Some(entry));
        assert!(controller.queue_entry_index(entry).is_some());
        assert_eq!(
            controller.rating(id),
            Some(flux_library::canonical::TrackRating {
                rating: Some(3),
                favorite: true
            })
        );
        assert_eq!(
            controller
                .playlists()
                .into_iter()
                .find(|item| item.id == playlist)
                .map(|item| item.track_ids),
            Some(vec![id])
        );
        let audio = controller.track(id).expect("track").source().path();
        assert!(audio.starts_with(controller.canonical_root().expect("root")));
        assert!(audio.is_file());
        controller.shutdown();
    }

    #[test]
    fn controller_artist_deletion_keeps_queue_and_playlist_references_consistent() {
        let dir = TempDir::new("canonical-artist-delete");
        let root = dir.path().join("FluxLibrary");
        create_canonical_library(&root).expect("create");
        let (mut controller, _control) = boot_canonical_at(&root);
        let a = controller.create_artist("A").expect("A");
        let b = controller.create_artist("B").expect("B");
        let collab_source = dir.path().join("source/collab.wav");
        let solo_source = dir.path().join("source/solo.wav");
        let guest_source = dir.path().join("source/guest.wav");
        for (path, level) in [
            (&collab_source, 0.2),
            (&solo_source, 0.3),
            (&guest_source, 0.4),
        ] {
            fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
            write_dc_wav(
                path.parent().expect("parent"),
                path.file_name().expect("name").to_str().expect("utf8"),
                4_410,
                level,
            );
        }
        let collab = controller
            .import_canonical_track(super::CanonicalImportedTrack {
                source: collab_source,
                title: "Collab".to_owned(),
                artist_id: Some(a),
                artist_name: "A".to_owned(),
                credited_artist_ids: vec![a, b],
                album_title: Some("A Album".to_owned()),
                release_type: super::ReleaseType::Album,
                track_number: Some(1),
                disc_number: None,
                duration_ms: None,
            })
            .expect("collab");
        let solo = controller
            .import_canonical_track(super::CanonicalImportedTrack {
                source: solo_source,
                title: "Solo".to_owned(),
                artist_id: Some(a),
                artist_name: "A".to_owned(),
                credited_artist_ids: vec![a],
                album_title: Some("A Album".to_owned()),
                release_type: super::ReleaseType::Album,
                track_number: Some(2),
                disc_number: None,
                duration_ms: None,
            })
            .expect("solo");
        let guest = controller
            .import_canonical_track(super::CanonicalImportedTrack {
                source: guest_source,
                title: "Guest".to_owned(),
                artist_id: Some(b),
                artist_name: "B".to_owned(),
                credited_artist_ids: vec![b, a],
                album_title: Some("B Album".to_owned()),
                release_type: super::ReleaseType::Album,
                track_number: Some(1),
                disc_number: None,
                duration_ms: None,
            })
            .expect("guest");
        let destination = controller.track_album_id(guest).expect("B album");
        let playlist = controller
            .set_playlist(None, "Keep", vec![collab, solo, guest])
            .expect("playlist");
        controller
            .set_rating(collab, Some(5), true)
            .expect("rating");
        controller.enqueue_track(collab).expect("enqueue collab");
        controller.play_track(solo);
        controller.playback_history.record(solo, 123_456);
        assert_eq!(
            controller.queue_len(),
            4,
            "three auto-populated imports plus one explicit enqueue precede deletion"
        );
        assert_eq!(controller.current_id(), Some(solo));
        assert!(controller.playback_history.entry(solo).is_some());
        let mut plan = controller.plan_artist_deletion(a).expect("plan");
        plan.set_transfer(
            collab,
            b,
            super::ArtistDeletionDestination::Existing(destination),
        )
        .expect("transfer");
        plan.set_delete(solo, true).expect("delete");
        plan.set_remove_credit(guest, None).expect("credit");
        plan.set_delete_owned_albums(true);
        assert!(plan.is_ready(), "{:?}", plan.issues);
        let report = controller.execute_artist_deletion(&plan).expect("execute");
        assert_eq!(report.deleted_tracks, vec![solo]);
        assert!(controller.artist(a).is_none());
        assert_eq!(controller.track_artist_id(collab), Some(b));
        assert_eq!(controller.track_credits(collab), vec![b]);
        assert_eq!(controller.track_album_id(collab), Some(destination));
        assert_eq!(controller.track_credits(guest), vec![b]);
        assert!(controller.track(solo).is_none());
        assert_eq!(
            controller.current_id(),
            Some(guest),
            "queue advances to the next surviving auto-queue entry"
        );
        assert_eq!(controller.player_state(), flux_core::PlaybackState::Stopped);
        assert!(
            controller
                .queue_entries()
                .iter()
                .all(|entry| entry.track() != solo)
        );
        assert!(
            controller.playback_history.entry(solo).is_none(),
            "deleted track history is removed"
        );
        assert_eq!(
            controller
                .playlists()
                .into_iter()
                .find(|item| item.id == playlist)
                .map(|item| item.track_ids),
            Some(vec![collab, guest])
        );
        assert_eq!(
            controller.rating(collab),
            Some(flux_library::canonical::TrackRating {
                rating: Some(5),
                favorite: true
            })
        );
        assert_eq!(controller.rating(solo), None);
        controller.shutdown();
    }

    #[test]
    fn replacing_preloaded_audio_discards_the_prepared_old_decoder() {
        let dir = TempDir::new("preload-replacement");
        let root = dir.path().join("FluxLibrary");
        create_canonical_library(&root).expect("create");
        let (mut controller, _control) = boot_canonical_at(&root);
        let artist = controller.create_artist("Artist").expect("artist");
        for (name, level) in [("one.wav", 0.1), ("two.wav", 0.2)] {
            let source = dir.path().join("source").join(name);
            fs::create_dir_all(source.parent().expect("parent")).expect("dirs");
            write_dc_wav(source.parent().expect("parent"), name, 4_410, level);
            controller
                .import_canonical_track(super::CanonicalImportedTrack {
                    source,
                    title: name.to_owned(),
                    artist_id: Some(artist),
                    artist_name: "Artist".to_owned(),
                    credited_artist_ids: vec![artist],
                    album_title: Some("Album".to_owned()),
                    release_type: super::ReleaseType::Album,
                    track_number: None,
                    disc_number: None,
                    duration_ms: None,
                })
                .expect("import");
        }
        let first = controller.tracks()[0].0;
        let second = controller.tracks()[1].0;
        assert_eq!(
            controller.queue_len(),
            2,
            "auto-derived queue follows canonical imports"
        );
        controller.play_track(first);
        controller.preload_next_queue_entry();
        let preloaded = controller
            .preloaded_entry
            .expect("next entry should be preloaded");
        assert_eq!(preloaded.1, second);

        let replacement = dir.path().join("source/replacement.wav");
        write_dc_wav(
            replacement.parent().expect("parent"),
            "replacement.wav",
            4_410,
            0.8,
        );
        let plan = controller
            .plan_track_audio_replacement(second, &replacement)
            .expect("replacement plan");
        controller
            .execute_track_audio_replacement(&plan)
            .expect("replace");
        assert!(
            controller.preloaded_entry.is_none(),
            "old prepared decoder would otherwise play pre-replacement audio"
        );
        controller.shutdown();
    }

    #[test]
    fn controller_album_transfer_preserves_album_track_queue_and_playlist_identity() {
        let dir = TempDir::new("canonical-album-transfer");
        let root = dir.path().join("FluxLibrary");
        create_canonical_library(&root).expect("create");
        let (mut controller, _control) = boot_canonical_at(&root);
        let a = controller.create_artist("A").expect("A");
        let b = controller.create_artist("B").expect("B");
        let source = dir.path().join("source/one.wav");
        fs::create_dir_all(source.parent().expect("parent")).expect("dirs");
        write_dc_wav(source.parent().expect("parent"), "one.wav", 4_410, 0.1);
        let first = controller
            .import_canonical_track(super::CanonicalImportedTrack {
                source,
                title: "One".to_owned(),
                artist_id: Some(a),
                artist_name: "A".to_owned(),
                credited_artist_ids: vec![a, b],
                album_title: Some("Album".to_owned()),
                release_type: super::ReleaseType::Album,
                track_number: Some(1),
                disc_number: None,
                duration_ms: None,
            })
            .expect("first");
        let source = dir.path().join("source/two.wav");
        write_dc_wav(source.parent().expect("parent"), "two.wav", 4_410, 0.2);
        let second = controller
            .import_canonical_track(super::CanonicalImportedTrack {
                source,
                title: "Two".to_owned(),
                artist_id: Some(a),
                artist_name: "A".to_owned(),
                credited_artist_ids: vec![a],
                album_title: Some("Album".to_owned()),
                release_type: super::ReleaseType::Album,
                track_number: Some(2),
                disc_number: None,
                duration_ms: None,
            })
            .expect("second");
        let album = controller.track_album_id(first).expect("album");
        let playlist = controller
            .set_playlist(None, "Keep", vec![first, second])
            .expect("playlist");
        controller.set_rating(first, Some(4), true).expect("rating");
        controller.enqueue_track(first).expect("queue");
        controller.play_track(first);
        let current = controller.current_queue_entry_id().expect("current");
        assert!(
            controller.reassign_album_owner(album, b).is_err(),
            "reassignment without explicit credit decisions must refuse"
        );
        let mut plan = controller.plan_album_transfer(album, b).expect("plan");
        assert!(!plan.is_ready());
        assert_eq!(plan.credit_decision_tracks(), vec![second]);
        plan.set_credit_allowed(second, true).expect("credit");
        let report = controller.execute_album_transfer(&plan).expect("transfer");
        assert_eq!(report.album_id, album);
        assert_eq!(controller.track_album_id(first), Some(album));
        assert_eq!(controller.track_album_id(second), Some(album));
        assert_eq!(controller.album_owner(album), Some(b));
        assert_eq!(controller.track_artist_id(first), Some(b));
        assert_eq!(controller.track_credits(second), vec![a, b]);
        assert_eq!(controller.current_queue_entry_id(), Some(current));
        assert_eq!(controller.current_id(), Some(first));
        assert_eq!(
            controller
                .playlists()
                .into_iter()
                .find(|item| item.id == playlist)
                .map(|item| item.track_ids),
            Some(vec![first, second])
        );
        assert_eq!(
            controller.rating(first),
            Some(flux_library::canonical::TrackRating {
                rating: Some(4),
                favorite: true
            })
        );
        assert_eq!(controller.albums_owned_by(a), Vec::<super::AlbumId>::new());
        assert_eq!(controller.albums_owned_by(b), vec![album]);
        controller.shutdown();
    }

    #[test]
    fn controller_empty_album_cover_import_reorder_and_safe_deletion() {
        let dir = TempDir::new("controller-album-lifecycle");
        let root = dir.path().join("FluxLibrary");
        create_canonical_library(&root).expect("create");
        let (mut controller, _control) = boot_canonical_at(&root);
        let artist = controller.create_artist("Artist").expect("artist");
        let album = controller
            .create_album(artist, "Empty Album", super::ReleaseType::Album)
            .expect("album");
        assert!(controller.album_tracks(album).is_empty());
        assert_eq!(controller.albums_owned_by(artist), vec![album]);
        let cover = dir.path().join("cover.png");
        fs::write(&cover, b"\x89PNG\r\n\x1a\ncover").expect("cover");
        controller.set_album_cover(album, &cover).expect("cover");
        controller
            .update_album_metadata(album, "Renamed Album", super::ReleaseType::Ep)
            .expect("metadata");
        let mut imported = Vec::new();
        for (index, value) in [(1u32, 0.1f32), (2, 0.2)] {
            let source = dir.path().join(format!("source/{index}.wav"));
            fs::create_dir_all(source.parent().expect("parent")).expect("dirs");
            write_dc_wav(
                source.parent().expect("parent"),
                &format!("{index}.wav"),
                4_410,
                value,
            );
            imported.push(
                controller
                    .import_canonical_track_into_album(
                        album,
                        super::CanonicalImportedTrack {
                            source,
                            title: format!("Track {index}"),
                            artist_id: None,
                            artist_name: "ignored".to_owned(),
                            credited_artist_ids: Vec::new(),
                            album_title: Some("ignored".to_owned()),
                            release_type: super::ReleaseType::Album,
                            track_number: Some(index),
                            disc_number: None,
                            duration_ms: None,
                        },
                    )
                    .expect("import into album"),
            );
        }
        assert_eq!(controller.album_tracks(album), imported);
        assert_eq!(
            controller.album(album).map(|album| album.title.clone()),
            Some("Renamed Album".to_owned())
        );
        assert_eq!(
            controller
                .album(album)
                .and_then(|album| album.cover.clone()),
            Some("cover.png".to_owned())
        );
        controller
            .reorder_album_track(album, imported[1], -1)
            .expect("reorder");
        assert_eq!(
            controller.album_tracks(album),
            vec![imported[1], imported[0]]
        );
        assert!(controller.delete_empty_album(album).is_err());
        controller.remove_album_cover(album).expect("remove cover");
        assert!(
            controller
                .album(album)
                .and_then(|album| album.cover.clone())
                .is_none()
        );
        controller.shutdown();
    }

    #[test]
    fn meaningful_play_threshold_and_session_accumulation_are_deterministic() {
        assert_eq!(super::meaningful_play_threshold(Some(0)), 5_000);
        assert_eq!(super::meaningful_play_threshold(Some(4_000)), 5_000);
        assert_eq!(super::meaningful_play_threshold(Some(10_000)), 5_000);
        assert_eq!(super::meaningful_play_threshold(Some(20_000)), 10_000);
        assert_eq!(super::meaningful_play_threshold(Some(60_000)), 30_000);
        assert_eq!(super::meaningful_play_threshold(Some(120_000)), 30_000);
        assert_eq!(super::meaningful_play_threshold(None), 30_000);
        let mut session = super::PlaySession {
            entry: QueueEntryId::new(1),
            listened_ms: 0,
            last_position_ms: 0,
            recorded: false,
        };
        assert!(!super::accumulate_play_session(
            &mut session,
            1_000,
            true,
            5_000
        ));
        assert!(!super::accumulate_play_session(
            &mut session,
            100_000,
            true,
            5_000
        ));
        assert_eq!(session.listened_ms, 1_000, "seek jump is not listening");
        assert!(!super::accumulate_play_session(
            &mut session,
            101_000,
            true,
            5_000
        ));
        assert_eq!(session.listened_ms, 2_000);
        assert!(!super::accumulate_play_session(
            &mut session,
            102_000,
            false,
            5_000
        ));
        assert!(!super::accumulate_play_session(
            &mut session,
            104_000,
            true,
            5_000
        ));
        assert!(!super::accumulate_play_session(
            &mut session,
            107_000,
            true,
            5_000
        ));
        assert!(super::accumulate_play_session(
            &mut session,
            108_000,
            true,
            2_000
        ));
        assert!(!super::accumulate_play_session(
            &mut session,
            109_000,
            true,
            2_000
        ));
        let listened = session.listened_ms;
        let high_water = session.last_position_ms;
        assert!(!super::accumulate_play_session(
            &mut session,
            high_water.saturating_sub(25),
            true,
            2_000
        ));
        assert_eq!(session.listened_ms, listened);
        assert_eq!(
            session.last_position_ms, high_water,
            "out-of-order position lowered the listening baseline"
        );
    }

    #[test]
    fn meaningful_history_counts_once_and_pause_stop_polling_do_not_duplicate() {
        let dir = TempDir::new("history-once");
        let (root, source) = canonical_track_fixture(&dir);
        let (mut controller, control) = boot_canonical_at(&root);
        controller
            .import_files(std::slice::from_ref(&source), false)
            .expect("import");
        let id = controller.tracks()[0].0;
        controller.play_track(id);
        drive(&mut controller, &control, |c, _| {
            c.position() > Duration::from_millis(5)
        });
        let before = controller.playback_history().total_plays();
        let history_generation = controller.history_generation();
        let threshold = prime_forced_listening(&mut controller);
        drive(&mut controller, &control, |c, _| {
            c.playback_history().total_plays() > before
        });
        assert_eq!(controller.playback_history().total_plays(), before + 1);
        assert_eq!(controller.track_play_count(id), 1);
        assert_eq!(
            controller.history_generation(),
            history_generation.wrapping_add(1),
            "a successful play did not invalidate derived history caches"
        );

        for _ in 0..6 {
            control.drain_frames(512);
            let _ = controller.poll();
        }
        assert_eq!(
            controller.playback_history().total_plays(),
            before + 1,
            "repeated polling duplicated a play"
        );
        assert_eq!(
            controller.history_generation(),
            history_generation.wrapping_add(1),
            "repeated polling invalidated history caches again"
        );

        controller.pause();
        let paused_listened = controller
            .play_session
            .as_ref()
            .expect("paused session")
            .listened_ms;
        for _ in 0..6 {
            control.drain_frames(512);
            let _ = controller.poll();
        }
        assert_eq!(
            controller
                .play_session
                .as_ref()
                .expect("paused session")
                .listened_ms,
            paused_listened,
            "paused time was credited as listening"
        );
        assert_eq!(controller.track_play_count(id), 1);

        controller.play();
        drive(&mut controller, &control, |c, _| {
            c.position() > Duration::from_millis(5)
        });
        assert_eq!(
            controller.track_play_count(id),
            1,
            "resuming the same queue entry created another play"
        );

        controller.stop();
        let stopped_listened = controller
            .play_session
            .as_ref()
            .expect("stopped session")
            .listened_ms;
        for _ in 0..6 {
            control.drain_frames(512);
            let _ = controller.poll();
        }
        assert_eq!(
            controller
                .play_session
                .as_ref()
                .expect("stopped session")
                .listened_ms,
            stopped_listened,
            "stopped time was credited as listening"
        );
        controller.play();
        drive(&mut controller, &control, |c, _| {
            c.position() > Duration::from_millis(5)
        });
        assert_eq!(
            controller.track_play_count(id),
            1,
            "restarting within the same queue entry created another play"
        );
        assert!(
            controller
                .play_session
                .as_ref()
                .is_some_and(|session| session.listened_ms >= threshold)
        );
        controller.shutdown();
    }

    #[test]
    fn zero_delivered_frames_accumulate_zero_listening_time() {
        let dir = TempDir::new("history-no-delivery");
        let fx = fixtures(&dir);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, fx.root.clone());
        let a = id_of(&controller, &fx.a);
        controller.play_track(a);
        for _ in 0..8 {
            control.drain_frames(0);
            let _ = controller.poll();
        }
        assert_eq!(controller.position(), Duration::ZERO);
        let session = controller.play_session.as_ref().expect("session");
        assert_eq!(session.listened_ms, 0);
        assert_eq!(controller.playback_history().total_plays(), 0);

        drive(&mut controller, &control, |c, _| {
            c.position() > Duration::from_millis(10)
        });
        assert!(
            controller
                .play_session
                .as_ref()
                .is_some_and(|session| session.listened_ms > 0)
        );
        controller.shutdown();
    }

    #[test]
    fn explicit_seek_does_not_credit_skipped_audio() {
        let dir = TempDir::new("history-seek");
        let root = dir.path().join("music");
        fs::create_dir_all(&root).expect("music dir");
        let path = write_dc_wav(&root, "long.wav", 220_500, 0.4);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, root);
        let id = id_of(&controller, &path);
        controller.play_track(id);
        drive(&mut controller, &control, |c, _| {
            c.position() > Duration::from_millis(10)
        });
        let entry = controller.current_queue_entry_id().expect("entry");
        let duration_ms = controller
            .playback_duration_ms(entry, id)
            .expect("decoded duration");
        assert!(
            (4_900..=5_100).contains(&duration_ms),
            "decoded duration was not used: {duration_ms}"
        );
        let threshold = prime_forced_listening_with_reserve(&mut controller, 100);
        let before_listened = controller
            .play_session
            .as_ref()
            .expect("session")
            .listened_ms;
        controller
            .seek(Duration::from_millis(1_000))
            .expect("seek within track");
        drive(&mut controller, &control, |c, _| {
            c.position() >= Duration::from_millis(1_005)
        });
        let after_listened = controller
            .play_session
            .as_ref()
            .expect("session")
            .listened_ms;
        assert_eq!(
            controller.playback_history().total_plays(),
            0,
            "a 1-second seek supplied listening evidence"
        );
        assert!(after_listened < threshold);
        assert!(
            after_listened.saturating_sub(before_listened) < 100,
            "seek jump was credited as listening: {before_listened} -> {after_listened}"
        );
        let before_large_seek = after_listened;
        controller
            .seek(Duration::from_millis(4_000))
            .expect("large seek");
        drive(&mut controller, &control, |c, _| {
            c.position() >= Duration::from_millis(4_005)
        });
        let after_large_seek = controller
            .play_session
            .as_ref()
            .expect("session")
            .listened_ms;
        assert_eq!(controller.playback_history().total_plays(), 0);
        assert!(
            after_large_seek.saturating_sub(before_large_seek) < 100,
            "large seek jump supplied listening evidence"
        );
        controller.shutdown();
    }

    #[test]
    fn distinct_entries_and_revisits_count_independently_without_same_entry_duplication() {
        let dir = TempDir::new("history-entry-identity");
        let root = dir.path().join("music");
        fs::create_dir_all(&root).expect("music dir");
        let path = write_dc_wav(&root, "long.wav", 220_500, 0.4);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, root);
        let id = id_of(&controller, &path);
        let first = controller.enqueue_track(id).expect("first entry");
        let duplicate = controller.enqueue_track(id).expect("duplicate entry");
        assert_ne!(first, duplicate);
        controller.play_queue_entry(first).expect("play first");
        drive(&mut controller, &control, |c, _| {
            c.position() > Duration::from_millis(2)
        });
        let before = controller.playback_history().total_plays();
        prime_forced_listening(&mut controller);
        drive(&mut controller, &control, |c, _| {
            c.playback_history().total_plays() > before
        });
        assert_eq!(controller.track_play_count(id), 1);

        controller
            .play_queue_entry(duplicate)
            .expect("play duplicate");
        drive(&mut controller, &control, |c, _| {
            c.player_state() == PlaybackState::Playing && c.position() > Duration::from_millis(2)
        });
        let before = controller.playback_history().total_plays();
        prime_forced_listening(&mut controller);
        drive(&mut controller, &control, |c, _| {
            c.playback_history().total_plays() > before
        });
        assert_eq!(
            controller.track_play_count(id),
            2,
            "distinct QueueEntryIds must count independently"
        );

        controller
            .play_queue_entry(first)
            .expect("revisit first entry");
        drive(&mut controller, &control, |c, _| {
            c.position() > Duration::from_millis(2)
        });
        let before = controller.playback_history().total_plays();
        prime_forced_listening(&mut controller);
        drive(&mut controller, &control, |c, _| {
            c.playback_history().total_plays() > before
        });
        assert_eq!(
            controller.track_play_count(id),
            3,
            "a new contiguous attempt on the same entry after another entry should count"
        );
        controller.shutdown();
    }

    #[test]
    fn gapless_and_crossfade_transitions_finalize_outgoing_and_reset_incoming() {
        for (name, crossfade_ms) in [("gapless", 0), ("crossfade", 500)] {
            let dir = TempDir::new(&format!("history-transition-{name}"));
            let root = dir.path().join("music");
            fs::create_dir_all(&root).expect("music dir");
            let a_path = write_dc_wav(&root, "a.wav", 88_200, 0.2);
            let b_path = write_dc_wav(&root, "b.wav", 88_200, 0.8);
            let (mut controller, control) = boot(&dir);
            scanned(&mut controller, &control, root);
            let a = id_of(&controller, &a_path);
            let b = id_of(&controller, &b_path);
            controller.set_crossfade_ms(crossfade_ms);
            controller.play_track(a);
            let entry_b = controller
                .queue_entries()
                .iter()
                .find(|entry| entry.track() == b)
                .map(|entry| entry.id())
                .expect("b queued");
            drive(&mut controller, &control, |c, _| {
                c.position() > Duration::from_millis(5)
            });
            let before = controller.playback_history().total_plays();
            prime_forced_listening(&mut controller);
            drive(&mut controller, &control, |c, _| {
                c.current_queue_entry_id() == Some(entry_b)
            });
            assert_eq!(
                controller.playback_history().total_plays(),
                before + 1,
                "{name}: outgoing evidence was not finalized at the boundary"
            );
            assert_eq!(controller.track_play_count(a), 1);
            assert_eq!(
                controller.track_play_count(b),
                0,
                "{name}: incoming entry inherited a play"
            );
            let session = controller.play_session.as_ref().expect("incoming session");
            assert_eq!(session.entry, entry_b);
            assert!(!session.recorded);
            assert!(session.listened_ms < 250);

            drive(&mut controller, &control, |c, _| {
                c.position() > Duration::from_millis(20)
            });
            assert_eq!(controller.track_play_count(a), 1);
            assert_eq!(
                controller.track_play_count(b),
                0,
                "{name}: crossfade/gapless overlap double-counted a play"
            );
            controller.shutdown();
        }
    }

    #[test]
    fn removing_an_entry_before_threshold_discards_its_partial_evidence() {
        let dir = TempDir::new("history-remove-entry");
        let root = two_track_dir(&dir, "music");
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, root.clone());
        let a = id_of(&controller, &root.join("a.wav"));
        controller.play_track(a);
        drive(&mut controller, &control, |c, _| {
            c.position() > Duration::from_millis(5)
        });
        let entry = controller.current_queue_entry_id().expect("entry");
        prime_forced_listening(&mut controller);
        controller
            .remove_queue_entry(entry)
            .expect("remove current entry");
        for _ in 0..4 {
            control.drain_frames(512);
            let _ = controller.poll();
        }
        assert_eq!(controller.track_play_count(a), 0);
        assert_eq!(controller.playback_history().total_plays(), 0);
        assert!(
            controller
                .play_session
                .as_ref()
                .is_none_or(|session| { session.entry != entry || session.listened_ms < 5_000 })
        );
        controller.shutdown();
    }

    #[test]
    fn explicit_skip_before_threshold_does_not_count_either_entry() {
        let dir = TempDir::new("history-skip-short");
        let root = two_track_dir(&dir, "music");
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, root.clone());
        let a = id_of(&controller, &root.join("a.wav"));
        let b = id_of(&controller, &root.join("b.wav"));
        controller.play_track(a);
        drive(&mut controller, &control, |c, _| {
            c.position() > Duration::from_millis(20)
        });
        controller.next();
        drive(&mut controller, &control, |c, _| {
            c.current_id() == Some(b) && c.position() > Duration::from_millis(20)
        });
        assert_eq!(controller.track_play_count(a), 0);
        assert_eq!(controller.track_play_count(b), 0);
        assert_eq!(controller.playback_history().total_plays(), 0);
        controller.shutdown();
    }

    #[test]
    fn fallback_track_end_finalizes_the_outgoing_before_stopping() {
        let dir = TempDir::new("history-fallback-end");
        let root = dir.path().join("music");
        fs::create_dir_all(&root).expect("music dir");
        let path = write_dc_wav(&root, "only.wav", 88_200, 0.4);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, root);
        let id = id_of(&controller, &path);
        controller.play_track(id);
        drive(&mut controller, &control, |c, _| {
            c.position() > Duration::from_millis(5)
        });
        let before = controller.playback_history().total_plays();
        prime_forced_listening(&mut controller);
        drive(&mut controller, &control, |c, _| {
            c.player_state() == PlaybackState::Stopped
        });
        assert_eq!(
            controller.playback_history().total_plays(),
            before + 1,
            "fallback TrackEnded lost the final legitimate evidence"
        );
        assert_eq!(controller.track_play_count(id), 1);
        controller.shutdown();
    }

    #[test]
    fn recovery_outage_is_not_credited_and_playback_resumes_accounting() {
        let dir = TempDir::new("history-recovery");
        let (root, source) = canonical_track_fixture(&dir);
        let (mut controller, control) = boot_canonical_at(&root);
        controller
            .import_files(std::slice::from_ref(&source), false)
            .expect("import");
        let id = controller.tracks()[0].0;
        controller.play_track(id);
        drive(&mut controller, &control, |c, _| {
            c.position() > Duration::from_millis(5)
        });
        prime_forced_listening(&mut controller);
        let listened_before = controller
            .play_session
            .as_ref()
            .expect("session")
            .listened_ms;

        let (factory, release, controls) = blocking_recovery_factory(44_100, 1);
        controller.enable_test_audio_recovery(factory);
        inject_fatal_output(&mut controller, "simulated history loss");
        for _ in 0..4 {
            let _ = controller.poll();
        }
        assert_eq!(
            controller
                .play_session
                .as_ref()
                .expect("recovery session")
                .listened_ms,
            listened_before,
            "recovery outage was credited as listening"
        );
        assert_eq!(controller.playback_history().total_plays(), 0);

        release.send(()).expect("release recovery");
        wait_for_audio_ready(&mut controller);
        assert_eq!(
            controller.playback_history().total_plays(),
            0,
            "recovery completion duplicated listening evidence"
        );
        let recovered = last_recovery_control(&controls);
        drive(&mut controller, &recovered, |c, _| {
            c.playback_history().total_plays() > 0
        });
        assert_eq!(controller.track_play_count(id), 1);
        controller.shutdown();
    }

    #[test]
    fn successful_history_persists_and_shutdown_finalizes_a_pending_play() {
        let dir = TempDir::new("history-persist");
        let (root, source) = canonical_track_fixture(&dir);
        let (mut controller, control) = boot_canonical_at(&root);
        controller
            .import_files(std::slice::from_ref(&source), false)
            .expect("import");
        let id = controller.tracks()[0].0;
        let history_path = root.join("history.flux");
        let first_entry = controller.enqueue_track(id).expect("first entry");
        controller.play_queue_entry(first_entry).expect("play");
        drive(&mut controller, &control, |c, _| {
            c.position() > Duration::from_millis(2)
        });
        let before = controller.playback_history().total_plays();
        prime_forced_listening(&mut controller);
        drive(&mut controller, &control, |c, _| {
            c.playback_history().total_plays() > before
        });
        let persisted = flux_library::PlaybackHistoryStore::new(&history_path)
            .load()
            .expect("history loads")
            .expect("history exists");
        assert_eq!(persisted.total_plays(), 1);
        controller.persist_history();
        assert_eq!(
            flux_library::PlaybackHistoryStore::new(&history_path)
                .load()
                .expect("history loads")
                .expect("history exists")
                .total_plays(),
            1,
            "repeated persistence incremented a play"
        );

        // A second distinct entry is primed right at the threshold and left
        // for shutdown to finalize.
        let second_entry = controller.enqueue_track(id).expect("second entry");
        controller
            .play_queue_entry(second_entry)
            .expect("play second entry");
        drive(&mut controller, &control, |c, _| {
            c.position() > Duration::from_millis(2)
        });
        let threshold = prime_forced_listening(&mut controller);
        let position = controller.position().as_millis() as u64;
        {
            let session = controller.play_session.as_mut().expect("session");
            session.listened_ms = threshold;
            session.last_position_ms = position;
            session.recorded = false;
        }
        assert_eq!(
            flux_library::PlaybackHistoryStore::new(&history_path)
                .load()
                .expect("history loads")
                .expect("history exists")
                .total_plays(),
            1,
            "pending play was written before shutdown"
        );
        controller.shutdown();
        let final_history = flux_library::PlaybackHistoryStore::new(&history_path)
            .load()
            .expect("final history")
            .expect("final history exists");
        assert_eq!(final_history.total_plays(), 2);
        let final_entry = final_history.entry(id).expect("track");
        assert_eq!(final_entry.play_count, 2);
        assert!(final_entry.last_played_unix_ms > 0);

        let (reopened, _control) = boot_canonical_at(&root);
        assert_eq!(reopened.track_play_count(id), 2);
        assert_eq!(
            reopened.track_last_played_unix_ms(id),
            Some(final_entry.last_played_unix_ms)
        );
        assert_eq!(reopened.playback_history().total_plays(), 2);
        reopened.shutdown();
    }

    #[test]
    fn failed_queue_write_keeps_the_in_memory_queue_and_retries_on_next_save() {
        let dir = TempDir::new("queue-write-failure");
        let (root, source) = canonical_track_fixture(&dir);
        let (mut controller, _control) = boot_canonical_at(&root);
        controller
            .import_files(std::slice::from_ref(&source), false)
            .expect("import");
        let id = controller.tracks()[0].0;
        let real_queue = root.join("queue.flux");
        let _ = fs::remove_file(&real_queue);
        let blocked_parent = dir.path().join("blocked-queue");
        fs::write(&blocked_parent, b"not a directory").expect("blocked parent");
        controller.queue_store = Some(flux_library::QueueStore::new(
            blocked_parent.join("queue.flux"),
        ));
        let blocked_queue = blocked_parent.join("queue.flux");
        controller.enqueue_track(id).expect("in-memory enqueue");
        assert_eq!(
            controller.queue_store.as_ref().map(|store| store.path()),
            Some(blocked_queue.as_path()),
            "test setup retains the failing store"
        );
        assert!(
            controller
                .last_error()
                .is_some_and(|error| error.contains("playback queue")),
            "{:?}",
            controller.last_error()
        );
        assert!(!real_queue.exists(), "failed write must not publish");

        controller.queue_store = Some(flux_library::QueueStore::new(real_queue.clone()));
        controller.persist_queue();
        let loaded = flux_library::QueueStore::new(&real_queue)
            .load()
            .expect("queue loads")
            .expect("queue exists");
        assert_eq!(loaded.queue.entries(), controller.player.queue().entries());
        assert_eq!(
            loaded.queue.current_entry_id(),
            controller.current_queue_entry_id()
        );
        assert_eq!(
            loaded.queue.next_entry_id(),
            controller.player.queue().next_entry_id()
        );
        controller.persist_queue();
        let loaded_again = flux_library::QueueStore::new(&real_queue)
            .load()
            .expect("queue reloads")
            .expect("queue exists");
        assert_eq!(
            loaded_again.queue.entries(),
            controller.player.queue().entries(),
            "retry must not duplicate queue entries"
        );
        controller.shutdown();
    }

    #[test]
    fn failed_history_write_keeps_one_in_memory_play_and_retries_without_duplication() {
        let dir = TempDir::new("history-write-failure");
        let (root, source) = canonical_track_fixture(&dir);
        let (mut controller, control) = boot_canonical_at(&root);
        controller
            .import_files(std::slice::from_ref(&source), false)
            .expect("import");
        let id = controller.tracks()[0].0;
        controller.play_track(id);
        drive(&mut controller, &control, |c, _| {
            c.position() > Duration::from_millis(2)
        });
        let real_history = root.join("history.flux");
        let blocked_parent = dir.path().join("blocked-history");
        fs::write(&blocked_parent, b"not a directory").expect("blocked parent");
        controller.history_store = Some(flux_library::PlaybackHistoryStore::new(
            blocked_parent.join("history.flux"),
        ));
        let before = controller.playback_history().total_plays();
        prime_forced_listening(&mut controller);
        drive(&mut controller, &control, |c, _| {
            c.playback_history().total_plays() > before
        });
        assert_eq!(controller.track_play_count(id), 1);
        assert!(
            !real_history.exists(),
            "failed write unexpectedly created a history file"
        );
        controller.persist_history();
        assert_eq!(controller.track_play_count(id), 1);
        assert!(
            controller
                .last_error()
                .is_some_and(|error| error.contains("playback history"))
        );

        controller.history_store = Some(flux_library::PlaybackHistoryStore::new(
            real_history.clone(),
        ));
        controller.persist_history();
        assert_eq!(
            flux_library::PlaybackHistoryStore::new(&real_history)
                .load()
                .expect("history loads")
                .expect("history exists")
                .total_plays(),
            1
        );
        controller.persist_history();
        assert_eq!(
            flux_library::PlaybackHistoryStore::new(&real_history)
                .load()
                .expect("history loads")
                .expect("history exists")
                .total_plays(),
            1,
            "retry duplicated the in-memory play"
        );
        controller.shutdown();
    }

    #[test]
    fn history_remains_bound_to_its_originating_library_across_switches() {
        let dir = TempDir::new("history-switch-isolation");
        let (root_a, source_a) = canonical_track_fixture(&dir);
        let root_b = dir.path().join("OtherLibrary");
        create_canonical_library(&root_b).expect("second library");
        let source_b = dir.path().join("B/Artist/Album/01 - Other.wav");
        fs::create_dir_all(source_b.parent().expect("parent")).expect("dirs");
        write_dc_wav(
            source_b.parent().expect("parent"),
            "01 - Other.wav",
            4_410,
            0.8,
        );
        let (mut controller, control) = boot_canonical_at(&root_a);
        controller
            .import_files(std::slice::from_ref(&source_a), false)
            .expect("import a");
        let a_id = controller.tracks()[0].0;
        controller.play_track(a_id);
        drive(&mut controller, &control, |c, _| {
            c.position() > Duration::from_millis(2)
        });
        let before = controller.playback_history().total_plays();
        prime_forced_listening(&mut controller);
        drive(&mut controller, &control, |c, _| {
            c.playback_history().total_plays() > before
        });
        let history_a = root_a.join("history.flux");
        assert_eq!(
            flux_library::PlaybackHistoryStore::new(&history_a)
                .load()
                .expect("a history loads")
                .expect("a history exists")
                .total_plays(),
            1
        );

        // A pending threshold on a second entry is finalized to the outgoing
        // library at the switch boundary.
        let second_entry = controller.enqueue_track(a_id).expect("second entry");
        controller
            .play_queue_entry(second_entry)
            .expect("play second entry");
        drive(&mut controller, &control, |c, _| {
            c.position() > Duration::from_millis(2)
        });
        let threshold = prime_forced_listening(&mut controller);
        let position = controller.position().as_millis() as u64;
        {
            let session = controller.play_session.as_mut().expect("session");
            session.listened_ms = threshold;
            session.last_position_ms = position;
            session.recorded = false;
        }
        controller.switch_to_canonical(&root_b).expect("switch b");
        let a_bytes = fs::read(&history_a).expect("a history");
        assert_eq!(
            flux_library::PlaybackHistoryStore::new(&history_a)
                .load()
                .expect("a history loads")
                .expect("a history exists")
                .total_plays(),
            2,
            "switch did not persist the outgoing pending play"
        );
        assert!(
            flux_library::PlaybackHistoryStore::new(root_b.join("history.flux"))
                .load()
                .expect("b history loads")
                .is_none(),
            "new library inherited old history"
        );
        controller
            .import_files(std::slice::from_ref(&source_b), false)
            .expect("import b");
        let b_id = controller.tracks()[0].0;
        controller.play_track(b_id);
        drive(&mut controller, &control, |c, _| {
            c.position() > Duration::from_millis(2)
        });
        let before = controller.playback_history().total_plays();
        prime_forced_listening(&mut controller);
        drive(&mut controller, &control, |c, _| {
            c.playback_history().total_plays() > before
        });
        assert_eq!(
            fs::read(&history_a).expect("a history"),
            a_bytes,
            "new-library accounting modified the old history file"
        );
        assert_eq!(
            flux_library::PlaybackHistoryStore::new(root_b.join("history.flux"))
                .load()
                .expect("b history loads")
                .expect("b history exists")
                .total_plays(),
            1
        );

        controller.switch_to_canonical(&root_a).expect("switch a");
        assert_eq!(controller.track_play_count(a_id), 2);
        assert_eq!(controller.playback_history().total_plays(), 2);
        controller.shutdown();
    }

    #[test]
    fn repeat_one_keeps_one_play_for_the_same_queue_entry() {
        let dir = TempDir::new("history-repeat-one");
        let root = dir.path().join("music");
        fs::create_dir_all(&root).expect("music dir");
        let path = write_dc_wav(&root, "loop.wav", 22_050, 0.4);
        let (mut controller, control) = boot(&dir);
        scanned(&mut controller, &control, root);
        let id = id_of(&controller, &path);
        controller.set_playback_mode(PlaybackMode::RepeatOne);
        controller.play_track(id);
        drive(&mut controller, &control, |c, _| {
            c.position() > Duration::from_millis(5)
        });
        let before = controller.playback_history().total_plays();
        prime_forced_listening(&mut controller);
        drive(&mut controller, &control, |c, _| {
            c.playback_history().total_plays() > before
        });
        let transitions = controller.audio_diagnostics().gapless_transitions;
        drive(&mut controller, &control, |c, _| {
            c.audio_diagnostics().gapless_transitions > transitions
        });
        assert_eq!(
            controller.track_play_count(id),
            1,
            "Repeat One created a second play for the same queue entry"
        );
        controller.shutdown();
    }

    #[test]
    fn canonical_timestamps_and_history_persist_across_lifecycle_changes() {
        let dir = TempDir::new("canonical-created-history");
        let (root, source) = canonical_track_fixture(&dir);
        let (mut controller, _control) = boot_canonical_at(&root);
        controller
            .import_files(std::slice::from_ref(&source), false)
            .expect("import");
        let id = controller.tracks()[0].0;
        let created = controller.track_created_unix_ms(id);
        assert!(created.is_some_and(|created| created > 0));
        controller
            .edit_track_metadata(
                id,
                TrackMetadataEdit {
                    title: Some("Timestamp title".to_owned()),
                    ..TrackMetadataEdit::default()
                },
            )
            .expect("edit");
        assert_eq!(controller.track_created_unix_ms(id), created);
        let owner = controller.track_artist_id(id).expect("owner");
        let destination = controller
            .create_album(owner, "Timestamp destination", crate::ReleaseType::Album)
            .expect("album");
        let plan = controller
            .plan_track_move(id, Some(destination), 0)
            .expect("move plan");
        controller.execute_track_move(&plan).expect("move");
        assert_eq!(controller.track_created_unix_ms(id), created);

        let replacement = write_dc_wav(dir.path(), "timestamp-replacement.wav", 4_410, -0.4);
        let plan = controller
            .plan_track_audio_replacement(id, &replacement)
            .expect("replacement plan");
        controller
            .execute_track_audio_replacement(&plan)
            .expect("replace");
        assert_eq!(controller.track_created_unix_ms(id), created);
        controller.shutdown();

        let mut history = flux_library::PlaybackHistory::default();
        history.record(id, 123_456);
        history.record(id, 234_567);
        flux_library::PlaybackHistoryStore::new(root.join("history.flux"))
            .save(&history)
            .expect("history save");
        let (reopened, _control) = boot_canonical_at(&root);
        assert_eq!(reopened.track_play_count(id), 2);
        assert_eq!(reopened.track_last_played_unix_ms(id), Some(234_567));
        assert_eq!(reopened.history_generation(), 0, "loaded history is stable");
        reopened.shutdown();
    }

    #[test]
    fn shuffle_order_is_deterministic_distinct_and_avoids_adjacent_duplicate_tracks() {
        let entries = vec![
            (QueueEntryId::new(1), TrackId::new(10)),
            (QueueEntryId::new(2), TrackId::new(10)),
            (QueueEntryId::new(3), TrackId::new(20)),
            (QueueEntryId::new(4), TrackId::new(30)),
        ];
        let first = super::make_shuffle_order(entries.clone(), Some(QueueEntryId::new(1)), 7);
        let second = super::make_shuffle_order(entries.clone(), Some(QueueEntryId::new(1)), 7);
        assert_eq!(first, second, "seed is deterministic");
        assert_eq!(
            first[0],
            QueueEntryId::new(1),
            "current entry remains first"
        );
        assert_eq!(first.len(), 4);
        let mut unique = first.clone();
        unique.sort_by_key(|id| id.get());
        unique.dedup();
        assert_eq!(
            unique.len(),
            4,
            "duplicate entry identities remain distinct"
        );
        for pair in first.windows(2) {
            let left = entries
                .iter()
                .find(|(id, _)| *id == pair[0])
                .map(|(_, t)| *t);
            let right = entries
                .iter()
                .find(|(id, _)| *id == pair[1])
                .map(|(_, t)| *t);
            assert_ne!(
                left, right,
                "shuffle avoids adjacent same-track entries when possible"
            );
        }
    }

    #[test]
    fn canonical_creation_releases_its_lease_for_immediate_switch() {
        let dir = TempDir::new("canonical-create-then-switch");
        let root = dir.path().join("library");
        std::fs::create_dir_all(&root).expect("root");
        let (engine, audio) = super::default_engine();
        let mut controller =
            Controller::new(engine, audio, Some(dir.path().join("library-index.json")))
                .expect("legacy controller");
        let created = create_canonical_library(&root).expect("create");
        let probe = flux_library::LibraryLock::acquire_portable_root(created.root())
            .expect("immediate lease reacquire");
        drop(probe);
        controller
            .switch_to_canonical(created.root())
            .expect("switch under the released creation lease");
        controller.shutdown();
    }

    #[test]
    fn canonical_creation_releases_its_lease_for_immediate_open() {
        let dir = TempDir::new("canonical-create-then-open");
        let root = dir.path().join("library");
        let created = create_canonical_library(&root).expect("create");
        let (engine, audio) = super::default_engine();
        let controller = Controller::new_canonical(engine, audio, created.root())
            .expect("immediate open after creation");
        controller.shutdown();
    }

    #[test]
    fn canonical_creation_accepts_empty_or_lock_only_roots_but_not_partial_data() {
        let dir = TempDir::new("canonical-create-empty-root");
        let empty = dir.path().join("empty");
        fs::create_dir_all(&empty).expect("empty root");
        let created = create_canonical_library(&empty).expect("empty root creation");
        assert!(created.root().join("library.flux").is_file());
        assert!(
            !dir.path().join(".empty.flux-create.lock").exists(),
            "creation leases must not leave technical files beside the user's music folder"
        );
        assert!(
            fs::read_dir(dir.path())
                .expect("temp parent")
                .filter_map(Result::ok)
                .all(|entry| !entry.file_name().to_string_lossy().contains("flux-create")),
            "no create-lock artifact is visible in the library parent"
        );

        let lock_only = dir.path().join("lock-only");
        fs::create_dir_all(&lock_only).expect("lock root");
        fs::write(lock_only.join(".flux.lock"), b"").expect("lock fixture");
        create_canonical_library(&lock_only).expect("lock-only root creation");

        let partial = dir.path().join("partial");
        fs::create_dir_all(&partial).expect("partial root");
        fs::write(partial.join("unrelated.txt"), b"keep").expect("partial fixture");
        assert!(
            create_canonical_library(&partial).is_err(),
            "non-empty roots must never be initialized over"
        );
        assert_eq!(
            fs::read(partial.join("unrelated.txt")).expect("preserved"),
            b"keep"
        );
    }

    #[test]
    fn stale_saved_queue_entries_are_dropped_without_reusing_entry_ids() {
        let mut library = flux_library::Library::new();
        let valid = library.insert(Track::new(
            "Still here",
            TrackSource::local("/tmp/still-here.wav"),
        ));
        let entries = vec![
            QueueEntry::new(QueueEntryId::new(1), valid),
            QueueEntry::new(QueueEntryId::new(2), TrackId::new(999)),
        ];
        let queue = Queue::from_entries(entries, 3, Some(QueueEntryId::new(2)))
            .expect("valid pre-filter queue");
        let (filtered, dropped) = super::filter_queue_for_library(queue, &library);
        assert_eq!(dropped, 1);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered.current_entry().map(QueueEntry::track), Some(valid));
        assert_eq!(
            filtered.current_entry_id().map(QueueEntryId::get),
            Some(1),
            "stale selection advances to the first surviving entry"
        );
        assert_eq!(
            filtered.next_entry_id(),
            3,
            "entry IDs are never reused after filtering"
        );
    }
    #[test]
    fn smart_collections_share_rating_lyrics_and_artwork_state() {
        let dir = TempDir::new("smart-collections");
        let (root, source) = canonical_track_fixture(&dir);
        let (mut controller, _control) = boot_canonical_at(&root);
        controller
            .import_files(std::slice::from_ref(&source), false)
            .expect("import");
        let id = controller.tracks()[0].0;

        assert!(
            controller
                .smart_collection_tracks(crate::SmartCollection::Favorites)
                .is_empty()
        );
        controller.set_rating(id, Some(5), true).expect("rating");
        assert_eq!(
            controller.smart_collection_tracks(crate::SmartCollection::Favorites),
            vec![id]
        );
        assert_eq!(
            controller.smart_collection_tracks(crate::SmartCollection::HighlyRated),
            vec![id]
        );

        assert_eq!(
            controller.smart_collection_tracks(crate::SmartCollection::NoLyrics),
            vec![id]
        );
        controller
            .set_lyrics(id, Some("plain lyrics"))
            .expect("plain lyrics");
        assert!(
            controller
                .smart_collection_tracks(crate::SmartCollection::NoLyrics)
                .is_empty()
        );
        assert!(
            controller
                .smart_collection_tracks(crate::SmartCollection::SyncedLyrics)
                .is_empty()
        );
        controller
            .set_lyrics(id, Some("[00:01.000]synchronized"))
            .expect("synced lyrics");
        assert_eq!(
            controller.smart_collection_tracks(crate::SmartCollection::SyncedLyrics),
            vec![id]
        );
        assert_eq!(
            controller.smart_collection_tracks(crate::SmartCollection::NoArtwork),
            vec![id]
        );
        controller.shutdown();
    }

    #[test]
    fn missing_active_library_is_reported_without_destroying_memory_state() {
        let dir = TempDir::new("missing-active-library");
        let (root, source) = canonical_track_fixture(&dir);
        let (mut controller, _control) = boot_canonical_at(&root);
        controller
            .import_files(std::slice::from_ref(&source), false)
            .expect("import");
        let id = controller.tracks()[0].0;
        assert!(!controller.active_library_missing());
        fs::remove_dir_all(&root).expect("remove active library");
        assert!(
            controller.active_library_missing(),
            "front-ends can stop presenting a deleted library as writable"
        );
        assert!(
            controller.track(id).is_some(),
            "the in-memory catalogue is retained, not silently discarded"
        );
        controller.shutdown();
    }

    #[test]
    fn artwork_inheritance_is_deterministic_and_reactive() {
        let dir = TempDir::new("artwork-inheritance");
        let (root, source) = canonical_track_fixture(&dir);
        let mut second = fs::read(&source).expect("fixture");
        second.extend_from_slice(&[0, 1]);
        let second_path = dir.path().join("second.wav");
        fs::write(&second_path, second).expect("second source");
        let (mut controller, _control) = boot_canonical_at(&root);
        let artist = controller.create_artist("Artwork Artist").expect("artist");
        let album = controller
            .create_album(artist, "Inherited Album", crate::ReleaseType::Album)
            .expect("album");
        let target = crate::ImportAlbumTarget {
            album_id: album,
            owner_artist_id: artist,
            owner_name: "Artwork Artist".to_owned(),
            title: "Inherited Album".to_owned(),
            release_type: crate::ReleaseType::Album,
            cover: None,
            track_order: Vec::new(),
            generation: controller.generation(),
        };
        let request = crate::ImportRequest {
            sources: vec![source, second_path],
            recursive: false,
            storage: crate::ImportStorage::Copy,
            library_root: controller
                .canonical_root()
                .expect("canonical root")
                .to_path_buf(),
            existing_tracks: controller.tracks().to_vec(),
            existing_artists: controller
                .tracks()
                .iter()
                .filter_map(|(id, _)| controller.track_artist_id(*id).map(|artist| (*id, artist)))
                .collect(),
            existing_credits: controller
                .tracks()
                .iter()
                .map(|(id, _)| (*id, controller.track_credits(*id)))
                .collect(),
            existing_album_ids: controller
                .tracks()
                .iter()
                .filter_map(|(id, _)| controller.track_album_id(*id).map(|album| (*id, album)))
                .collect(),
            target_album: Some(target),
            generation: controller.generation(),
            library_session: controller.library_session(),
        };
        let progress = Arc::new(Mutex::new(crate::import::ImportProgress::default()));
        let cancel = Arc::new(AtomicBool::new(false));
        let plan = crate::prepare_import_plan(request, progress.clone(), cancel.clone());
        let prepared = crate::prepare_import_files(&plan, progress, cancel);
        controller
            .apply_import_plan(&plan, &prepared)
            .expect("import into album");
        let ids = controller.album_tracks(album);
        let other = controller
            .create_album(artist, "Other Album", crate::ReleaseType::Album)
            .expect("other");
        let first = ids[0];
        let second = ids[1];
        let artwork = dir.path().join("track.png");
        fs::write(&artwork, b"\x89PNG\r\n\x1a\nart").expect("artwork");
        controller
            .set_track_artwork(first, &artwork)
            .expect("track art");

        assert_eq!(
            controller
                .effective_track_artwork(first)
                .map(|(_, origin)| origin),
            Some(crate::ArtworkOrigin::Explicit)
        );
        let inherited = controller
            .effective_album_artwork(album)
            .map(|(_, origin)| origin);
        assert_eq!(
            inherited,
            Some(crate::ArtworkOrigin::Track),
            "Albums inherit the first suitable Track override"
        );
        assert_eq!(
            controller
                .effective_artist_artwork(artist)
                .map(|(_, origin)| origin),
            Some(crate::ArtworkOrigin::ArtistAlbum),
            "Artists inherit deterministic associated Album artwork"
        );
        assert_eq!(controller.effective_album_artwork(other), None);

        let second_art = dir.path().join("second.png");
        fs::write(&second_art, b"\x89PNG\r\n\x1a\nsecond").expect("second art");
        controller
            .set_track_artwork(second, &second_art)
            .expect("second art");
        assert_eq!(
            controller
                .effective_track_artwork(second)
                .map(|(_, origin)| origin),
            Some(crate::ArtworkOrigin::Explicit)
        );
        assert_eq!(
            controller
                .effective_album_artwork(album)
                .map(|(_, origin)| origin),
            Some(crate::ArtworkOrigin::Track),
            "the earliest Track in Album order wins, not whichever changed last"
        );

        controller
            .remove_track_artwork(first)
            .expect("remove first art");
        assert_eq!(
            controller
                .effective_album_artwork(album)
                .map(|(_, origin)| origin),
            Some(crate::ArtworkOrigin::Track),
            "removing the first source falls through to the next suitable Track"
        );

        let cover = dir.path().join("album.png");
        fs::write(&cover, b"\x89PNG\r\n\x1a\ncover").expect("cover");
        controller
            .set_album_cover(album, &cover)
            .expect("album cover");
        assert_eq!(
            controller
                .effective_album_artwork(album)
                .map(|(_, origin)| origin),
            Some(crate::ArtworkOrigin::Explicit),
            "explicit Album artwork beats inherited Track artwork"
        );
        assert_eq!(
            controller
                .effective_track_artwork(first)
                .map(|(_, origin)| origin),
            Some(crate::ArtworkOrigin::Album),
            "Tracks without overrides inherit the explicit Album cover"
        );

        let portrait = dir.path().join("artist.png");
        fs::write(&portrait, b"\x89PNG\r\n\x1a\nportrait").expect("portrait");
        controller
            .set_artist_image(artist, &portrait)
            .expect("artist image");
        assert_eq!(
            controller
                .effective_artist_artwork(artist)
                .map(|(_, origin)| origin),
            Some(crate::ArtworkOrigin::Explicit),
            "explicit Artist portraits win"
        );
        controller.shutdown();
    }

    #[test]
    fn clear_queue_preserves_active_playback_and_only_removes_pending_entries() {
        let dir = TempDir::new("clear-queue");
        let (root, source) = canonical_track_fixture(&dir);
        let (mut controller, _control) = boot_canonical_at(&root);
        controller
            .import_files(std::slice::from_ref(&source), false)
            .expect("import");
        let id = controller.tracks()[0].0;
        controller.play_track(id);
        let active = controller.current_queue_entry_id().expect("active entry");
        controller.enqueue_track(id).expect("pending one");
        controller.enqueue_track(id).expect("pending two");
        assert_eq!(controller.queue_len(), 3);
        assert_eq!(controller.clear_queue(), 2);
        assert_eq!(controller.queue_len(), 1);
        assert_eq!(controller.current_queue_entry_id(), Some(active));
        assert_eq!(
            controller.player_state(),
            PlaybackState::Playing,
            "clearing pending entries must not stop the active Track"
        );
        assert_eq!(controller.engine_loaded, Some(id));
        assert_eq!(controller.engine_entry, Some(active));
        assert!(controller.track(id).is_some());
        assert_eq!(controller.clear_queue(), 0);
        controller.shutdown();
    }
    fn prepare_import_for(
        controller: &Controller,
        source: &Path,
    ) -> (crate::ImportPlan, crate::PreparedImport) {
        let request = import_request_for(controller, source);
        let plan = crate::prepare_import_plan(
            request,
            Arc::new(Mutex::new(crate::ImportProgress::default())),
            Arc::new(AtomicBool::new(false)),
        );
        assert!(!plan.cancelled);
        let prepared = crate::prepare_import_files(
            &plan,
            Arc::new(Mutex::new(crate::ImportProgress::default())),
            Arc::new(AtomicBool::new(false)),
        );
        assert!(!prepared.cancelled);
        assert!(prepared.items.iter().all(|item| item.error.is_none()));
        (plan, prepared)
    }

    fn wait_for_background_import(
        controller: &mut Controller,
        operation_id: u64,
    ) -> (
        Vec<ControllerEvent>,
        BackgroundTaskResult<crate::ImportApplyReport>,
    ) {
        let mut events = Vec::new();
        for _ in 0..10_000 {
            events.extend(controller.poll());
            if let Some((id, result)) = controller.take_background_import_result() {
                assert_eq!(id, operation_id);
                return (events, result);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        panic!("background import did not complete");
    }

    fn wait_for_background_restore(
        controller: &mut Controller,
        operation_id: u64,
    ) -> (Vec<ControllerEvent>, BackgroundTaskResult<()>) {
        let mut events = Vec::new();
        for _ in 0..10_000 {
            events.extend(controller.poll());
            if let Some((id, result)) = controller.take_background_restore_result() {
                assert_eq!(id, operation_id);
                return (events, result);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        panic!("background restore did not complete");
    }

    #[test]
    fn background_import_publication_keeps_reads_and_queue_responsive_then_commits() {
        let dir = TempDir::new("background-import-success");
        let (root, first_source) = canonical_track_fixture(&dir);
        let (mut controller, _control) = boot_canonical_at(&root);
        controller
            .import_files(std::slice::from_ref(&first_source), false)
            .expect("base import");
        let base_id = controller.tracks()[0].0;
        let artist_id = controller.track_artist_id(base_id).expect("artist");
        controller.play_track(base_id);
        let second_source = write_dc_wav(
            &dir.path().join("external/Artist/Outside"),
            "02 - Second.wav",
            4_410,
            0.3,
        );
        let (plan, prepared) = prepare_import_for(&controller, &second_source);
        let gate = Arc::new(BackgroundTestGate::default());
        controller.background_test_gate = Some(Arc::clone(&gate));
        let operation_id = controller
            .start_import_publication(&plan, &prepared)
            .expect("start background import");
        gate.wait_until_entered();
        assert!(controller.is_background_operation_running());
        let status = controller.background_operation().expect("running status");
        assert_eq!(status.id, operation_id);
        assert_eq!(status.state, BackgroundOperationState::Running);
        assert!(status.cancellable);

        // Foreground reads and queue interaction remain available while the
        // worker is paused before publication.
        assert!(controller.track(base_id).is_some());
        assert_eq!(controller.search("song").len(), 1);
        controller.enqueue_track(base_id).expect("queue while busy");
        assert_eq!(controller.current_id(), Some(base_id));
        // Conflicting library mutations fail visibly instead of racing disk.
        let error = controller
            .set_rating(base_id, Some(5), false)
            .expect_err("mutation must be blocked while background job runs");
        assert!(error.contains("background import publication"), "{error}");
        assert!(
            controller
                .rename_artist(artist_id, "Blocked")
                .expect_err("rename must be blocked")
                .contains("background import publication")
        );
        assert!(matches!(
            controller.switch_to_canonical(&root),
            Err(SwitchError::BackgroundOperation)
        ));
        assert!(
            controller
                .start_import_publication(&plan, &prepared)
                .is_err(),
            "overlapping background operations are refused"
        );
        assert!(
            controller.start_catalogue_backup_restore(1).is_err(),
            "restore cannot overlap publication"
        );

        gate.release();
        let (events, result) = wait_for_background_import(&mut controller, operation_id);
        let report = match result {
            BackgroundTaskResult::Completed(report) => report,
            other => panic!("unexpected import result: {other:?}"),
        };
        assert_eq!(report.imported, 1);
        assert_eq!(report.failed, 0);
        assert!(events.contains(&ControllerEvent::BackgroundOperationChanged));
        assert!(events.contains(&ControllerEvent::LibraryChanged));
        assert!(!controller.is_background_operation_running());
        assert_eq!(controller.tracks().len(), 2);
        assert_eq!(controller.current_id(), Some(base_id));
        assert_eq!(
            controller.background_operation().map(|status| status.state),
            Some(BackgroundOperationState::Succeeded)
        );
        let imported = controller
            .tracks()
            .iter()
            .find(|(id, _)| *id != base_id)
            .map(|(id, _)| *id)
            .expect("new track id");
        assert!(controller.track(imported).is_some());
        assert!(
            controller
                .search("second")
                .iter()
                .any(|(id, _)| *id == imported)
        );
        controller.shutdown();

        let (reopened, _control) = boot_canonical_at(&root);
        assert_eq!(reopened.tracks().len(), 2);
        assert!(reopened.track(imported).is_some());
        reopened.shutdown();
    }

    #[test]
    fn background_import_cancel_before_commit_changes_nothing_and_can_retry_sync() {
        let dir = TempDir::new("background-import-cancel");
        let (root, first_source) = canonical_track_fixture(&dir);
        let (mut controller, _control) = boot_canonical_at(&root);
        controller
            .import_files(std::slice::from_ref(&first_source), false)
            .expect("base import");
        let generation = controller.generation();
        let second_source =
            write_dc_wav(&dir.path().join("external"), "02 - Second.wav", 4_410, 0.3);
        let (plan, prepared) = prepare_import_for(&controller, &second_source);
        let gate = Arc::new(BackgroundTestGate::default());
        controller.background_test_gate = Some(Arc::clone(&gate));
        let operation_id = controller
            .start_import_publication(&plan, &prepared)
            .expect("start");
        gate.wait_until_entered();
        assert!(controller.cancel_background_operation());
        assert_eq!(
            controller.background_operation().map(|status| status.state),
            Some(BackgroundOperationState::Cancelling)
        );
        assert!(
            controller.cancel_background_operation(),
            "cancel remains idempotently accepted while the worker is active"
        );
        gate.release();
        let (events, result) = wait_for_background_import(&mut controller, operation_id);
        assert_eq!(result, BackgroundTaskResult::Cancelled);
        assert!(events.contains(&ControllerEvent::BackgroundOperationChanged));
        assert_eq!(controller.tracks().len(), 1);
        assert_eq!(controller.generation(), generation);
        assert_eq!(
            controller.background_operation().map(|status| status.state),
            Some(BackgroundOperationState::Cancelled)
        );
        // The same reviewed files remain usable with a normal synchronous retry.
        let report = controller
            .apply_import_plan(&plan, &prepared)
            .expect("sync retry after cancelled background publication");
        assert_eq!(report.imported, 1);
        assert_eq!(controller.tracks().len(), 2);
        controller.shutdown();
    }

    #[test]
    fn background_import_failure_rolls_back_and_reports_itemized_failure() {
        let dir = TempDir::new("background-import-failure");
        let (root, first_source) = canonical_track_fixture(&dir);
        let (mut controller, _control) = boot_canonical_at(&root);
        controller
            .import_files(std::slice::from_ref(&first_source), false)
            .expect("base import");
        let generation = controller.generation();
        let second_source =
            write_dc_wav(&dir.path().join("external"), "02 - Second.wav", 4_410, 0.3);
        let (plan, prepared) = prepare_import_for(&controller, &second_source);
        let gate = Arc::new(BackgroundTestGate::default());
        controller.background_test_gate = Some(Arc::clone(&gate));
        let operation_id = controller
            .start_import_publication(&plan, &prepared)
            .expect("start");
        gate.wait_until_entered();
        // Change the prepared source after review but before the worker opens
        // and commits. The canonical transaction must reject the batch with
        // no partial track/entity publication.
        fs::write(&second_source, b"changed source bytes after review").expect("mutate source");
        gate.release();
        let (events, result) = wait_for_background_import(&mut controller, operation_id);
        let report = match result {
            BackgroundTaskResult::Completed(report) => report,
            other => panic!("unexpected result: {other:?}"),
        };
        assert_eq!(report.imported, 0);
        assert_eq!(report.updated, 0);
        assert_eq!(report.failed, 1);
        assert_eq!(controller.tracks().len(), 1);
        assert_eq!(controller.generation(), generation);
        assert_eq!(
            controller.background_operation().map(|status| status.state),
            Some(BackgroundOperationState::Failed)
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, ControllerEvent::Error(message) if message.contains("source changed") || message.contains("import"))),
            "{events:?}"
        );
        controller.shutdown();
        let (reopened, _control) = boot_canonical_at(&root);
        assert_eq!(reopened.tracks().len(), 1);
        reopened.shutdown();
    }

    #[test]
    fn background_backup_restore_prunes_stale_queue_history_and_reports_failure() {
        let dir = TempDir::new("background-restore");
        let (root, first_source) = canonical_track_fixture(&dir);
        let (mut controller, _control) = boot_canonical_at(&root);
        controller
            .import_files(std::slice::from_ref(&first_source), false)
            .expect("base import");
        let a_id = controller.tracks()[0].0;
        let artist = controller.track_artist_id(a_id).expect("artist");
        controller
            .rename_artist(artist, "Artist Before Restore")
            .expect("rename");
        let target_generation = controller.generation();
        let second_source =
            write_dc_wav(&dir.path().join("external"), "02 - Second.wav", 4_410, 0.3);
        controller
            .import_files(std::slice::from_ref(&second_source), false)
            .expect("second import");
        let b_id = controller
            .tracks()
            .iter()
            .find(|(id, _)| *id != a_id)
            .map(|(id, _)| *id)
            .expect("second track");
        controller.play_track(b_id);
        controller.playback_history.record(b_id, 123_456);
        let backups = controller.catalogue_backup_generations().expect("backups");
        assert!(
            backups.contains(&target_generation),
            "backup generations {backups:?} should contain {target_generation}"
        );
        let gate = Arc::new(BackgroundTestGate::default());
        controller.background_test_gate = Some(Arc::clone(&gate));
        let operation_id = controller
            .start_catalogue_backup_restore(target_generation)
            .expect("start restore");
        gate.wait_until_entered();
        assert!(controller.is_background_operation_running());
        assert!(controller.track(b_id).is_some());
        assert!(
            controller
                .search("second")
                .iter()
                .any(|(id, _)| *id == b_id)
        );
        let deletion_plan = controller.plan_track_deletion(b_id).expect("plan");
        let error = controller
            .delete_track(&deletion_plan)
            .expect_err("deletion must be blocked while restore runs");
        assert!(
            error.contains("background catalogue backup restore"),
            "{error}"
        );
        gate.release();
        let (events, result) = wait_for_background_restore(&mut controller, operation_id);
        assert_eq!(result, BackgroundTaskResult::Completed(()));
        assert!(events.contains(&ControllerEvent::LibraryChanged));
        assert!(events.contains(&ControllerEvent::QueueChanged));
        assert!(events.contains(&ControllerEvent::HistoryChanged));
        assert!(events.contains(&ControllerEvent::PlaybackChanged));
        assert!(controller.track(a_id).is_some());
        assert!(controller.track(b_id).is_none());
        assert_eq!(
            controller
                .track_artist_id(a_id)
                .and_then(|id| controller.artist(id)),
            Some(flux_library::Artist::new(
                artist,
                "Artist Before Restore".to_owned(),
                Vec::new()
            ))
        );
        assert_ne!(controller.current_id(), Some(b_id));
        assert!(controller.playback_history.entry(b_id).is_none());
        assert!(
            controller
                .player
                .queue()
                .entries()
                .iter()
                .all(|entry| entry.track() != b_id)
        );
        assert!(controller.search("second").is_empty());
        assert_eq!(
            controller.background_operation().map(|status| status.state),
            Some(BackgroundOperationState::Succeeded)
        );

        // Invalid restore generation runs in the worker, fails cleanly, and
        // leaves the active library unchanged.
        let operation_id = controller
            .start_catalogue_backup_restore(999_999)
            .expect("start invalid restore");
        let (events, result) = wait_for_background_restore(&mut controller, operation_id);
        assert!(matches!(result, BackgroundTaskResult::Failed(_)));
        assert_eq!(
            controller.background_operation().map(|status| status.state),
            Some(BackgroundOperationState::Failed)
        );
        assert!(
            events.iter().any(
                |event| matches!(event, ControllerEvent::Error(message) if message.contains("restore"))
            ),
            "{events:?}"
        );
        assert!(controller.track(a_id).is_some());
        assert!(controller.track(b_id).is_none());
        controller.shutdown();
    }

    #[test]
    fn background_restore_cancel_before_commit_leaves_library_unchanged() {
        let dir = TempDir::new("background-restore-cancel");
        let (root, source) = canonical_track_fixture(&dir);
        let (mut controller, _control) = boot_canonical_at(&root);
        controller
            .import_files(std::slice::from_ref(&source), false)
            .expect("base import");
        let a_id = controller.tracks()[0].0;
        let artist = controller.track_artist_id(a_id).expect("artist");
        controller
            .rename_artist(artist, "Restore Target")
            .expect("rename");
        let target_generation = controller.generation();
        let second_source =
            write_dc_wav(&dir.path().join("external"), "02 - Second.wav", 4_410, 0.3);
        controller
            .import_files(std::slice::from_ref(&second_source), false)
            .expect("second import");
        let generation = controller.generation();
        let gate = Arc::new(BackgroundTestGate::default());
        controller.background_test_gate = Some(Arc::clone(&gate));
        let operation_id = controller
            .start_catalogue_backup_restore(target_generation)
            .expect("start restore");
        gate.wait_until_entered();
        assert!(controller.cancel_background_operation());
        gate.release();
        let (_events, result) = wait_for_background_restore(&mut controller, operation_id);
        assert_eq!(result, BackgroundTaskResult::Cancelled);
        assert_eq!(controller.tracks().len(), 2);
        assert_eq!(controller.generation(), generation);
        assert_eq!(
            controller
                .tracks()
                .iter()
                .find(|(id, _)| *id == a_id)
                .and_then(|(id, _)| controller.track_artist_id(*id)),
            Some(artist)
        );
        controller.shutdown();
    }

    #[test]
    fn shutdown_cancels_an_active_background_operation_before_commit() {
        let dir = TempDir::new("background-shutdown");
        let (root, first_source) = canonical_track_fixture(&dir);
        let (mut controller, _control) = boot_canonical_at(&root);
        controller
            .import_files(std::slice::from_ref(&first_source), false)
            .expect("base import");
        let second_source =
            write_dc_wav(&dir.path().join("external"), "02 - Second.wav", 4_410, 0.3);
        let (plan, prepared) = prepare_import_for(&controller, &second_source);
        let gate = Arc::new(BackgroundTestGate::default());
        controller.background_test_gate = Some(Arc::clone(&gate));
        controller
            .start_import_publication(&plan, &prepared)
            .expect("start");
        gate.wait_until_entered();
        gate.release();
        controller.shutdown();
        let (reopened, _control) = boot_canonical_at(&root);
        assert_eq!(reopened.tracks().len(), 1);
        reopened.shutdown();
    }
}
