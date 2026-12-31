//! Review-first import planning and execution for portable and canonical
//! libraries.
//!
//! The import manager is deliberately split into three phases:
//!
//! 1. [`prepare_import_plan`] discovers files and infers candidate metadata
//!    only from filenames/directories without touching the active library.
//!    Audio tags never supply canonical title, artist, album or lyrics
//!    metadata. Embedded pictures may be extracted read-only as a bounded
//!    artwork suggestion for review. It produces editable
//!    [`ImportCandidate`]s, duplicate/conflict hints, and issues.
//! 2. [`prepare_import_files`] performs the potentially slow copy phase in
//!    the background, with cooperative cancellation. It creates no
//!    catalogue entries.
//! 3. [`Controller::apply_import_plan`] inserts/updates tracks through the
//!    existing library. Canonical changes, including proposed artists and
//!    approved metadata updates, publish in one transaction.
//!
//! A cancelled or failed copy phase therefore cannot leave a catalogue
//! record pointing at an incomplete file. Reviewed imports never rewrite
//! audio tags; user edits become sparse Flux overrides.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use flux_core::{ArtistId, Track, TrackId, TrackSource};
use flux_library::portable::{FLUX_DIR_NAME, sync_library_to_portable_store};
use flux_library::{MetadataOverrides, PortableStore, is_supported_audio_path};

use crate::{AlbumId, Controller, ControllerEvent, ImportIssue, ReleaseType, StorageMode};

/// How the selected files will reach the portable library.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ImportStorage {
    /// Keep sources in place. Only files already inside the library root
    /// can be referenced safely by the current portable path model.
    Reference,
    /// Copy external sources into the library root, preserving originals.
    #[default]
    Copy,
}

impl ImportStorage {
    /// Human label for review screens.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Reference => "Reference existing files",
            Self::Copy => "Copy into the library",
        }
    }
}

/// Coarse stage of an import operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ImportStage {
    /// Nothing has started.
    #[default]
    Idle,
    /// Walking the selected files/folders.
    Discovering,
    /// Reading audio metadata one file at a time.
    ReadingMetadata,
    /// Comparing paths, fingerprints, and metadata with the catalogue.
    DetectingDuplicates,
    /// Copying selected files (no catalogue changes yet).
    Copying,
    /// Applying reviewed records and publishing the catalogue.
    WritingCatalogue,
    /// Everything requested completed.
    Completed,
    /// The user cancelled a scan/copy phase.
    Cancelled,
    /// A fatal planning/apply error stopped the operation.
    Failed,
}

/// State of one candidate during scanning/copying/applying.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ImportItemState {
    /// Not started.
    #[default]
    Pending,
    /// Metadata is being read.
    Scanning,
    /// Scanned and ready for review.
    Ready,
    /// Copying or inserting.
    Importing,
    /// Imported/updated successfully.
    Imported,
    /// Deliberately skipped.
    Skipped,
    /// Failed; the reason is in the progress/result item.
    Failed,
}

/// Background progress update shared with the GUI.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ImportProgress {
    /// Current stage.
    pub stage: ImportStage,
    /// Completed units for the current stage.
    pub done: usize,
    /// Total units, or zero when not measurable.
    pub total: usize,
    /// Human status line.
    pub message: String,
    /// Per-candidate state, indexed by plan candidate order.
    pub items: Vec<ImportItemState>,
}

/// Why a candidate resembles something already in the library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CandidateStatus {
    /// No path/content/metadata conflict found.
    New,
    /// The exact same path is already in this library.
    ExistingPath(TrackId),
    /// Different path, but the file content fingerprint and size match.
    SameContent {
        /// Existing catalogue track, when the match is against the store.
        track_id: Option<TrackId>,
        /// Another selected source with the same content, if any.
        other_source: Option<PathBuf>,
    },
    /// Different audio, but title/artist/album match an existing track.
    SimilarMetadata(TrackId),
    /// Same title as an existing track, but the audio differs.
    SameTitleDifferentAudio(TrackId),
    /// Size/duration/title agree but the fingerprint differs; treat as uncertain.
    ProbableAudio(TrackId),
    /// Several existing tracks have the same audio fingerprint.
    AmbiguousAudio(Vec<TrackId>),
}

impl CandidateStatus {
    /// Whether the status blocks a new duplicate catalogue entry.
    #[must_use]
    pub fn is_exact_path(&self) -> bool {
        matches!(self, Self::ExistingPath(_))
    }

    /// Whether this is an exact audio duplicate with a unique existing match.
    #[must_use]
    pub fn is_exact_audio(&self) -> bool {
        matches!(self, Self::ExistingPath(_))
            || matches!(
                self,
                Self::SameContent {
                    track_id: Some(_),
                    ..
                }
            )
    }

    /// Stable track ID associated with a unique existing match.
    #[must_use]
    pub fn matched_track(&self) -> Option<TrackId> {
        match self {
            Self::ExistingPath(id)
            | Self::SimilarMetadata(id)
            | Self::SameTitleDifferentAudio(id)
            | Self::ProbableAudio(id) => Some(*id),
            Self::SameContent { track_id, .. } => *track_id,
            Self::New | Self::AmbiguousAudio(_) => None,
        }
    }

    /// Whether any conflict evidence exists.
    #[must_use]
    pub fn has_conflict(&self) -> bool {
        !matches!(self, Self::New)
    }

    /// Whether an incoming file can be deliberately imported separately.
    #[must_use]
    pub fn can_import_separately(&self) -> bool {
        !self.is_exact_path()
    }

    /// Whether approved incoming metadata can update a unique exact-audio match.
    #[must_use]
    pub fn can_update_metadata(&self) -> bool {
        self.is_exact_audio() && self.matched_track().is_some()
    }
}

/// What the user chose for one reviewed candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportDecision {
    /// Add a new catalogue record with a new TrackId.
    ImportNew,
    /// Apply approved incoming metadata to a unique exact-audio match,
    /// preserving its TrackId, audio and physical owner.
    UpdateExisting,
    /// Do nothing for this candidate.
    Skip,
}

/// Fixed existing-album context for an import workflow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportAlbumTarget {
    /// Stable destination AlbumId.
    pub album_id: AlbumId,
    /// Current album owner and required physical track owner.
    pub owner_artist_id: ArtistId,
    /// Owner display name captured for review.
    pub owner_name: String,
    /// Album title.
    pub title: String,
    /// Release type.
    pub release_type: ReleaseType,
    /// Cover file name snapshot.
    pub cover: Option<String>,
    /// Existing order snapshot; imports append after it.
    pub track_order: Vec<TrackId>,
    /// Catalogue generation at target capture.
    pub generation: u64,
}

/// Where one reviewed metadata value came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetadataSource {
    /// Parsed from the audio filename.
    Filename,
    /// Inferred from the containing folder or its parent.
    Folder,
    /// Carried over from an existing canonical Track.
    ExistingLibrary,
    /// Read from a same-stem LRC/TXT sidecar.
    SidecarLyrics,
    /// Read from a local image sidecar.
    SidecarArtwork,
    /// Extracted from an embedded audio picture as a review suggestion.
    EmbeddedArtwork,
    /// Changed by the user during review.
    Manual,
    /// Safe placeholder rather than discovered information.
    Fallback,
}

impl MetadataSource {
    /// Compact review label.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Filename => "filename",
            Self::Folder => "folder",
            Self::ExistingLibrary => "existing library",
            Self::SidecarLyrics => "lyrics sidecar",
            Self::SidecarArtwork => "artwork sidecar",
            Self::EmbeddedArtwork => "embedded artwork",
            Self::Manual => "manual review",
            Self::Fallback => "fallback",
        }
    }
}

/// Inspectable provenance for the editable material in one import candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataProvenance {
    /// Title source.
    pub title: MetadataSource,
    /// Artist source.
    pub artist: MetadataSource,
    /// Album source, when an Album is proposed.
    pub album: Option<MetadataSource>,
    /// Track-number source, when known.
    pub track_number: Option<MetadataSource>,
    /// Disc-number source, when known.
    pub disc_number: Option<MetadataSource>,
    /// Lyrics source, when attached.
    pub lyrics: Option<MetadataSource>,
    /// Track-artwork source, when attached.
    pub artwork: Option<MetadataSource>,
    /// Album-artwork source, when attached.
    pub album_artwork: Option<MetadataSource>,
}

impl Default for MetadataProvenance {
    fn default() -> Self {
        Self {
            title: MetadataSource::Filename,
            artist: MetadataSource::Fallback,
            album: None,
            track_number: None,
            disc_number: None,
            lyrics: None,
            artwork: None,
            album_artwork: None,
        }
    }
}

impl MetadataProvenance {
    /// Human-readable one-line summary for review surfaces.
    #[must_use]
    pub fn summary(&self) -> String {
        let mut fields = vec![
            format!("title {}", self.title.label()),
            format!("artist {}", self.artist.label()),
        ];
        if let Some(source) = self.album {
            fields.push(format!("album {}", source.label()));
        }
        if let Some(source) = self.track_number {
            fields.push(format!("track {}", source.label()));
        }
        if let Some(source) = self.disc_number {
            fields.push(format!("disc {}", source.label()));
        }
        if let Some(source) = self.lyrics {
            fields.push(format!("lyrics {}", source.label()));
        }
        if let Some(source) = self.artwork {
            fields.push(format!("track art {}", source.label()));
        }
        if let Some(source) = self.album_artwork {
            fields.push(format!("album art {}", source.label()));
        }
        fields.join(" · ")
    }
}

/// One ordered credit in the import review.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportCredit {
    /// Existing stable artist, or `None` for a name that still needs resolution.
    pub artist_id: Option<ArtistId>,
    /// Display/name input used when no stable ID is selected.
    pub name: String,
    /// Presentation hint only; the canonical model stores ordered credits.
    pub featuring: bool,
}

impl ImportCredit {
    /// Constructs a credit.
    #[must_use]
    pub fn new(artist_id: Option<ArtistId>, name: impl Into<String>, featuring: bool) -> Self {
        Self {
            artist_id,
            name: name.into(),
            featuring,
        }
    }
}

/// Snapshot of the existing track that a reviewed conflict was compared with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExistingTrackMatch {
    /// Stable existing TrackId.
    pub track_id: TrackId,
    /// Album membership at review time.
    pub album_id: Option<AlbumId>,
    /// Existing title.
    pub title: String,
    /// Existing artist display name.
    pub artist_name: Option<String>,
    /// Existing album display name.
    pub album_title: Option<String>,
    /// Existing ordered credits, or the owner when credits were unavailable.
    pub credited_artist_ids: Vec<ArtistId>,
    /// Existing physical owner.
    pub owner_artist_id: Option<ArtistId>,
    /// Existing track number.
    pub track_number: Option<u32>,
    /// Existing disc number.
    pub disc_number: Option<u32>,
    /// Existing duration.
    pub duration_ms: Option<u64>,
    /// Existing managed audio path.
    pub audio_path: PathBuf,
    /// Existing managed audio fingerprint, when readable.
    pub fingerprint: Option<flux_library::canonical::ContentFingerprint>,
}

/// One scanned file in the import review.
#[derive(Debug, Clone)]
pub struct ImportCandidate {
    source_path: PathBuf,
    source_track: Track,
    file_size: u64,
    format: String,
    status: CandidateStatus,
    decision: ImportDecision,
    destination: Option<PathBuf>,
    storage_error: Option<String>,
    base_title: String,
    base_artist_name: Option<String>,
    base_album: Option<String>,
    base_track_number: Option<u32>,
    base_disc_number: Option<u32>,
    base_artist_id: Option<ArtistId>,
    title: String,
    artist_name: Option<String>,
    album: Option<String>,
    release_type: ReleaseType,
    track_number: Option<u32>,
    disc_number: Option<u32>,
    artist_id: Option<ArtistId>,
    credits: Vec<ImportCredit>,
    owner_index: usize,
    base_credits: Vec<ImportCredit>,
    base_release_type: ReleaseType,
    metadata_incomplete: bool,
    existing_match: Option<ExistingTrackMatch>,
    metadata_matches_existing: bool,
    source_fingerprint: Option<flux_library::canonical::ContentFingerprint>,
    artwork: Option<flux_library::canonical::CanonicalImportAsset>,
    album_artwork: Option<flux_library::canonical::CanonicalImportAsset>,
    artwork_cleared: bool,
    album_artwork_cleared: bool,
    /// Additional existing Artists to associate with the destination Album.
    album_participants: Vec<ArtistId>,
    lyrics: Option<String>,
    lyrics_source: Option<PathBuf>,
    provenance: MetadataProvenance,
    conflicts: Vec<String>,
    sidecar_notes: Vec<String>,
}

impl ImportCandidate {
    /// Source path selected by the user.
    #[must_use]
    pub fn source_path(&self) -> &Path {
        &self.source_path
    }

    /// The source metadata read from the file (fallbacks included).
    #[must_use]
    pub fn source_track(&self) -> &Track {
        &self.source_track
    }

    /// File size in bytes.
    #[must_use]
    pub fn file_size(&self) -> u64 {
        self.file_size
    }

    /// Short format label (for example `FLAC`).
    #[must_use]
    pub fn format(&self) -> &str {
        &self.format
    }

    /// Duplicate/conflict hint.
    #[must_use]
    pub fn status(&self) -> &CandidateStatus {
        &self.status
    }

    /// Existing track evidence used for this conflict, when unique.
    #[must_use]
    pub fn existing_match(&self) -> Option<&ExistingTrackMatch> {
        self.existing_match.as_ref()
    }

    /// Whether incoming metadata equals the matched existing metadata.
    #[must_use]
    pub fn metadata_matches_existing(&self) -> bool {
        self.metadata_matches_existing
    }

    /// Current decision.
    #[must_use]
    pub fn decision(&self) -> ImportDecision {
        self.decision
    }

    /// Planned destination for copy mode, or the in-place path for a file
    /// already inside the library. `None` means reference mode cannot safely
    /// represent this external source.
    #[must_use]
    pub fn destination(&self) -> Option<&Path> {
        self.destination.as_deref()
    }

    /// Why reference mode cannot represent this source, when applicable.
    #[must_use]
    pub fn storage_error(&self) -> Option<&str> {
        self.storage_error.as_deref()
    }

    /// Current reviewed title.
    #[must_use]
    pub fn title(&self) -> &str {
        &self.title
    }

    /// Current reviewed artist display name.
    #[must_use]
    pub fn artist_name(&self) -> Option<&str> {
        self.artist_name.as_deref()
    }

    /// Current reviewed album.
    #[must_use]
    pub fn album(&self) -> Option<&str> {
        self.album.as_deref()
    }

    /// Release type proposed for a newly created Album. Existing Album
    /// membership keeps its stored type.
    #[must_use]
    pub fn release_type(&self) -> ReleaseType {
        self.release_type
    }

    /// Sets the release type for a newly created Album.
    pub fn set_release_type(&mut self, kind: ReleaseType) {
        self.release_type = kind;
    }

    /// Current reviewed track number.
    #[must_use]
    pub fn track_number(&self) -> Option<u32> {
        self.track_number
    }

    /// Current reviewed disc number.
    #[must_use]
    pub fn disc_number(&self) -> Option<u32> {
        self.disc_number
    }

    /// Selected stable artist identity, if any.
    #[must_use]
    pub fn artist_id(&self) -> Option<ArtistId> {
        self.artist_id
    }

    /// Additional Album participants selected during review.
    #[must_use]
    pub fn album_participants(&self) -> &[ArtistId] {
        &self.album_participants
    }

    /// Adds an existing Artist to the Album participant set.
    pub fn add_album_participant(&mut self, artist: ArtistId) {
        if !self.album_participants.contains(&artist) {
            self.album_participants.push(artist);
        }
    }

    /// Removes an Artist from the additional Album participant set.
    pub fn remove_album_participant(&mut self, artist: ArtistId) {
        self.album_participants
            .retain(|candidate| *candidate != artist);
    }

    /// Clears additional Album participant selections.
    pub fn clear_album_participants(&mut self) {
        self.album_participants.clear();
    }

    /// Ordered credits currently under review.
    #[must_use]
    pub fn credits(&self) -> &[ImportCredit] {
        &self.credits
    }

    /// Index of the physical owner inside [`credits`](Self::credits).
    #[must_use]
    pub fn owner_index(&self) -> usize {
        self.owner_index
    }

    /// Adds an ordered credit. The first credit becomes the default owner when
    /// there was no valid owner index.
    pub fn add_credit(&mut self, credit: ImportCredit) {
        if self.credits.is_empty() {
            self.owner_index = 0;
        }
        self.credits.push(credit);
    }

    /// Removes one credit. Refuses to remove the physical owner.
    pub fn remove_credit(&mut self, index: usize) -> bool {
        if index >= self.credits.len() || index == self.owner_index || self.credits.len() == 1 {
            return false;
        }
        self.credits.remove(index);
        if index < self.owner_index {
            self.owner_index -= 1;
        }
        self.sync_owner_fields();
        true
    }

    /// Moves a credit up or down while preserving the owner by identity.
    pub fn move_credit(&mut self, index: usize, delta: isize) -> bool {
        if index >= self.credits.len() {
            return false;
        }
        let target = index as isize + delta;
        if target < 0 || target as usize >= self.credits.len() {
            return false;
        }
        let target = target as usize;
        self.credits.swap(index, target);
        if self.owner_index == index {
            self.owner_index = target;
        } else if self.owner_index == target {
            self.owner_index = index;
        }
        self.sync_owner_fields();
        true
    }

    fn sync_owner_fields(&mut self) {
        if let Some(credit) = self.credits.get(self.owner_index) {
            self.artist_name = Some(credit.name.clone());
            self.artist_id = credit.artist_id;
        }
    }

    /// Selects a credit as the physical owner. The list must remain non-empty;
    /// invalid indexes are ignored.
    pub fn set_owner_index(&mut self, index: usize) -> bool {
        if index >= self.credits.len() {
            return false;
        }
        self.owner_index = index;
        self.artist_name = Some(self.credits[index].name.clone());
        self.artist_id = self.credits[index].artist_id;
        self.provenance.artist = MetadataSource::Manual;
        true
    }

    /// Replaces the ordered credits and the physical-owner index.
    ///
    /// Used by draft recovery to reapply a reviewed credit list exactly. An
    /// empty list is rejected so a candidate can never lose its required owner;
    /// the index is clamped to the last credit.
    pub fn set_credits(&mut self, credits: Vec<ImportCredit>, owner_index: usize) -> bool {
        if credits.is_empty() {
            return false;
        }
        self.credits = credits;
        self.owner_index = owner_index.min(self.credits.len() - 1);
        self.sync_owner_fields();
        self.provenance.artist = MetadataSource::Manual;
        true
    }

    /// Updates the credit at `index` to an existing stable artist.
    pub fn set_credit_artist(&mut self, index: usize, artist_id: ArtistId, name: String) {
        if let Some(credit) = self.credits.get_mut(index) {
            credit.artist_id = Some(artist_id);
            credit.name = name;
            if index == self.owner_index {
                self.artist_id = Some(artist_id);
                self.artist_name = Some(self.credits[index].name.clone());
                self.provenance.artist = MetadataSource::Manual;
            }
        }
    }

    /// First validation problem that must block canonical confirmation.
    #[must_use]
    pub fn validation_error(&self) -> Option<String> {
        if self.title.trim().is_empty() {
            return Some("Track title is required.".to_owned());
        }
        if self.credits.is_empty() {
            return Some("At least one credited artist is required.".to_owned());
        }
        if self.owner_index >= self.credits.len() {
            return Some("Select a physical owner from the credited artists.".to_owned());
        }
        if self.album.is_none() && self.album_artwork.is_some() {
            return Some("Album artwork requires an Album title or existing Album.".to_owned());
        }
        let mut ids = HashSet::new();
        let mut names = HashSet::new();
        for credit in &self.credits {
            if let Some(id) = credit.artist_id {
                if !ids.insert(id) {
                    return Some("The same artist cannot appear twice in the credits.".to_owned());
                }
            } else {
                let name = credit.name.trim();
                if name.is_empty() {
                    return Some("Every credit needs a name or an existing artist.".to_owned());
                }
                if !names.insert(name.to_lowercase()) {
                    return Some(
                        "The same artist name cannot appear twice; select identities explicitly."
                            .to_owned(),
                    );
                }
            }
        }
        None
    }

    /// Whether source metadata was incomplete.
    #[must_use]
    pub fn metadata_incomplete(&self) -> bool {
        self.metadata_incomplete
    }

    /// Inspectable metadata provenance.
    #[must_use]
    pub fn provenance(&self) -> &MetadataProvenance {
        &self.provenance
    }

    /// Conflicting evidence found during discovery or existing-entity matching.
    #[must_use]
    pub fn conflicts(&self) -> &[String] {
        &self.conflicts
    }

    /// Informational notes about discovered sidecar files.
    #[must_use]
    pub fn sidecar_notes(&self) -> &[String] {
        &self.sidecar_notes
    }

    /// Local lyrics sidecar used for the current proposal, when applicable.
    #[must_use]
    pub fn lyrics_source_path(&self) -> Option<&Path> {
        self.lyrics_source.as_deref()
    }

    /// Whether any reviewed field differs from its source/base value.
    #[must_use]
    pub fn is_edited(&self) -> bool {
        self.title != self.base_title
            || self.artist_name != self.base_artist_name
            || self.album != self.base_album
            || self.release_type != self.base_release_type
            || self.track_number != self.base_track_number
            || self.disc_number != self.base_disc_number
            || self.artist_id != self.base_artist_id
            || self.owner_index != 0
            || self.credits != self.base_credits
            || (self.artwork.is_some()
                && self.provenance.artwork != Some(MetadataSource::SidecarArtwork))
            || (self.album_artwork.is_some()
                && self.provenance.album_artwork != Some(MetadataSource::SidecarArtwork))
            || (self.lyrics.is_some()
                && self.provenance.lyrics != Some(MetadataSource::SidecarLyrics))
    }

    /// Sets the reviewed title. An empty title means the display fallback.
    pub fn set_title(&mut self, title: impl Into<String>) {
        self.title = title.into();
        self.provenance.title = MetadataSource::Manual;
    }

    /// Sets the reviewed artist display name. The stable relationship is
    /// controlled separately with [`set_artist_id`](Self::set_artist_id).
    pub fn set_artist_name(&mut self, artist: Option<String>) {
        self.artist_name = artist
            .map(|artist| artist.trim().to_owned())
            .filter(|artist| !artist.is_empty());
        if let Some(credit) = self.credits.get_mut(self.owner_index) {
            credit.name = self
                .artist_name
                .clone()
                .unwrap_or_else(|| "Unknown Artist".to_owned());
            credit.artist_id = self.artist_id;
        }
        self.provenance.artist = MetadataSource::Manual;
    }

    /// Sets the reviewed album.
    pub fn set_album(&mut self, album: Option<String>) {
        let previous = self.album.clone();
        self.album = album
            .map(|album| album.trim().to_owned())
            .filter(|album| !album.is_empty());
        if self.album != previous
            && self.provenance.album_artwork == Some(MetadataSource::SidecarArtwork)
        {
            self.clear_album_artwork();
        }
        self.provenance.album = self.album.as_ref().map(|_| MetadataSource::Manual);
    }

    /// Optional Track artwork source selected for this candidate.
    #[must_use]
    pub fn artwork_path(&self) -> Option<&Path> {
        self.artwork.as_ref().map(|asset| asset.source.as_path())
    }

    /// Optional Album artwork source selected for this candidate.
    #[must_use]
    pub fn album_artwork_path(&self) -> Option<&Path> {
        self.album_artwork
            .as_ref()
            .map(|asset| asset.source.as_path())
    }

    /// Fingerprint captured when Track artwork was attached.
    #[must_use]
    pub fn artwork_fingerprint(&self) -> Option<flux_library::canonical::ContentFingerprint> {
        self.artwork.as_ref().map(|asset| asset.fingerprint)
    }

    /// Fingerprint captured when Album artwork was attached.
    #[must_use]
    pub fn album_artwork_fingerprint(&self) -> Option<flux_library::canonical::ContentFingerprint> {
        self.album_artwork.as_ref().map(|asset| asset.fingerprint)
    }

    /// Whether the user explicitly removed Track artwork during review.
    #[must_use]
    pub fn artwork_cleared(&self) -> bool {
        self.artwork_cleared
    }

    /// Whether the user explicitly removed Album artwork during review.
    #[must_use]
    pub fn album_artwork_cleared(&self) -> bool {
        self.album_artwork_cleared
    }

    /// Optional managed lyrics text attached during review.
    #[must_use]
    pub fn lyrics_text(&self) -> Option<&str> {
        self.lyrics.as_deref()
    }

    /// Attaches or replaces a Track artwork source, capturing its fingerprint.
    pub fn set_artwork(&mut self, source: &Path) -> Result<(), String> {
        self.set_artwork_with_source(source, MetadataSource::Manual)
    }

    fn set_artwork_with_source(
        &mut self,
        source: &Path,
        metadata_source: MetadataSource,
    ) -> Result<(), String> {
        let fingerprint = flux_library::canonical::ContentFingerprint::of_file(source)
            .map_err(|error| format!("Could not fingerprint track artwork: {error}"))?;
        self.artwork = Some(flux_library::canonical::CanonicalImportAsset {
            source: source.to_path_buf(),
            fingerprint,
        });
        self.provenance.artwork = Some(metadata_source);
        self.artwork_cleared = false;
        Ok(())
    }

    /// Removes the Track artwork selection.
    pub fn clear_artwork(&mut self) {
        self.artwork = None;
        self.provenance.artwork = None;
        self.artwork_cleared = true;
    }

    /// Attaches or replaces Album artwork, capturing its fingerprint.
    pub fn set_album_artwork(&mut self, source: &Path) -> Result<(), String> {
        self.set_album_artwork_with_source(source, MetadataSource::Manual)
    }

    fn set_album_artwork_with_source(
        &mut self,
        source: &Path,
        metadata_source: MetadataSource,
    ) -> Result<(), String> {
        let fingerprint = flux_library::canonical::ContentFingerprint::of_file(source)
            .map_err(|error| format!("Could not fingerprint album artwork: {error}"))?;
        self.album_artwork = Some(flux_library::canonical::CanonicalImportAsset {
            source: source.to_path_buf(),
            fingerprint,
        });
        self.provenance.album_artwork = Some(metadata_source);
        self.album_artwork_cleared = false;
        Ok(())
    }

    /// Removes the Album artwork selection.
    pub fn clear_album_artwork(&mut self) {
        self.album_artwork = None;
        self.provenance.album_artwork = None;
        self.album_artwork_cleared = true;
    }

    /// Sets or clears managed lyrics text for the imported track.
    pub fn set_lyrics_text(&mut self, lyrics: Option<String>) {
        self.lyrics = lyrics.filter(|text| !text.trim().is_empty());
        self.lyrics_source = None;
        self.provenance.lyrics = self.lyrics.as_ref().map(|_| MetadataSource::Manual);
    }

    /// Attaches validated lyrics discovered beside the source file.
    fn set_sidecar_lyrics(&mut self, source: PathBuf, lyrics: String) {
        self.lyrics = Some(lyrics).filter(|text| !text.trim().is_empty());
        self.lyrics_source = self.lyrics.as_ref().map(|_| source);
        self.provenance.lyrics = self.lyrics.as_ref().map(|_| MetadataSource::SidecarLyrics);
    }

    /// Sets the reviewed track number.
    pub fn set_track_number(&mut self, number: Option<u32>) {
        self.track_number = number;
        self.provenance.track_number = number.map(|_| MetadataSource::Manual);
    }

    /// Sets the reviewed disc number.
    pub fn set_disc_number(&mut self, number: Option<u32>) {
        self.disc_number = number;
        self.provenance.disc_number = number.map(|_| MetadataSource::Manual);
    }

    /// Selects an existing stable artist identity and optionally updates the
    /// display label shown by the review UI.
    pub fn set_artist_id(&mut self, artist_id: Option<ArtistId>, display_name: Option<String>) {
        self.artist_id = artist_id;
        if let Some(name) = display_name {
            self.set_artist_name(Some(name));
        } else if let Some(credit) = self.credits.get_mut(self.owner_index) {
            credit.artist_id = artist_id;
            self.artist_name = Some(credit.name.clone());
        }
        self.provenance.artist = MetadataSource::Manual;
    }

    /// Forces the fixed album target: owner, album title and owner credit.
    pub fn force_album_target(&mut self, target: &ImportAlbumTarget) {
        self.album = Some(target.title.clone());
        self.artist_name = Some(target.owner_name.clone());
        self.artist_id = Some(target.owner_artist_id);
        self.credits = vec![ImportCredit::new(
            Some(target.owner_artist_id),
            target.owner_name.clone(),
            false,
        )];
        self.owner_index = 0;
        self.base_album = Some(target.title.clone());
        self.base_artist_name = Some(target.owner_name.clone());
        self.base_artist_id = Some(target.owner_artist_id);
        self.base_credits = self.credits.clone();
        self.release_type = target.release_type;
        self.base_release_type = target.release_type;
        self.provenance.album = Some(MetadataSource::Manual);
        self.provenance.artist = MetadataSource::Manual;
    }

    /// Chooses what to do with this candidate.
    ///
    /// Exact-path duplicates can only be skipped or updated; they can never
    /// create a second catalogue owner for the same path. Metadata updates
    /// require a unique exact-audio match. Other conflicts can be skipped or
    /// imported separately after explicit review.
    pub fn set_decision(&mut self, decision: ImportDecision) {
        self.decision = match decision {
            ImportDecision::ImportNew if !self.status.can_import_separately() => {
                ImportDecision::Skip
            }
            ImportDecision::UpdateExisting if !self.status.can_update_metadata() => {
                ImportDecision::Skip
            }
            decision => decision,
        };
    }

    fn set_destination(&mut self, destination: Option<PathBuf>, storage_error: Option<String>) {
        self.destination = destination;
        self.storage_error = storage_error;
    }

    fn base_fields(&self) -> (&str, Option<&str>, Option<&str>, Option<u32>, Option<u32>) {
        (
            &self.base_title,
            self.base_artist_name.as_deref(),
            self.base_album.as_deref(),
            self.base_track_number,
            self.base_disc_number,
        )
    }
}

/// A complete review plan. Edits and decisions live here until commit.
#[derive(Debug, Clone)]
pub struct ImportPlan {
    /// Selected storage policy.
    pub storage: ImportStorage,
    /// Portable library destination root.
    pub library_root: PathBuf,
    /// Whether folder sources were scanned recursively.
    pub recursive: bool,
    /// Editable candidates in discovery order.
    pub candidates: Vec<ImportCandidate>,
    /// Per-path discovery/metadata issues.
    pub issues: Vec<ImportIssue>,
    /// True when a scan/copy phase was cancelled before completion.
    pub cancelled: bool,
    /// Canonical generation captured by the plan.
    pub generation: u64,
    /// Active library instance identity captured by the plan.
    pub library_session: u64,
    /// Existing catalogue path spellings, used for destination previews.
    existing_paths: Vec<PathBuf>,
    /// Fixed existing album target, when importing into an album.
    pub target_album: Option<ImportAlbumTarget>,
    /// Bounded temporary directory holding extracted embedded artwork.
    _temp_artwork: Arc<TempArtworkDir>,
}

impl ImportPlan {
    /// Changes storage policy and recomputes destination previews.
    pub fn set_storage(&mut self, storage: ImportStorage) {
        self.storage = storage;
        self.recompute_destinations();
    }

    /// Sets every unique exact-audio duplicate to update-existing metadata.
    pub fn bulk_update_existing(&mut self) {
        for candidate in &mut self.candidates {
            if candidate.status.can_update_metadata() && candidate.existing_match.is_some() {
                candidate.decision = ImportDecision::UpdateExisting;
            }
        }
    }

    /// Skips every candidate.
    pub fn bulk_skip(&mut self) {
        for candidate in &mut self.candidates {
            candidate.decision = ImportDecision::Skip;
        }
    }

    /// Imports every non-exact-path candidate separately and skips exact
    /// path duplicates unless they already opted into update-existing.
    pub fn bulk_import_separate(&mut self) {
        for candidate in &mut self.candidates {
            if candidate.status.is_exact_path() {
                if candidate.decision == ImportDecision::ImportNew {
                    candidate.decision = ImportDecision::Skip;
                }
            } else {
                candidate.decision = ImportDecision::ImportNew;
            }
        }
    }

    /// Applies one existing stable Artist as the physical owner to selected
    /// candidates while retaining their other ordered collaboration credits.
    pub fn apply_artist_to(&mut self, indices: &[usize], artist_id: ArtistId, name: &str) {
        for index in indices {
            let Some(candidate) = self.candidates.get_mut(*index) else {
                continue;
            };
            let owner_index = candidate
                .owner_index
                .min(candidate.credits.len().saturating_sub(1));
            if candidate.credits.is_empty() {
                candidate
                    .credits
                    .push(ImportCredit::new(Some(artist_id), name.to_owned(), false));
                candidate.owner_index = 0;
            } else {
                candidate.set_credit_artist(owner_index, artist_id, name.to_owned());
                candidate.set_owner_index(owner_index);
            }
            let mut seen = candidate
                .credits
                .get(candidate.owner_index)
                .and_then(|credit| credit.artist_id)
                .into_iter()
                .collect::<HashSet<_>>();
            let mut duplicate = Vec::new();
            for (credit_index, credit) in candidate.credits.iter().enumerate() {
                if credit_index == candidate.owner_index {
                    continue;
                }
                if let Some(id) = credit.artist_id
                    && !seen.insert(id)
                {
                    duplicate.push(credit_index);
                }
            }
            for duplicate_index in duplicate.into_iter().rev() {
                candidate.remove_credit(duplicate_index);
            }
            candidate.provenance.artist = MetadataSource::Manual;
        }
    }

    /// Applies one new Artist name association to selected candidates. The
    /// canonical resolver reuses an exact unique existing name or creates a new
    /// identity only when no exact identity exists.
    pub fn apply_artist_name_to(&mut self, indices: &[usize], name: &str) {
        let name = name.trim();
        if name.is_empty() {
            return;
        }
        for index in indices {
            let Some(candidate) = self.candidates.get_mut(*index) else {
                continue;
            };
            let owner_index = candidate
                .owner_index
                .min(candidate.credits.len().saturating_sub(1));
            if candidate.credits.is_empty() {
                candidate
                    .credits
                    .push(ImportCredit::new(None, name.to_owned(), false));
                candidate.owner_index = 0;
            } else {
                let credit = &mut candidate.credits[owner_index];
                credit.artist_id = None;
                credit.name = name.to_owned();
                candidate.owner_index = owner_index;
            }
            candidate.artist_id = None;
            candidate.artist_name = Some(name.to_owned());
            candidate.provenance.artist = MetadataSource::Manual;
        }
    }

    /// Applies an Album title to selected candidates. An empty title makes
    /// them standalone and clears Album artwork that would no longer apply.
    pub fn apply_album_to(&mut self, indices: &[usize], title: Option<&str>) {
        for index in indices {
            let Some(candidate) = self.candidates.get_mut(*index) else {
                continue;
            };
            candidate.set_album(title.map(str::to_owned));
            if candidate.album.is_none() {
                candidate.clear_album_artwork();
            }
        }
    }

    /// Applies one reviewed Album artwork asset to selected candidates that
    /// already have Album membership.
    pub fn apply_album_artwork_to(
        &mut self,
        indices: &[usize],
        asset: flux_library::canonical::CanonicalImportAsset,
    ) -> Result<(), String> {
        if indices.iter().any(|index| {
            self.candidates
                .get(*index)
                .is_some_and(|candidate| candidate.album.is_none())
        }) {
            return Err(
                "Album artwork can only be applied to candidates with an Album title.".to_owned(),
            );
        }
        for index in indices {
            if let Some(candidate) = self.candidates.get_mut(*index) {
                candidate.album_artwork = Some(asset.clone());
                candidate.provenance.album_artwork = Some(MetadataSource::Manual);
            }
        }
        Ok(())
    }

    /// Fingerprints and applies one Album artwork source to selected candidates.
    pub fn apply_album_artwork_from_path(
        &mut self,
        indices: &[usize],
        source: &Path,
    ) -> Result<(), String> {
        let fingerprint = flux_library::canonical::ContentFingerprint::of_file(source)
            .map_err(|error| format!("Could not fingerprint Album artwork: {error}"))?;
        self.apply_album_artwork_to(
            indices,
            flux_library::canonical::CanonicalImportAsset {
                source: source.to_path_buf(),
                fingerprint,
            },
        )
    }

    /// Clears Album artwork from selected candidates without touching their
    /// individual Track artwork overrides.
    pub fn clear_album_artwork_for(&mut self, indices: &[usize]) {
        for index in indices {
            if let Some(candidate) = self.candidates.get_mut(*index) {
                candidate.clear_album_artwork();
            }
        }
    }

    /// Applies one reviewed Track-artwork override to selected candidates.
    pub fn apply_track_artwork_from_path(
        &mut self,
        indices: &[usize],
        source: &Path,
    ) -> Result<(), String> {
        let fingerprint = flux_library::canonical::ContentFingerprint::of_file(source)
            .map_err(|error| format!("Could not fingerprint Track artwork: {error}"))?;
        let mut applied = 0usize;
        for index in indices {
            if let Some(candidate) = self.candidates.get_mut(*index)
                && candidate.decision == ImportDecision::ImportNew
            {
                candidate.artwork = Some(flux_library::canonical::CanonicalImportAsset {
                    source: source.to_path_buf(),
                    fingerprint,
                });
                candidate.provenance.artwork = Some(MetadataSource::Manual);
                applied += 1;
            }
        }
        if applied == 0 {
            return Err(
                "Bulk Track artwork applies only to candidates set to Import; existing metadata updates keep their artwork. Switch the intended candidates to Import first."
                    .to_owned(),
            );
        }
        Ok(())
    }

    /// Clears Track-artwork overrides from selected candidates, restoring
    /// Album fallback behavior.
    pub fn clear_track_artwork_for(&mut self, indices: &[usize]) {
        for index in indices {
            if let Some(candidate) = self.candidates.get_mut(*index) {
                candidate.clear_artwork();
            }
        }
    }

    /// Reads, validates and applies one LRC/TXT file to selected candidates.
    /// Per-candidate edits made afterward still win; the file is never copied
    /// into the catalogue until the import commits.
    pub fn apply_lyrics_from_path(
        &mut self,
        indices: &[usize],
        source: &Path,
    ) -> Result<(), String> {
        let text = read_lyrics_sidecar(source)?;
        let mut applied = 0usize;
        for index in indices {
            if let Some(candidate) = self.candidates.get_mut(*index) {
                candidate.lyrics = Some(text.clone());
                candidate.lyrics_source = Some(source.to_path_buf());
                candidate.provenance.lyrics = Some(MetadataSource::Manual);
                applied += 1;
            }
        }
        if applied == 0 {
            return Err("Select one or more candidates first.".to_owned());
        }
        Ok(())
    }

    /// Clears managed lyrics proposals from selected candidates.
    pub fn clear_lyrics_for(&mut self, indices: &[usize]) {
        for index in indices {
            if let Some(candidate) = self.candidates.get_mut(*index) {
                candidate.set_lyrics_text(None);
            }
        }
    }

    /// Applies one release type to the newly created Album of selected
    /// candidates. Existing Album membership keeps its stored type.
    pub fn apply_release_type_to(&mut self, indices: &[usize], kind: ReleaseType) {
        for index in indices {
            if let Some(candidate) = self.candidates.get_mut(*index) {
                candidate.set_release_type(kind);
            }
        }
    }

    /// Number of candidates that will produce a new record.
    #[must_use]
    pub fn new_count(&self) -> usize {
        self.candidates
            .iter()
            .filter(|candidate| candidate.decision == ImportDecision::ImportNew)
            .count()
    }

    /// Number of candidates that will update existing tracks.
    #[must_use]
    pub fn update_count(&self) -> usize {
        self.candidates
            .iter()
            .filter(|candidate| candidate.decision == ImportDecision::UpdateExisting)
            .count()
    }

    /// Number of candidates deliberately skipped.
    #[must_use]
    pub fn skip_count(&self) -> usize {
        self.candidates
            .iter()
            .filter(|candidate| candidate.decision == ImportDecision::Skip)
            .count()
    }

    /// Whether the reviewed plan can be committed as-is.
    #[must_use]
    pub fn can_import(&self) -> bool {
        !self.cancelled
            && (self.new_count() > 0 || self.update_count() > 0)
            && self.candidates.iter().all(|candidate| {
                if candidate.decision == ImportDecision::Skip {
                    return true;
                }
                candidate.validation_error().is_none()
                    && (candidate.decision != ImportDecision::ImportNew
                        || candidate.storage_error.is_none())
                    && (candidate.decision != ImportDecision::UpdateExisting
                        || candidate.existing_match.is_some())
            })
    }

    /// First blocking reason for the reviewed plan, if any.
    #[must_use]
    pub fn blocking_reason(&self) -> Option<String> {
        self.candidates
            .iter()
            .find(|candidate| candidate.decision != ImportDecision::Skip)
            .and_then(|candidate| {
                if candidate.decision == ImportDecision::UpdateExisting
                    && !candidate.status().can_update_metadata()
                {
                    return Some(
                        "Metadata updates require a unique exact-audio match; import separately or skip."
                            .to_owned(),
                    );
                }
                if candidate.decision == ImportDecision::UpdateExisting
                    && candidate.existing_match.is_none()
                {
                    return Some(
                        "No reviewed existing track is available for this metadata update."
                            .to_owned(),
                    );
                }
                candidate.validation_error().or_else(|| {
                    (candidate.decision == ImportDecision::ImportNew)
                        .then(|| candidate.storage_error.clone())
                        .flatten()
                })
            })
    }

    fn recompute_destinations(&mut self) {
        let mut reserved: HashSet<PathBuf> = self.existing_paths.iter().cloned().collect();
        for candidate in &mut self.candidates {
            if candidate.decision != ImportDecision::ImportNew {
                candidate.set_destination(candidate.destination.clone(), None);
                continue;
            }
            if candidate.source_path.starts_with(&self.library_root) {
                candidate.set_destination(Some(candidate.source_path.clone()), None);
                continue;
            }
            match self.storage {
                ImportStorage::Reference => candidate.set_destination(
                    None,
                    Some(
                        "External source; enable Copy into the library or move the file inside \
                         the library first."
                            .to_owned(),
                    ),
                ),
                ImportStorage::Copy => {
                    let destination = preview_copy_path(
                        &self.library_root,
                        &candidate.source_path,
                        &mut reserved,
                    );
                    candidate.set_destination(Some(destination), None);
                }
            }
        }
    }
}

/// Background preparation request. All values are owned so it can move to a
/// worker/task without borrowing the live controller.
#[derive(Debug, Clone)]
pub struct ImportRequest {
    /// Selected files/folders.
    pub sources: Vec<PathBuf>,
    /// Whether folder sources include descendants.
    pub recursive: bool,
    /// Initial storage policy.
    pub storage: ImportStorage,
    /// Portable library root.
    pub library_root: PathBuf,
    /// Existing library tracks (for duplicate/metadata comparison).
    pub existing_tracks: Vec<(TrackId, Track)>,
    /// Existing track → artist relationships.
    pub existing_artists: Vec<(TrackId, ArtistId)>,
    /// Existing track → ordered credits, when available.
    pub existing_credits: Vec<(TrackId, Vec<ArtistId>)>,
    /// Existing track → album membership, when available.
    pub existing_album_ids: Vec<(TrackId, AlbumId)>,
    /// Fixed existing album target, when applicable.
    pub target_album: Option<ImportAlbumTarget>,
    /// Canonical catalogue generation captured before review.
    pub generation: u64,
    /// Active library instance identity captured before review.
    pub library_session: u64,
}

/// One file ready for the catalogue after the copy phase.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedImportItem {
    /// Index into [`ImportPlan::candidates`].
    pub index: usize,
    /// Final path to catalogue (or to update), if file preparation succeeded.
    pub final_path: Option<PathBuf>,
    /// Whether this run created a copy.
    pub copied: bool,
    /// Per-item failure reason.
    pub error: Option<String>,
}

/// Result of the background copy phase.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PreparedImport {
    /// Per-candidate preparation results.
    pub items: Vec<PreparedImportItem>,
    /// Files created by this run (removed if the run is cancelled).
    pub created_files: Vec<PathBuf>,
    /// True when the user cancelled before catalogue publication.
    pub cancelled: bool,
}

/// Per-candidate outcome of the catalogue apply phase.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedImportItem {
    /// Index into [`ImportPlan::candidates`].
    pub index: usize,
    /// New or updated track ID.
    pub track_id: Option<TrackId>,
    /// Final state.
    pub state: ImportItemState,
    /// Detail/error line.
    pub message: String,
}

/// Result of publishing reviewed imports.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportApplyReport {
    /// New tracks inserted.
    pub imported: usize,
    /// Existing tracks updated.
    pub updated: usize,
    /// Candidates skipped by choice.
    pub skipped: usize,
    /// Candidates that could not be imported.
    pub failed: usize,
    /// Per-item outcomes.
    pub items: Vec<AppliedImportItem>,
}

// ------------------------------------------------------------- progress ---

fn update_progress(
    progress: &Mutex<ImportProgress>,
    stage: ImportStage,
    done: usize,
    total: usize,
    message: impl Into<String>,
) {
    if let Ok(mut progress) = progress.lock() {
        progress.stage = stage;
        progress.done = done;
        progress.total = total;
        progress.message = message.into();
    }
}

fn set_progress_item(progress: &Mutex<ImportProgress>, index: usize, state: ImportItemState) {
    if let Ok(mut progress) = progress.lock()
        && let Some(item) = progress.items.get_mut(index)
    {
        *item = state;
    }
}

fn resize_progress_items(progress: &Mutex<ImportProgress>, count: usize) {
    if let Ok(mut progress) = progress.lock() {
        progress.items.resize(count, ImportItemState::Pending);
    }
}

fn is_cancelled(flag: &AtomicBool) -> bool {
    flag.load(Ordering::Acquire)
}

// ------------------------------------------------------------ discovery ---

fn collect_sources(
    sources: &[PathBuf],
    recursive: bool,
    cancel: &AtomicBool,
    progress: &Mutex<ImportProgress>,
    issues: &mut Vec<ImportIssue>,
) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    let mut seen = HashSet::new();
    let mut stack: Vec<PathBuf> = sources.iter().rev().cloned().collect();

    while let Some(source) = stack.pop() {
        if is_cancelled(cancel) {
            break;
        }
        let metadata = match std::fs::symlink_metadata(&source) {
            Ok(metadata) => metadata,
            Err(err) => {
                issues.push(ImportIssue {
                    path: source,
                    reason: format!("could not inspect the source: {err}"),
                });
                continue;
            }
        };
        if metadata.file_type().is_symlink() {
            issues.push(ImportIssue {
                path: source,
                reason: "symbolic links are never imported".to_owned(),
            });
            continue;
        }
        if metadata.is_file() {
            if is_supported_audio_path(&source) {
                let canonical = std::fs::canonicalize(&source).unwrap_or(source);
                if seen.insert(canonical.clone()) {
                    candidates.push(canonical);
                    if let Ok(mut progress) = progress.lock() {
                        progress.message = format!(
                            "Discovering files… {} found",
                            progress.done + candidates.len()
                        );
                    }
                }
            } else {
                issues.push(ImportIssue {
                    path: source,
                    reason: "unsupported or missing audio extension".to_owned(),
                });
            }
            continue;
        }
        if !metadata.is_dir() {
            issues.push(ImportIssue {
                path: source,
                reason: "not a regular file or directory".to_owned(),
            });
            continue;
        }

        let mut children: Vec<PathBuf> = Vec::new();
        match std::fs::read_dir(&source) {
            Ok(entries) => {
                for entry in entries {
                    match entry {
                        Ok(entry) => {
                            let path = entry.path();
                            if path.file_name().and_then(|name| name.to_str())
                                == Some(FLUX_DIR_NAME)
                            {
                                continue;
                            }
                            children.push(path);
                        }
                        Err(err) => {
                            issues.push(ImportIssue {
                                path: source.clone(),
                                reason: format!("could not inspect a directory entry: {err}"),
                            });
                        }
                    }
                }
                children.sort();
            }
            Err(err) => {
                issues.push(ImportIssue {
                    path: source,
                    reason: format!("could not read directory: {err}"),
                });
                continue;
            }
        }

        for child in children {
            let child_metadata = match std::fs::symlink_metadata(&child) {
                Ok(metadata) => metadata,
                Err(err) => {
                    issues.push(ImportIssue {
                        path: child,
                        reason: format!("could not inspect entry: {err}"),
                    });
                    continue;
                }
            };
            if child_metadata.file_type().is_symlink() {
                issues.push(ImportIssue {
                    path: child,
                    reason: "symbolic links are never imported".to_owned(),
                });
            } else if child_metadata.is_dir() {
                if recursive {
                    stack.push(child);
                }
            } else if child_metadata.is_file() {
                if is_supported_audio_path(&child) {
                    let canonical = std::fs::canonicalize(&child).unwrap_or(child);
                    if seen.insert(canonical.clone()) {
                        candidates.push(canonical);
                    }
                } else {
                    issues.push(ImportIssue {
                        path: child,
                        reason: "unsupported or missing audio extension".to_owned(),
                    });
                }
            }
        }

        if let Ok(mut progress) = progress.lock() {
            progress.message = format!("Discovering files… {} found", candidates.len());
        }
    }

    candidates.sort();
    candidates
}

struct ProbedCandidate {
    path: PathBuf,
    track: Track,
    inference: crate::CanonicalImportInference,
}

fn probe_candidates(
    paths: Vec<PathBuf>,
    cancel: &AtomicBool,
    progress: &Mutex<ImportProgress>,
    issues: &mut Vec<ImportIssue>,
) -> Vec<ProbedCandidate> {
    let total = paths.len();
    resize_progress_items(progress, total);
    update_progress(
        progress,
        ImportStage::ReadingMetadata,
        0,
        total,
        "Inferring metadata from filenames and folders…",
    );
    let mut candidates = Vec::with_capacity(total);

    for (index, path) in paths.into_iter().enumerate() {
        if is_cancelled(cancel) {
            break;
        }
        set_progress_item(progress, index, ImportItemState::Scanning);
        if let Some(inference) = crate::infer_canonical_import_detailed(&path) {
            if let Err(error) = flux_audio::decode::open_decoder(&path) {
                issues.push(ImportIssue {
                    path,
                    reason: format!("audio could not be decoded: {error}"),
                });
                set_progress_item(progress, index, ImportItemState::Failed);
            } else {
                let inferred = &inference.track;
                let mut track =
                    Track::new(inferred.title.clone(), TrackSource::local(path.clone()));

                track = track.with_artist(inferred.artist_name.clone());
                if let Some(album) = &inferred.album_title {
                    track = track.with_album(album.clone());
                }
                if let Some(number) = inferred.track_number {
                    track = track.with_track_number(number);
                }
                if let Some(disc) = inferred.disc_number {
                    track = track.with_disc_number(disc);
                }
                candidates.push(ProbedCandidate {
                    path,
                    track,
                    inference,
                });
                set_progress_item(progress, index, ImportItemState::Ready);
            }
        } else {
            issues.push(ImportIssue {
                path,
                reason: "the filename cannot be used for metadata inference".to_owned(),
            });
            set_progress_item(progress, index, ImportItemState::Failed);
        }
        update_progress(
            progress,
            ImportStage::ReadingMetadata,
            index + 1,
            total,
            format!("Inferring metadata… {}/{}", index + 1, total),
        );
    }
    candidates
}

fn format_label(path: &Path) -> String {
    path.extension()
        .map(|extension| extension.to_string_lossy().to_uppercase())
        .filter(|extension| !extension.is_empty())
        .unwrap_or_else(|| "AUDIO".to_owned())
}

fn filename_stem(path: &Path) -> String {
    path.file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .filter(|stem| !stem.trim().is_empty())
        .unwrap_or_else(|| "Untitled".to_owned())
}

fn normalized(value: Option<&str>) -> String {
    value.map(str::trim).unwrap_or_default().to_lowercase()
}

fn normalized_entity_name(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn same_core_metadata(track: &Track, existing: &ExistingTrackMatch) -> bool {
    normalized(Some(track.title())) == normalized(Some(&existing.title))
        && normalized(track.artist()) == normalized(existing.artist_name.as_deref())
        && normalized(track.album()) == normalized(existing.album_title.as_deref())
}

fn source_matches_review(candidate: &ImportCandidate) -> bool {
    match candidate.source_fingerprint {
        Some(expected) => {
            flux_library::canonical::ContentFingerprint::of_file(&candidate.source_path).ok()
                == Some(expected)
        }
        None => candidate.source_path.is_file(),
    }
}

fn file_size(path: &Path) -> Option<u64> {
    std::fs::metadata(path)
        .ok()
        .filter(|metadata| metadata.is_file())
        .map(|metadata| metadata.len())
}

fn existing_path_map(existing: &[(TrackId, Track)]) -> HashMap<PathBuf, TrackId> {
    let mut map = HashMap::new();
    for (id, track) in existing {
        let path = std::fs::canonicalize(track.source().path())
            .unwrap_or_else(|_| track.source().path().to_path_buf());
        map.insert(path, *id);
    }
    map
}

fn base_for_existing(
    existing: &[(TrackId, Track)],
    artist_links: &[(TrackId, ArtistId)],
    id: TrackId,
) -> Option<(Track, Option<ArtistId>)> {
    let track = existing
        .iter()
        .find(|(track_id, _)| *track_id == id)
        .map(|(_, track)| track.clone())?;
    let artist = artist_links
        .iter()
        .find(|(track_id, _)| *track_id == id)
        .map(|(_, artist)| *artist);
    Some((track, artist))
}

#[derive(Debug)]
pub(crate) struct TempArtworkDir {
    path: PathBuf,
}

impl TempArtworkDir {
    pub(crate) fn new() -> Self {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let sequence = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let path = std::env::temp_dir().join(format!(
            "flux-embedded-art-{}-{stamp}-{sequence}",
            std::process::id()
        ));
        if let Err(error) = std::fs::create_dir_all(&path) {
            // Never fall back to a shared predictable location: artwork staging
            // is best-effort, and a failed mkdir simply disables suggestions.
            let _ = error;
        }
        Self { path }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempArtworkDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

pub(crate) struct SidecarDiscovery {
    pub(crate) lyrics: Option<(PathBuf, String)>,
    pub(crate) track_artwork: Option<PathBuf>,
    pub(crate) album_artwork: Option<PathBuf>,
    pub(crate) embedded_artwork: Option<PathBuf>,
    pub(crate) notes: Vec<String>,
}

fn sidecar_entry_is_safe(path: &Path, canonical_parent: &Path) -> Result<(), String> {
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|error| format!("could not inspect sidecar: {error}"))?;
    if metadata.file_type().is_symlink() {
        return Err("symbolic links are never followed".to_owned());
    }
    if !metadata.is_file() {
        return Err("not a regular file".to_owned());
    }
    let canonical = std::fs::canonicalize(path)
        .map_err(|error| format!("could not resolve sidecar: {error}"))?;
    if canonical.parent() != Some(canonical_parent) {
        return Err("resolves outside the audio file's authorized directory".to_owned());
    }
    Ok(())
}

pub(crate) fn discover_sidecars(
    audio: &Path,
    directory_files: &mut HashMap<PathBuf, Vec<PathBuf>>,
    temp_artwork: &Path,
) -> SidecarDiscovery {
    let mut discovery = SidecarDiscovery {
        lyrics: None,
        track_artwork: None,
        album_artwork: None,
        embedded_artwork: None,
        notes: Vec::new(),
    };
    let Ok(canonical_audio) = std::fs::canonicalize(audio) else {
        return discovery;
    };
    let Some(parent) = canonical_audio.parent() else {
        return discovery;
    };
    let Some(canonical_parent) = std::fs::canonicalize(parent).ok() else {
        return discovery;
    };
    let directory = directory_files
        .entry(parent.to_path_buf())
        .or_insert_with(|| {
            let mut files = std::fs::read_dir(parent)
                .into_iter()
                .flatten()
                .flatten()
                .map(|entry| entry.path())
                .collect::<Vec<_>>();
            files.sort();
            files
        })
        .clone();
    let mut files = Vec::with_capacity(directory.len());
    for path in directory {
        match sidecar_entry_is_safe(&path, &canonical_parent) {
            Ok(()) => files.push(path),
            Err(reason) => {
                let extension = path
                    .extension()
                    .and_then(|value| value.to_str())
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                if is_image_sidecar(&path) || matches!(extension.as_str(), "lrc" | "txt") {
                    discovery
                        .notes
                        .push(format!("Ignored sidecar {}: {reason}", path.display()));
                }
            }
        }
    }
    let Some(stem) = canonical_audio.file_stem().and_then(|stem| stem.to_str()) else {
        return discovery;
    };
    let stem = stem.to_lowercase();
    let mut lyrics = files
        .iter()
        .filter(|path| {
            path.file_stem()
                .and_then(|value| value.to_str())
                .is_some_and(|value| value.to_lowercase() == stem)
        })
        .filter_map(|path| {
            let extension = path
                .extension()
                .and_then(|value| value.to_str())?
                .to_ascii_lowercase();
            matches!(extension.as_str(), "lrc" | "txt").then(|| (extension, path.clone()))
        })
        .collect::<Vec<_>>();
    lyrics.sort_by_key(|(extension, path)| (extension != "lrc", path.clone()));
    if lyrics.len() > 1 {
        discovery.notes.push(format!(
            "Multiple lyrics sidecars match this track; using {}.",
            lyrics[0].1.display()
        ));
    }
    for (_, path) in lyrics {
        match read_lyrics_sidecar(&path) {
            Ok(text) => {
                discovery.lyrics = Some((path, text));
                break;
            }
            Err(error) => discovery.notes.push(format!(
                "Ignored lyrics sidecar {}: {error}",
                path.display()
            )),
        }
    }

    let mut track_art = files
        .iter()
        .filter(|path| is_image_sidecar(path))
        .filter(|path| {
            path.file_stem()
                .and_then(|value| value.to_str())
                .is_some_and(|value| value.to_lowercase() == stem)
        })
        .cloned()
        .collect::<Vec<_>>();
    track_art.sort();
    if track_art.len() > 1 {
        discovery.notes.push(format!(
            "Multiple Track-artwork sidecars match this track; using {}.",
            track_art[0].display()
        ));
    }
    discovery.track_artwork =
        track_art
            .into_iter()
            .find(|path| match path_valid_image_sidecar(path) {
                Ok(()) => true,
                Err(error) => {
                    discovery.notes.push(format!(
                        "Ignored Track-artwork sidecar {}: {error}",
                        path.display()
                    ));
                    false
                }
            });

    let mut album_art = files
        .iter()
        .filter(|path| is_image_sidecar(path))
        .filter(|path| {
            path.file_stem()
                .and_then(|value| value.to_str())
                .map(str::to_ascii_lowercase)
                .is_some_and(|value| {
                    matches!(value.as_str(), "cover" | "folder" | "front" | "album")
                })
        })
        .cloned()
        .collect::<Vec<_>>();
    album_art.sort_by_key(|path| {
        let stem = path
            .file_stem()
            .and_then(|value| value.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let rank = match stem.as_str() {
            "cover" => 0,
            "folder" => 1,
            "front" => 2,
            _ => 3,
        };
        (rank, path.clone())
    });
    if album_art.len() > 1 {
        discovery.notes.push(format!(
            "Multiple Album-cover sidecars found; using {} as a suggestion.",
            album_art[0].display()
        ));
    }
    discovery.album_artwork =
        album_art
            .into_iter()
            .find(|path| match path_valid_image_sidecar(path) {
                Ok(()) => true,
                Err(error) => {
                    discovery.notes.push(format!(
                        "Ignored Album-cover sidecar {}: {error}",
                        path.display()
                    ));
                    false
                }
            });
    if discovery.track_artwork.is_none() && discovery.album_artwork.is_none() {
        match embedded_artwork_suggestion(audio, temp_artwork) {
            Ok(Some(path)) => {
                discovery.notes.push(
                    "Embedded artwork was extracted as a review suggestion; it does not change canonical title, artist or album metadata."
                        .to_owned(),
                );
                discovery.embedded_artwork = Some(path);
            }
            Ok(None) => {}
            Err(error) => discovery
                .notes
                .push(format!("Embedded artwork was ignored: {error}")),
        }
    }
    discovery
}

fn embedded_artwork_suggestion(
    audio: &Path,
    temp_artwork: &Path,
) -> Result<Option<PathBuf>, String> {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let Some(art) = flux_library::read_embedded_artwork(audio)? else {
        return Ok(None);
    };
    let reader = image::ImageReader::new(std::io::Cursor::new(&art.bytes))
        .with_guessed_format()
        .map_err(|error| format!("embedded image format is not readable: {error}"))?;
    let (width, height) = reader
        .into_dimensions()
        .map_err(|error| format!("embedded image dimensions are not readable: {error}"))?;
    if width == 0
        || height == 0
        || width > 4096
        || height > 4096
        || u64::from(width) * u64::from(height) > 16_000_000
    {
        return Err(format!(
            "embedded image dimensions {width}x{height} exceed the 4096 px / 16 MP bound"
        ));
    }
    let sequence = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let stem = audio
        .file_stem()
        .and_then(|value| value.to_str())
        .map(|value| value.replace(['/', '\\'], "_"))
        .unwrap_or_else(|| "artwork".to_owned());
    let path = temp_artwork.join(format!("{stem}-{sequence}.{}", art.extension));
    std::fs::write(&path, art.bytes)
        .map_err(|error| format!("could not stage embedded artwork: {error}"))?;
    Ok(Some(path))
}

fn is_image_sidecar(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "webp"
            )
        })
        .unwrap_or(false)
}

fn read_lyrics_sidecar(path: &Path) -> Result<String, String> {
    let metadata = std::fs::metadata(path).map_err(|error| error.to_string())?;
    if metadata.len() == 0 || metadata.len() > 2 * 1024 * 1024 {
        return Err("lyrics file must be between 1 byte and 2 MiB".to_owned());
    }
    let bytes = std::fs::read(path).map_err(|error| error.to_string())?;
    let text = String::from_utf8(bytes).map_err(|_| "lyrics file is not valid UTF-8".to_owned())?;
    crate::LyricsDocument::parse(&text)
        .map_err(|error| format!("lyrics are not valid LRC/TXT: {error}"))?;
    Ok(text)
}

pub(crate) fn path_valid_image_sidecar(path: &Path) -> Result<(), String> {
    let metadata = std::fs::metadata(path).map_err(|error| error.to_string())?;
    if metadata.len() == 0 || metadata.len() > 16 * 1024 * 1024 {
        return Err("image must be between 1 byte and 16 MiB".to_owned());
    }
    let mut header = [0u8; 12];
    let mut file = std::fs::File::open(path).map_err(|error| error.to_string())?;
    let read = file.read(&mut header).map_err(|error| error.to_string())?;
    let header = &header[..read];
    let valid = header.starts_with(b"\x89PNG\r\n\x1a\n")
        || header.starts_with(&[0xff, 0xd8, 0xff])
        || (header.starts_with(b"RIFF") && header.get(8..12) == Some(b"WEBP"));
    if !valid {
        return Err("image header is not PNG, JPEG, or WebP".to_owned());
    }
    let reader = image::ImageReader::open(path)
        .map_err(|error| error.to_string())?
        .with_guessed_format()
        .map_err(|error| error.to_string())?;
    let (width, height) = reader
        .into_dimensions()
        .map_err(|error| error.to_string())?;
    if width == 0
        || height == 0
        || width > 4096
        || height > 4096
        || u64::from(width) * u64::from(height) > 16_000_000
    {
        return Err(format!(
            "image dimensions {width}x{height} exceed the 4096 px / 16 MP bound"
        ));
    }
    Ok(())
}

/// Makes embedded or discovered Album-artwork suggestions consistent inside
/// one reviewed Album group.
///
/// Candidates that target the same Album should not each stage a different
/// cover file: that would make catalogue publication ambiguous and could store
/// several identical covers. The first manual choice wins; otherwise the first
/// discovered suggestion is reused for the whole group. Explicit manual choices
/// on later candidates are preserved so a real disagreement still reaches
/// review instead of being silently overwritten.
fn resolve_album_artwork_suggestions(candidates: &mut [ImportCandidate]) {
    use std::collections::BTreeMap;

    let mut groups: BTreeMap<(String, String), Vec<usize>> = BTreeMap::new();
    for (index, candidate) in candidates.iter().enumerate() {
        let Some(album) = candidate.album() else {
            continue;
        };
        if candidate.album_artwork.is_none() {
            continue;
        }
        let owner = candidate
            .artist_id()
            .map(|id| format!("id:{id}"))
            .or_else(|| {
                candidate
                    .artist_name()
                    .map(|name| format!("name:{}", name.trim().to_lowercase()))
            })
            .unwrap_or_else(|| "unknown".to_owned());
        groups
            .entry((album.trim().to_lowercase(), owner))
            .or_default()
            .push(index);
    }
    for indices in groups.into_values() {
        if indices.len() < 2 {
            continue;
        }
        let manual = indices.iter().copied().find(|index| {
            candidates[*index].provenance.album_artwork == Some(MetadataSource::Manual)
        });
        let Some(chosen_index) = manual.or_else(|| indices.first().copied()) else {
            continue;
        };
        let Some(chosen) = candidates[chosen_index].album_artwork.clone() else {
            continue;
        };
        let chosen_source = candidates[chosen_index].provenance.album_artwork;
        for index in indices {
            if index == chosen_index {
                continue;
            }
            let candidate = &mut candidates[index];
            if candidate.provenance.album_artwork == Some(MetadataSource::Manual) {
                continue;
            }
            candidate.album_artwork = Some(chosen.clone());
            candidate.provenance.album_artwork = chosen_source;
            candidate.sidecar_notes.push(
                "Album artwork reused from the first reviewed candidate for this Album, so one consistent cover is published."
                    .to_owned(),
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn make_candidate(
    source_path: PathBuf,
    source_track: Track,
    status: CandidateStatus,
    existing: &[(TrackId, Track)],
    artist_links: &[(TrackId, ArtistId)],
    credit_links: &[(TrackId, Vec<ArtistId>)],
    album_links: &[(TrackId, AlbumId)],
    inference: &crate::CanonicalImportInference,
    directory_files: &mut HashMap<PathBuf, Vec<PathBuf>>,
    temp_artwork: &Path,
) -> ImportCandidate {
    let existing_match = status.matched_track().and_then(|id| {
        let (_, track) = existing.iter().find(|(track_id, _)| *track_id == id)?;
        let mut credits = credit_links
            .iter()
            .find(|(track_id, _)| *track_id == id)
            .map(|(_, credits)| credits.clone())
            .filter(|credits| !credits.is_empty())
            .unwrap_or_else(|| {
                artist_links
                    .iter()
                    .find(|(track_id, _)| *track_id == id)
                    .map(|(_, artist)| vec![*artist])
                    .unwrap_or_default()
            });
        if credits.is_empty()
            && let Some(artist) = artist_links
                .iter()
                .find(|(track_id, _)| *track_id == id)
                .map(|(_, artist)| *artist)
        {
            credits.push(artist);
        }
        Some(ExistingTrackMatch {
            track_id: id,
            album_id: album_links
                .iter()
                .find(|(track_id, _)| *track_id == id)
                .map(|(_, album)| *album),
            title: track.title().to_owned(),
            artist_name: track.artist().map(ToOwned::to_owned),
            album_title: track.album().map(ToOwned::to_owned),
            credited_artist_ids: credits,
            owner_artist_id: artist_links
                .iter()
                .find(|(track_id, _)| *track_id == id)
                .map(|(_, artist)| *artist),
            track_number: track.track_number(),
            disc_number: track.disc_number(),
            duration_ms: track.duration().map(|duration| duration.as_millis() as u64),
            audio_path: track.source().path().to_path_buf(),
            fingerprint: flux_library::canonical::ContentFingerprint::of_file(
                track.source().path(),
            )
            .ok(),
        })
    });
    let metadata_matches_existing = if let Some(existing) = &existing_match {
        same_core_metadata(&source_track, existing)
    } else {
        false
    };
    let base = match &status {
        CandidateStatus::ExistingPath(id) => base_for_existing(existing, artist_links, *id),
        _ => None,
    };
    let (base_track, base_artist_id) = base.unwrap_or_else(|| (source_track.clone(), None));
    let base_title = base_track.title().to_owned();
    let base_artist_name = base_track.artist().map(ToOwned::to_owned);
    let base_album = base_track.album().map(ToOwned::to_owned);
    let base_track_number = base_track.track_number();
    let base_disc_number = base_track.disc_number();
    let decision = match status {
        CandidateStatus::ExistingPath(_) | CandidateStatus::SameContent { .. } => {
            ImportDecision::Skip
        }
        CandidateStatus::New | CandidateStatus::SimilarMetadata(_) => ImportDecision::ImportNew,
        CandidateStatus::SameTitleDifferentAudio(_)
        | CandidateStatus::ProbableAudio(_)
        | CandidateStatus::AmbiguousAudio(_) => ImportDecision::Skip,
    };
    let metadata_incomplete = source_track.artist().is_none()
        || source_track.album().is_none()
        || source_track.title() == filename_stem(&source_path);
    let base_credits = vec![ImportCredit::new(
        base_artist_id,
        base_artist_name
            .clone()
            .unwrap_or_else(|| "Unknown Artist".to_owned()),
        false,
    )];
    let mut provenance = MetadataProvenance {
        title: inference.title_source,
        artist: inference.artist_source,
        album: if base_album.is_some() {
            inference.album_source
        } else {
            None
        },
        track_number: base_track_number.and(inference.track_number_source),
        disc_number: base_disc_number.and(inference.disc_number_source),
        ..MetadataProvenance::default()
    };
    let mut conflicts = inference.conflicts.clone();
    if matches!(status, CandidateStatus::ExistingPath(_)) {
        provenance.title = MetadataSource::ExistingLibrary;
        provenance.artist = MetadataSource::ExistingLibrary;
        provenance.album = base_album.as_ref().map(|_| MetadataSource::ExistingLibrary);
        provenance.track_number = base_track_number.map(|_| MetadataSource::ExistingLibrary);
    } else if let Some(existing) = &existing_match {
        if normalized(Some(&base_title)) != normalized(Some(&existing.title)) {
            conflicts.push(format!(
                "Incoming title {:?} differs from existing canonical title {:?}.",
                base_title, existing.title
            ));
        }
        if normalized(base_artist_name.as_deref()) != normalized(existing.artist_name.as_deref()) {
            conflicts
                .push("Incoming artist differs from the existing canonical artist.".to_owned());
        }
        if normalized(base_album.as_deref()) != normalized(existing.album_title.as_deref()) {
            conflicts.push("Incoming album differs from the existing canonical album.".to_owned());
        }
    }
    let sidecars = discover_sidecars(&source_path, directory_files, temp_artwork);
    let mut candidate = ImportCandidate {
        source_path: source_path.clone(),
        source_track,
        file_size: file_size(&source_path).unwrap_or(0),
        format: format_label(&source_path),
        status,
        decision,
        destination: None,
        storage_error: None,
        title: base_title.clone(),
        artist_name: base_artist_name.clone(),
        album: base_album.clone(),
        release_type: inference.track.release_type,
        track_number: base_track_number,
        disc_number: base_disc_number,
        artist_id: base_artist_id,
        credits: base_credits.clone(),
        owner_index: 0,
        base_credits,
        base_release_type: inference.track.release_type,
        base_title,
        base_artist_name,
        base_album,
        base_track_number,
        base_disc_number,
        base_artist_id,
        metadata_incomplete,
        existing_match,
        metadata_matches_existing,
        source_fingerprint: flux_library::canonical::ContentFingerprint::of_file(&source_path).ok(),
        artwork: None,
        album_artwork: None,
        artwork_cleared: false,
        album_artwork_cleared: false,
        album_participants: Vec::new(),
        lyrics: None,
        lyrics_source: None,
        provenance,
        conflicts,
        sidecar_notes: sidecars.notes,
    };
    let existing_duplicate = matches!(
        candidate.status,
        CandidateStatus::ExistingPath(_)
            | CandidateStatus::SameContent {
                track_id: Some(_),
                ..
            }
    );
    let had_track_art = sidecars.track_artwork.is_some();
    let had_album_art = sidecars.album_artwork.is_some();
    let had_embedded_art = sidecars.embedded_artwork.is_some();
    if !existing_duplicate && let Some((path, text)) = sidecars.lyrics {
        candidate.set_sidecar_lyrics(path, text);
    }
    if let Some(path) = sidecars.track_artwork {
        let _ = candidate.set_artwork_with_source(&path, MetadataSource::SidecarArtwork);
    }
    if candidate.album.is_some()
        && let Some(path) = sidecars.album_artwork
    {
        let _ = candidate.set_album_artwork_with_source(&path, MetadataSource::SidecarArtwork);
    }
    if let Some(path) = sidecars.embedded_artwork {
        if candidate.album.is_some() && candidate.album_artwork.is_none() {
            let _ = candidate.set_album_artwork_with_source(&path, MetadataSource::EmbeddedArtwork);
        } else if candidate.artwork.is_none() {
            let _ = candidate.set_artwork_with_source(&path, MetadataSource::EmbeddedArtwork);
        }
    }
    if existing_duplicate && (had_track_art || had_album_art || had_embedded_art) {
        candidate.sidecar_notes.push(
            "Artwork suggestions are attached to this existing duplicate. Choose Update details to apply them explicitly; Skip leaves the existing artwork untouched."
                .to_owned(),
        );
    }
    candidate
}

struct ExistingTrackFacts {
    file_size: Option<u64>,
    duration: Option<std::time::Duration>,
}

struct ExistingTrackIndex {
    facts: Vec<ExistingTrackFacts>,
    by_size: HashMap<Option<u64>, Vec<usize>>,
    by_metadata: HashMap<(String, String, String), TrackId>,
    by_title: HashMap<String, Vec<usize>>,
}

impl ExistingTrackIndex {
    fn build(existing: &[(TrackId, Track)]) -> Self {
        let mut facts = Vec::with_capacity(existing.len());
        let mut by_size: HashMap<Option<u64>, Vec<usize>> = HashMap::new();
        let mut by_metadata: HashMap<(String, String, String), TrackId> = HashMap::new();
        let mut by_title: HashMap<String, Vec<usize>> = HashMap::new();
        for (index, (id, track)) in existing.iter().enumerate() {
            let file_size = file_size(track.source().path());
            let normalized_title = normalized(Some(track.title()));
            let normalized_artist = normalized(track.artist());
            let normalized_album = normalized(track.album());
            by_size.entry(file_size).or_default().push(index);
            by_title
                .entry(normalized_title.clone())
                .or_default()
                .push(index);
            by_metadata
                .entry((
                    normalized_title.clone(),
                    normalized_artist.clone(),
                    normalized_album.clone(),
                ))
                .or_insert(*id);
            facts.push(ExistingTrackFacts {
                file_size,
                duration: track.duration(),
            });
        }
        Self {
            facts,
            by_size,
            by_metadata,
            by_title,
        }
    }
}

struct DuplicateContext<'a> {
    existing: &'a [(TrackId, Track)],
    index: &'a ExistingTrackIndex,
    path_map: &'a HashMap<PathBuf, TrackId>,
    hash_cache: &'a mut HashMap<TrackId, Option<flux_library::canonical::ContentFingerprint>>,
    candidate_hashes: &'a mut HashMap<flux_library::canonical::ContentFingerprint, PathBuf>,
    cancel: &'a AtomicBool,
}

fn duplicate_status(
    path: &Path,
    track: &Track,
    context: DuplicateContext<'_>,
) -> Option<CandidateStatus> {
    let DuplicateContext {
        existing,
        index,
        path_map,
        hash_cache,
        candidate_hashes,
        cancel,
    } = context;
    if let Some(id) = path_map.get(path) {
        return Some(CandidateStatus::ExistingPath(*id));
    }

    let incoming_size = file_size(path).unwrap_or(0);
    let fingerprint =
        match flux_library::canonical::ContentFingerprint::of_file_cancellable(path, cancel) {
            Ok(Some(fingerprint)) => fingerprint,
            Ok(None) => return None,
            Err(_) => return Some(CandidateStatus::New),
        };
    if let Some(other) = candidate_hashes.insert(fingerprint, path.to_path_buf()) {
        return Some(CandidateStatus::SameContent {
            track_id: None,
            other_source: Some(other),
        });
    }

    let incoming_title = normalized(Some(track.title()));
    let incoming_artist = normalized(track.artist());
    let incoming_album = normalized(track.album());
    let mut exact_matches = Vec::new();
    // Different byte lengths can never share a complete-file fingerprint.
    // The precomputed size index avoids statting/reading every existing file
    // once per candidate.
    let all_positions: Vec<usize>;
    let candidates: &[usize] = if incoming_size > 0 {
        index
            .by_size
            .get(&Some(incoming_size))
            .map(Vec::as_slice)
            .unwrap_or(&[])
    } else {
        all_positions = (0..index.facts.len()).collect();
        &all_positions
    };
    for &position in candidates {
        let (id, existing_track) = &existing[position];
        let cached = hash_cache.entry(*id).or_insert_with(|| {
            flux_library::canonical::ContentFingerprint::of_file_cancellable(
                existing_track.source().path(),
                cancel,
            )
            .ok()
            .flatten()
        });
        if is_cancelled(cancel) {
            return None;
        }
        if *cached == Some(fingerprint) {
            exact_matches.push(*id);
        }
    }
    match exact_matches.as_slice() {
        [id] => {
            return Some(CandidateStatus::SameContent {
                track_id: Some(*id),
                other_source: None,
            });
        }
        [] => {}
        ids => return Some(CandidateStatus::AmbiguousAudio(ids.to_vec())),
    }

    if let Some(id) =
        index
            .by_metadata
            .get(&(incoming_title.clone(), incoming_artist, incoming_album))
    {
        return Some(CandidateStatus::SimilarMetadata(*id));
    }

    let incoming_duration = track.duration();
    let title_matches = index
        .by_title
        .get(&incoming_title)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let probable = title_matches
        .iter()
        .copied()
        .filter(|position| {
            let existing_facts = &index.facts[*position];
            let durations_agree = match (incoming_duration, existing_facts.duration) {
                (Some(incoming), Some(existing)) => incoming == existing,
                _ => true,
            };
            existing_facts.file_size == Some(incoming_size) && incoming_size > 0 && durations_agree
        })
        .map(|position| existing[position].0)
        .collect::<Vec<_>>();
    match probable.as_slice() {
        [id] => return Some(CandidateStatus::ProbableAudio(*id)),
        [] => {}
        ids => return Some(CandidateStatus::AmbiguousAudio(ids.to_vec())),
    }

    if let Some(position) = title_matches.first() {
        return Some(CandidateStatus::SameTitleDifferentAudio(
            existing[*position].0,
        ));
    }
    Some(CandidateStatus::New)
}

/// Discovers and prepares a review plan without modifying the library.
///
/// Progress is updated through `progress`; setting `cancel` stops discovery
/// or metadata reading at the next safe boundary and marks the plan
/// cancelled. All filesystem errors are itemized in the returned plan.
#[must_use]
pub fn prepare_import_plan(
    request: ImportRequest,
    progress: Arc<Mutex<ImportProgress>>,
    cancel: Arc<AtomicBool>,
) -> ImportPlan {
    let ImportRequest {
        sources,
        recursive,
        storage,
        library_root,
        existing_tracks,
        existing_artists,
        existing_credits,
        existing_album_ids,
        target_album,
        generation,
        library_session,
    } = request;
    let mut issues = Vec::new();
    update_progress(
        &progress,
        ImportStage::Discovering,
        0,
        0,
        "Discovering files…",
    );
    let paths = collect_sources(&sources, recursive, &cancel, &progress, &mut issues);
    let mut was_cancelled = is_cancelled(&cancel);
    if paths.is_empty()
        && issues.is_empty()
        && !was_cancelled
        && let Some(source) = sources.first()
    {
        issues.push(ImportIssue {
            path: source.clone(),
            reason: "no supported audio files were discovered in the selected sources".to_owned(),
        });
    }
    let mut candidates = if was_cancelled {
        Vec::new()
    } else {
        probe_candidates(paths, &cancel, &progress, &mut issues)
    };
    was_cancelled |= is_cancelled(&cancel);

    let temp_artwork = Arc::new(TempArtworkDir::new());
    let mut plan = ImportPlan {
        storage,
        library_root: library_root.clone(),
        recursive,
        candidates: Vec::new(),
        issues,
        cancelled: was_cancelled,
        existing_paths: existing_tracks
            .iter()
            .map(|(_, track)| track.source().path().to_path_buf())
            .collect(),
        target_album: target_album.clone(),
        _temp_artwork: Arc::clone(&temp_artwork),
        generation,
        library_session,
    };
    if plan.cancelled {
        update_progress(
            &progress,
            ImportStage::Cancelled,
            0,
            0,
            "Import cancelled before any catalogue changes.",
        );
        return plan;
    }

    let total = candidates.len();
    resize_progress_items(&progress, total);
    update_progress(
        &progress,
        ImportStage::DetectingDuplicates,
        0,
        total,
        "Checking duplicates and conflicts…",
    );
    let path_map = existing_path_map(&existing_tracks);
    let existing_index = ExistingTrackIndex::build(&existing_tracks);
    let mut hash_cache: HashMap<TrackId, Option<flux_library::canonical::ContentFingerprint>> =
        HashMap::new();
    let mut candidate_hashes: HashMap<flux_library::canonical::ContentFingerprint, PathBuf> =
        HashMap::new();
    let mut directory_files: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
    for (index, probed) in candidates.drain(..).enumerate() {
        if is_cancelled(&cancel) {
            plan.cancelled = true;
            break;
        }
        let ProbedCandidate {
            path,
            track,
            inference,
        } = probed;
        let Some(status) = duplicate_status(
            &path,
            &track,
            DuplicateContext {
                existing: &existing_tracks,
                index: &existing_index,
                path_map: &path_map,
                hash_cache: &mut hash_cache,
                candidate_hashes: &mut candidate_hashes,
                cancel: &cancel,
            },
        ) else {
            plan.cancelled = true;
            break;
        };
        plan.candidates.push(make_candidate(
            path,
            track,
            status,
            &existing_tracks,
            &existing_artists,
            &existing_credits,
            &existing_album_ids,
            &inference,
            &mut directory_files,
            temp_artwork.path(),
        ));
        set_progress_item(&progress, index, ImportItemState::Ready);
        update_progress(
            &progress,
            ImportStage::DetectingDuplicates,
            index + 1,
            total,
            format!("Checking duplicates… {}/{}", index + 1, total),
        );
    }
    if let Some(target) = plan.target_album.clone() {
        for candidate in &mut plan.candidates {
            candidate.force_album_target(&target);
        }
    }
    resolve_album_artwork_suggestions(&mut plan.candidates);
    plan.recompute_destinations();
    if plan.cancelled {
        update_progress(
            &progress,
            ImportStage::Cancelled,
            plan.candidates.len(),
            total,
            "Import cancelled before any catalogue changes.",
        );
    } else {
        update_progress(
            &progress,
            ImportStage::Completed,
            total,
            total,
            format!("Ready to import {} file(s).", total),
        );
    }
    plan
}

// ------------------------------------------------------------- copy phase ---

fn unique_destination(root: &Path, source: &Path, reserved: &mut HashSet<PathBuf>) -> PathBuf {
    let file_name = source
        .file_name()
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| std::ffi::OsString::from("imported-audio"));
    let source_path = Path::new(&file_name);
    let stem = source_path.file_stem().unwrap_or(&file_name);
    let extension = source_path.extension();
    for attempt in 0..10_000u32 {
        let name = if attempt == 0 {
            file_name.clone()
        } else {
            let mut name = std::ffi::OsString::from(stem);
            name.push(format!(" ({attempt})"));
            if let Some(extension) = extension {
                name.push(".");
                name.push(extension);
            }
            name
        };
        let candidate = root.join(name);
        if !candidate.exists() && reserved.insert(candidate.clone()) {
            return candidate;
        }
    }
    root.join("imported-audio")
}

fn preview_copy_path(root: &Path, source: &Path, reserved: &mut HashSet<PathBuf>) -> PathBuf {
    unique_destination(root, source, reserved)
}

fn copy_reviewed_file(
    root: &Path,
    source: &Path,
    preferred: Option<&Path>,
    cancel: &AtomicBool,
) -> Result<PathBuf, String> {
    if is_cancelled(cancel) {
        return Err("copy cancelled".to_owned());
    }
    let mut reserved = HashSet::new();
    let destination = match preferred {
        Some(path) if path.starts_with(root) => {
            if path.exists() {
                return Err(format!(
                    "the reviewed destination {} now exists; review the import again",
                    path.display()
                ));
            }
            path.to_path_buf()
        }
        _ => unique_destination(root, source, &mut reserved),
    };
    let mut input = std::fs::File::open(source)
        .map_err(|err| format!("could not read {}: {err}", source.display()))?;
    let mut output = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&destination)
        .map_err(|err| format!("could not create {}: {err}", destination.display()))?;
    let mut buffer = [0u8; 64 * 1024];
    let result = (|| -> std::io::Result<()> {
        loop {
            if cancel.load(Ordering::Acquire) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "copy cancelled",
                ));
            }
            let read = input.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            output.write_all(&buffer[..read])?;
        }
        output.sync_all()
    })();
    if let Err(err) = result {
        let _ = std::fs::remove_file(&destination);
        return Err(if err.kind() == std::io::ErrorKind::Interrupted {
            "copy cancelled".to_owned()
        } else {
            format!("copy failed: {err}")
        });
    }
    Ok(destination)
}

/// Copies selected files, with cooperative cancellation. No catalogue
/// changes occur here. If cancelled, copies created by this run are removed.
#[must_use]
pub fn prepare_import_files(
    plan: &ImportPlan,
    progress: Arc<Mutex<ImportProgress>>,
    cancel: Arc<AtomicBool>,
) -> PreparedImport {
    prepare_import_files_with_hook(plan, progress, cancel, |_| {})
}

fn prepare_import_files_with_hook<F>(
    plan: &ImportPlan,
    progress: Arc<Mutex<ImportProgress>>,
    cancel: Arc<AtomicBool>,
    mut after_item: F,
) -> PreparedImport
where
    F: FnMut(usize),
{
    let selected: Vec<usize> = plan
        .candidates
        .iter()
        .enumerate()
        .filter(|(_, candidate)| candidate.decision == ImportDecision::ImportNew)
        .map(|(index, _)| index)
        .collect();
    let total = selected.len();
    resize_progress_items(&progress, plan.candidates.len());
    update_progress(
        &progress,
        ImportStage::Copying,
        0,
        total,
        if plan.storage == ImportStorage::Copy {
            "Copying selected files…"
        } else {
            "Checking referenced paths…"
        },
    );
    let mut prepared = PreparedImport::default();
    for (position, index) in selected.into_iter().enumerate() {
        if is_cancelled(&cancel) {
            prepared.cancelled = true;
            break;
        }
        let candidate = &plan.candidates[index];
        set_progress_item(&progress, index, ImportItemState::Importing);
        let source_changed = !source_matches_review(candidate);
        let canonical = plan.library_root.join("catalog.flux").is_file();
        let result = if source_changed {
            Err("The source file changed or disappeared after review; review it again.".to_owned())
        } else if canonical {
            std::fs::metadata(&candidate.source_path)
                .ok()
                .filter(|metadata| metadata.is_file())
                .ok_or_else(|| {
                    format!(
                        "source is missing or not a regular file: {}",
                        candidate.source_path.display()
                    )
                })
                .and_then(|_| {
                    flux_audio::decode::open_decoder(&candidate.source_path)
                        .map(|_| candidate.source_path.clone())
                        .map_err(|error| {
                            format!(
                                "audio could not be decoded ({}): {error}",
                                candidate.source_path.display()
                            )
                        })
                })
        } else if candidate.source_path.starts_with(&plan.library_root) {
            Ok(candidate.source_path.clone())
        } else if plan.storage == ImportStorage::Reference {
            Err("external source cannot be referenced; choose Copy into the library".to_owned())
        } else {
            copy_reviewed_file(
                &plan.library_root,
                &candidate.source_path,
                candidate.destination.as_deref(),
                &cancel,
            )
        };
        let item = match result {
            Ok(path) => {
                let copied = path != candidate.source_path;
                if copied {
                    prepared.created_files.push(path.clone());
                }
                set_progress_item(&progress, index, ImportItemState::Ready);
                PreparedImportItem {
                    index,
                    final_path: Some(path),
                    copied,
                    error: None,
                }
            }
            Err(error) => {
                set_progress_item(&progress, index, ImportItemState::Failed);
                PreparedImportItem {
                    index,
                    final_path: None,
                    copied: false,
                    error: Some(error),
                }
            }
        };
        prepared.items.push(item);
        after_item(index);
        update_progress(
            &progress,
            ImportStage::Copying,
            position + 1,
            total,
            format!("Preparing files… {}/{}", position + 1, total),
        );
    }

    if is_cancelled(&cancel) {
        prepared.cancelled = true;
    }
    if prepared.cancelled {
        for path in &prepared.created_files {
            let _ = std::fs::remove_file(path);
        }
        update_progress(
            &progress,
            ImportStage::Cancelled,
            0,
            total,
            "Import cancelled; temporary copies were removed and the catalogue was not changed.",
        );
    } else {
        update_progress(
            &progress,
            ImportStage::Completed,
            total,
            total,
            "Files prepared; catalogue changes are ready to commit.",
        );
    }
    prepared
}

// ---------------------------------------------------------- apply phase ---

fn track_from_source(source: &Track, path: PathBuf) -> Track {
    let mut track = Track::new(source.title(), TrackSource::local(path));
    if let Some(artist) = source.artist() {
        track = track.with_artist(artist);
    }
    if let Some(album) = source.album() {
        track = track.with_album(album);
    }
    if let Some(number) = source.track_number() {
        track = track.with_track_number(number);
    }
    if let Some(disc) = source.disc_number() {
        track = track.with_disc_number(disc);
    }
    if let Some(duration) = source.duration() {
        track = track.with_duration(duration);
    }
    track
}

fn set_optional_text(overrides: &mut MetadataOverrides, current: Option<&str>, base: Option<&str>) {
    if current == base {
        return;
    }
    match current {
        Some(value) => overrides.set_album(value.to_owned()),
        None => overrides.clear_album(),
    }
}

fn set_optional_number(
    overrides: &mut MetadataOverrides,
    current: Option<u32>,
    base: Option<u32>,
    set: fn(&mut MetadataOverrides, u32),
    clear: fn(&mut MetadataOverrides),
) {
    if current == base {
        return;
    }
    match current {
        Some(value) => set(overrides, value),
        None => clear(overrides),
    }
}

fn apply_candidate_metadata(
    store: &mut PortableStore,
    track_id: TrackId,
    candidate: &ImportCandidate,
) -> Result<(), String> {
    let Some(stored) = store.get(track_id) else {
        return Err(format!("track {track_id} is not in the portable catalogue"));
    };
    let mut overrides = stored.overrides().clone();
    let (base_title, base_artist, base_album, base_track_number, base_disc_number) =
        candidate.base_fields();

    let title = candidate.title.trim();
    if title.is_empty() {
        overrides.revert_title();
    } else if title != base_title {
        overrides.set_title(title.to_owned());
    }

    set_optional_text(&mut overrides, candidate.album.as_deref(), base_album);
    set_optional_number(
        &mut overrides,
        candidate.track_number,
        base_track_number,
        MetadataOverrides::set_track_number,
        MetadataOverrides::clear_track_number,
    );
    set_optional_number(
        &mut overrides,
        candidate.disc_number,
        base_disc_number,
        MetadataOverrides::set_disc_number,
        MetadataOverrides::clear_disc_number,
    );

    let artist_name = candidate.artist_name.as_deref();
    let artist_changed =
        artist_name != base_artist || candidate.artist_id != candidate.base_artist_id;
    if artist_changed {
        let desired = match (candidate.artist_id, artist_name) {
            (Some(id), _) => Some(id),
            (None, Some(name)) => Some(
                store
                    .resolve_or_create_artist(name)
                    .map_err(|err| format!("could not resolve artist {name:?}: {err}"))?,
            ),
            (None, None) => None,
        };
        if desired.is_some() {
            overrides.revert_artist();
        } else {
            overrides.clear_artist();
        }
        store
            .set_track_artist(track_id, desired)
            .map_err(|err| format!("could not assign artist: {err}"))?;
    } else if candidate.artist_id.is_some() && candidate.base_artist_id.is_none() {
        overrides.revert_artist();
        store
            .set_track_artist(track_id, candidate.artist_id)
            .map_err(|err| format!("could not assign artist: {err}"))?;
    } else if candidate.artist_id.is_none() && base_artist.is_some() && artist_name.is_none() {
        overrides.clear_artist();
        store
            .set_track_artist(track_id, None)
            .map_err(|err| format!("could not clear artist: {err}"))?;
    }

    store
        .set_overrides(track_id, overrides)
        .map_err(|err| format!("could not store metadata overrides: {err}"))?;
    Ok(())
}

fn resolve_import_artist_refs(
    controller: &Controller,
    candidate: &ImportCandidate,
) -> Result<Vec<flux_library::canonical::CanonicalImportArtistRef>, String> {
    use flux_library::canonical::CanonicalImportArtistRef;

    let credits = candidate.credits();
    if credits.is_empty() {
        return Err("At least one credited artist is required.".to_owned());
    }
    let mut refs = Vec::with_capacity(credits.len());
    for credit in credits {
        if let Some(id) = credit.artist_id {
            if controller.artist(id).is_none() {
                return Err(format!("Artist {id} is not in this library."));
            }
            refs.push(CanonicalImportArtistRef::Existing(id));
        } else {
            let name = credit.name.trim();
            if name.is_empty() {
                return Err("Every credit needs a name or an existing artist.".to_owned());
            }
            let normalized = normalized_entity_name(name);
            let matches = controller
                .artists()
                .into_iter()
                .filter(|artist| normalized_entity_name(artist.name()) == normalized)
                .collect::<Vec<_>>();
            match matches.as_slice() {
                [] => refs.push(CanonicalImportArtistRef::Proposed(name.to_owned())),
                [artist] => refs.push(CanonicalImportArtistRef::Existing(artist.id())),
                _ => {
                    return Err(format!(
                        "Several artists normalize to {name:?}; select the intended identity explicitly."
                    ));
                }
            }
        }
    }
    if candidate.owner_index() >= refs.len() {
        return Err("Select a physical owner from the credited artists.".to_owned());
    }
    Ok(refs)
}

pub(crate) struct CanonicalImportJob {
    pub library_root: PathBuf,
    pub library_id: String,
    pub generation: u64,
    pub requests: Vec<flux_library::canonical::CanonicalImportTrackRequest>,
    pub updates: Vec<flux_library::canonical::CanonicalTrackMetadataUpdate>,
}

pub(crate) struct CanonicalImportCompletion {
    request_indices: Vec<usize>,
    update_indices: Vec<usize>,
    update_track_ids: Vec<Option<TrackId>>,
    report: ImportApplyReport,
}

impl CanonicalImportCompletion {
    pub(crate) fn finish(mut self, result: Result<Vec<TrackId>, String>) -> ImportApplyReport {
        match result {
            Ok(ids) => {
                for (index, id) in self.request_indices.iter().copied().zip(ids) {
                    self.report.imported += 1;
                    self.report.items.push(AppliedImportItem {
                        index,
                        track_id: Some(id),
                        state: ImportItemState::Imported,
                        message: "Imported as a separate track".to_owned(),
                    });
                }
                for (index, track_id) in self
                    .update_indices
                    .iter()
                    .copied()
                    .zip(self.update_track_ids.iter().copied())
                {
                    self.report.updated += 1;
                    self.report.items.push(AppliedImportItem {
                        index,
                        track_id,
                        state: ImportItemState::Imported,
                        message: "Existing metadata updated; audio and TrackId preserved"
                            .to_owned(),
                    });
                }
            }
            Err(error) => {
                for index in self
                    .request_indices
                    .iter()
                    .copied()
                    .chain(self.update_indices.iter().copied())
                {
                    self.report.items.push(AppliedImportItem {
                        index,
                        track_id: None,
                        state: ImportItemState::Failed,
                        message: error.clone(),
                    });
                }
            }
        }
        self.report.failed = self
            .report
            .items
            .iter()
            .filter(|item| item.state == ImportItemState::Failed)
            .count();
        self.report.items.sort_by_key(|item| item.index);
        self.report
    }
}

pub(crate) struct CanonicalImportPreparation {
    pub job: CanonicalImportJob,
    pub completion: CanonicalImportCompletion,
}

pub(crate) fn prepare_canonical_import(
    controller: &Controller,
    plan: &ImportPlan,
    prepared: &PreparedImport,
) -> Result<CanonicalImportPreparation, String> {
    use flux_library::canonical::{
        CanonicalImportAlbumRef, CanonicalImportArtistRef, CanonicalImportTrackRequest,
    };

    if plan.storage == ImportStorage::Reference {
        return Err(
            "Canonical libraries copy every import; reference-only storage is disabled.".to_owned(),
        );
    }
    if controller.is_scanning() {
        return Err("A library scan is running; import after it finishes.".to_owned());
    }
    if let Some(target) = &plan.target_album {
        let album = controller
            .album(target.album_id)
            .ok_or_else(|| "Target album is no longer in the library; review again.".to_owned())?;
        if album.owner_artist_id != target.owner_artist_id
            || album.title != target.title
            || album.release_type != target.release_type
            || album.cover != target.cover
            || album.track_order != target.track_order
        {
            return Err("Target album changed since review; review again.".to_owned());
        }
    }

    let prepared_by_index: HashMap<usize, &PreparedImportItem> = prepared
        .items
        .iter()
        .map(|item| (item.index, item))
        .collect();
    let mut report = ImportApplyReport::default();
    let mut requests = Vec::new();
    let mut request_indices = Vec::new();
    let mut updates = Vec::new();
    let mut update_indices = Vec::new();
    for (index, candidate) in plan.candidates.iter().enumerate() {
        match candidate.decision {
            ImportDecision::Skip => {
                report.skipped += 1;
                report.items.push(AppliedImportItem {
                    index,
                    track_id: candidate.status.matched_track(),
                    state: ImportItemState::Skipped,
                    message: "Skipped".to_owned(),
                });
            }
            ImportDecision::UpdateExisting => {
                let Some(existing) = candidate.existing_match() else {
                    report.items.push(AppliedImportItem {
                        index,
                        track_id: None,
                        state: ImportItemState::Failed,
                        message: "No reviewed existing track is available for this update."
                            .to_owned(),
                    });
                    continue;
                };
                if !candidate.status().can_update_metadata() {
                    report.items.push(AppliedImportItem {
                        index,
                        track_id: Some(existing.track_id),
                        state: ImportItemState::Failed,
                        message: "This conflict is not an exact audio match; replacing or updating its audio is not supported. Import separately or skip.".to_owned(),
                    });
                    continue;
                }
                if let Some(target) = &plan.target_album
                    && existing.album_id != Some(target.album_id)
                {
                    report.items.push(AppliedImportItem {
                        index,
                        track_id: Some(existing.track_id),
                        state: ImportItemState::Failed,
                        message: "That duplicate is in another album. The fixed target cannot silently redirect it; use the general import manager or skip."
                            .to_owned(),
                    });
                    continue;
                }
                if !source_matches_review(candidate) {
                    report.items.push(AppliedImportItem {
                        index,
                        track_id: Some(existing.track_id),
                        state: ImportItemState::Failed,
                        message:
                            "The source file changed or disappeared since review; review it again."
                                .to_owned(),
                    });
                    continue;
                }
                let mut refs = if candidate.credits == candidate.base_credits {
                    // The review only changed non-credit metadata. Preserve the
                    // complete existing collaboration credits rather than
                    // rebuilding them from the single editor base credit.
                    existing
                        .credited_artist_ids
                        .iter()
                        .copied()
                        .map(CanonicalImportArtistRef::Existing)
                        .collect::<Vec<_>>()
                } else {
                    match resolve_import_artist_refs(controller, candidate) {
                        Ok(refs) => refs,
                        Err(message) => {
                            report.items.push(AppliedImportItem {
                                index,
                                track_id: Some(existing.track_id),
                                state: ImportItemState::Failed,
                                message,
                            });
                            continue;
                        }
                    }
                };
                let Some(owner) = existing.owner_artist_id else {
                    report.items.push(AppliedImportItem {
                        index,
                        track_id: Some(existing.track_id),
                        state: ImportItemState::Failed,
                        message: "The existing physical owner cannot be resolved.".to_owned(),
                    });
                    continue;
                };
                if !refs.contains(&CanonicalImportArtistRef::Existing(owner)) {
                    // Metadata approval never changes physical ownership. Preserve
                    // the existing owner even when the incoming metadata inferred a
                    // different primary artist.
                    let owner_ref = CanonicalImportArtistRef::Existing(owner);
                    if candidate.owner_index() < refs.len() {
                        refs[candidate.owner_index()] = owner_ref;
                    } else {
                        refs.push(owner_ref);
                    }
                }
                let Some(expected_fingerprint) = existing.fingerprint else {
                    report.items.push(AppliedImportItem {
                        index,
                        track_id: Some(existing.track_id),
                        state: ImportItemState::Failed,
                        message:
                            "The existing managed audio could not be fingerprinted; review again."
                                .to_owned(),
                    });
                    continue;
                };
                updates.push(flux_library::canonical::CanonicalTrackMetadataUpdate {
                    track_id: existing.track_id,
                    expected_fingerprint: Some(expected_fingerprint),
                    expected_album_id: existing.album_id,
                    expected_title: existing.title.clone(),
                    expected_credited_artist_ids: existing.credited_artist_ids.clone(),
                    expected_track_number: existing.track_number,
                    expected_disc_number: existing.disc_number,
                    expected_duration_ms: existing.duration_ms,
                    title: candidate.title().to_owned(),
                    credited_artists: refs,
                    track_number: candidate.track_number(),
                    disc_number: candidate.disc_number(),
                    duration_ms: existing.duration_ms,
                    artwork: candidate.artwork.clone(),
                    album_artwork: candidate.album_artwork.clone(),
                    lyrics: candidate.lyrics.clone(),
                });
                update_indices.push(index);
            }
            ImportDecision::ImportNew => {
                let Some(item) = prepared_by_index.get(&index) else {
                    report.items.push(AppliedImportItem {
                        index,
                        track_id: None,
                        state: ImportItemState::Failed,
                        message: "The file was not prepared for this review.".to_owned(),
                    });
                    continue;
                };
                if let Some(error) = &item.error {
                    report.items.push(AppliedImportItem {
                        index,
                        track_id: None,
                        state: ImportItemState::Failed,
                        message: error.clone(),
                    });
                    continue;
                }
                if item.final_path.is_none() {
                    report.items.push(AppliedImportItem {
                        index,
                        track_id: None,
                        state: ImportItemState::Failed,
                        message: "The source file is unavailable; review again.".to_owned(),
                    });
                    continue;
                }
                if let Some(expected) = candidate.source_fingerprint {
                    match flux_library::canonical::ContentFingerprint::of_file(
                        &candidate.source_path,
                    ) {
                        Ok(actual) if actual == expected => {}
                        _ => {
                            report.items.push(AppliedImportItem {
                                index,
                                track_id: None,
                                state: ImportItemState::Failed,
                                message: "The source file changed since review; review it again."
                                    .to_owned(),
                            });
                            continue;
                        }
                    }
                } else if !candidate.source_path.is_file() {
                    report.items.push(AppliedImportItem {
                        index,
                        track_id: None,
                        state: ImportItemState::Failed,
                        message: "The source file is unavailable; review again.".to_owned(),
                    });
                    continue;
                }
                let refs = match resolve_import_artist_refs(controller, candidate) {
                    Ok(refs) => refs,
                    Err(message) => {
                        report.items.push(AppliedImportItem {
                            index,
                            track_id: None,
                            state: ImportItemState::Failed,
                            message,
                        });
                        continue;
                    }
                };
                if let Some(target) = &plan.target_album {
                    let owner = &refs[candidate.owner_index()];
                    if owner != &CanonicalImportArtistRef::Existing(target.owner_artist_id) {
                        report.items.push(AppliedImportItem {
                            index,
                            track_id: None,
                            state: ImportItemState::Failed,
                            message: "The fixed album owner must remain the physical owner."
                                .to_owned(),
                        });
                        continue;
                    }
                }
                let album = if let Some(target) = &plan.target_album {
                    CanonicalImportAlbumRef::Existing(target.album_id)
                } else if let Some(title) = candidate
                    .album()
                    .map(str::trim)
                    .filter(|title| !title.is_empty())
                {
                    let owner = match &refs[candidate.owner_index()] {
                        CanonicalImportArtistRef::Existing(id) => Some(*id),
                        CanonicalImportArtistRef::Proposed(_) => None,
                    };
                    let normalized = normalized_entity_name(title);
                    let matches = owner.map_or_else(Vec::new, |owner| {
                        controller
                            .albums_owned_by(owner)
                            .into_iter()
                            .filter(|album_id| {
                                controller.album(*album_id).is_some_and(|album| {
                                    normalized_entity_name(&album.title) == normalized
                                })
                            })
                            .collect::<Vec<_>>()
                    });
                    match matches.as_slice() {
                        [album_id] => CanonicalImportAlbumRef::Existing(*album_id),
                        [] => CanonicalImportAlbumRef::ByName {
                            title: title.to_owned(),
                            release_type: candidate.release_type,
                        },
                        _ => {
                            report.items.push(AppliedImportItem {
                                index,
                                track_id: None,
                                state: ImportItemState::Failed,
                                message: format!(
                                    "Several Albums normalize to {title:?}; choose the intended Album explicitly."
                                ),
                            });
                            continue;
                        }
                    }
                } else {
                    CanonicalImportAlbumRef::Standalone
                };
                let suggested_album_art = matches!(
                    candidate.provenance().album_artwork,
                    Some(
                        MetadataSource::Filename
                            | MetadataSource::Folder
                            | MetadataSource::SidecarArtwork
                            | MetadataSource::EmbeddedArtwork
                            | MetadataSource::Fallback
                    )
                );
                let album_artwork = if matches!(album, CanonicalImportAlbumRef::Existing(_))
                    && suggested_album_art
                {
                    // Importing another track into an existing Album must not
                    // replace its explicitly assigned cover with a discovered
                    // suggestion. Only a manual review choice may do that.
                    None
                } else {
                    candidate.album_artwork.clone()
                };
                requests.push(CanonicalImportTrackRequest {
                    source: candidate.source_path().to_path_buf(),
                    title: candidate.title().to_owned(),
                    credited_artists: refs,
                    owner_index: candidate.owner_index(),
                    album,
                    album_participants: candidate
                        .album_participants()
                        .iter()
                        .copied()
                        .map(CanonicalImportArtistRef::Existing)
                        .collect(),
                    track_number: candidate.track_number(),
                    disc_number: candidate.disc_number(),
                    duration_ms: candidate
                        .source_track()
                        .duration()
                        .map(|duration| duration.as_millis() as u64)
                        .or_else(|| crate::technical_duration_ms(candidate.source_path())),
                    artwork: candidate.artwork.clone(),
                    album_artwork,
                    lyrics: candidate.lyrics.clone(),
                    allow_duplicate_content: matches!(
                        candidate.status(),
                        CandidateStatus::SameContent { .. }
                    ),
                    expected_source_fingerprint: candidate.source_fingerprint,
                });
                request_indices.push(index);
            }
        }
    }
    let generation = plan
        .target_album
        .as_ref()
        .map_or(plan.generation, |target| target.generation);
    let library_root = controller
        .canonical_root()
        .ok_or_else(|| "Canonical import requires a canonical library.".to_owned())?
        .to_path_buf();
    let library_id = controller
        .canonical_store
        .as_ref()
        .map(|store| store.library_id().to_owned())
        .ok_or_else(|| "Canonical import requires a canonical library.".to_owned())?;
    let update_track_ids = update_indices
        .iter()
        .map(|index| plan.candidates[*index].status().matched_track())
        .collect();
    Ok(CanonicalImportPreparation {
        job: CanonicalImportJob {
            library_root,
            library_id,
            generation,
            requests,
            updates,
        },
        completion: CanonicalImportCompletion {
            request_indices,
            update_indices,
            update_track_ids,
            report,
        },
    })
}

fn apply_import_plan_canonical(
    controller: &mut Controller,
    plan: &ImportPlan,
    prepared: &PreparedImport,
) -> Result<ImportApplyReport, String> {
    let preparation = prepare_canonical_import(controller, plan, prepared)?;
    let CanonicalImportPreparation { job, completion } = preparation;
    let has_work = !job.requests.is_empty() || !job.updates.is_empty();
    let generation = job.generation;
    let result = if has_work {
        controller.import_review_batch(generation, job.requests, job.updates)
    } else {
        Ok(Vec::new())
    };
    let report = completion.finish(result);
    controller.report_status(format!(
        "Canonical import: {} imported, {} updated, {} failed, {} skipped.",
        report.imported, report.updated, report.failed, report.skipped
    ));
    Ok(report)
}

/// Shared blocking preflight used by both frontends and enforced again by
/// [`apply_import_plan`]. Frontends may present the returned messages
/// differently, but the correctness decisions are identical.
#[must_use]
pub fn import_preflight_issues(controller: &Controller, plan: &ImportPlan) -> Vec<String> {
    import_preflight_issues_with_file_state(controller, plan, true)
}

pub(crate) fn import_preflight_issues_with_file_state(
    controller: &Controller,
    plan: &ImportPlan,
    check_file_state: bool,
) -> Vec<String> {
    let mut issues = Vec::new();
    let active_root = controller
        .canonical_root()
        .or_else(|| controller.portable_root());
    if plan.library_session != controller.library_session()
        || active_root != Some(plan.library_root.as_path())
    {
        issues.push(
            "The active library changed after review. Reopen this draft against the current library."
                .to_owned(),
        );
    }
    if controller.storage_mode() == StorageMode::Canonical
        && plan.storage == ImportStorage::Reference
    {
        issues.push(
            "Canonical libraries require Copy into the library; reference-only storage is disabled."
                .to_owned(),
        );
    }
    if let Some(target) = &plan.target_album {
        match controller.album(target.album_id) {
            Some(album)
                if album.owner_artist_id == target.owner_artist_id
                    && album.title == target.title
                    && album.release_type == target.release_type
                    && album.cover == target.cover
                    && album.track_order == target.track_order => {}
            _ => issues.push(
                "The destination Album changed since review. Choose it again before importing."
                    .to_owned(),
            ),
        }
    }
    for (index, candidate) in plan.candidates.iter().enumerate() {
        if candidate.decision() == ImportDecision::Skip {
            continue;
        }
        let label = candidate.title().to_owned();
        if check_file_state && !source_matches_review(candidate) {
            issues.push(format!(
                "Track {} “{}”: the source file is missing, unreadable, or changed since review.",
                index + 1,
                label
            ));
        }
        if let Some(validation) = candidate.validation_error() {
            issues.push(format!("Track {} “{}”: {validation}", index + 1, label));
        }
        if candidate.decision() == ImportDecision::ImportNew
            && let Some(storage_error) = candidate.storage_error()
        {
            issues.push(format!("Track {} “{}”: {storage_error}", index + 1, label));
        }
        if candidate.decision() == ImportDecision::UpdateExisting {
            match candidate.existing_match() {
                Some(existing)
                    if candidate.status().can_update_metadata()
                        && controller.track(existing.track_id).is_some() => {}
                Some(_) => issues.push(format!(
                    "Track {} “{}”: the reviewed existing Track is no longer available for update.",
                    index + 1,
                    label
                )),
                None => issues.push(format!(
                    "Track {} “{}”: no reviewed existing Track is available for this update.",
                    index + 1,
                    label
                )),
            }
        }
        if let Some(artist) = candidate.artist_id()
            && controller.artist(artist).is_none()
        {
            issues.push(format!(
                "Track {} “{}”: the selected Artist no longer exists.",
                index + 1,
                label
            ));
        }
        for artist in candidate.album_participants() {
            if controller.artist(*artist).is_none() {
                issues.push(format!(
                    "Track {} “{}”: an Album participant no longer exists.",
                    index + 1,
                    label
                ));
            }
        }
        for artist in candidate
            .credits()
            .iter()
            .filter_map(|credit| credit.artist_id)
        {
            if controller.artist(artist).is_none() {
                issues.push(format!(
                    "Track {} “{}”: a credited Artist no longer exists.",
                    index + 1,
                    label
                ));
            }
        }
        for (kind, artwork, expected) in [
            (
                "Track artwork",
                candidate.artwork_path(),
                candidate.artwork_fingerprint(),
            ),
            (
                "Album artwork",
                candidate.album_artwork_path(),
                candidate.album_artwork_fingerprint(),
            ),
        ] {
            if !check_file_state {
                break;
            }
            if let Some(artwork) = artwork {
                let valid = expected.is_some_and(|expected| {
                    flux_library::canonical::ContentFingerprint::of_file(artwork).ok()
                        == Some(expected)
                });
                if !valid {
                    issues.push(format!(
                        "Track {} “{}”: {kind} {} is missing or changed since review.",
                        index + 1,
                        label,
                        artwork.display()
                    ));
                }
            }
        }
        if let (Some(title), Some(owner)) = (candidate.album(), candidate.artist_id()) {
            let normalized = title.trim().to_lowercase();
            let matches = controller
                .albums_owned_by(owner)
                .into_iter()
                .filter(|album| {
                    controller
                        .album(*album)
                        .is_some_and(|album| album.title.trim().to_lowercase() == normalized)
                })
                .count();
            if matches > 1 {
                issues.push(format!(
                    "Track {} “{}”: several Albums normalize to “{}”; choose the intended Album explicitly.",
                    index + 1,
                    label,
                    title
                ));
            }
        }
    }
    issues.sort();
    issues.dedup();
    issues
}

/// Re-bases a reviewed plan after a same-session Organize mutation (creating
/// an Artist/Album/cover) advances the canonical generation. Identity and
/// every review-relevant snapshot are still revalidated before the generation
/// advances, so an unrelated library change cannot silently widen the plan.
pub fn rebase_import_baseline(
    controller: &Controller,
    plan: &mut ImportPlan,
) -> Result<(), String> {
    let active_root = controller
        .canonical_root()
        .or_else(|| controller.portable_root());
    if plan.library_session != controller.library_session()
        || active_root != Some(plan.library_root.as_path())
    {
        return Err(
            "The active library changed; this import review cannot be rebased onto it.".to_owned(),
        );
    }
    if let Some(target) = plan.target_album.as_ref() {
        let album = controller.album(target.album_id).ok_or_else(|| {
            "The destination Album no longer exists; re-select it before importing.".to_owned()
        })?;
        if album.owner_artist_id != target.owner_artist_id
            || album.title != target.title
            || album.release_type != target.release_type
            || album.cover != target.cover
            || album.track_order != target.track_order
        {
            return Err("The destination Album changed; re-select it before importing.".to_owned());
        }
    }
    let generation = controller.generation();
    plan.generation = generation;
    if let Some(target) = plan.target_album.as_mut() {
        target.generation = generation;
    }
    Ok(())
}

/// Applies reviewed decisions and prepared files. This is the only point
/// where import changes enter the catalogue. New tracks are inserted into
/// the runtime library, synced to the portable store, given overrides/artist
/// links, and published through the store's atomic commit protocol.
///
/// # Errors
///
/// A user-facing message when the backend is legacy/read-only/unavailable,
/// a prepared file is missing, the library has a new path conflict, or the
/// catalogue publish fails. Files copied by the preparation phase are never
/// deleted here; a failed publish leaves them as reported recoverable
/// leftovers.
impl Controller {
    /// Publishes a reviewed import plan after [`prepare_import_files`] has
    /// completed. See [`apply_import_plan`] for the exact guarantees.
    ///
    /// # Errors
    ///
    /// The same user-facing failures as [`apply_import_plan`].
    pub fn apply_import_plan(
        &mut self,
        plan: &ImportPlan,
        prepared: &PreparedImport,
    ) -> Result<ImportApplyReport, String> {
        apply_import_plan(self, plan, prepared)
    }
}

/// Applies reviewed decisions and prepared files. This is the only point
/// where import changes enter the catalogue. New tracks are inserted into
/// the runtime library, synced to the portable store, given overrides/artist
/// links, and published through the store's atomic commit protocol.
///
/// # Errors
///
/// A user-facing message when the backend is legacy/read-only/unavailable,
/// a prepared file is missing, the library has a new path conflict, or the
/// catalogue publish fails. Files copied by the preparation phase are never
/// deleted here; a failed publish leaves them as reported recoverable
/// leftovers.
pub fn apply_import_plan(
    controller: &mut Controller,
    plan: &ImportPlan,
    prepared: &PreparedImport,
) -> Result<ImportApplyReport, String> {
    controller.background_mutation_guard()?;
    if plan.cancelled || prepared.cancelled {
        return Err("The import was cancelled; no catalogue changes were made.".to_owned());
    }
    // File-state races are itemized per prepared candidate by the backend below;
    // every plan-wide/identity/decision rule is still shared and enforced here.
    let preflight = import_preflight_issues_with_file_state(controller, plan, false);
    if !preflight.is_empty() {
        return Err(format!(
            "Import preflight found {} blocking issue(s); nothing was copied or published.\n{}",
            preflight.len(),
            preflight.join("\n")
        ));
    }
    if controller.storage_mode() == StorageMode::Canonical {
        return apply_import_plan_canonical(controller, plan, prepared);
    }
    if controller.storage_mode() != StorageMode::Portable {
        return Err(
            "Importing requires a portable library. Create or open one in Library setup."
                .to_owned(),
        );
    }
    if controller.is_scanning() {
        return Err("A library scan is running; import after it finishes.".to_owned());
    }
    if controller.portable_recovery().is_some() {
        return Err(crate::PORTABLE_RECOVERY_READ_ONLY.to_owned());
    }
    let Some(library) = controller.library.as_mut() else {
        return Err("A library scan is running; import after it finishes.".to_owned());
    };
    let Some(store) = controller.portable_store.as_mut() else {
        return Err(crate::PORTABLE_STORE_UNAVAILABLE.to_owned());
    };

    let mut report = ImportApplyReport::default();
    let mut inserts: Vec<(usize, TrackId)> = Vec::new();
    let mut updates: Vec<(usize, TrackId)> = Vec::new();
    let prepared_by_index: HashMap<usize, &PreparedImportItem> = prepared
        .items
        .iter()
        .map(|item| (item.index, item))
        .collect();

    for (index, candidate) in plan.candidates.iter().enumerate() {
        match candidate.decision {
            ImportDecision::Skip => {
                report.skipped += 1;
                report.items.push(AppliedImportItem {
                    index,
                    track_id: candidate.status.matched_track(),
                    state: ImportItemState::Skipped,
                    message: "Skipped".to_owned(),
                });
            }
            ImportDecision::UpdateExisting => {
                let Some(id) = candidate.status.matched_track() else {
                    report.items.push(AppliedImportItem {
                        index,
                        track_id: None,
                        state: ImportItemState::Failed,
                        message: "No existing track to update.".to_owned(),
                    });
                    continue;
                };
                if store.get(id).is_none() {
                    report.items.push(AppliedImportItem {
                        index,
                        track_id: Some(id),
                        state: ImportItemState::Failed,
                        message: "The existing track is no longer in the catalogue.".to_owned(),
                    });
                    continue;
                }
                if !source_matches_review(candidate) {
                    report.items.push(AppliedImportItem {
                        index,
                        track_id: Some(id),
                        state: ImportItemState::Failed,
                        message:
                            "The source file changed or disappeared since review; review it again."
                                .to_owned(),
                    });
                    continue;
                }
                updates.push((index, id));
            }
            ImportDecision::ImportNew => {
                let Some(item) = prepared_by_index.get(&index) else {
                    report.items.push(AppliedImportItem {
                        index,
                        track_id: None,
                        state: ImportItemState::Failed,
                        message: "The file was not prepared.".to_owned(),
                    });
                    continue;
                };
                let Some(final_path) = item.final_path.as_ref() else {
                    report.items.push(AppliedImportItem {
                        index,
                        track_id: None,
                        state: ImportItemState::Failed,
                        message: item
                            .error
                            .clone()
                            .unwrap_or_else(|| "The file could not be prepared.".to_owned()),
                    });
                    continue;
                };
                if library.id_for_path(final_path).is_some() {
                    report.items.push(AppliedImportItem {
                        index,
                        track_id: None,
                        state: ImportItemState::Failed,
                        message: "Another catalogue record now owns this path.".to_owned(),
                    });
                    continue;
                }
                let track = track_from_source(candidate.source_track(), final_path.clone());
                let id = library.insert(track);
                inserts.push((index, id));
            }
        }
    }

    if inserts.is_empty() && updates.is_empty() {
        report.failed = report
            .items
            .iter()
            .filter(|item| item.state == ImportItemState::Failed)
            .count();
        return Ok(report);
    }

    let sync = sync_library_to_portable_store(library, store)
        .map_err(|err| format!("Could not sync imported tracks into the catalogue: {err}"))?;
    if !sync.skipped.is_empty() {
        return Err(format!(
            "{} imported file(s) could not be stored in the portable catalogue.",
            sync.skipped.len()
        ));
    }

    for (index, id) in inserts.iter().chain(updates.iter()) {
        let candidate = &plan.candidates[*index];
        apply_candidate_metadata(store, *id, candidate)
            .map_err(|err| format!("Could not apply reviewed metadata: {err}"))?;
        report.items.push(AppliedImportItem {
            index: *index,
            track_id: Some(*id),
            state: ImportItemState::Imported,
            message: if candidate.decision == ImportDecision::UpdateExisting {
                "Updated existing track".to_owned()
            } else {
                "Imported".to_owned()
            },
        });
    }
    store
        .commit()
        .map_err(|err| format!("Could not publish the import: {err}"))?;

    report.imported = inserts.len();
    report.updated = updates.len();
    report.failed = report
        .items
        .iter()
        .filter(|item| item.state == ImportItemState::Failed)
        .count();
    report.items.sort_by_key(|item| item.index);
    controller.refresh_from_store();
    controller.sync_default_queue();
    controller.outbox.push(ControllerEvent::LibraryChanged);
    controller.report_status(format!(
        "Import complete: {} new track(s), {} updated, {} skipped.",
        report.imported, report.updated, report.skipped
    ));
    Ok(report)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};

    use flux_audio::engine::EngineHandle;
    use flux_audio::output::NullControl;
    use flux_core::TrackId;

    use crate::{AudioStatus, Controller, create_canonical_library, create_portable_library};

    use super::{
        ArtistId, CandidateStatus, ImportAlbumTarget, ImportCredit, ImportDecision,
        ImportItemState, ImportPlan, ImportProgress, ImportRequest, ImportStage, ImportStorage,
        MetadataSource, prepare_import_files, prepare_import_files_with_hook, prepare_import_plan,
    };

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(test: &str) -> Self {
            static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let unique = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "flux-import-test-{}-{test}-{unique}",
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

    fn wav(dir: &Path, name: &str, frames: usize, value: f32) -> PathBuf {
        let path = dir.join(name);
        fs::create_dir_all(path.parent().expect("parent")).expect("parents");
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 44_100,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(&path, spec).expect("wav");
        let sample = (value * 32_767.0) as i32;
        for _ in 0..frames {
            writer.write_sample(sample).expect("sample");
        }
        writer.finalize().expect("finalize");
        path
    }

    fn image_file(dir: &Path, name: &str, format: image::ImageFormat) -> PathBuf {
        let path = dir.join(name);
        fs::create_dir_all(path.parent().expect("parent")).expect("parents");
        image::RgbaImage::from_pixel(2, 2, image::Rgba([255, 102, 204, 255]))
            .save_with_format(&path, format)
            .expect("image");
        path
    }

    fn portable_controller(root: &Path) -> (Controller, NullControl) {
        fs::create_dir_all(root).expect("root");
        create_portable_library(root).expect("portable library");
        let (engine, control) = EngineHandle::spawn_null(48_000, 1);
        let controller = Controller::new_portable(engine, AudioStatus::Ready, root)
            .expect("open portable controller");
        (controller, control)
    }

    fn reopen_portable(root: &Path) -> (Controller, NullControl) {
        let (engine, control) = EngineHandle::spawn_null(48_000, 1);
        let controller = Controller::new_portable(engine, AudioStatus::Ready, root)
            .expect("reopen portable controller");
        (controller, control)
    }

    fn request(
        controller: &Controller,
        sources: Vec<PathBuf>,
        recursive: bool,
        storage: ImportStorage,
    ) -> ImportRequest {
        ImportRequest {
            sources,
            recursive,
            storage,
            library_root: controller.portable_root().expect("portable").to_path_buf(),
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

    fn canonical_request(
        controller: &Controller,
        root: &Path,
        sources: Vec<PathBuf>,
        target_album: Option<ImportAlbumTarget>,
    ) -> ImportRequest {
        ImportRequest {
            sources,
            recursive: false,
            storage: ImportStorage::Copy,
            library_root: controller
                .canonical_root()
                .or_else(|| controller.portable_root())
                .unwrap_or(root)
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
            target_album,
            generation: controller.generation(),
            library_session: controller.library_session(),
        }
    }

    fn canonical_controller(root: &Path) -> (Controller, NullControl) {
        create_canonical_library(root).expect("canonical library");
        let (engine, control) = EngineHandle::spawn_null(48_000, 1);
        let controller = Controller::new_canonical(engine, AudioStatus::Ready, root)
            .expect("canonical controller");
        (controller, control)
    }

    fn plan(
        controller: &Controller,
        sources: Vec<PathBuf>,
        recursive: bool,
        storage: ImportStorage,
    ) -> (ImportPlan, Arc<Mutex<ImportProgress>>, Arc<AtomicBool>) {
        let progress = Arc::new(Mutex::new(ImportProgress::default()));
        let cancel = Arc::new(AtomicBool::new(false));
        let plan = prepare_import_plan(
            request(controller, sources, recursive, storage),
            Arc::clone(&progress),
            Arc::clone(&cancel),
        );
        (plan, progress, cancel)
    }

    fn prepare(
        plan: &ImportPlan,
        progress: Arc<Mutex<ImportProgress>>,
        cancel: Arc<AtomicBool>,
    ) -> super::PreparedImport {
        prepare_import_files(plan, progress, cancel)
    }

    fn prepared_for(plan: &ImportPlan) -> super::PreparedImport {
        prepare_import_files(
            plan,
            Arc::new(Mutex::new(ImportProgress::default())),
            Arc::new(AtomicBool::new(false)),
        )
    }

    #[test]
    fn folder_discovery_respects_recursive_and_ignores_duplicate_paths() {
        let dir = TempDir::new("discover");
        let root = dir.path().join("library");
        let (controller, _control) = portable_controller(&root);
        let source = dir.path().join("source");
        wav(&source, "top.wav", 441, 0.1);
        wav(&source, "nested/deep.wav", 441, 0.2);
        wav(&source, ".flux/internal.wav", 441, 0.3);
        fs::write(source.join("notes.txt"), b"not audio").expect("notes");

        let (shallow, progress, _cancel) = plan(
            &controller,
            vec![source.clone()],
            false,
            ImportStorage::Copy,
        );
        assert!(!shallow.cancelled);
        assert_eq!(shallow.candidates.len(), 1);
        assert_eq!(shallow.candidates[0].title(), "top");
        assert!(shallow.candidates[0].metadata_incomplete());
        assert!(
            shallow
                .issues
                .iter()
                .any(|issue| issue.path().ends_with("notes.txt"))
        );
        assert_eq!(
            progress.lock().expect("progress").stage,
            ImportStage::Completed
        );

        let (deep, _progress, _cancel) = plan(
            &controller,
            vec![source.clone(), source],
            true,
            ImportStorage::Copy,
        );
        assert_eq!(deep.candidates.len(), 2, "nested files are found once");
        assert!(
            deep.candidates
                .iter()
                .any(|candidate| candidate.title() == "deep")
        );

        let empty = dir.path().join("empty");
        fs::create_dir_all(&empty).expect("empty directory");
        let (empty_plan, _progress, _cancel) =
            plan(&controller, vec![empty.clone()], true, ImportStorage::Copy);
        assert!(empty_plan.candidates.is_empty());
        assert!(
            empty_plan.issues.iter().any(|issue| {
                issue.path() == empty
                    && issue
                        .reason()
                        .contains("no supported audio files were discovered")
            }),
            "{:?}",
            empty_plan.issues
        );
        controller.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn plan_keeps_valid_siblings_when_a_nested_directory_is_unreadable() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new("discover-unreadable");
        let root = dir.path().join("library");
        let (controller, _control) = portable_controller(&root);
        let source = dir.path().join("source");
        wav(&source, "good.wav", 441, 0.1);
        let blocked = source.join("blocked");
        fs::create_dir_all(&blocked).expect("blocked dir");
        wav(&blocked, "hidden.wav", 441, 0.2);
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o000))
            .expect("make nested dir unreadable");
        let (plan, _progress, _cancel) = plan(&controller, vec![source], true, ImportStorage::Copy);
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o755))
            .expect("restore permissions");
        assert_eq!(plan.candidates.len(), 1);
        assert_eq!(plan.candidates[0].title(), "good");
        assert!(
            plan.issues.iter().any(|issue| issue.path() == blocked),
            "{:?}",
            plan.issues
        );
        controller.shutdown();
    }

    #[test]
    fn exact_path_and_content_duplicates_update_without_changing_ids_or_queue() {
        let dir = TempDir::new("duplicates");
        let root = dir.path().join("library");
        let (mut controller, _control) = portable_controller(&root);
        let canonical_root = root.canonicalize().expect("canonical");
        let source = wav(&canonical_root, "one.wav", 4_410, 0.2);

        let (first, progress, cancel) = plan(
            &controller,
            vec![source.clone()],
            false,
            ImportStorage::Reference,
        );
        assert_eq!(first.candidates.len(), 1);
        assert!(matches!(first.candidates[0].status(), CandidateStatus::New));
        let prepared = prepare(&first, progress, cancel);
        assert!(prepared.items[0].error.is_none());
        let applied = controller
            .apply_import_plan(&first, &prepared)
            .expect("first import");
        assert_eq!(applied.imported, 1);
        let id = controller.tracks()[0].0;
        let queue_current = controller.current_queue_entry_id();

        let (mut second, progress, cancel) = plan(
            &controller,
            vec![source.clone()],
            false,
            ImportStorage::Reference,
        );
        assert!(matches!(
            second.candidates[0].status(),
            CandidateStatus::ExistingPath(existing) if *existing == id
        ));
        assert_eq!(second.candidates[0].decision(), ImportDecision::Skip);
        assert!(!second.can_import());
        second.candidates[0].set_decision(ImportDecision::UpdateExisting);
        second.candidates[0].set_title("Updated one");
        assert!(second.can_import());
        let prepared = prepare(&second, progress, cancel);
        let applied = controller
            .apply_import_plan(&second, &prepared)
            .expect("update import");
        assert_eq!(applied.updated, 1);
        assert_eq!(controller.tracks()[0].0, id);
        assert_eq!(
            controller.track(id).map(|track| track.title()),
            Some("Updated one")
        );
        assert_eq!(controller.current_queue_entry_id(), queue_current);

        // Identical bytes at a different path are reported as potential
        // content duplicates, never silently added.
        let copy = canonical_root.join("one-copy.wav");
        fs::copy(&source, &copy).expect("copy fixture");
        let (mut content, progress, cancel) =
            plan(&controller, vec![copy], false, ImportStorage::Reference);
        assert!(matches!(
            content.candidates[0].status(),
            CandidateStatus::SameContent {
                track_id: Some(existing),
                ..
            } if *existing == id
        ));
        assert_eq!(content.candidates[0].decision(), ImportDecision::Skip);
        content.candidates[0].set_decision(ImportDecision::ImportNew);
        let prepared = prepare(&content, progress, cancel);
        let applied = controller
            .apply_import_plan(&content, &prepared)
            .expect("separate duplicate import");
        assert_eq!(applied.imported, 1);
        assert_eq!(controller.tracks().len(), 2);
        assert!(
            controller
                .tracks()
                .iter()
                .all(|(track_id, _)| *track_id == id || *track_id != id)
        );
        controller.shutdown();
    }

    #[test]
    fn reviewed_edits_copy_safely_and_survive_restart() {
        let dir = TempDir::new("reviewed");
        let root = dir.path().join("library");
        let (mut controller, _control) = portable_controller(&root);
        let canonical_root = root.canonicalize().expect("canonical");
        let existing = wav(&canonical_root, "song.wav", 4_410, -0.2);
        let existing_bytes = fs::read(&existing).expect("bytes");
        let source_dir = dir.path().join("Reviewed Artist/Base album");
        let source = wav(&source_dir, "song.wav", 4_410, 0.3);
        let source_bytes = fs::read(&source).expect("source bytes");

        let (mut plan, progress, cancel) = plan(
            &controller,
            vec![source.clone()],
            false,
            ImportStorage::Copy,
        );
        assert_eq!(plan.candidates.len(), 1);
        assert!(
            plan.candidates[0]
                .destination()
                .is_some_and(|path| path.ends_with("song (1).wav")),
            "collision-safe destination preview"
        );
        plan.candidates[0].set_title("Reviewed title");
        plan.candidates[0].set_album(Some("Reviewed album".to_owned()));
        plan.candidates[0].set_artist_name(Some("Reviewed Artist".to_owned()));
        assert_eq!(plan.candidates[0].artist_name(), Some("Reviewed Artist"));
        plan.candidates[0].set_track_number(Some(2));
        let prepared = prepare(&plan, progress, cancel);
        assert_eq!(prepared.created_files.len(), 1);
        assert_eq!(fs::read(&existing).expect("existing"), existing_bytes);
        assert_eq!(fs::read(&source).expect("source"), source_bytes);
        let applied = controller
            .apply_import_plan(&plan, &prepared)
            .expect("reviewed import");
        assert_eq!(applied.imported, 1);
        let new_track = controller
            .tracks()
            .iter()
            .find(|(_, track)| track.title() == "Reviewed title")
            .map(|(id, track)| (*id, track.source().path().to_path_buf()))
            .expect("imported track");
        assert_ne!(new_track.1, existing);
        assert_eq!(
            controller.track(new_track.0).and_then(crate::Track::artist),
            Some("Reviewed Artist")
        );
        assert_eq!(
            controller.track(new_track.0).and_then(crate::Track::album),
            Some("Reviewed album")
        );
        assert_eq!(controller.artists().len(), 1);
        let artist_id = controller
            .track_artist_id(new_track.0)
            .expect("stable artist");
        let stored = controller
            .portable_store
            .as_ref()
            .and_then(|store| store.get(new_track.0))
            .expect("stored imported track");
        assert_eq!(
            stored.tags().title.as_deref(),
            Some("song"),
            "the source tag/fallback snapshot stays separate from the review edit"
        );
        assert_eq!(
            stored.overrides().title(),
            Some(Some("Reviewed title")),
            "the reviewed title is a Flux override"
        );
        assert_eq!(stored.overrides().album(), Some(Some("Reviewed album")));
        let imported_id = new_track.0;
        controller.shutdown();

        let (reopened, _control) = reopen_portable(&root);
        assert_eq!(
            reopened.track(imported_id).map(crate::Track::title),
            Some("Reviewed title")
        );
        assert_eq!(
            reopened.track(imported_id).and_then(crate::Track::artist),
            Some("Reviewed Artist")
        );
        assert_eq!(reopened.track_artist_id(imported_id), Some(artist_id));
        assert_eq!(fs::read(&source).expect("source"), source_bytes);
        reopened.shutdown();
    }

    #[test]
    fn reference_mode_blocks_external_sources_and_copy_previews_are_unique() {
        let dir = TempDir::new("storage");
        let root = dir.path().join("library");
        let (controller, _control) = portable_controller(&root);
        let source = wav(&dir.path().join("external"), "unicode-café.wav", 441, 0.1);
        let (mut plan, _progress, _cancel) =
            plan(&controller, vec![source], false, ImportStorage::Reference);
        assert!(plan.candidates[0].storage_error().is_some());
        assert!(!plan.can_import());
        plan.set_storage(ImportStorage::Copy);
        assert!(plan.can_import());
        assert!(
            plan.candidates[0]
                .destination()
                .is_some_and(|path| path.ends_with("unicode-café.wav"))
        );
        controller.shutdown();
    }

    #[test]
    fn reviewed_destination_collision_is_reported_instead_of_silently_renamed() {
        let dir = TempDir::new("destination-collision");
        let root = dir.path().join("library");
        let (mut controller, _control) = portable_controller(&root);
        let source = wav(&dir.path().join("source"), "collision.wav", 441, 0.1);
        let (plan, progress, cancel) = plan(&controller, vec![source], false, ImportStorage::Copy);
        let destination = plan.candidates[0]
            .destination()
            .expect("reviewed destination")
            .to_path_buf();
        fs::write(&destination, b"appeared after review").expect("occupy destination");
        let prepared = prepare(&plan, progress, cancel);
        assert!(prepared.created_files.is_empty());
        assert!(
            prepared.items[0]
                .error
                .as_deref()
                .is_some_and(|error| error.contains("now exists")),
            "{:?}",
            prepared.items
        );
        let report = controller
            .apply_import_plan(&plan, &prepared)
            .expect("collision is itemized");
        assert_eq!(report.imported, 0);
        assert_eq!(report.failed, 1);
        assert_eq!(
            fs::read(&destination).expect("occupied file"),
            b"appeared after review"
        );
        controller.shutdown();
    }

    #[test]
    fn invalid_sources_and_partial_copy_failures_are_itemized() {
        let dir = TempDir::new("partial");
        let root = dir.path().join("library");
        let (mut controller, _control) = portable_controller(&root);
        let source_dir = dir.path().join("source");
        let good = wav(&source_dir, "good.wav", 441, 0.1);
        let vanished = wav(&source_dir, "vanished.wav", 441, 0.2);
        let unsupported = source_dir.join("notes.txt");
        fs::write(&unsupported, b"text").expect("notes");
        let (plan, progress, cancel) = plan(
            &controller,
            vec![
                good.clone(),
                vanished.clone(),
                unsupported,
                dir.path().join("missing.wav"),
            ],
            false,
            ImportStorage::Copy,
        );
        assert_eq!(plan.candidates.len(), 2);
        assert!(plan.issues.len() >= 2, "{:?}", plan.issues);
        fs::remove_file(&vanished).expect("vanish");
        let prepared = prepare(&plan, progress, cancel);
        assert_eq!(prepared.items.len(), 2);
        let failed = prepared
            .items
            .iter()
            .find(|item| item.error.is_some())
            .expect("one copy failure");
        assert!(failed.final_path.is_none());
        let applied = controller
            .apply_import_plan(&plan, &prepared)
            .expect("partial import");
        assert_eq!(applied.imported, 1);
        assert_eq!(applied.failed, 1);
        assert_eq!(controller.tracks().len(), 1);
        assert!(controller.tracks()[0].1.title() == "good");
        controller.shutdown();
    }

    #[test]
    fn portable_source_changed_after_plan_is_failed_alone() {
        let dir = TempDir::new("portable-source-race");
        let root = dir.path().join("library");
        let (mut controller, _control) = portable_controller(&root);
        let source_dir = dir.path().join("source");
        let good = wav(&source_dir, "good.wav", 4_410, 0.2);
        let changed = wav(&source_dir, "changed.wav", 4_410, 0.4);
        let (plan, progress, cancel) = plan(
            &controller,
            vec![good, changed.clone()],
            false,
            ImportStorage::Copy,
        );
        fs::write(&changed, b"replaced after plan").expect("replace source");
        let prepared = prepare(&plan, progress, cancel);
        assert_eq!(
            prepared
                .items
                .iter()
                .filter(|item| item.error.is_some())
                .count(),
            1
        );
        let report = controller
            .apply_import_plan(&plan, &prepared)
            .expect("partial portable import");
        assert_eq!(report.imported, 1);
        assert_eq!(report.failed, 1);
        assert_eq!(controller.tracks().len(), 1);
        assert_eq!(controller.tracks()[0].1.title(), "good");
        controller.shutdown();
    }

    #[test]
    fn cancellation_removes_copies_and_never_publishes_a_catalogue_entry() {
        let dir = TempDir::new("cancel");
        let root = dir.path().join("library");
        let (mut controller, _control) = portable_controller(&root);
        let source = wav(&dir.path().join("source"), "cancel.wav", 441, 0.1);
        let (plan, progress, cancel) = plan(&controller, vec![source], false, ImportStorage::Copy);
        cancel.store(true, std::sync::atomic::Ordering::Release);
        let prepared = prepare_import_files(&plan, progress, cancel);
        assert!(prepared.cancelled);
        assert!(prepared.created_files.is_empty());
        assert!(controller.apply_import_plan(&plan, &prepared).is_err());
        assert_eq!(controller.tracks().len(), 0);
        controller.shutdown();
    }

    #[test]
    fn cancellation_after_the_last_copy_still_removes_temporary_files() {
        let dir = TempDir::new("cancel-last");
        let root = dir.path().join("library");
        let (mut controller, _control) = portable_controller(&root);
        let source = wav(&dir.path().join("source"), "cancel-last.wav", 441, 0.1);
        let (plan, progress, cancel) = plan(&controller, vec![source], false, ImportStorage::Copy);
        let hook_cancel = Arc::clone(&cancel);
        let prepared =
            prepare_import_files_with_hook(&plan, progress, Arc::clone(&cancel), move |_| {
                hook_cancel.store(true, std::sync::atomic::Ordering::Release)
            });
        assert!(prepared.cancelled);
        assert!(
            prepared.created_files.iter().all(|path| !path.exists()),
            "cancel-left copies remain on disk"
        );
        assert!(controller.apply_import_plan(&plan, &prepared).is_err());
        assert_eq!(controller.tracks().len(), 0);
        controller.shutdown();
    }

    #[test]
    fn progress_items_and_stages_track_the_actual_work() {
        let dir = TempDir::new("progress");
        let root = dir.path().join("library");
        let (controller, _control) = portable_controller(&root);
        let source = wav(&dir.path().join("source"), "progress.wav", 441, 0.1);
        let (plan, progress, cancel) = plan(&controller, vec![source], false, ImportStorage::Copy);
        let captured = progress.lock().expect("progress").clone();
        assert_eq!(captured.stage, ImportStage::Completed);
        assert_eq!(captured.total, 1);
        assert_eq!(captured.items, vec![ImportItemState::Ready]);
        let prepared = prepare_import_files(&plan, progress, cancel);
        assert_eq!(prepared.items[0].index, 0);
        assert!(prepared.items[0].copied);
        assert_eq!(controller.tracks().len(), 0);
        controller.shutdown();
    }

    #[test]
    fn similar_metadata_is_reported_but_not_treated_as_identity() {
        let dir = TempDir::new("similar-meta");
        let root = dir.path().join("library");
        let (mut controller, _control) = portable_controller(&root);
        let canonical_root = root.canonicalize().expect("canonical");
        let first = wav(
            &canonical_root.join("Artist/Album"),
            "same-name.wav",
            441,
            0.1,
        );
        let (first_plan, progress, cancel) =
            plan(&controller, vec![first], false, ImportStorage::Reference);
        let prepared = prepare(&first_plan, progress, cancel);
        controller
            .apply_import_plan(&first_plan, &prepared)
            .expect("first");
        let id = controller.tracks()[0].0;

        let second_dir = dir.path().join("other/Artist/Album");
        let second = wav(&second_dir, "same-name.wav", 441, -0.4);
        let (second_plan, _progress, _cancel) =
            plan(&controller, vec![second], false, ImportStorage::Copy);
        assert!(matches!(
            second_plan.candidates[0].status(),
            CandidateStatus::SimilarMetadata(existing) if *existing == id
        ));
        assert_eq!(
            second_plan.candidates[0].decision(),
            ImportDecision::ImportNew
        );
        assert!(second_plan.can_import());
        controller.shutdown();
    }

    #[test]
    fn cancellation_during_copy_removes_only_this_run_s_completed_copies() {
        let dir = TempDir::new("cancel-copy");
        let root = dir.path().join("library");
        let (mut controller, _control) = portable_controller(&root);
        let source_dir = dir.path().join("source");
        let one = wav(&source_dir, "one.wav", 44_100, 0.1);
        let two = wav(&source_dir, "two.wav", 44_100, 0.2);
        let (plan, progress, cancel) =
            plan(&controller, vec![one, two], false, ImportStorage::Copy);
        let prepared =
            super::prepare_import_files_with_hook(&plan, progress, Arc::clone(&cancel), |_| {
                cancel.store(true, std::sync::atomic::Ordering::Release)
            });
        assert!(prepared.cancelled);
        assert_eq!(prepared.created_files.len(), 1);
        assert!(
            prepared.created_files.iter().all(|path| !path.exists()),
            "partial run copies are removed on cancellation"
        );
        assert!(controller.apply_import_plan(&plan, &prepared).is_err());
        assert_eq!(controller.tracks().len(), 0);
        controller.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn catalogue_publish_failure_keeps_copied_files_and_retry_persists() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new("publish-fail");
        let root = dir.path().join("library");
        let (mut controller, _control) = portable_controller(&root);
        let source = wav(&dir.path().join("source"), "publish.wav", 441, 0.1);
        let (mut plan, progress, cancel) =
            plan(&controller, vec![source], false, ImportStorage::Copy);
        plan.candidates[0].set_title("Pending title".to_owned());
        let prepared = prepare(&plan, progress, cancel);
        let copied = prepared.created_files[0].clone();
        let flux_dir = root.join(".flux");
        fs::set_permissions(&flux_dir, fs::Permissions::from_mode(0o555))
            .expect("read-only catalogue");
        let error = controller
            .apply_import_plan(&plan, &prepared)
            .expect_err("publish must fail");
        fs::set_permissions(&flux_dir, fs::Permissions::from_mode(0o755))
            .expect("restore catalogue permissions");
        assert!(error.contains("Could not publish"), "{error}");
        assert!(
            copied.exists(),
            "recoverable copied file is reported/left in place"
        );
        let published = flux_library::PortableStore::open(&root)
            .expect("open store")
            .store;
        assert_eq!(
            published.len(),
            0,
            "failed publish wrote no catalogue record"
        );
        drop(published);
        controller
            .save_index()
            .expect("retry commit persists pending reviewed import");
        let reopened = flux_library::PortableStore::open(&root)
            .expect("reopen")
            .store;
        assert_eq!(reopened.len(), 1);
        assert_eq!(
            reopened
                .get(TrackId::new(1))
                .map(|track| track.effective_metadata().title),
            Some("Pending title".to_owned())
        );
        controller.shutdown();
    }

    #[test]
    fn same_album_embedded_artwork_reuses_one_review_candidate() {
        let dir = TempDir::new("same-album-embedded-art");
        let root = dir.path().join("FluxLibrary");
        let source_dir = dir.path().join("source/Nirvana/Nevermind");
        fs::create_dir_all(&source_dir).expect("source dirs");
        let first = source_dir.join("Lithium.flac");
        let second = source_dir.join("Come as You Are.flac");
        let fixture = include_bytes!("../../flux-library/tests/fixtures/tagged.flac");
        fs::write(&first, fixture).expect("first flac");
        fs::write(&second, fixture).expect("second flac");
        let (controller, _control) = canonical_controller(&root);
        let plan = prepare_import_plan(
            canonical_request(&controller, &root, vec![first, second], None),
            Arc::new(Mutex::new(ImportProgress::default())),
            Arc::new(AtomicBool::new(false)),
        );
        assert_eq!(plan.candidates.len(), 2);
        let album = plan.candidates[0]
            .album()
            .expect("fixture album")
            .to_owned();
        assert_eq!(plan.candidates[1].album(), Some(album.as_str()));
        let first_art = plan.candidates[0]
            .album_artwork_path()
            .expect("first embedded artwork");
        let second_art = plan.candidates[1]
            .album_artwork_path()
            .expect("second embedded artwork");
        assert_eq!(
            first_art, second_art,
            "the same Album must publish one consistent cover candidate"
        );
        assert!(
            plan.candidates[1]
                .sidecar_notes()
                .iter()
                .any(|note| note.contains("reused"))
        );
        controller.shutdown();
    }

    #[test]
    fn cancellation_before_scanning_returns_a_cancelled_plan_without_writes() {
        let dir = TempDir::new("cancel-scan");
        let root = dir.path().join("library");
        let (controller, _control) = portable_controller(&root);
        let source = wav(&dir.path().join("source"), "scan.wav", 441, 0.1);
        let progress = Arc::new(Mutex::new(ImportProgress::default()));
        let cancel = Arc::new(AtomicBool::new(true));
        let plan = prepare_import_plan(
            request(&controller, vec![source], false, ImportStorage::Copy),
            progress,
            cancel,
        );
        assert!(plan.cancelled);
        assert!(plan.candidates.is_empty());
        assert_eq!(controller.tracks().len(), 0);
        controller.shutdown();
    }

    #[test]
    fn sidecar_lyrics_and_artwork_are_discovered_as_reviewable_suggestions() {
        let dir = TempDir::new("sidecar-discovery");
        let root = dir.path().join("FluxLibrary");
        let source_dir = dir.path().join("Artist/Album");
        fs::create_dir_all(&source_dir).expect("source dirs");
        let source = wav(&source_dir, "01 - Song.wav", 4_410, 0.2);
        fs::write(
            source_dir.join("01 - SONG.LRC"),
            b"[00:01.00]sidecar lyrics\n",
        )
        .expect("lyrics");
        image_file(&source_dir, "01 - SONG.PNG", image::ImageFormat::Png);
        image_file(&source_dir, "cover.png", image::ImageFormat::Png);
        let (controller, _control) = canonical_controller(&root);
        let request = canonical_request(&controller, &root, vec![source], None);
        let plan = prepare_import_plan(
            request,
            Arc::new(Mutex::new(ImportProgress::default())),
            Arc::new(AtomicBool::new(false)),
        );
        let candidate = &plan.candidates[0];
        assert_eq!(candidate.lyrics_text(), Some("[00:01.00]sidecar lyrics\n"));
        assert!(
            candidate
                .lyrics_source_path()
                .is_some_and(|path| path.ends_with("01 - SONG.LRC"))
        );
        assert!(
            candidate
                .artwork_path()
                .is_some_and(|path| path.ends_with("01 - SONG.PNG"))
        );
        assert!(
            candidate
                .album_artwork_path()
                .is_some_and(|path| path.ends_with("cover.png"))
        );
        assert_eq!(
            candidate.provenance().lyrics,
            Some(MetadataSource::SidecarLyrics)
        );
        assert_eq!(
            candidate.provenance().artwork,
            Some(MetadataSource::SidecarArtwork)
        );
        assert_eq!(
            candidate.provenance().album_artwork,
            Some(MetadataSource::SidecarArtwork)
        );
        let summary = candidate.provenance().summary();
        assert!(summary.contains("lyrics lyrics sidecar"), "{summary}");
        assert!(summary.contains("album art artwork sidecar"), "{summary}");
        assert!(
            !candidate.is_edited(),
            "automatic sidecar suggestions are not user edits"
        );
        let mut changed = candidate.clone();
        changed.set_title("Edited by hand");
        assert!(changed.is_edited());
        changed.set_album(Some("Another Album".to_owned()));
        assert!(
            changed.album_artwork_path().is_none(),
            "a folder cover suggestion does not follow a changed Album destination"
        );
        assert!(
            changed.artwork_path().is_some(),
            "the same-stem Track image remains valid after an Album change"
        );
    }

    #[cfg(unix)]
    #[test]
    fn sidecar_discovery_rejects_symlinks_and_out_of_directory_targets() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new("sidecar-symlink-policy");
        let root = dir.path().join("FluxLibrary");
        let source_dir = dir.path().join("Artist/Album");
        fs::create_dir_all(&source_dir).expect("source dirs");
        let source = wav(&source_dir, "01 - Song.wav", 4_410, 0.2);
        let outside = dir.path().join("outside");
        let outside_cover = image_file(&outside, "cover.png", image::ImageFormat::Png);
        let outside_track = image_file(&outside, "01 - Song.png", image::ImageFormat::Png);
        symlink(&outside_cover, source_dir.join("cover.png")).expect("cover symlink");
        symlink(&outside_track, source_dir.join("01 - Song.png")).expect("track symlink");
        symlink(
            outside.join("missing.lrc"),
            source_dir.join("01 - Song.lrc"),
        )
        .expect("broken lyrics symlink");

        let (controller, _control) = canonical_controller(&root);
        let request = canonical_request(&controller, &root, vec![source], None);
        let plan = prepare_import_plan(
            request,
            Arc::new(Mutex::new(ImportProgress::default())),
            Arc::new(AtomicBool::new(false)),
        );
        let candidate = &plan.candidates[0];
        assert!(candidate.lyrics_text().is_none());
        assert!(candidate.artwork_path().is_none());
        assert!(
            candidate.album_artwork_path().is_none(),
            "a cover symlink must never import the external target"
        );
        let notes = candidate.sidecar_notes().join(" ");
        assert!(notes.contains("symbolic links"), "{notes}");
        assert!(notes.contains("cover.png"), "{notes}");
        assert!(notes.contains("01 - Song.png"), "{notes}");
        assert!(notes.contains("01 - Song.lrc"), "{notes}");
        controller.shutdown();
    }

    #[test]
    fn draft_auto_artwork_keeps_provenance_without_depending_on_temp_paths() {
        use crate::import_draft::{ImportDraft, ImportDraftArtworkOrigin};

        let dir = TempDir::new("draft-auto-artwork");
        let root = dir.path().join("FluxLibrary");
        let source_dir = dir.path().join("Artist/Album");
        fs::create_dir_all(&source_dir).expect("source dirs");
        let source = wav(&source_dir, "01 - Song.wav", 4_410, 0.2);
        image_file(&source_dir, "01 - Song.png", image::ImageFormat::Png);
        image_file(&source_dir, "cover.png", image::ImageFormat::Png);
        let (controller, _control) = canonical_controller(&root);
        let prepare = || {
            prepare_import_plan(
                canonical_request(&controller, &root, vec![source.clone()], None),
                Arc::new(Mutex::new(ImportProgress::default())),
                Arc::new(AtomicBool::new(false)),
            )
        };
        let plan = prepare();
        let draft = ImportDraft::capture(
            &root,
            Some(&plan),
            std::slice::from_ref(&source),
            false,
            ImportStorage::Copy,
            None,
            Some(0),
            &HashSet::new(),
            false,
        );
        let saved = &draft.candidates[0];
        assert_eq!(
            saved.artwork_origin,
            Some(ImportDraftArtworkOrigin::Sidecar)
        );
        assert_eq!(
            saved.album_artwork_origin,
            Some(ImportDraftArtworkOrigin::Sidecar)
        );
        assert!(
            saved.artwork_source.is_none() && saved.album_artwork_source.is_none(),
            "auto-discovered paths are never draft dependencies"
        );
        assert!(saved.artwork_fingerprint.is_some());
        assert!(saved.album_artwork_fingerprint.is_some());

        // Change the discovered track image and remove the cover before restore.
        let replacement = image::RgbaImage::from_pixel(3, 3, image::Rgba([1, 2, 3, 255]));
        replacement
            .save_with_format(source_dir.join("01 - Song.png"), image::ImageFormat::Png)
            .expect("replacement image");
        fs::remove_file(source_dir.join("cover.png")).expect("remove cover");

        let mut fresh = prepare();
        let report = draft.apply_to(&mut fresh);
        assert_eq!(report.restored, 1);
        assert!(
            fresh.candidates[0].artwork_path().is_none(),
            "changed sidecar must not be silently substituted"
        );
        assert!(fresh.candidates[0].album_artwork_path().is_none());
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("Previously discovered"))
        );
    }

    #[test]
    fn draft_manual_artwork_is_fingerprint_bound_and_cleared_state_is_preserved() {
        use crate::import_draft::{ImportDraft, ImportDraftArtworkOrigin};

        let dir = TempDir::new("draft-manual-artwork");
        let root = dir.path().join("FluxLibrary");
        let source_dir = dir.path().join("Artist/Album");
        fs::create_dir_all(&source_dir).expect("source dirs");
        let source = wav(&source_dir, "01 - Song.wav", 4_410, 0.2);
        let user_art = image_file(&dir.path().join("user"), "art.png", image::ImageFormat::Png);
        let (controller, _control) = canonical_controller(&root);
        let prepare = || {
            prepare_import_plan(
                canonical_request(&controller, &root, vec![source.clone()], None),
                Arc::new(Mutex::new(ImportProgress::default())),
                Arc::new(AtomicBool::new(false)),
            )
        };
        let mut plan = prepare();
        plan.candidates[0]
            .set_artwork(&user_art)
            .expect("attach manual art");
        let draft = ImportDraft::capture(
            &root,
            Some(&plan),
            std::slice::from_ref(&source),
            false,
            ImportStorage::Copy,
            None,
            Some(0),
            &HashSet::new(),
            false,
        );
        assert_eq!(
            draft.candidates[0].artwork_origin,
            Some(ImportDraftArtworkOrigin::Manual)
        );
        assert_eq!(
            draft.candidates[0].artwork_source.as_deref(),
            Some(user_art.as_path())
        );
        assert!(draft.candidates[0].artwork_fingerprint.is_some());

        // Same bytes restore; a changed file at the same path is rejected.
        let mut same = prepare();
        let same_report = draft.apply_to(&mut same);
        assert!(same_report.missing_assets.is_empty());
        assert_eq!(same.candidates[0].artwork_path(), Some(user_art.as_path()));
        assert_eq!(
            same.candidates[0].provenance().artwork,
            Some(MetadataSource::Manual)
        );

        let mut changed_bytes = fs::read(&user_art).expect("art bytes");
        changed_bytes.extend_from_slice(b"substituted");
        fs::write(&user_art, changed_bytes).expect("mutate manual art");
        let mut changed = prepare();
        let report = draft.apply_to(&mut changed);
        assert!(changed.candidates[0].artwork_path().is_none());
        assert!(report.missing_assets.contains(&user_art));
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("changed since review"))
        );

        // Explicit clearing of a fresh auto suggestion survives restoration.
        image_file(&source_dir, "cover.png", image::ImageFormat::Png);
        let mut cleared_plan = prepare();
        assert!(cleared_plan.candidates[0].album_artwork_path().is_some());
        cleared_plan.candidates[0].clear_album_artwork();
        let cleared_draft = ImportDraft::capture(
            &root,
            Some(&cleared_plan),
            std::slice::from_ref(&source),
            false,
            ImportStorage::Copy,
            None,
            Some(0),
            &HashSet::new(),
            false,
        );
        assert!(cleared_draft.candidates[0].album_artwork_cleared);
        let mut reanalysed = prepare();
        assert!(reanalysed.candidates[0].album_artwork_path().is_some());
        cleared_draft.apply_to(&mut reanalysed);
        assert!(
            reanalysed.candidates[0].album_artwork_path().is_none(),
            "a user's removal of auto artwork must be preserved"
        );
    }

    #[test]
    fn replayed_draft_skips_audio_published_by_the_previous_commit() {
        use crate::import_draft::ImportDraft;

        let dir = TempDir::new("draft-replay-duplicate");
        let root = dir.path().join("FluxLibrary");
        let source_dir = dir.path().join("Artist/Album");
        fs::create_dir_all(&source_dir).expect("source dirs");
        let source = wav(&source_dir, "01 - Song.wav", 4_410, 0.2);
        let (mut controller, _control) = canonical_controller(&root);
        let prepare = |controller: &Controller| {
            prepare_import_plan(
                canonical_request(controller, &root, vec![source.clone()], None),
                Arc::new(Mutex::new(ImportProgress::default())),
                Arc::new(AtomicBool::new(false)),
            )
        };
        let first = prepare(&controller);
        let draft = ImportDraft::capture(
            &root,
            Some(&first),
            std::slice::from_ref(&source),
            false,
            ImportStorage::Copy,
            None,
            Some(0),
            &HashSet::new(),
            false,
        );
        assert_eq!(
            draft.candidates[0].existing_duplicate_at_capture,
            Some(false)
        );
        assert_eq!(draft.candidates[0].decision, "import");
        controller
            .apply_import_plan(&first, &prepared_for(&first))
            .expect("publish first import");
        assert_eq!(controller.tracks().len(), 1);

        // Simulate a crash before the draft was cleared: replaying it against
        // the now-populated library must not import the same audio again.
        let mut fresh = prepare(&controller);
        assert!(matches!(
            fresh.candidates[0].status(),
            CandidateStatus::SameContent {
                track_id: Some(_),
                ..
            }
        ));
        let report = draft.apply_to(&mut fresh);
        assert_eq!(fresh.candidates[0].decision(), ImportDecision::Skip);
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("prevent duplicate publication"))
        );
        assert!(!fresh.can_import());
        assert_eq!(controller.tracks().len(), 1);
    }

    #[test]
    fn replayed_explicit_duplicate_import_skips_after_publishing_a_new_match() {
        use crate::import_draft::ImportDraft;

        let dir = TempDir::new("draft-replay-explicit-duplicate");
        let root = dir.path().join("FluxLibrary");
        let (mut controller, _control) = canonical_controller(&root);
        let original = wav(&dir.path().join("Artist/Album"), "original.wav", 4_410, 0.2);
        controller
            .import_files(std::slice::from_ref(&original), false)
            .expect("base import");
        let duplicate = dir.path().join("incoming/Original Copy.wav");
        fs::create_dir_all(duplicate.parent().expect("parent")).expect("incoming dir");
        fs::copy(&original, &duplicate).expect("identical copy");
        let prepare = |controller: &Controller| {
            prepare_import_plan(
                canonical_request(controller, &root, vec![duplicate.clone()], None),
                Arc::new(Mutex::new(ImportProgress::default())),
                Arc::new(AtomicBool::new(false)),
            )
        };
        let mut first = prepare(&controller);
        assert!(matches!(
            first.candidates[0].status(),
            CandidateStatus::SameContent {
                track_id: Some(_),
                ..
            }
        ));
        first.candidates[0].set_decision(ImportDecision::ImportNew);
        let draft = ImportDraft::capture(
            &root,
            Some(&first),
            std::slice::from_ref(&duplicate),
            false,
            ImportStorage::Copy,
            None,
            Some(0),
            &HashSet::new(),
            false,
        );
        assert_eq!(draft.candidates[0].existing_match_ids_at_capture.len(), 1);
        controller
            .apply_import_plan(&first, &prepared_for(&first))
            .expect("publish explicit separate duplicate");
        assert_eq!(controller.tracks().len(), 2);

        let mut replay = prepare(&controller);
        assert!(matches!(
            replay.candidates[0].status(),
            CandidateStatus::SameContent {
                track_id: Some(_),
                ..
            } | CandidateStatus::AmbiguousAudio(_)
        ));
        let report = draft.apply_to(&mut replay);
        assert_eq!(replay.candidates[0].decision(), ImportDecision::Skip);
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("prevent duplicate publication"))
        );
    }

    #[test]
    fn schema_one_draft_artwork_without_fingerprint_fails_closed() {
        use crate::import_draft::ImportDraft;

        let dir = TempDir::new("draft-legacy-artwork");
        let root = dir.path().join("FluxLibrary");
        let source_dir = dir.path().join("Artist/Album");
        fs::create_dir_all(&source_dir).expect("source dirs");
        let source = wav(&source_dir, "01 - Song.wav", 4_410, 0.2);
        let user_art = image_file(
            &dir.path().join("user"),
            "legacy.png",
            image::ImageFormat::Png,
        );
        let (controller, _control) = canonical_controller(&root);
        let mut plan = prepare_import_plan(
            canonical_request(&controller, &root, vec![source.clone()], None),
            Arc::new(Mutex::new(ImportProgress::default())),
            Arc::new(AtomicBool::new(false)),
        );
        plan.candidates[0]
            .set_artwork(&user_art)
            .expect("attach art");
        let draft = ImportDraft::capture(
            &root,
            Some(&plan),
            std::slice::from_ref(&source),
            false,
            ImportStorage::Copy,
            None,
            Some(0),
            &HashSet::new(),
            false,
        );
        let mut value = serde_json::to_value(&draft).expect("draft value");
        value["version"] = serde_json::json!(1);
        let candidate = value["candidates"][0]
            .as_object_mut()
            .expect("candidate object");
        for field in [
            "artwork_origin",
            "artwork_fingerprint",
            "artwork_cleared",
            "album_artwork_origin",
            "album_artwork_fingerprint",
            "album_artwork_cleared",
            "existing_duplicate_at_capture",
            "existing_match_ids_at_capture",
        ] {
            candidate.remove(field);
        }
        let legacy: ImportDraft = serde_json::from_value(value).expect("deserialize v1");
        assert_eq!(legacy.version, 1);
        let mut fresh = prepare_import_plan(
            canonical_request(&controller, &root, vec![source], None),
            Arc::new(Mutex::new(ImportProgress::default())),
            Arc::new(AtomicBool::new(false)),
        );
        let report = legacy.apply_to(&mut fresh);
        assert!(fresh.candidates[0].artwork_path().is_none());
        assert!(report.missing_assets.contains(&user_art));
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("no provenance fingerprint"))
        );
    }

    #[test]
    fn shared_preflight_detects_changed_source_and_artwork_before_publication() {
        let dir = TempDir::new("shared-preflight-file-state");
        let root = dir.path().join("FluxLibrary");
        let source_dir = dir.path().join("Artist/Album");
        fs::create_dir_all(&source_dir).expect("source dirs");
        let source = wav(&source_dir, "01 - Song.wav", 4_410, 0.2);
        let art = image_file(&dir.path().join("user"), "art.png", image::ImageFormat::Png);
        let (mut controller, _control) = canonical_controller(&root);
        let mut plan = prepare_import_plan(
            canonical_request(&controller, &root, vec![source.clone()], None),
            Arc::new(Mutex::new(ImportProgress::default())),
            Arc::new(AtomicBool::new(false)),
        );
        plan.candidates[0].set_artwork(&art).expect("attach art");
        assert!(super::import_preflight_issues(&controller, &plan).is_empty());

        fs::write(&source, b"source changed after review").expect("mutate source");
        let mut art_bytes = fs::read(&art).expect("art bytes");
        art_bytes.extend_from_slice(b"changed");
        fs::write(&art, art_bytes).expect("mutate artwork");
        let issues = super::import_preflight_issues(&controller, &plan);
        assert!(
            issues
                .iter()
                .any(|issue| issue.contains("source file is missing, unreadable, or changed")),
            "{issues:?}"
        );
        assert!(
            issues
                .iter()
                .any(|issue| issue.contains("Track artwork") && issue.contains("changed")),
            "{issues:?}"
        );
        let result = controller.apply_import_plan(&plan, &prepared_for(&plan));
        if let Ok(report) = result {
            assert_eq!(
                report.imported + report.updated,
                0,
                "stale source/artwork must not publish: {report:?}"
            );
            assert!(report.failed > 0, "{report:?}");
        }
        assert_eq!(controller.tracks().len(), 0);
    }

    #[test]
    fn embedded_artwork_is_a_bounded_review_suggestion() {
        let dir = TempDir::new("embedded-artwork-import");
        let root = dir.path().join("FluxLibrary");
        let source_dir = dir.path().join("source/Nirvana/Nevermind");
        fs::create_dir_all(&source_dir).expect("source dirs");
        let source = source_dir.join("Lithium.flac");
        fs::write(
            &source,
            include_bytes!("../../flux-library/tests/fixtures/tagged.flac"),
        )
        .expect("flac");
        let (mut controller, _control) = canonical_controller(&root);
        let plan_for = |controller: &Controller| {
            prepare_import_plan(
                canonical_request(controller, &root, vec![source.clone()], None),
                Arc::new(Mutex::new(ImportProgress::default())),
                Arc::new(AtomicBool::new(false)),
            )
        };
        let plan = plan_for(&controller);
        let candidate = &plan.candidates[0];
        assert!(
            candidate
                .album_artwork_path()
                .is_some_and(|path| path.extension().is_some_and(|ext| ext == "png")),
            "embedded PNG should be staged as album artwork"
        );
        assert_eq!(
            candidate.provenance().album_artwork,
            Some(MetadataSource::EmbeddedArtwork)
        );
        assert!(
            candidate
                .sidecar_notes()
                .iter()
                .any(|note| note.contains("Embedded artwork"))
        );

        controller
            .import_files(std::slice::from_ref(&source), false)
            .expect("import");
        let duplicate = plan_for(&controller);
        let candidate = &duplicate.candidates[0];
        assert!(
            matches!(
                candidate.status(),
                CandidateStatus::ExistingPath(_) | CandidateStatus::SameContent { .. }
            ),
            "expected an existing duplicate: {:?}",
            candidate.status()
        );
        assert!(
            candidate.album_artwork_path().is_some(),
            "existing duplicates retain an explicit artwork repair suggestion"
        );
        assert!(
            candidate
                .sidecar_notes()
                .iter()
                .any(|note| note.contains("Update details"))
        );
        controller.shutdown();
    }

    #[test]
    fn reviewed_import_reuses_unique_normalized_artist_and_album_names() {
        let dir = TempDir::new("review-normalized-entities");
        let root = dir.path().join("FluxLibrary");
        let (mut controller, _control) = canonical_controller(&root);
        let artist = controller.create_artist("The Artist").expect("artist");
        let album = controller
            .create_album(artist, "The Album", crate::ReleaseType::Album)
            .expect("album");
        let source_dir = dir.path().join("the artist/the album");
        fs::create_dir_all(&source_dir).expect("source dirs");
        let source = wav(&source_dir, "Song.wav", 4_410, 0.2);
        let request = canonical_request(&controller, &root, vec![source], None);
        let plan = prepare_import_plan(
            request,
            Arc::new(Mutex::new(ImportProgress::default())),
            Arc::new(AtomicBool::new(false)),
        );
        controller
            .apply_import_plan(&plan, &prepared_for(&plan))
            .expect("reviewed import");
        assert_eq!(controller.artists().len(), 1);
        assert_eq!(controller.albums().len(), 1);
        let id = controller.tracks()[0].0;
        assert_eq!(controller.track_artist_id(id), Some(artist));
        assert_eq!(controller.track_album_id(id), Some(album));
        controller.shutdown();
    }

    #[test]
    fn reviewed_import_publishes_the_selected_release_type() {
        let dir = TempDir::new("review-release-type");
        let root = dir.path().join("FluxLibrary");
        let (mut controller, _control) = canonical_controller(&root);
        let source_dir = dir.path().join("Artist/Album");
        fs::create_dir_all(&source_dir).expect("source dirs");
        let source = wav(&source_dir, "Song.wav", 4_410, 0.2);
        let request = canonical_request(&controller, &root, vec![source], None);
        let mut plan = prepare_import_plan(
            request,
            Arc::new(Mutex::new(ImportProgress::default())),
            Arc::new(AtomicBool::new(false)),
        );
        assert_eq!(plan.candidates[0].release_type(), crate::ReleaseType::Album);
        plan.candidates[0].set_release_type(crate::ReleaseType::Ep);
        assert!(plan.candidates[0].is_edited());
        controller
            .apply_import_plan(&plan, &prepared_for(&plan))
            .expect("release type import");
        let id = controller.tracks()[0].0;
        let album = controller.track_album_id(id).expect("album");
        assert_eq!(
            controller.album(album).map(|album| album.release_type),
            Some(crate::ReleaseType::Ep)
        );
        controller.shutdown();
    }

    #[test]
    fn quick_import_resolves_conflicting_folder_covers_in_one_batch() {
        let dir = TempDir::new("quick-conflicting-covers");
        let root = dir.path().join("FluxLibrary");
        let (mut controller, _control) = canonical_controller(&root);
        let first_dir = dir.path().join("IncomingA/Artist/Album");
        let second_dir = dir.path().join("IncomingB/Artist/Album");
        fs::create_dir_all(&first_dir).expect("first dirs");
        fs::create_dir_all(&second_dir).expect("second dirs");
        let first = wav(&first_dir, "one.wav", 4_410, 0.2);
        let second = wav(&second_dir, "two.wav", 4_410, 0.3);
        image_file(&first_dir, "cover.png", image::ImageFormat::Png);
        image::RgbaImage::from_pixel(3, 3, image::Rgba([1, 2, 3, 255]))
            .save_with_format(second_dir.join("cover.png"), image::ImageFormat::Png)
            .expect("second cover");
        let first_cover_bytes = fs::read(first_dir.join("cover.png")).expect("cover");
        controller
            .import_files(&[first, second], true)
            .expect("quick import");
        assert_eq!(controller.tracks().len(), 2);
        let album = controller
            .track_album_id(controller.tracks()[0].0)
            .expect("album");
        assert_eq!(
            fs::read(controller.album_cover_path(album).expect("cover")).expect("managed cover"),
            first_cover_bytes,
            "the first batch cover wins without rejecting the whole import"
        );
        controller.shutdown();
    }

    #[test]
    fn quick_import_reuses_unique_normalized_artist_and_album_names() {
        let dir = TempDir::new("quick-normalized-entities");
        let root = dir.path().join("FluxLibrary");
        let (mut controller, _control) = canonical_controller(&root);
        let artist = controller.create_artist("The Artist").expect("artist");
        let album = controller
            .create_album(artist, "The Album", crate::ReleaseType::Album)
            .expect("album");
        let source_dir = dir.path().join("the artist/the album");
        fs::create_dir_all(&source_dir).expect("source dirs");
        let source = wav(&source_dir, "Song.wav", 4_410, 0.2);
        controller
            .import_files(&[source], true)
            .expect("quick import");
        assert_eq!(controller.artists().len(), 1, "case-only duplicate artist");
        assert_eq!(controller.albums().len(), 1, "case-only duplicate album");
        assert_eq!(controller.tracks().len(), 1);
        assert_eq!(
            controller.track_artist_id(controller.tracks()[0].0),
            Some(artist)
        );
        assert_eq!(
            controller.track_album_id(controller.tracks()[0].0),
            Some(album)
        );
        controller.shutdown();
    }

    #[test]
    fn sidecar_image_validation_rejects_decompression_bomb_dimensions() {
        let dir = TempDir::new("sidecar-image-bounds");
        let path = dir.path().join("huge.png");
        image::RgbaImage::new(5_000, 1)
            .save_with_format(&path, image::ImageFormat::Png)
            .expect("image");
        assert!(super::path_valid_image_sidecar(&path).is_err());
    }

    #[test]
    fn cancellable_copy_does_not_leave_a_destination_file() {
        let dir = TempDir::new("copy-cancel");
        let source = dir.path().join("source.wav");
        fs::write(&source, vec![1u8; 128 * 1024]).expect("source");
        let root = dir.path().join("root");
        fs::create_dir_all(&root).expect("root");
        let cancel = AtomicBool::new(true);
        let error = super::copy_reviewed_file(&root, &source, None, &cancel)
            .expect_err("pre-cancelled copy must stop");
        assert_eq!(error, "copy cancelled");
        assert_eq!(
            fs::read_dir(&root).expect("root listing").count(),
            0,
            "no partial destination is published"
        );
    }

    #[test]
    fn bulk_lyrics_apply_is_validated_and_clear_preserves_other_fields() {
        let dir = TempDir::new("bulk-lyrics");
        let root = dir.path().join("FluxLibrary");
        let (controller, _control) = canonical_controller(&root);
        let source_dir = dir.path().join("Artist/Album");
        fs::create_dir_all(&source_dir).expect("source dirs");
        let source = wav(&source_dir, "Song.wav", 4_410, 0.2);
        let request = canonical_request(&controller, &root, vec![source], None);
        let mut plan = prepare_import_plan(
            request,
            Arc::new(Mutex::new(ImportProgress::default())),
            Arc::new(AtomicBool::new(false)),
        );
        let lyrics = dir.path().join("bulk.lrc");
        fs::write(&lyrics, "[00:01.00]first\n").expect("lyrics");
        plan.apply_lyrics_from_path(&[0], &lyrics)
            .expect("valid bulk lyrics");
        assert_eq!(plan.candidates[0].lyrics_text(), Some("[00:01.00]first\n"));
        assert_eq!(
            plan.candidates[0].provenance().lyrics,
            Some(MetadataSource::Manual)
        );
        let invalid = dir.path().join("invalid.lrc");
        fs::write(&invalid, [0xff, 0xfe, 0x00]).expect("invalid");
        assert!(
            plan.apply_lyrics_from_path(&[0], &invalid).is_err(),
            "invalid UTF-8 is rejected"
        );
        assert_eq!(
            plan.candidates[0].lyrics_text(),
            Some("[00:01.00]first\n"),
            "a failed bulk replace preserves the previous proposal"
        );
        plan.clear_lyrics_for(&[0]);
        assert!(plan.candidates[0].lyrics_text().is_none());
        assert_eq!(plan.candidates[0].album(), Some("Album"));
        controller.shutdown();
    }

    #[test]
    fn bulk_track_artwork_does_not_touch_existing_metadata_updates() {
        let dir = TempDir::new("bulk-track-art-existing");
        let root = dir.path().join("FluxLibrary");
        let (mut controller, _control) = canonical_controller(&root);
        let source_dir = dir.path().join("Artist/Album");
        fs::create_dir_all(&source_dir).expect("source dirs");
        let source = wav(&source_dir, "Song.wav", 4_410, 0.2);
        controller
            .import_files(std::slice::from_ref(&source), true)
            .expect("base import");
        let managed = controller
            .track(controller.tracks()[0].0)
            .expect("track")
            .source()
            .path()
            .to_path_buf();
        let request = canonical_request(&controller, &root, vec![managed], None);
        let mut plan = prepare_import_plan(
            request,
            Arc::new(Mutex::new(ImportProgress::default())),
            Arc::new(AtomicBool::new(false)),
        );
        plan.candidates[0].set_decision(ImportDecision::UpdateExisting);
        let artwork = image_file(&dir.path().join("art"), "art.png", image::ImageFormat::Png);
        let error = plan
            .apply_track_artwork_from_path(&[0], &artwork)
            .expect_err("existing metadata updates keep their artwork");
        assert!(
            error.contains("only to candidates set to Import"),
            "{error}"
        );
        assert!(plan.candidates[0].artwork_path().is_none());
        controller.shutdown();
    }

    #[test]
    fn existing_duplicate_review_does_not_auto_replace_assets_with_sidecars() {
        let dir = TempDir::new("sidecar-existing-duplicate");
        let root = dir.path().join("FluxLibrary");
        let (mut controller, _control) = canonical_controller(&root);
        let source_dir = dir.path().join("Artist/Album");
        fs::create_dir_all(&source_dir).expect("source dirs");
        let source = wav(&source_dir, "Song.wav", 4_410, 0.2);
        controller
            .import_files(std::slice::from_ref(&source), true)
            .expect("base import");
        let managed = controller
            .track(controller.tracks()[0].0)
            .expect("track")
            .source()
            .path()
            .to_path_buf();
        let managed_dir = managed.parent().expect("managed parent");
        let managed_stem = managed
            .file_stem()
            .and_then(|stem| stem.to_str())
            .expect("managed stem");
        fs::write(
            managed_dir.join(format!("{managed_stem}.lrc")),
            b"[00:01.00]late sidecar\n",
        )
        .expect("lyrics");
        image_file(
            managed_dir,
            &format!("{managed_stem}.png"),
            image::ImageFormat::Png,
        );
        image_file(managed_dir, "cover.png", image::ImageFormat::Png);
        let request = canonical_request(&controller, &root, vec![managed], None);
        let plan = prepare_import_plan(
            request,
            Arc::new(Mutex::new(ImportProgress::default())),
            Arc::new(AtomicBool::new(false)),
        );
        let candidate = &plan.candidates[0];
        assert!(matches!(
            candidate.status(),
            CandidateStatus::ExistingPath(_)
        ));
        assert!(candidate.lyrics_text().is_none());
        assert!(
            candidate.artwork_path().is_some(),
            "artwork repairs stay available as an explicit suggestion"
        );
        assert!(candidate.album_artwork_path().is_some());
        assert!(
            candidate
                .sidecar_notes()
                .iter()
                .any(|note| note.contains("Update details"))
        );
        assert!(
            controller
                .album_cover_path(controller.albums()[0].id)
                .is_none(),
            "review suggestions never silently replace existing artwork"
        );
        controller.shutdown();
    }

    #[test]
    fn importing_into_an_existing_album_never_replaces_its_cover_silently() {
        let dir = TempDir::new("existing-album-cover-preserved");
        let root = dir.path().join("FluxLibrary");
        let (mut controller, _control) = canonical_controller(&root);
        let first_dir = dir.path().join("IncomingA/Artist/Album");
        fs::create_dir_all(&first_dir).expect("first dirs");
        let first = wav(&first_dir, "one.wav", 4_410, 0.2);
        image_file(&first_dir, "cover.png", image::ImageFormat::Png);
        let first_cover = fs::read(first_dir.join("cover.png")).expect("cover");
        controller
            .import_files(std::slice::from_ref(&first), true)
            .expect("first import");
        let album = controller
            .track_album_id(controller.tracks()[0].0)
            .expect("album");
        let managed_cover = controller.album_cover_path(album).expect("managed cover");

        let second_dir = dir.path().join("IncomingB/Artist/Album");
        fs::create_dir_all(&second_dir).expect("second dirs");
        let second = wav(&second_dir, "two.wav", 4_410, 0.3);
        image::RgbaImage::from_pixel(3, 3, image::Rgba([1, 2, 3, 255]))
            .save_with_format(second_dir.join("cover.png"), image::ImageFormat::Png)
            .expect("second cover");
        controller
            .import_files(std::slice::from_ref(&second), true)
            .expect("second import");
        assert_eq!(controller.tracks().len(), 2);
        assert_eq!(
            controller.track_album_id(controller.tracks()[1].0),
            Some(album),
            "the second track joins the existing Album"
        );
        assert_eq!(
            fs::read(&managed_cover).expect("cover bytes"),
            first_cover,
            "a discovered cover suggestion must not replace an explicit Album cover"
        );
        controller.shutdown();
    }

    #[test]
    fn quick_canonical_import_attaches_discovered_sidecars() {
        let dir = TempDir::new("quick-sidecars");
        let root = dir.path().join("FluxLibrary");
        let (mut controller, _control) = canonical_controller(&root);
        let source_dir = dir.path().join("Artist/Album");
        fs::create_dir_all(&source_dir).expect("source dirs");
        let source = wav(&source_dir, "01 - Song.wav", 4_410, 0.2);
        let second = wav(&source_dir, "02 - Other.wav", 4_410, 0.3);
        fs::write(source_dir.join("01 - Song.lrc"), b"[00:01.00]quick lyric\n").expect("lyrics");
        image_file(&source_dir, "cover.png", image::ImageFormat::Png);
        controller
            .import_files(&[source, second], true)
            .expect("quick import");
        assert_eq!(controller.tracks().len(), 2);
        let id = controller.tracks()[0].0;
        assert_eq!(
            controller.track_lyrics(id).as_deref(),
            Some("[00:01.00]quick lyric\n")
        );
        assert!(
            controller
                .track_lyrics_path(id)
                .is_some_and(|path| path.is_file())
        );
        let album = controller.track_album_id(id).expect("album");
        let cover = controller.album_cover_path(album).expect("album cover");
        let original_cover = fs::read(&cover).expect("cover bytes");
        let third = wav(&source_dir, "03 - Third.wav", 4_410, 0.4);
        image::RgbaImage::from_pixel(3, 3, image::Rgba([10, 20, 30, 255]))
            .save_with_format(source_dir.join("cover.png"), image::ImageFormat::Png)
            .expect("replacement cover sidecar");
        controller
            .import_files(&[third], true)
            .expect("existing album import");
        assert_eq!(
            fs::read(controller.album_cover_path(album).expect("same cover"))
                .expect("preserved cover bytes"),
            original_cover,
            "quick import must not replace an existing Album cover from a sidecar"
        );
        controller.shutdown();
    }

    #[test]
    fn credit_review_preserves_order_owner_and_validation() {
        let dir = TempDir::new("credit-review");
        let root = dir.path().join("library");
        let source = wav(&dir.path().join("Artist/Album"), "Song.wav", 441, 0.1);
        let (controller, _control) = portable_controller(&root);
        let (plan, _progress, _cancel) =
            plan(&controller, vec![source], false, ImportStorage::Copy);
        let candidate = &plan.candidates[0];
        assert_eq!(candidate.credits().len(), 1);
        assert_eq!(candidate.owner_index(), 0);
        assert_eq!(candidate.validation_error(), None);
        let mut candidate = candidate.clone();
        candidate.add_credit(ImportCredit::new(None, "Featured Artist", false));
        assert_eq!(candidate.credits().len(), 2);
        assert!(!candidate.remove_credit(0), "owner cannot be removed");
        assert!(candidate.set_owner_index(1));
        assert_eq!(candidate.owner_index(), 1);
        assert_eq!(candidate.artist_name(), Some("Featured Artist"));
        assert!(candidate.move_credit(1, -1));
        assert_eq!(candidate.owner_index(), 0);
        assert_eq!(candidate.credits()[0].name, "Featured Artist");
        candidate.set_credit_artist(0, ArtistId::new(99), "Named".to_owned());
        assert_eq!(candidate.credits()[0].artist_id, Some(ArtistId::new(99)));
        controller.shutdown();
    }

    #[test]
    fn canonical_exact_audio_duplicate_can_update_metadata_without_changing_id_or_audio() {
        let dir = TempDir::new("canonical-duplicate-update");
        let root = dir.path().join("FluxLibrary");
        let (mut controller, _control) = canonical_controller(&root);
        let source = wav(&dir.path().join("Artist/Album"), "Song.wav", 4_410, 0.2);
        controller
            .import_files(std::slice::from_ref(&source), false)
            .expect("base import");
        let (id, track) = controller.tracks()[0].clone();
        let managed = track.source().path().to_path_buf();
        let managed_before = fs::read(&managed).expect("managed audio");
        controller
            .set_lyrics(id, Some("managed lyrics"))
            .expect("lyrics");
        controller.set_rating(id, Some(4), true).expect("rating");
        let playlist = controller
            .set_playlist(None, "Keep me", vec![id])
            .expect("playlist");
        let queue_entry = controller.current_queue_entry_id();
        let playback_state = controller.player_state();
        let copy = source.clone();
        fs::copy(&managed, &copy).expect("duplicate copy");

        let request = canonical_request(&controller, &root, vec![copy], None);
        let mut plan = prepare_import_plan(
            request,
            Arc::new(Mutex::new(ImportProgress::default())),
            Arc::new(AtomicBool::new(false)),
        );
        assert!(matches!(
            plan.candidates[0].status(),
            CandidateStatus::SameContent {
                track_id: Some(existing),
                other_source: None,
            } if *existing == id
        ));
        assert!(plan.candidates[0].metadata_matches_existing());
        assert_eq!(plan.candidates[0].decision(), ImportDecision::Skip);
        plan.candidates[0].set_decision(ImportDecision::UpdateExisting);
        plan.candidates[0].set_title("Corrected title");
        let report = controller
            .apply_import_plan(&plan, &prepared_for(&plan))
            .expect("metadata update");
        assert_eq!(report.updated, 1);
        assert_eq!(report.imported, 0);
        assert_eq!(controller.tracks().len(), 1);
        assert_eq!(controller.tracks()[0].0, id);
        assert_eq!(
            controller.track(id).map(|track| track.title()),
            Some("Corrected title")
        );
        assert_eq!(
            controller
                .track(id)
                .map(|track| track.source().path().to_path_buf()),
            Some(managed.clone())
        );
        assert_eq!(fs::read(&managed).expect("managed after"), managed_before);
        assert_eq!(
            controller.track_lyrics(id).as_deref(),
            Some("managed lyrics")
        );
        assert_eq!(
            controller
                .rating(id)
                .map(|rating| (rating.rating, rating.favorite)),
            Some((Some(4), true))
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

        // Same audio with different inferred metadata can still update only the
        // existing track's metadata; album membership and audio stay unchanged.
        let different_metadata = dir.path().join("Other/Other/Song.wav");
        fs::create_dir_all(different_metadata.parent().expect("parent")).expect("dirs");
        fs::copy(&managed, &different_metadata).expect("metadata duplicate");
        let request = canonical_request(&controller, &root, vec![different_metadata], None);
        let mut plan = prepare_import_plan(
            request,
            Arc::new(Mutex::new(ImportProgress::default())),
            Arc::new(AtomicBool::new(false)),
        );
        assert!(matches!(
            plan.candidates[0].status(),
            CandidateStatus::SameContent {
                track_id: Some(existing),
                ..
            } if *existing == id
        ));
        assert!(!plan.candidates[0].metadata_matches_existing());
        let album_before = controller.track_album_id(id);
        let owner = controller.track_artist_id(id).expect("owner");
        plan.candidates[0].set_credit_artist(0, owner, "Artist".to_owned());
        plan.candidates[0].add_credit(ImportCredit::new(None, "Other", true));
        plan.candidates[0].set_owner_index(0);
        plan.candidates[0].set_decision(ImportDecision::UpdateExisting);
        let report = controller
            .apply_import_plan(&plan, &prepared_for(&plan))
            .expect("same audio metadata update");
        assert_eq!(report.updated, 1);
        assert_eq!(controller.track_album_id(id), album_before);
        assert_eq!(
            fs::read(&managed).expect("managed unchanged"),
            managed_before
        );
        assert!(
            controller
                .artists()
                .iter()
                .any(|artist| artist.name() == "Other")
        );
        controller.shutdown();
    }

    #[test]
    fn canonical_metadata_only_update_preserves_existing_collaboration_credits() {
        let dir = TempDir::new("canonical-update-preserves-credits");
        let root = dir.path().join("FluxLibrary");
        let (mut controller, _control) = canonical_controller(&root);
        let owner = controller.create_artist("Owner").expect("owner");
        let featured = controller.create_artist("Featured").expect("featured");
        let source = wav(&root, "source/song.wav", 4_410, 0.2);
        let imported = flux_library::canonical::CanonicalImportedTrack {
            source,
            title: "Song".to_owned(),
            artist_id: Some(owner),
            artist_name: "Owner".to_owned(),
            credited_artist_ids: vec![owner, featured],
            album_title: None,
            release_type: crate::ReleaseType::Album,
            track_number: None,
            disc_number: None,
            duration_ms: None,
        };
        let id = controller
            .import_canonical_track(imported)
            .expect("canonical import");
        assert_eq!(controller.track_credits(id), vec![owner, featured]);
        let managed = controller
            .track(id)
            .map(|track| track.source().path().to_path_buf())
            .expect("managed audio");

        let request = canonical_request(&controller, &root, vec![managed], None);
        let mut plan = prepare_import_plan(
            request,
            Arc::new(Mutex::new(ImportProgress::default())),
            Arc::new(AtomicBool::new(false)),
        );
        assert!(matches!(
            plan.candidates[0].status(),
            CandidateStatus::ExistingPath(existing) if *existing == id
        ));
        plan.candidates[0].set_decision(ImportDecision::UpdateExisting);
        plan.candidates[0].set_title("Renamed only");
        let report = controller
            .apply_import_plan(&plan, &prepared_for(&plan))
            .expect("metadata-only update");
        assert_eq!(report.updated, 1);
        assert_eq!(
            controller.track(id).map(|track| track.title()),
            Some("Renamed only")
        );
        assert_eq!(
            controller.track_credits(id),
            vec![owner, featured],
            "credit review was untouched, so the full existing credit list must survive"
        );
        controller.shutdown();
    }

    #[test]
    fn canonical_duplicate_update_rejects_a_source_changed_after_review() {
        let dir = TempDir::new("canonical-duplicate-race");
        let root = dir.path().join("FluxLibrary");
        let (mut controller, _control) = canonical_controller(&root);
        let source = wav(&dir.path().join("Artist/Album"), "Song.wav", 4_410, 0.2);
        controller
            .import_files(std::slice::from_ref(&source), false)
            .expect("base import");
        let id = controller.tracks()[0].0;
        let managed = controller
            .track(id)
            .expect("track")
            .source()
            .path()
            .to_path_buf();
        let copy = source.clone();
        fs::copy(&managed, &copy).expect("duplicate copy");
        let request = canonical_request(&controller, &root, vec![copy.clone()], None);
        let mut plan = prepare_import_plan(
            request,
            Arc::new(Mutex::new(ImportProgress::default())),
            Arc::new(AtomicBool::new(false)),
        );
        plan.candidates[0].set_decision(ImportDecision::UpdateExisting);
        plan.candidates[0].set_title("Should not apply");
        fs::write(&copy, b"changed after review").expect("replace source");
        let report = controller
            .apply_import_plan(&plan, &prepared_for(&plan))
            .expect("changed duplicate source is itemized");
        assert_eq!(report.updated, 0);
        assert_eq!(report.failed, 1);
        assert_eq!(
            controller.track(id).map(|track| track.title()),
            Some("Song")
        );
        controller.shutdown();
    }

    #[test]
    fn canonical_metadata_collision_with_different_audio_cannot_update_existing() {
        let dir = TempDir::new("canonical-collision");
        let root = dir.path().join("FluxLibrary");
        let (mut controller, _control) = canonical_controller(&root);
        let source = wav(&dir.path().join("Artist/Album"), "Song.wav", 4_410, 0.2);
        controller
            .import_files(std::slice::from_ref(&source), false)
            .expect("base import");
        let id = controller.tracks()[0].0;
        let other = wav(&dir.path().join("Other/Other"), "Song.wav", 8_820, 0.3);
        let request = canonical_request(&controller, &root, vec![other], None);
        let mut plan = prepare_import_plan(
            request,
            Arc::new(Mutex::new(ImportProgress::default())),
            Arc::new(AtomicBool::new(false)),
        );
        let status = plan.candidates[0].status();
        assert!(status.has_conflict());
        assert!(!status.can_update_metadata());
        plan.candidates[0].set_decision(ImportDecision::UpdateExisting);
        assert_eq!(plan.candidates[0].decision(), ImportDecision::Skip);
        let original_title = controller.track(id).map(|track| track.title().to_owned());
        plan.bulk_skip();
        let report = controller
            .apply_import_plan(&plan, &prepared_for(&plan))
            .expect("keep existing");
        assert_eq!(report.skipped, 1);
        assert_eq!(
            controller.track(id).map(|track| track.title().to_owned()),
            original_title
        );
        plan.candidates[0].set_decision(ImportDecision::ImportNew);
        assert_eq!(plan.candidates[0].decision(), ImportDecision::ImportNew);
        let report = controller
            .apply_import_plan(&plan, &prepared_for(&plan))
            .expect("separate import");
        assert_eq!(report.imported, 1);
        assert_eq!(controller.tracks().len(), 2);
        assert!(
            controller
                .tracks()
                .iter()
                .any(|(track_id, _)| *track_id == id)
        );
        assert_eq!(
            controller
                .tracks()
                .iter()
                .filter(|(_, track)| track.title() == "Song")
                .count(),
            2
        );
        controller.shutdown();
    }

    #[test]
    fn canonical_incoming_audio_duplicates_and_all_skips_do_not_create_entities() {
        let dir = TempDir::new("canonical-incoming-duplicates");
        let root = dir.path().join("FluxLibrary");
        let (mut controller, _control) = canonical_controller(&root);
        let first = wav(
            &dir.path().join("New Artist/New Album"),
            "One.wav",
            4_410,
            0.2,
        );
        let second = dir.path().join("New Artist/New Album/One copy.wav");
        fs::copy(&first, &second).expect("duplicate copy");
        let request = canonical_request(&controller, &root, vec![first, second], None);
        let mut plan = prepare_import_plan(
            request,
            Arc::new(Mutex::new(ImportProgress::default())),
            Arc::new(AtomicBool::new(false)),
        );
        assert_eq!(plan.candidates.len(), 2);
        assert!(matches!(
            plan.candidates[1].status(),
            CandidateStatus::SameContent {
                track_id: None,
                other_source: Some(_),
            }
        ));
        plan.bulk_skip();
        assert!(!plan.can_import());
        let report = controller
            .apply_import_plan(&plan, &prepared_for(&plan))
            .expect("all skipped");
        assert_eq!(report.skipped, 2);
        assert_eq!(report.imported, 0);
        assert!(controller.tracks().is_empty());
        assert!(controller.artists().is_empty());
        assert!(controller.albums().is_empty());
        controller.shutdown();
    }

    #[test]
    fn canonical_mixed_batch_imports_and_updates_apply_together() {
        let dir = TempDir::new("canonical-mixed-batch");
        let root = dir.path().join("FluxLibrary");
        let (mut controller, _control) = canonical_controller(&root);
        let source = wav(&dir.path().join("Artist/Album"), "Song.wav", 4_410, 0.2);
        controller
            .import_files(std::slice::from_ref(&source), false)
            .expect("base import");
        let existing = controller.tracks()[0].0;
        let managed = controller
            .track(existing)
            .expect("track")
            .source()
            .path()
            .to_path_buf();
        let duplicate = source.clone();
        fs::copy(&managed, &duplicate).expect("copy");
        let new_source = wav(
            &dir.path().join("New Artist/New Album"),
            "New.wav",
            4_410,
            -0.2,
        );
        let request = canonical_request(&controller, &root, vec![duplicate, new_source], None);
        let mut plan = prepare_import_plan(
            request,
            Arc::new(Mutex::new(ImportProgress::default())),
            Arc::new(AtomicBool::new(false)),
        );
        assert_eq!(plan.candidates.len(), 2);
        plan.candidates[0].set_decision(ImportDecision::UpdateExisting);
        plan.candidates[0].set_title("Updated existing");
        plan.candidates[1].set_decision(ImportDecision::ImportNew);
        let report = controller
            .apply_import_plan(&plan, &prepared_for(&plan))
            .expect("mixed batch");
        assert_eq!(report.updated, 1);
        assert_eq!(report.imported, 1);
        assert_eq!(controller.tracks().len(), 2);
        assert_eq!(
            controller.track(existing).map(|track| track.title()),
            Some("Updated existing")
        );
        assert!(
            controller
                .artists()
                .iter()
                .any(|artist| artist.name() == "New Artist")
        );
        controller.shutdown();
    }

    #[test]
    fn canonical_missing_prepared_source_does_not_discard_valid_candidates() {
        let dir = TempDir::new("canonical-partial-prepare");
        let root = dir.path().join("FluxLibrary");
        let (mut controller, _control) = canonical_controller(&root);
        let good = wav(&dir.path().join("Artist/Album"), "Good.wav", 4_410, 0.2);
        let vanished = wav(&dir.path().join("Artist/Album"), "Vanished.wav", 4_410, 0.4);
        let request = canonical_request(&controller, &root, vec![good, vanished.clone()], None);
        let plan = prepare_import_plan(
            request,
            Arc::new(Mutex::new(ImportProgress::default())),
            Arc::new(AtomicBool::new(false)),
        );
        assert_eq!(plan.candidates.len(), 2);
        fs::remove_file(&vanished).expect("source disappears after review");
        let prepared = prepared_for(&plan);
        assert_eq!(prepared.items.len(), 2);
        assert_eq!(
            prepared
                .items
                .iter()
                .filter(|item| item.error.is_some())
                .count(),
            1
        );
        let report = controller
            .apply_import_plan(&plan, &prepared)
            .expect("partial canonical import");
        assert_eq!(report.imported, 1);
        assert_eq!(report.failed, 1);
        assert_eq!(controller.tracks().len(), 1);
        assert_eq!(controller.tracks()[0].1.title(), "Good");
        controller.shutdown();
    }

    #[test]
    fn canonical_source_changed_after_prepare_is_failed_alone() {
        let dir = TempDir::new("canonical-source-race");
        let root = dir.path().join("FluxLibrary");
        let (mut controller, _control) = canonical_controller(&root);
        let good = wav(&dir.path().join("Artist/Album"), "Good.wav", 4_410, 0.2);
        let changed = wav(&dir.path().join("Artist/Album"), "Changed.wav", 4_410, 0.4);
        let request = canonical_request(&controller, &root, vec![good, changed.clone()], None);
        let plan = prepare_import_plan(
            request,
            Arc::new(Mutex::new(ImportProgress::default())),
            Arc::new(AtomicBool::new(false)),
        );
        let prepared = prepared_for(&plan);
        fs::write(&changed, b"replaced after preparation").expect("replace source");
        let report = controller
            .apply_import_plan(&plan, &prepared)
            .expect("changed source is itemized");
        assert_eq!(report.imported, 1);
        assert_eq!(report.failed, 1);
        assert_eq!(controller.tracks().len(), 1);
        assert_eq!(controller.tracks()[0].1.title(), "Good");
        assert!(
            report
                .items
                .iter()
                .any(|item| item.message.contains("changed since review"))
        );
        controller.shutdown();
    }

    #[test]
    fn canonical_invalid_audio_is_rejected_without_discarding_valid_audio() {
        let dir = TempDir::new("canonical-invalid-audio");
        let root = dir.path().join("FluxLibrary");
        let (mut controller, _control) = canonical_controller(&root);
        let good = wav(&dir.path().join("Artist/Album"), "Good.wav", 4_410, 0.2);
        let invalid = dir.path().join("Artist/Album/Broken.wav");
        fs::write(&invalid, b"not a wave file").expect("invalid audio");
        let request = canonical_request(&controller, &root, vec![good, invalid], None);
        let plan = prepare_import_plan(
            request,
            Arc::new(Mutex::new(ImportProgress::default())),
            Arc::new(AtomicBool::new(false)),
        );
        assert_eq!(plan.candidates.len(), 1);
        assert!(
            plan.issues
                .iter()
                .any(|issue| issue.reason().contains("could not be decoded")),
            "{:?}",
            plan.issues
        );
        let prepared = prepared_for(&plan);
        assert_eq!(
            prepared
                .items
                .iter()
                .filter(|item| item.error.is_some())
                .count(),
            0
        );
        let report = controller
            .apply_import_plan(&plan, &prepared)
            .expect("valid candidate survives invalid audio");
        assert_eq!(report.imported, 1);
        assert_eq!(report.failed, 0);
        assert_eq!(controller.tracks().len(), 1);
        assert_eq!(controller.tracks()[0].1.title(), "Good");
        controller.shutdown();
    }

    #[test]
    fn canonical_same_title_probable_and_ambiguous_audio_remain_uncertain() {
        let dir = TempDir::new("canonical-uncertain-audio");
        let root = dir.path().join("FluxLibrary");
        let (mut controller, _control) = canonical_controller(&root);
        let source = wav(&dir.path().join("Artist/Album"), "Song.wav", 4_410, 0.2);
        controller
            .import_files(std::slice::from_ref(&source), false)
            .expect("base import");
        let id = controller.tracks()[0].0;

        let different = wav(&dir.path().join("Other/Other"), "Song.wav", 8_820, 0.3);
        let request = canonical_request(&controller, &root, vec![different], None);
        let mut plan = prepare_import_plan(
            request,
            Arc::new(Mutex::new(ImportProgress::default())),
            Arc::new(AtomicBool::new(false)),
        );
        assert!(matches!(
            plan.candidates[0].status(),
            CandidateStatus::SameTitleDifferentAudio(existing) if *existing == id
        ));
        assert!(!plan.candidates[0].status().can_update_metadata());
        plan.candidates[0].set_decision(ImportDecision::UpdateExisting);
        assert_eq!(plan.candidates[0].decision(), ImportDecision::Skip);
        plan.candidates[0].set_decision(ImportDecision::ImportNew);
        assert_eq!(plan.candidates[0].decision(), ImportDecision::ImportNew);
        plan.bulk_skip();
        controller
            .apply_import_plan(&plan, &prepared_for(&plan))
            .expect("skip uncertain");
        assert_eq!(controller.tracks().len(), 1);

        let probable = wav(&dir.path().join("Other/Other"), "Song.wav", 4_410, 0.4);
        let request = canonical_request(&controller, &root, vec![probable], None);
        let plan = prepare_import_plan(
            request,
            Arc::new(Mutex::new(ImportProgress::default())),
            Arc::new(AtomicBool::new(false)),
        );
        assert!(
            matches!(
                plan.candidates[0].status(),
                CandidateStatus::ProbableAudio(existing) if *existing == id
            ),
            "{:?}",
            plan.candidates[0].status()
        );

        // Keep a second copy of the exact same audio as an explicit separate track.
        let request = canonical_request(&controller, &root, vec![source.clone()], None);
        let mut plan = prepare_import_plan(
            request,
            Arc::new(Mutex::new(ImportProgress::default())),
            Arc::new(AtomicBool::new(false)),
        );
        plan.candidates[0].set_decision(ImportDecision::ImportNew);
        controller
            .apply_import_plan(&plan, &prepared_for(&plan))
            .expect("explicit separate duplicate");
        assert_eq!(controller.tracks().len(), 2);

        let request = canonical_request(&controller, &root, vec![source], None);
        let plan = prepare_import_plan(
            request,
            Arc::new(Mutex::new(ImportProgress::default())),
            Arc::new(AtomicBool::new(false)),
        );
        assert!(matches!(
            plan.candidates[0].status(),
            CandidateStatus::AmbiguousAudio(ids) if ids.len() == 2
        ));
        assert_eq!(plan.candidates[0].decision(), ImportDecision::Skip);
        assert!(plan.candidates[0].existing_match().is_none());
        controller.shutdown();
    }

    #[test]
    fn canonical_fixed_target_duplicate_update_preserves_album_and_rejects_other_album() {
        let dir = TempDir::new("canonical-fixed-duplicate");
        let root = dir.path().join("FluxLibrary");
        let (mut controller, _control) = canonical_controller(&root);
        let source = wav(&dir.path().join("Artist/Album"), "Song.wav", 4_410, 0.2);
        controller
            .import_files(std::slice::from_ref(&source), false)
            .expect("base import");
        let (id, _track) = controller.tracks()[0].clone();
        let album_id = controller.track_album_id(id).expect("album");
        let album = controller.album(album_id).expect("album");
        let managed = controller
            .track(id)
            .expect("track")
            .source()
            .path()
            .to_path_buf();
        fs::copy(&managed, &source).expect("copy duplicate");
        let target = ImportAlbumTarget {
            album_id,
            owner_artist_id: album.owner_artist_id,
            owner_name: controller
                .artist(album.owner_artist_id)
                .map(|artist| artist.name().to_owned())
                .unwrap_or_default(),
            title: album.title.clone(),
            release_type: album.release_type,
            cover: album.cover.clone(),
            track_order: album.track_order.clone(),
            generation: controller.generation(),
        };
        let request = canonical_request(
            &controller,
            &root,
            vec![source.clone()],
            Some(target.clone()),
        );
        let mut plan = prepare_import_plan(
            request,
            Arc::new(Mutex::new(ImportProgress::default())),
            Arc::new(AtomicBool::new(false)),
        );
        plan.candidates[0].set_decision(ImportDecision::UpdateExisting);
        plan.candidates[0].set_title("Target update");
        let report = controller
            .apply_import_plan(&plan, &prepared_for(&plan))
            .expect("target update");
        assert_eq!(report.updated, 1);
        assert_eq!(
            controller.track(id).map(|track| track.title()),
            Some("Target update")
        );
        assert_eq!(controller.album_tracks(album_id), vec![id]);

        let other_album = controller
            .create_album(
                controller.album_owner(album_id).expect("owner"),
                "Other target",
                flux_library::canonical::ReleaseType::Album,
            )
            .expect("other album");
        let other = controller.album(other_album).expect("album");
        let other_target = ImportAlbumTarget {
            album_id: other_album,
            owner_artist_id: other.owner_artist_id,
            owner_name: controller
                .artist(other.owner_artist_id)
                .map(|artist| artist.name().to_owned())
                .unwrap_or_default(),
            title: other.title.clone(),
            release_type: other.release_type,
            cover: other.cover.clone(),
            track_order: other.track_order.clone(),
            generation: controller.generation(),
        };
        let request = canonical_request(&controller, &root, vec![source], Some(other_target));
        let mut plan = prepare_import_plan(
            request,
            Arc::new(Mutex::new(ImportProgress::default())),
            Arc::new(AtomicBool::new(false)),
        );
        plan.candidates[0].set_decision(ImportDecision::UpdateExisting);
        plan.candidates[0].set_title("Illegal redirect");
        let report = controller
            .apply_import_plan(&plan, &prepared_for(&plan))
            .expect("off-album update is reported");
        assert_eq!(report.failed, 1);
        assert_eq!(
            controller.track(id).map(|track| track.title()),
            Some("Target update")
        );
        assert_eq!(controller.album_tracks(other_album), Vec::<TrackId>::new());
        controller.shutdown();
    }

    #[test]
    fn canonical_bulk_import_applies_shared_and_individual_metadata_atomically() {
        let dir = TempDir::new("canonical-bulk-import");
        let root = dir.path().join("FluxLibrary");
        let (mut controller, _control) = canonical_controller(&root);
        let artist = controller.create_artist("Bulk Artist").expect("artist");
        let existing_album = controller
            .create_album(artist, "Bulk Album", crate::ReleaseType::Album)
            .expect("existing album");
        let source_dir = dir.path().join("Incoming");
        let one = wav(&source_dir, "one.wav", 4_410, 0.1);
        let two = wav(&source_dir, "two.wav", 4_410, 0.2);
        let three = wav(&source_dir, "three.wav", 4_410, 0.3);
        let mut plan = prepare_import_plan(
            canonical_request(&controller, &root, vec![one, two, three], None),
            Arc::new(Mutex::new(ImportProgress::default())),
            Arc::new(AtomicBool::new(false)),
        );
        assert_eq!(plan.candidates.len(), 3);
        for candidate in &mut plan.candidates {
            candidate.set_decision(ImportDecision::ImportNew);
        }
        let indices = [0, 1, 2];
        plan.apply_artist_to(&indices, artist, "Bulk Artist");
        plan.apply_artist_name_to(&[2], "Bulk Artist");
        plan.apply_album_to(&[0, 1], Some("Bulk Album"));
        plan.apply_album_to(&[2], None);
        plan.candidates[0].set_title("Individual Title");
        let album_art = dir.path().join("bulk-album.png");
        fs::write(&album_art, b"\x89PNG\r\n\x1a\nbulk album").expect("album art");
        assert!(
            plan.apply_album_artwork_from_path(&[0, 2], &album_art)
                .is_err(),
            "standalone candidates cannot receive Album artwork"
        );
        plan.apply_album_artwork_from_path(&[0, 1], &album_art)
            .expect("shared Album artwork");
        let track_art = dir.path().join("individual.webp");
        fs::write(&track_art, b"RIFF....WEBPindividual").expect("track art");
        plan.candidates[1]
            .set_artwork(&track_art)
            .expect("track artwork");
        plan.candidates[2].set_lyrics_text(Some("[00:04.00]individual lyrics".to_owned()));

        assert_eq!(plan.candidates[0].artist_id(), Some(artist));
        assert_eq!(plan.candidates[0].album(), Some("Bulk Album"));
        assert_eq!(plan.candidates[0].title(), "Individual Title");
        assert_eq!(plan.candidates[1].album(), Some("Bulk Album"));
        assert_eq!(plan.candidates[2].album(), None);
        assert!(plan.can_import(), "{:?}", plan.blocking_reason());

        let report = controller
            .apply_import_plan(&plan, &prepared_for(&plan))
            .expect("bulk import");
        assert_eq!(report.imported, 3);
        assert_eq!(controller.artists().len(), 1);
        assert_eq!(controller.albums().len(), 1, "existing Album was reused");
        let album = existing_album;
        assert_eq!(controller.album_tracks(album).len(), 2);
        assert!(
            controller
                .album_cover_path(album)
                .is_some_and(|path| path.is_file())
        );
        let mut standalone = 0;
        let mut individual_art = 0;
        let mut individual_lyrics = 0;
        for (id, track) in controller.tracks() {
            assert_eq!(controller.track_artist_id(*id), Some(artist));
            assert_eq!(
                controller.track_credits(*id),
                vec![artist],
                "bulk Artist preserves one owner credit"
            );
            match controller.track_album_id(*id) {
                Some(membership) => assert_eq!(membership, album),
                None => standalone += 1,
            }
            if controller.track_artwork_path(*id).is_some() {
                individual_art += 1;
            }
            if controller.track_lyrics(*id).as_deref() == Some("[00:04.00]individual lyrics") {
                individual_lyrics += 1;
            }
            if track.title() == "Individual Title" {
                assert_eq!(controller.track_album_id(*id), Some(album));
            }
        }
        assert_eq!(standalone, 1);
        assert_eq!(individual_art, 1);
        assert_eq!(individual_lyrics, 1);
        let all_titles = controller
            .tracks()
            .iter()
            .map(|(_, track)| track.title().to_owned())
            .collect::<Vec<_>>();
        assert!(all_titles.contains(&"Individual Title".to_owned()));
        controller.shutdown();
    }

    #[test]
    fn import_draft_capture_and_restore_preserves_reviewed_identity_and_decisions() {
        let dir = TempDir::new("import-draft-apply");
        let root = dir.path().join("library");
        let (mut controller, _control) = portable_controller(&root);
        let first_artist = controller.create_artist("Owner").expect("artist");
        let second_artist = controller.create_artist("Featured").expect("artist");
        let source = wav(&dir.path().join("source"), "01 Song.wav", 4_410, 0.2);
        let (mut original, _progress, _cancel) =
            plan(&controller, vec![source.clone()], true, ImportStorage::Copy);
        assert_eq!(original.candidates.len(), 1);
        {
            let candidate = &mut original.candidates[0];
            candidate.set_title("Reviewed Title");
            candidate.set_credits(
                vec![
                    ImportCredit::new(Some(first_artist), "Owner", false),
                    ImportCredit::new(Some(second_artist), "Featured", true),
                ],
                0,
            );
            candidate.set_album(Some("Reviewed Album".to_owned()));
            candidate.set_release_type(crate::ReleaseType::Ep);
            candidate.set_track_number(Some(3));
            candidate.set_disc_number(Some(2));
            candidate.add_album_participant(second_artist);
            candidate.set_lyrics_text(Some("[00:01.00]restored".to_owned()));
            candidate.set_decision(ImportDecision::Skip);
        }
        let checked = HashSet::from([0usize]);
        let library_root = original.library_root.clone();
        let canonical_source = original.candidates[0].source_path().to_path_buf();
        let draft = crate::ImportDraft::capture(
            &library_root,
            Some(&original),
            std::slice::from_ref(&source),
            true,
            ImportStorage::Copy,
            None,
            Some(0),
            &checked,
            true,
        );
        assert_eq!(draft.candidates.len(), 1);
        assert_eq!(draft.checked_sources, vec![canonical_source]);

        let (mut restored, _progress, _cancel) =
            plan(&controller, vec![source.clone()], true, ImportStorage::Copy);
        let report = draft.apply_to(&mut restored);
        assert_eq!(report.restored, 1);
        assert!(report.missing_candidates.is_empty());
        let candidate = &restored.candidates[0];
        assert_eq!(candidate.title(), "Reviewed Title");
        assert_eq!(candidate.artist_id(), Some(first_artist));
        assert_eq!(candidate.credits().len(), 2);
        assert_eq!(candidate.credits()[1].artist_id, Some(second_artist));
        assert!(candidate.credits()[1].featuring);
        assert_eq!(candidate.album(), Some("Reviewed Album"));
        assert_eq!(candidate.release_type(), crate::ReleaseType::Ep);
        assert_eq!(candidate.track_number(), Some(3));
        assert_eq!(candidate.disc_number(), Some(2));
        assert_eq!(candidate.album_participants(), &[second_artist]);
        assert_eq!(candidate.lyrics_text(), Some("[00:01.00]restored"));
        assert_eq!(candidate.decision(), ImportDecision::Skip);
        controller.shutdown();
    }

    #[test]
    fn import_draft_restore_reports_missing_sources_and_artwork_without_failing() {
        let dir = TempDir::new("import-draft-missing");
        let root = dir.path().join("library");
        let (controller, _control) = portable_controller(&root);
        let source = wav(&dir.path().join("source"), "gone.wav", 4_410, 0.2);
        let artwork = dir.path().join("gone-cover.png");
        fs::write(&artwork, b"not decoded during capture").expect("artwork");
        let (mut original, _progress, _cancel) =
            plan(&controller, vec![source.clone()], true, ImportStorage::Copy);
        original.candidates[0]
            .set_artwork(&artwork)
            .expect("fingerprint artwork");
        let draft = crate::ImportDraft::capture(
            &original.library_root,
            Some(&original),
            std::slice::from_ref(&source),
            true,
            ImportStorage::Copy,
            None,
            None,
            &HashSet::new(),
            false,
        );
        fs::remove_file(&artwork).expect("remove artwork");
        let (mut restored, _progress, _cancel) =
            plan(&controller, vec![source], true, ImportStorage::Copy);
        let report = draft.apply_to(&mut restored);
        assert_eq!(report.restored, 1);
        assert_eq!(report.missing_assets, vec![artwork]);
        assert!(report.summary().contains("artwork"));
        controller.shutdown();
    }

    #[test]
    fn embedded_artwork_fallback_candidates_follow_album_and_artist_order() {
        let dir = TempDir::new("embedded-artwork-candidates");
        let root = dir.path().join("FluxLibrary");
        let (mut controller, _control) = canonical_controller(&root);
        let source = wav(
            &dir.path().join("Fallback Artist/Fallback Album"),
            "01 Candidate.wav",
            4_410,
            0.2,
        );
        let request = canonical_request(&controller, &root, vec![source], None);
        let plan = prepare_import_plan(
            request,
            Arc::new(Mutex::new(ImportProgress::default())),
            Arc::new(AtomicBool::new(false)),
        );
        let prepared = prepared_for(&plan);
        controller
            .apply_import_plan(&plan, &prepared)
            .expect("import");
        let (track_id, track) = controller.tracks()[0].clone();
        let managed = track.source().path().to_path_buf();
        assert!(managed.is_file());
        let album = controller.track_album_id(track_id).expect("album");
        let artist = controller.track_artist_id(track_id).expect("artist");
        assert_eq!(
            controller.album_embedded_artwork_path(album),
            Some(managed.clone()),
            "the first Album track in canonical order is the deterministic candidate"
        );
        assert_eq!(
            controller.artist_embedded_artwork_path(artist),
            Some(managed.clone()),
            "Artist fallback uses the first associated Album"
        );
        assert_eq!(
            controller.track_embedded_artwork_path(track_id),
            Some(managed)
        );
        controller.shutdown();
    }

    #[test]
    fn canonical_stale_source_and_stale_metadata_are_rejected_without_writes() {
        let dir = TempDir::new("canonical-stale-conflict");
        let root = dir.path().join("FluxLibrary");
        let (mut controller, _control) = canonical_controller(&root);
        let source = wav(
            &dir.path().join("New Artist/New Album"),
            "New.wav",
            4_410,
            0.2,
        );
        let request = canonical_request(&controller, &root, vec![source.clone()], None);
        let plan = prepare_import_plan(
            request,
            Arc::new(Mutex::new(ImportProgress::default())),
            Arc::new(AtomicBool::new(false)),
        );
        fs::write(&source, b"changed after review").expect("change source");
        let report = controller
            .apply_import_plan(&plan, &prepared_for(&plan))
            .expect("stale source is reported");
        assert_eq!(report.failed, 1);
        assert!(controller.tracks().is_empty());
        assert!(controller.artists().is_empty());
        controller.shutdown();
    }
}
