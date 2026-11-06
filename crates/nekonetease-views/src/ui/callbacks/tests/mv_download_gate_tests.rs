use super::{DownloadGate, PlaybackRequests};
use std::sync::atomic::Ordering;

#[test]
fn closing_retires_pending_play_and_quality_even_if_the_same_detail_stays_open() {
    let requests = PlaybackRequests::default();
    let pending_play = requests.begin_play();
    let pending_quality = requests.stream.fetch_add(1, Ordering::Relaxed) + 1;
    requests.retire();
    assert_ne!(requests.play.load(Ordering::Relaxed), pending_play);
    assert_ne!(requests.stream.load(Ordering::Relaxed), pending_quality);

    let retry_play = requests.begin_play();
    assert_eq!(requests.play.load(Ordering::Relaxed), retry_play);
    assert_ne!(retry_play, pending_play);
}

#[test]
fn replay_retires_old_quality_but_new_tier_picks_do_not_cancel_pending_play() {
    let requests = PlaybackRequests::default();
    requests.begin_play();
    let old_quality = requests.stream.fetch_add(1, Ordering::Relaxed) + 1;

    let replay = requests.begin_play();
    assert_ne!(requests.stream.load(Ordering::Relaxed), old_quality);
    assert_eq!(requests.play.load(Ordering::Relaxed), replay);

    requests.stream.fetch_add(1, Ordering::Relaxed);
    assert_eq!(requests.play.load(Ordering::Relaxed), replay, "tier picks do not cancel Play");
}

#[test]
fn an_active_explicit_save_rejects_more_clicks_without_queuing_them() {
    let downloads = DownloadGate::default();
    let other_detail = downloads.clone();
    let active = downloads.try_start();
    assert!(active.is_some());
    for _ in 0..100 {
        assert!(other_detail.try_start().is_none());
    }
    drop(active);
    let next = other_detail.try_start();
    assert!(next.is_some());
    assert!(downloads.try_start().is_none());
    drop(next);
    assert!(downloads.try_start().is_some());
}

#[test]
fn a_failed_save_releases_the_shared_slot_for_retry() {
    let downloads = DownloadGate::default();
    let failed_save = || -> Result<(), &'static str> {
        let _permit = downloads.try_start().ok_or("busy")?;
        Err("download failed")
    };
    assert_eq!(failed_save(), Err("download failed"));
    assert!(downloads.try_start().is_some());
}
