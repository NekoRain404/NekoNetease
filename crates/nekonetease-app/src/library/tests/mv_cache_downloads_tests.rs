use std::time::Duration;

use nekonetease_testkit::http::{TestResponse, TestServer};

use super::*;

#[test]
fn cancelling_during_eof_cannot_commit_an_entry() -> Result<(), Box<dyn std::error::Error>> {
    struct CancelAtEof {
        bytes: std::io::Cursor<Vec<u8>>,
        token: CancellationToken,
    }

    impl Read for CancelAtEof {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let read = self.bytes.read(buffer)?;
            if read == 0 {
                self.token.cancel();
            }
            Ok(read)
        }
    }

    let temp = tempfile::tempdir()?;
    let entry = temp.path().join("7-1080.mp4");
    std::fs::write(&entry, b"previous complete video")?;
    let token = CancellationToken::new();
    let reader = CancelledReader {
        reader: CancelAtEof {
            bytes: std::io::Cursor::new(b"new video".to_vec()),
            token: token.clone(),
        },
        token,
    };
    let result = super::super::write_capped_validated(&entry, reader, 1024, |source| {
        source.ensure_active()?;
        Ok(None)
    });
    assert!(result.is_err());
    assert_eq!(std::fs::read(&entry)?, b"previous complete video");
    assert_eq!(std::fs::read_dir(temp.path())?.count(), 1);
    Ok(())
}

#[tokio::test]
async fn a_running_copy_keeps_its_slot_until_cancellation_really_finishes()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let paths = Paths::rooted_at(temp.path().to_path_buf());
    let (started, ready) = tokio::sync::oneshot::channel();
    let (release, gate) = std::sync::mpsc::channel();
    let started = Mutex::new(Some(started));
    let gate = Mutex::new(Some(gate));
    let server = TestServer::start(move |_| {
        if let Some(started) = started.lock().take() {
            let _ = started.send(());
        }
        if let Some(gate) = gate.lock().take() {
            let _ = gate.recv_timeout(Duration::from_secs(5));
        }
        TestResponse::ok(b"complete video".to_vec())
    })?;
    let downloads = CacheDownloads::default();
    let account = CancellationToken::new();
    let runtime = Handle::current();
    let first = downloads
        .start(&runtime, &paths, 7, 1080, server.base_url(), &account)
        .ok_or("first copy was unexpectedly skipped")?;
    tokio::time::timeout(Duration::from_secs(5), ready).await??;

    first.abort();
    assert!(downloads.start(&runtime, &paths, 8, 720, server.base_url(), &account).is_none());
    downloads.cancel();
    assert!(downloads.start(&runtime, &paths, 9, 720, server.base_url(), &account).is_none());
    release.send(())?;
    assert!(first.await?.is_err());
    assert_eq!(super::super::cached_video(&paths, 7, 1080), None);

    let next = downloads
        .start(&runtime, &paths, 8, 720, server.base_url(), &account)
        .ok_or("the finished copy did not release its slot")?;
    let saved = next.await??.ok_or("the complete video was skipped")?;
    assert_eq!(std::fs::read(saved)?, b"complete video");
    Ok(())
}
