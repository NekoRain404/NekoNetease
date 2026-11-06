//! The single-instance claim, and the socket a second launch hands its file
//! paths down.
//!
//! **Binding the name *is* the claim** — a failed bind is how a second process
//! learns it is second, atomic where a probe-then-bind races two cold starts.
//! [`name_is_taken`] holds the two spellings that failure has.
//!
//! **Claim early, accept late.** `main()` binds before the logger opens its
//! file; [`serve`] starts accepting only once there is a window to raise.
//! Connections wait in the listen backlog in between, so nothing is lost.
//!
//! Blocking `std` sockets on a dedicated thread
//! runs its transport: the claim predates the runtime, and a parked
//! `spawn_blocking` task would hold one of the 32 slots `main()` caps at. The
//! accept thread only accepts — reading a connection is [`spawn_reader`]'s, for
//! the same reason.

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

mod transport;
use transport::{DeadlineIo, authenticate};

use interprocess::local_socket::{GenericNamespaced, ListenerOptions, Name, Stream, prelude::*};

/// Re-exported so `boot` can name what [`Claim::Primary`] carries without
/// depending on `interprocess` itself.
pub use interprocess::local_socket::Listener;

use nekonetease_core::error::describe;
use nekonetease_core::utils::audio_ext::is_audio_extension;

/// Checked against the *declared* length before a buffer is sized for it, so a
/// hostile peer gets no allocation out of asking for more. A thousand paths fit.
const MAX_PAYLOAD_BYTES: usize = 64 * 1024;
const MAX_PAYLOAD_LEN: u64 = MAX_PAYLOAD_BYTES as u64;

const LENGTH_PREFIX_LEN: usize = size_of::<u32>();

/// A versioned multi-frame launch on one connection, ended by a zero-length frame.
/// Legacy single-frame launches remain readable. The aggregate is delivered only once.
const MULTI_FRAME: u32 = u32::MAX;

/// Per-launch as well as per-frame bounds: peers cannot grow an aggregate indefinitely.
const MAX_LAUNCH_BYTES: usize = 8 * 1024 * 1024;
const MAX_LAUNCH_FRAMES: usize = MAX_LAUNCH_BYTES / MAX_PAYLOAD_BYTES;

/// One wall-clock budget for a complete launch, enforced with nonblocking I/O even on Windows
/// named pipes, which do not support the transport's socket-timeout methods.
const IO_TIMEOUT: Duration = Duration::from_secs(2);

/// Reads in flight, past which a connection is answered without being read.
///
/// One stalled peer costs a parked thread rather than every launch after it, and a flood of them
/// costs a bounded number — the socket is reachable by any local process, and this is a
/// memory-disciplined app to hand an unbounded thread count.
///
/// Each reader also has a total deadline, so idle peers cannot hold the slots for the session.
const MAX_CONCURRENT_READS: usize = 8;

/// A listener that has stopped working errors as fast as the loop can ask, so
/// give up rather than spin.
const MAX_CONSECUTIVE_ACCEPT_FAILURES: u32 = 16;

/// Set on the child of a *detached* restart, which then waits for the name
/// instead of forwarding to it: `shutdown::spawn_detached` leaves parent and
/// child alive together, and a child that forwarded and exited there would go
/// down with the parent behind it.
///
/// Not set on the `exec` arm, which needs no wait — CLOEXEC frees the name at
/// the image replace — and where it would outlive its purpose, inherited by
/// every process the restarted NekoNetease goes on to spawn.
pub const RESPAWN_ENV: &str = "NEKONETEASE_RESPAWN";

/// Generous against a slow shutdown, short enough not to read as a hang.
const RESPAWN_WAIT: Duration = Duration::from_secs(5);
const RESPAWN_POLL: Duration = Duration::from_millis(50);

/// The outcome of asking to be the only NekoNetease over a given data directory.
pub enum Claim {
    /// Hand the listener to [`serve`] once there is a window to raise.
    Primary(Listener),
    /// A live NekoNetease took the paths; return without booting.
    Secondary,
    /// Not bindable, and not because a primary holds it. Boot anyway — refusing
    /// to start over a socket costs more than the duplicate window it prevents.
    Unenforced(io::Error),
}

/// Audio file paths from the command line, made absolute against *this*
/// process's working directory — a relative path forwarded to the primary would
/// otherwise resolve against that process's. The extension filter subsumes
/// flag-shaped arguments, none of which end in an audio extension.
pub fn audio_files_from_argv() -> Vec<PathBuf> {
    std::env::args_os()
        .skip(1)
        .map(PathBuf::from)
        .filter(|path| {
            path.extension().and_then(|ext| ext.to_str()).is_some_and(is_audio_extension)
        })
        .filter_map(|path| std::path::absolute(path).ok())
        .collect()
}

/// Claim exclusive ownership of `data_dir`, or hand `files` to the process that
/// already holds it.
pub fn claim(data_dir: &Path, files: &[PathBuf]) -> Claim {
    let name = match socket_name(data_dir) {
        Ok(name) => name,
        Err(e) => return Claim::Unenforced(e),
    };
    let restarting = std::env::var_os(RESPAWN_ENV).is_some();
    let give_up_at = Instant::now() + RESPAWN_WAIT;

    loop {
        let taken = match ListenerOptions::new().name(name.borrow()).create_sync() {
            Ok(listener) => return Claim::Primary(listener),
            Err(e) if name_is_taken(&e) => e,
            Err(e) => return Claim::Unenforced(e),
        };

        if !restarting {
            return match forward(data_dir, files) {
                Ok(()) => Claim::Secondary,
                Err(e) => Claim::Unenforced(e),
            };
        }
        if Instant::now() >= give_up_at {
            return Claim::Unenforced(taken);
        }
        std::thread::sleep(RESPAWN_POLL);
    }
}

/// Whether a bind failed because another NekoNetease already holds the name.
///
/// Two spellings, because `interprocess` hands both back as it found them. Unix
/// `bind` says `EADDRINUSE`; a Windows named pipe is created under
/// `FILE_FLAG_FIRST_PIPE_INSTANCE`, whose second instance fails with
/// `ERROR_ACCESS_DENIED` — `PermissionDenied` to std, and nowhere near
/// `AddrInUse`. Reading only the first left *every* Windows launch
/// [`Claim::Unenforced`], on the one platform the MSI registers file
/// associations for, and no Linux runner can see it.
///
/// A real ACL denial takes the same arm and fails at the connect instead,
/// landing back on `Unenforced` — the graceful outcome either way.
///
/// Spells `cfg!(windows)` once, over [`name_is_taken_on`]; the split is what
/// makes the Windows answer reachable from the only runner that runs tests.
fn name_is_taken(e: &io::Error) -> bool {
    name_is_taken_on(e, cfg!(windows))
}

/// The pure half of [`name_is_taken`], as `services::redact_prefix` is `redact_home`'s. A `cfg!`
/// inside the predicate is a branch CI compiles out and can never exercise, so the platform
/// arrives as an argument instead — otherwise a "simplification" back to one spelling merges green
/// on a Linux-only gate.
fn name_is_taken_on(e: &io::Error, windows: bool) -> bool {
    e.kind() == io::ErrorKind::AddrInUse || (windows && e.kind() == io::ErrorKind::PermissionDenied)
}

/// Accept forwarded launches for the rest of the process's life. `on_launch`
/// gets each one's paths — empty when someone simply started NekoNetease again,
/// which still wants the window raised.
/// `Sync` because each connection is read on its own thread — see [`spawn_reader`].
pub fn serve(listener: Listener, on_launch: impl Fn(Vec<String>) + Send + Sync + 'static) {
    let spawned = std::thread::Builder::new()
        .name("neko-open".to_owned())
        .spawn(move || accept_loop(&listener, on_launch));

    if let Err(e) = spawned {
        log::warn!(
            "single_instance: no accept thread, forwarded launches will be dropped: {}",
            describe(&e)
        );
    }
}

fn accept_loop(listener: &Listener, on_launch: impl Fn(Vec<String>) + Send + Sync + 'static) {
    let mut consecutive_failures = 0_u32;
    let on_launch = Arc::new(on_launch);
    let reads_in_flight = Arc::new(AtomicUsize::new(0));

    for incoming in listener.incoming() {
        let stream = match incoming {
            Ok(stream) => {
                consecutive_failures = 0;
                stream
            }
            Err(e) => {
                consecutive_failures += 1;
                log::warn!("single_instance: accept failed: {}", describe(&e));
                if consecutive_failures >= MAX_CONSECUTIVE_ACCEPT_FAILURES {
                    log::error!(
                        "single_instance: no longer accepting; further launches will open a second window"
                    );
                    return;
                }
                continue;
            }
        };

        spawn_reader(stream, &on_launch, &reads_in_flight);
    }
}

/// Read one forwarded launch, off the accept loop.
///
/// Nonblocking reads carry a total deadline on every transport. A reader still lives off the
/// accept loop so a slow peer cannot park the launches behind it.
///
/// **Every authenticated arm still calls `on_launch`.** The connection is proof of a launch, so a
/// selection past [`MAX_PAYLOAD_LEN`], a peer that stalled past [`IO_TIMEOUT`], and a read we
/// declined to start should all land the user in a window rather than in nothing at all.
fn spawn_reader<F>(stream: Stream, on_launch: &Arc<F>, reads_in_flight: &Arc<AtomicUsize>)
where
    F: Fn(Vec<String>) + Send + Sync + 'static,
{
    if let Err(e) = authenticate(&stream) {
        log::warn!("single_instance: refused launch peer: {}", describe(&e));
        return;
    }
    let Some(slot) = ReadSlot::take(reads_in_flight) else {
        log::warn!("single_instance: {MAX_CONCURRENT_READS} launches unread; raising bare");
        on_launch(Vec::new());
        return;
    };

    let reader = {
        let on_launch = Arc::clone(on_launch);
        std::thread::Builder::new().name("neko-read".to_owned()).spawn(move || {
            let paths = read_payload(stream).unwrap_or_else(|e| {
                log::warn!("single_instance: forwarded launch unreadable: {}", describe(&e));
                Vec::new()
            });
            // The read is what the cap counts; `on_launch` only schedules.
            drop(slot);
            on_launch(paths);
        })
    };

    // The slot went into the closure, which a failed spawn drops for us.
    if let Err(e) = reader {
        log::warn!("single_instance: no reader thread: {}", describe(&e));
        on_launch(Vec::new());
    }
}

/// One read's place under [`MAX_CONCURRENT_READS`], given back on drop.
///
/// A trailing `fetch_sub` would be equivalent right up to the read that panics, and a slot lost
/// that way is lost for the process's life — [`MAX_CONCURRENT_READS`] of them and forwarding stops
/// working with nothing to see for it.
struct ReadSlot(Arc<AtomicUsize>);

impl ReadSlot {
    /// `None` once the cap is met, with the count left where it was found.
    fn take(reads_in_flight: &Arc<AtomicUsize>) -> Option<Self> {
        if reads_in_flight.fetch_add(1, Ordering::Relaxed) < MAX_CONCURRENT_READS {
            return Some(Self(Arc::clone(reads_in_flight)));
        }
        reads_in_flight.fetch_sub(1, Ordering::Relaxed);
        None
    }
}

impl Drop for ReadSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Keyed on the data directory rather than the executable: the database and JSON files
/// must have one writer. The hash separates installations; it is not authentication. Unix
/// peers are checked independently by effective UID. Half a digest fits the namespace budget.
fn socket_name(data_dir: &Path) -> io::Result<Name<'static>> {
    socket_label(data_dir).to_ns_name::<GenericNamespaced>()
}

fn socket_label(data_dir: &Path) -> String {
    let digest = blake3::hash(data_dir.as_os_str().as_encoded_bytes());
    format!("nekonetease-{}.sock", &digest.to_hex()[..32])
}

/// Forward one launch on one connection, including a bare window activation.
fn forward(data_dir: &Path, files: &[PathBuf]) -> io::Result<()> {
    let batches = batches_within(files, MAX_PAYLOAD_LEN);
    let payload_bytes = files.iter().try_fold(0_usize, |total, path| {
        total.checked_add(path.to_string_lossy().len().saturating_add(1))
    });
    if payload_bytes.is_none_or(|bytes| bytes > MAX_LAUNCH_BYTES)
        || batches.len() > MAX_LAUNCH_FRAMES
        || files.iter().any(|path| path.to_string_lossy().len() > MAX_PAYLOAD_BYTES)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "forwarded launch exceeds its budget",
        ));
    }
    let deadline = Instant::now() + IO_TIMEOUT;
    let stream = transport::connect(data_dir, deadline)?;
    authenticate(&stream)?;
    let mut stream = DeadlineIo::until(stream, deadline)?;
    if batches.len() > 1 {
        stream.write_all(&MULTI_FRAME.to_le_bytes())?;
        for batch in batches {
            stream.write_all(&encode_frame(batch))?;
        }
        stream.write_all(&0_u32.to_le_bytes())?;
    } else {
        stream.write_all(&encode_frame(files))?;
    }
    // Keep the sender alive until the receiver drains the complete launch. This matters for
    // named pipes, where exiting immediately after a write can discard buffered bytes.
    let _ = stream.read(&mut [0_u8; 1]);
    Ok(())
}

/// Split a selection into frames the reader will accept.
///
/// The cap is per frame, and a reader refuses an oversized one outright while still raising the
/// window — so a selection that fit in one frame only by being large used to land the user in a
/// window with none of their files. A single path is never split: it is either a valid batch on
/// its own or a name no filesystem allows.
fn batches_within(files: &[PathBuf], cap: u64) -> Vec<&[PathBuf]> {
    let mut batches = Vec::new();
    let mut start = 0;
    let mut bytes = 0_u64;
    for (index, file) in files.iter().enumerate() {
        let len = u64::try_from(file.to_string_lossy().len()).unwrap_or(u64::MAX);
        // Every path after the first in a batch also costs its NUL separator.
        let cost = len + u64::from(index > start);
        if index > start && bytes.saturating_add(cost) > cap {
            batches.push(&files[start..index]);
            start = index;
            bytes = len;
            continue;
        }
        bytes = bytes.saturating_add(cost);
    }
    if start < files.len() {
        batches.push(&files[start..]);
    }
    batches
}

fn read_payload(stream: Stream) -> io::Result<Vec<String>> {
    transport::read_launch(&mut DeadlineIo::new(stream)?)
}

/// `[u32 LE length][NUL-separated lossy UTF-8 paths]`,
/// framing.
///
/// A declared length rather than reading to EOF, because EOF means closing the
/// write half and whichever side waits on the other's close is the side that
/// hangs. NUL separates because no path may contain one; lossy because
/// `library::queue` speaks `String` throughout, as the drop path already does.
fn encode_frame(files: &[PathBuf]) -> Vec<u8> {
    let mut payload = Vec::new();
    for (index, file) in files.iter().enumerate() {
        if index > 0 {
            payload.push(0);
        }
        payload.extend_from_slice(file.to_string_lossy().as_bytes());
    }

    let length = u32::try_from(payload.len()).unwrap_or(u32::MAX);
    let mut frame = Vec::with_capacity(LENGTH_PREFIX_LEN + payload.len());
    frame.extend_from_slice(&length.to_le_bytes());
    frame.append(&mut payload);
    frame
}

fn decode_paths(payload: &[u8]) -> Vec<String> {
    payload
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect()
}

#[cfg(test)]
#[path = "tests/single_instance_tests.rs"]
mod tests;
