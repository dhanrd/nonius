//! A request reserves space for the responder's timestamps. That keeps
//! the reply the same size as the request and lets us reuse the buffer.
//! The responder doesn't need to remember earlier probes from this client.
use anyhow::Result;
use std::io::{self, Read};
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub const SIZE: usize = 48;
const REQUEST: &[u8; 8] = b"PLX1PING";
const RESPONSE: &[u8; 8] = b"PLX1PONG";

pub fn nonce() -> io::Result<u64> {
    // Sequence numbers start over on each run. A fresh session ID keeps
    // late replies from an earlier run out of the new measurements.
    // The responder also uses a fresh ID so clients can detect a restart.
    let mut bytes = [0; 8];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(u64::from_be_bytes(bytes))
}

pub fn ticks(origin: Instant) -> u64 {
    origin.elapsed().as_nanos() as u64
}

pub fn request(session: u64, seq: u64) -> [u8; SIZE] {
    let mut msg = [0; SIZE];
    msg[..8].copy_from_slice(REQUEST);
    msg[8..16].copy_from_slice(&session.to_be_bytes());
    msg[16..24].copy_from_slice(&seq.to_be_bytes());
    msg
}

pub struct Reply {
    pub seq: u64,
    pub epoch: u64,
    pub received: u64,
    pub sent: u64,
}

pub fn decode(msg: &[u8], session: u64) -> Option<Reply> {
    if msg.len() != SIZE || &msg[..8] != RESPONSE || msg[8..16] != session.to_be_bytes() {
        return None;
    }
    let field = |i: usize| u64::from_be_bytes(msg[i..i + 8].try_into().unwrap());
    Some(Reply {
        seq: field(16),
        epoch: field(24),
        received: field(32),
        sent: field(40),
    })
}

pub fn retryable(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

pub fn serve(bind: SocketAddr, stop: &AtomicBool) -> Result<()> {
    let sock = UdpSocket::bind(bind)?;
    sock.set_read_timeout(Some(Duration::from_millis(250)))?;
    let epoch = nonce()?.to_be_bytes();
    let origin = Instant::now();
    eprintln!("Listening on {} (UDP)", sock.local_addr()?);
    // With an exactly sized buffer, the kernel could cut a longer datagram
    // down to a valid-looking request. One extra byte lets us tell them apart.
    let mut buf = [0; SIZE + 1];
    while !stop.load(Ordering::Relaxed) {
        let (n, peer) = match sock.recv_from(&mut buf) {
            Ok(pair) => pair,
            Err(e) if retryable(&e) => continue,
            Err(e) => return Err(e.into()),
        };
        let received = ticks(origin);
        if n != SIZE || &buf[..8] != REQUEST || buf[24..SIZE] != [0; 24] {
            continue;
        }
        buf[..8].copy_from_slice(RESPONSE);
        buf[24..32].copy_from_slice(&epoch);
        buf[32..40].copy_from_slice(&received.to_be_bytes());
        buf[40..SIZE].copy_from_slice(&ticks(origin).to_be_bytes());
        // A single unreachable peer must not stop service for the others.
        if let Err(e) = sock.send_to(&buf[..SIZE], peer) {
            eprintln!("Reply to {peer} failed: {e}");
        }
    }
    Ok(())
}
