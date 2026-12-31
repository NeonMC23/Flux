//! Deterministic synthetic large-library benchmark harness (M39/M40).
//!
//! This binary never reads a user library. It creates a deterministic
//! canonical library (and optional portable store) under an explicit work
//! directory, executes representative read/write/import/reconciliation
//! workloads, and prints machine-readable latency distributions.
//!
//! Run in release mode:
//!   cargo run --release -p flux-bench -- --tracks 10000 --json-out out.json
//!
//! The fixture generation itself is outside the measured production
//! operations; it writes the canonical schema directly so a 100k-track
//! workload can be prepared without replaying 100k production transactions.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use flux_app::{
    AudioStatus, Controller, ImportAlbumTarget, ImportProgress, ImportRequest, ImportStorage,
    SmartCollection,
};
use flux_audio::engine::EngineHandle;
use flux_core::TrackId;
use flux_library::canonical::{CanonicalLibrary, ContentFingerprint};
use flux_library::portable::{ImportedTrack, MetadataOverrides};
use flux_library::{
    Availability, FileFingerprint, PortableStore, RelPath, TagSet, reconcile_portable_store,
    refresh_library_from_portable_store,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Default)]
struct Args {
    tracks: Vec<usize>,
    repeats: usize,
    workdir: Option<PathBuf>,
    json_out: Option<PathBuf>,
    keep: bool,
    portable: bool,
    background: bool,
}

fn parse_args() -> Args {
    let mut args = Args {
        tracks: Vec::new(),
        repeats: 3,
        workdir: None,
        json_out: None,
        keep: false,
        portable: false,
        background: false,
    };
    let mut iter = std::env::args().skip(1);
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--tracks" => {
                let value = iter.next().expect("--tracks needs a comma-separated list");
                args.tracks = value
                    .split(',')
                    .map(|part| part.trim().parse().expect("track count"))
                    .collect();
            }
            "--repeats" => {
                args.repeats = iter
                    .next()
                    .expect("--repeats needs a number")
                    .parse()
                    .expect("number");
            }
            "--workdir" => args.workdir = Some(PathBuf::from(iter.next().expect("--workdir path"))),
            "--json-out" => {
                args.json_out = Some(PathBuf::from(iter.next().expect("--json-out path")));
            }
            "--keep" => args.keep = true,
            "--portable" => args.portable = true,
            "--background" => args.background = true,
            "--help" | "-h" => {
                println!(
                    "flux-bench [--tracks 10000,50000,100000] [--repeats N] [--workdir DIR] [--json-out FILE] [--keep] [--portable] [--background]"
                );
                std::process::exit(0);
            }
            other => panic!("unknown argument: {other}"),
        }
    }
    if args.tracks.is_empty() {
        args.tracks = vec![10_000];
    }
    args
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Stats {
    n: usize,
    min_ms: f64,
    median_ms: f64,
    p95_ms: f64,
    max_ms: f64,
    mean_ms: f64,
    samples_ms: Vec<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
}

impl Stats {
    fn from_samples(mut samples: Vec<f64>, note: Option<String>) -> Self {
        samples.sort_by(|a, b| a.partial_cmp(b).expect("finite timing"));
        let n = samples.len();
        let sum: f64 = samples.iter().sum();
        let median = if n == 0 {
            0.0
        } else if n % 2 == 1 {
            samples[n / 2]
        } else {
            (samples[n / 2 - 1] + samples[n / 2]) / 2.0
        };
        let p95_index = if n == 0 {
            0
        } else {
            ((n - 1) as f64 * 0.95).ceil() as usize
        };
        Self {
            n,
            min_ms: samples.first().copied().unwrap_or(0.0),
            median_ms: median,
            p95_ms: samples.get(p95_index).copied().unwrap_or(0.0),
            max_ms: samples.last().copied().unwrap_or(0.0),
            mean_ms: if n == 0 { 0.0 } else { sum / n as f64 },
            samples_ms: samples,
            note,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct BenchmarkReport {
    tracks: usize,
    artists: usize,
    albums: usize,
    playlists: usize,
    repeats: usize,
    portable: bool,
    environment: Environment,
    fixture_generation_ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    peak_rss_kib: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rss_after_kib: Option<u64>,
    operations: BTreeMap<String, Stats>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Environment {
    os: String,
    arch: String,
    logical_cpus: usize,
    rustc: String,
    profile: String,
    workdir: String,
}

fn lcg_next(state: &mut u64) -> u64 {
    *state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    *state
}

fn fixture_artist_name(artist: u64) -> String {
    const STYLES: [&str; 8] = [
        "Aurora", "Cinder", "Drift", "Echo", "Fable", "Grove", "Harbor", "Ion",
    ];
    format!(
        "{} {}",
        STYLES[(artist as usize - 1) % STYLES.len()],
        artist
    )
}

fn fixture_album_title(album: u64) -> String {
    let season = match album % 4 {
        0 => "Winter",
        1 => "Spring",
        2 => "Summer",
        _ => "Autumn",
    };
    format!("{season} Sessions {album}")
}

fn fixture_track_title(track: u64) -> String {
    let words = [
        "Midnight", "Echoes", "Silver", "Horizon", "Paper", "Lanterns", "Static", "Café",
    ];
    format!(
        "{} {} {track:06}",
        words[(track as usize) % words.len()],
        words[(track as usize / 3) % words.len()]
    )
}

const AUDIO_BYTES: usize = 48;

fn fixture_wav(track: u64) -> Vec<u8> {
    // A deterministic tiny 44-byte WAV header plus 2 sample bytes carrying
    // the track ID so every managed audio file has a distinct fingerprint.
    let mut bytes = Vec::with_capacity(AUDIO_BYTES);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&40u32.to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&44_100u32.to_le_bytes());
    bytes.extend_from_slice(&44_100u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&8u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&4u32.to_le_bytes());
    bytes.extend_from_slice(&(track as u32).to_le_bytes());
    bytes
}

fn fingerprint(bytes: &[u8]) -> ContentFingerprint {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    ContentFingerprint {
        size_bytes: bytes.len() as u64,
        fnv1a64: hash,
    }
}

const COVER_BYTES: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H', b'D', b'R',
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, b'I', b'D', b'A', b'T', 0x08, 0xd7, 0x63, 0xf8, 0xcf, 0xc0, 0xf0,
    0x1f, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, b'I', b'E', b'N',
    b'D', 0xae, 0x42, 0x60, 0x82,
];

#[derive(Serialize)]
struct ArtistFile<'a> {
    schema_version: u32,
    kind: &'static str,
    id: u64,
    name: &'a str,
    aliases: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    image: Option<&'static str>,
}

#[derive(Serialize)]
struct AlbumFile<'a> {
    schema_version: u32,
    kind: &'static str,
    id: u64,
    owner_artist_id: u64,
    title: &'a str,
    release_type: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    cover: Option<&'static str>,
    track_order: Vec<u64>,
}

#[derive(Serialize)]
struct TrackFile<'a> {
    schema_version: u32,
    kind: &'static str,
    id: u64,
    title: &'a str,
    credited_artist_ids: Vec<u64>,
    owner_artist_id: u64,
    album_id: u64,
    track_number: u32,
    disc_number: u32,
    duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    lyrics: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    artwork: Option<&'static str>,
    fingerprint: ContentFingerprint,
    created_unix_ms: u64,
}

#[derive(Serialize)]
struct PlaylistFile<'a> {
    schema_version: u32,
    kind: &'static str,
    id: u64,
    name: &'a str,
    track_ids: Vec<u64>,
}

#[derive(Serialize)]
struct RatingFile {
    track_id: u64,
    rating: Option<u8>,
    favorite: bool,
}

#[derive(Serialize)]
struct CatalogArtist {
    id: u64,
    path: String,
}
#[derive(Serialize)]
struct CatalogAlbum {
    id: u64,
    artist_id: u64,
    path: String,
    participant_artist_ids: Vec<u64>,
}
#[derive(Serialize)]
struct CatalogTrack {
    id: u64,
    owner_artist_id: u64,
    album_id: u64,
    audio_path: String,
    record_path: String,
}
#[derive(Serialize)]
struct CatalogPlaylist {
    id: u64,
    path: String,
}

#[derive(Serialize)]
struct CatalogFile {
    schema_version: u32,
    kind: &'static str,
    library_id: String,
    generation: u64,
    next_track_id: u64,
    next_artist_id: u64,
    next_album_id: u64,
    next_playlist_id: u64,
    artists: Vec<CatalogArtist>,
    albums: Vec<CatalogAlbum>,
    tracks: Vec<CatalogTrack>,
    playlists: Vec<CatalogPlaylist>,
    ratings_path: &'static str,
}

#[derive(Serialize)]
struct ManifestFile {
    schema_version: u32,
    kind: &'static str,
    library_id: String,
    created_unix_ms: u64,
    catalog: &'static str,
}

#[derive(Serialize)]
struct RatingsFile {
    schema_version: u32,
    kind: &'static str,
    entries: Vec<RatingFile>,
}

fn write_json<T: Serialize>(path: &Path, value: &T) {
    fs::write(
        path,
        serde_json::to_vec_pretty(value).expect("serialize fixture"),
    )
    .expect("write fixture");
}

struct DatasetShape {
    tracks: usize,
    artists: usize,
    albums: usize,
    playlists: usize,
}

fn shape(tracks: usize) -> DatasetShape {
    let albums = (tracks / 10).max(1);
    let artists = (tracks / 250).max(100);
    let playlists = (tracks / 1_000).max(10);
    DatasetShape {
        tracks,
        artists,
        albums,
        playlists,
    }
}

fn artist_for_track(shape: &DatasetShape, track: u64) -> u64 {
    let album = (track - 1) / 10 + 1;
    let album_index = album - 1;
    album_index % shape.artists as u64 + 1
}

/// Writes a complete canonical schema-2 library directly. This is a
/// deterministic benchmark fixture, not a production publication path.
fn generate_canonical(root: &Path, shape: &DatasetShape) -> f64 {
    let started = Instant::now();
    let _ = fs::remove_dir_all(root);
    fs::create_dir_all(root).expect("fixture root");
    let library_id = "0123456789abcdef0123456789abcdef".to_owned();
    let created = 1_700_000_000_000u64;
    let library_id_for_manifest = library_id.clone();
    write_json(
        &root.join("library.flux"),
        &ManifestFile {
            schema_version: 2,
            kind: "flux-library",
            library_id,
            created_unix_ms: created,
            catalog: "catalog.flux",
        },
    );

    let mut catalog = CatalogFile {
        schema_version: 2,
        kind: "flux-catalog",
        library_id: library_id_for_manifest,
        generation: 1,
        next_track_id: shape.tracks as u64 + 1,
        next_artist_id: shape.artists as u64 + 1,
        next_album_id: shape.albums as u64 + 1,
        next_playlist_id: shape.playlists as u64 + 1,
        artists: Vec::with_capacity(shape.artists),
        albums: Vec::with_capacity(shape.albums),
        tracks: Vec::with_capacity(shape.tracks),
        playlists: Vec::with_capacity(shape.playlists),
        ratings_path: "ratings.flux",
    };

    for artist in 1..=shape.artists as u64 {
        let name = fixture_artist_name(artist);
        let rel = format!("artists/artist_{artist:06}");
        let dir = root.join(&rel);
        fs::create_dir_all(&dir).expect("artist dir");
        let aliases = if artist.is_multiple_of(11) {
            vec![format!("The {name}")]
        } else {
            Vec::new()
        };
        write_json(
            &dir.join("artist.flux"),
            &ArtistFile {
                schema_version: 2,
                kind: "flux-artist",
                id: artist,
                name: &name,
                aliases,
                image: None,
            },
        );
        catalog.artists.push(CatalogArtist {
            id: artist,
            path: rel,
        });
    }

    let album_dirs: Vec<(u64, u64, PathBuf, Vec<u64>)> = (1..=shape.albums as u64)
        .map(|album| {
            let owner = artist_for_track(shape, (album - 1) * 10 + 1);
            let title = fixture_album_title(album);
            let rel = format!("artists/artist_{owner:06}/albums/album_{album:06}");
            let dir = root.join(&rel);
            fs::create_dir_all(dir.join("tracks")).expect("album tracks dir");
            let track_order = ((album - 1) * 10 + 1..=album * 10).collect::<Vec<_>>();
            let cover = if album % 2 == 1 {
                Some("cover.png")
            } else {
                None
            };
            if cover.is_some() {
                fs::write(dir.join("cover.png"), COVER_BYTES).expect("cover");
            }
            let mut participants = vec![owner];
            if album.is_multiple_of(13) && shape.artists > 1 {
                let other = owner % shape.artists as u64 + 1;
                participants.push(other);
            }
            write_json(
                &dir.join("album.flux"),
                &AlbumFile {
                    schema_version: 2,
                    kind: "flux-album",
                    id: album,
                    owner_artist_id: owner,
                    title: &title,
                    release_type: if album.is_multiple_of(9) {
                        "ep"
                    } else {
                        "album"
                    },
                    cover,
                    track_order: track_order.clone(),
                },
            );
            catalog.albums.push(CatalogAlbum {
                id: album,
                artist_id: owner,
                path: rel,
                participant_artist_ids: participants,
            });
            (album, owner, dir, track_order)
        })
        .collect();

    let mut ratings_entries = Vec::with_capacity(shape.tracks / 3);
    let mut playlist_state = 0x9e37_79b9_7f4a_7c15u64 ^ shape.tracks as u64;
    for playlist in 1..=shape.playlists as u64 {
        let name = format!("Mix {playlist:03}");
        let mut track_ids = Vec::with_capacity(120);
        let mut seen = HashSet::new();
        while track_ids.len() < 120 {
            let raw = lcg_next(&mut playlist_state) % shape.tracks as u64 + 1;
            if seen.insert(raw) {
                track_ids.push(raw);
            }
        }
        let rel = format!("playlists/playlist_{playlist:06}.flux");
        let dir = root.join("playlists");
        fs::create_dir_all(&dir).expect("playlists dir");
        write_json(
            &root.join(&rel),
            &PlaylistFile {
                schema_version: 2,
                kind: "flux-playlist",
                id: playlist,
                name: &name,
                track_ids: track_ids.clone(),
            },
        );
        catalog.playlists.push(CatalogPlaylist {
            id: playlist,
            path: rel,
        });
    }

    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .clamp(1, 8)
        .min(shape.tracks.max(1));
    let chunk = shape.tracks.div_ceil(threads).max(1);
    let album_dirs_ref = &album_dirs;
    let catalog_tracks = Mutex::new(Vec::<(usize, CatalogTrack)>::new());
    let ratings = Mutex::new(Vec::<(usize, RatingFile)>::new());
    std::thread::scope(|scope| {
        for worker in 0..threads {
            let start = worker * chunk + 1;
            if start > shape.tracks {
                continue;
            }
            let end = ((worker + 1) * chunk).min(shape.tracks);
            let catalog_tracks = &catalog_tracks;
            let ratings = &ratings;
            scope.spawn(move || {
                let mut local_catalog = Vec::with_capacity(end - start + 1);
                let mut local_ratings = Vec::with_capacity((end - start + 1) / 3);
                for raw_track in start..=end {
                    let track = raw_track as u64;
                    let album_index = ((track - 1) / 10) as usize;
                    let (album, owner, dir, _) = &album_dirs_ref[album_index];
                    let title = fixture_track_title(track);
                    let rel_audio = format!(
                        "artists/artist_{owner:06}/albums/album_{album:06}/tracks/track_{track:06}.wav"
                    );
                    let rel_record = format!(
                        "artists/artist_{owner:06}/albums/album_{album:06}/tracks/track_{track:06}.flux"
                    );
                    let tracks_dir = dir.join("tracks");
                    let audio = fixture_wav(track);
                    fs::write(tracks_dir.join(format!("track_{track:06}.wav")), &audio)
                        .expect("audio fixture");
                    let has_lyrics = track.is_multiple_of(5);
                    let lyrics = has_lyrics.then(|| format!("track_{track:06}.lrc"));
                    if let Some(name) = &lyrics {
                        fs::write(
                            tracks_dir.join(name),
                            format!("[00:01.00]Line one for track {track}\n[00:03.00]Line two\n"),
                        )
                        .expect("lyrics fixture");
                    }
                    let mut credits = vec![*owner];
                    if track.is_multiple_of(17) && shape.artists > 1 {
                        credits.push(*owner % shape.artists as u64 + 1);
                    }
                    write_json(
                        &tracks_dir.join(format!("track_{track:06}.flux")),
                        &TrackFile {
                            schema_version: 2,
                            kind: "flux-track",
                            id: track,
                            title: &title,
                            credited_artist_ids: credits,
                            owner_artist_id: *owner,
                            album_id: *album,
                            track_number: ((track - 1) % 10 + 1) as u32,
                            disc_number: 1,
                            duration_ms: 180_000 + (track % 120) * 1_000,
                            lyrics,
                            artwork: None,
                            fingerprint: fingerprint(&audio),
                            created_unix_ms: 1_700_000_000_000 + track * 1_000,
                        },
                    );
                    if track % 10 == 3 {
                        let rating = (track % 5 + 1) as u8;
                        local_ratings.push((
                            track as usize,
                            RatingFile {
                                track_id: track,
                                rating: Some(rating),
                                favorite: track % 10 == 3 && rating >= 4,
                            },
                        ));
                    }
                    local_catalog.push((
                        track as usize,
                        CatalogTrack {
                            id: track,
                            owner_artist_id: *owner,
                            album_id: *album,
                            audio_path: rel_audio,
                            record_path: rel_record,
                        },
                    ));
                }
                catalog_tracks.lock().expect("catalog lock").extend(local_catalog);
                ratings.lock().expect("ratings lock").extend(local_ratings);
            });
        }
    });
    let mut track_entries = catalog_tracks.into_inner().expect("catalog tracks");
    track_entries.sort_by_key(|(id, _)| *id);
    catalog.tracks = track_entries.into_iter().map(|(_, entry)| entry).collect();
    let mut rating_entries = ratings.into_inner().expect("ratings");
    rating_entries.sort_by_key(|(id, _)| *id);
    ratings_entries.extend(rating_entries.into_iter().map(|(_, entry)| entry));
    write_json(
        &root.join("ratings.flux"),
        &RatingsFile {
            schema_version: 2,
            kind: "flux-ratings",
            entries: ratings_entries,
        },
    );
    write_json(&root.join("catalog.flux"), &catalog);
    started.elapsed().as_secs_f64() * 1000.0
}

fn time_ms<T>(operation: impl FnOnce() -> T) -> (T, f64) {
    let started = Instant::now();
    let value = operation();
    (value, started.elapsed().as_secs_f64() * 1000.0)
}

fn measure_samples(mut operation: impl FnMut(usize) -> f64, repetitions: usize) -> Stats {
    let mut samples = Vec::with_capacity(repetitions);
    for index in 0..repetitions {
        samples.push(operation(index));
    }
    Stats::from_samples(samples, None)
}

fn import_request(controller: &Controller, sources: Vec<PathBuf>) -> ImportRequest {
    ImportRequest {
        sources,
        recursive: false,
        storage: ImportStorage::Copy,
        library_root: controller
            .canonical_root()
            .or_else(|| controller.portable_root())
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
        target_album: None::<ImportAlbumTarget>,
        generation: controller.generation(),
        library_session: controller.library_session(),
    }
}

fn run_canonical(
    root: &Path,
    shape: &DatasetShape,
    repeats: usize,
    portable: bool,
    background: bool,
) -> BenchmarkReport {
    let mut operations = BTreeMap::new();
    let fixture_generation_ms = generate_canonical(root, shape);

    let (first_open, cold_ms) = time_ms(|| CanonicalLibrary::open(root).expect("open canonical"));
    operations.insert(
        "canonical_open_first_after_generation".to_owned(),
        Stats::from_samples(
            vec![cold_ms],
            Some(
                "single first open on the freshly generated fixture; page cache is warm".to_owned(),
            ),
        ),
    );
    drop(first_open);
    operations.insert(
        "canonical_open_reopen".to_owned(),
        measure_samples(
            |_| {
                let (_, ms) = time_ms(|| CanonicalLibrary::open(root).expect("reopen canonical"));
                ms
            },
            repeats,
        ),
    );

    let store = CanonicalLibrary::open(root).expect("open for reconstruction");
    operations.insert(
        "canonical_runtime_library_reconstruct".to_owned(),
        measure_samples(
            |_| {
                let (library, ms) = time_ms(|| store.runtime_library());
                assert_eq!(library.len(), shape.tracks);
                ms
            },
            repeats,
        ),
    );
    drop(store);

    let (engine, _control) = EngineHandle::spawn_null(48_000, 1);
    let (mut controller, controller_open_ms) = time_ms(|| {
        Controller::new_canonical(engine, AudioStatus::Ready, root).expect("controller open")
    });
    operations.insert(
        "controller_open".to_owned(),
        Stats::from_samples(
            vec![controller_open_ms],
            Some(
                "includes canonical open plus runtime snapshot, queue/history load and lock"
                    .to_owned(),
            ),
        ),
    );

    let queries = [
        ("search_common_midnight", "midnight"),
        ("search_common_echoes", "echoes"),
        ("search_rare_track_id", "track 000042"),
        ("search_no_match", "zzzz-not-present"),
    ];
    for (label, query) in queries {
        let found = controller.search(query).len();
        let stats = measure_samples(
            |_| {
                let (results, ms) = time_ms(|| controller.search(query).len());
                assert_eq!(results, found);
                ms
            },
            repeats.max(3),
        );
        operations.insert(label.to_owned(), stats);
    }
    operations.insert(
        "search_artists".to_owned(),
        measure_samples(
            |_| {
                let (_, ms) =
                    time_ms(|| std::hint::black_box(controller.search_artists("aurora").len()));
                ms
            },
            repeats.max(3),
        ),
    );
    operations.insert(
        "search_albums".to_owned(),
        measure_samples(
            |_| {
                let (_, ms) =
                    time_ms(|| std::hint::black_box(controller.search_albums("Sessions").len()));
                ms
            },
            repeats.max(3),
        ),
    );

    let lookup_count = 500usize;
    let lookup_ids: Vec<TrackId> = (0..lookup_count)
        .map(|index| TrackId::new(((index * 997) % shape.tracks + 1) as u64))
        .collect();
    operations.insert(
        "controller_track_lookup_500".to_owned(),
        measure_samples(
            |_| {
                let (_, ms) = time_ms(|| {
                    let mut found = 0usize;
                    for id in &lookup_ids {
                        if controller.track(*id).is_some() {
                            found += 1;
                        }
                    }
                    assert_eq!(found, lookup_count);
                });
                ms
            },
            repeats,
        ),
    );
    operations.insert(
        "controller_rating_lookup_500".to_owned(),
        measure_samples(
            |_| {
                let (_, ms) = time_ms(|| {
                    let mut sum = 0u64;
                    for id in &lookup_ids {
                        if let Some(rating) = controller.rating(*id) {
                            sum +=
                                u64::from(rating.favorite) + u64::from(rating.rating.unwrap_or(0));
                        }
                    }
                    std::hint::black_box(sum);
                });
                ms
            },
            repeats,
        ),
    );
    operations.insert(
        "controller_visible_slice_50".to_owned(),
        measure_samples(
            |index| {
                let offset = (index * 977) % shape.tracks.saturating_sub(50).max(1);
                let (_, ms) = time_ms(|| {
                    let slice = &controller.tracks()[offset..(offset + 50).min(shape.tracks)];
                    std::hint::black_box(slice.len());
                });
                ms
            },
            repeats.max(5),
        ),
    );
    operations.insert(
        "smart_favorites".to_owned(),
        measure_samples(
            |_| {
                let (result, ms) =
                    time_ms(|| controller.smart_collection_tracks(SmartCollection::Favorites));
                std::hint::black_box(result.len());
                ms
            },
            repeats,
        ),
    );
    operations.insert(
        "smart_recently_added_sort".to_owned(),
        measure_samples(
            |_| {
                let (result, ms) =
                    time_ms(|| controller.smart_collection_tracks(SmartCollection::RecentlyAdded));
                assert_eq!(result.len(), shape.tracks);
                ms
            },
            repeats,
        ),
    );
    operations.insert(
        "smart_no_artwork".to_owned(),
        measure_samples(
            |_| {
                let (result, ms) =
                    time_ms(|| controller.smart_collection_tracks(SmartCollection::NoArtwork));
                std::hint::black_box(result.len());
                ms
            },
            repeats,
        ),
    );

    // Import analysis over 50 new sources against the full existing library.
    let imports_dir = root.parent().expect("fixture parent").join("incoming");
    let _ = fs::remove_dir_all(&imports_dir);
    fs::create_dir_all(&imports_dir).expect("incoming dir");
    let import_sources = (1..=50u64)
        .map(|index| {
            let source =
                imports_dir.join(format!("New Artist/New Album/{index:03} - New Song.wav"));
            fs::create_dir_all(source.parent().expect("parent")).expect("source dir");
            fs::write(&source, fixture_wav(1_000_000 + index)).expect("source wav");
            source
        })
        .collect::<Vec<_>>();
    let progress = Arc::new(Mutex::new(ImportProgress::default()));
    let cancel = Arc::new(AtomicBool::new(false));
    let (plan, plan_ms) = time_ms(|| {
        flux_app::prepare_import_plan(
            import_request(&controller, import_sources.clone()),
            Arc::clone(&progress),
            Arc::clone(&cancel),
        )
    });
    assert_eq!(plan.candidates.len(), 50);
    operations.insert(
        "import_plan_50_over_existing".to_owned(),
        Stats::from_samples(
            vec![plan_ms],
            Some("includes request snapshot construction over the existing library".to_owned()),
        ),
    );
    let progress = Arc::new(Mutex::new(ImportProgress::default()));
    let cancel = Arc::new(AtomicBool::new(false));
    let (prepared, prepare_ms) = time_ms(|| {
        flux_app::prepare_import_files(&plan, Arc::clone(&progress), Arc::clone(&cancel))
    });
    assert!(prepared.items.iter().all(|item| item.error.is_none()));
    operations.insert(
        "import_prepare_files_50".to_owned(),
        Stats::from_samples(vec![prepare_ms], None),
    );
    let (apply_result, apply_ms) = time_ms(|| controller.apply_import_plan(&plan, &prepared));
    let report = apply_result.expect("apply import plan");
    assert_eq!(report.imported, 50);
    operations.insert(
        "import_apply_50_publication".to_owned(),
        Stats::from_samples(
            vec![apply_ms],
            Some("synchronous canonical transaction + in-memory refresh".to_owned()),
        ),
    );
    controller.shutdown();

    // Canonical mutation workloads on the fresh post-import library.
    let mut store = CanonicalLibrary::open(root).expect("open for mutations");
    let total_tracks = store.tracks().count();
    operations.insert(
        "canonical_rating_update".to_owned(),
        measure_samples(
            |index| {
                let id = TrackId::new(((index * 7) % total_tracks + 1) as u64);
                let (_, ms) = time_ms(|| {
                    store
                        .set_rating(
                            id,
                            Some((index.rem_euclid(5) as u64 + 1) as u8),
                            index.is_multiple_of(2),
                        )
                        .expect("set rating");
                });
                ms
            },
            repeats,
        ),
    );
    operations.insert(
        "canonical_rating_batch_100".to_owned(),
        measure_samples(
            |_| {
                let updates = (0..100)
                    .map(|offset| {
                        (
                            TrackId::new(((offset * 13) % total_tracks + 1) as u64),
                            Some((offset % 5 + 1) as u8),
                            offset.is_multiple_of(2),
                        )
                    })
                    .collect::<Vec<_>>();
                let (_, ms) = time_ms(|| store.set_ratings(&updates).expect("batch ratings"));
                ms
            },
            2,
        ),
    );
    operations.insert(
        "canonical_metadata_update_single".to_owned(),
        measure_samples(
            |index| {
                let track = store
                    .track(TrackId::new(((index * 11) % total_tracks + 1) as u64))
                    .expect("track")
                    .clone();
                let (_, ms) = time_ms(|| {
                    store
                        .update_track_metadata(
                            track.id,
                            format!("Edited {} {index}", track.title),
                            track.credited_artist_ids.clone(),
                            track.track_number,
                            track.disc_number,
                            track.duration_ms,
                        )
                        .expect("metadata update");
                });
                ms
            },
            repeats,
        ),
    );
    operations.insert(
        "canonical_playlist_create".to_owned(),
        measure_samples(
            |index| {
                let (_, ms) = time_ms(|| {
                    store
                        .set_playlist(None, format!("Benchmark Create {index}"), Vec::new())
                        .expect("create playlist");
                });
                ms
            },
            repeats,
        ),
    );
    let playlist_id = store
        .set_playlist(None, "Benchmark Edit Target", Vec::new())
        .expect("playlist for edit");
    operations.insert(
        "canonical_playlist_edit".to_owned(),
        measure_samples(
            |index| {
                let track_ids = (0..=index)
                    .map(|offset| TrackId::new((offset * 17 % total_tracks + 1) as u64))
                    .collect::<Vec<_>>();
                let (_, ms) = time_ms(|| {
                    store
                        .set_playlist(
                            Some(playlist_id),
                            format!("Benchmark Edit {index}"),
                            track_ids,
                        )
                        .expect("edit playlist");
                });
                ms
            },
            repeats,
        ),
    );
    // Create one more clean backup snapshot of the current catalogue (with
    // every referenced resource present) before measuring restore.
    store
        .set_rating(TrackId::new(1), Some(5), true)
        .expect("snapshot-prep rating");
    let backups = store
        .catalogue_backup_generations()
        .expect("backup generations");
    if let Some(generation) = backups.last().copied() {
        let (_, restore_ms) = time_ms(|| {
            store
                .restore_catalogue_backup(generation)
                .expect("restore backup");
        });
        operations.insert(
            "canonical_backup_restore".to_owned(),
            Stats::from_samples(
                vec![restore_ms],
                Some(format!(
                    "restored generation {generation}; {} generation snapshot(s) present",
                    backups.len()
                )),
            ),
        );
    }
    operations.insert(
        "canonical_backup_prune".to_owned(),
        Stats::from_samples(
            vec![
                time_ms(|| {
                    store.prune_catalogue_backups().expect("prune backups");
                })
                .1,
            ],
            None,
        ),
    );
    if store.playlist(playlist_id).is_some() {
        operations.insert(
            "canonical_playlist_delete".to_owned(),
            Stats::from_samples(
                vec![
                    time_ms(|| {
                        store.delete_playlist(playlist_id).expect("delete playlist");
                    })
                    .1,
                ],
                None,
            ),
        );
    }
    drop(store);
    if background {
        run_background_workloads(root, &mut operations);
    }

    let mut portable_meta = None;
    if portable {
        let portable_root = root.parent().expect("fixture parent").join("portable");
        let (portable_operations, generation_ms, _) = run_portable(&portable_root, shape, repeats);
        operations.extend(portable_operations);
        portable_meta = Some(generation_ms);
        let _ = fs::remove_dir_all(&portable_root);
    }
    if let Some(portable_generation_ms) = portable_meta {
        operations.insert(
            "portable_fixture_generation".to_owned(),
            Stats::from_samples(
                vec![portable_generation_ms],
                Some("fixture setup only; not a production operation".to_owned()),
            ),
        );
    }

    let (peak_rss_kib, rss_after_kib) = process_memory_kib();
    BenchmarkReport {
        tracks: shape.tracks,
        artists: shape.artists,
        albums: shape.albums,
        playlists: shape.playlists,
        repeats,
        portable,
        environment: environment(root),
        fixture_generation_ms,
        peak_rss_kib,
        rss_after_kib,
        operations,
    }
}

fn process_memory_kib() -> (Option<u64>, Option<u64>) {
    let Ok(status) = fs::read_to_string("/proc/self/status") else {
        return (None, None);
    };
    let field = |name: &str| {
        status
            .lines()
            .find(|line| line.starts_with(name))
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|value| value.parse::<u64>().ok())
    };
    (field("VmHWM:"), field("VmRSS:"))
}

fn run_background_workloads(root: &Path, operations: &mut BTreeMap<String, Stats>) {
    let (engine, _control) = EngineHandle::spawn_null(48_000, 1);
    let mut controller =
        Controller::new_canonical(engine, AudioStatus::Ready, root).expect("background controller");
    let tracks_before_import = controller.tracks().len();
    let existing_id = controller.tracks()[0].0;
    let imports_dir = root
        .parent()
        .expect("fixture parent")
        .join("incoming-background");
    let _ = fs::remove_dir_all(&imports_dir);
    fs::create_dir_all(&imports_dir).expect("background incoming dir");
    let import_sources = (1..=50u64)
        .map(|index| {
            let source = imports_dir.join(format!(
                "Background Artist/Background Album/{index:03} - BG.wav"
            ));
            fs::create_dir_all(source.parent().expect("parent")).expect("source dir");
            fs::write(&source, fixture_wav(2_000_000 + index)).expect("background source wav");
            source
        })
        .collect::<Vec<_>>();
    let progress = Arc::new(Mutex::new(ImportProgress::default()));
    let cancel = Arc::new(AtomicBool::new(false));
    let (plan, plan_prepare_ms) = time_ms(|| {
        let plan = flux_app::prepare_import_plan(
            import_request(&controller, import_sources.clone()),
            Arc::clone(&progress),
            Arc::clone(&cancel),
        );
        let prepared = flux_app::prepare_import_files(
            &plan,
            Arc::new(Mutex::new(ImportProgress::default())),
            Arc::new(AtomicBool::new(false)),
        );
        assert_eq!(plan.candidates.len(), 50);
        assert!(prepared.items.iter().all(|item| item.error.is_none()));
        (plan, prepared)
    });
    operations.insert(
        "background_import_plan_and_prepare_sync".to_owned(),
        Stats::from_samples(
            vec![plan_prepare_ms],
            Some(
                "synchronous review planning and copy validation before background start"
                    .to_owned(),
            ),
        ),
    );
    let (plan, prepared) = plan;
    let (started, start_ms) = time_ms(|| controller.start_import_publication(&plan, &prepared));
    let operation_id = started.expect("start background import");
    let started_wall = Instant::now();
    let mut poll_samples = Vec::new();
    let mut search_samples = Vec::new();
    let mut lookup_samples = Vec::new();
    let mut queue_interaction_ms = None;
    let mut next_search = Instant::now();
    let (import_result, total_ms) = loop {
        let (_, poll_ms) = time_ms(|| {
            let events = controller.poll();
            std::hint::black_box(events.len());
        });
        poll_samples.push(poll_ms);
        if let Some((id, result)) = controller.take_background_import_result() {
            assert_eq!(id, operation_id);
            break (result, started_wall.elapsed().as_secs_f64() * 1000.0);
        }
        assert!(
            controller.is_background_operation_running(),
            "background import ended without a result"
        );
        let now = Instant::now();
        if now >= next_search {
            let (_, search_ms) =
                time_ms(|| std::hint::black_box(controller.search("midnight").len()));
            search_samples.push(search_ms);
            next_search = now + Duration::from_millis(20);
        }
        let (_, lookup_ms) = time_ms(|| {
            let mut found = 0usize;
            for offset in 0..50u64 {
                let id = TrackId::new((offset * 13 + 1).min(tracks_before_import as u64));
                if controller.track(id).is_some() {
                    found += 1;
                }
            }
            std::hint::black_box(found);
        });
        lookup_samples.push(lookup_ms);
        if queue_interaction_ms.is_none() {
            let (_, queue_ms) = time_ms(|| {
                controller
                    .enqueue_track(existing_id)
                    .expect("queue interaction during background import");
            });
            queue_interaction_ms = Some(queue_ms);
        }
        assert!(
            started_wall.elapsed() < Duration::from_secs(120),
            "background import timed out"
        );
        std::thread::sleep(Duration::from_millis(2));
    };
    let report = match import_result {
        flux_app::BackgroundTaskResult::Completed(report) => report,
        other => panic!("unexpected background import result: {other:?}"),
    };
    assert_eq!(report.imported, 50);
    assert_eq!(controller.tracks().len(), tracks_before_import + 50);
    assert_eq!(controller.current_id(), Some(existing_id));
    operations.insert(
        "background_import_start_block_ms".to_owned(),
        Stats::from_samples(
            vec![start_ms],
            Some("synchronous start cost: preflight/preparation and worker spawn".to_owned()),
        ),
    );
    operations.insert(
        "background_import_total_ms".to_owned(),
        Stats::from_samples(
            vec![total_ms],
            Some(
                "wall time while polling and running foreground reads/queue interaction".to_owned(),
            ),
        ),
    );
    let poll_count = poll_samples.len();
    operations.insert(
        "background_import_poll_latency".to_owned(),
        Stats::from_samples(poll_samples, Some(format!("{poll_count} UI poll calls"))),
    );
    operations.insert(
        "background_import_search_under_load".to_owned(),
        Stats::from_samples(search_samples, None),
    );
    operations.insert(
        "background_import_lookup_50_under_load".to_owned(),
        Stats::from_samples(lookup_samples, None),
    );
    operations.insert(
        "background_import_queue_interaction".to_owned(),
        Stats::from_samples(queue_interaction_ms.into_iter().collect(), None),
    );

    let current_generation = controller.generation();
    let backups = controller
        .catalogue_backup_generations()
        .expect("background backup generations");
    let target_generation = backups
        .into_iter()
        .filter(|generation| *generation < current_generation)
        .max()
        .expect("a retained backup older than the current generation");
    let (started, restore_start_ms) =
        time_ms(|| controller.start_catalogue_backup_restore(target_generation));
    let restore_id = started.expect("start background restore");
    let restore_wall = Instant::now();
    let mut restore_poll_samples = Vec::new();
    let mut restore_search_samples = Vec::new();
    let mut restore_lookup_samples = Vec::new();
    let mut next_restore_search = Instant::now();
    let (restore_result, restore_total_ms) = loop {
        let (_, poll_ms) = time_ms(|| {
            let events = controller.poll();
            std::hint::black_box(events.len());
        });
        restore_poll_samples.push(poll_ms);
        if let Some((id, result)) = controller.take_background_restore_result() {
            assert_eq!(id, restore_id);
            break (result, restore_wall.elapsed().as_secs_f64() * 1000.0);
        }
        assert!(
            controller.is_background_operation_running(),
            "background restore ended without a result"
        );
        let now = Instant::now();
        if now >= next_restore_search {
            let (_, search_ms) =
                time_ms(|| std::hint::black_box(controller.search("midnight").len()));
            restore_search_samples.push(search_ms);
            next_restore_search = now + Duration::from_millis(20);
        }
        let (_, lookup_ms) = time_ms(|| {
            let mut found = 0usize;
            for offset in 0..50u64 {
                let id = TrackId::new((offset * 13 + 1).min(tracks_before_import as u64));
                if controller.track(id).is_some() {
                    found += 1;
                }
            }
            std::hint::black_box(found);
        });
        restore_lookup_samples.push(lookup_ms);
        assert!(
            restore_wall.elapsed() < Duration::from_secs(120),
            "background restore timed out"
        );
        std::thread::sleep(Duration::from_millis(2));
    };
    match restore_result {
        flux_app::BackgroundTaskResult::Completed(()) => {}
        other => panic!("unexpected background restore result: {other:?}"),
    }
    assert_eq!(controller.tracks().len(), tracks_before_import);
    operations.insert(
        "background_restore_start_block_ms".to_owned(),
        Stats::from_samples(
            vec![restore_start_ms],
            Some(format!("target backup generation {target_generation}")),
        ),
    );
    operations.insert(
        "background_restore_total_ms".to_owned(),
        Stats::from_samples(
            vec![restore_total_ms],
            Some("wall time while polling and running foreground reads".to_owned()),
        ),
    );
    operations.insert(
        "background_restore_poll_latency".to_owned(),
        Stats::from_samples(restore_poll_samples, None),
    );
    operations.insert(
        "background_restore_search_under_load".to_owned(),
        Stats::from_samples(restore_search_samples, None),
    );
    operations.insert(
        "background_restore_lookup_50_under_load".to_owned(),
        Stats::from_samples(restore_lookup_samples, None),
    );
    controller.shutdown();
}

fn run_portable(
    root: &Path,
    shape: &DatasetShape,
    repeats: usize,
) -> (BTreeMap<String, Stats>, f64, usize) {
    let started = Instant::now();
    let _ = fs::remove_dir_all(root);
    fs::create_dir_all(root.join("audio")).expect("portable audio dir");
    let mut store = PortableStore::create(root).expect("create portable");
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .clamp(1, 8);
    let chunk = shape.tracks.div_ceil(threads).max(1);
    std::thread::scope(|scope| {
        for worker in 0..threads {
            let start = worker * chunk + 1;
            if start > shape.tracks {
                continue;
            }
            let end = ((worker + 1) * chunk).min(shape.tracks);
            scope.spawn(move || {
                for raw_track in start..=end {
                    let track = raw_track as u64;
                    let bytes = fixture_wav(track);
                    fs::write(root.join(format!("audio/track_{track:06}.wav")), bytes)
                        .expect("portable audio");
                }
            });
        }
    });
    let mut records = Vec::with_capacity(shape.tracks);
    for track in 1..=shape.tracks as u64 {
        let bytes = fixture_wav(track);
        records.push(ImportedTrack {
            id: TrackId::new(track),
            path: RelPath::from_utf8(&format!("audio/track_{track:06}.wav")).expect("rel path"),
            availability: Availability::Present,
            file: Some(FileFingerprint {
                size_bytes: bytes.len() as u64,
                modified_unix_ms: 1_700_000_000_000 + track,
            }),
            tags: TagSet {
                title: Some(fixture_track_title(track)),
                artist: Some(fixture_artist_name(artist_for_track(shape, track))),
                album: Some(fixture_album_title((track - 1) / 10 + 1)),
                ..TagSet::default()
            },
            overrides: MetadataOverrides::new(),
            artist_id: None,
            added_unix_ms: 1_700_000_000_000 + track,
            updated_unix_ms: 1_700_000_000_000 + track,
        });
    }
    store
        .import_tracks(records, shape.tracks as u64 + 1)
        .expect("portable bulk import");
    store.commit().expect("portable commit");
    let fixture_generation_ms = started.elapsed().as_secs_f64() * 1000.0;
    drop(store);

    let mut operations = BTreeMap::new();
    operations.insert(
        "portable_open".to_owned(),
        measure_samples(
            |_| {
                let (opened, ms) = time_ms(|| PortableStore::open(root).expect("portable open"));
                assert!(opened.store.len() == shape.tracks);
                ms
            },
            repeats,
        ),
    );
    let mut opened = PortableStore::open(root)
        .expect("portable open mutations")
        .store;
    operations.insert(
        "portable_refresh_runtime_library".to_owned(),
        measure_samples(
            |_| {
                let (_, ms) = time_ms(|| {
                    let library = flux_library::Library::new();
                    let report = refresh_library_from_portable_store(&library, &opened);
                    assert_eq!(report.library.len(), shape.tracks);
                });
                ms
            },
            repeats,
        ),
    );
    // Refresh every recorded size/mtime fingerprint. All files exist, but
    // the fixture's stored mtimes differ from the actual filesystem mtime,
    // so reconciliation must update every record (a common post-restore or
    // post-migration workload).
    operations.insert(
        "portable_reconcile_refresh_all_fingerprints".to_owned(),
        measure_samples(
            |_| {
                let (report, ms) =
                    time_ms(|| reconcile_portable_store(&mut opened).expect("reconcile refresh"));
                assert_eq!(report.outcomes.len(), shape.tracks);
                let changed = report
                    .outcomes
                    .iter()
                    .filter(|(_, outcome)| {
                        matches!(
                            outcome,
                            flux_library::ReconcileOutcome::Changed { .. }
                                | flux_library::ReconcileOutcome::FingerprintEstablished
                        )
                    })
                    .count();
                assert!(changed > 0);
                ms
            },
            1,
        ),
    );
    operations.insert(
        "portable_reconcile_all_current".to_owned(),
        measure_samples(
            |_| {
                let (_, ms) = time_ms(|| {
                    let report = reconcile_portable_store(&mut opened).expect("reconcile current");
                    assert_eq!(report.outcomes.len(), shape.tracks);
                });
                ms
            },
            repeats,
        ),
    );
    // Relocate a deterministic subset of files so their original paths are
    // missing and the walk has unowned candidates with matching fingerprints.
    let relocated_count = (shape.tracks / 10).clamp(1, 1_000);
    fs::create_dir_all(root.join("relocated")).expect("relocated dir");
    for track in 1..=relocated_count as u64 {
        let from = root.join(format!("audio/track_{track:06}.wav"));
        let to = root.join(format!("relocated/moved_{track:06}.wav"));
        fs::rename(from, to).expect("relocate fixture file");
    }
    operations.insert(
        "portable_reconcile_missing_candidate_walk".to_owned(),
        measure_samples(
            |_| {
                let (report, ms) = time_ms(|| {
                    reconcile_portable_store(&mut opened).expect("reconcile missing candidates")
                });
                assert_eq!(report.relink_candidates.len(), relocated_count);
                ms
            },
            1,
        ),
    );
    (operations, fixture_generation_ms, shape.tracks)
}

fn environment(workdir: &Path) -> Environment {
    Environment {
        os: std::env::consts::OS.to_owned(),
        arch: std::env::consts::ARCH.to_owned(),
        logical_cpus: std::thread::available_parallelism().map_or(1, |n| n.get()),
        rustc: option_env!("RUSTC_VERSION")
            .unwrap_or("rustc 1.99.1 (captured at build)")
            .to_owned(),
        profile: if cfg!(debug_assertions) {
            "debug".to_owned()
        } else {
            "release".to_owned()
        },
        workdir: workdir.display().to_string(),
    }
}

fn print_report(report: &BenchmarkReport) {
    println!(
        "\n=== {} tracks / {} artists / {} albums / {} playlists ({}) ===",
        report.tracks, report.artists, report.albums, report.playlists, report.environment.profile
    );
    println!(
        "fixture generation: {:.1} ms | peak RSS: {:?} KiB | RSS after: {:?} KiB",
        report.fixture_generation_ms, report.peak_rss_kib, report.rss_after_kib
    );
    for (name, stats) in &report.operations {
        println!(
            "{name:52} n={:<2} min={:9.2} med={:9.2} p95={:9.2} max={:9.2} ms",
            stats.n, stats.min_ms, stats.median_ms, stats.p95_ms, stats.max_ms
        );
    }
}

fn main() {
    let args = parse_args();
    let base = args.workdir.unwrap_or_else(|| {
        std::env::temp_dir().join(format!("flux-m39-bench-{}", std::process::id()))
    });
    fs::create_dir_all(&base).expect("workdir");
    let mut reports = Vec::new();
    for tracks in &args.tracks {
        let shape = shape(*tracks);
        let case_root = base.join(format!("canonical-{tracks}"));
        let report = run_canonical(
            &case_root,
            &shape,
            args.repeats,
            args.portable,
            args.background,
        );
        print_report(&report);
        reports.push(report);
        if !args.keep {
            let _ = fs::remove_dir_all(&case_root);
            let _ = fs::remove_dir_all(base.join("incoming"));
            let _ = fs::remove_dir_all(base.join("portable"));
        }
    }
    if let Some(path) = args.json_out {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let bytes = serde_json::to_vec_pretty(&reports).expect("serialize report");
        let mut file = fs::File::create(&path).expect("create json output");
        file.write_all(&bytes).expect("write json output");
        println!("\nwrote {}", path.display());
    }
    if !args.keep {
        let _ = fs::remove_dir_all(&base);
    }
}
