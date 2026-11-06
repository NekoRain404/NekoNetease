use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::Duration;

use nekonetease_core::entities::cloud::Account;
use nekonetease_net::netease::Client;
use nekonetease_testkit::http::{TestResponse, TestServer};

use crate::cloud::tests::service_for_test;
use crate::cloud::{CloudService, SessionStatus};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn fixture_service(server: &TestServer) -> Result<CloudService, Box<dyn std::error::Error>> {
    let mut service = service_for_test();
    service.client =
        Client::with_test_server(server.base_url().trim_start_matches("http://").parse()?);
    service.status.send_replace(SessionStatus {
        account: Some(Account { id: 42, ..Account::default() }),
        generation: 7,
        ..SessionStatus::default()
    });
    Ok(service)
}

fn playlist_response(name: &str) -> TestResponse {
    TestResponse::ok(
        serde_json::json!({"code":200,"playlist":{"id":500,"name":name,"trackIds":[]}}).to_string(),
    )
}

#[tokio::test]
async fn successful_playlist_writes_refresh_the_detail_through_http() -> TestResult {
    for operation in 0..9 {
        let reads = Arc::new(AtomicUsize::new(0));
        let server_reads = Arc::clone(&reads);
        let server = TestServer::start(move |request| {
            if request.path.contains("/playlist/detail") {
                if server_reads.fetch_add(1, Ordering::AcqRel) == 0 {
                    playlist_response("before")
                } else {
                    playlist_response("after")
                }
            } else {
                TestResponse::ok(r#"{"code":200}"#)
            }
        })?;
        let service = fixture_service(&server)?;
        assert_eq!(service.saved_playlist(500).await?.0.name, "before");
        match operation {
            0 => service.delete_playlists(&[500]).await?,
            1 => service.rename_playlist(500, "after").await?,
            2 => service.update_playlist_description(500, "after").await?,
            3 => service.update_playlist_tags(500, &["流行".to_owned()]).await?,
            4 => service.add_playlist_tracks(500, &[1]).await?,
            5 => service.remove_playlist_tracks(500, &[1]).await?,
            6 => service.reorder_playlist_tracks(500, &[1]).await?,
            7 => service.unsubscribe_playlist(500).await?,
            _ => service.subscribe_playlist(500, false).await?,
        }
        assert_eq!(service.saved_playlist(500).await?.0.name, "after", "operation {operation}");
        assert_eq!(reads.load(Ordering::Acquire), 2);
    }
    Ok(())
}

#[tokio::test]
async fn a_failed_playlist_write_preserves_the_cached_detail() -> TestResult {
    let server = TestServer::start(|request| {
        if request.path.contains("/playlist/detail") {
            playlist_response("before")
        } else {
            TestResponse::status(500).body(r#"{"code":500}"#)
        }
    })?;
    let service = fixture_service(&server)?;
    service.saved_playlist(500).await?;
    assert!(service.rename_playlist(500, "after").await.is_err());
    assert_eq!(service.saved_playlist(500).await?.0.name, "before");
    assert_eq!(server.requests().len(), 2);
    Ok(())
}

#[tokio::test]
async fn a_fetch_started_before_a_write_cannot_refill_the_cache() -> TestResult {
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let started_tx = Mutex::new(Some(started_tx));
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Mutex::new(release_rx);
    let old_server = TestServer::start(move |_| {
        if let Some(sender) = started_tx.lock().unwrap_or_else(PoisonError::into_inner).take() {
            let _ = sender.send(());
        }
        let _ = release_rx
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .recv_timeout(Duration::from_secs(5));
        playlist_response("before")
    })?;
    let service = fixture_service(&old_server)?;
    let fetching_service = service.clone();
    let fetch = tokio::spawn(async move { fetching_service.saved_playlist(500).await });
    tokio::time::timeout(Duration::from_secs(5), started_rx).await??;

    let new_server = TestServer::start(|request| {
        if request.path.contains("/playlist/detail") {
            playlist_response("after")
        } else {
            TestResponse::ok(r#"{"code":200}"#)
        }
    })?;
    let mut writer = service.clone();
    writer.client =
        Client::with_test_server(new_server.base_url().trim_start_matches("http://").parse()?);
    writer.rename_playlist(500, "after").await?;
    release_tx.send(())?;
    assert_eq!(fetch.await??.0.name, "before");
    assert_eq!(writer.saved_playlist(500).await?.0.name, "after");
    assert_eq!(new_server.requests().len(), 2);
    Ok(())
}
