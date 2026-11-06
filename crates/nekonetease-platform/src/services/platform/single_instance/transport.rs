//! Bounded launch assembly, portable I/O deadlines and peer authentication.

use std::io::{self, Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use interprocess::local_socket::{Stream, prelude::*};

use super::{
    IO_TIMEOUT, LENGTH_PREFIX_LEN, MAX_LAUNCH_BYTES, MAX_LAUNCH_FRAMES, MAX_PAYLOAD_LEN,
    MULTI_FRAME, decode_paths,
};

/// A peer cannot retain a reader slot indefinitely on named pipes, which lack socket timeouts.
/// Ten-millisecond sleeps on `WouldBlock` keep idle readers parked without spinning.
pub(super) struct DeadlineIo {
    stream: Stream,
    deadline: Instant,
}

impl DeadlineIo {
    pub(super) fn new(stream: Stream) -> io::Result<Self> {
        Self::until(stream, Instant::now() + IO_TIMEOUT)
    }

    pub(super) fn until(stream: Stream, deadline: Instant) -> io::Result<Self> {
        stream.set_nonblocking(true)?;
        Ok(Self { stream, deadline })
    }
}

/// Connecting consumes the same budget as transferring the selection. In interprocess 2.4,
/// Windows local-socket options ignore the connection wait mode, so use the bounded pipe API.
pub(super) fn connect(data_dir: &Path, deadline: Instant) -> io::Result<Stream> {
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "forwarded launch timed out"))?;
    connect_with_timeout(data_dir, remaining)
}

#[cfg(unix)]
fn connect_with_timeout(data_dir: &Path, timeout: Duration) -> io::Result<Stream> {
    interprocess::local_socket::ConnectOptions::new()
        .name(super::socket_name(data_dir)?)
        .wait_mode(interprocess::ConnectWaitMode::Timeout(timeout))
        .connect_sync()
}

#[cfg(windows)]
fn connect_with_timeout(data_dir: &Path, timeout: Duration) -> io::Result<Stream> {
    use interprocess::os::windows::named_pipe::{DuplexPipeStream, local_socket, pipe_mode};

    let path = format!(r"\\.\pipe\{}", super::socket_label(data_dir));
    let pipe = DuplexPipeStream::<pipe_mode::Bytes>::connect_by_path_with_wait_mode(
        path.as_str(),
        interprocess::ConnectWaitMode::Timeout(timeout),
    )?;
    Ok(local_socket::Stream::from(pipe).into())
}

fn retry_until(
    deadline: Instant,
    mut operation: impl FnMut() -> io::Result<usize>,
) -> io::Result<usize> {
    loop {
        if Instant::now() >= deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "forwarded launch timed out"));
        }
        match operation() {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(10));
            }
            result => return result,
        }
    }
}

impl Read for DeadlineIo {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        retry_until(self.deadline, || read_ready(&mut self.stream, bytes))
    }
}

#[cfg(unix)]
fn read_ready(stream: &mut Stream, bytes: &mut [u8]) -> io::Result<usize> {
    stream.read(bytes)
}

/// PIPE_NOWAIT's temporary ERROR_NO_DATA is translated to EOF inside interprocess. Peeking
/// first distinguishes an idle live pipe from a disconnected one without consuming any bytes.
#[cfg(windows)]
#[allow(unsafe_code, reason = "PeekNamedPipe borrows a live handle and writes one stack integer")]
fn read_ready(stream: &mut Stream, bytes: &mut [u8]) -> io::Result<usize> {
    use std::os::windows::io::{AsHandle, AsRawHandle};
    use windows_sys::Win32::System::Pipes::PeekNamedPipe;

    if bytes.is_empty() {
        return Ok(0);
    }
    let Stream::NamedPipe(pipe) = stream;
    let mut available = 0_u32;
    // SAFETY: the stream owns the borrowed handle throughout the call; the only non-null output
    // points to an initialized u32, and no output data buffer is requested.
    let result = unsafe {
        PeekNamedPipe(
            pipe.as_handle().as_raw_handle(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            &mut available,
            std::ptr::null_mut(),
        )
    };
    if result == 0 {
        return Err(io::Error::last_os_error());
    }
    if available == 0 {
        return Err(io::ErrorKind::WouldBlock.into());
    }
    let count = bytes.len().min(available as usize);
    stream.read(&mut bytes[..count])
}

impl Write for DeadlineIo {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        retry_until(self.deadline, || match self.stream.write(bytes) {
            // A nonblocking byte pipe may successfully write no bytes when its buffer is full.
            Ok(0) if !bytes.is_empty() => Err(io::ErrorKind::WouldBlock.into()),
            result => result,
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn read_length(reader: &mut impl Read) -> io::Result<u32> {
    let mut declared = [0_u8; LENGTH_PREFIX_LEN];
    reader.read_exact(&mut declared)?;
    Ok(u32::from_le_bytes(declared))
}

pub(super) fn read_launch(reader: &mut impl Read) -> io::Result<Vec<String>> {
    let first = read_length(reader)?;
    let multi = first == MULTI_FRAME;
    let mut declared = if multi { read_length(reader)? } else { first };
    let mut payload = Vec::new();
    let mut frames = 0;
    loop {
        if declared == 0 {
            break;
        }
        frames += 1;
        let separator = usize::from(!payload.is_empty());
        let needed = payload.len().saturating_add(separator).saturating_add(declared as usize);
        if u64::from(declared) > MAX_PAYLOAD_LEN
            || needed > MAX_LAUNCH_BYTES
            || frames > MAX_LAUNCH_FRAMES
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "forwarded launch exceeds its budget",
            ));
        }
        if separator != 0 {
            payload.push(0);
        }
        let start = payload.len();
        payload.resize(needed, 0);
        reader.read_exact(&mut payload[start..])?;
        if !multi {
            break;
        }
        declared = read_length(reader)?;
    }
    Ok(decode_paths(&payload))
}

/// Linux abstract sockets are shared across users; the data-directory hash is not a secret.
/// Authenticate before reading or raising a window, and authenticate the primary before sending.
#[cfg(unix)]
pub(super) fn authenticate(stream: &Stream) -> io::Result<()> {
    validate_uid(stream.peer_creds()?.euid(), rustix::process::geteuid().as_raw())
}

#[cfg(unix)]
pub(super) fn validate_uid(peer: Option<u32>, expected: u32) -> io::Result<()> {
    if peer == Some(expected) {
        return Ok(());
    }
    Err(io::Error::new(io::ErrorKind::PermissionDenied, "launch peer belongs to another user"))
}

/// Windows retains the OS named-pipe security descriptor. Unix UID checks do not establish its
/// ACL guarantees; tightening those requires a separately validated Windows implementation.
#[cfg(not(unix))]
pub(super) fn authenticate(_stream: &Stream) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
#[path = "../tests/single_instance_transport_tests.rs"]
mod tests;
