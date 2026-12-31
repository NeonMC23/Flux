//! Audio decoding: turns local audio files into interleaved `f32`
//! samples for the playback engine.
//!
//! Supported containers/codecs — exactly these, nothing more:
//!
//! | Extension(s) | Container | Codec | Decoder crate | License |
//! |---|---|---|---|---|
//! | `.wav` | WAV | PCM int/float | `hound` | Apache-2.0 |
//! | `.flac` | FLAC | FLAC | `claxon` | Apache-2.0 |
//! | `.mp3` | MPEG audio stream (ID3 tolerated) | MP3 (Layer III) | `rmp3` (minimp3) | CC0-1.0 |
//! | `.aac` | ADTS stream | AAC | `rusty_aac` | Apache-2.0 |
//! | `.ogg`, `.oga` | Ogg | Vorbis *or* Opus | `lewton` / `opus-pure` (+ `ogg`) | MIT/Apache-2.0, BSD-3-Clause |
//! | `.opus` | Ogg | Opus *or* Vorbis | `opus-pure` / `lewton` (+ `ogg`) | BSD-3-Clause, MIT/Apache-2.0 |
//! | `.m4a`, `.m4b`, `.mp4` | MP4 | AAC audio track | `mp4` + `rusty_aac` | MIT, Apache-2.0 |
//!
//! Everything else returns [`DecodeError::UnsupportedFormat`] with a
//! reason — including formats the library scanner happily *indexes*
//! (AIFF, APE, …). Indexed is not the same as playable, and this module
//! never pretends otherwise.
//!
//! Dispatch is by file extension (case-insensitive) to pick a
//! *container*, but every backend then validates the actual bytes:
//! MP3 must contain MPEG Layer III frames, `.aac` must contain ADTS
//! frames, Ogg files are routed by their first packet (`\x01vorbis`
//! vs `OpusHead`) regardless of which Ogg extension they carry, and
//! M4A/MP4 files must contain an AAC audio track. Bytes that disagree
//! with the extension yield [`DecodeError::Malformed`] (broken file)
//! or [`DecodeError::UnsupportedFormat`] (recognised container,
//! codec Flux cannot decode — for example ALAC inside `.m4a`, an MP4
//! with no AAC audio track, Speex inside Ogg, or raw AAC without ADTS
//! headers).
//!
//! Decoders are pull-based chunks of interleaved `f32` in the file's
//! own sample rate and channel layout; rate/channel conversion to the
//! output device's format happens in the engine, not here. All
//! backends stream from the file incrementally; none of them slurps a
//! whole (compressed) file into memory, and none of them requires an
//! audio device.
//!
//! Deliberate limits, reported rather than papered over: no
//! multichannel (surround-mapping) Opus; stream parameters must not
//! change mid-file; only the first Ogg logical stream and the first
//! AAC track of an MP4 are decoded. Duration is scanned from MP3 and
//! ADTS frames, MP4 track/edit metadata, and Ogg final granules.
//! Sample-accurate edge trimming requires container metadata: LAME/Info
//! delay+padding for MP3, a single gapless edit list for AAC in MP4, and
//! the final granule for Vorbis/Opus. ADTS itself has no standardized
//! encoder-delay/end-padding metadata, so its edges are not trimmed and
//! must not be described as sample-accurate gapless.

use std::collections::VecDeque;
use std::fmt;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// File extensions [`open_decoder`] dispatches on (compared ASCII
/// case-insensitively). Membership only means "Flux will *try* this
/// file"; the contents still have to parse.
pub const PLAYABLE_EXTENSIONS: &[&str] = &[
    "wav", "flac", "mp3", "aac", "ogg", "oga", "opus", "m4a", "m4b", "mp4",
];

/// Whether `path`'s extension is one [`open_decoder`] can handle. This
/// says nothing about whether the file's contents are valid.
#[must_use]
pub fn is_playable(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            PLAYABLE_EXTENSIONS
                .iter()
                .any(|k| k.eq_ignore_ascii_case(ext))
        })
}

/// Static facts about an opened audio stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamInfo {
    /// Samples per second per channel, as stored in the file.
    pub sample_rate: u32,
    /// Number of interleaved channels.
    pub channels: u16,
    /// Total duration when the container states it up front.
    pub duration: Option<Duration>,
}

/// Errors produced while opening or decoding an audio file.
#[derive(Debug)]
pub enum DecodeError {
    /// The file could not be read (missing, permissions, …).
    Io(std::io::Error),
    /// The file is not something Flux can decode: either an extension
    /// with no backend (the file is never opened) or a recognised
    /// container carrying a codec Flux does not decode.
    UnsupportedFormat {
        /// The path that was rejected.
        path: PathBuf,
        /// What is unsupported about it.
        reason: String,
    },
    /// The file claims to be a supported format but does not parse.
    Malformed {
        /// The path that failed to parse.
        path: PathBuf,
        /// The parser's explanation.
        reason: String,
    },
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "could not read audio file: {err}"),
            Self::UnsupportedFormat { path, reason } => {
                write!(f, "unsupported audio format: {} ({reason})", path.display())
            }
            Self::Malformed { path, reason } => {
                write!(f, "malformed audio file {}: {reason}", path.display())
            }
        }
    }
}

impl std::error::Error for DecodeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::UnsupportedFormat { .. } | Self::Malformed { .. } => None,
        }
    }
}

impl From<std::io::Error> for DecodeError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

fn malformed(path: &Path, reason: String) -> DecodeError {
    DecodeError::Malformed {
        path: path.to_path_buf(),
        reason,
    }
}

fn unsupported(path: &Path, reason: String) -> DecodeError {
    DecodeError::UnsupportedFormat {
        path: path.to_path_buf(),
        reason,
    }
}

/// Runs a third-party codec call, converting a panic inside it into a
/// typed [`DecodeError::Malformed`] instead of letting it kill the
/// engine's worker thread. The decoders process untrusted input, and
/// indexing bugs in codec code must degrade to "this file is broken",
/// never to a hung player. After such an error the engine drops the
/// decoder, so possibly-inconsistent codec state is never reused.
fn catch_codec_panics<T>(
    path: &Path,
    what: &str,
    f: impl FnOnce() -> Result<T, DecodeError>,
) -> Result<T, DecodeError> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(result) => result,
        Err(_) => Err(malformed(
            path,
            format!("{what} decoder crashed on this bitstream (contained)"),
        )),
    }
}

/// Sanity limits applied to stream parameters reported by codecs. The
/// engine's converter indexes by channel count and divides by sample
/// rate, so absurd header values must be rejected at this boundary.
fn check_params(
    path: &Path,
    format: &str,
    sample_rate: u32,
    channels: u16,
) -> Result<(), DecodeError> {
    if !(1_000..=768_000).contains(&sample_rate) || !(1..=8).contains(&channels) {
        return Err(malformed(
            path,
            format!(
                "implausible {format} stream parameters ({sample_rate} Hz, {channels} channel(s))"
            ),
        ));
    }
    Ok(())
}

fn duration_from_frames(frames: u64, sample_rate: u32) -> Option<Duration> {
    (frames > 0 && sample_rate > 0)
        .then(|| Duration::from_secs_f64(frames as f64 / f64::from(sample_rate)))
}

/// Rescales an integer frame/time quantity without going through `f32`.
fn rescale_frames(value: u64, numerator: u32, denominator: u32) -> u64 {
    if denominator == 0 {
        return 0;
    }
    let scaled = (u128::from(value) * u128::from(numerator) + u128::from(denominator) / 2)
        / u128::from(denominator);
    scaled.min(u128::from(u64::MAX)) as u64
}

fn read_file_at(file: &mut File, position: u64, buffer: &mut [u8]) -> Option<()> {
    let end = position.checked_add(buffer.len() as u64)?;
    if end > file.metadata().ok()?.len() {
        return None;
    }
    file.seek(SeekFrom::Start(position)).ok()?;
    file.read_exact(buffer).ok()?;
    Some(())
}

/// Returns the byte offset immediately after a leading ID3v2 tag.
fn skip_id3v2(file: &mut File, file_len: u64) -> Option<u64> {
    if file_len < 10 {
        return Some(0);
    }
    let mut header = [0u8; 10];
    read_file_at(file, 0, &mut header)?;
    if &header[..3] != b"ID3" {
        return Some(0);
    }
    if header[3] == 0xFF || header[4] == 0xFF || header[6..10].iter().any(|b| b & 0x80 != 0) {
        return Some(0);
    }
    let size = (u64::from(header[6]) << 21)
        | (u64::from(header[7]) << 14)
        | (u64::from(header[8]) << 7)
        | u64::from(header[9]);
    let footer = if header[5] & 0x10 != 0 { 10 } else { 0 };
    let end = 10u64.checked_add(size)?.checked_add(footer)?;
    (end <= file_len).then_some(end)
}

#[derive(Debug, Clone, Copy)]
struct Mp3Timing {
    duration: Option<Duration>,
    skip_frames: u64,
    total_frames: Option<u64>,
}

struct Mp3FrameHeader {
    frame_len: usize,
    sample_rate: u32,
    samples_per_frame: u64,
    xing_offset: usize,
}

fn parse_mp3_frame_header(header: &[u8; 4]) -> Option<Mp3FrameHeader> {
    if header[0] != 0xFF || header[1] & 0xE0 != 0xE0 {
        return None;
    }
    let version = (header[1] >> 3) & 0x03;
    let layer = (header[1] >> 1) & 0x03;
    if version == 1 || layer != 1 {
        return None;
    }
    let mpeg1 = version == 3;
    let bitrate_index = usize::from(header[2] >> 4);
    let rate_index = usize::from((header[2] >> 2) & 0x03);
    if bitrate_index == 0 || bitrate_index == 15 || rate_index == 3 {
        return None;
    }
    let bitrates_mpeg1: [u32; 16] = [
        0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 0,
    ];
    let bitrates_mpeg2: [u32; 16] = [
        0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160, 0,
    ];
    let sample_rates_mpeg1: [u32; 3] = [44_100, 48_000, 32_000];
    let sample_rates_mpeg2: [u32; 3] = [22_050, 24_000, 16_000];
    let sample_rates_mpeg25: [u32; 3] = [11_025, 12_000, 8_000];
    let bitrate = if mpeg1 {
        bitrates_mpeg1[bitrate_index]
    } else {
        bitrates_mpeg2[bitrate_index]
    };
    let sample_rate = match version {
        3 => sample_rates_mpeg1[rate_index],
        2 => sample_rates_mpeg2[rate_index],
        0 => sample_rates_mpeg25[rate_index],
        _ => return None,
    };
    let padding = usize::from((header[2] >> 1) & 0x01);
    let coefficient = if mpeg1 { 144u32 } else { 72u32 };
    let frame_len = (usize::try_from(coefficient * bitrate * 1_000 / sample_rate).ok()?)
        .checked_add(padding)?;
    if frame_len < 4 {
        return None;
    }
    let mono = header[3] >> 6 == 3;
    let side_info = if mpeg1 {
        if mono { 17 } else { 32 }
    } else if mono {
        9
    } else {
        17
    };
    Some(Mp3FrameHeader {
        frame_len,
        sample_rate,
        samples_per_frame: if mpeg1 { 1_152 } else { 576 },
        xing_offset: 4 + side_info,
    })
}

fn scan_mp3_timing(path: &Path) -> Option<Mp3Timing> {
    let mut file = File::open(path).ok()?;
    let file_len = file.metadata().ok()?.len();
    let mut position = skip_id3v2(&mut file, file_len)?;
    let mut first: Option<(Mp3FrameHeader, u64)> = None;
    let mut frame_count = 0u64;
    while position.checked_add(4)? <= file_len {
        let mut header = [0u8; 4];
        read_file_at(&mut file, position, &mut header)?;
        if &header[..3] == b"TAG" || &header[..3] == b"ID3" {
            break;
        }
        let Some(parsed) = parse_mp3_frame_header(&header) else {
            if first.is_some() {
                break;
            }
            position += 1;
            continue;
        };
        let Some(next) = position.checked_add(parsed.frame_len as u64) else {
            break;
        };
        if next > file_len {
            break;
        }
        if first.is_none() {
            first = Some((parsed, position));
        }
        frame_count = frame_count.saturating_add(1);
        position = next;
    }
    let (header, first_position) = first?;
    if frame_count == 0 {
        return None;
    }
    let read_len = header.frame_len.min(256);
    let mut first_frame = vec![0u8; read_len];
    read_file_at(&mut file, first_position, &mut first_frame)?;
    let xing_present = first_frame.len() >= header.xing_offset + 4
        && matches!(
            &first_frame[header.xing_offset..header.xing_offset + 4],
            b"Xing" | b"Info"
        );
    let xing_frames = if xing_present && first_frame.len() >= header.xing_offset + 12 {
        let flags = u32::from_be_bytes(
            first_frame[header.xing_offset + 4..header.xing_offset + 8]
                .try_into()
                .ok()?,
        );
        (flags & 0x01 != 0).then(|| {
            u64::from(u32::from_be_bytes(
                first_frame[header.xing_offset + 8..header.xing_offset + 12]
                    .try_into()
                    .expect("four bytes"),
            ))
        })
    } else {
        None
    };
    // A Xing/Info frame is a metadata carrier, not audio. minimp3 emits
    // its silent payload, so it must be skipped before delay trimming.
    let header_frame_skip = if xing_present {
        header.samples_per_frame
    } else {
        0
    };
    let physical_audio_frames = frame_count.saturating_sub(u64::from(xing_present));
    let audio_frames = xing_frames
        .filter(|frames| *frames > 0 && *frames <= physical_audio_frames)
        .unwrap_or(physical_audio_frames);
    let raw_frames = audio_frames.checked_mul(header.samples_per_frame)?;
    let mut skip_frames = header_frame_skip;
    let mut total_frames = None;
    if xing_present {
        let lame_start = header.xing_offset + 120;
        if first_frame.len() >= lame_start + 24
            && matches!(
                &first_frame[lame_start..lame_start + 4],
                b"LAME" | b"Lavc" | b"Lavf" | b"GOGO"
            )
        {
            let delay = (u64::from(first_frame[lame_start + 21]) << 4)
                | u64::from(first_frame[lame_start + 22] >> 4);
            let padding = (u64::from(first_frame[lame_start + 22] & 0x0F) << 8)
                | u64::from(first_frame[lame_start + 23]);
            let trimmed = delay.saturating_add(padding);
            if trimmed > 0 && trimmed < raw_frames {
                // minimp3/MPEG Layer III has a 529-sample decoder delay in
                // addition to the encoder delay recorded by LAME. Keeping
                // a fixed presentation length while advancing the start by
                // both delays leaves the correct tail trim.
                skip_frames = skip_frames.saturating_add(delay).saturating_add(529);
                total_frames = Some(raw_frames - trimmed);
            }
        }
    }
    Some(Mp3Timing {
        duration: duration_from_frames(total_frames.unwrap_or(raw_frames), header.sample_rate),
        skip_frames,
        total_frames,
    })
}

fn parse_adts_frame_header(header: &[u8; 7]) -> Option<(usize, u32, u64)> {
    if header[0] != 0xFF || header[1] & 0xF0 != 0xF0 || header[1] & 0x06 != 0 {
        return None;
    }
    let rate_index = usize::from((header[2] >> 2) & 0x0F);
    const RATES: [u32; 13] = [
        96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025,
        8_000, 7_350,
    ];
    let sample_rate = *RATES.get(rate_index)?;
    let header_len = if header[1] & 1 != 0 { 7 } else { 9 };
    let frame_len = (usize::from(header[3] & 0x03) << 11)
        | (usize::from(header[4]) << 3)
        | usize::from(header[5] >> 5);
    if frame_len < header_len {
        return None;
    }
    let raw_blocks = u64::from(header[6] & 0x03) + 1;
    Some((frame_len, sample_rate, raw_blocks * 1_024))
}

fn scan_adts_duration(path: &Path) -> Option<Duration> {
    let mut file = File::open(path).ok()?;
    let file_len = file.metadata().ok()?.len();
    let mut position = skip_id3v2(&mut file, file_len)?;
    let mut sample_rate = None;
    let mut frames = 0u64;
    let mut total_raw_blocks = 0u64;
    while position.checked_add(7)? <= file_len {
        let mut header = [0u8; 7];
        read_file_at(&mut file, position, &mut header)?;
        let Some((frame_len, rate, raw_blocks)) = parse_adts_frame_header(&header) else {
            if frames == 0 {
                if &header[..3] == b"TAG" {
                    break;
                }
                position += 1;
                continue;
            }
            break;
        };
        let Some(next) = position.checked_add(frame_len as u64) else {
            break;
        };
        if next > file_len {
            break;
        }
        sample_rate.get_or_insert(rate);
        frames = frames.saturating_add(1);
        total_raw_blocks = total_raw_blocks.saturating_add(raw_blocks);
        position = next;
    }
    duration_from_frames(total_raw_blocks, sample_rate?)
}

fn ogg_last_granule(path: &Path, serial: u32) -> Option<u64> {
    let mut file = File::open(path).ok()?;
    let file_len = file.metadata().ok()?.len();
    let mut position = 0u64;
    let mut last = None;
    while position.checked_add(27)? <= file_len {
        let mut header = [0u8; 27];
        read_file_at(&mut file, position, &mut header)?;
        if &header[..4] != b"OggS" || header[4] != 0 {
            break;
        }
        let granule = i64::from_le_bytes(header[6..14].try_into().ok()?);
        let page_serial = u32::from_le_bytes(header[14..18].try_into().ok()?);
        let segments = usize::from(header[26]);
        let mut table = [0u8; 255];
        let table_end = position.checked_add(27 + segments as u64)?;
        if table_end > file_len {
            break;
        }
        read_file_at(&mut file, position + 27, &mut table[..segments])?;
        let body_len: u64 = table[..segments].iter().map(|n| u64::from(*n)).sum();
        let Some(next) = table_end.checked_add(body_len) else {
            break;
        };
        if next > file_len {
            break;
        }
        if page_serial == serial && granule >= 0 {
            last = Some(granule as u64);
        }
        position = next;
    }
    last
}

/// A pull-based decoder producing interleaved `f32` samples in the
/// file's native sample rate and channel layout.
///
/// Implementations perform file I/O and CPU work in
/// [`next_chunk`](Decoder::next_chunk); they belong on a worker thread,
/// never in an audio callback or on a UI thread.
pub trait Decoder: Send {
    /// Facts about the stream, known once the decoder is open.
    fn info(&self) -> &StreamInfo;

    /// Decodes up to `max_frames` frames (one frame = one sample per
    /// channel). Returns fewer at end-of-stream; an **empty** vector
    /// means permanent end-of-stream, after which callers must not call
    /// again.
    ///
    /// # Errors
    ///
    /// [`DecodeError::Io`] for read failures and
    /// [`DecodeError::Malformed`] for parse failures discovered mid-stream.
    fn next_chunk(&mut self, max_frames: usize) -> Result<Vec<f32>, DecodeError>;
}

/// Opens the decoder for `path`, chosen by file extension
/// (case-insensitive) with the contents validated by each backend —
/// see the module documentation for the exact support matrix.
///
/// # Errors
///
/// [`DecodeError::UnsupportedFormat`] for extensions with no backend
/// (the file is not opened) and for recognised containers whose codec
/// Flux cannot decode; [`DecodeError::Io`] if the file cannot be read;
/// [`DecodeError::Malformed`] if it does not parse as its extension
/// claims.
pub fn open_decoder(path: &Path) -> Result<Box<dyn Decoder>, DecodeError> {
    let extension = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match extension.as_str() {
        "wav" => Ok(Box::new(catch_codec_panics(path, "WAV", || {
            WavDecoder::open(path)
        })?)),
        "flac" => Ok(Box::new(catch_codec_panics(path, "FLAC", || {
            FlacDecoder::open(path)
        })?)),
        "mp3" => Ok(Box::new(Mp3Decoder::open(path)?)),
        "aac" => Ok(Box::new(AdtsAacDecoder::open(path)?)),
        "ogg" | "oga" | "opus" => open_ogg(path),
        "m4a" | "m4b" | "mp4" => Ok(Box::new(Mp4AacDecoder::open(path)?)),
        "" => Err(unsupported(path, "file has no extension".to_string())),
        other => Err(unsupported(
            path,
            format!("no decoder for '.{other}' files"),
        )),
    }
}

// ---------------------------------------------------------------- WAV ---

struct WavDecoder {
    reader: hound::WavReader<std::io::BufReader<std::fs::File>>,
    info: StreamInfo,
    format: hound::SampleFormat,
    /// Normalization factor for integer samples: `1 / 2^(bits-1)`.
    /// (hound yields integers in their native bit-depth range.)
    int_scale: f32,
    path: PathBuf,
}

impl WavDecoder {
    fn open(path: &Path) -> Result<Self, DecodeError> {
        let reader = hound::WavReader::open(path).map_err(|e| map_hound_error(e, path))?;
        let spec = reader.spec();
        check_params(path, "WAV", spec.sample_rate, spec.channels)?;
        let supported = match spec.sample_format {
            hound::SampleFormat::Int => matches!(spec.bits_per_sample, 8 | 16 | 24 | 32),
            hound::SampleFormat::Float => spec.bits_per_sample == 32,
        };
        if !supported {
            return Err(malformed(
                path,
                format!(
                    "unsupported WAV sample format ({:?}, {}-bit)",
                    spec.sample_format, spec.bits_per_sample
                ),
            ));
        }
        let frames = u64::from(reader.duration());
        let info = StreamInfo {
            sample_rate: spec.sample_rate,
            channels: spec.channels,
            duration: (frames > 0)
                .then(|| Duration::from_secs_f64(frames as f64 / f64::from(spec.sample_rate))),
        };
        let int_scale = match spec.sample_format {
            hound::SampleFormat::Int if spec.bits_per_sample > 0 => {
                1.0 / (1u64 << (spec.bits_per_sample - 1)) as f32
            }
            _ => 1.0,
        };
        Ok(Self {
            reader,
            info,
            format: spec.sample_format,
            int_scale,
            path: path.to_path_buf(),
        })
    }
}

impl Decoder for WavDecoder {
    fn info(&self) -> &StreamInfo {
        &self.info
    }

    fn next_chunk(&mut self, max_frames: usize) -> Result<Vec<f32>, DecodeError> {
        let want = max_frames * usize::from(self.info.channels);
        let mut out = Vec::with_capacity(want);
        match self.format {
            hound::SampleFormat::Float => {
                for sample in self.reader.samples::<f32>().take(want) {
                    out.push(sample.map_err(|e| map_hound_error(e, &self.path))?);
                }
            }
            hound::SampleFormat::Int => {
                for sample in self.reader.samples::<i32>().take(want) {
                    let value = sample.map_err(|e| map_hound_error(e, &self.path))?;
                    out.push(value as f32 * self.int_scale);
                }
            }
        }
        Ok(out)
    }
}

fn map_hound_error(err: hound::Error, path: &Path) -> DecodeError {
    match err {
        hound::Error::IoError(io) => DecodeError::Io(io),
        other => DecodeError::Malformed {
            path: path.to_path_buf(),
            reason: other.to_string(),
        },
    }
}

// --------------------------------------------------------------- FLAC ---

struct FlacDecoder {
    reader: claxon::FlacReader<std::fs::File>,
    info: StreamInfo,
    /// Normalization factor: `1 / 2^(bits_per_sample-1)`.
    scale: f32,
    /// Interleaved samples decoded but not yet handed out.
    pending: VecDeque<f32>,
    /// Reusable claxon decode buffer (its API takes ownership per block).
    scratch: Vec<i32>,
    eof: bool,
    path: PathBuf,
}

impl FlacDecoder {
    fn open(path: &Path) -> Result<Self, DecodeError> {
        let reader = claxon::FlacReader::open(path).map_err(|e| map_claxon_error(e, path))?;
        let stream = reader.streaminfo();
        let channels = u16::try_from(stream.channels).map_err(|_| DecodeError::Malformed {
            path: path.to_path_buf(),
            reason: format!("implausible FLAC channel count {}", stream.channels),
        })?;
        check_params(path, "FLAC", stream.sample_rate, channels)?;
        if !(4..=32).contains(&stream.bits_per_sample) {
            return Err(malformed(
                path,
                format!(
                    "unsupported FLAC bit depth {} (expected 4 to 32 bits)",
                    stream.bits_per_sample
                ),
            ));
        }
        let info = StreamInfo {
            sample_rate: stream.sample_rate,
            channels,
            duration: stream
                .samples
                .filter(|s| *s > 0)
                .map(|s| Duration::from_secs_f64(s as f64 / f64::from(stream.sample_rate))),
        };
        Ok(Self {
            reader,
            info,
            scale: 1.0 / (1u64 << (stream.bits_per_sample - 1)) as f32,
            pending: VecDeque::new(),
            scratch: Vec::new(),
            eof: false,
            path: path.to_path_buf(),
        })
    }

    /// Decodes one FLAC block into `pending`. Returns false at EOF.
    fn decode_block(&mut self) -> Result<bool, DecodeError> {
        let mut blocks = self.reader.blocks();
        let block = blocks
            .read_next_or_eof(std::mem::take(&mut self.scratch))
            .map_err(|e| map_claxon_error(e, &self.path))?;
        let Some(block) = block else { return Ok(false) };
        let frames = block.duration() as usize;
        let channels = block.channels() as usize;
        // Interleave deinterleaved channel buffers.
        for frame in 0..frames {
            for ch in 0..channels {
                let sample = block.channel(ch as u32)[frame];
                self.pending.push_back(sample as f32 * self.scale);
            }
        }
        self.scratch = block.into_buffer();
        Ok(true)
    }
}

impl Decoder for FlacDecoder {
    fn info(&self) -> &StreamInfo {
        &self.info
    }

    fn next_chunk(&mut self, max_frames: usize) -> Result<Vec<f32>, DecodeError> {
        let want = max_frames * usize::from(self.info.channels);
        while self.pending.len() < want && !self.eof {
            if !self.decode_block()? {
                self.eof = true;
            }
        }
        let take = want.min(self.pending.len());
        Ok(self.pending.drain(..take).collect())
    }
}

fn map_claxon_error(err: claxon::Error, path: &Path) -> DecodeError {
    match err {
        claxon::Error::IoError(io) => DecodeError::Io(io),
        other => DecodeError::Malformed {
            path: path.to_path_buf(),
            reason: other.to_string(),
        },
    }
}

// ---------------------------------------------------------------- MP3 ---

/// Bytes read from the file per refill for the byte-stream backends.
const READ_CHUNK_BYTES: usize = 32 * 1024;

/// Do not present minimp3 with fewer bytes than this while more input
/// may exist. minimp3 only preserves its decoder state across a call
/// when the buffer holds a whole frame plus the following frame's
/// 4-byte header; the largest standard Layer III frame is 1,441 bytes
/// and minimp3 caps free-format frames at 2,304 bytes, so 8 KiB
/// leaves generous margin. See `Mp3Decoder::step`.
const MP3_DECODE_WATERMARK: usize = 8 * 1024;

/// When minimp3 can confirm no frame in the window it reports the
/// whole window as skippable, but the tail may still hold an
/// incomplete frame, or a complete frame whose confirming next
/// header has not been read yet. Keep this many tail bytes (more
/// than the largest possible frame plus a header) and drop only the
/// scanned prefix. See `Mp3Decoder::step`.
const MP3_TAIL_KEEP_BYTES: usize = 4 * 1024;

/// MP3 (MPEG Layer III) over the minimp3 decoder. minimp3 is fed a
/// sliding window of compressed bytes. Its state (bit reservoir,
/// MDCT overlap, QMF) lives in the decoder struct, but only survives
/// calls made under the presentation rules documented on
/// `Mp3Decoder::step` — present it with an unaligned or truncated
/// tail and it silently resets that state and reports the tail as
/// skippable, destroying the frame at the window boundary.
///
/// The C entry points are called through `rmp3::ffi` directly instead
/// of rmp3's high-level `RawDecoder`: rmp3 0.3.1's convenience layer
/// builds slices with `get_unchecked` from partially initialised
/// frame info, which is undefined behaviour on corrupt streams (it
/// aborts debug builds and can read out of bounds in release builds)
/// — see the `hostile_inputs_terminate_cleanly_in_every_backend` test
/// and its mutated MP3 fixture. The small wrapper below keeps every
/// offset in checked Rust arithmetic and never trusts C results
/// beyond the buffer bounds handed in.
struct Minimp3 {
    state: Box<rmp3::ffi::mp3dec_t>,
}

/// What one `mp3dec_decode_frame` call reports, already clamped to
/// the buffer that was handed in.
struct Mp3Frame {
    /// PCM samples per channel written to the output buffer (0 = no
    /// complete Layer III frame was decoded).
    samples_per_channel: usize,
    /// `info.frame_bytes`, clamped: for a decoded or stepped-over
    /// frame, the exact advance past leading junk/tags plus the
    /// frame. With zero samples and `consumed` covering the whole
    /// buffer handed in, it instead means "no frame could be
    /// confirmed in these bytes" — which says nothing about an
    /// incomplete frame at the tail; see `Mp3Decoder::step`.
    consumed: usize,
    channels: u16,
    sample_rate: u32,
}

impl Minimp3 {
    fn new() -> Self {
        // SAFETY: `mp3dec_t` is a plain-old-data C struct (float and
        // integer arrays), so all-zero is a valid bit pattern;
        // `mp3dec_init` then establishes the decoder invariants.
        let mut state: Box<rmp3::ffi::mp3dec_t> = Box::new(unsafe { std::mem::zeroed() });
        // SAFETY: `state` is writable owned storage of the right
        // type, as `mp3dec_init` requires.
        unsafe { rmp3::ffi::mp3dec_init(&mut *state) };
        Self { state }
    }

    fn decode_frame(
        &mut self,
        src: &[u8],
        pcm: &mut [f32; rmp3::MAX_SAMPLES_PER_FRAME],
    ) -> Mp3Frame {
        // SAFETY: `mp3dec_frame_info_t` is six C ints; all-zero is a
        // valid value. Pre-zeroing matters because minimp3 leaves
        // some fields unset on its no-frame paths.
        let mut info: rmp3::ffi::mp3dec_frame_info_t = unsafe { std::mem::zeroed() };
        let len = src.len().min(i32::MAX as usize);
        // SAFETY: `src` and `pcm` are valid for `len` and
        // `MAX_SAMPLES_PER_FRAME` elements for the duration of the
        // call; minimp3 contractually reads at most `len` input
        // bytes and writes at most `MAX_SAMPLES_PER_FRAME` samples;
        // `state` and `info` are exclusively borrowed here.
        let samples = unsafe {
            rmp3::ffi::mp3dec_decode_frame(
                &mut *self.state,
                src.as_ptr(),
                len as std::ffi::c_int,
                pcm.as_mut_ptr(),
                &mut info,
            )
        };
        // Clamp everything the C side reported, so our arithmetic
        // stays in bounds even if a bitstream confuses it.
        let channels = info.channels.clamp(0, 2) as u16;
        let mut samples_per_channel = samples.max(0) as usize;
        if channels == 0
            || samples_per_channel * usize::from(channels) > rmp3::MAX_SAMPLES_PER_FRAME
        {
            samples_per_channel = 0;
        }
        Mp3Frame {
            samples_per_channel,
            consumed: (info.frame_bytes.max(0) as usize).min(len),
            channels,
            sample_rate: info.hz.max(0) as u32,
        }
    }
}

struct Mp3Decoder {
    reader: BufReader<File>,
    decoder: Minimp3,
    /// Unconsumed compressed bytes; the front is the current position.
    window: Vec<u8>,
    /// minimp3 PCM output buffer (f32 with the `float` feature).
    scratch: Box<[f32; rmp3::MAX_SAMPLES_PER_FRAME]>,
    pending: VecDeque<f32>,
    file_eof: bool,
    done: bool,
    /// Learned from the first audio frame during `open`.
    info: StreamInfo,
    skip_frames: u64,
    remaining_frames: Option<u64>,
    path: PathBuf,
}

impl Mp3Decoder {
    fn open(path: &Path) -> Result<Self, DecodeError> {
        let file = File::open(path)?;
        let timing = scan_mp3_timing(path);
        let mut this = Self {
            reader: BufReader::new(file),
            decoder: Minimp3::new(),
            window: Vec::new(),
            scratch: Box::new([0.0; rmp3::MAX_SAMPLES_PER_FRAME]),
            pending: VecDeque::new(),
            file_eof: false,
            done: false,
            info: StreamInfo {
                sample_rate: 0,
                channels: 0,
                duration: timing.and_then(|timing| timing.duration),
            },
            skip_frames: timing.map_or(0, |timing| timing.skip_frames),
            remaining_frames: timing.and_then(|timing| timing.total_frames),
            path: path.to_path_buf(),
        };
        // Prime: decode until the first audio frame is buffered (this
        // also proves the file really is MP3 and fixes the stream
        // parameters). ID3 tags and junk between frames are skipped by
        // minimp3's frame scanner.
        while this.info.sample_rate == 0 {
            if !this.step()? {
                return Err(malformed(
                    path,
                    "no MPEG Layer III audio frames found".to_string(),
                ));
            }
        }
        Ok(this)
    }

    /// Refills `window` from the file. Returns false at end of file.
    fn fill_window(&mut self) -> Result<bool, DecodeError> {
        if self.file_eof {
            return Ok(false);
        }
        let mut buf = [0u8; READ_CHUNK_BYTES];
        let read = self.reader.read(&mut buf)?;
        if read == 0 {
            self.file_eof = true;
            return Ok(false);
        }
        self.window.extend_from_slice(&buf[..read]);
        Ok(true)
    }

    /// Decodes one frame into `pending`, skipping any non-audio
    /// regions on the way. Returns false once the stream is
    /// exhausted.
    ///
    /// The windowing rules below are dictated by minimp3's actual
    /// `mp3dec_decode_frame` contract (rmp3 0.3.1's bundled
    /// `minimp3.h`; also pinned by the
    /// `minimp3_ffi_contract_matches_window_assumptions` test):
    ///
    /// * Decoder state survives a call only when the buffer starts
    ///   exactly at a frame and also holds that whole frame plus the
    ///   next frame's 4-byte header (or exactly one frame). Anything
    ///   less takes minimp3's resynchronising path, which first wipes
    ///   all decoder state — after which a frame needing bit-reservoir
    ///   data yields no samples at all.
    /// * When no frame can be confirmed, minimp3 reports the *whole*
    ///   buffer as skippable: an incomplete tail is indistinguishable
    ///   from junk. So while more bytes may still arrive, a tail is
    ///   neither presented alone nor drained whole.
    ///
    /// Bytes are only ever drained by the exact amounts minimp3
    /// reports for decoded or stepped-over frames, which keeps the
    /// window front frame-aligned in steady state — the precondition
    /// for the state-preserving path above.
    fn step(&mut self) -> Result<bool, DecodeError> {
        if self.done {
            return Ok(false);
        }
        loop {
            // Top up before decoding so a frame at the front of the
            // window is always presented together with the header
            // that confirms it, unless the file is over.
            while self.window.len() < MP3_DECODE_WATERMARK && !self.file_eof {
                if !self.fill_window()? {
                    break;
                }
            }
            if self.window.is_empty() {
                self.done = true;
                return Ok(false);
            }
            let frame = self.decoder.decode_frame(&self.window, &mut self.scratch);
            if frame.samples_per_channel > 0 {
                if frame.consumed == 0 {
                    // Would re-decode the same bytes forever; treat
                    // as corruption instead of looping.
                    return Err(malformed(
                        &self.path,
                        "MP3 decoder made no progress on a frame".to_string(),
                    ));
                }
                if self.info.sample_rate == 0 {
                    check_params(&self.path, "MP3", frame.sample_rate, frame.channels)?;
                    self.info.sample_rate = frame.sample_rate;
                    self.info.channels = frame.channels;
                } else if frame.sample_rate != self.info.sample_rate
                    || frame.channels != self.info.channels
                {
                    return Err(malformed(
                        &self.path,
                        format!(
                            "MP3 stream parameters change mid-stream \
                             ({} Hz/{} ch after {} Hz/{} ch)",
                            frame.sample_rate,
                            frame.channels,
                            self.info.sample_rate,
                            self.info.channels
                        ),
                    ));
                }
                let channels = usize::from(frame.channels);
                let mut start_frame = 0usize;
                let mut frames = frame.samples_per_channel;
                let skip = self.skip_frames.min(frames as u64) as usize;
                start_frame += skip;
                frames -= skip;
                self.skip_frames -= skip as u64;
                if let Some(remaining) = self.remaining_frames.as_mut() {
                    let keep = (*remaining).min(frames as u64) as usize;
                    frames = keep;
                    *remaining -= keep as u64;
                    if *remaining == 0 {
                        self.done = true;
                    }
                }
                let begin = start_frame * channels;
                let end = begin + frames * channels;
                self.pending
                    .extend(self.scratch[begin..end].iter().copied());
                self.window.drain(..frame.consumed);
                return Ok(true);
            }
            if frame.consumed == 0 {
                // Defensive: every path traced in the vendored
                // minimp3 reports a positive advance, but if it ever
                // asks for more data by reporting none (its
                // free-format sizing probe is the plausible route),
                // refill instead of spinning — unless the stream is
                // over or this grows without bound.
                if self.file_eof {
                    self.window.clear();
                    self.done = true;
                    return Ok(false);
                }
                if self.window.len() > 1024 * 1024 {
                    return Err(malformed(
                        &self.path,
                        "over 1 MiB of data without a complete MP3 frame".to_string(),
                    ));
                }
                self.fill_window()?;
                continue;
            }
            if frame.consumed < self.window.len() {
                // A frame was located and stepped over but produced
                // no audio (corrupt payload, or a non-Layer-III
                // frame), possibly preceded by skipped junk/tags. The
                // advance is exact, so dropping precisely these bytes
                // cannot eat into a later frame.
                self.window.drain(..frame.consumed);
                continue;
            }
            // `consumed` covers the whole window: no frame could be
            // confirmed anywhere in it. At end of file whatever
            // remains is a truncated frame or trailing tags/junk, and
            // the stream simply ends. Mid-stream, the tail may hold
            // an incomplete frame (or one whose confirming header is
            // still unread), so drop only the prefix that provably
            // cannot start such a frame — a frame beginning there
            // would have to extend past the kept tail, beyond the
            // largest possible frame size — and read more.
            if self.file_eof {
                self.window.clear();
                self.done = true;
                return Ok(false);
            }
            let keep = MP3_TAIL_KEEP_BYTES.min(self.window.len());
            self.window.drain(..self.window.len() - keep);
            self.fill_window()?;
        }
    }
}

impl Decoder for Mp3Decoder {
    fn info(&self) -> &StreamInfo {
        &self.info
    }

    fn next_chunk(&mut self, max_frames: usize) -> Result<Vec<f32>, DecodeError> {
        let want = max_frames * usize::from(self.info.channels);
        while self.pending.len() < want && self.step()? {}
        let take = want.min(self.pending.len());
        Ok(self.pending.drain(..take).collect())
    }
}

// ----------------------------------------------------------- ADTS AAC ---

/// AAC in an ADTS stream (the usual form of a `.aac` file). Raw AAC
/// access units without ADTS headers have no self-describing framing
/// and are reported as malformed here; AAC in MP4 is handled by
/// [`Mp4AacDecoder`].
struct AdtsAacDecoder {
    reader: BufReader<File>,
    decoder: rusty_aac::AacDecoder,
    window: Vec<u8>,
    pending: VecDeque<f32>,
    file_eof: bool,
    done: bool,
    /// Bytes skipped while searching for the *first* ADTS frame
    /// (leading ID3 tags are fine; megabytes of junk are not).
    presync_skipped: usize,
    info: StreamInfo,
    path: PathBuf,
}

/// Maximum junk tolerated before the first ADTS frame (covers large
/// ID3 tags with embedded art while still rejecting non-AAC files).
const ADTS_PRESYNC_LIMIT: usize = 1024 * 1024;

impl AdtsAacDecoder {
    fn open(path: &Path) -> Result<Self, DecodeError> {
        let file = File::open(path)?;
        let mut this = Self {
            reader: BufReader::new(file),
            decoder: rusty_aac::AacDecoder::new(),
            window: Vec::new(),
            pending: VecDeque::new(),
            file_eof: false,
            done: false,
            presync_skipped: 0,
            info: StreamInfo {
                sample_rate: 0,
                channels: 0,
                // ADTS has no standardized encoder-delay/end-padding
                // metadata. This is the scanned frame duration, not a
                // promise of sample-accurate gapless edges.
                duration: scan_adts_duration(path),
            },
            path: path.to_path_buf(),
        };
        while this.info.sample_rate == 0 {
            if !this.step()? {
                return Err(malformed(
                    path,
                    "no ADTS frames found (raw AAC without ADTS headers is not supported)"
                        .to_string(),
                ));
            }
        }
        Ok(this)
    }

    fn fill_window(&mut self) -> Result<bool, DecodeError> {
        if self.file_eof {
            return Ok(false);
        }
        let mut buf = [0u8; READ_CHUNK_BYTES];
        let read = self.reader.read(&mut buf)?;
        if read == 0 {
            self.file_eof = true;
            return Ok(false);
        }
        self.window.extend_from_slice(&buf[..read]);
        Ok(true)
    }

    /// Decodes one ADTS frame into `pending`. Returns false once the
    /// stream is exhausted. Bytes that are not an ADTS header are
    /// skipped one at a time (resync), bounded before the first frame.
    fn step(&mut self) -> Result<bool, DecodeError> {
        if self.done {
            return Ok(false);
        }
        let path = self.path.clone();
        loop {
            while self.window.len() < 7 && !self.file_eof {
                self.fill_window()?;
            }
            if self.window.len() < 7 {
                self.done = true;
                return Ok(false);
            }
            let header = match rusty_aac::parse_adts(&self.window) {
                Ok(h) if h.frame_length >= h.header_len => h,
                Ok(_) | Err(_) => {
                    // Not a (plausible) header: slide by one byte.
                    self.window.drain(..1);
                    if self.info.sample_rate == 0 {
                        self.presync_skipped += 1;
                        if self.presync_skipped > ADTS_PRESYNC_LIMIT {
                            return Err(malformed(
                                &path,
                                "no ADTS frame sync found in the first 1 MiB".to_string(),
                            ));
                        }
                    }
                    continue;
                }
            };
            let frame_len = header.frame_length as usize;
            while self.window.len() < frame_len && !self.file_eof {
                self.fill_window()?;
            }
            if self.window.len() < frame_len {
                // Truncated final frame: what is already decoded
                // stands; the stream simply ends.
                self.done = true;
                return Ok(false);
            }
            let frame: Vec<u8> = self.window.drain(..frame_len).collect();
            let audio = catch_codec_panics(&path, "AAC", || {
                self.decoder
                    .decode(&frame, None)
                    .map_err(|e| malformed(&path, format!("AAC decode failed: {e}")))
            })?;
            if self.info.sample_rate == 0 {
                check_params(&path, "AAC", audio.sample_rate, audio.channels)?;
                self.info.sample_rate = audio.sample_rate;
                self.info.channels = audio.channels;
            } else if audio.sample_rate != self.info.sample_rate
                || audio.channels != self.info.channels
            {
                return Err(malformed(
                    &path,
                    format!(
                        "AAC stream parameters change mid-stream \
                         ({} Hz/{} ch after {} Hz/{} ch)",
                        audio.sample_rate,
                        audio.channels,
                        self.info.sample_rate,
                        self.info.channels
                    ),
                ));
            }
            self.pending.extend(audio.samples);
            return Ok(true);
        }
    }
}

impl Decoder for AdtsAacDecoder {
    fn info(&self) -> &StreamInfo {
        &self.info
    }

    fn next_chunk(&mut self, max_frames: usize) -> Result<Vec<f32>, DecodeError> {
        let want = max_frames * usize::from(self.info.channels);
        while self.pending.len() < want && self.step()? {}
        let take = want.min(self.pending.len());
        Ok(self.pending.drain(..take).collect())
    }
}

// ---------------------------------------------------------------- Ogg ---

type OggPacketReader = ogg::reading::PacketReader<BufReader<File>>;

fn map_ogg_error(err: ogg::OggReadError, path: &Path) -> DecodeError {
    match err {
        ogg::OggReadError::ReadError(io) => DecodeError::Io(io),
        other => malformed(path, format!("invalid Ogg stream: {other}")),
    }
}

/// Ogg dispatch: the container is chosen by extension, but the codec
/// is chosen by the first packet's magic, so an Opus stream named
/// `.ogg` (and a Vorbis stream named `.opus`) still plays.
fn open_ogg(path: &Path) -> Result<Box<dyn Decoder>, DecodeError> {
    let file = File::open(path)?;
    let mut reader = ogg::reading::PacketReader::new(BufReader::new(file));
    let first = match reader.read_packet() {
        Ok(Some(packet)) => packet,
        Ok(None) => {
            return Err(malformed(path, "empty Ogg stream (no packets)".to_string()));
        }
        Err(e) => return Err(map_ogg_error(e, path)),
    };
    if first.data.starts_with(b"\x01vorbis") {
        Ok(Box::new(VorbisDecoder::new(path, reader, first)?))
    } else if first.data.starts_with(b"OpusHead") {
        Ok(Box::new(OpusDecoder::new(path, reader, first)?))
    } else {
        Err(unsupported(
            path,
            "Ogg container holds a codec Flux cannot decode (only Vorbis and Opus are supported)"
                .to_string(),
        ))
    }
}

/// Reads packets of one chosen logical stream, skipping any others
/// (muxed Ogg files may interleave streams; only the first stream is
/// decoded). Returns `Ok(None)` at end of stream.
fn next_stream_packet(
    reader: &mut OggPacketReader,
    serial: u32,
    path: &Path,
) -> Result<Option<ogg::Packet>, DecodeError> {
    loop {
        match reader.read_packet() {
            Ok(Some(packet)) => {
                if packet.stream_serial() == serial {
                    return Ok(Some(packet));
                }
            }
            Ok(None) => return Ok(None),
            Err(e) => return Err(map_ogg_error(e, path)),
        }
    }
}

// ---------------------------------------------------------- Ogg Vorbis --

struct VorbisDecoder {
    reader: OggPacketReader,
    serial: u32,
    ident: lewton::header::IdentHeader,
    setup: lewton::header::SetupHeader,
    window_state: lewton::audio::PreviousWindowRight,
    /// PCM frames decoded before the final granule trim.
    decoded_frames: u64,
    pending: VecDeque<f32>,
    done: bool,
    info: StreamInfo,
    path: PathBuf,
}

impl VorbisDecoder {
    fn new(
        path: &Path,
        mut reader: OggPacketReader,
        first: ogg::Packet,
    ) -> Result<Self, DecodeError> {
        let serial = first.stream_serial();
        let ident = catch_codec_panics(path, "Vorbis", || {
            lewton::header::read_header_ident(&first.data)
                .map_err(|e| malformed(path, format!("invalid Vorbis identification header: {e}")))
        })?;
        let channels = u16::from(ident.audio_channels);
        check_params(path, "Vorbis", ident.audio_sample_rate, channels)?;
        let comment = next_stream_packet(&mut reader, serial, path)?.ok_or_else(|| {
            malformed(
                path,
                "truncated Vorbis headers (missing comment header)".to_string(),
            )
        })?;
        catch_codec_panics(path, "Vorbis", || {
            lewton::header::read_header_comment(&comment.data)
                .map(|_| ())
                .map_err(|e| malformed(path, format!("invalid Vorbis comment header: {e}")))
        })?;
        let setup_packet = next_stream_packet(&mut reader, serial, path)?.ok_or_else(|| {
            malformed(
                path,
                "truncated Vorbis headers (missing setup header)".to_string(),
            )
        })?;
        let setup = catch_codec_panics(path, "Vorbis", || {
            lewton::header::read_header_setup(
                &setup_packet.data,
                ident.audio_channels,
                (ident.blocksize_0, ident.blocksize_1),
            )
            .map_err(|e| malformed(path, format!("invalid Vorbis setup header: {e}")))
        })?;
        let duration = ogg_last_granule(path, serial)
            .and_then(|samples| duration_from_frames(samples, ident.audio_sample_rate));
        let info = StreamInfo {
            sample_rate: ident.audio_sample_rate,
            channels,
            duration,
        };
        Ok(Self {
            reader,
            serial,
            ident,
            setup,
            window_state: lewton::audio::PreviousWindowRight::new(),
            decoded_frames: 0,
            pending: VecDeque::new(),
            done: false,
            info,
            path: path.to_path_buf(),
        })
    }

    /// Decodes one Vorbis packet into `pending` (the first audio
    /// packet of a stream legitimately yields zero samples — it
    /// primes the overlap window). Returns false at end of stream.
    fn step(&mut self) -> Result<bool, DecodeError> {
        if self.done {
            return Ok(false);
        }
        let Some(packet) = next_stream_packet(&mut self.reader, self.serial, &self.path)? else {
            self.done = true;
            return Ok(false);
        };
        let path = self.path.clone();
        let mut channels_pcm = catch_codec_panics(&path, "Vorbis", || {
            lewton::audio::read_audio_packet_generic::<Vec<Vec<f32>>>(
                &self.ident,
                &self.setup,
                &packet.data,
                &mut self.window_state,
            )
            .map_err(|e| malformed(&path, format!("Vorbis decode failed: {e}")))
        })?;
        // The final packet may contain padding beyond the stream's final
        // granule position. The granule is the total PCM frame count for
        // the whole logical stream, including every earlier packet.
        if packet.last_in_stream() {
            let target = packet.absgp_page().saturating_sub(self.decoded_frames);
            let target = usize::try_from(target).unwrap_or(usize::MAX);
            for plane in &mut channels_pcm {
                plane.truncate(target);
            }
        }
        let frames = channels_pcm.first().map_or(0, Vec::len);
        // Interleave per-channel planes into pending.
        if let Some((first, rest)) = channels_pcm.split_first() {
            for frame in 0..frames {
                self.pending.push_back(first[frame]);
                for plane in rest {
                    self.pending.push_back(plane[frame]);
                }
            }
        }
        self.decoded_frames = self.decoded_frames.saturating_add(frames as u64);
        Ok(true)
    }
}

impl Decoder for VorbisDecoder {
    fn info(&self) -> &StreamInfo {
        &self.info
    }

    fn next_chunk(&mut self, max_frames: usize) -> Result<Vec<f32>, DecodeError> {
        let want = max_frames * usize::from(self.info.channels);
        while self.pending.len() < want && self.step()? {}
        let take = want.min(self.pending.len());
        Ok(self.pending.drain(..take).collect())
    }
}

// ------------------------------------------------------------ Ogg Opus --

/// Opus always decodes at 48 kHz (the rate in OpusHead is the
/// *original* input rate and is informational only).
const OPUS_DECODE_RATE: u32 = 48_000;
/// Longest legal Opus packet output: 120 ms at 48 kHz.
const OPUS_MAX_PACKET_FRAMES: usize = 5_760;

struct OpusDecoder {
    reader: OggPacketReader,
    serial: u32,
    decoder: opus_pure::OpusDecoder,
    /// First audio packet, when the stream had no OpusTags packet to
    /// skip and the packet read for that check turned out to be audio.
    stashed: Option<ogg::Packet>,
    scratch: Box<[f32; OPUS_MAX_PACKET_FRAMES * 2]>,
    /// RFC 7845 pre-skip and final-granule trimming.
    trim: opus_pure::Trim,
    pending: VecDeque<f32>,
    done: bool,
    info: StreamInfo,
    path: PathBuf,
}

impl OpusDecoder {
    fn new(
        path: &Path,
        mut reader: OggPacketReader,
        first: ogg::Packet,
    ) -> Result<Self, DecodeError> {
        // OpusHead (RFC 7845 §5.1): magic(8) version(1) channels(1)
        // pre_skip(2 LE) input_rate(4) gain(2) mapping_family(1) …
        if first.data.len() < 19 {
            return Err(malformed(path, "truncated OpusHead header".to_string()));
        }
        let version = first.data[8];
        if version > 1 {
            return Err(malformed(
                path,
                format!("unsupported OpusHead version {version}"),
            ));
        }
        let channels = first.data[9];
        let preskip = u16::from_le_bytes([first.data[10], first.data[11]]);
        let input_rate = u32::from_le_bytes(first.data[12..16].try_into().expect("rate bytes"));
        let output_gain = i16::from_le_bytes(first.data[16..18].try_into().expect("gain bytes"));
        let family = first.data[18];
        if family != 0 {
            return Err(unsupported(
                path,
                format!("multichannel Opus (channel mapping family {family}) is not supported"),
            ));
        }
        check_params(path, "Opus", OPUS_DECODE_RATE, u16::from(channels))?;
        if channels > 2 {
            return Err(unsupported(
                path,
                format!("{channels}-channel Opus is not supported (mono/stereo only)"),
            ));
        }
        if preskip == u16::MAX {
            return Err(malformed(path, "invalid Opus pre-skip".to_string()));
        }
        let head = opus_pure::OpusHead {
            channel_count: channels,
            pre_skip: preskip,
            input_sample_rate: input_rate,
            output_gain_q8: output_gain,
            mapping_family: 0,
            stream_count: 1,
            coupled_count: channels.saturating_sub(1),
            channel_mapping: Vec::new(),
        };
        let trim = opus_pure::Trim::new(&head, OPUS_DECODE_RATE as i32, usize::from(channels))
            .map_err(|e| malformed(path, format!("invalid Opus trim metadata: {e}")))?;
        let mut decoder =
            opus_pure::OpusDecoder::new(OPUS_DECODE_RATE as i32, usize::from(channels))
                .map_err(|e| malformed(path, format!("could not create Opus decoder: {e}")))?;
        decoder.gain_q8 = i32::from(output_gain);
        let serial = first.stream_serial();
        let duration = ogg_last_granule(path, serial)
            .map(|granule| granule.saturating_sub(u64::from(preskip)))
            .and_then(|samples| duration_from_frames(samples, OPUS_DECODE_RATE));
        // RFC 7845 wants exactly one OpusTags header packet next;
        // skip it if present, but tolerate streams where audio starts
        // immediately by stashing that packet instead of dropping it.
        let mut stashed = None;
        if let Some(second) = next_stream_packet(&mut reader, serial, path)?
            && !second.data.starts_with(b"OpusTags")
        {
            stashed = Some(second);
        }
        Ok(Self {
            reader,
            serial,
            decoder,
            stashed,
            scratch: Box::new([0.0; OPUS_MAX_PACKET_FRAMES * 2]),
            trim,
            pending: VecDeque::new(),
            done: false,
            info: StreamInfo {
                sample_rate: OPUS_DECODE_RATE,
                channels: u16::from(channels),
                duration,
            },
            path: path.to_path_buf(),
        })
    }

    /// Decodes one Opus packet into `pending`. Returns false at end
    /// of stream.
    fn step(&mut self) -> Result<bool, DecodeError> {
        if self.done {
            return Ok(false);
        }
        let packet = match self.stashed.take() {
            Some(packet) => Some(packet),
            None => next_stream_packet(&mut self.reader, self.serial, &self.path)?,
        };
        let Some(packet) = packet else {
            self.done = true;
            return Ok(false);
        };
        let path = self.path.clone();
        let frames = catch_codec_panics(&path, "Opus", || {
            self.decoder
                .decode(&packet.data, OPUS_MAX_PACKET_FRAMES, &mut self.scratch[..])
                .map_err(|e| malformed(&path, format!("Opus decode failed: {e}")))
        })?;
        let channels = usize::from(self.info.channels);
        let meta = opus_pure::OggPacket::new(
            Vec::new(),
            packet.absgp_page() as i64,
            packet.last_in_stream(),
        );
        let range = self.trim.keep_range(&meta, frames * channels);
        self.pending.extend(self.scratch[range].iter().copied());
        Ok(true)
    }
}

impl Decoder for OpusDecoder {
    fn info(&self) -> &StreamInfo {
        &self.info
    }

    fn next_chunk(&mut self, max_frames: usize) -> Result<Vec<f32>, DecodeError> {
        let want = max_frames * usize::from(self.info.channels);
        while self.pending.len() < want && self.step()? {}
        let take = want.min(self.pending.len());
        Ok(self.pending.drain(..take).collect())
    }
}

// ------------------------------------------------------------- MP4/M4A --

#[derive(Debug, Clone, Copy)]
struct Mp4EditTiming {
    media_time: u64,
    segment_duration: u64,
    movie_timescale: u32,
    media_timescale: u32,
}

/// A single non-empty edit-list entry expresses both AAC encoder priming
/// (`media_time`) and the exact presentation duration (`segment_duration`).
/// More complex edit lists are deliberately not guessed at.
fn mp4_edit_timing(track: &mp4::Mp4Track, movie_timescale: u32) -> Option<Mp4EditTiming> {
    let entries = &track.trak.edts.as_ref()?.elst.as_ref()?.entries;
    if entries.len() != 1 {
        return None;
    }
    let entry = &entries[0];
    if entry.media_rate != 1 || entry.media_rate_fraction != 0 {
        return None;
    }
    if entry.segment_duration == 0
        || entry.media_time == u64::MAX
        || entry.media_time == u64::from(u32::MAX)
        || movie_timescale == 0
        || track.timescale() == 0
    {
        return None;
    }
    Some(Mp4EditTiming {
        media_time: entry.media_time,
        segment_duration: entry.segment_duration,
        movie_timescale,
        media_timescale: track.timescale(),
    })
}

/// AAC inside MP4 (`.m4a`, `.m4b`, `.mp4`): the `mp4` crate demuxes
/// access units, `rusty_aac` decodes them with an
/// `AudioSpecificConfig` rebuilt from the track's esds box. ALAC
/// tracks, video-only files, and other codecs are rejected by name.
struct Mp4AacDecoder {
    reader: mp4::Mp4Reader<BufReader<File>>,
    decoder: rusty_aac::AacDecoder,
    track_id: u32,
    next_sample: u32,
    sample_count: u32,
    edit_timing: Option<Mp4EditTiming>,
    trim_start_frames: u64,
    remaining_frames: Option<u64>,
    pending: VecDeque<f32>,
    /// Rate/channels come from the first decoded sample (this is what
    /// makes HE-AAC output rates and PS stereo report correctly).
    info: StreamInfo,
    path: PathBuf,
}

impl Mp4AacDecoder {
    fn open(path: &Path) -> Result<Self, DecodeError> {
        let file = File::open(path)?;
        let reader = catch_codec_panics(path, "MP4", || {
            mp4::read_mp4(file)
                .map_err(|e| malformed(path, format!("not a readable MP4/M4A file: {e}")))
        })?;
        // Find the first AAC audio track and its decoder config.
        let movie_timescale = reader.timescale();
        let (track_id, sample_count, duration, asc, edit_timing) = {
            let mut found = None;
            for (id, track) in reader.tracks() {
                if !matches!(track.media_type(), Ok(mp4::MediaType::AAC)) {
                    continue;
                }
                let aot = track.audio_profile().map_err(|_| {
                    unsupported(
                        path,
                        "MP4 audio track has no readable AAC decoder config".to_string(),
                    )
                })?;
                let freq_index = track.sample_freq_index().map_err(|_| {
                    unsupported(
                        path,
                        "MP4 audio track has no readable AAC sample rate".to_string(),
                    )
                })?;
                let chan_config = track.channel_config().map_err(|_| {
                    unsupported(
                        path,
                        "MP4 audio track uses a program-config (PCE) AAC channel layout, \
                         which is not supported"
                            .to_string(),
                    )
                })?;
                let aot = aot as u32;
                if aot == 0 || aot >= 31 {
                    return Err(unsupported(
                        path,
                        format!("AAC object type {aot} in MP4 is not supported"),
                    ));
                }
                // Rebuild the two-byte AudioSpecificConfig from the
                // parsed esds fields (enum discriminants are the Raw
                // bitstream values).
                let freq = freq_index as u32;
                let chan = chan_config as u32;
                let asc = [
                    ((aot << 3) | (freq >> 1)) as u8,
                    (((freq & 1) << 7) | (chan << 3)) as u8,
                ];
                found = Some((
                    *id,
                    track.sample_count(),
                    track.duration(),
                    asc,
                    mp4_edit_timing(track, movie_timescale),
                ));
                break;
            }
            found.ok_or_else(|| {
                unsupported(
                    path,
                    "MP4/M4A file has no AAC audio track Flux can decode \
                     (Apple does not play, and video-only files have no audio)"
                        .to_string(),
                )
            })?
        };
        if sample_count == 0 {
            return Err(malformed(
                path,
                "AAC track in MP4 contains no samples".to_string(),
            ));
        }
        let decoder = rusty_aac::AacDecoder::with_config_bytes(&asc)
            .map_err(|e| unsupported(path, format!("unsupported AAC configuration in MP4: {e}")))?;
        let mut this = Self {
            reader,
            decoder,
            track_id,
            next_sample: 1,
            sample_count,
            edit_timing,
            trim_start_frames: 0,
            remaining_frames: None,
            pending: VecDeque::new(),
            info: StreamInfo {
                sample_rate: 0,
                channels: 0,
                duration: (duration > Duration::ZERO).then_some(duration),
            },
            path: path.to_path_buf(),
        };
        // Prime with the first sample to fix the real output format.
        if !this.step()? {
            return Err(malformed(
                path,
                "AAC track in MP4 produced no audio".to_string(),
            ));
        }
        Ok(this)
    }

    /// Decodes one MP4 sample (access unit) into `pending`. Returns
    /// false once every sample has been read.
    fn step(&mut self) -> Result<bool, DecodeError> {
        if self.next_sample > self.sample_count || self.remaining_frames == Some(0) {
            return Ok(false);
        }
        let path = self.path.clone();
        let index = self.next_sample;
        self.next_sample += 1;
        let sample = catch_codec_panics(&path, "MP4", || {
            self.reader
                .read_sample(self.track_id, index)
                .map_err(|e| malformed(&path, format!("could not read MP4 sample {index}: {e}")))
        })?
        .ok_or_else(|| {
            malformed(
                &path,
                format!("MP4 sample {index} is missing from the media data"),
            )
        })?;
        let audio = catch_codec_panics(&path, "AAC", || {
            self.decoder
                .decode(&sample.bytes, None)
                .map_err(|e| malformed(&path, format!("AAC decode failed: {e}")))
        })?;
        if self.info.sample_rate == 0 {
            check_params(&path, "AAC", audio.sample_rate, audio.channels)?;
            self.info.sample_rate = audio.sample_rate;
            self.info.channels = audio.channels;
            if let Some(edit) = self.edit_timing {
                self.trim_start_frames =
                    rescale_frames(edit.media_time, self.info.sample_rate, edit.media_timescale);
                let total = rescale_frames(
                    edit.segment_duration,
                    self.info.sample_rate,
                    edit.movie_timescale,
                );
                self.remaining_frames = Some(total);
                self.info.duration = duration_from_frames(total, self.info.sample_rate);
            }
        } else if audio.sample_rate != self.info.sample_rate || audio.channels != self.info.channels
        {
            return Err(malformed(
                &path,
                format!(
                    "AAC stream parameters change mid-stream \
                     ({} Hz/{} ch after {} Hz/{} ch)",
                    audio.sample_rate, audio.channels, self.info.sample_rate, self.info.channels
                ),
            ));
        }
        let channels = usize::from(self.info.channels);
        let mut start_frame = 0usize;
        let mut frames = audio.samples.len() / channels;
        let skip = self.trim_start_frames.min(frames as u64) as usize;
        start_frame += skip;
        frames -= skip;
        self.trim_start_frames -= skip as u64;
        if let Some(remaining) = self.remaining_frames.as_mut() {
            let keep = (*remaining).min(frames as u64) as usize;
            frames = keep;
            *remaining -= keep as u64;
        }
        let begin = start_frame * channels;
        let end = begin + frames * channels;
        self.pending
            .extend(audio.samples[begin..end].iter().copied());
        Ok(true)
    }
}

impl Decoder for Mp4AacDecoder {
    fn info(&self) -> &StreamInfo {
        &self.info
    }

    fn next_chunk(&mut self, max_frames: usize) -> Result<Vec<f32>, DecodeError> {
        let want = max_frames * usize::from(self.info.channels);
        while self.pending.len() < want && self.step()? {}
        let take = want.min(self.pending.len());
        Ok(self.pending.drain(..take).collect())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    use super::{DecodeError, catch_codec_panics, is_playable, open_decoder};

    /// Committed fixtures; see `tests/fixtures/README.md` for how each
    /// was produced. All are short synthetic tones/silence generated
    /// for this project (no third-party audio).
    const MP3_FIXTURE: &[u8] = include_bytes!("../tests/fixtures/silence.mp3");
    const VORBIS_FIXTURE: &[u8] = include_bytes!("../tests/fixtures/tone.ogg");
    const OPUS_FIXTURE: &[u8] = include_bytes!("../tests/fixtures/tone.opus");
    const AAC_FIXTURE: &[u8] = include_bytes!("../tests/fixtures/tone.aac");
    const M4A_FIXTURE: &[u8] = include_bytes!("../tests/fixtures/tone.m4a");
    const REFERENCE_MP3: &[u8] = include_bytes!("../tests/fixtures/reference-tone.mp3");
    const REFERENCE_AAC: &[u8] = include_bytes!("../tests/fixtures/reference-tone.aac");
    const REFERENCE_M4A: &[u8] = include_bytes!("../tests/fixtures/reference-tone.m4a");
    const REFERENCE_OGG: &[u8] = include_bytes!("../tests/fixtures/reference-tone.ogg");
    const REFERENCE_OPUS: &[u8] = include_bytes!("../tests/fixtures/reference-tone.opus");

    /// Minimal unique temp directory, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(test: &str) -> Self {
            static COUNTER: AtomicU32 = AtomicU32::new(0);
            let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "flux-audio-test-{}-{test}-{unique}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp dir");
            #[cfg(target_os = "macos")]
            let path = fs::canonicalize(&path).expect("canonical temp dir");
            Self(path)
        }

        fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
            let path = self.0.join(name);
            fs::write(&path, bytes).expect("write fixture");
            path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Writes a real WAV file via hound's writer: `frames` frames of a
    /// 440 Hz sine at 0.5 amplitude (same signal on every channel).
    fn write_wav(dir: &TempDir, name: &str, spec: hound::WavSpec, frames: usize) -> PathBuf {
        let path = dir.0.join(name);
        let mut writer = hound::WavWriter::create(&path, spec).expect("create wav");
        for i in 0..frames {
            let t = i as f32 / spec.sample_rate as f32;
            let s = (t * 440.0 * std::f32::consts::TAU).sin() * 0.5;
            for _ in 0..spec.channels {
                match spec.sample_format {
                    hound::SampleFormat::Float => writer.write_sample(s).expect("write f32"),
                    hound::SampleFormat::Int => {
                        let max = (1i64 << (spec.bits_per_sample - 1)) - 1;
                        writer
                            .write_sample((s * max as f32) as i32)
                            .expect("write int");
                    }
                }
            }
        }
        writer.finalize().expect("finalize wav");
        path
    }

    fn decode_all(path: &std::path::Path) -> (super::StreamInfo, Vec<f32>) {
        let mut decoder = open_decoder(path).expect("decoder opens");
        let info = *decoder.info();
        let mut all = Vec::new();
        loop {
            let chunk = decoder.next_chunk(1024).expect("chunk decodes");
            if chunk.is_empty() {
                break;
            }
            all.extend(chunk);
        }
        (info, all)
    }

    fn peak(samples: &[f32]) -> f32 {
        samples.iter().fold(0.0f32, |m, s| m.max(s.abs()))
    }

    #[test]
    fn wav_int16_stereo_decodes_with_expected_shape_and_amplitude() {
        let dir = TempDir::new("wav16");
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 44_100,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let path = write_wav(&dir, "tone.wav", spec, 11_025);

        let (info, samples) = decode_all(&path);
        assert_eq!(info.sample_rate, 44_100);
        assert_eq!(info.channels, 2);
        assert_eq!(info.duration.map(|d| d.as_millis()), Some(250));
        assert_eq!(samples.len(), 11_025 * 2);
        assert!(
            (peak(&samples) - 0.5).abs() < 0.02,
            "peak {} should be ≈0.5 after normalization",
            peak(&samples)
        );
    }

    #[test]
    fn wav_float_mono_decodes_unscaled() {
        let dir = TempDir::new("wavf32");
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 22_050,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let path = write_wav(&dir, "tone.wav", spec, 2_205);

        let (info, samples) = decode_all(&path);
        assert_eq!(info.channels, 1);
        assert_eq!(info.sample_rate, 22_050);
        assert_eq!(samples.len(), 2_205);
        assert!((peak(&samples) - 0.5).abs() < 0.01);
    }

    /// Minimal structurally valid FLAC: STREAMINFO + empty Vorbis
    /// comment, no audio frames (the same fixture shape the M2 scanner
    /// tests use). Claxon must report the stream params and then EOF.
    fn minimal_flac() -> Vec<u8> {
        minimal_flac_with(44_100, 2, 16)
    }

    fn minimal_flac_with(sample_rate: u32, channels: u32, bits_per_sample: u32) -> Vec<u8> {
        assert!((1..=8).contains(&channels));
        assert!((1..=32).contains(&bits_per_sample));
        let mut out = b"fLaC".to_vec();
        let mut streaminfo = Vec::new();
        streaminfo.extend(4096u16.to_be_bytes());
        streaminfo.extend(4096u16.to_be_bytes());
        streaminfo.extend([0, 0, 0]);
        streaminfo.extend([0, 0, 0]);
        let packed: u64 = (u64::from(sample_rate) << 44)
            | (u64::from(channels - 1) << 41)
            | (u64::from(bits_per_sample - 1) << 36)
            | 132_300u64;
        streaminfo.extend(packed.to_be_bytes());
        streaminfo.extend([0u8; 16]);
        out.push(0x00);
        out.extend([0, 0, 34]);
        out.extend(streaminfo);
        let mut comment = Vec::new();
        comment.extend(0u32.to_le_bytes()); // vendor len
        comment.extend(0u32.to_le_bytes()); // comment count
        out.push(0x84);
        let len = comment.len() as u32;
        out.extend([(len >> 16) as u8, (len >> 8) as u8, len as u8]);
        out.extend(comment);
        out
    }

    fn minimal_wav_header(
        sample_rate: u32,
        channels: u16,
        bits_per_sample: u16,
        block_align: u16,
    ) -> Vec<u8> {
        let byte_rate = sample_rate
            .checked_mul(u32::from(block_align))
            .expect("test WAV byte rate");
        let mut out = Vec::new();
        out.extend(b"RIFF");
        out.extend(36u32.to_le_bytes());
        out.extend(b"WAVE");
        out.extend(b"fmt ");
        out.extend(16u32.to_le_bytes());
        out.extend(1u16.to_le_bytes()); // PCM
        out.extend(channels.to_le_bytes());
        out.extend(sample_rate.to_le_bytes());
        out.extend(byte_rate.to_le_bytes());
        out.extend(block_align.to_le_bytes());
        out.extend(bits_per_sample.to_le_bytes());
        out.extend(b"data");
        out.extend(0u32.to_le_bytes());
        out
    }

    #[test]
    fn flac_reports_streaminfo_then_eof() {
        let dir = TempDir::new("flac");
        let path = dir.write("empty.flac", &minimal_flac());
        let mut decoder = open_decoder(&path).expect("flac opens");
        assert_eq!(decoder.info().sample_rate, 44_100);
        assert_eq!(decoder.info().channels, 2);
        assert_eq!(decoder.info().duration, Some(Duration::from_secs(3)));
        let chunk = decoder.next_chunk(1024).expect("eof is not an error");
        assert!(
            chunk.is_empty(),
            "no audio frames in fixture -> immediate EOF"
        );
    }

    #[test]
    fn wav_rejects_unsafe_stream_parameters_without_panicking() {
        let dir = TempDir::new("wav-invalid-params");
        for (name, rate, channels, bits, align) in [
            ("low-rate.wav", 500, 1, 16, 2),
            ("too-many-channels.wav", 48_000, 9, 16, 18),
            ("unsupported-depth.wav", 48_000, 1, 64, 8),
            ("huge-depth.wav", 48_000, 1, 32_768, 4_096),
        ] {
            let bytes = minimal_wav_header(rate, channels, bits, align);
            let path = dir.write(name, &bytes);
            match open_decoder(&path) {
                Err(DecodeError::Malformed { .. }) => {}
                Err(other) => panic!("{name}: expected Malformed, got {other:?}"),
                Ok(_) => panic!("{name}: invalid WAV parameters must not open"),
            }
        }
    }

    #[test]
    fn flac_rejects_unsafe_stream_parameters_without_panicking() {
        let dir = TempDir::new("flac-invalid-params");
        for (name, rate, bits) in [
            ("low-rate.flac", 500, 16),
            ("shallow-depth.flac", 44_100, 1),
        ] {
            let bytes = minimal_flac_with(rate, 2, bits);
            let path = dir.write(name, &bytes);
            match open_decoder(&path) {
                Err(DecodeError::Malformed { .. }) => {}
                Err(other) => panic!("{name}: expected Malformed, got {other:?}"),
                Ok(_) => panic!("{name}: invalid FLAC parameters must not open"),
            }
        }
    }

    #[test]
    fn decoder_open_panics_are_contained_as_malformed() {
        let result: Result<(), DecodeError> =
            catch_codec_panics(std::path::Path::new("panic.wav"), "WAV", || {
                panic!("synthetic decoder panic")
            });
        assert!(matches!(result, Err(DecodeError::Malformed { .. })));
    }

    #[test]
    fn reference_compressed_transitions_have_accurate_durations_and_trimmed_edges() {
        let dir = TempDir::new("reference-transitions");
        let reference_frames: usize = 88_200;
        for (name, bytes, expected_frames, rate, trimmed) in [
            (
                "reference.mp3",
                REFERENCE_MP3,
                reference_frames,
                44_100,
                true,
            ),
            (
                "reference.m4a",
                REFERENCE_M4A,
                reference_frames,
                44_100,
                true,
            ),
            (
                "reference.ogg",
                REFERENCE_OGG,
                reference_frames,
                44_100,
                true,
            ),
            ("reference.opus", REFERENCE_OPUS, 96_000, 48_000, true),
            // ADTS has no standardized delay/padding metadata: its scanned
            // duration and decoded samples are the raw 88 AAC frames.
            ("reference.aac", REFERENCE_AAC, 90_112, 44_100, false),
        ] {
            let path = dir.write(name, bytes);
            let (info, samples) = decode_all(&path);
            assert_eq!(info.sample_rate, rate, "{name}");
            let channels = usize::from(info.channels);
            let frames = samples.len() / channels;
            assert_eq!(frames, expected_frames, "{name}: decoded frame count");
            let duration = info.duration.unwrap_or_else(|| panic!("{name}: duration"));
            let expected_duration = Duration::from_secs_f64(expected_frames as f64 / rate as f64);
            assert!(
                duration.abs_diff(expected_duration) <= Duration::from_micros(1),
                "{name}: duration {duration:?} != {expected_duration:?}"
            );
            let peak = peak(&samples);
            assert!((0.05..=0.8).contains(&peak), "{name}: peak {peak}");
            if trimmed {
                let edge_frames = 200 * channels;
                let head_rms = (samples[..edge_frames]
                    .iter()
                    .map(|sample| sample * sample)
                    .sum::<f32>()
                    / edge_frames as f32)
                    .sqrt();
                let tail_rms = (samples[samples.len() - edge_frames..]
                    .iter()
                    .map(|sample| sample * sample)
                    .sum::<f32>()
                    / edge_frames as f32)
                    .sqrt();
                assert!(
                    head_rms > 0.05,
                    "{name}: trimmed head still has delay ({head_rms})"
                );
                assert!(
                    tail_rms > 0.05,
                    "{name}: trimmed tail still has padding ({tail_rms})"
                );
            }
        }
    }

    #[test]
    fn mp3_fixture_decodes_to_silence_with_correct_shape() {
        let dir = TempDir::new("mp3");
        let path = dir.write("silence.mp3", MP3_FIXTURE);
        let (info, samples) = decode_all(&path);
        assert_eq!(info.sample_rate, 44_100);
        assert_eq!(info.channels, 2);
        let duration = info.duration.expect("frame-scanned MP3 duration");
        assert!(
            (Duration::from_millis(520)..=Duration::from_millis(525)).contains(&duration),
            "20 unscanned frames at 44.1 kHz: {duration:?}"
        );
        // 20 silent MPEG-1 Layer III frames × 1152 samples/channel.
        assert_eq!(samples.len(), 20 * 1152 * 2);
        assert!(
            samples.iter().all(|s| *s == 0.0),
            "silent MP3 frames must decode to exact silence"
        );
    }

    /// Byte length of the MP3 fixture's ID3v2 tag; audio frames start
    /// at this offset (frame sync `ff fb 90 00` at byte 36, and
    /// 36 + 20*417 = 8,376 = the fixture's size).
    const MP3_FIXTURE_ID3_LEN: usize = 36;

    /// The fixture's 20 MPEG audio frames without the ID3v2 tag.
    /// Repeating *these* keeps frames contiguous, as in a real stream;
    /// repeating the whole fixture would insert a tag-sized junk gap
    /// at every copy boundary.
    fn silence_frames() -> &'static [u8] {
        &MP3_FIXTURE[MP3_FIXTURE_ID3_LEN..]
    }

    /// A stream of `copies * 20` contiguous silent frames behind one
    /// ID3v2 tag. 8 copies = 66,756 bytes, crossing the decoder's
    /// 32 KiB read-window boundary twice.
    fn long_silence_mp3(copies: usize) -> Vec<u8> {
        let mut bytes = MP3_FIXTURE[..MP3_FIXTURE_ID3_LEN].to_vec();
        bytes.extend_from_slice(&silence_frames().repeat(copies));
        bytes
    }

    #[test]
    fn mp3_decoding_is_sample_exact_across_window_refills() {
        // Regression test for MP3 frame-boundary integrity: decoding
        // must neither drop nor duplicate frames when the internal
        // 32 KiB byte window refills. The short fixture alone never
        // refills, so it cannot observe this class of bug.
        let dir = TempDir::new("mp3-long");
        let path = dir.write("long-silence.mp3", &long_silence_mp3(8));
        let (info, samples) = decode_all(&path);
        assert_eq!(info.sample_rate, 44_100);
        assert_eq!(info.channels, 2);
        assert_eq!(
            samples.len(),
            8 * 20 * 1152 * 2,
            "every frame must decode exactly once across window refills"
        );
        assert!(samples.iter().all(|s| *s == 0.0));
    }

    #[test]
    fn mp3_truncated_final_frame_keeps_all_complete_frames() {
        // 80 frames with the last one cut short: the 79 complete
        // frames decode; the incomplete tail ends the stream cleanly.
        let dir = TempDir::new("mp3-truncated");
        let mut bytes = long_silence_mp3(4);
        bytes.truncate(bytes.len() - 100);
        let path = dir.write("truncated.mp3", &bytes);
        let (_, samples) = decode_all(&path);
        assert_eq!(samples.len(), 79 * 1152 * 2);
    }

    #[test]
    fn mp3_leading_junk_is_skipped_without_losing_frames() {
        // Non-audio bytes ahead of the first frame (on top of the
        // ID3v2 tag every fixture already carries) are skipped; the
        // contiguous frames behind the junk all decode exactly once.
        // Zero bytes can never contain a frame sync, so this is
        // deterministic.
        let dir = TempDir::new("mp3-leading-junk");
        let mut bytes = vec![0u8; 37];
        bytes.extend_from_slice(MP3_FIXTURE);
        bytes.extend_from_slice(silence_frames());
        let path = dir.write("leading-junk.mp3", &bytes);
        let (_, samples) = decode_all(&path);
        assert_eq!(samples.len(), 2 * 20 * 1152 * 2);
        assert!(samples.iter().all(|s| *s == 0.0));
    }

    #[test]
    fn mp3_frame_before_a_junk_gap_is_skipped_by_minimp3() {
        // Pins a verified minimp3 limitation (see
        // `minimp3_ffi_contract_matches_window_assumptions`): a frame
        // is only accepted when another frame header immediately
        // follows it, so the last frame before a junk gap is reported
        // as skippable prefix and cannot be recovered through this
        // API. All other frames decode. Real MP3 streams keep frames
        // contiguous, so this affects only pathological files (and
        // potentially the final ~26 ms ahead of a trailing ID3v1 tag).
        let dir = TempDir::new("mp3-junk-gap");
        let mut bytes = MP3_FIXTURE.to_vec();
        bytes.extend_from_slice(&[0u8; 100]);
        bytes.extend_from_slice(silence_frames());
        let path = dir.write("junk-gap.mp3", &bytes);
        let (_, samples) = decode_all(&path);
        assert_eq!(samples.len(), 39 * 1152 * 2);
    }

    /// Pins the vendored minimp3 `mp3dec_decode_frame` contract that
    /// `Mp3Decoder`'s window logic is written against, calling the C
    /// entry point directly (bypassing our clamped wrapper). Verified
    /// against rmp3 0.3.1's bundled `minimp3.h`
    /// (`mp3dec_decode_frame`, `mp3d_find_frame`); if a future
    /// rmp3/minimp3 update changes these semantics, this test fails
    /// before the behavior silently breaks.
    #[test]
    fn minimp3_ffi_contract_matches_window_assumptions() {
        fn fresh_state() -> Box<rmp3::ffi::mp3dec_t> {
            // SAFETY: same construction as `Minimp3::new` (POD type,
            // zeroed, then `mp3dec_init`).
            let mut state: Box<rmp3::ffi::mp3dec_t> = Box::new(unsafe { std::mem::zeroed() });
            unsafe { rmp3::ffi::mp3dec_init(&mut *state) };
            state
        }
        fn decode_raw(
            state: &mut rmp3::ffi::mp3dec_t,
            src: &[u8],
        ) -> (i32, rmp3::ffi::mp3dec_frame_info_t) {
            let mut info: rmp3::ffi::mp3dec_frame_info_t = unsafe { std::mem::zeroed() };
            let mut pcm = [0.0f32; rmp3::MAX_SAMPLES_PER_FRAME];
            // SAFETY: `src` and `pcm` outlive the call with the sizes
            // the FFI contract requires; `state` and `info` are
            // exclusively borrowed.
            let samples = unsafe {
                rmp3::ffi::mp3dec_decode_frame(
                    state,
                    src.as_ptr(),
                    src.len() as std::ffi::c_int,
                    pcm.as_mut_ptr(),
                    &mut info,
                )
            };
            (samples, info)
        }

        let frames = silence_frames();

        // The fixture's ID3v2 tag is reported as skipped prefix:
        // frame_offset counts it, and frame_bytes is the total advance
        // (offset + frame size).
        let (samples, info) = decode_raw(&mut fresh_state(), &MP3_FIXTURE[..4096]);
        assert_eq!(samples, 1152);
        assert_eq!(info.frame_offset, MP3_FIXTURE_ID3_LEN as i32);
        assert_eq!(info.hz, 44_100);
        assert_eq!(info.channels, 2);
        let frame_size = info.frame_bytes - info.frame_offset;
        assert!((400..440).contains(&frame_size), "frame size {frame_size}");

        // Complete frame at offset 0 with more frames behind it.
        let (samples, info) = decode_raw(&mut fresh_state(), &frames[..4096]);
        assert_eq!(samples, 1152);
        assert_eq!(info.frame_offset, 0);
        assert_eq!(info.frame_bytes, frame_size);

        // Junk prefix: offset counts it; frame_bytes remains the
        // total advance past junk + frame.
        let mut junked = vec![0u8; 37];
        junked.extend_from_slice(&frames[..4096]);
        let (samples, info) = decode_raw(&mut fresh_state(), &junked);
        assert_eq!(samples, 1152);
        assert_eq!(info.frame_offset, 37);
        assert_eq!(info.frame_bytes, 37 + frame_size);

        // Truncated frame (a real frame's first 100 bytes): zero
        // samples, and frame_bytes reports the ENTIRE input length.
        // minimp3 cannot distinguish this from junk — which is why the
        // production window must never present it with an incomplete
        // tail it may still need (and why its fast path needs the
        // *next* frame's header present, as the source shows).
        let (samples, info) = decode_raw(&mut fresh_state(), &frames[..100]);
        assert_eq!(samples, 0);
        assert_eq!(info.frame_bytes, 100);
    }

    /// DIAGNOSTIC (not a fixture test): compares the production
    /// windowed/refilling MP3 decode against a reference decode of
    /// the same bytes presented to minimp3 as one whole in-memory
    /// buffer, sample for sample. The committed fixtures are digital
    /// silence, which cannot exhibit reservoir/MDCT state corruption;
    /// this test exists to make that class of defect observable on
    /// any real MP3. It is inert unless run with a file supplied:
    ///
    /// ```sh
    /// FLUX_DIAG_MP3=/path/to/real.mp3 cargo test -p flux-audio --locked \
    ///     diag_mp3_windowed_matches_whole_buffer -- --nocapture
    /// ```
    ///
    /// Only the buffer presentation differs between the two paths
    /// (both use the same clamped FFI wrapper), so any mismatch
    /// isolates the windowing/refill logic as the corruptor; a match
    /// exonerates it for that file's content, not just its sample
    /// count.
    #[test]
    fn diag_mp3_windowed_matches_whole_buffer_reference() {
        let Some(path) = std::env::var_os("FLUX_DIAG_MP3") else {
            eprintln!("FLUX_DIAG_MP3 unset: diagnostic skipped");
            return;
        };
        let path = std::path::PathBuf::from(path);
        let bytes = std::fs::read(&path).expect("diagnostic MP3 readable");

        // Production path, at two different caller chunk sizes.
        let (info, windowed) = decode_all(&path);
        let (_, windowed_4096) = {
            let mut decoder = open_decoder(&path).expect("decoder opens");
            let info = *decoder.info();
            let mut all = Vec::new();
            loop {
                let chunk = decoder.next_chunk(4096).expect("chunk decodes");
                if chunk.is_empty() {
                    break;
                }
                all.extend(chunk);
            }
            (info, all)
        };

        // Reference path: same wrapper, whole file always resident,
        // advancing by each call's reported consumption.
        let mut reference = Vec::new();
        let mut scratch = [0.0f32; rmp3::MAX_SAMPLES_PER_FRAME];
        let mut decoder = super::Minimp3::new();
        let (mut offset, mut decoded_frames, mut stepped_over) = (0usize, 0usize, 0usize);
        while offset < bytes.len() {
            let frame = decoder.decode_frame(&bytes[offset..], &mut scratch);
            assert!(
                frame.consumed > 0,
                "reference decode made no progress at byte {offset}"
            );
            if frame.samples_per_channel > 0 {
                assert_eq!(
                    frame.sample_rate, info.sample_rate,
                    "rate (frame {decoded_frames})"
                );
                assert_eq!(
                    frame.channels, info.channels,
                    "channels (frame {decoded_frames})"
                );
                let count = frame.samples_per_channel * usize::from(frame.channels);
                reference.extend_from_slice(&scratch[..count]);
                decoded_frames += 1;
            } else {
                stepped_over += 1;
            }
            offset += frame.consumed;
        }
        eprintln!(
            "{}: {} bytes, {} Hz/{} ch, {decoded_frames} frames decoded, \
             {stepped_over} stepped over without samples, {} samples",
            path.display(),
            bytes.len(),
            info.sample_rate,
            info.channels,
            reference.len()
        );

        let first_diff = |a: &[f32], b: &[f32]| {
            a.iter()
                .zip(b.iter())
                .position(|(x, y)| x != y)
                .or_else(|| (a.len() != b.len()).then_some(a.len().min(b.len())))
        };
        assert_eq!(
            first_diff(&windowed, &windowed_4096),
            None,
            "production decode depends on caller chunk size"
        );
        assert_eq!(
            first_diff(&windowed, &reference),
            None,
            "windowed decode diverges from whole-buffer reference \
             (windowed {} samples, reference {} samples)",
            windowed.len(),
            reference.len()
        );
    }

    #[test]
    fn vorbis_fixture_decodes_with_tone() {
        let dir = TempDir::new("Vorbis");
        let path = dir.write("tone.ogg", VORBIS_FIXTURE);
        let (info, samples) = decode_all(&path);
        assert_eq!(info.sample_rate, 44_100);
        assert_eq!(info.channels, 2);
        let frames = samples.len() / 2;
        // 0.5 s were encoded; Vorbis window priming legitimately
        // returns slightly fewer output frames.
        assert!((18_000..=22_050).contains(&frames), "frames {frames}");
        let p = peak(&samples);
        assert!((0.2..0.45).contains(&p), "peak {p} ≈ 0.3 input sine");
    }

    #[test]
    fn opus_fixture_decodes_as_48k_mono_and_ogg_routing_is_by_content() {
        let dir = TempDir::new("opus");
        // Right bytes, "wrong" extensions on purpose: Ogg routing
        // must follow the first packet's magic, not the name.
        for name in ["tone.opus", "tone.ogg", "TONE.OGA"] {
            let path = dir.write(name, OPUS_FIXTURE);
            let (info, samples) = decode_all(&path);
            assert_eq!(info.sample_rate, 48_000, "{name}");
            assert_eq!(info.channels, 1, "{name}");
            assert!(
                (11_000..=12_480).contains(&samples.len()),
                "{name}: {} mono frames (pre_skip may trim encoder delay)",
                samples.len()
            );
            assert!((0.2..0.4).contains(&peak(&samples)), "{name} peak");
        }
        // And the converse: Vorbis bytes under an .opus name.
        let path = dir.write("mislabeled.opus", VORBIS_FIXTURE);
        let (info, _) = decode_all(&path);
        assert_eq!(info.sample_rate, 44_100);
        assert_eq!(info.channels, 2);
    }

    #[test]
    fn aac_adts_fixture_decodes_with_tone() {
        let dir = TempDir::new("aac");
        let path = dir.write("tone.aac", AAC_FIXTURE);
        let (info, samples) = decode_all(&path);
        assert_eq!(info.sample_rate, 44_100);
        assert_eq!(info.channels, 2);
        assert_eq!(samples.len(), 13 * 1024 * 2, "13 AAC frames of 1024");
        let p = peak(&samples);
        assert!((0.2..0.4).contains(&p), "peak {p}");
    }

    #[test]
    fn m4a_fixture_decodes_via_mp4_demux() {
        let dir = TempDir::new("m4a");
        for name in ["tone.m4a", "tone.mp4", "tone.m4b"] {
            let path = dir.write(name, M4A_FIXTURE);
            let (info, samples) = decode_all(&path);
            assert_eq!(info.sample_rate, 44_100, "{name}");
            assert_eq!(info.channels, 2, "{name}");
            let millis = info.duration.expect("MP4 states a duration").as_millis();
            assert!((200..=400).contains(&millis), "{name} duration {millis} ms");
            assert_eq!(samples.len(), 13 * 1024 * 2, "{name}");
            assert!((0.2..0.4).contains(&peak(&samples)), "{name} peak");
        }
    }

    /// Opens `path` and drains it with a hard iteration bound,
    /// asserting the decoder terminates (typed error or empty chunk)
    /// instead of panicking or spinning. Used for hostile inputs.
    fn drain_expect_clean_termination(path: &std::path::Path) {
        let mut decoder = match open_decoder(path) {
            Ok(d) => d,
            Err(_) => return, // typed rejection at open: fine
        };
        for _ in 0..10_000 {
            match decoder.next_chunk(1024) {
                Ok(chunk) if chunk.is_empty() => return,
                Ok(_) => {}
                Err(_) => return, // typed mid-stream error: fine
            }
        }
        panic!("decoder for {} did not terminate", path.display());
    }

    #[test]
    fn hostile_inputs_terminate_cleanly_in_every_backend() {
        let dir = TempDir::new("hostile");
        // Deterministic pseudo-random garbage (LCG), and truncations
        // / corruptions of the real fixtures.
        let mut state = 0x243F6A88u32;
        let garbage: Vec<u8> = (0..4096)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (state >> 24) as u8
            })
            .collect();
        let fixtures: [(&[u8], &str); 5] = [
            (MP3_FIXTURE, "mp3"),
            (VORBIS_FIXTURE, "ogg"),
            (OPUS_FIXTURE, "opus"),
            (AAC_FIXTURE, "aac"),
            (M4A_FIXTURE, "m4a"),
        ];
        for (bytes, ext) in fixtures {
            for (label, variant) in [
                ("empty", Vec::new()),
                ("truncated", bytes[..bytes.len() / 3].to_vec()),
                ("garbage", garbage.clone()),
                ("mutated", {
                    let mut m = bytes.to_vec();
                    for i in 0..300 {
                        let idx = (i * 37) % m.len();
                        m[idx] ^= 0x5A;
                    }
                    m
                }),
            ] {
                let path = dir.write(&format!("{label}.{ext}"), &variant);
                drain_expect_clean_termination(&path);
            }
        }
        // Garbage under WAV/FLAC extensions as well.
        for ext in ["wav", "flac"] {
            let path = dir.write(&format!("garbage.{ext}"), &garbage);
            drain_expect_clean_termination(&path);
        }
        // Mutate valid WAV/FLAC headers too, so malformed parameter fields
        // reach the backend's own validation rather than only its parser.
        for (ext, bytes) in [
            ("wav", minimal_wav_header(44_100, 2, 16, 4)),
            ("flac", minimal_flac()),
        ] {
            for (label, variant) in [
                ("truncated", bytes[..bytes.len() / 2].to_vec()),
                ("mutated", {
                    let mut m = bytes.clone();
                    for i in 0..64 {
                        let idx = (i * 7) % m.len();
                        m[idx] ^= 0xA5;
                    }
                    m
                }),
            ] {
                let path = dir.write(&format!("{label}-header.{ext}"), &variant);
                drain_expect_clean_termination(&path);
            }
        }
    }

    #[test]
    fn mismatched_contents_and_error_typing() {
        let dir = TempDir::new("errors");

        // Indexed but undecodable extension: never opened.
        let aif = dir.write("song.aif", b"whatever");
        assert!(matches!(
            open_decoder(&aif).map(|_| ()),
            Err(DecodeError::UnsupportedFormat { .. })
        ));
        let no_ext = dir.write("noextension", b"whatever");
        assert!(matches!(
            open_decoder(&no_ext).map(|_| ()),
            Err(DecodeError::UnsupportedFormat { .. })
        ));

        // Supported extensions with wrong/garbage bytes -> Malformed.
        for (name, bytes) in [
            ("bad.wav", &b"not a wav file at all"[..]),
            ("bad.flac", &b"not flac data, no marker here"[..]),
            ("bad.mp3", &b"not an mp3 stream at all"[..]),
            ("bad.aac", &b"not an adts stream at all"[..]),
            ("bad.ogg", &b"not an ogg stream at all"[..]),
            ("bad.m4a", &b"not an mp4 file at all, nope"[..]),
        ] {
            let path = dir.write(name, bytes);
            match open_decoder(&path) {
                Err(DecodeError::Malformed { .. }) => {}
                Err(other) => panic!("{name}: expected Malformed, got {other:?}"),
                Ok(_) => panic!("{name}: garbage must not open"),
            }
        }

        // Cross-format content swaps -> errors, never a wrong decode.
        let swaps: [(&str, &[u8]); 4] = [
            ("wav-bytes.mp3", MP3_FIXTURE),
            ("ogg-bytes.m4a", VORBIS_FIXTURE),
            ("m4a-bytes.ogg", M4A_FIXTURE),
            ("mp3-bytes.aac", MP3_FIXTURE),
        ];
        for (name, bytes) in swaps {
            // For "wav-bytes.mp3" write actual WAV bytes instead.
            let path = if name == "wav-bytes.mp3" {
                write_wav(
                    &dir,
                    name,
                    hound::WavSpec {
                        channels: 1,
                        sample_rate: 8_000,
                        bits_per_sample: 16,
                        sample_format: hound::SampleFormat::Int,
                    },
                    100,
                )
            } else {
                dir.write(name, bytes)
            };
            match open_decoder(&path) {
                Err(DecodeError::Malformed { .. }) => {}
                Err(other) => panic!("{name}: expected Malformed, got {other:?}"),
                Ok(_) => panic!("{name}: mismatched content must not open"),
            }
        }

        // Missing file with a playable extension -> Io (NotFound).
        for name in ["missing.flac", "missing.mp3", "missing.m4a"] {
            match open_decoder(&dir.0.join(name)) {
                Err(DecodeError::Io(err)) => {
                    assert_eq!(err.kind(), std::io::ErrorKind::NotFound, "{name}")
                }
                Err(other) => panic!("{name}: expected Io error, got {other:?}"),
                Ok(_) => panic!("{name}: missing file must not open"),
            }
        }
    }

    #[test]
    fn playable_check_is_extension_based_and_case_insensitive() {
        use std::path::Path;
        for yes in [
            "a.wav", "a.FLAC", "a.mp3", "a.aac", "a.ogg", "a.oga", "a.opus", "a.m4a", "a.m4b",
            "a.mp4",
        ] {
            assert!(is_playable(Path::new(yes)), "{yes}");
        }
        for no in ["a.aif", "a.ape", "a.wma", "a.m4p", "a.spx", "noext"] {
            assert!(!is_playable(Path::new(no)), "{no}");
        }
    }
}
