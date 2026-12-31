use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bzip2::read::BzDecoder;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sherpa_onnx::{OfflineRecognizer, OfflineRecognizerConfig, OfflineTransducerModelConfig};
use thiserror::Error;
use tokio::io::AsyncWriteExt;

const INT8_URL: &str = "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8.tar.bz2";
const INT8_ARCHIVE_BYTES: u64 = 487_211_443;
const INT8_ARCHIVE_SHA256: &str =
    "1495e91b59d7fc53ddca91f3431758ec99f8fa253fdb0e1e851be0f72b14b0f9";
const HF_REPO: &str = "https://huggingface.co/csukuangfj/sherpa-onnx-nemo-parakeet-tdt-0.6b-v3/resolve/5fcc0122fe87e8365e339e467af90c67b746218f";
const MODEL_ROOT: &str = "sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8";
const MAX_EXTRACTED_BYTES: u64 = 2_000_000_000;
const MAX_FP32_BYTES: u64 = 3_000_000_000;
pub const MAX_CAPTURE_SECONDS: u32 = 5 * 60;
const MAX_CAPTURE_BYTES: usize = 128 * 1024 * 1024;
/// openbot `VOICE_LIMIT_COUNTDOWN_SECONDS`: the recording bar swaps to its wide
/// variant and shows the remaining time during the last 15 s of a take.
pub const VOICE_LIMIT_COUNTDOWN_SECONDS: u32 = 15;
/// openbot `VOICE_LIMIT_WARNING_SECONDS`: remaining time turns warning-colored
/// during the last 10 s.
pub const VOICE_LIMIT_WARNING_SECONDS: u32 = 10;
/// openbot `VOICE_LEVEL_COUNT`: one waveform dot per pushed level.
pub const VOICE_LEVEL_BARS: usize = 24;
const TARGET_SAMPLE_RATE: u32 = 16_000;
const LIVE_VAD_FRAME_MS: u32 = 100;
// How long a pause must last before a phrase is decoded. This is added to
// every utterance's latency, so it stays short: 400 ms still sits well above
// the gaps inside a sentence (200–300 ms) but emits twice as fast as the old
// 800 ms, which read as "slow dictation".
const LIVE_SILENCE_MS: u32 = 400;
const LIVE_MIN_SPEECH_MS: u32 = 250;
// Cap continuous speech without a pause at 10 s so long monologues insert text
// steadily instead of stalling up to 20 s before the first decode arrives.
const LIVE_MAX_SEGMENT_SECONDS: u32 = 10;
const LIVE_SPEECH_RMS_THRESHOLD: f32 = 0.008;

const FP32_FILES: [(&str, &str); 5] = [
    (
        "encoder.onnx",
        "36b758364dfddce472b9a9f75bf6049bbd35c886d7927e3eda80d4ceb3348512",
    ),
    (
        "encoder.weights",
        "3af3f51af5f2d01dbbf5af47d42c7962a2c205f11004254bb4f2b979862f39a8",
    ),
    (
        "decoder.onnx",
        "caed31af1bb08edcc09a01a1c3cbb4d4eb5bfdb9c4e5f307012f84bbf5dbfdbc",
    ),
    (
        "joiner.onnx",
        "0f294e5ba9021a3d80e492de94abe4c116f0afce78452c7debb5dd07690d0340",
    ),
    (
        "tokens.txt",
        "16df99e6bbb08403eeba37c0b997e3062f0b9c108207e4cfb8a5ef6b07744a38",
    ),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VoiceModel {
    #[default]
    ParakeetInt8,
    ParakeetFp32,
}

impl VoiceModel {
    pub const ALL: [Self; 2] = [Self::ParakeetInt8, Self::ParakeetFp32];

    pub fn label(self) -> &'static str {
        match self {
            Self::ParakeetInt8 => "Parakeet TDT v3 · int8",
            Self::ParakeetFp32 => "Parakeet TDT v3 · fp32",
        }
    }

    pub(crate) fn slug(self) -> &'static str {
        match self {
            Self::ParakeetInt8 => "parakeet-tdt-v3-int8",
            Self::ParakeetFp32 => "parakeet-tdt-v3-fp32",
        }
    }

    pub fn model_dir(self, data_dir: &Path) -> PathBuf {
        data_dir.join("voice").join(self.slug())
    }

    fn required_files(self) -> &'static [&'static str] {
        match self {
            Self::ParakeetInt8 => &[
                "encoder.int8.onnx",
                "decoder.int8.onnx",
                "joiner.int8.onnx",
                "tokens.txt",
            ],
            Self::ParakeetFp32 => &[
                "encoder.onnx",
                "encoder.weights",
                "decoder.onnx",
                "joiner.onnx",
                "tokens.txt",
            ],
        }
    }

    pub fn is_installed(self, data_dir: &Path) -> bool {
        let dir = self.model_dir(data_dir);
        if !fs::symlink_metadata(&dir).is_ok_and(|metadata| metadata.file_type().is_dir()) {
            return false;
        }
        self.required_files().iter().all(|name| {
            fs::symlink_metadata(dir.join(name))
                .is_ok_and(|metadata| metadata.file_type().is_file())
        })
    }
}

/// Dictation button state (openbot `VoicePhase` for the composer control).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DictationPhase {
    #[default]
    Idle,
    Recording,
    Transcribing,
}

impl DictationPhase {
    pub fn aria_label(self) -> &'static str {
        match self {
            Self::Idle => "Start local dictation",
            Self::Recording => "Stop dictation and transcribe",
            Self::Transcribing => "Transcribing locally",
        }
    }
}

/// Remaining-time state for the recording bar (openbot `voiceLimit`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VoiceLimit {
    pub remaining_seconds: u32,
    pub counting_down: bool,
    pub warning: bool,
}

pub fn voice_limit(elapsed_seconds: u32) -> VoiceLimit {
    let remaining_seconds = MAX_CAPTURE_SECONDS.saturating_sub(elapsed_seconds);
    VoiceLimit {
        remaining_seconds,
        counting_down: remaining_seconds <= VOICE_LIMIT_COUNTDOWN_SECONDS,
        warning: remaining_seconds <= VOICE_LIMIT_WARNING_SECONDS,
    }
}

/// Perceptual loudness tracker mirroring openbot's `createLoudnessTracker`
/// (`packages/ui/src/voice-recording.ts`): maps raw linear RMS (which sits
/// around 0.005–0.06 for normal speech) onto a responsive 0..1 display level
/// against an adaptive noise floor and decaying peak.
#[derive(Debug, Clone, Copy)]
struct VoiceLevelMeter {
    noise_db: f32,
    peak_db: f32,
    shown: f32,
}

const DIGITAL_SILENCE_DB: f32 = -90.0;
const INITIAL_NOISE_DB: f32 = -60.0;
const INITIAL_PEAK_DB: f32 = -35.0;
const BACKGROUND_CEILING_DB: f32 = -35.0;
const NOISE_RISE_DB: f32 = 0.1;
const NOISE_FALL_DB: f32 = 2.0;
const NOISE_MARGIN_DB: f32 = 6.0;
const PEAK_FALL_DB: f32 = 0.15;
const MIN_RANGE_DB: f32 = 12.0;
const METER_ATTACK: f32 = 0.7;
const METER_RELEASE: f32 = 0.45;

impl Default for VoiceLevelMeter {
    fn default() -> Self {
        Self {
            noise_db: INITIAL_NOISE_DB,
            peak_db: INITIAL_PEAK_DB,
            shown: 0.0,
        }
    }
}

impl VoiceLevelMeter {
    fn push_rms(&mut self, rms: f32) -> f32 {
        let rms = rms.clamp(0.0, 1.0);
        let db = if rms <= 0.0 {
            DIGITAL_SILENCE_DB - 10.0
        } else {
            20.0 * rms.log10()
        };
        let target = if db <= DIGITAL_SILENCE_DB {
            0.0
        } else {
            if db < self.noise_db {
                self.noise_db = (self.noise_db - NOISE_FALL_DB)
                    .max(db)
                    .max(DIGITAL_SILENCE_DB);
            } else {
                self.noise_db = (self.noise_db + NOISE_RISE_DB)
                    .min(db)
                    .min(BACKGROUND_CEILING_DB);
            }
            self.peak_db = db.max(self.peak_db - PEAK_FALL_DB);
            let range = (self.peak_db - self.noise_db - NOISE_MARGIN_DB).max(MIN_RANGE_DB);
            let loudness = ((db - self.noise_db - NOISE_MARGIN_DB) / range).clamp(0.0, 1.0);
            loudness * loudness
        };
        let rate = if target > self.shown {
            METER_ATTACK
        } else {
            METER_RELEASE
        };
        self.shown += (target - self.shown) * rate;
        self.shown.clamp(0.0, 1.0)
    }
}

/// Sliding window of recent microphone levels for the dictation waveform —
/// one entry per UI tick, newest last (openbot `levels` parity).
#[derive(Debug, Clone, Default)]
pub struct VoiceLevels {
    levels: Vec<f32>,
    meter: VoiceLevelMeter,
}

impl VoiceLevels {
    pub fn push(&mut self, level: f32) {
        if self.levels.len() >= VOICE_LEVEL_BARS {
            self.levels.remove(0);
        }
        self.levels.push(level.clamp(0.0, 1.0));
    }

    /// Push a raw linear RMS level from [`VoiceCapture::input_level`], scaled
    /// through the adaptive dB loudness meter so normal speech spans the full
    /// waveform height.
    pub fn push_rms(&mut self, rms: f32) {
        let level = self.meter.push_rms(rms);
        self.push(level);
    }

    pub fn levels(&self) -> impl Iterator<Item = f32> + '_ {
        self.levels.iter().copied()
    }

    /// Exactly [`VOICE_LEVEL_BARS`] entries, **left-padded** with `0.0` so the
    /// newest sample always sits on the rightmost bar in a `justify_end` row.
    pub fn padded(&self) -> Vec<f32> {
        let pad = VOICE_LEVEL_BARS.saturating_sub(self.levels.len());
        std::iter::repeat_n(0.0, pad)
            .chain(self.levels.iter().copied())
            .collect()
    }

    pub fn clear(&mut self) {
        self.levels.clear();
        self.meter = VoiceLevelMeter::default();
    }
}

#[derive(Debug, Error)]
pub enum VoiceError {
    #[error("voice model is not installed: {0}")]
    ModelMissing(&'static str),
    #[error("voice model archive contains an unsafe or unexpected entry: {0}")]
    InvalidArchiveEntry(String),
    #[error("voice model archive is missing a required model file: {0}")]
    MissingModelFile(&'static str),
    #[error("voice model download exceeded its size limit")]
    DownloadTooLarge,
    #[error("voice model download was cancelled")]
    Cancelled,
    #[error("voice model download size did not match the pinned size")]
    DownloadSizeMismatch,
    #[error("voice model checksum mismatch for {file}")]
    ChecksumMismatch { file: String },
    #[error("unsupported audio format: {0}")]
    UnsupportedAudioFormat(String),
    #[error("audio input is empty or malformed")]
    InvalidAudio,
    #[error("recording exceeded the five-minute limit")]
    RecordingTooLong,
    #[error("microphone callback failed: {0}")]
    CaptureCallback(String),
    #[error("microphone is unavailable: {0}")]
    Microphone(String),
    #[error("speech recognizer could not be initialized")]
    RecognizerInit,
    #[error("speech recognizer returned no result")]
    EmptyResult,
    #[error("blocking voice worker failed: {0}")]
    Worker(String),
    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("I/O failed: {0}")]
    Io(#[from] io::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceInstallProgress {
    Downloading {
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
    },
    Verifying,
    Extracting,
    Installing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    File,
    Directory,
    Symlink,
    Other,
}

fn fp32_manifest() -> &'static [(&'static str, &'static str)] {
    &FP32_FILES
}

fn archive_entry_is_allowed(name: &str, kind: EntryKind) -> bool {
    if name.contains('\\') || name.contains('\0') || name.starts_with('/') {
        return false;
    }
    let path = name.trim_end_matches('/');
    let Some(relative) = path.strip_prefix(MODEL_ROOT) else {
        return false;
    };
    if relative.is_empty() {
        return kind == EntryKind::Directory;
    }
    let Some(relative) = relative.strip_prefix('/') else {
        return false;
    };
    let parts: Vec<_> = relative.split('/').collect();
    if parts
        .iter()
        .any(|part| part.is_empty() || *part == "." || *part == "..")
    {
        return false;
    }
    match (parts.as_slice(), kind) {
        ([name], EntryKind::File) => [
            "encoder.int8.onnx",
            "decoder.int8.onnx",
            "joiner.int8.onnx",
            "tokens.txt",
            "README.md",
        ]
        .contains(name),
        ([name], EntryKind::Directory) => *name == "test_wavs",
        ([dir, name], EntryKind::File) => {
            *dir == "test_wavs" && name.ends_with(".wav") && name.len() > 4
        }
        _ => false,
    }
}

struct InstallArtifacts {
    staging_dir: PathBuf,
    archive_path: Option<PathBuf>,
    committed: bool,
}

impl Drop for InstallArtifacts {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        if let Err(err) = fs::remove_dir_all(&self.staging_dir)
            && err.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(path = %self.staging_dir.display(), error = %err, "failed to remove partial voice model");
        }
        if let Some(path) = &self.archive_path
            && let Err(err) = fs::remove_file(path)
            && err.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(path = %path.display(), error = %err, "failed to remove partial voice archive");
        }
    }
}

pub async fn install_model<F>(
    model: VoiceModel,
    data_dir: &Path,
    mut cancelled: tokio::sync::watch::Receiver<bool>,
    progress: F,
) -> Result<PathBuf, VoiceError>
where
    F: Fn(VoiceInstallProgress) + Send + Sync + 'static,
{
    check_cancelled(&cancelled)?;
    if model.is_installed(data_dir) {
        return Ok(model.model_dir(data_dir));
    }

    let models_root = data_dir.join("voice");
    tokio::fs::create_dir_all(&models_root).await?;
    let staging_dir = models_root.join(format!(
        ".{}.partial-{}",
        model.slug(),
        uuid::Uuid::new_v4()
    ));
    tokio::fs::create_dir(&staging_dir).await?;
    let mut artifacts = InstallArtifacts {
        staging_dir: staging_dir.clone(),
        archive_path: None,
        committed: false,
    };
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .build()?;

    match model {
        VoiceModel::ParakeetInt8 => {
            let archive_path =
                models_root.join(format!(".int8-{}.tar.bz2.part", uuid::Uuid::new_v4()));
            artifacts.archive_path = Some(archive_path.clone());
            download_file(
                &client,
                DownloadSpec {
                    url: INT8_URL,
                    output: &archive_path,
                    expected_sha256: INT8_ARCHIVE_SHA256,
                    max_bytes: INT8_ARCHIVE_BYTES,
                    expected_bytes: Some(INT8_ARCHIVE_BYTES),
                },
                &mut cancelled,
                &progress,
            )
            .await?;
            progress(VoiceInstallProgress::Extracting);
            let staging = staging_dir.clone();
            let archive = archive_path.clone();
            tokio::task::spawn_blocking(move || extract_int8_archive(&archive, &staging))
                .await
                .map_err(|err| VoiceError::Worker(err.to_string()))??;
            check_cancelled(&cancelled)?;
        }
        VoiceModel::ParakeetFp32 => {
            let mut downloaded = 0_u64;
            for (name, digest) in fp32_manifest() {
                check_cancelled(&cancelled)?;
                let part = staging_dir.join(format!("{name}.part"));
                let path = staging_dir.join(name);
                let url = format!("{HF_REPO}/{name}");
                let size = download_file(
                    &client,
                    DownloadSpec {
                        url: &url,
                        output: &part,
                        expected_sha256: digest,
                        max_bytes: MAX_FP32_BYTES.saturating_sub(downloaded),
                        expected_bytes: None,
                    },
                    &mut cancelled,
                    &progress,
                )
                .await?;
                downloaded = downloaded
                    .checked_add(size)
                    .filter(|total| *total <= MAX_FP32_BYTES)
                    .ok_or(VoiceError::DownloadTooLarge)?;
                tokio::fs::rename(part, path).await?;
            }
        }
    }

    progress(VoiceInstallProgress::Installing);
    for name in model.required_files() {
        if !fs::symlink_metadata(staging_dir.join(name))
            .is_ok_and(|metadata| metadata.file_type().is_file())
        {
            return Err(VoiceError::MissingModelFile(name));
        }
    }

    check_cancelled(&cancelled)?;
    if let Some(archive) = &artifacts.archive_path {
        tokio::fs::remove_file(archive).await?;
    }
    let final_dir = model.model_dir(data_dir);
    if model.is_installed(data_dir) {
        return Ok(final_dir);
    }
    activate_model(&staging_dir, &final_dir)?;
    artifacts.committed = true;
    Ok(final_dir)
}

struct DownloadSpec<'a> {
    url: &'a str,
    output: &'a Path,
    expected_sha256: &'a str,
    max_bytes: u64,
    expected_bytes: Option<u64>,
}

async fn download_file<F>(
    client: &reqwest::Client,
    spec: DownloadSpec<'_>,
    cancelled: &mut tokio::sync::watch::Receiver<bool>,
    progress: &F,
) -> Result<u64, VoiceError>
where
    F: Fn(VoiceInstallProgress) + Send + Sync,
{
    let DownloadSpec {
        url,
        output,
        expected_sha256,
        max_bytes,
        expected_bytes,
    } = spec;
    let response = loop {
        tokio::select! {
            response = client.get(url).send() => break response?.error_for_status()?,
            changed = cancelled.changed() => {
                if changed.is_err() || *cancelled.borrow() {
                    return Err(VoiceError::Cancelled);
                }
            }
        }
    };
    if let Some(content_length) = response.content_length() {
        if content_length > max_bytes {
            return Err(VoiceError::DownloadTooLarge);
        }
        verify_download_size(content_length, expected_bytes)?;
    }
    let total = expected_bytes.or_else(|| response.content_length());
    let mut stream = response.bytes_stream();
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(output)
        .await?;
    let mut hasher = Sha256::new();
    let mut received = 0_u64;
    progress(VoiceInstallProgress::Downloading {
        downloaded_bytes: 0,
        total_bytes: total,
    });

    loop {
        let next_chunk = tokio::select! {
            chunk = stream.next() => chunk,
            changed = cancelled.changed() => {
                if changed.is_err() || *cancelled.borrow() {
                    return Err(VoiceError::Cancelled);
                }
                continue;
            }
        };
        let Some(chunk) = next_chunk else {
            break;
        };
        let chunk = chunk?;
        received = received
            .checked_add(chunk.len() as u64)
            .filter(|size| *size <= max_bytes)
            .ok_or(VoiceError::DownloadTooLarge)?;
        file.write_all(&chunk).await?;
        hasher.update(&chunk);
        progress(VoiceInstallProgress::Downloading {
            downloaded_bytes: received,
            total_bytes: total,
        });
    }
    progress(VoiceInstallProgress::Verifying);
    file.sync_all().await?;
    verify_download_size(received, expected_bytes)?;
    let actual = format!("{:x}", hasher.finalize());
    verify_sha256(output, &actual, expected_sha256)?;
    Ok(received)
}

fn verify_download_size(received: u64, expected: Option<u64>) -> Result<(), VoiceError> {
    if expected.is_some_and(|expected| expected != received) {
        Err(VoiceError::DownloadSizeMismatch)
    } else {
        Ok(())
    }
}

fn verify_sha256(output: &Path, actual: &str, expected: &str) -> Result<(), VoiceError> {
    if actual == expected {
        Ok(())
    } else {
        Err(VoiceError::ChecksumMismatch {
            file: output
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
        })
    }
}

fn check_cancelled(cancelled: &tokio::sync::watch::Receiver<bool>) -> Result<(), VoiceError> {
    if *cancelled.borrow() || cancelled.has_changed().is_err() {
        Err(VoiceError::Cancelled)
    } else {
        Ok(())
    }
}

pub fn remove_model(model: VoiceModel, data_dir: &Path) -> Result<(), VoiceError> {
    invalidate_cached_recognizer(model, data_dir);
    let path = model.model_dir(data_dir);
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_dir() => fs::remove_dir_all(path)?,
        Ok(_) => {
            return Err(VoiceError::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                "voice model path is not a directory",
            )));
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    Ok(())
}

fn extract_int8_archive(archive_path: &Path, destination: &Path) -> Result<(), VoiceError> {
    let archive_file = File::open(archive_path)?;
    let decoder = BzDecoder::new(archive_file);
    let mut archive = tar::Archive::new(decoder);
    let mut seen = HashSet::new();
    let mut extracted_bytes = 0_u64;
    for entry in archive.entries()? {
        let mut entry = entry?;
        let kind = if entry.header().entry_type().is_file() {
            EntryKind::File
        } else if entry.header().entry_type().is_dir() {
            EntryKind::Directory
        } else if entry.header().entry_type().is_symlink()
            || entry.header().entry_type().is_hard_link()
        {
            EntryKind::Symlink
        } else {
            EntryKind::Other
        };
        let path = entry.path()?.to_string_lossy().into_owned();
        if !archive_entry_is_allowed(&path, kind) {
            return Err(VoiceError::InvalidArchiveEntry(path));
        }
        let Some(relative) = path
            .trim_end_matches('/')
            .strip_prefix(MODEL_ROOT)
            .and_then(|rest| rest.strip_prefix('/'))
        else {
            continue;
        };
        if relative == "README.md" || relative == "test_wavs" || relative.starts_with("test_wavs/")
        {
            continue;
        }
        if kind != EntryKind::File || !seen.insert(relative.to_owned()) {
            return Err(VoiceError::InvalidArchiveEntry(path));
        }
        let size = entry.header().size()?;
        extracted_bytes = extracted_bytes
            .checked_add(size)
            .filter(|size| *size <= MAX_EXTRACTED_BYTES)
            .ok_or(VoiceError::DownloadTooLarge)?;
        let output = destination.join(relative);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(output)?;
        let written = io::copy(&mut entry, &mut file)?;
        if written != size {
            return Err(VoiceError::DownloadSizeMismatch);
        }
        file.sync_all()?;
    }
    for name in VoiceModel::ParakeetInt8.required_files() {
        if !seen.contains(*name) {
            return Err(VoiceError::MissingModelFile(name));
        }
    }
    Ok(())
}

fn activate_model(staging_dir: &Path, final_dir: &Path) -> Result<(), VoiceError> {
    let backup_dir = final_dir.with_file_name(format!(
        ".{}.backup-{}",
        final_dir.file_name().unwrap_or_default().to_string_lossy(),
        uuid::Uuid::new_v4()
    ));
    let had_previous = fs::symlink_metadata(final_dir).is_ok();
    if had_previous {
        fs::rename(final_dir, &backup_dir)?;
    }
    if let Err(err) = fs::rename(staging_dir, final_dir) {
        if had_previous && let Err(restore_err) = fs::rename(&backup_dir, final_dir) {
            return Err(VoiceError::Io(io::Error::other(format!(
                "could not activate model ({err}) or restore previous model ({restore_err})"
            ))));
        }
        return Err(err.into());
    }
    if had_previous && let Err(err) = fs::remove_dir_all(backup_dir) {
        tracing::warn!(error = %err, "failed to remove replaced incomplete voice model");
    }
    Ok(())
}

pub fn convert_to_16khz_mono(
    samples: &[f32],
    channels: u16,
    source_rate: u32,
) -> Result<Vec<f32>, VoiceError> {
    if channels == 0
        || source_rate == 0
        || samples.is_empty()
        || !samples.len().is_multiple_of(channels as usize)
    {
        return Err(VoiceError::InvalidAudio);
    }
    let channel_count = channels as usize;
    let frames = samples.len() / channel_count;
    let mut mono = Vec::with_capacity(frames);
    for frame in samples.chunks_exact(channel_count) {
        let sum: f32 = frame
            .iter()
            .map(|sample| if sample.is_finite() { *sample } else { 0.0 })
            .sum();
        mono.push(sum / channel_count as f32);
    }
    if source_rate == TARGET_SAMPLE_RATE {
        return Ok(mono);
    }
    let output_frames = ((frames as u128 * TARGET_SAMPLE_RATE as u128) / source_rate as u128)
        .try_into()
        .map_err(|_| VoiceError::InvalidAudio)?;
    let mut output = Vec::with_capacity(output_frames);
    for index in 0..output_frames {
        let position = index as f64 * source_rate as f64 / TARGET_SAMPLE_RATE as f64;
        let left = position.floor() as usize;
        let right = (left + 1).min(frames - 1);
        let fraction = (position - left as f64) as f32;
        output.push(mono[left] + (mono[right] - mono[left]) * fraction);
    }
    Ok(output)
}

fn capture_limit_samples(sample_rate: u32, channels: u16) -> Result<usize, VoiceError> {
    let sample_count = (sample_rate as usize)
        .checked_mul(channels as usize)
        .and_then(|samples_per_second| samples_per_second.checked_mul(MAX_CAPTURE_SECONDS as usize))
        .ok_or(VoiceError::InvalidAudio)?;
    if sample_count > MAX_CAPTURE_BYTES / std::mem::size_of::<f32>() {
        return Err(VoiceError::InvalidAudio);
    }
    Ok(sample_count)
}

pub struct VoiceCapture {
    stream: Option<cpal::Stream>,
    samples: Arc<Mutex<Vec<f32>>>,
    callback_error: Arc<Mutex<Option<String>>>,
    overflowed: Arc<AtomicBool>,
    recording: Arc<AtomicBool>,
    sample_rate: u32,
    channels: u16,
}

impl VoiceCapture {
    pub fn start() -> Result<Self, VoiceError> {
        let host = cpal::default_host();
        let device = host
            .default_input_device()
            .ok_or_else(|| VoiceError::Microphone("no default input device".into()))?;
        let supported = device
            .default_input_config()
            .map_err(|err| VoiceError::Microphone(err.to_string()))?;
        let sample_rate = supported.sample_rate().0;
        let channels = supported.channels();
        let sample_limit = capture_limit_samples(sample_rate, channels)?;
        let config: cpal::StreamConfig = supported.clone().into();
        let samples = Arc::new(Mutex::new(Vec::new()));
        let callback_error = Arc::new(Mutex::new(None));
        let overflowed = Arc::new(AtomicBool::new(false));
        let recording = Arc::new(AtomicBool::new(true));
        let stream = match supported.sample_format() {
            cpal::SampleFormat::F32 => build_input_stream::<f32, _>(
                &device,
                &config,
                sample_limit,
                samples.clone(),
                callback_error.clone(),
                overflowed.clone(),
                |sample| sample,
            ),
            cpal::SampleFormat::F64 => build_input_stream::<f64, _>(
                &device,
                &config,
                sample_limit,
                samples.clone(),
                callback_error.clone(),
                overflowed.clone(),
                |sample| sample as f32,
            ),
            cpal::SampleFormat::I16 => build_input_stream::<i16, _>(
                &device,
                &config,
                sample_limit,
                samples.clone(),
                callback_error.clone(),
                overflowed.clone(),
                |sample| sample as f32 / i16::MAX as f32,
            ),
            cpal::SampleFormat::U16 => build_input_stream::<u16, _>(
                &device,
                &config,
                sample_limit,
                samples.clone(),
                callback_error.clone(),
                overflowed.clone(),
                |sample| (sample as f32 - 32768.0) / 32768.0,
            ),
            cpal::SampleFormat::I32 => build_input_stream::<i32, _>(
                &device,
                &config,
                sample_limit,
                samples.clone(),
                callback_error.clone(),
                overflowed.clone(),
                |sample| sample as f32 / i32::MAX as f32,
            ),
            cpal::SampleFormat::U32 => build_input_stream::<u32, _>(
                &device,
                &config,
                sample_limit,
                samples.clone(),
                callback_error.clone(),
                overflowed.clone(),
                |sample| (sample as f64 / u32::MAX as f64 * 2.0 - 1.0) as f32,
            ),
            cpal::SampleFormat::I8 => build_input_stream::<i8, _>(
                &device,
                &config,
                sample_limit,
                samples.clone(),
                callback_error.clone(),
                overflowed.clone(),
                |sample| sample as f32 / i8::MAX as f32,
            ),
            cpal::SampleFormat::U8 => build_input_stream::<u8, _>(
                &device,
                &config,
                sample_limit,
                samples.clone(),
                callback_error.clone(),
                overflowed.clone(),
                |sample| (sample as f32 - 128.0) / 128.0,
            ),
            format => {
                return Err(VoiceError::UnsupportedAudioFormat(format!("{format:?}")));
            }
        }
        .map_err(|err| VoiceError::Microphone(err.to_string()))?;
        stream
            .play()
            .map_err(|err| VoiceError::Microphone(err.to_string()))?;
        Ok(Self {
            stream: Some(stream),
            samples,
            callback_error,
            overflowed,
            recording,
            sample_rate,
            channels,
        })
    }

    pub fn input_level(&self) -> f32 {
        let Ok(samples) = self.samples.lock() else {
            return 0.0;
        };
        let window_samples = (self.sample_rate as usize * self.channels as usize / 10).max(1);
        let recent = &samples[samples.len().saturating_sub(window_samples)..];
        rms_level(recent)
    }

    pub fn start_live_transcription(
        &self,
        model: VoiceModel,
        data_dir: PathBuf,
    ) -> Result<tokio::sync::mpsc::UnboundedReceiver<Result<String, String>>, VoiceError> {
        let samples = self.samples.clone();
        let recording = self.recording.clone();
        let sample_rate = self.sample_rate;
        let channels = self.channels;
        let (transcript_tx, transcript_rx) = tokio::sync::mpsc::unbounded_channel();
        std::thread::Builder::new()
            .name("komet-voice-transcriber".into())
            .spawn(move || {
                let recognizer = match get_or_create_recognizer(model, &data_dir) {
                    Ok(recognizer) => recognizer,
                    Err(err) => {
                        let _ = transcript_tx.send(Err(err.to_string()));
                        return;
                    }
                };
                let mut segmenter = SpeechSegmenter::new(sample_rate, channels);
                let mut read_offset = 0;
                loop {
                    let chunk = match samples.lock() {
                        Ok(buffer) => {
                            let chunk = buffer[read_offset..].to_vec();
                            read_offset = buffer.len();
                            chunk
                        }
                        Err(_) => {
                            let _ = transcript_tx.send(Err(
                                "Microphone buffer was poisoned during transcription".into(),
                            ));
                            return;
                        }
                    };
                    for segment in segmenter.push(&chunk) {
                        if let Err(err) = send_live_transcript(
                            &recognizer,
                            &segment,
                            sample_rate,
                            channels,
                            &transcript_tx,
                        ) {
                            let _ = transcript_tx.send(Err(err.to_string()));
                            return;
                        }
                    }
                    if !recording.load(Ordering::Acquire) {
                        for segment in segmenter.finish() {
                            if let Err(err) = send_live_transcript(
                                &recognizer,
                                &segment,
                                sample_rate,
                                channels,
                                &transcript_tx,
                            ) {
                                let _ = transcript_tx.send(Err(err.to_string()));
                                return;
                            }
                        }
                        return;
                    }
                    // Short poll: the segmenter and the decoder run on this
                    // thread, so a long sleep is dead time after each phrase.
                    std::thread::sleep(Duration::from_millis(20));
                }
            })
            .map_err(|err| VoiceError::Worker(err.to_string()))?;
        Ok(transcript_rx)
    }

    pub fn stop(mut self) -> Result<(), VoiceError> {
        drop(self.stream.take());
        self.recording.store(false, Ordering::Release);
        if let Some(err) = self
            .callback_error
            .lock()
            .map_err(|_| VoiceError::CaptureCallback("callback state was poisoned".into()))?
            .take()
        {
            return Err(VoiceError::CaptureCallback(err));
        }
        if self.overflowed.load(Ordering::Relaxed) {
            return Err(VoiceError::RecordingTooLong);
        }
        Ok(())
    }
}

fn rms_level(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    (samples.iter().map(|sample| sample * sample).sum::<f32>() / samples.len() as f32)
        .sqrt()
        .clamp(0.0, 1.0)
}

impl Drop for VoiceCapture {
    fn drop(&mut self) {
        self.recording.store(false, Ordering::Release);
    }
}

struct SpeechSegmenter {
    sample_rate: u32,
    channels: u16,
    frame_samples: usize,
    pending: Vec<f32>,
    segment: Vec<f32>,
    speech_samples: usize,
    silence_samples: usize,
}

impl SpeechSegmenter {
    fn new(sample_rate: u32, channels: u16) -> Self {
        Self {
            sample_rate,
            channels,
            frame_samples: (sample_rate as usize * LIVE_VAD_FRAME_MS as usize / 1000).max(1)
                * channels as usize,
            pending: Vec::new(),
            segment: Vec::new(),
            speech_samples: 0,
            silence_samples: 0,
        }
    }

    fn push(&mut self, samples: &[f32]) -> Vec<Vec<f32>> {
        self.pending.extend_from_slice(samples);
        let mut segments = Vec::new();
        let complete_samples = self.pending.len() / self.frame_samples * self.frame_samples;
        if complete_samples == 0 {
            return segments;
        }
        let complete_frames = self.pending.drain(..complete_samples).collect::<Vec<_>>();
        for frame in complete_frames.chunks_exact(self.frame_samples) {
            if let Some(segment) = self.process_frame(frame) {
                segments.push(segment);
            }
        }
        segments
    }

    fn finish(&mut self) -> Vec<Vec<f32>> {
        let mut segments = Vec::new();
        if !self.pending.is_empty() {
            let frame = std::mem::take(&mut self.pending);
            if let Some(segment) = self.process_frame(&frame) {
                segments.push(segment);
            }
        }
        let min_speech_samples =
            self.sample_rate as usize * LIVE_MIN_SPEECH_MS as usize / 1000 * self.channels as usize;
        if self.speech_samples >= min_speech_samples {
            segments.push(std::mem::take(&mut self.segment));
        } else {
            self.segment.clear();
        }
        self.speech_samples = 0;
        self.silence_samples = 0;
        segments
    }

    fn process_frame(&mut self, frame: &[f32]) -> Option<Vec<f32>> {
        let voiced = frame.iter().map(|sample| sample * sample).sum::<f32>()
            / frame.len().max(1) as f32
            >= LIVE_SPEECH_RMS_THRESHOLD * LIVE_SPEECH_RMS_THRESHOLD;
        if voiced {
            self.segment.extend_from_slice(frame);
            self.speech_samples += frame.len();
            self.silence_samples = 0;
        } else if self.speech_samples > 0 {
            self.segment.extend_from_slice(frame);
            self.silence_samples += frame.len();
        }

        let sample_frame_count = self.segment.len() / self.channels as usize;
        let max_segment_samples = self.sample_rate as usize * LIVE_MAX_SEGMENT_SECONDS as usize;
        let samples_per_frame = self.channels as usize;
        let silence_limit =
            self.sample_rate as usize * LIVE_SILENCE_MS as usize / 1000 * samples_per_frame;
        let min_speech_samples =
            self.sample_rate as usize * LIVE_MIN_SPEECH_MS as usize / 1000 * samples_per_frame;
        if sample_frame_count >= max_segment_samples
            || (self.silence_samples >= silence_limit && self.speech_samples >= min_speech_samples)
        {
            self.speech_samples = 0;
            self.silence_samples = 0;
            return Some(std::mem::take(&mut self.segment));
        }
        None
    }
}

fn build_input_stream<T, F>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    sample_limit: usize,
    samples: Arc<Mutex<Vec<f32>>>,
    callback_error: Arc<Mutex<Option<String>>>,
    overflowed: Arc<AtomicBool>,
    convert: F,
) -> Result<cpal::Stream, cpal::BuildStreamError>
where
    T: cpal::SizedSample + Copy + Send + 'static,
    F: Fn(T) -> f32 + Send + 'static,
{
    let on_error = move |err: cpal::StreamError| {
        if let Ok(mut error) = callback_error.lock() {
            *error = Some(err.to_string());
        }
    };
    device.build_input_stream(
        config,
        move |data: &[T], _| {
            let Ok(mut buffer) = samples.lock() else {
                overflowed.store(true, Ordering::Relaxed);
                return;
            };
            let remaining = sample_limit.saturating_sub(buffer.len());
            if data.len() > remaining {
                overflowed.store(true, Ordering::Relaxed);
            }
            buffer.extend(data.iter().take(remaining).copied().map(&convert));
        },
        on_error,
        None,
    )
}

pub fn transcribe(
    model: VoiceModel,
    data_dir: &Path,
    samples: &[f32],
) -> Result<String, VoiceError> {
    if samples.is_empty()
        || samples.len() > TARGET_SAMPLE_RATE as usize * MAX_CAPTURE_SECONDS as usize
    {
        return Err(VoiceError::InvalidAudio);
    }
    let recognizer = get_or_create_recognizer(model, data_dir)?;
    decode_audio(&recognizer, samples)?.ok_or(VoiceError::EmptyResult)
}

struct CachedRecognizer {
    model: VoiceModel,
    data_dir: PathBuf,
    recognizer: Arc<OfflineRecognizer>,
}

static RECOGNIZER_CACHE: Mutex<Option<CachedRecognizer>> = Mutex::new(None);

fn get_or_create_recognizer(
    model: VoiceModel,
    data_dir: &Path,
) -> Result<Arc<OfflineRecognizer>, VoiceError> {
    if let Ok(guard) = RECOGNIZER_CACHE.lock()
        && let Some(cached) = guard.as_ref()
        && cached.model == model
        && cached.data_dir == data_dir
        && model.is_installed(data_dir)
    {
        return Ok(cached.recognizer.clone());
    }
    let recognizer = Arc::new(create_recognizer(model, data_dir)?);
    if let Ok(mut guard) = RECOGNIZER_CACHE.lock() {
        *guard = Some(CachedRecognizer {
            model,
            data_dir: data_dir.to_path_buf(),
            recognizer: recognizer.clone(),
        });
    }
    Ok(recognizer)
}

fn invalidate_cached_recognizer(model: VoiceModel, data_dir: &Path) {
    if let Ok(mut guard) = RECOGNIZER_CACHE.lock()
        && guard
            .as_ref()
            .is_some_and(|cached| cached.model == model && cached.data_dir == data_dir)
    {
        *guard = None;
    }
}

fn create_recognizer(model: VoiceModel, data_dir: &Path) -> Result<OfflineRecognizer, VoiceError> {
    if !model.is_installed(data_dir) {
        return Err(VoiceError::ModelMissing(model.label()));
    }
    let dir = model.model_dir(data_dir);
    let mut config = OfflineRecognizerConfig::default();
    config.model_config.transducer = OfflineTransducerModelConfig {
        encoder: Some(
            dir.join(match model {
                VoiceModel::ParakeetInt8 => "encoder.int8.onnx",
                VoiceModel::ParakeetFp32 => "encoder.onnx",
            })
            .to_string_lossy()
            .into_owned(),
        ),
        decoder: Some(
            dir.join(match model {
                VoiceModel::ParakeetInt8 => "decoder.int8.onnx",
                VoiceModel::ParakeetFp32 => "decoder.onnx",
            })
            .to_string_lossy()
            .into_owned(),
        ),
        joiner: Some(
            dir.join(match model {
                VoiceModel::ParakeetInt8 => "joiner.int8.onnx",
                VoiceModel::ParakeetFp32 => "joiner.onnx",
            })
            .to_string_lossy()
            .into_owned(),
        ),
    };
    config.model_config.tokens = Some(dir.join("tokens.txt").to_string_lossy().into_owned());
    config.model_config.model_type = Some("nemo_transducer".into());
    // The encoder dominates decode time; one thread left it slower than real
    // time on a normal machine. Use the cores available, capped at 4 (more
    // threads mainly add spin): each dictation phrase is ready sooner.
    config.model_config.num_threads = std::thread::available_parallelism()
        .map(|cores| cores.get().clamp(1, 4) as i32)
        .unwrap_or(1);
    OfflineRecognizer::create(&config).ok_or(VoiceError::RecognizerInit)
}

fn decode_audio(
    recognizer: &OfflineRecognizer,
    samples: &[f32],
) -> Result<Option<String>, VoiceError> {
    let stream = recognizer.create_stream();
    stream.accept_waveform(TARGET_SAMPLE_RATE as i32, samples);
    recognizer.decode(&stream);
    let text = stream
        .get_result()
        .ok_or(VoiceError::EmptyResult)?
        .text
        .trim()
        .to_owned();
    if text.is_empty() {
        return Ok(None);
    }
    Ok(Some(text))
}

fn send_live_transcript(
    recognizer: &OfflineRecognizer,
    raw_samples: &[f32],
    sample_rate: u32,
    channels: u16,
    transcript_tx: &tokio::sync::mpsc::UnboundedSender<Result<String, String>>,
) -> Result<(), VoiceError> {
    let samples = convert_to_16khz_mono(raw_samples, channels, sample_rate)?;
    if samples.is_empty() {
        return Ok(());
    }
    if let Some(text) = decode_audio(recognizer, &samples)? {
        let _ = transcript_tx.send(Ok(text));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn models_have_stable_labels_and_local_paths() {
        assert_eq!(VoiceModel::ParakeetInt8.label(), "Parakeet TDT v3 · int8");
        assert_eq!(VoiceModel::ParakeetFp32.label(), "Parakeet TDT v3 · fp32");
        assert_eq!(
            VoiceModel::ParakeetInt8.model_dir(Path::new("/tmp/komet")),
            Path::new("/tmp/komet/voice/parakeet-tdt-v3-int8")
        );
    }

    #[test]
    fn microphone_meter_reports_rms_and_handles_silence() {
        assert_eq!(rms_level(&[]), 0.0);
        assert_eq!(rms_level(&[0.0, 0.0]), 0.0);
        assert!((rms_level(&[0.5, -0.5]) - 0.5).abs() < f32::EPSILON);
        assert_eq!(rms_level(&[2.0, -2.0]), 1.0);
    }

    #[test]
    fn live_segmenter_emits_speech_after_a_pause_and_flushes_final_words() {
        let mut segmenter = SpeechSegmenter::new(16_000, 1);
        let mut audio = vec![0.0; 3 * 1_600];
        audio.extend(vec![0.1; 4 * 1_600]);
        audio.extend(vec![0.0; 8 * 1_600]);

        let segments = segmenter.push(&audio);
        assert_eq!(segments.len(), 1);
        // Lead-in silence is dropped by `SpeechSegmenter::process_frame`, so
        // the emitted segment holds 0.4s speech + 0.4s pause (LIVE_SILENCE_MS)
        // = 8 × 100ms frames.
        assert_eq!(segments[0].len(), 8 * 1_600);

        let mut final_words = vec![0.1; 4 * 1_600];
        final_words.extend(vec![0.0; 1_600]);
        assert!(segmenter.push(&final_words).is_empty());
        let final_segments = segmenter.finish();
        assert_eq!(final_segments.len(), 1);
        assert_eq!(final_segments[0].len(), final_words.len());
    }

    #[test]
    fn live_segmenter_ignores_short_noise_and_silence() {
        let mut segmenter = SpeechSegmenter::new(16_000, 1);
        let mut audio = vec![0.0; 12 * 1_600];
        audio.extend(vec![0.1; 1_600]);
        audio.extend(vec![0.0; 12 * 1_600]);

        assert!(segmenter.push(&audio).is_empty());
        assert!(segmenter.finish().is_empty());
    }

    #[test]
    fn live_segmenter_flushes_long_continuous_speech_at_max_segment_cap() {
        let mut segmenter = SpeechSegmenter::new(16_000, 1);
        let speech = vec![0.1; (LIVE_MAX_SEGMENT_SECONDS as usize) * 16_000];
        let segments = segmenter.push(&speech);
        assert_eq!(segments.len(), 1);
        assert_eq!(
            segments[0].len(),
            (LIVE_MAX_SEGMENT_SECONDS as usize) * 16_000
        );
    }

    #[test]
    fn installation_requires_every_runtime_file() {
        let dir = tempfile::tempdir().unwrap();
        let model_dir = VoiceModel::ParakeetInt8.model_dir(dir.path());
        std::fs::create_dir_all(&model_dir).unwrap();
        for name in ["encoder.int8.onnx", "decoder.int8.onnx", "joiner.int8.onnx"] {
            std::fs::write(model_dir.join(name), b"model").unwrap();
        }
        assert!(!VoiceModel::ParakeetInt8.is_installed(dir.path()));
        std::fs::write(model_dir.join("tokens.txt"), b"tokens").unwrap();
        assert!(VoiceModel::ParakeetInt8.is_installed(dir.path()));
    }

    #[test]
    fn model_removal_is_scoped_to_the_selected_profile() {
        let data_dir = tempfile::tempdir().unwrap();
        let int8 = VoiceModel::ParakeetInt8.model_dir(data_dir.path());
        let fp32 = VoiceModel::ParakeetFp32.model_dir(data_dir.path());
        std::fs::create_dir_all(&int8).unwrap();
        std::fs::create_dir_all(&fp32).unwrap();
        std::fs::write(int8.join("tokens.txt"), b"int8").unwrap();
        std::fs::write(fp32.join("tokens.txt"), b"fp32").unwrap();

        remove_model(VoiceModel::ParakeetInt8, data_dir.path()).unwrap();

        assert!(!int8.exists());
        assert!(fp32.join("tokens.txt").exists());
    }

    #[test]
    fn cancellation_state_is_reported_before_install_work() {
        let (sender, receiver) = tokio::sync::watch::channel(false);
        assert!(check_cancelled(&receiver).is_ok());
        sender.send(true).unwrap();
        assert!(matches!(
            check_cancelled(&receiver),
            Err(VoiceError::Cancelled)
        ));
    }

    #[test]
    fn archive_paths_and_entries_are_strictly_allowlisted() {
        assert!(archive_entry_is_allowed(
            "sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8/encoder.int8.onnx",
            EntryKind::File
        ));
        assert!(!archive_entry_is_allowed("../escape", EntryKind::File));
        assert!(!archive_entry_is_allowed(
            &format!("{MODEL_ROOT}/../../escape"),
            EntryKind::File
        ));
        assert!(!archive_entry_is_allowed("/absolute", EntryKind::File));
        assert!(!archive_entry_is_allowed(
            "sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8/evil",
            EntryKind::File
        ));
        assert!(!archive_entry_is_allowed(
            "sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8/encoder.int8.onnx",
            EntryKind::Symlink
        ));
    }

    #[test]
    fn int8_archive_metadata_is_accepted_but_not_installed() {
        use bzip2::Compression;
        use bzip2::write::BzEncoder;

        let dir = tempfile::tempdir().unwrap();
        let archive_path = dir.path().join("model.tar.bz2");
        let destination = dir.path().join("staging");
        fs::create_dir(&destination).unwrap();
        let encoder = BzEncoder::new(File::create(&archive_path).unwrap(), Compression::default());
        let mut archive = tar::Builder::new(encoder);

        for (name, payload) in [
            ("README.md", &b"model metadata"[..]),
            ("encoder.int8.onnx", &b"encoder"[..]),
            ("decoder.int8.onnx", &b"decoder"[..]),
            ("joiner.int8.onnx", &b"joiner"[..]),
            ("tokens.txt", &b"tokens"[..]),
            ("test_wavs/sample.wav", &b"sample"[..]),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_size(payload.len() as u64);
            header.set_mode(0o644);
            header.set_path(format!("{MODEL_ROOT}/{name}")).unwrap();
            header.set_cksum();
            archive.append(&header, payload).unwrap();
        }

        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Directory);
        header.set_size(0);
        header.set_mode(0o755);
        header.set_path(format!("{MODEL_ROOT}/test_wavs")).unwrap();
        header.set_cksum();
        archive.append(&header, io::empty()).unwrap();

        archive.into_inner().unwrap().finish().unwrap();

        extract_int8_archive(&archive_path, &destination).unwrap();
        for name in VoiceModel::ParakeetInt8.required_files() {
            assert!(destination.join(name).is_file());
        }
        assert!(!destination.join("README.md").exists());
        assert!(!destination.join("test_wavs").exists());
    }

    #[test]
    fn malicious_archive_path_is_rejected_without_writing_outside_staging() {
        use bzip2::Compression;
        use bzip2::write::BzEncoder;

        let dir = tempfile::tempdir().unwrap();
        let archive_path = dir.path().join("malicious.tar.bz2");
        let destination = dir.path().join("staging");
        fs::create_dir(&destination).unwrap();
        let encoder = BzEncoder::new(File::create(&archive_path).unwrap(), Compression::default());
        let mut archive = tar::Builder::new(encoder);
        let payload = b"escape";
        let mut header = tar::Header::new_gnu();
        header.set_size(payload.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        let traversal_path = format!("{MODEL_ROOT}/../../escape");
        header.as_mut_bytes()[..traversal_path.len()].copy_from_slice(traversal_path.as_bytes());
        header.set_cksum();
        archive.append(&header, &payload[..]).unwrap();
        archive.into_inner().unwrap().finish().unwrap();

        assert!(matches!(
            extract_int8_archive(&archive_path, &destination),
            Err(VoiceError::InvalidArchiveEntry(_))
        ));
        assert!(!dir.path().join("escape").exists());
        assert_eq!(fs::read_dir(&destination).unwrap().count(), 0);
    }

    #[test]
    fn truncated_download_size_and_bad_checksum_are_rejected() {
        let path = Path::new("encoder.onnx");
        let actual = format!("{:x}", Sha256::digest(b"partial"));
        assert!(matches!(
            verify_download_size(7, Some(8)),
            Err(VoiceError::DownloadSizeMismatch)
        ));
        assert!(matches!(
            verify_sha256(path, &actual, "not-the-pinned-checksum"),
            Err(VoiceError::ChecksumMismatch { file }) if file == "encoder.onnx"
        ));
    }

    #[test]
    fn fp32_manifest_is_pinned_to_expected_checksums() {
        assert_eq!(fp32_manifest().len(), 5);
        assert!(fp32_manifest().iter().all(|(_, digest)| digest.len() == 64));
    }

    #[test]
    fn resampling_keeps_exact_one_second_duration() {
        let input = vec![0.25; 48_000];
        let output = convert_to_16khz_mono(&input, 1, 48_000).unwrap();
        assert_eq!(output.len(), 16_000);
        assert!(output.iter().all(|sample| (*sample - 0.25).abs() < 0.001));
    }

    #[test]
    fn stereo_channels_are_downmixed_before_resampling() {
        let input: Vec<f32> = (0..48_000).flat_map(|_| [0.5, -0.5]).collect();
        let output = convert_to_16khz_mono(&input, 2, 48_000).unwrap();
        assert_eq!(output.len(), 16_000);
        assert!(output.iter().all(|sample| sample.abs() < 0.001));
    }

    #[test]
    fn malformed_audio_and_capture_limits_are_rejected() {
        assert!(convert_to_16khz_mono(&[], 1, 48_000).is_err());
        assert!(convert_to_16khz_mono(&[0.0], 0, 48_000).is_err());
        assert!(convert_to_16khz_mono(&[0.0, 0.0, 0.0], 2, 48_000).is_err());
        assert_eq!(capture_limit_samples(48_000, 2).unwrap(), 28_800_000);
        assert!(capture_limit_samples(192_000, 2).is_err());
        assert!(capture_limit_samples(u32::MAX, u16::MAX).is_err());
    }

    #[test]
    fn voice_levels_slide_and_clamp() {
        let mut levels = VoiceLevels::default();
        levels.push(0.5);
        levels.push(1.7);
        levels.push(-0.2);
        assert_eq!(levels.levels().collect::<Vec<_>>(), vec![0.5, 1.0, 0.0]);
        for i in 0..VOICE_LEVEL_BARS + 4 {
            levels.push(i as f32 / 100.0);
        }
        assert_eq!(levels.levels().count(), VOICE_LEVEL_BARS);
        levels.clear();
        assert_eq!(levels.levels().count(), 0);
    }

    #[test]
    fn voice_levels_padded_aligns_newest_on_right() {
        let mut levels = VoiceLevels::default();
        levels.push(0.4);
        levels.push(0.8);
        let padded = levels.padded();
        assert_eq!(padded.len(), VOICE_LEVEL_BARS);
        assert!(padded[..VOICE_LEVEL_BARS - 2].iter().all(|&v| v == 0.0));
        assert_eq!(padded[VOICE_LEVEL_BARS - 2], 0.4);
        assert_eq!(padded[VOICE_LEVEL_BARS - 1], 0.8);
    }

    #[test]
    fn voice_levels_push_rms_reacts_to_normal_speech() {
        let mut levels = VoiceLevels::default();
        levels.push_rms(0.0);
        assert_eq!(levels.levels().last(), Some(0.0));
        // Typical laptop mic speech RMS (~0.025, -32 dB) should clearly lift
        // the bar height rather than staying flat near 0.
        for _ in 0..3 {
            levels.push_rms(0.025);
        }
        let speech = levels.levels().last().unwrap();
        assert!(speech > 0.4, "expected lively speech level, got {speech}");
        // Dropping back to digital silence decays smoothly downward.
        for _ in 0..4 {
            levels.push_rms(0.0);
        }
        assert!(levels.levels().last().unwrap() < speech * 0.2);
    }

    #[test]
    fn voice_limit_counts_down_only_in_the_last_seconds() {
        let early = voice_limit(0);
        assert_eq!(early.remaining_seconds, MAX_CAPTURE_SECONDS);
        assert!(!early.counting_down);
        assert!(!early.warning);

        let countdown = voice_limit(MAX_CAPTURE_SECONDS - VOICE_LIMIT_COUNTDOWN_SECONDS);
        assert!(countdown.counting_down);
        assert!(!countdown.warning);

        let warning = voice_limit(MAX_CAPTURE_SECONDS - VOICE_LIMIT_WARNING_SECONDS);
        assert!(warning.counting_down);
        assert!(warning.warning);

        let over = voice_limit(MAX_CAPTURE_SECONDS + 10);
        assert_eq!(over.remaining_seconds, 0);
        assert!(over.warning);
    }

    #[test]
    fn dictation_phase_aria_labels_match_openbot() {
        assert_eq!(DictationPhase::Idle.aria_label(), "Start local dictation");
        assert_eq!(
            DictationPhase::Recording.aria_label(),
            "Stop dictation and transcribe"
        );
        assert_eq!(
            DictationPhase::Transcribing.aria_label(),
            "Transcribing locally"
        );
    }
}
