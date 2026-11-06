use super::*;
use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;

fn request(stream: &mut TcpStream) -> io::Result<String> {
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    let mut bytes = Vec::new();
    let mut chunk = [0; 1024];
    while !bytes.windows(4).any(|window| window == b"\r\n\r\n") {
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..read]);
    }
    String::from_utf8(bytes).map_err(io::Error::other)
}

fn listener_url(listener: &TcpListener) -> io::Result<String> {
    Ok(format!("http://{}/track.mp3", listener.local_addr()?))
}

fn serve_short_ranges(listener: TcpListener, body: Vec<u8>) -> thread::JoinHandle<io::Result<()>> {
    thread::spawn(move || {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept()?;
            let request = request(&mut stream)?;
            let range = request
                .lines()
                .find(|line| line.to_ascii_lowercase().starts_with("range:"))
                .and_then(|line| line.split_once('='))
                .map(|(_, range)| range.trim())
                .ok_or_else(|| io::Error::other("Range header missing"))?;
            let (start, end) =
                range.split_once('-').ok_or_else(|| io::Error::other("range span missing"))?;
            let start: usize = start.parse().map_err(io::Error::other)?;
            let end = end
                .parse::<usize>()
                .map_err(io::Error::other)?
                .min(start + 4095)
                .min(body.len() - 1);
            let bytes = &body[start..=end];
            write!(
                stream,
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len(),
                bytes.len()
            )?;
            stream.write_all(bytes)?;
        }
        Ok(())
    })
}

#[test]
fn short_partial_responses_are_read_to_the_declared_end() -> Result<(), Box<dyn std::error::Error>>
{
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let url = listener_url(&listener)?;
    let body: Vec<u8> =
        (0..8192).map(|index| u8::try_from(index % 251).unwrap_or_default()).collect();
    let server = serve_short_ranges(listener, body.clone());
    let mut reader = RangeReader::open(&url)?;
    let mut downloaded = Vec::new();

    let copied = io::copy(&mut reader, &mut downloaded)?;

    server.join().map_err(|_| io::Error::other("short range server panicked"))??;
    assert_eq!(copied, 8192);
    assert_eq!(downloaded, body);
    Ok(())
}

#[test]
fn a_seek_fetches_a_short_range_containing_the_requested_position()
-> Result<(), Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let url = listener_url(&listener)?;
    let body: Vec<u8> =
        (0..180_000).map(|index| u8::try_from(index % 251).unwrap_or_default()).collect();
    let server = serve_short_ranges(listener, body.clone());
    let mut reader = RangeReader::open(&url)?;
    reader.seek(SeekFrom::Start(100_000))?;
    let mut later = [0; 8];

    let read = reader.read(&mut later)?;

    server.join().map_err(|_| io::Error::other("short range server panicked"))??;
    assert_eq!(read, 8);
    assert_eq!(&later, &body[100_000..100_008]);
    Ok(())
}

#[test]
fn a_full_response_cannot_shrink_the_known_media_length() -> Result<(), Box<dyn std::error::Error>>
{
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let url = listener_url(&listener)?;
    let server = thread::spawn(move || {
        let (mut first, _) = listener.accept()?;
        let _ = request(&mut first)?;
        write!(
            first,
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-4095/8192\r\nContent-Length: 4096\r\nConnection: close\r\n\r\n"
        )?;
        first.write_all(&[7; 4096])?;
        drop(first);
        let (mut second, _) = listener.accept()?;
        let _ = request(&mut second)?;
        write!(second, "HTTP/1.1 200 OK\r\nContent-Length: 4096\r\nConnection: close\r\n\r\n")?;
        second.write_all(&[7; 4096])?;
        Ok::<(), io::Error>(())
    });
    let mut reader = RangeReader::open(&url)?;

    let result = io::copy(&mut reader, &mut io::sink());

    server.join().map_err(|_| io::Error::other("changing range server panicked"))??;
    assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::InvalidData));
    assert_eq!(reader.byte_len(), Some(8192));
    Ok(())
}

#[test]
fn reads_and_seeks_through_bounded_range_chunks() -> Result<(), Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let url = listener_url(&listener)?;
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    let body: Vec<u8> =
        (0..180_000).map(|index| u8::try_from(index % 251).unwrap_or_default()).collect();
    let server_body = body.clone();
    let server = thread::spawn(move || {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept()?;
            let request = request(&mut stream)?;
            let range = request
                .lines()
                .find(|line| line.to_ascii_lowercase().starts_with("range:"))
                .ok_or_else(|| io::Error::other("Range header missing"))?
                .split_once('=')
                .ok_or_else(|| io::Error::other("range value missing"))?
                .1
                .trim();
            seen.lock()
                .map_err(|_| io::Error::other("requests lock poisoned"))?
                .push(format!("bytes={range}"));
            let (start, end) = range
                .trim_start_matches("bytes=")
                .split_once('-')
                .ok_or_else(|| io::Error::other("range span missing"))?;
            let start: usize = start.parse().map_err(io::Error::other)?;
            let end: usize =
                end.parse::<usize>().map_err(io::Error::other)?.min(server_body.len() - 1);
            let bytes = &server_body[start..=end];
            write!(
                stream,
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                server_body.len(),
                bytes.len()
            )?;
            stream.write_all(bytes)?;
        }
        Ok::<(), io::Error>(())
    });

    let mut reader = RangeReader::open(&url)?;
    assert_eq!(reader.byte_len(), Some(u64::try_from(body.len())?));
    let mut first = [0; 8];
    assert_eq!(reader.read(&mut first)?, first.len());
    assert_eq!(&first, &body[..first.len()]);
    reader.seek(SeekFrom::Start(100_000))?;
    let mut later = [0; 8];
    assert_eq!(reader.read(&mut later)?, later.len());
    assert_eq!(&later, &body[100_000..100_008]);
    server.join().map_err(|_| io::Error::other("mock range server panicked"))??;
    assert_eq!(
        *requests.lock().map_err(|_| io::Error::other("requests lock poisoned"))?,
        ["bytes=0-65535", "bytes=100000-165535"]
    );
    Ok(())
}

#[test]
fn spools_servers_that_ignore_the_range_header() -> Result<(), Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let url = listener_url(&listener)?;
    let body: Vec<u8> =
        (0..8192).map(|index| u8::try_from(index % 239).unwrap_or_default()).collect();
    let server_body = body.clone();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept()?;
        let _ = request(&mut stream)?;
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            server_body.len()
        )?;
        stream.write_all(&server_body)?;
        Ok::<(), io::Error>(())
    });

    let mut reader = RangeReader::open(&url)?;
    reader.seek(SeekFrom::Start(4000))?;
    let mut bytes = [0; 12];
    assert_eq!(reader.read(&mut bytes)?, bytes.len());
    assert_eq!(&bytes, &body[4000..4012]);
    server.join().map_err(|_| io::Error::other("mock sequential server panicked"))??;
    Ok(())
}
