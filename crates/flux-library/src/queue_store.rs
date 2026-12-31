//! Versioned, atomic persistence for a user-managed playback queue.
//!
//! The queue is deliberately a separate file from the track catalogue and
//! from audio tags. The caller chooses the path (the application derives
//! one per active library), so this module stays independent of
//! `flux-platform` and of app-data policy.
//!
//! Loading validates the whole file before accepting anything. A malformed
//! or unreadable file is an error, never an empty queue, and this module
//! never writes during load. The current schema requires the `entries`
//! collection; older files may omit only the later optional `auto_library`
//! and `playback` fields. Saving uses a sibling temporary file, a file sync,
//! and an atomic replacement of the old queue file.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use flux_core::{Queue, QueueEntry, QueueEntryId, RepeatMode, TrackId};
use serde::{Deserialize, Serialize};

use crate::write_atomic;

/// Queue-file schema version this build writes.
pub const QUEUE_SCHEMA_VERSION: u32 = 2;
/// Oldest queue-file schema still accepted for migration.
pub const QUEUE_MIN_READABLE_SCHEMA_VERSION: u32 = 1;

/// The result of loading a queue file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedQueue {
    /// The validated queue.
    pub queue: Queue,
    /// Whether this queue is still the automatically library-derived queue
    /// (and may receive newly scanned tracks) rather than a queue the user
    /// has structurally edited.
    pub auto_library: bool,
    /// Last persisted playback mode and position, when present.
    pub playback: Option<PersistedPlaybackState>,
    /// Library identity declared by schema 2; `None` for schema 1 or an
    /// unbound compatibility file.
    pub library_id: Option<String>,
}

/// Minimum playback state persisted with the queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PersistedPlaybackState {
    /// Repeat mode.
    pub repeat_mode: RepeatMode,
    /// Whether shuffle traversal was active.
    pub shuffle: bool,
    /// Whether playback was active at save time.
    pub was_playing: bool,
    /// Current engine position in milliseconds.
    pub position_ms: u64,
}

/// A versioned queue file at a caller-supplied path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueStore {
    path: PathBuf,
}

impl QueueStore {
    /// Creates a queue store handle for `path`. Nothing is read or written
    /// until [`load`](Self::load) or [`save`](Self::save) is called.
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// The queue file path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Loads the queue, or `None` when the file does not exist.
    ///
    /// The file is only read. On any schema/content error the original
    /// bytes are left untouched.
    ///
    /// # Errors
    ///
    /// [`QueueStoreError`] for I/O failures, malformed JSON, unsupported
    /// versions, or invalid entry identity/selection data.
    pub fn load(&self) -> Result<Option<LoadedQueue>, QueueStoreError> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(QueueStoreError::Io(error)),
        };
        let file: QueueFile = serde_json::from_slice(&bytes).map_err(QueueStoreError::Malformed)?;
        if !(QUEUE_MIN_READABLE_SCHEMA_VERSION..=QUEUE_SCHEMA_VERSION).contains(&file.version) {
            return Err(QueueStoreError::UnsupportedVersion {
                found: file.version,
                supported: QUEUE_SCHEMA_VERSION,
            });
        }
        if let Some(library_id) = file.library_id.as_deref()
            && !valid_library_binding(library_id)
        {
            return Err(QueueStoreError::Invalid(
                "library_id must be a non-empty printable identifier".to_owned(),
            ));
        }
        let entries: Vec<QueueEntry> = file
            .entries
            .into_iter()
            .map(|entry| QueueEntry::new(QueueEntryId::new(entry.id), TrackId::new(entry.track_id)))
            .collect();
        let current = file.current_entry_id.map(QueueEntryId::new);
        let queue = Queue::from_entries(entries, file.next_entry_id, current).ok_or_else(|| {
            QueueStoreError::Invalid(
                "entry IDs, counter, or current-entry selection are inconsistent".to_owned(),
            )
        })?;
        let playback = file.playback.map(PersistedPlaybackState::from);
        Ok(Some(LoadedQueue {
            queue,
            auto_library: file.auto_library,
            playback,
            library_id: file.library_id,
        }))
    }

    /// Atomically writes the queue, replacing any previous queue file.
    ///
    /// # Errors
    ///
    /// [`QueueStoreError::Io`] when the file cannot be written, synced, or
    /// replaced. A failed save leaves the previous queue file in place.
    pub fn save(&self, queue: &Queue, auto_library: bool) -> Result<(), QueueStoreError> {
        self.save_with_state(queue, auto_library, None)
    }

    /// Atomically writes the queue and optional playback state.
    pub fn save_with_state(
        &self,
        queue: &Queue,
        auto_library: bool,
        playback: Option<PersistedPlaybackState>,
    ) -> Result<(), QueueStoreError> {
        self.save_with_state_for_library(queue, auto_library, playback, None)
    }

    /// Atomically writes the queue with an explicit owning library identity.
    pub fn save_with_state_for_library(
        &self,
        queue: &Queue,
        auto_library: bool,
        playback: Option<PersistedPlaybackState>,
        library_id: Option<&str>,
    ) -> Result<(), QueueStoreError> {
        if let Some(library_id) = library_id
            && !valid_library_binding(library_id)
        {
            return Err(QueueStoreError::Invalid(
                "library_id must be a non-empty printable identifier".to_owned(),
            ));
        }
        let file = QueueFile {
            version: QUEUE_SCHEMA_VERSION,
            library_id: library_id.map(str::to_owned),
            next_entry_id: queue.next_entry_id(),
            current_entry_id: queue.current_entry_id().map(QueueEntryId::get),
            auto_library,
            entries: queue
                .entries()
                .iter()
                .map(|entry| QueueEntryRecord {
                    id: entry.id().get(),
                    track_id: entry.track().get(),
                })
                .collect(),
            playback: playback.map(PersistedPlaybackRecord::from),
        };
        let bytes = serde_json::to_vec_pretty(&file).map_err(QueueStoreError::Serialize)?;

        let parent = self.path.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)?;
        write_atomic(&self.path, &bytes).map_err(QueueStoreError::Io)
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct QueueFile {
    version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    library_id: Option<String>,
    next_entry_id: u64,
    #[serde(default)]
    current_entry_id: Option<u64>,
    /// True while the queue is still the library-derived default and may
    /// receive tracks added by later scans.
    #[serde(default)]
    auto_library: bool,
    entries: Vec<QueueEntryRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    playback: Option<PersistedPlaybackRecord>,
}

fn valid_library_binding(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_graphic() && byte != b'"' && byte != b'\\')
}

#[derive(Debug, Serialize, Deserialize)]
struct QueueEntryRecord {
    id: u64,
    track_id: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct PersistedPlaybackRecord {
    #[serde(default)]
    repeat_mode: u8,
    #[serde(default)]
    shuffle: bool,
    #[serde(default)]
    was_playing: bool,
    #[serde(default)]
    position_ms: u64,
}

impl From<PersistedPlaybackState> for PersistedPlaybackRecord {
    fn from(state: PersistedPlaybackState) -> Self {
        Self {
            repeat_mode: match state.repeat_mode {
                RepeatMode::Off => 0,
                RepeatMode::All => 1,
                RepeatMode::One => 2,
            },
            shuffle: state.shuffle,
            was_playing: state.was_playing,
            position_ms: state.position_ms,
        }
    }
}

impl From<PersistedPlaybackRecord> for PersistedPlaybackState {
    fn from(state: PersistedPlaybackRecord) -> Self {
        Self {
            repeat_mode: match state.repeat_mode {
                1 => RepeatMode::All,
                2 => RepeatMode::One,
                _ => RepeatMode::Off,
            },
            shuffle: state.shuffle,
            was_playing: state.was_playing,
            position_ms: state.position_ms,
        }
    }
}

/// Errors produced while loading or saving a queue file.
#[derive(Debug)]
pub enum QueueStoreError {
    /// The queue file could not be read or written.
    Io(std::io::Error),
    /// The file is not valid JSON of the expected shape.
    Malformed(serde_json::Error),
    /// The file could not be serialized (practically unreachable).
    Serialize(serde_json::Error),
    /// The file uses an unsupported schema version.
    UnsupportedVersion {
        /// Version found in the file.
        found: u32,
        /// Version this build supports.
        supported: u32,
    },
    /// The file parsed but violates queue invariants.
    Invalid(String),
}

impl fmt::Display for QueueStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "could not access the queue file: {error}"),
            Self::Malformed(error) => write!(f, "the queue file is malformed: {error}"),
            Self::Serialize(error) => write!(f, "could not serialize the queue: {error}"),
            Self::UnsupportedVersion { found, supported } => write!(
                f,
                "the queue file uses unsupported schema version {found} \
                 (this build supports {supported})"
            ),
            Self::Invalid(reason) => write!(f, "invalid queue file: {reason}"),
        }
    }
}

impl std::error::Error for QueueStoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Malformed(error) | Self::Serialize(error) => Some(error),
            Self::UnsupportedVersion { .. } | Self::Invalid(_) => None,
        }
    }
}

impl From<std::io::Error> for QueueStoreError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use flux_core::{Queue, RepeatMode, TrackId};

    use super::{QUEUE_SCHEMA_VERSION, QueueStore, QueueStoreError};
    use crate::test_support::TempDir;

    fn queue_with_duplicates() -> Queue {
        let mut queue = Queue::new();
        let first = queue.push(TrackId::new(10));
        queue.push(TrackId::new(20));
        let last = queue.push(TrackId::new(10));
        queue.set_current_entry(last).expect("current");
        assert_ne!(first, last);
        queue
    }

    #[test]
    fn round_trip_preserves_duplicates_order_selection_and_counter() {
        let dir = TempDir::new("queue-round-trip");
        let path = dir.path().join("queue.json");
        let store = QueueStore::new(&path);
        let queue = queue_with_duplicates();
        let next = queue.next_entry_id();
        store.save(&queue, true).expect("save");

        let loaded = store.load().expect("load").expect("file exists");
        assert_eq!(loaded.queue, queue);
        assert!(loaded.auto_library);
        assert_eq!(loaded.queue.next_entry_id(), next);
        assert_eq!(
            loaded.queue.current_entry_id(),
            queue.current_entry_id(),
            "selection survives"
        );
        assert_eq!(loaded.queue.len(), 3, "duplicate tracks stay distinct");
        assert!(!path.with_extension("json.tmp").exists());
    }

    #[test]
    fn playback_state_round_trips_and_old_files_remain_readable() {
        let dir = TempDir::new("queue-playback-state");
        let path = dir.path().join("queue.json");
        let store = QueueStore::new(&path);
        let queue = queue_with_duplicates();
        let state = super::PersistedPlaybackState {
            repeat_mode: RepeatMode::All,
            shuffle: true,
            was_playing: true,
            position_ms: 42_500,
        };
        store
            .save_with_state(&queue, false, Some(state))
            .expect("save state");
        let loaded = store.load().expect("load").expect("exists");
        assert_eq!(loaded.playback, Some(state));

        fs::write(
            &path,
            r#"{"version":1,"next_entry_id":2,"current_entry_id":1,"entries":[{"id":1,"track_id":10}]}"#,
        )
        .expect("old fixture");
        let old = store.load().expect("old load").expect("exists");
        assert_eq!(old.playback, None);
    }

    #[test]
    fn library_identity_round_trips_and_unbound_v1_remains_readable() {
        let dir = TempDir::new("queue-library-identity");
        let path = dir.path().join("queue.json");
        let store = QueueStore::new(&path);
        let queue = queue_with_duplicates();
        store
            .save_with_state_for_library(&queue, false, None, Some("library-a"))
            .expect("bound save");
        let loaded = store.load().expect("load").expect("exists");
        assert_eq!(loaded.library_id.as_deref(), Some("library-a"));

        fs::write(
            &path,
            r#"{"version":1,"next_entry_id":2,"current_entry_id":1,"entries":[{"id":1,"track_id":10}]}"#,
        )
        .expect("legacy fixture");
        let legacy = store.load().expect("legacy loads").expect("exists");
        assert_eq!(legacy.library_id, None);
        assert_eq!(legacy.queue.len(), 1);

        fs::write(
            &path,
            r#"{"version":2,"library_id":"bad id","next_entry_id":1,"current_entry_id":null,"entries":[]}"#,
        )
        .expect("invalid binding fixture");
        assert!(store.load().is_err());
    }

    #[test]
    fn missing_file_is_none_not_an_empty_queue() {
        let dir = TempDir::new("queue-missing");
        let store = QueueStore::new(dir.path().join("queue.json"));
        assert!(store.load().expect("missing is fine").is_none());
    }

    #[test]
    fn unsupported_schema_version_is_rejected_without_rewriting() {
        let dir = TempDir::new("queue-version");
        let path = dir.path().join("queue.json");
        let original = br#"{"version":999,"next_entry_id":1,"current_entry_id":null,"entries":[]}"#;
        fs::write(&path, original).expect("fixture");
        let error = QueueStore::new(&path).load().expect_err("future schema");
        assert!(matches!(
            error,
            QueueStoreError::UnsupportedVersion { found: 999, .. }
        ));
        assert_eq!(fs::read(&path).expect("preserved"), original.as_slice());
    }

    #[test]
    fn malformed_and_invalid_files_are_errors_and_are_not_rewritten() {
        let dir = TempDir::new("queue-malformed");
        let path = dir.path().join("queue.json");
        let original = b"not json at all";
        fs::write(&path, original).expect("fixture");
        let store = QueueStore::new(&path);
        assert!(store.load().is_err());
        assert_eq!(fs::read(&path).expect("preserved"), original);

        let invalid = serde_json::json!({
            "version": QUEUE_SCHEMA_VERSION,
            "next_entry_id": 2,
            "current_entry_id": 1,
            "entries": [
                {"id": 1, "track_id": 10},
                {"id": 1, "track_id": 20}
            ]
        })
        .to_string();
        fs::write(&path, &invalid).expect("fixture");
        assert!(store.load().is_err(), "duplicate entry IDs are invalid");
        assert_eq!(fs::read(&path).expect("preserved"), invalid.as_bytes());
    }

    #[test]
    fn required_collections_and_entry_fields_fail_closed_without_rewriting() {
        let dir = TempDir::new("queue-required-fields");
        let path = dir.path().join("queue.json");
        let store = QueueStore::new(&path);
        let cases = [
            (
                "missing entries",
                serde_json::json!({
                    "version": QUEUE_SCHEMA_VERSION,
                    "next_entry_id": 1,
                    "current_entry_id": null
                }),
            ),
            (
                "wrong entries type",
                serde_json::json!({
                    "version": QUEUE_SCHEMA_VERSION,
                    "next_entry_id": 1,
                    "current_entry_id": null,
                    "entries": {}
                }),
            ),
            (
                "missing next_entry_id",
                serde_json::json!({
                    "version": QUEUE_SCHEMA_VERSION,
                    "current_entry_id": null,
                    "entries": []
                }),
            ),
            (
                "missing entry id",
                serde_json::json!({
                    "version": QUEUE_SCHEMA_VERSION,
                    "next_entry_id": 2,
                    "current_entry_id": 1,
                    "entries": [{"track_id": 10}]
                }),
            ),
            (
                "missing entry track_id",
                serde_json::json!({
                    "version": QUEUE_SCHEMA_VERSION,
                    "next_entry_id": 2,
                    "current_entry_id": 1,
                    "entries": [{"id": 1}]
                }),
            ),
            (
                "wrong entry id type",
                serde_json::json!({
                    "version": QUEUE_SCHEMA_VERSION,
                    "next_entry_id": 2,
                    "current_entry_id": 1,
                    "entries": [{"id": "one", "track_id": 10}]
                }),
            ),
            (
                "future schema",
                serde_json::json!({
                    "version": QUEUE_SCHEMA_VERSION + 1,
                    "next_entry_id": 1,
                    "current_entry_id": null,
                    "entries": []
                }),
            ),
        ];
        for (name, value) in cases {
            let bytes = serde_json::to_vec_pretty(&value).expect("fixture bytes");
            fs::write(&path, &bytes).expect("fixture");
            let error = store
                .load()
                .expect_err(&format!("{name} must not load as a queue"));
            assert!(!error.to_string().is_empty(), "{name}: empty error");
            assert_eq!(
                fs::read(&path).expect("preserved"),
                bytes,
                "{name}: failed load rewrote the queue file"
            );
        }
    }

    #[test]
    fn load_rejects_bad_versions_counters_and_selection() {
        let dir = TempDir::new("queue-validation");
        let path = dir.path().join("queue.json");
        let store = QueueStore::new(&path);

        let bad_version = serde_json::json!({
            "version": 99, "next_entry_id": 1,
            "current_entry_id": null, "entries": []
        });
        fs::write(&path, bad_version.to_string()).expect("version");
        assert!(store.load().is_err());

        let bad_counter = serde_json::json!({
            "version": QUEUE_SCHEMA_VERSION, "next_entry_id": 1,
            "current_entry_id": 1,
            "entries": [{"id": 1, "track_id": 10}]
        });
        fs::write(&path, bad_counter.to_string()).expect("counter");
        assert!(store.load().is_err(), "counter must exceed all entry IDs");

        let bad_current = serde_json::json!({
            "version": QUEUE_SCHEMA_VERSION, "next_entry_id": 3,
            "current_entry_id": 2,
            "entries": [{"id": 1, "track_id": 10}]
        });
        fs::write(&path, bad_current.to_string()).expect("current");
        assert!(store.load().is_err(), "current must name an existing entry");

        let zero_track = serde_json::json!({
            "version": QUEUE_SCHEMA_VERSION, "next_entry_id": 2,
            "current_entry_id": 1,
            "entries": [{"id": 1, "track_id": 0}]
        });
        fs::write(&path, zero_track.to_string()).expect("track");
        assert!(store.load().is_err(), "track IDs start at 1");
    }

    #[test]
    fn save_replaces_an_existing_queue_and_cleans_the_temporary_file() {
        let dir = TempDir::new("queue-replace");
        let path = dir.path().join("queue.json");
        let store = QueueStore::new(&path);
        let mut first = Queue::new();
        first.push(TrackId::new(1));
        store.save(&first, false).expect("first");

        let mut second = Queue::new();
        second.push(TrackId::new(2));
        second.push(TrackId::new(3));
        store.save(&second, false).expect("second");
        let loaded = store.load().expect("load").expect("exists");
        assert_eq!(loaded.queue, second);
        assert!(!loaded.auto_library);
        assert!(!path.with_extension("json.tmp").exists());
        assert!(
            fs::read_dir(dir.path())
                .expect("read temp dir")
                .filter_map(Result::ok)
                .all(|entry| !entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("queue.json.tmp.")),
            "no shared-writer staging file remains"
        );
    }

    #[test]
    fn empty_queue_round_trips_with_preserved_counter() {
        let dir = TempDir::new("queue-empty");
        let path = dir.path().join("queue.json");
        let store = QueueStore::new(&path);
        let mut queue = Queue::new();
        queue.push(TrackId::new(1));
        queue.clear();
        let next = queue.next_entry_id();
        store.save(&queue, true).expect("save");
        let loaded = store.load().expect("load").expect("exists").queue;
        assert!(loaded.is_empty());
        assert_eq!(loaded.current_entry_id(), None);
        assert_eq!(loaded.next_entry_id(), next);
    }
}
