//! Crash-safe persistence for an in-progress import review.
//!
//! The import workflow keeps its authoritative draft in memory. That protects
//! the draft from validation, preparation and commit failures, but a process
//! or machine crash still loses the prepared work. This module writes a
//! versioned, bounded, user-private journal of the *decisions* (sources,
//! metadata, credits, participants, artwork/lyrics sources and duplicate
//! decisions) so the front-end can offer an explicit recovery after a restart.
//!
//! Design constraints:
//!
//! - Audio contents are never copied into the journal; only source paths and
//!   reviewed metadata are stored.
//! - Embedded-artwork extraction and sidecar discovery are re-run by the normal
//!   analysis pass. The journal only records the paths the user explicitly
//!   attached, and a missing path is reported instead of failing recovery.
//! - Writes are atomic (`write_atomic`), bounded and best-effort. A corrupt,
//!   newer or unreadable journal is preserved for inspection rather than
//!   silently replaced.
//! - One journal exists per canonical library root. A journal is never offered
//!   for a different library.
//! - Journals expire after [`IMPORT_DRAFT_TTL_SECS`] and can be discarded
//!   explicitly by the user.
//!
//! The catalogue itself is untouched: recovering a draft only re-runs the
//! normal review analysis against the current library state. Every commit
//! still goes through the existing canonical batch and its preflight checks.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use flux_library::canonical::ContentFingerprint;

use crate::{
    ArtistId, ImportAlbumTarget, ImportCandidate, ImportCredit, ImportDecision, MetadataSource,
};
use crate::{ImportPlan, ImportStorage, ReleaseType, TrackId};

/// Current draft journal schema. Version 1 is still readable and is migrated
/// fail-closed on restore: its artwork paths lack provenance/fingerprints and
/// are never silently reattached.
pub const IMPORT_DRAFT_VERSION: u32 = 2;

/// Provenance of a persisted artwork selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportDraftArtworkOrigin {
    /// Explicitly selected by the user; the path is durable and fingerprinted.
    Manual,
    /// Automatically discovered beside the source and re-discovered on restore.
    Sidecar,
    /// Extracted from embedded audio tags and re-extracted on restore.
    Embedded,
}

/// Journals older than this are ignored and removed on discovery.
pub const IMPORT_DRAFT_TTL_SECS: u64 = 7 * 24 * 60 * 60;

/// Upper bound for a journal. A review with a few thousand candidates and
/// lyrics still fits comfortably; anything larger is treated as corrupt.
pub const IMPORT_DRAFT_MAX_BYTES: u64 = 8 * 1024 * 1024;

/// One reviewed credit in a persisted draft.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportDraftCredit {
    /// Stable Artist identity, when the user selected an existing Artist.
    pub artist_id: Option<u64>,
    /// Display name used for a named (not yet resolved) credit.
    pub name: String,
    /// Presentation hint only; the canonical model keeps ordered credits.
    pub featuring: bool,
}

/// One fixed-target Album snapshot in a persisted draft.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportDraftTargetAlbum {
    /// Stable AlbumId.
    pub album_id: u64,
    /// Physical owner and required Track owner.
    pub owner_artist_id: u64,
    /// Owner display name for the recovery summary.
    pub owner_name: String,
    /// Album title.
    pub title: String,
    /// Stable wire name (`album`, `ep`, `single`, `compilation`, `other`).
    pub release_type: String,
    /// Cover snapshot, when present.
    pub cover: Option<String>,
    /// Track order snapshot at the original target capture.
    pub track_order: Vec<u64>,
}

/// One candidate's reviewed state in a persisted draft.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportDraftCandidate {
    /// Source path. Matching after re-analysis is path-exact.
    pub source_path: PathBuf,
    /// Reviewed title.
    pub title: String,
    /// Reviewed display artist name (owner name).
    pub artist_name: Option<String>,
    /// Reviewed Album title.
    pub album: Option<String>,
    /// Release type for a newly created Album.
    pub release_type: String,
    /// Reviewed track number.
    pub track_number: Option<u32>,
    /// Reviewed disc number.
    pub disc_number: Option<u32>,
    /// Explicit stable owner Artist.
    pub artist_id: Option<u64>,
    /// Ordered credits.
    pub credits: Vec<ImportDraftCredit>,
    /// Index of the physical owner inside `credits`.
    pub owner_index: usize,
    /// Additional Album participants.
    pub album_participants: Vec<u64>,
    /// Durable Track artwork path. Present only for explicitly selected
    /// artwork on schema 2 (or as an unverified legacy hint in schema 1).
    #[serde(default)]
    pub artwork_source: Option<PathBuf>,
    /// Album artwork path under the same rules as `artwork_source`.
    #[serde(default)]
    pub album_artwork_source: Option<PathBuf>,
    /// Track artwork provenance.
    #[serde(default)]
    pub artwork_origin: Option<ImportDraftArtworkOrigin>,
    /// Album artwork provenance.
    #[serde(default)]
    pub album_artwork_origin: Option<ImportDraftArtworkOrigin>,
    /// Fingerprint of the selected/discovered Track artwork.
    #[serde(default)]
    pub artwork_fingerprint: Option<ContentFingerprint>,
    /// Fingerprint of the selected/discovered Album artwork.
    #[serde(default)]
    pub album_artwork_fingerprint: Option<ContentFingerprint>,
    /// User explicitly removed the auto/manual Track artwork suggestion.
    #[serde(default)]
    pub artwork_cleared: bool,
    /// User explicitly removed the auto/manual Album artwork suggestion.
    #[serde(default)]
    pub album_artwork_cleared: bool,
    /// Whether a conflict/existing-library match was already present when
    /// this candidate was originally reviewed.
    #[serde(default)]
    pub existing_duplicate_at_capture: Option<bool>,
    /// Existing TrackIds that matched at review capture. Replay is allowed
    /// only while the exact same match set remains; a newly appearing match
    /// indicates the draft was already published and must not duplicate it.
    #[serde(default)]
    pub existing_match_ids_at_capture: Vec<u64>,
    /// Reviewed lyrics text. Bound by the journal size limit.
    pub lyrics_text: Option<String>,
    /// Duplicate decision.
    pub decision: String,
    /// Bulk-action checkbox state.
    pub checked: bool,
}

/// A complete persisted import draft.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportDraft {
    /// Journal schema version.
    pub version: u32,
    /// Canonical library root this draft belongs to.
    pub library_root: PathBuf,
    /// Unix timestamp of the last save.
    pub saved_at_unix: u64,
    /// Selected sources, in selection order.
    pub sources: Vec<PathBuf>,
    /// Whether folder discovery recursed.
    pub recursive: bool,
    /// Whether sources are copied into the library (otherwise referenced).
    pub copy_into_library: bool,
    /// Fixed destination Album, when the draft was a fixed-target import.
    pub target_album: Option<ImportDraftTargetAlbum>,
    /// Reviewed candidates. Empty before the first analysis completes.
    pub candidates: Vec<ImportDraftCandidate>,
    /// Source path of the selected candidate, when one was selected.
    pub selected_source: Option<PathBuf>,
    /// Source paths of candidates checked for bulk actions.
    pub checked_sources: Vec<PathBuf>,
    /// Whether advanced options were expanded.
    pub advanced_open: bool,
}

/// Outcome of applying a persisted draft to a freshly analysed plan.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportDraftRestoreReport {
    /// Candidates matched by source path and updated.
    pub restored: usize,
    /// Persisted candidates that were absent from the new analysis.
    pub missing_candidates: Vec<PathBuf>,
    /// Attached artwork sources that no longer exist.
    pub missing_assets: Vec<PathBuf>,
    /// Human-readable warnings suitable for a recovery notice.
    pub warnings: Vec<String>,
}

impl ImportDraftRestoreReport {
    /// A compact one-line summary for the import notice area.
    #[must_use]
    pub fn summary(&self) -> String {
        let mut summary = format!(
            "Recovered draft: {} reviewed Track(s) restored.",
            self.restored
        );
        if !self.missing_candidates.is_empty() {
            summary.push_str(&format!(
                " {} source(s) are no longer available.",
                self.missing_candidates.len()
            ));
        }
        if !self.missing_assets.is_empty() {
            summary.push_str(&format!(
                " {} artwork attachment(s) could not be restored.",
                self.missing_assets.len()
            ));
        }
        summary
    }
}

impl ImportDraft {
    /// Captures the current manager state.
    ///
    /// `checked` and `selected` are indexes into `plan.candidates`; they are
    /// translated to stable source paths so a re-analysis can restore them.
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub fn capture(
        library_root: &Path,
        plan: Option<&ImportPlan>,
        sources: &[PathBuf],
        recursive: bool,
        storage: ImportStorage,
        target_album: Option<&ImportAlbumTarget>,
        selected: Option<usize>,
        checked: &HashSet<usize>,
        advanced_open: bool,
    ) -> Self {
        let candidates = plan
            .map(|plan| {
                plan.candidates
                    .iter()
                    .enumerate()
                    .map(|(index, candidate)| {
                        ImportDraftCandidate::capture(candidate, checked.contains(&index))
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let selected_source = plan
            .and_then(|plan| selected.and_then(|index| plan.candidates.get(index)))
            .map(|candidate| candidate.source_path().to_path_buf());
        let checked_sources = plan
            .map(|plan| {
                checked
                    .iter()
                    .filter_map(|index| plan.candidates.get(*index))
                    .map(|candidate| candidate.source_path().to_path_buf())
                    .collect()
            })
            .unwrap_or_default();
        Self {
            version: IMPORT_DRAFT_VERSION,
            library_root: library_root.to_path_buf(),
            saved_at_unix: now_unix(),
            sources: sources.to_vec(),
            recursive,
            copy_into_library: storage == ImportStorage::Copy,
            target_album: target_album.map(ImportDraftTargetAlbum::capture),
            candidates,
            selected_source,
            checked_sources,
            advanced_open,
        }
    }

    /// Number of sources represented by this draft.
    #[must_use]
    pub fn source_count(&self) -> usize {
        self.sources.len()
    }

    /// Human age label for the recovery surface.
    #[must_use]
    pub fn age_label(&self) -> String {
        let now = now_unix();
        let age = now.saturating_sub(self.saved_at_unix);
        match age {
            0..=90 => "just now".to_owned(),
            91..=3_600 => format!("{} minute(s) ago", age / 60),
            3_601..=86_400 => format!("{} hour(s) ago", age / 3_600),
            _ => format!("{} day(s) ago", age / 86_400),
        }
    }

    /// Applies persisted decisions to a freshly analysed plan.
    ///
    /// Missing source paths and attachments are reported, never fatal. Stable
    /// identity references are applied as captured; the normal import
    /// preflight re-validates that those Artists/Albums still exist before a
    /// commit is allowed.
    pub fn apply_to(&self, plan: &mut ImportPlan) -> ImportDraftRestoreReport {
        let mut report = ImportDraftRestoreReport::default();
        let by_path: HashMap<&Path, &ImportDraftCandidate> = self
            .candidates
            .iter()
            .map(|candidate| (candidate.source_path.as_path(), candidate))
            .collect();
        let mut matched = HashSet::new();
        for candidate in &mut plan.candidates {
            let Some(saved) = by_path.get(candidate.source_path()).copied() else {
                continue;
            };
            matched.insert(saved.source_path.as_path());
            saved.apply_to_candidate(candidate, &mut report);
            report.restored += 1;
        }
        for saved in &self.candidates {
            if !matched.contains(saved.source_path.as_path()) {
                report.missing_candidates.push(saved.source_path.clone());
            }
        }
        if !report.missing_candidates.is_empty() {
            report.warnings.push(format!(
                "{} previously reviewed source(s) were not found. They stay in the draft list so you can re-select them.",
                report.missing_candidates.len()
            ));
        }
        if !report.missing_assets.is_empty() {
            report.warnings.push(format!(
                "{} artwork file(s) no longer exist and were not reattached.",
                report.missing_assets.len()
            ));
        }
        report
    }
}

fn exact_existing_match_ids(status: &crate::CandidateStatus) -> Vec<u64> {
    let mut ids = match status {
        crate::CandidateStatus::ExistingPath(id) => vec![id.get()],
        crate::CandidateStatus::SameContent {
            track_id: Some(id), ..
        } => vec![id.get()],
        crate::CandidateStatus::AmbiguousAudio(ids) => ids.iter().map(|id| id.get()).collect(),
        _ => Vec::new(),
    };
    ids.sort_unstable();
    ids.dedup();
    ids
}

fn capture_artwork(
    provenance: Option<MetadataSource>,
    source: Option<&Path>,
    fingerprint: Option<ContentFingerprint>,
) -> (
    Option<ImportDraftArtworkOrigin>,
    Option<PathBuf>,
    Option<ContentFingerprint>,
) {
    match provenance {
        Some(MetadataSource::Manual) => (
            Some(ImportDraftArtworkOrigin::Manual),
            source.map(Path::to_path_buf),
            fingerprint,
        ),
        Some(MetadataSource::SidecarArtwork) => {
            (Some(ImportDraftArtworkOrigin::Sidecar), None, fingerprint)
        }
        Some(MetadataSource::EmbeddedArtwork) => {
            (Some(ImportDraftArtworkOrigin::Embedded), None, fingerprint)
        }
        _ => (None, None, None),
    }
}

struct ArtworkRestore<'a> {
    album: bool,
    label: &'a str,
    cleared: bool,
    origin: Option<ImportDraftArtworkOrigin>,
    source: Option<&'a Path>,
    fingerprint: Option<ContentFingerprint>,
}

fn restore_candidate_artwork(
    candidate: &mut ImportCandidate,
    report: &mut ImportDraftRestoreReport,
    artwork: ArtworkRestore<'_>,
) {
    let ArtworkRestore {
        album,
        label,
        cleared,
        origin,
        source,
        fingerprint,
    } = artwork;
    let current_path = if album {
        candidate.album_artwork_path()
    } else {
        candidate.artwork_path()
    }
    .map(Path::to_path_buf);
    let current_fingerprint = if album {
        candidate.album_artwork_fingerprint()
    } else {
        candidate.artwork_fingerprint()
    };
    let current_origin = if album {
        candidate.provenance().album_artwork
    } else {
        candidate.provenance().artwork
    };
    let clear = |candidate: &mut ImportCandidate| {
        if album {
            candidate.clear_album_artwork();
        } else {
            candidate.clear_artwork();
        }
    };
    if cleared {
        clear(candidate);
        return;
    }
    match origin {
        Some(ImportDraftArtworkOrigin::Manual) => {
            let Some(path) = source else {
                report.warnings.push(format!(
                    "Saved {label} has no durable source path and was not reattached."
                ));
                clear(candidate);
                return;
            };
            let Some(expected) = fingerprint else {
                report.missing_assets.push(path.to_path_buf());
                report.warnings.push(format!(
                    "Saved {label} {} has no provenance fingerprint and was not reattached; re-select it explicitly if desired.",
                    path.display()
                ));
                clear(candidate);
                return;
            };
            match ContentFingerprint::of_file(path) {
                Ok(actual) if actual == expected => {
                    if current_path.as_deref() != Some(path)
                        || current_fingerprint != Some(expected)
                    {
                        let result = if album {
                            candidate.set_album_artwork(path)
                        } else {
                            candidate.set_artwork(path)
                        };
                        if let Err(error) = result {
                            report
                                .warnings
                                .push(format!("Saved {label} could not be restored: {error}"));
                        }
                    }
                }
                Ok(_) => {
                    report.missing_assets.push(path.to_path_buf());
                    report.warnings.push(format!(
                        "Saved {label} {} changed since review and was not attached; re-select it explicitly if desired.",
                        path.display()
                    ));
                    clear(candidate);
                }
                Err(_) => {
                    report.missing_assets.push(path.to_path_buf());
                    report.warnings.push(format!(
                        "Saved {label} {} is missing or unreadable and was not attached.",
                        path.display()
                    ));
                    clear(candidate);
                }
            }
        }
        Some(origin @ (ImportDraftArtworkOrigin::Sidecar | ImportDraftArtworkOrigin::Embedded)) => {
            let expected_origin = match origin {
                ImportDraftArtworkOrigin::Sidecar => MetadataSource::SidecarArtwork,
                _ => MetadataSource::EmbeddedArtwork,
            };
            let same_discovery = fingerprint.is_some_and(|expected| {
                current_fingerprint == Some(expected) && current_origin == Some(expected_origin)
            });
            if !same_discovery {
                if current_path.is_some() {
                    // Re-analysis found different automatic artwork. Never
                    // silently substitute it for the reviewed draft asset.
                    clear(candidate);
                }
                report.warnings.push(format!(
                    "Previously discovered {label} is no longer available or changed; re-attach it explicitly if desired."
                ));
            }
        }
        None => {
            if let Some(path) = source {
                // Schema-1 drafts persisted raw paths without provenance or
                // fingerprints. Fail closed rather than trust a potentially
                // temporary or substituted path.
                report.missing_assets.push(path.to_path_buf());
                report.warnings.push(format!(
                    "Legacy draft {label} {} has no provenance fingerprint and was not reattached; re-select it explicitly if desired.",
                    path.display()
                ));
                if current_path.is_some() {
                    clear(candidate);
                }
            }
        }
    }
}

impl ImportDraftCandidate {
    fn capture(candidate: &ImportCandidate, checked: bool) -> Self {
        let (artwork_origin, artwork_source, artwork_fingerprint) = capture_artwork(
            candidate.provenance().artwork,
            candidate.artwork_path(),
            candidate.artwork_fingerprint(),
        );
        let (album_artwork_origin, album_artwork_source, album_artwork_fingerprint) =
            capture_artwork(
                candidate.provenance().album_artwork,
                candidate.album_artwork_path(),
                candidate.album_artwork_fingerprint(),
            );
        let existing_match_ids_at_capture = exact_existing_match_ids(candidate.status());
        Self {
            source_path: candidate.source_path().to_path_buf(),
            title: candidate.title().to_owned(),
            artist_name: candidate.artist_name().map(str::to_owned),
            album: candidate.album().map(str::to_owned),
            release_type: release_type_name(candidate.release_type()).to_owned(),
            track_number: candidate.track_number(),
            disc_number: candidate.disc_number(),
            artist_id: candidate.artist_id().map(ArtistId::get),
            credits: candidate
                .credits()
                .iter()
                .map(|credit| ImportDraftCredit {
                    artist_id: credit.artist_id.map(ArtistId::get),
                    name: credit.name.clone(),
                    featuring: credit.featuring,
                })
                .collect(),
            owner_index: candidate.owner_index(),
            album_participants: candidate
                .album_participants()
                .iter()
                .map(|artist| artist.get())
                .collect(),
            artwork_source,
            album_artwork_source,
            artwork_origin,
            album_artwork_origin,
            artwork_fingerprint,
            album_artwork_fingerprint,
            artwork_cleared: candidate.artwork_cleared(),
            album_artwork_cleared: candidate.album_artwork_cleared(),
            existing_duplicate_at_capture: Some(!existing_match_ids_at_capture.is_empty()),
            existing_match_ids_at_capture,
            lyrics_text: candidate.lyrics_text().map(str::to_owned),
            decision: decision_name(candidate.decision()).to_owned(),
            checked,
        }
    }

    fn apply_to_candidate(
        &self,
        candidate: &mut ImportCandidate,
        report: &mut ImportDraftRestoreReport,
    ) {
        // Only apply values that actually differ. Re-applying unchanged fields
        // would mark every restored field as "manual review" and make a clean
        // recovery look edited even though the user never changed anything.
        if !self.title.trim().is_empty() && candidate.title() != self.title {
            candidate.set_title(self.title.clone());
        }
        if !self.credits.is_empty() {
            let credits = self
                .credits
                .iter()
                .map(|credit| {
                    ImportCredit::new(
                        credit.artist_id.map(ArtistId::new),
                        credit.name.clone(),
                        credit.featuring,
                    )
                })
                .collect::<Vec<_>>();
            if candidate.credits() != credits.as_slice() {
                candidate.set_credits(credits, self.owner_index);
            }
        } else if let Some(name) = self.artist_name.as_ref()
            && candidate.artist_name() != Some(name.as_str())
        {
            candidate.set_artist_name(Some(name.clone()));
        }
        if candidate.owner_index() != self.owner_index
            && self.owner_index < candidate.credits().len()
        {
            // set_credits already synced the owner; this covers drafts written
            // before credits were captured.
            candidate.set_owner_index(self.owner_index);
        }
        if candidate.album() != self.album.as_deref() {
            candidate.set_album(self.album.clone());
        }
        let release_type = release_type_from_name(&self.release_type);
        if candidate.release_type() != release_type {
            candidate.set_release_type(release_type);
        }
        if candidate.track_number() != self.track_number {
            candidate.set_track_number(self.track_number);
        }
        if candidate.disc_number() != self.disc_number {
            candidate.set_disc_number(self.disc_number);
        }
        let participants = self
            .album_participants
            .iter()
            .copied()
            .map(ArtistId::new)
            .collect::<Vec<_>>();
        if candidate.album_participants() != participants.as_slice() {
            candidate.clear_album_participants();
            for participant in participants {
                candidate.add_album_participant(participant);
            }
        }
        restore_candidate_artwork(
            candidate,
            report,
            ArtworkRestore {
                album: false,
                label: "Track artwork",
                cleared: self.artwork_cleared,
                origin: self.artwork_origin,
                source: self.artwork_source.as_deref(),
                fingerprint: self.artwork_fingerprint,
            },
        );
        restore_candidate_artwork(
            candidate,
            report,
            ArtworkRestore {
                album: true,
                label: "Album artwork",
                cleared: self.album_artwork_cleared,
                origin: self.album_artwork_origin,
                source: self.album_artwork_source.as_deref(),
                fingerprint: self.album_artwork_fingerprint,
            },
        );
        if candidate.lyrics_text() != self.lyrics_text.as_deref() {
            candidate.set_lyrics_text(self.lyrics_text.clone());
        }
        let desired = decision_from_name(&self.decision);
        let fresh_matches = exact_existing_match_ids(candidate.status());
        let mut saved_matches = self.existing_match_ids_at_capture.clone();
        saved_matches.sort_unstable();
        saved_matches.dedup();
        let same_reviewed_matches = self.existing_duplicate_at_capture == Some(true)
            && !saved_matches.is_empty()
            && saved_matches == fresh_matches;
        if desired == ImportDecision::ImportNew
            && !fresh_matches.is_empty()
            && !same_reviewed_matches
        {
            report.warnings.push(format!(
                "Reviewed import for {} now matches an existing library Track; it was skipped to prevent duplicate publication.",
                candidate.source_path().display()
            ));
            candidate.set_decision(ImportDecision::Skip);
        } else if desired == ImportDecision::UpdateExisting
            && !candidate.status().can_update_metadata()
        {
            report.warnings.push(format!(
                "Reviewed update for {} no longer has a unique exact-audio match; it was skipped.",
                candidate.source_path().display()
            ));
            candidate.set_decision(ImportDecision::Skip);
        } else {
            candidate.set_decision(desired);
        }
    }
}

impl ImportDraftTargetAlbum {
    fn capture(target: &ImportAlbumTarget) -> Self {
        Self {
            album_id: target.album_id.get(),
            owner_artist_id: target.owner_artist_id.get(),
            owner_name: target.owner_name.clone(),
            title: target.title.clone(),
            release_type: release_type_name(target.release_type).to_owned(),
            cover: target.cover.clone(),
            track_order: target.track_order.iter().map(|id| id.get()).collect(),
        }
    }

    /// Rebuilds the fixed-target snapshot. The catalogue generation is filled
    /// in by the caller from the current library; preflight revalidates the
    /// remaining fields before any commit.
    #[must_use]
    pub fn to_target(&self, generation: u64) -> ImportAlbumTarget {
        ImportAlbumTarget {
            album_id: crate::AlbumId::new(self.album_id),
            owner_artist_id: ArtistId::new(self.owner_artist_id),
            owner_name: self.owner_name.clone(),
            title: self.title.clone(),
            release_type: release_type_from_name(&self.release_type),
            cover: self.cover.clone(),
            track_order: self.track_order.iter().copied().map(TrackId::new).collect(),
            generation,
        }
    }
}

fn release_type_name(kind: ReleaseType) -> &'static str {
    kind.as_str()
}

fn release_type_from_name(name: &str) -> ReleaseType {
    match name {
        "ep" => ReleaseType::Ep,
        "single" => ReleaseType::Single,
        "compilation" => ReleaseType::Compilation,
        "other" => ReleaseType::Other,
        _ => ReleaseType::Album,
    }
}

fn decision_name(decision: ImportDecision) -> &'static str {
    match decision {
        ImportDecision::ImportNew => "import",
        ImportDecision::UpdateExisting => "update",
        ImportDecision::Skip => "skip",
    }
}

fn decision_from_name(name: &str) -> ImportDecision {
    match name {
        "update" => ImportDecision::UpdateExisting,
        "skip" => ImportDecision::Skip,
        _ => ImportDecision::ImportNew,
    }
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

/// Default per-user journal directory for production front-ends.
#[must_use]
pub fn default_draft_dir() -> Option<PathBuf> {
    flux_platform::app_dirs("flux").map(|dirs| dirs.config_dir().join("import-drafts"))
}

/// Stable file name for one canonical library root.
///
/// This is deliberately a filename hash rather than the raw path: library
/// names can be long, private or non-UTF-8, and one draft exists per root.
#[must_use]
pub fn draft_file_name(library_root: &Path) -> String {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in library_root.as_os_str().as_encoded_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}.json")
}

/// Path for one library's journal inside `dir`.
#[must_use]
pub fn draft_path_in(dir: &Path, library_root: &Path) -> PathBuf {
    dir.join(draft_file_name(library_root))
}

/// Why a journal could not be offered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportDraftError {
    /// The file could not be read within the bound.
    Io(String),
    /// The bytes are not a valid journal.
    Corrupt(String),
    /// The journal was written by an unsupported/newer Flux version.
    UnsupportedVersion(u32),
    /// The journal belongs to another library.
    LibraryMismatch,
}

impl std::fmt::Display for ImportDraftError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "draft could not be read: {error}"),
            Self::Corrupt(error) => write!(formatter, "draft is not readable: {error}"),
            Self::UnsupportedVersion(version) => {
                write!(formatter, "draft uses unsupported schema version {version}")
            }
            Self::LibraryMismatch => {
                write!(formatter, "draft belongs to a different library")
            }
        }
    }
}

impl std::error::Error for ImportDraftError {}

/// Saves a draft atomically, creating the journal directory when needed.
///
/// The file is user-private on Unix (`0600`, directory `0700`). Paths inside
/// the draft are serialized by serde; a non-UTF-8 path is reported as an
/// error instead of being lossily rewritten.
pub fn save_draft_in(dir: &Path, draft: &ImportDraft) -> Result<PathBuf, String> {
    if draft.sources.is_empty() && draft.candidates.is_empty() {
        return Err("there is nothing to save yet".to_owned());
    }
    std::fs::create_dir_all(dir)
        .map_err(|error| format!("could not create the draft directory: {error}"))?;
    restrict_directory(dir);
    let bytes = serde_json::to_vec(draft)
        .map_err(|error| format!("could not serialize the draft: {error}"))?;
    if bytes.len() as u64 > IMPORT_DRAFT_MAX_BYTES {
        return Err(format!(
            "the draft is larger than the {} MiB safety bound",
            IMPORT_DRAFT_MAX_BYTES / (1024 * 1024)
        ));
    }
    let path = draft_path_in(dir, &draft.library_root);
    flux_library::write_atomic(&path, &bytes)
        .map_err(|error| format!("could not write the draft: {error}"))?;
    restrict_file(&path);
    Ok(path)
}

/// Loads and validates a draft for `library_root`.
///
/// A missing journal returns `Ok(None)`. Expired journals are removed and also
/// return `Ok(None)`. Corrupt or unsupported journals are preserved: the
/// caller receives an error and may show it, but recovery never destroys the
/// only copy of the user's work.
pub fn load_draft_in(
    dir: &Path,
    library_root: &Path,
) -> Result<Option<ImportDraft>, ImportDraftError> {
    let path = draft_path_in(dir, library_root);
    let metadata = match std::fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(ImportDraftError::Io(error.to_string())),
    };
    if !metadata.file_type().is_file() {
        return Err(ImportDraftError::Corrupt(
            "journal path is not a regular file".to_owned(),
        ));
    }
    if metadata.len() > IMPORT_DRAFT_MAX_BYTES {
        return Err(ImportDraftError::Corrupt(format!(
            "journal is {} bytes, above the {} byte bound",
            metadata.len(),
            IMPORT_DRAFT_MAX_BYTES
        )));
    }
    let bytes = std::fs::read(&path).map_err(|error| ImportDraftError::Io(error.to_string()))?;
    let draft: ImportDraft = serde_json::from_slice(&bytes)
        .map_err(|error| ImportDraftError::Corrupt(error.to_string()))?;
    if !(1..=IMPORT_DRAFT_VERSION).contains(&draft.version) {
        return Err(ImportDraftError::UnsupportedVersion(draft.version));
    }
    if draft.library_root != library_root {
        return Err(ImportDraftError::LibraryMismatch);
    }
    if now_unix().saturating_sub(draft.saved_at_unix) > IMPORT_DRAFT_TTL_SECS {
        let _ = std::fs::remove_file(&path);
        return Ok(None);
    }
    if draft.sources.is_empty() && draft.candidates.is_empty() {
        return Ok(None);
    }
    Ok(Some(draft))
}

/// Removes the journal for one library. A missing file is not an error.
pub fn clear_draft_in(dir: &Path, library_root: &Path) {
    let _ = std::fs::remove_file(draft_path_in(dir, library_root));
}

/// Removes expired journals for every library in `dir`.
///
/// Expiry here is based on the file modification time so it can sweep journals
/// belonging to libraries that are not open, without parsing their contents.
/// Only regular `.json` files are considered; unrelated files and links are
/// left alone. Best effort: an unreadable directory or entry is ignored.
pub fn cleanup_expired_drafts_in(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|extension| extension.to_str()) != Some("json") {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        let expired = now
            .duration_since(modified)
            .is_ok_and(|age| age.as_secs() > IMPORT_DRAFT_TTL_SECS);
        if expired {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(unix)]
fn restrict_directory(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
}

#[cfg(not(unix))]
fn restrict_directory(_: &Path) {}

#[cfg(unix)]
fn restrict_file(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn restrict_file(_: &Path) {}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(test: &str) -> Self {
            static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let unique = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "flux-import-draft-test-{}-{test}-{unique}",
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

    fn sample_draft(root: &Path) -> ImportDraft {
        ImportDraft {
            version: IMPORT_DRAFT_VERSION,
            library_root: root.to_path_buf(),
            saved_at_unix: now_unix(),
            sources: vec![root.join("music")],
            recursive: true,
            copy_into_library: true,
            target_album: None,
            candidates: vec![ImportDraftCandidate {
                source_path: root.join("music/01 Song.flac"),
                title: "Song".to_owned(),
                artist_name: Some("Artist".to_owned()),
                album: Some("Album".to_owned()),
                release_type: "ep".to_owned(),
                track_number: Some(1),
                disc_number: Some(1),
                artist_id: Some(7),
                credits: vec![ImportDraftCredit {
                    artist_id: Some(7),
                    name: "Artist".to_owned(),
                    featuring: false,
                }],
                owner_index: 0,
                album_participants: vec![8],
                artwork_source: None,
                album_artwork_source: None,
                artwork_origin: None,
                album_artwork_origin: None,
                artwork_fingerprint: None,
                album_artwork_fingerprint: None,
                artwork_cleared: false,
                album_artwork_cleared: false,
                existing_duplicate_at_capture: Some(false),
                existing_match_ids_at_capture: Vec::new(),
                lyrics_text: Some("[00:01.00]line".to_owned()),
                decision: "skip".to_owned(),
                checked: true,
            }],
            selected_source: Some(root.join("music/01 Song.flac")),
            checked_sources: vec![root.join("music/01 Song.flac")],
            advanced_open: true,
        }
    }

    #[test]
    fn roundtrip_keeps_paths_and_reviewed_decisions() {
        let dir = TempDir::new("import-draft-roundtrip");
        let root = dir.path().join("Library");
        let drafts = dir.path().join("drafts");
        let draft = sample_draft(&root);
        let path = save_draft_in(&drafts, &draft).expect("save");
        assert!(path.is_file());
        assert_eq!(draft_path_in(&drafts, &root), path);
        let loaded = load_draft_in(&drafts, &root)
            .expect("load")
            .expect("draft present");
        assert_eq!(loaded, draft);
        clear_draft_in(&drafts, &root);
        assert!(load_draft_in(&drafts, &root).expect("load").is_none());
    }

    #[test]
    fn version_one_draft_loads_with_defaulted_provenance_for_fail_closed_migration() {
        let dir = TempDir::new("import-draft-v1");
        let root = dir.path().join("Library");
        let drafts = dir.path().join("drafts");
        std::fs::create_dir_all(&drafts).expect("drafts");
        let mut value = serde_json::to_value(sample_draft(&root)).expect("draft value");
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
        std::fs::write(
            draft_path_in(&drafts, &root),
            serde_json::to_vec_pretty(&value).expect("v1 bytes"),
        )
        .expect("write v1");
        let loaded = load_draft_in(&drafts, &root)
            .expect("v1 loads")
            .expect("draft exists");
        assert_eq!(loaded.version, 1);
        assert_eq!(loaded.candidates[0].artwork_origin, None);
        assert_eq!(loaded.candidates[0].artwork_fingerprint, None);
        assert!(!loaded.candidates[0].artwork_cleared);
        assert!(
            loaded.candidates[0]
                .existing_match_ids_at_capture
                .is_empty()
        );
    }

    #[test]
    fn corrupt_and_newer_journals_are_preserved_and_reported() {
        let dir = TempDir::new("import-draft-corrupt");
        let root = dir.path().join("Library");
        let drafts = dir.path().join("drafts");
        std::fs::create_dir_all(&drafts).expect("drafts");
        let path = draft_path_in(&drafts, &root);
        std::fs::write(&path, b"{not json").expect("write corrupt");
        assert!(matches!(
            load_draft_in(&drafts, &root),
            Err(ImportDraftError::Corrupt(_))
        ));
        assert!(path.is_file(), "corrupt journals are never deleted");

        let mut draft = sample_draft(&root);
        draft.version = IMPORT_DRAFT_VERSION + 1;
        save_draft_in(&drafts, &draft).expect("save newer");
        assert!(matches!(
            load_draft_in(&drafts, &root),
            Err(ImportDraftError::UnsupportedVersion(_))
        ));
        assert!(path.is_file());
    }

    #[test]
    fn drafts_are_library_scoped_and_expire() {
        let dir = TempDir::new("import-draft-scope");
        let root = dir.path().join("Library");
        let other = dir.path().join("Other");
        let drafts = dir.path().join("drafts");
        let mut draft = sample_draft(&root);
        save_draft_in(&drafts, &draft).expect("save");
        assert!(matches!(load_draft_in(&drafts, &other), Ok(None)));
        // A journal that was moved/copied under another library's file name
        // must be rejected by the embedded library root, not offered.
        std::fs::copy(
            draft_path_in(&drafts, &root),
            draft_path_in(&drafts, &other),
        )
        .expect("copy journal");
        assert!(matches!(
            load_draft_in(&drafts, &other),
            Err(ImportDraftError::LibraryMismatch)
        ));
        let _ = std::fs::remove_file(draft_path_in(&drafts, &other));

        draft.saved_at_unix = now_unix().saturating_sub(IMPORT_DRAFT_TTL_SECS + 1);
        save_draft_in(&drafts, &draft).expect("save expired");
        assert!(load_draft_in(&drafts, &root).expect("load").is_none());
        assert!(!draft_path_in(&drafts, &root).exists());
    }

    #[test]
    fn cleanup_sweeps_expired_journals_but_keeps_current_and_unrelated_files() {
        use std::time::Duration;

        let dir = TempDir::new("import-draft-cleanup");
        let root = dir.path().join("Library");
        let drafts = dir.path().join("drafts");
        let expired = save_draft_in(&drafts, &sample_draft(&root)).expect("save expired");
        std::fs::File::options()
            .write(true)
            .open(&expired)
            .expect("open expired")
            .set_modified(
                SystemTime::now()
                    .checked_sub(Duration::from_secs(IMPORT_DRAFT_TTL_SECS + 5))
                    .expect("old time"),
            )
            .expect("set mtime");
        let fresh_root = dir.path().join("Fresh");
        let fresh = save_draft_in(&drafts, &sample_draft(&fresh_root)).expect("save fresh");
        let unrelated = drafts.join("notes.txt");
        std::fs::write(&unrelated, b"keep me").expect("unrelated");

        cleanup_expired_drafts_in(&drafts);
        assert!(!expired.exists(), "expired journal was swept");
        assert!(fresh.exists(), "current journal was kept");
        assert!(unrelated.exists(), "unrelated files are untouched");
    }

    #[test]
    fn oversized_and_empty_drafts_are_rejected_without_touching_existing_files() {
        let dir = TempDir::new("import-draft-bounds");
        let root = dir.path().join("Library");
        let drafts = dir.path().join("drafts");
        std::fs::create_dir_all(&drafts).expect("drafts");
        let path = draft_path_in(&drafts, &root);
        std::fs::write(&path, vec![b'x'; (IMPORT_DRAFT_MAX_BYTES + 1) as usize])
            .expect("oversized");
        assert!(matches!(
            load_draft_in(&drafts, &root),
            Err(ImportDraftError::Corrupt(_))
        ));

        let empty = ImportDraft {
            version: IMPORT_DRAFT_VERSION,
            library_root: root,
            saved_at_unix: now_unix(),
            sources: Vec::new(),
            recursive: true,
            copy_into_library: true,
            target_album: None,
            candidates: Vec::new(),
            selected_source: None,
            checked_sources: Vec::new(),
            advanced_open: false,
        };
        assert!(save_draft_in(&drafts, &empty).is_err());
        assert!(path.is_file(), "an existing draft is preserved on refusal");
    }
}
