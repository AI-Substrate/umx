//! The seam's behaviour on every platform; on Windows these run over owner-only named pipes and their chunk framing.

use std::io::{ErrorKind, Read, Write};
use std::net::Shutdown;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use std::time::Instant;
use umx_conn::{Listener, Stream};
#[cfg(windows)]
use {std::path::Path, umx_conn::endpoint};

/// A fresh, short endpoint path (a Unix socket path is at most 104 bytes on macOS).
fn fresh(name: &str) -> PathBuf {
    static N: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "umxc-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(format!("{name}.sock"))
}

#[test]
fn a_request_then_shutdown_write_reads_to_its_end_and_the_reply_comes_back() {
    let path = fresh("rt");
    let listener = Listener::bind(&path).unwrap();
    let server = std::thread::spawn(move || {
        let mut s = listener.accept().unwrap();
        let mut got = Vec::new();
        s.read_to_end(&mut got).unwrap();
        s.write_all(&got.repeat(2)).unwrap();
        // macOS may refuse this (ENOTCONN) once the peer has shut its write half; the daemon ignores it too.
        let _ = s.shutdown(Shutdown::Both);
        got
    });
    let mut c = Stream::connect(&path).unwrap();
    let big: Vec<u8> = (0..200_000u32).map(|i| i as u8).collect();
    c.write_all(&big).unwrap();
    c.shutdown(Shutdown::Write).unwrap();
    let mut reply = Vec::new();
    c.read_to_end(&mut reply).unwrap();
    assert_eq!(server.join().unwrap(), big);
    assert_eq!(reply, big.repeat(2));
}

#[test]
fn connect_to_nothing_fails_as_not_running() {
    let e = Stream::connect(&fresh("none"))
        .err()
        .expect("nothing listens");
    assert!(
        matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused),
        "{e:?}"
    );
}

#[test]
fn a_read_with_nothing_sent_times_out_and_the_stream_still_works() {
    let (mut a, mut b) = Stream::pair().unwrap();
    a.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
    let started = Instant::now();
    let e = a.read(&mut [0u8; 8]).expect_err("nothing was sent");
    assert!(
        matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut),
        "{e:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(5));
    b.write_all(b"late").unwrap();
    let mut got = [0u8; 4];
    a.read_exact(&mut got).unwrap();
    assert_eq!(&got, b"late");
}

#[test]
fn a_zero_timeout_is_refused_as_on_unix() {
    let (a, _b) = Stream::pair().unwrap();
    assert_eq!(
        a.set_read_timeout(Some(Duration::ZERO)).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
}

#[test]
fn a_closed_peer_reads_as_the_end_after_its_bytes() {
    let (mut a, mut b) = Stream::pair().unwrap();
    b.write_all(b"bye").unwrap();
    drop(b);
    let mut got = Vec::new();
    a.read_to_end(&mut got).unwrap();
    assert_eq!(got, b"bye");
}

#[test]
fn a_listener_end_that_wrote_and_closed_is_still_read_to_its_end() {
    // The daemon answers, shuts down and drops its end before a slow client reads (a busy refusal does this).
    let path = fresh("gone");
    let listener = Listener::bind(&path).unwrap();
    let mut c = Stream::connect(&path).unwrap();
    let mut s = listener.accept().unwrap();
    // Small enough for any socket buffer (macOS holds about 8 KiB), so the write completes before anyone reads.
    let reply: Vec<u8> = (0..2_000u32).map(|i| i as u8).collect();
    s.write_all(&reply).unwrap();
    let _ = s.shutdown(Shutdown::Both);
    drop(s);
    drop(listener);
    std::thread::sleep(Duration::from_millis(100));
    let mut got = Vec::new();
    c.read_to_end(&mut got).unwrap();
    assert_eq!(got, reply);
}

/// Review (PR 101): a reply of several chunks, written as the daemon's write_reply does (each write at most 250 ms,
/// the whole by a long deadline), to a reader that stalls and then reads slowly, so a chunk takes longer than a slice
/// and a write is cut off part way, then shut and dropped, arrives whole: a write never says bytes went that are
/// still waiting for the shutdown.
#[test]
fn a_big_reply_to_a_slow_reader_arrives_whole_after_shutdown() {
    let path = fresh("stall");
    let listener = Listener::bind(&path).unwrap();
    let mut c = Stream::connect(&path).unwrap();
    let s = listener.accept().unwrap();
    let reply: Vec<u8> = (0..4 * 64 * 1024u32).map(|i| (i % 251) as u8).collect();
    let sent = reply.clone();
    let writer = std::thread::spawn(move || {
        let mut s = s;
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut at = 0;
        while at < sent.len() {
            assert!(Instant::now() < deadline, "not all written by the deadline");
            s.set_write_timeout(Some(Duration::from_millis(250)))
                .unwrap();
            match s.write(&sent[at..]) {
                Ok(0) => panic!("write zero"),
                Ok(n) => at += n,
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                Err(e) => panic!("{e:?}"),
            }
        }
        let _ = s.shutdown(Shutdown::Both);
    });
    std::thread::sleep(Duration::from_millis(300));
    // About 80 KiB/s: a 64 KiB chunk takes about 0.8 s, past every 250 ms slice.
    let mut got = Vec::new();
    let mut piece = [0u8; 4096];
    loop {
        let n = c.read(&mut piece).unwrap();
        if n == 0 {
            break;
        }
        got.extend_from_slice(&piece[..n]);
        std::thread::sleep(Duration::from_millis(50));
    }
    writer.join().unwrap();
    assert_eq!(got.len(), reply.len());
    assert!(got == reply, "the reply's bytes changed");
}

#[test]
fn a_write_to_a_closed_peer_fails() {
    let (a, b) = Stream::pair().unwrap();
    drop(b);
    let mut a = a;
    let failed = (0..100).any(|_| a.write_all(b" ").is_err());
    assert!(
        failed,
        "writes to a gone peer must fail (ui wait's hang-up check)"
    );
}

#[test]
fn a_clone_writes_into_the_same_stream() {
    let (a, mut b) = Stream::pair().unwrap();
    let mut c = a.try_clone().unwrap();
    c.write_all(b" ").unwrap();
    let mut a = a;
    a.write_all(b"{}").unwrap();
    a.shutdown(Shutdown::Write).unwrap();
    let mut got = Vec::new();
    b.read_to_end(&mut got).unwrap();
    assert_eq!(got, b" {}");
}

#[test]
fn a_nonblocking_accept_would_block_then_takes_a_waiting_client() {
    let path = fresh("nb");
    let listener = Listener::bind(&path).unwrap();
    listener.set_nonblocking(true).unwrap();
    assert_eq!(
        listener.accept().err().expect("no client").kind(),
        ErrorKind::WouldBlock
    );
    let mut c = Stream::connect(&path).unwrap();
    c.write_all(b"hi").unwrap();
    c.shutdown(Shutdown::Write).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let s = loop {
        match listener.accept() {
            Ok(s) => break s,
            Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => panic!("{e:?}"),
        }
    };
    s.set_nonblocking(false).unwrap();
    let mut got = Vec::new();
    (&s).read_to_end(&mut got).unwrap();
    assert_eq!(got, b"hi");
}

#[test]
fn many_clients_in_a_row_all_connect() {
    let path = fresh("many");
    let listener = Listener::bind(&path).unwrap();
    std::thread::spawn(move || {
        while let Ok(s) = listener.accept() {
            std::thread::spawn(move || {
                let mut s = s;
                let mut got = Vec::new();
                let _ = s.read_to_end(&mut got);
                let _ = s.write_all(&got);
                let _ = s.shutdown(Shutdown::Both);
            });
        }
    });
    let clients: Vec<_> = (0..16)
        .map(|i| {
            let path = path.clone();
            std::thread::spawn(move || {
                let mut c = Stream::connect(&path).unwrap();
                c.write_all(format!("n{i}").as_bytes()).unwrap();
                c.shutdown(Shutdown::Write).unwrap();
                let mut got = String::new();
                c.read_to_string(&mut got).unwrap();
                assert_eq!(got, format!("n{i}"));
            })
        })
        .collect();
    for c in clients {
        c.join().unwrap();
    }
}

#[cfg(windows)]
#[test]
fn a_second_daemon_cannot_take_the_pipe_name() {
    let path = fresh("first");
    let _first = Listener::bind(&path).unwrap();
    assert_eq!(
        Listener::bind(&path)
            .err()
            .expect("the name is held")
            .kind(),
        ErrorKind::AddrInUse
    );
}

#[cfg(windows)]
#[test]
fn the_pipe_name_comes_from_the_folder_and_stem() {
    let a = endpoint(Path::new(r"C:\Users\x\.umx\run\umx.sock"));
    assert!(
        a.starts_with(r"\\.\pipe\umx-") && a.ends_with("-umx"),
        "{a}"
    );
    assert_eq!(a, endpoint(Path::new("c:/users/X/.umx/run/umx.sock")));
    assert_ne!(a, endpoint(Path::new(r"C:\Users\y\.umx\run\umx.sock")));
}
