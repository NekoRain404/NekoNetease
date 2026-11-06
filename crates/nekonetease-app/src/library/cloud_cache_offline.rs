//! Cache metadata contains playback information, never cookies or expiring stream URLs.

use std::io::Read;
use std::path::{Path, PathBuf};

use nekonetease_core::entities::cloud::Quality;
use nekonetease_core::entities::track::TrackSummary;
use nekonetease_core::error::{AppError, AppResult};
use nekonetease_core::utils::atomic_file::write_with_sync;
use serde::{Deserialize, Serialize};

use super::{CACHE_EXTENSIONS, cache_dir_at, entry_name, is_fresh};

#[derive(Serialize, Deserialize)]
struct Metadata {
    version: u8,
    account_id: i64,
    byte_len: u64,
    summary: TrackSummary,
}

pub(crate) fn record(
    data_dir: &Path,
    account_id: i64,
    media: &Path,
    summary: TrackSummary,
) -> AppResult<()> {
    if account_id < 0
        || summary.id <= 0
        || !summary.file_path.is_empty()
        || summary.stream.is_none()
    {
        return Err(AppError::Validation("invalid offline cache metadata".into()));
    }
    let expected_dir = cache_dir_at(data_dir).join(account_id.to_string());
    if media.parent() != Some(expected_dir.as_path()) {
        return Err(AppError::Validation("invalid offline cache location".into()));
    }
    let byte_len = media.metadata()?.len();
    if byte_len == 0
        || summary
            .stream
            .as_ref()
            .and_then(|stream| stream.size_bytes)
            .is_some_and(|expected| expected != byte_len)
    {
        return Err(AppError::Validation("offline cache length is incomplete".into()));
    }
    let metadata = Metadata { version: 1, account_id, byte_len, summary };
    let bytes = serde_json::to_vec(&metadata)
        .map_err(|error| AppError::io("offline cache metadata", error))?;
    if bytes.len() > 65_536 {
        return Err(AppError::Validation("offline cache metadata is too large".into()));
    }
    write_with_sync(&media.with_extension("offline.json"), |writer| {
        std::io::Write::write_all(writer, &bytes)?;
        Ok(())
    })
}

pub(crate) fn lookup(
    data_dir: &Path,
    account_id: i64,
    song_id: i64,
    quality: Quality,
) -> Option<(PathBuf, TrackSummary)> {
    if account_id < 0 || song_id <= 0 {
        return None;
    }
    let dir = cache_dir_at(data_dir).join(account_id.to_string());
    let manifest = dir.join(entry_name(song_id, quality, "offline.json"));
    let mut bytes = Vec::new();
    std::fs::File::open(manifest).ok()?.take(65_537).read_to_end(&mut bytes).ok()?;
    if bytes.len() > 65_536 {
        return None;
    }
    let metadata: Metadata = serde_json::from_slice(&bytes).ok()?;
    if metadata.version != 1
        || metadata.account_id != account_id
        || metadata.summary.id != song_id
        || !metadata.summary.file_path.is_empty()
        || metadata.byte_len == 0
        || metadata.summary.stream.as_ref()?.level != quality
        || metadata
            .summary
            .stream
            .as_ref()?
            .size_bytes
            .is_some_and(|expected| expected != metadata.byte_len)
    {
        return None;
    }
    let media = CACHE_EXTENSIONS.iter().find_map(|extension| {
        let path = dir.join(entry_name(song_id, quality, extension));
        (is_fresh(&path, std::time::SystemTime::now())
            && path.metadata().is_ok_and(|info| info.len() == metadata.byte_len))
        .then_some(path)
    })?;
    Some((media, metadata.summary))
}

#[cfg(test)]
#[path = "tests/cloud_cache_offline_tests.rs"]
mod tests;
