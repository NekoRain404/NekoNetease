//! The cache's own bounds, over a temp root: what a key resolves to, when a lease ends, and what a
//! sweep retires. Downloads here use deterministic local readers and worker gates.

use std::io::Cursor;
use std::path::Path;
use std::time::{Duration, SystemTime};

use tempfile::TempDir;

use super::*;

fn store() -> AppResult<(TempDir, Paths)> {
    let tmp = TempDir::new()?;
    let paths = Paths::rooted_at(tmp.path().to_path_buf());
    paths.create_dirs()?;
    Ok((tmp, paths))
}

fn backdate(path: &Path, age: Duration) -> AppResult<()> {
    File::options().write(true).open(path)?.set_modified(SystemTime::now() - age)?;
    Ok(())
}

fn write(paths: &Paths, song_id: i64, quality: Quality, bytes: &[u8]) -> AppResult<PathBuf> {
    write_entry(&cache_dir(paths), song_id, quality, "mp3", Cursor::new(bytes), ENTRY_MAX_BYTES)
}

#[test]
fn an_entry_is_written_under_its_song_tier_and_format() -> AppResult<()> {
    let (_tmp, paths) = store()?;

    let path = write_entry(
        &cache_dir(&paths),
        7,
        Quality::Lossless,
        "flac",
        Cursor::new(b"bytes"),
        ENTRY_MAX_BYTES,
    )?;

    assert_eq!(path.file_name().and_then(|name| name.to_str()), Some("7-lossless.flac"));
    assert_eq!(std::fs::read(&path)?, b"bytes");
    Ok(())
}

#[test]
fn a_fresh_entry_is_found_under_the_key_that_wrote_it() -> AppResult<()> {
    let (_tmp, paths) = store()?;
    let path = write(&paths, 7, Quality::Exhigh, b"bytes")?;

    assert_eq!(cached_stream(&paths, 7, Quality::Exhigh), Some(path));
    assert_eq!(cached_stream(&paths, 7, Quality::Lossless), None);
    assert_eq!(cached_stream(&paths, 8, Quality::Exhigh), None);
    Ok(())
}

#[test]
fn a_directory_named_like_an_entry_is_not_served() -> AppResult<()> {
    let (_tmp, paths) = store()?;
    std::fs::create_dir_all(cache_dir(&paths).join("7-exhigh.mp3"))?;

    assert_eq!(cached_stream(&paths, 7, Quality::Exhigh), None);
    Ok(())
}

#[test]
fn an_entry_past_its_lease_is_not_served() -> AppResult<()> {
    let (_tmp, paths) = store()?;
    let path = write(&paths, 7, Quality::Exhigh, b"bytes")?;

    backdate(&path, ENTRY_TTL + Duration::from_secs(1))?;

    assert_eq!(cached_stream(&paths, 7, Quality::Exhigh), None);
    Ok(())
}

#[test]
fn the_lease_is_measured_from_the_last_use() -> AppResult<()> {
    let (_tmp, paths) = store()?;
    let path = write(&paths, 7, Quality::Exhigh, b"bytes")?;
    backdate(&path, ENTRY_TTL + Duration::from_secs(1))?;
    assert_eq!(cached_stream(&paths, 7, Quality::Exhigh), None);

    mark_used(&path)?;

    assert_eq!(cached_stream(&paths, 7, Quality::Exhigh), Some(path));
    Ok(())
}

#[test]
fn the_lease_lasts_until_exactly_the_ttl() -> AppResult<()> {
    let (_tmp, paths) = store()?;
    let path = write(&paths, 7, Quality::Exhigh, b"bytes")?;
    let dir = cache_dir(&paths);
    let modified = path.metadata()?.modified()?;

    let just_before = modified + ENTRY_TTL - Duration::from_secs(1);
    assert!(entry_at(&dir, 7, Quality::Exhigh, just_before).is_some());
    assert!(entry_at(&dir, 7, Quality::Exhigh, modified + ENTRY_TTL).is_none());
    Ok(())
}

#[test]
fn a_body_over_the_cap_is_refused_and_leaves_no_entry() -> AppResult<()> {
    let (_tmp, paths) = store()?;
    let dir = cache_dir(&paths);

    let refused = write_entry(&dir, 7, Quality::Exhigh, "mp3", Cursor::new(b"012345678"), 8);

    assert!(matches!(refused, Err(AppError::Validation(_))));
    assert_eq!(std::fs::read_dir(&dir)?.count(), 0);
    Ok(())
}

#[test]
fn a_sweep_retires_expired_entries_and_counts_what_it_freed() -> AppResult<()> {
    let (_tmp, paths) = store()?;
    let expired = write(&paths, 1, Quality::Exhigh, b"1234")?;
    let fresh = write(&paths, 2, Quality::Exhigh, b"12")?;
    backdate(&expired, ENTRY_TTL + Duration::from_secs(1))?;

    let report = sweep_dir(&cache_dir(&paths), SystemTime::now(), u64::MAX, ENTRY_TTL)?;

    assert_eq!(report.removed, 1);
    assert_eq!(report.bytes_freed, 4);
    assert_eq!(report.remaining_bytes, 2);
    assert!(!expired.exists());
    assert!(fresh.exists());
    Ok(())
}

#[test]
fn a_sweep_evicts_the_oldest_entries_until_the_store_fits() -> AppResult<()> {
    let (_tmp, paths) = store()?;
    let oldest = write(&paths, 1, Quality::Exhigh, b"1234")?;
    let middle = write(&paths, 2, Quality::Exhigh, b"1234")?;
    let newest = write(&paths, 3, Quality::Exhigh, b"1234")?;
    backdate(&oldest, Duration::from_hours(3))?;
    backdate(&middle, Duration::from_hours(2))?;
    backdate(&newest, Duration::from_hours(1))?;

    let report = sweep_dir(&cache_dir(&paths), SystemTime::now(), 8, ENTRY_TTL)?;

    assert_eq!(report.removed, 1);
    assert_eq!(report.remaining_bytes, 8);
    assert!(!oldest.exists());
    assert!(middle.exists());
    assert!(newest.exists());
    Ok(())
}

#[test]
fn a_sweep_retires_only_names_it_wrote() -> AppResult<()> {
    let (_tmp, paths) = store()?;
    let foreign = cache_dir(&paths).join("notes.txt");
    std::fs::create_dir_all(cache_dir(&paths))?;
    std::fs::write(&foreign, b"kept")?;
    backdate(&foreign, ENTRY_TTL + Duration::from_secs(1))?;

    let report = sweep_dir(&cache_dir(&paths), SystemTime::now(), 0, ENTRY_TTL)?;

    assert_eq!(report.removed, 0);
    assert_eq!(report.remaining_bytes, 0);
    assert!(foreign.exists());
    Ok(())
}

#[test]
fn a_cache_that_does_not_exist_yet_is_an_empty_sweep() -> AppResult<()> {
    let (_tmp, paths) = store()?;

    assert_eq!(sweep(&paths)?, SweepReport::default());
    Ok(())
}

#[test]
fn a_cache_path_that_is_not_a_directory_is_a_failure() -> AppResult<()> {
    let (_tmp, paths) = store()?;
    std::fs::write(cache_dir(&paths), b"")?;

    assert!(sweep(&paths).is_err());
    Ok(())
}

#[test]
fn a_truncated_download_never_replaces_a_complete_entry() -> AppResult<()> {
    let (_tmp, paths) = store()?;
    let dir = cache_dir(&paths);
    let original = write(&paths, 7, Quality::Exhigh, b"complete")?;
    let result =
        write_entry_checked(&dir, 7, Quality::Exhigh, "mp3", Cursor::new(b"short"), 64, Some(8));
    assert!(result.is_err());
    assert_eq!(std::fs::read(original)?, b"complete");
    Ok(())
}

#[test]
fn a_cancelled_copy_does_not_retry_or_commit_partial_bytes() -> AppResult<()> {
    let (_tmp, paths) = store()?;
    let token = CancellationToken::new();
    token.cancel();
    let result = write_entry_checked(
        &cache_dir(&paths),
        7,
        Quality::Exhigh,
        "mp3",
        CancelledReader { reader: Cursor::new(b"bytes"), cancellation: token },
        64,
        Some(5),
    );
    assert!(result.is_err());
    assert!(cached_stream(&paths, 7, Quality::Exhigh).is_none());
    Ok(())
}

#[test]
fn cancelling_during_the_final_read_preserves_the_complete_entry() -> AppResult<()> {
    struct CancelAtEof {
        bytes: Cursor<Vec<u8>>,
        token: CancellationToken,
    }
    impl Read for CancelAtEof {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let read = self.bytes.read(buffer)?;
            if read == 0 {
                self.token.cancel();
            }
            Ok(read)
        }
    }
    let (_temp, paths) = store()?;
    let dir = cache_dir(&paths);
    let original = write_entry(&dir, 7, Quality::Exhigh, "mp3", Cursor::new(b"complete"), 64)?;
    let token = CancellationToken::new();
    let source = CancelledReader {
        reader: CancelAtEof { bytes: Cursor::new(b"new bytes".to_vec()), token: token.clone() },
        cancellation: token,
    };
    assert!(write_entry_checked(&dir, 7, Quality::Exhigh, "mp3", source, 64, None).is_err());
    assert_eq!(std::fs::read(original)?, b"complete");
    assert_eq!(std::fs::read_dir(&dir)?.count(), 1);
    Ok(())
}

#[tokio::test]
async fn real_cache_workers_are_bounded_and_duplicate_downloads_are_skipped()
-> Result<(), Box<dyn std::error::Error>> {
    let (_tmp, paths) = store()?;
    let downloads = CacheDownloads::default();
    let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut finish = Vec::new();
    let mut workers = Vec::new();
    for song_id in [7, 8] {
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        finish.push(release_tx);
        let started = started_tx.clone();
        let dir = cache_dir(&paths);
        workers.push(
            downloads
                .start(42, song_id, Quality::Exhigh, move || {
                    let _ = started.send(song_id);
                    let _ = release_rx.recv();
                    let _ = write_entry_checked(
                        &dir,
                        song_id,
                        Quality::Exhigh,
                        "mp3",
                        Cursor::new(b"bytes"),
                        64,
                        Some(5),
                    );
                })
                .ok_or("worker was not scheduled")?,
        );
    }
    for _ in 0..2 {
        tokio::time::timeout(Duration::from_secs(3), started_rx.recv())
            .await?
            .ok_or("worker stopped")?;
    }
    // There is no queued worker: a third request cannot run later after a permit frees.
    assert!(downloads.start(42, 9, Quality::Exhigh, || {}).is_none());
    assert!(downloads.start(42, 7, Quality::Exhigh, || {}).is_none());
    for signal in finish {
        signal.send(())?;
    }
    for worker in workers {
        worker.await?;
    }
    assert_eq!(std::fs::read(cache_dir(&paths).join("7-exhigh.mp3"))?, b"bytes");
    assert_eq!(std::fs::read(cache_dir(&paths).join("8-exhigh.mp3"))?, b"bytes");
    assert!(!cache_dir(&paths).join("9-exhigh.mp3").exists());
    Ok(())
}

#[test]
fn the_sweep_removes_only_its_own_orphan_metadata() -> AppResult<()> {
    let temp = tempfile::tempdir()?;
    let account = temp.path().join("42");
    std::fs::create_dir_all(&account)?;
    std::fs::write(account.join("7-lossless.offline.json"), b"orphan")?;
    std::fs::write(account.join("notes.offline.json"), b"unrelated")?;
    std::fs::write(account.join("8-lossless.flac"), b"media")?;
    std::fs::write(account.join("8-lossless.offline.json"), b"live")?;
    let report = sweep_dir(temp.path(), SystemTime::now(), u64::MAX, ENTRY_TTL)?;
    assert!(!account.join("7-lossless.offline.json").exists());
    assert!(account.join("8-lossless.offline.json").exists());
    assert!(account.join("notes.offline.json").exists());
    assert_eq!(report.removed, 1);
    assert_eq!(report.bytes_freed, 6);
    Ok(())
}

#[test]
fn retiring_an_old_format_preserves_metadata_for_the_remaining_format() -> AppResult<()> {
    let temp = tempfile::tempdir()?;
    let stale = temp.path().join("7-lossless.mp3");
    std::fs::write(&stale, b"old")?;
    std::fs::write(temp.path().join("7-lossless.flac"), b"new")?;
    let manifest = temp.path().join("7-lossless.offline.json");
    std::fs::write(&manifest, b"metadata")?;
    let mut report = SweepReport::default();
    assert!(retire(&stale, 3, &mut report));
    assert!(manifest.exists());
    assert!(retire(&temp.path().join("7-lossless.flac"), 3, &mut report));
    assert!(!manifest.exists());
    Ok(())
}

fn write_offline(
    paths: &Paths,
    song_id: i64,
) -> Result<(PathBuf, PathBuf), Box<dyn std::error::Error>> {
    let media = write_entry(
        &cache_dir(paths).join("42"),
        song_id,
        Quality::Lossless,
        "mp3",
        Cursor::new(b"bytes"),
        64,
    )?;
    let summary = serde_json::from_value(serde_json::json!({
        "id": song_id, "file_path": "", "file_name": "Offline", "title": "Offline",
        "duration_ms": 1000,
        "stream": {"format": "mp3", "level": Quality::Lossless, "size_bytes": 5}
    }))?;
    offline::record(&paths.data_dir, 42, &media, summary)?;
    let manifest = media.with_extension("offline.json");
    assert!(offline::lookup(&paths.data_dir, 42, song_id, Quality::Lossless).is_some());
    Ok((media, manifest))
}

#[test]
fn the_budget_counts_valid_manifests_and_preserves_every_entry_that_fits()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp, paths) = store()?;
    let (old, old_manifest) = write_offline(&paths, 7)?;
    let (new, new_manifest) = write_offline(&paths, 8)?;
    backdate(&old, Duration::from_hours(2))?;
    backdate(&new, Duration::from_hours(1))?;
    let old_bytes = old.metadata()?.len() + old_manifest.metadata()?.len();
    let new_bytes = new.metadata()?.len() + new_manifest.metadata()?.len();
    let dir = cache_dir(&paths);

    let exact = sweep_dir(&dir, SystemTime::now(), old_bytes + new_bytes, ENTRY_TTL)?;
    assert_eq!(exact.removed, 0);
    assert_eq!(exact.bytes_freed, 0);
    assert_eq!(exact.remaining_bytes, old_bytes + new_bytes);
    for song_id in [7, 8] {
        assert!(offline::lookup(&paths.data_dir, 42, song_id, Quality::Lossless).is_some());
    }

    let trimmed = sweep_dir(&dir, SystemTime::now(), old_bytes + new_bytes - 1, ENTRY_TTL)?;
    assert_eq!(trimmed.removed, 2);
    assert_eq!(trimmed.bytes_freed, old_bytes);
    assert_eq!(trimmed.remaining_bytes, new_bytes);
    assert!(!old.exists());
    assert!(!old_manifest.exists());
    assert!(offline::lookup(&paths.data_dir, 42, 8, Quality::Lossless).is_some());
    assert_eq!(new.metadata()?.len() + new_manifest.metadata()?.len(), trimmed.remaining_bytes);
    Ok(())
}

#[test]
fn expiration_counts_the_media_and_manifest_bytes_it_really_removes()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp, paths) = store()?;
    let (media, manifest) = write_offline(&paths, 7)?;
    let bytes = media.metadata()?.len() + manifest.metadata()?.len();
    backdate(&media, ENTRY_TTL + Duration::from_secs(1))?;

    let report = sweep_dir(&cache_dir(&paths), SystemTime::now(), u64::MAX, ENTRY_TTL)?;
    assert_eq!(report.removed, 2);
    assert_eq!(report.bytes_freed, bytes);
    assert_eq!(report.remaining_bytes, 0);
    assert!(!media.exists());
    assert!(!manifest.exists());
    Ok(())
}

#[test]
fn shared_metadata_is_counted_once_and_survives_until_the_last_format_is_evicted()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp, paths) = store()?;
    let (old, manifest) = write_offline(&paths, 7)?;
    let other_format = write_entry(
        &cache_dir(&paths).join("42"),
        7,
        Quality::Lossless,
        "flac",
        Cursor::new(b"bytes"),
        64,
    )?;
    backdate(&old, Duration::from_hours(2))?;
    backdate(&other_format, Duration::from_hours(1))?;
    let retained_bytes = other_format.metadata()?.len() + manifest.metadata()?.len();

    let first = sweep_dir(&cache_dir(&paths), SystemTime::now(), retained_bytes, ENTRY_TTL)?;
    assert_eq!(first.removed, 1);
    assert_eq!(first.bytes_freed, 5);
    assert_eq!(first.remaining_bytes, retained_bytes);
    assert!(!old.exists());
    assert!(offline::lookup(&paths.data_dir, 42, 7, Quality::Lossless).is_some());

    let second = sweep_dir(&cache_dir(&paths), SystemTime::now(), 0, ENTRY_TTL)?;
    assert_eq!(second.removed, 2);
    assert_eq!(second.bytes_freed, retained_bytes);
    assert_eq!(second.remaining_bytes, 0);
    assert!(!other_format.exists());
    assert!(!manifest.exists());
    Ok(())
}

struct LateLength {
    bytes: Cursor<Vec<u8>>,
    complete_length: u64,
}
impl Read for LateLength {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.bytes.read(buffer)
    }
}
impl ByteLength for LateLength {
    fn byte_length(&self) -> Option<u64> {
        (self.bytes.position() > 0).then_some(self.complete_length)
    }
}

#[test]
fn a_length_learned_after_the_initial_range_is_checked_before_publication() -> AppResult<()> {
    let (_temp, paths) = store()?;
    let reader = CompleteReader {
        reader: LateLength { bytes: Cursor::new(b"short".to_vec()), complete_length: 9 },
        ticket_size: None,
        copied: 0,
    };
    assert!(
        write_entry_checked(&cache_dir(&paths), 7, Quality::Exhigh, "mp3", reader, 64, None)
            .is_err()
    );
    assert!(cached_stream(&paths, 7, Quality::Exhigh).is_none());
    Ok(())
}

#[test]
fn the_final_length_must_match_both_the_reader_and_the_ticket() -> AppResult<()> {
    let (_temp, paths) = store()?;
    for (known, ticket, succeeds) in [(5, 5, true), (6, 5, false), (5, 6, false)] {
        let reader = CompleteReader {
            reader: LateLength { bytes: Cursor::new(b"bytes".to_vec()), complete_length: known },
            ticket_size: Some(ticket),
            copied: 0,
        };
        assert_eq!(
            write_entry_checked(&cache_dir(&paths), 7, Quality::Exhigh, "mp3", reader, 64, None)
                .is_ok(),
            succeeds
        );
    }
    assert_eq!(std::fs::read(cache_dir(&paths).join("7-exhigh.mp3"))?, b"bytes");
    Ok(())
}
