//! Seekable HTTP media reads for the decoder worker.
//!
//! Requests use byte ranges and keep only one bounded chunk in memory. A host that ignores the
//! initial range is copied incrementally to an anonymous temporary file, then served by seeking
//! that file. This reader never receives account cookies; its URL is the short-lived CDN ticket.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::time::Duration;

use reqwest::StatusCode;
use reqwest::blocking::{Client, Response};
use reqwest::header::{CONTENT_RANGE, RANGE};

const CHUNK_BYTES: u64 = 64 * 1024;
const MAX_SPOOL_BYTES: u64 = 1024 * 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_mins(1);

/// A sanitized failure from an HTTP media source. It deliberately omits the URL, which may contain
/// a signed CDN token.
#[derive(Debug, thiserror::Error)]
pub enum MediaError {
    #[error("media URL is invalid")]
    InvalidUrl,
    #[error("media request timed out")]
    Timeout,
    #[error("media request failed")]
    Transport,
    #[error("media server returned HTTP {0}")]
    HttpStatus(u16),
    #[error("media server returned an invalid byte range")]
    InvalidRange,
    #[error("media response could not be stored temporarily")]
    TemporaryFile,
    #[error("media without byte-range support exceeds the 1 GiB buffering limit")]
    SpoolTooLarge,
}

enum Storage {
    Range { start: u64, bytes: Vec<u8> },
    Spool(File),
}

/// A blocking, seekable media source. Call it from a decoder worker, never from an audio callback.
pub struct RangeReader {
    client: Client,
    url: reqwest::Url,
    storage: Storage,
    byte_len: Option<u64>,
    position: u64,
}

impl RangeReader {
    /// Fetches the first range, or spools the response when the host does not support ranges.
    pub fn open(url: &str) -> Result<Self, MediaError> {
        let url = super::http_url(url).ok_or(MediaError::InvalidUrl)?;
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(REQUEST_TIMEOUT)
            .user_agent(concat!("NekoNetease/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|_| MediaError::Transport)?;
        let response = send_range(&client, &url, 0, CHUNK_BYTES - 1)?;

        if response.status() == StatusCode::PARTIAL_CONTENT {
            let (start, end, byte_len) = content_range(&response)?;
            if start != 0 || end >= CHUNK_BYTES {
                return Err(MediaError::InvalidRange);
            }
            let bytes = bounded_chunk(response)?;
            if bytes.len() as u64 != end - start + 1 {
                return Err(MediaError::InvalidRange);
            }
            Ok(Self {
                client,
                url,
                storage: Storage::Range { start, bytes },
                byte_len,
                position: 0,
            })
        } else if response.status().is_success() {
            let (file, byte_len) = spool(response)?;
            Ok(Self {
                client,
                url,
                storage: Storage::Spool(file),
                byte_len: Some(byte_len),
                position: 0,
            })
        } else {
            Err(MediaError::HttpStatus(response.status().as_u16()))
        }
    }

    #[must_use]
    pub fn byte_len(&self) -> Option<u64> {
        self.byte_len
    }

    fn fill_range(&mut self) -> Result<(), MediaError> {
        // A server may return less than requested; aligning down can fetch the same short
        // prefix again without ever reaching the position we need to read.
        let start = self.position;
        let mut end = start.saturating_add(CHUNK_BYTES - 1);
        if let Some(byte_len) = self.byte_len {
            if start >= byte_len {
                return Ok(());
            }
            end = end.min(byte_len - 1);
        }

        let response = send_range(&self.client, &self.url, start, end)?;
        if response.status() == StatusCode::PARTIAL_CONTENT {
            let (actual_start, actual_end, byte_len) = content_range(&response)?;
            if actual_start != start || actual_end > end {
                return Err(MediaError::InvalidRange);
            }
            if self.byte_len.is_some_and(|known| byte_len.is_some_and(|actual| actual != known)) {
                return Err(MediaError::InvalidRange);
            }
            if self.byte_len.is_none() {
                self.byte_len = byte_len;
            }
            let bytes = bounded_chunk(response)?;
            if bytes.len() as u64 != actual_end - actual_start + 1 {
                return Err(MediaError::InvalidRange);
            }
            self.storage = Storage::Range { start, bytes };
            Ok(())
        } else if response.status().is_success() {
            let (mut file, byte_len) = spool(response)?;
            if self.byte_len.is_some_and(|known| known != byte_len) {
                return Err(MediaError::InvalidRange);
            }
            file.seek(SeekFrom::Start(self.position)).map_err(|_| MediaError::TemporaryFile)?;
            self.byte_len = Some(byte_len);
            self.storage = Storage::Spool(file);
            Ok(())
        } else {
            Err(MediaError::HttpStatus(response.status().as_u16()))
        }
    }
}

impl Read for RangeReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() || self.byte_len.is_some_and(|len| self.position >= len) {
            return Ok(0);
        }

        if let Storage::Spool(file) = &mut self.storage {
            let read = file.read(buffer)?;
            self.position = self.position.saturating_add(read as u64);
            return Ok(read);
        }

        let has_position = matches!(
            &self.storage,
            Storage::Range { start, bytes }
                if self.position >= *start && self.position < start.saturating_add(bytes.len() as u64)
        );
        if !has_position {
            self.fill_range().map_err(io_error)?;
        }

        match &self.storage {
            Storage::Spool(file) => {
                let mut file = file.try_clone()?;
                file.seek(SeekFrom::Start(self.position))?;
                let read = file.read(buffer)?;
                self.position = self.position.saturating_add(read as u64);
                Ok(read)
            }
            Storage::Range { start, bytes } => {
                let offset = usize::try_from(self.position - start).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "media range offset overflow")
                })?;
                let available = bytes.len().saturating_sub(offset);
                let count = available.min(buffer.len());
                if count == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "media range ended before the requested position",
                    ));
                }
                buffer[..count].copy_from_slice(&bytes[offset..offset + count]);
                self.position = self.position.saturating_add(count as u64);
                Ok(count)
            }
        }
    }
}

impl Seek for RangeReader {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let position = match from {
            SeekFrom::Start(position) => position,
            SeekFrom::Current(delta) => signed_seek(self.position, delta)?,
            SeekFrom::End(delta) => {
                let len = self.byte_len.ok_or_else(|| {
                    io::Error::new(io::ErrorKind::Unsupported, "media length is unknown")
                })?;
                signed_seek(len, delta)?
            }
        };
        self.position = position;
        if let Storage::Spool(file) = &mut self.storage {
            file.seek(SeekFrom::Start(position))?;
        }
        Ok(position)
    }
}

fn send_range(
    client: &Client,
    url: &reqwest::Url,
    start: u64,
    end: u64,
) -> Result<Response, MediaError> {
    client.get(url.clone()).header(RANGE, format!("bytes={start}-{end}")).send().map_err(|error| {
        if error.is_timeout() { MediaError::Timeout } else { MediaError::Transport }
    })
}

fn content_range(response: &Response) -> Result<(u64, u64, Option<u64>), MediaError> {
    let value = response
        .headers()
        .get(CONTENT_RANGE)
        .and_then(|value| value.to_str().ok())
        .ok_or(MediaError::InvalidRange)?;
    let value = value.strip_prefix("bytes ").ok_or(MediaError::InvalidRange)?;
    let (span, total) = value.split_once('/').ok_or(MediaError::InvalidRange)?;
    let (start, end) = span.split_once('-').ok_or(MediaError::InvalidRange)?;
    let start = start.parse().map_err(|_| MediaError::InvalidRange)?;
    let end = end.parse().map_err(|_| MediaError::InvalidRange)?;
    let byte_len = if total == "*" {
        None
    } else {
        Some(total.parse().map_err(|_| MediaError::InvalidRange)?)
    };
    if end < start || byte_len.is_some_and(|len| len <= end) {
        return Err(MediaError::InvalidRange);
    }
    Ok((start, end, byte_len))
}

fn bounded_chunk(response: Response) -> Result<Vec<u8>, MediaError> {
    if response.content_length().is_some_and(|len| len > CHUNK_BYTES) {
        return Err(MediaError::InvalidRange);
    }
    let mut bytes = Vec::with_capacity(
        response.content_length().and_then(|len| usize::try_from(len).ok()).unwrap_or(0),
    );
    response.take(CHUNK_BYTES + 1).read_to_end(&mut bytes).map_err(|_| MediaError::Transport)?;
    if bytes.len() as u64 > CHUNK_BYTES {
        return Err(MediaError::InvalidRange);
    }
    Ok(bytes)
}

fn spool(response: Response) -> Result<(File, u64), MediaError> {
    let declared_len = response.content_length();
    if declared_len.is_some_and(|len| len > MAX_SPOOL_BYTES) {
        return Err(MediaError::SpoolTooLarge);
    }
    let mut file = tempfile::tempfile().map_err(|_| MediaError::TemporaryFile)?;
    let mut response = response.take(MAX_SPOOL_BYTES + 1);
    let byte_len = io::copy(&mut response, &mut file).map_err(|_| MediaError::Transport)?;
    if byte_len > MAX_SPOOL_BYTES {
        return Err(MediaError::SpoolTooLarge);
    }
    if declared_len.is_some_and(|expected| expected != byte_len) {
        return Err(MediaError::InvalidRange);
    }
    file.seek(SeekFrom::Start(0)).map_err(|_| MediaError::TemporaryFile)?;
    Ok((file, byte_len))
}

fn signed_seek(base: u64, delta: i64) -> io::Result<u64> {
    if delta >= 0 {
        base.checked_add(delta.unsigned_abs())
    } else {
        base.checked_sub(delta.unsigned_abs())
    }
    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek position overflow"))
}

fn io_error(error: MediaError) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

#[cfg(test)]
#[path = "tests/range_reader_tests.rs"]
mod tests;
