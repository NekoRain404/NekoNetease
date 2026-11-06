//! A bounded on-disk cache for cloud streams the signed-in account may already play.
//!
//! Nothing here grants access to anything: the ticket a download starts from is the same one
//! playback would open, and a listener who may stream a track may keep a copy of that stream on
//! their own disk for offline listening. The cache never stores a trial: the endpoint's own
//! `trial` flag says the bytes are a preview excerpt, so caching one would replay a fragment as
//! the whole track, and would be the one case where the copy is not what the account could stream.
//!
//! Entries live under [`CACHE_DIR`] in the data root because core's `Paths` names no cache
//! directory and the filesystem is the whole index: no table, no reference sweep, no second source
//! of truth to reconcile when an unlink fails.

use std::collections::HashSet;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use nekonetease_core::config::Paths;
use nekonetease_core::entities::cloud::{Quality, StreamTicket};
use nekonetease_core::error::{AppError, AppResult, describe};
use nekonetease_core::utils::atomic_file::write_with_sync;
use nekonetease_net::services::net::range_reader::RangeReader;
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;

/// The cache's share of the disk. Two gigabytes is roughly a hundred lossless albums' worth of
/// tracks, or a day of high-bitrate streaming, which is the window an offline cache has to cover;
/// beyond it the user is better served by a smaller store than by a player quietly claiming tens of
/// gigabytes.
pub const CACHE_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// No single track may take more than a quarter of the budget. A real lossless track is tens of
/// megabytes, so this never refuses one, while a server that answers with an unbounded body cannot
/// fill the cache with one response.
pub const ENTRY_MAX_BYTES: u64 = CACHE_MAX_BYTES / 4;

/// A month from the last use. The bytes themselves never go stale — a streamed master does not
/// change under the same ticket — so this is purely a disk budget: it lets a track the listener
/// returns to repeatedly stay cached while anything untouched for a month surrenders its space.
pub const ENTRY_TTL: Duration = Duration::from_hours(30 * 24);

const CACHE_DIR: &str = "cloud-cache";

const CACHE_EXTENSIONS: [&str; 4] = ["flac", "aac", "m4a", "mp3"];

/// What one sweep did, for the caller's log line.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SweepReport {
    pub removed: u32,
    pub bytes_freed: u64,
    pub remaining_bytes: u64,
    pub failed: u32,
}

pub fn cache_dir(paths: &Paths) -> PathBuf {
    cache_dir_at(&paths.data_dir)
}

/// The same directory reached from the data root, for a caller that holds one instead of `Paths`.
pub fn cache_dir_at(data_dir: &Path) -> PathBuf {
    data_dir.join(CACHE_DIR)
}

/// The fresh entry for this song and tier, if one exists.
///
/// The extension is not part of the key, so every extension the writer can produce is tried rather
/// than trusting a format the caller would have to carry here as well.
pub fn cached_stream(paths: &Paths, song_id: i64, quality: Quality) -> Option<PathBuf> {
    cached_stream_at(&paths.data_dir, song_id, quality)
}

/// [`cached_stream`] against a root the caller already holds.
pub fn cached_stream_at(data_dir: &Path, song_id: i64, quality: Quality) -> Option<PathBuf> {
    entry_at(&cache_dir_at(data_dir), song_id, quality, SystemTime::now())
}

/// Extends an entry's lease. Freshness is measured from the last use rather than from the
/// download, or a track kept in rotation would expire a month after it was first heard.
pub fn mark_used(path: &Path) -> AppResult<()> {
    File::options().write(true).open(path)?.set_modified(SystemTime::now())?;
    Ok(())
}

/// Opportunistic downloads have no waiting queue. A permit stays inside the blocking worker,
/// including when an async caller is cancelled, so the actual copies remain bounded.
#[derive(Clone, Default)]
pub struct CacheDownloads {
    active: Arc<Mutex<HashSet<(i64, i64, String)>>>,
    trim: Arc<Mutex<()>>,
}

struct DownloadPermit {
    active: Arc<Mutex<HashSet<(i64, i64, String)>>>,
    key: (i64, i64, String),
}

impl Drop for DownloadPermit {
    fn drop(&mut self) {
        self.active.lock().remove(&self.key);
    }
}

impl CacheDownloads {
    fn reserve(&self, account_id: i64, song_id: i64, quality: Quality) -> Option<DownloadPermit> {
        let key = (account_id, song_id, quality.level().to_owned());
        let mut active = self.active.lock();
        if active.len() >= 2 || !active.insert(key.clone()) {
            return None;
        }
        Some(DownloadPermit { active: self.active.clone(), key })
    }

    fn start(
        &self,
        account_id: i64,
        song_id: i64,
        quality: Quality,
        work: impl FnOnce() + Send + 'static,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let permit = self.reserve(account_id, song_id, quality)?;
        Some(tokio::task::spawn_blocking(move || {
            let _permit = permit;
            work();
        }))
    }

    pub(crate) fn schedule(
        &self,
        data_dir: PathBuf,
        account_id: i64,
        ticket: StreamTicket,
        summary: nekonetease_core::entities::track::TrackSummary,
        cancellation: CancellationToken,
    ) {
        if ticket.trial
            || ticket.restriction.is_some()
            || ticket.url.is_empty()
            || ticket.size.is_some_and(|size| size > ENTRY_MAX_BYTES)
        {
            return;
        }
        let quality = summary.stream.as_ref().map_or(Quality::default(), |stream| stream.level);
        let trim = self.trim.clone();
        let _worker = self.start(account_id, ticket.song_id, quality, move || {
            if cancellation.is_cancelled() {
                return;
            }
            let result = (|| {
                // An authorized legacy cache hit can be enrolled without downloading it again.
                let legacy = cached_stream_at(&data_dir, ticket.song_id, quality)
                    .and_then(|path| File::open(path).ok());
                let (reader, expected): (Box<dyn Read>, Option<u64>) = if let Some(file) = legacy {
                    let length = file.metadata()?.len();
                    (Box::new(file), Some(length))
                } else {
                    let reader = RangeReader::open(&ticket.url)
                        .map_err(|error| AppError::network("Cloud cache download failed", error))?;
                    let length = reader.byte_len().or(ticket.size);
                    (
                        Box::new(CompleteReader { reader, ticket_size: ticket.size, copied: 0 }),
                        length,
                    )
                };
                if expected.zip(ticket.size).is_some_and(|(actual, expected)| actual != expected) {
                    return Err(AppError::Validation(
                        "cloud cache length disagrees with the ticket".into(),
                    ));
                }
                let path = write_entry_checked(
                    &cache_dir_at(&data_dir).join(account_id.to_string()),
                    ticket.song_id,
                    quality,
                    &ticket.format,
                    CancelledReader { reader, cancellation: cancellation.clone() },
                    ENTRY_MAX_BYTES,
                    expected,
                )?;
                if cancellation.is_cancelled() {
                    return Ok(());
                }
                offline::record(&data_dir, account_id, &path, summary)?;
                let _trim = trim.lock();
                sweep_dir(&cache_dir_at(&data_dir), SystemTime::now(), CACHE_MAX_BYTES, ENTRY_TTL)?;
                Ok::<_, AppError>(())
            })();
            if let Err(error) = result {
                log::debug!("Cloud stream cache skipped: {}", describe(&error));
            }
        });
    }
}

/// A range response may learn its complete length only on a later chunk. Validate at real
/// EOF, before atomic publication, rather than trusting only the initial length snapshot.
trait ByteLength: Read {
    fn byte_length(&self) -> Option<u64>;
}
impl ByteLength for RangeReader {
    fn byte_length(&self) -> Option<u64> {
        self.byte_len()
    }
}
struct CompleteReader<R> {
    reader: R,
    ticket_size: Option<u64>,
    copied: u64,
}
impl<R: ByteLength> Read for CompleteReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let count = self.reader.read(buffer)?;
        self.copied = self.copied.saturating_add(count as u64);
        if count == 0
            && !buffer.is_empty()
            && [self.reader.byte_length(), self.ticket_size]
                .into_iter()
                .flatten()
                .any(|length| length != self.copied)
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "cloud cache response length changed or was incomplete",
            ));
        }
        Ok(count)
    }
}

struct CancelledReader<R> {
    reader: R,
    cancellation: CancellationToken,
}

impl<R: Read> Read for CancelledReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if self.cancellation.is_cancelled() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                "cache cancelled",
            ));
        }
        let read = self.reader.read(buffer)?;
        // A blocking EOF read may return after account cancellation. Refuse publication even
        // when the copy loop would otherwise accept that EOF as successful completion.
        if self.cancellation.is_cancelled() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                "cache cancelled",
            ));
        }
        Ok(read)
    }
}

/// Streams `source` into an atomically written entry.
///
/// Separate from [`cache_stream`] so the copy and its cap are testable without a socket, and so the
/// blocking half stays one function with no async in it. `max_bytes` is [`ENTRY_MAX_BYTES`] in
/// production and a smaller number only in a test.
pub fn write_entry(
    dir: &Path,
    song_id: i64,
    quality: Quality,
    format: &str,
    source: impl Read,
    max_bytes: u64,
) -> AppResult<PathBuf> {
    write_entry_checked(dir, song_id, quality, format, source, max_bytes, None)
}

fn write_entry_checked(
    dir: &Path,
    song_id: i64,
    quality: Quality,
    format: &str,
    source: impl Read,
    max_bytes: u64,
    expected_bytes: Option<u64>,
) -> AppResult<PathBuf> {
    let path = dir.join(entry_name(song_id, quality, extension_for(format)));
    let mut source = source.take(max_bytes + 1);
    write_with_sync(&path, |writer| {
        let written = std::io::copy(&mut source, writer)?;
        if written == 0 || expected_bytes.is_some_and(|expected| expected != written) {
            return Err(AppError::Validation("cloud cache response was incomplete".into()));
        }
        if written > max_bytes {
            return Err(AppError::Validation(format!(
                "cloud cache entry exceeded {max_bytes} bytes"
            )));
        }
        Ok(())
    })?;
    Ok(path)
}

/// One pass over the cache: expired entries first, then the oldest survivors until the store fits.
pub fn sweep(paths: &Paths) -> AppResult<SweepReport> {
    sweep_dir(&cache_dir(paths), SystemTime::now(), CACHE_MAX_BYTES, ENTRY_TTL)
}

fn entry_at(dir: &Path, song_id: i64, quality: Quality, now: SystemTime) -> Option<PathBuf> {
    CACHE_EXTENSIONS.iter().find_map(|extension| {
        let path = dir.join(entry_name(song_id, quality, extension));
        is_fresh(&path, now).then_some(path)
    })
}

fn is_fresh(path: &Path, now: SystemTime) -> bool {
    let Ok(metadata) = path.metadata() else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    let Ok(modified) = metadata.modified() else {
        return false;
    };
    // A timestamp ahead of the clock is a file this process cannot have aged; treating it as fresh
    // keeps a clock correction from deleting the cache wholesale.
    now.duration_since(modified).map_or(true, |age| age < ENTRY_TTL)
}

fn entry_name(song_id: i64, quality: Quality, extension: &str) -> String {
    format!("{song_id}-{}.{extension}", quality.level())
}

/// Parses back only the names [`entry_name`] writes, so the sweep can never retire a file it did
/// not put there.
fn parse_entry_name(name: &str) -> Option<Quality> {
    let (id, rest) = name.split_once('-')?;
    id.parse::<i64>().ok().filter(|id| *id > 0)?;
    let (level, extension) = rest.split_once('.')?;
    if !CACHE_EXTENSIONS.contains(&extension) {
        return None;
    }
    match level {
        "standard" | "higher" | "exhigh" | "lossless" | "hires" => Some(Quality::from_level(level)),
        _ => None,
    }
}

fn extension_for(format: &str) -> &'static str {
    match format.to_ascii_lowercase().as_str() {
        "flac" => "flac",
        "aac" => "aac",
        "m4a" => "m4a",
        _ => "mp3",
    }
}

/// `max_bytes` and `ttl` are arguments rather than the constants so a test can drive the cap and
/// the clock without touching the real store's numbers.
fn sweep_dir(dir: &Path, now: SystemTime, max_bytes: u64, ttl: Duration) -> AppResult<SweepReport> {
    if !dir.exists() {
        return Ok(SweepReport::default());
    }

    let mut report = SweepReport::default();
    let mut live = Vec::new();
    let mut manifests = Vec::new();
    // Bytes an expired entry still holds: a removal that failed has to stay in the accounting, or
    // the store reads smaller than it is and the next pass has the same budget to spend again.
    let mut stuck_bytes = 0;
    let mut entries = std::fs::read_dir(dir)?.collect::<Result<Vec<_>, _>>()?;
    let account_dirs: Vec<_> = entries
        .iter()
        .filter_map(|entry| {
            let name = entry.file_name();
            (name.to_str().and_then(|name| name.parse::<u64>().ok()).is_some()
                && entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .then(|| entry.path())
        })
        .collect();
    for account_dir in account_dirs {
        entries.extend(std::fs::read_dir(account_dir)?.collect::<Result<Vec<_>, _>>()?);
    }
    for entry in entries {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if let Some(stem) = name.strip_suffix(".offline.json") {
            // Inspect after expired media has retired its sidecar, independently of the
            // directory iteration order. Only account for names this cache itself produces.
            if parse_entry_name(&format!("{stem}.mp3")).is_some() {
                manifests.push(entry.path());
            }
            continue;
        }
        if parse_entry_name(&name).is_none() {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            report.failed += 1;
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let path = entry.path();
        if now.duration_since(modified).is_ok_and(|age| age >= ttl) {
            if !retire(&path, metadata.len(), &mut report) {
                stuck_bytes += metadata.len();
            }
        } else {
            live.push((path, metadata.len(), modified));
        }
    }

    let mut total: u64 = live.iter().map(|(_, len, _)| *len).sum();
    for path in manifests {
        let Ok(metadata) = path.metadata() else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        if has_cached_format(&path.with_extension("")) {
            // Metadata shares the media's lease and eviction, but consumes its own disk bytes.
            // Counting each manifest once also handles multiple formats under the same key.
            total += metadata.len();
        } else if !retire(&path, metadata.len(), &mut report) {
            stuck_bytes += metadata.len();
        }
    }
    if total > max_bytes {
        live.sort_by_key(|(_, _, modified)| *modified);
        for (path, len, _) in &live {
            if total <= max_bytes {
                break;
            }
            let freed_before = report.bytes_freed;
            if retire(path, *len, &mut report) {
                total = total.saturating_sub(report.bytes_freed - freed_before);
            }
        }
    }
    report.remaining_bytes = total + stuck_bytes;
    Ok(report)
}

/// Both media and manifests share a stem ("7-lossless"). The manifest caller removes
/// ".json" first; removing its remaining ".offline" or a media extension gives that stem.
fn has_cached_format(path: &Path) -> bool {
    CACHE_EXTENSIONS.iter().any(|extension| path.with_extension(extension).is_file())
}

fn retire(path: &Path, len: u64, report: &mut SweepReport) -> bool {
    match std::fs::remove_file(path) {
        Ok(()) => {
            report.removed += 1;
            report.bytes_freed += len;
            // A format change can leave another valid file for the same song/tier. Its
            // metadata shares the key and must survive retirement of the old format.
            if path.file_name().and_then(|name| name.to_str()).and_then(parse_entry_name).is_some()
                && !has_cached_format(path)
            {
                let manifest = path.with_extension("offline.json");
                if let Ok(metadata) = manifest.metadata()
                    && metadata.is_file()
                {
                    retire(&manifest, metadata.len(), report);
                }
            }
            true
        }
        Err(error) => {
            log::warn!("Could not retire {}: {}", path.display(), describe(&error));
            report.failed += 1;
            false
        }
    }
}

#[path = "cloud_cache_offline.rs"]
pub(crate) mod offline;

#[cfg(test)]
#[path = "tests/cloud_cache_tests.rs"]
mod tests;
