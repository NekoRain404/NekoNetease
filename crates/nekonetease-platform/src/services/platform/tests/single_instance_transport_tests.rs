use std::io::{self, Read};
use std::time::{Duration, Instant};

use interprocess::local_socket::{ListenerOptions, Stream, prelude::*};

use super::super::{MAX_LAUNCH_FRAMES, MAX_PAYLOAD_BYTES, MULTI_FRAME, encode_frame, socket_name};
use super::{DeadlineIo, read_launch};

#[test]
fn a_truncated_multi_frame_never_returns_a_partial_selection() {
    let mut bytes = MULTI_FRAME.to_le_bytes().to_vec();
    bytes.extend_from_slice(&encode_frame(&["/music/first.mp3".into()]));
    assert_eq!(
        read_launch(&mut bytes.as_slice()).err().map(|e| e.kind()),
        Some(io::ErrorKind::UnexpectedEof)
    );
}

#[test]
fn oversized_frames_are_rejected_before_the_body_is_read() -> Result<(), Box<dyn std::error::Error>>
{
    let mut bytes = MULTI_FRAME.to_le_bytes().to_vec();
    bytes.extend_from_slice(&(u32::try_from(MAX_PAYLOAD_BYTES)? + 1).to_le_bytes());
    assert_eq!(
        read_launch(&mut bytes.as_slice()).err().map(|e| e.kind()),
        Some(io::ErrorKind::InvalidData)
    );
    Ok(())
}

#[test]
fn too_many_small_frames_are_bounded() {
    let mut bytes = MULTI_FRAME.to_le_bytes().to_vec();
    for _ in 0..=MAX_LAUNCH_FRAMES {
        bytes.extend_from_slice(&1_u32.to_le_bytes());
        bytes.push(b'a');
    }
    bytes.extend_from_slice(&0_u32.to_le_bytes());
    assert_eq!(
        read_launch(&mut bytes.as_slice()).err().map(|e| e.kind()),
        Some(io::ErrorKind::InvalidData)
    );
}

#[test]
fn aggregate_bytes_are_bounded_even_when_each_frame_fits() -> Result<(), Box<dyn std::error::Error>>
{
    let mut bytes = MULTI_FRAME.to_le_bytes().to_vec();
    for _ in 0..MAX_LAUNCH_FRAMES {
        bytes.extend_from_slice(&u32::try_from(MAX_PAYLOAD_BYTES)?.to_le_bytes());
        bytes.resize(bytes.len() + MAX_PAYLOAD_BYTES, b'a');
    }
    bytes.extend_from_slice(&0_u32.to_le_bytes());
    assert_eq!(
        read_launch(&mut bytes.as_slice()).err().map(|e| e.kind()),
        Some(io::ErrorKind::InvalidData)
    );
    Ok(())
}

#[test]
fn an_expired_connect_budget_does_not_start_connecting() -> Result<(), Box<dyn std::error::Error>> {
    let data_dir = tempfile::tempdir()?;
    assert_eq!(
        super::connect(data_dir.path(), Instant::now()).err().map(|e| e.kind()),
        Some(io::ErrorKind::TimedOut)
    );
    Ok(())
}

#[cfg(windows)]
#[test]
fn a_busy_named_pipe_cannot_exhaust_the_connect_budget() -> Result<(), Box<dyn std::error::Error>> {
    let data_dir = tempfile::tempdir()?;
    let name = socket_name(data_dir.path())?;
    let _listener = ListenerOptions::new().name(name.borrow()).create_sync()?;
    let _first = Stream::connect(name)?;
    let started = Instant::now();
    assert!(super::connect(data_dir.path(), started + Duration::from_millis(40)).is_err());
    assert!(started.elapsed() < Duration::from_secs(1));
    Ok(())
}

#[test]
fn a_silent_connection_has_a_portable_total_deadline() -> Result<(), Box<dyn std::error::Error>> {
    let data_dir = tempfile::tempdir()?;
    let name = socket_name(data_dir.path())?;
    let listener = ListenerOptions::new().name(name.borrow()).create_sync()?;
    let _silent = Stream::connect(name)?;
    let mut reader = DeadlineIo::new(listener.accept()?)?;
    reader.deadline = Instant::now() + Duration::from_millis(40);
    assert_eq!(reader.read(&mut [0_u8; 1]).err().map(|e| e.kind()), Some(io::ErrorKind::TimedOut));
    Ok(())
}

#[test]
fn a_delayed_body_is_not_mistaken_for_end_of_stream() -> Result<(), Box<dyn std::error::Error>> {
    use std::io::Write;

    let data_dir = tempfile::tempdir()?;
    let name = socket_name(data_dir.path())?;
    let listener = ListenerOptions::new().name(name.borrow()).create_sync()?;
    let mut sender = DeadlineIo::new(Stream::connect(name)?)?;
    let mut reader = DeadlineIo::new(listener.accept()?)?;
    let writer = std::thread::spawn(move || -> io::Result<()> {
        std::thread::sleep(Duration::from_millis(30));
        sender.write_all(&encode_frame(&["/music/delayed.mp3".into()]))
    });
    assert_eq!(read_launch(&mut reader)?, ["/music/delayed.mp3"]);
    writer.join().map_err(|_| io::Error::other("writer panicked"))??;
    Ok(())
}

#[test]
fn a_full_send_buffer_waits_for_the_reader() -> Result<(), Box<dyn std::error::Error>> {
    use std::io::Write;

    let data_dir = tempfile::tempdir()?;
    let name = socket_name(data_dir.path())?;
    let listener = ListenerOptions::new().name(name.borrow()).create_sync()?;
    let mut sender = DeadlineIo::new(Stream::connect(name)?)?;
    let mut reader = DeadlineIo::new(listener.accept()?)?;
    let bytes = vec![b'x'; 512 * 1024];
    let writer = std::thread::spawn(move || sender.write_all(&bytes));
    std::thread::sleep(Duration::from_millis(30));
    let mut received = vec![0_u8; 512 * 1024];
    reader.read_exact(&mut received)?;
    writer.join().map_err(|_| io::Error::other("writer panicked"))??;
    assert!(received.iter().all(|byte| *byte == b'x'));
    Ok(())
}

#[cfg(unix)]
#[test]
fn only_a_known_matching_user_is_authenticated() {
    assert!(super::validate_uid(Some(1000), 1000).is_ok());
    assert_eq!(
        super::validate_uid(Some(1001), 1000).err().map(|e| e.kind()),
        Some(io::ErrorKind::PermissionDenied)
    );
    assert_eq!(
        super::validate_uid(None, 1000).err().map(|e| e.kind()),
        Some(io::ErrorKind::PermissionDenied)
    );
}
