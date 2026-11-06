use super::*;
use crate::library::cloud_cache::write_entry;
use std::io::Cursor;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn fixture() -> TestResult<(tempfile::TempDir, PathBuf, TrackSummary)> {
    let temp = tempfile::tempdir()?;
    let media = write_entry(
        &cache_dir_at(temp.path()).join("42"),
        7,
        Quality::Lossless,
        "flac",
        Cursor::new(b"bytes"),
        64,
    )?;
    let summary = serde_json::from_value(serde_json::json!({
        "id": 7, "file_path": "", "file_name": "Offline", "title": "Offline", "duration_ms": 1000,
        "stream": {"format": "flac", "level": Quality::Lossless, "size_bytes": 5}
    }))?;
    Ok((temp, media, summary))
}

#[test]
fn metadata_and_media_are_validated_against_the_exact_owner_and_complete_length() -> TestResult {
    let (temp, media, summary) = fixture()?;
    record(temp.path(), 42, &media, summary.clone())?;
    assert!(lookup(temp.path(), 42, 7, Quality::Lossless).is_some());
    assert!(lookup(temp.path(), 43, 7, Quality::Lossless).is_none());
    let manifest = media.with_extension("offline.json");
    let mut tampered: serde_json::Value = serde_json::from_slice(&std::fs::read(&manifest)?)?;
    tampered["account_id"] = serde_json::json!(43);
    std::fs::write(&manifest, serde_json::to_vec(&tampered)?)?;
    assert!(lookup(temp.path(), 42, 7, Quality::Lossless).is_none());
    record(temp.path(), 42, &media, summary)?;
    std::fs::write(&media, b"cut")?;
    assert!(lookup(temp.path(), 42, 7, Quality::Lossless).is_none());
    Ok(())
}

#[test]
fn oversized_or_truncated_metadata_never_becomes_an_offline_hit() -> TestResult {
    let (temp, media, summary) = fixture()?;
    record(temp.path(), 42, &media, summary)?;
    let manifest = media.with_extension("offline.json");
    std::fs::write(&manifest, vec![b' '; 65_537])?;
    assert!(lookup(temp.path(), 42, 7, Quality::Lossless).is_none());
    std::fs::write(&manifest, b"{\"version\":1,")?;
    assert!(lookup(temp.path(), 42, 7, Quality::Lossless).is_none());
    Ok(())
}

#[test]
fn an_incomplete_declared_length_cannot_replace_good_metadata() -> TestResult {
    let (temp, media, mut summary) = fixture()?;
    record(temp.path(), 42, &media, summary.clone())?;
    let manifest = media.with_extension("offline.json");
    let original = std::fs::read(&manifest)?;
    if let Some(stream) = summary.stream.as_mut() {
        stream.size_bytes = Some(6);
    }
    assert!(record(temp.path(), 42, &media, summary).is_err());
    assert_eq!(std::fs::read(&manifest)?, original);
    assert!(lookup(temp.path(), 42, 7, Quality::Lossless).is_some());
    Ok(())
}
