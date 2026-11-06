//! Opportunistic video caching has one real worker and no waiting queue.

use std::io::{self, Read};
use std::path::PathBuf;
use std::sync::Arc;

use nekonetease_core::config::Paths;
use nekonetease_core::error::AppResult;
use parking_lot::Mutex;
use tokio::runtime::Handle;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub struct CacheDownloads {
    available: Arc<Semaphore>,
    current: Arc<Mutex<Option<CancellationToken>>>,
}

impl Default for CacheDownloads {
    fn default() -> Self {
        Self { available: Arc::new(Semaphore::new(1)), current: Arc::new(Mutex::new(None)) }
    }
}

impl CacheDownloads {
    /// Cancellation is cooperative; the permit stays with the actual blocking copy until exit.
    pub fn cancel(&self) {
        if let Some(token) = self.current.lock().take() {
            token.cancel();
        }
    }

    /// Skip caching while a previous copy is still exiting. Playback never waits for this slot.
    pub fn start(
        &self,
        runtime: &Handle,
        paths: &Paths,
        mv_id: i64,
        quality: u16,
        url: String,
        account: &CancellationToken,
    ) -> Option<JoinHandle<AppResult<Option<PathBuf>>>> {
        let mut current = self.current.lock();
        let permit = self.available.clone().try_acquire_owned().ok()?;
        let token = account.child_token();
        if token.is_cancelled() {
            return None;
        }
        *current = Some(token.clone());
        let dir = super::cache_dir(paths);
        Some(runtime.spawn_blocking(move || {
            let _permit = permit;
            super::cache_video_blocking(&dir, mv_id, quality, &url, token)
        }))
    }
}

pub(super) struct CancelledReader<R> {
    pub reader: R,
    pub token: CancellationToken,
}

impl<R> CancelledReader<R> {
    pub(super) fn ensure_active(&self) -> io::Result<()> {
        if self.token.is_cancelled() {
            // Interrupted is retried by io::copy, so cancellation must use a terminal error.
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "MV cache copy cancelled",
            ));
        }
        Ok(())
    }
}

impl<R: Read> Read for CancelledReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.ensure_active()?;
        let read = self.reader.read(buffer)?;
        // A blocking read may finish after cancellation, including the EOF that ends io::copy.
        self.ensure_active()?;
        Ok(read)
    }
}

#[cfg(test)]
#[path = "tests/mv_cache_downloads_tests.rs"]
mod tests;
