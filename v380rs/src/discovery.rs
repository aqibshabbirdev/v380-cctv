//! UDP discovery of V380 cameras on the LAN.
use std::io;
use tokio::net::UdpSocket;
use tokio::sync::Mutex;
use tokio::time::{timeout_at, Duration, Instant};

/// Cameras send their answer to this port, whatever port the question came from.
const REPLY_PORT: u16 = 10009;

pub struct Found {
    pub ip: String,
    pub dev: u32,
    pub mac: String,
}

pub async fn discover(wait_ms: u64) -> io::Result<Vec<Found>> {
    // only one scan at a time can listen on the port
    static BUSY: Mutex<()> = Mutex::const_new(());
    let _busy = BUSY.lock().await;
    let sock = UdpSocket::bind(("0.0.0.0", REPLY_PORT)).await?;
    sock.set_broadcast(true)?;
    let mut out: Vec<Found> = Vec::new();
    let mut buf = [0u8; 2048];
    // ask several times, a packet can get lost on Wi-Fi
    for _ in 0..(wait_ms / 600).max(4) {
        sock.send_to(b"NVDEVSEARCH^100", "255.255.255.255:10008").await?;
        let until = Instant::now() + Duration::from_millis(600);
        while let Ok(got) = timeout_at(until, sock.recv_from(&mut buf)).await {
            let Ok((n, addr)) = got else { break };
            let s = String::from_utf8_lossy(&buf[..n]);
            let parts: Vec<&str> = s.split('^').collect();
            if parts.len() <= 12 || parts[0] != "NVDEVRESULT" {
                continue;
            }
            if let Ok(dev) = parts[12].parse::<u32>() {
                if !out.iter().any(|f| f.dev == dev) {
                    out.push(Found { ip: addr.ip().to_string(), dev, mac: parts[2].to_string() });
                }
            }
        }
    }
    Ok(out)
}
