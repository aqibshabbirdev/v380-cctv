//! UDP discovery of V380 cameras on the LAN.
use std::io;
use tokio::net::UdpSocket;
use tokio::time::{timeout, Duration};

pub struct Found {
    pub ip: String,
    pub dev: u32,
    pub mac: String,
}

pub async fn discover(wait_ms: u64) -> io::Result<Vec<Found>> {
    let sock = UdpSocket::bind("0.0.0.0:0").await?;
    sock.set_broadcast(true)?;
    let mut out: Vec<Found> = Vec::new();
    let mut buf = [0u8; 2048];
    let per = Duration::from_millis(600);
    let rounds = (wait_ms / 600).max(4);
    for _ in 0..rounds {
        let _ = sock.send_to(b"NVDEVSEARCH^100", "255.255.255.255:10008").await;
        match timeout(per, sock.recv_from(&mut buf)).await {
            Ok(Ok((n, addr))) => {
                let s = String::from_utf8_lossy(&buf[..n]);
                let parts: Vec<&str> = s.split('^').collect();
                if parts.len() > 12 && parts[0] == "NVDEVRESULT" {
                    if let Ok(dev) = parts[12].parse::<u32>() {
                        let ip = addr.ip().to_string();
                        if !out.iter().any(|f| f.dev == dev) {
                            out.push(Found {
                                ip,
                                dev,
                                mac: parts.get(2).unwrap_or(&"").to_string(),
                            });
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Ok(out)
}
