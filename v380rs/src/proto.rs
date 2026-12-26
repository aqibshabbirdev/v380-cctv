//! V380 LAN protocol (newer "v32" firmware): login, stream, media decrypt.
use aes::cipher::{generic_array::GenericArray, BlockDecrypt, BlockEncrypt, KeyInit};
use aes::Aes128;
use std::io;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const STATIC_KEY: &[u8; 16] = b"macrovideo+*#!^@";
const MEDIA_TAIL: [u8; 12] = [0x5c, 0x79, 0x14, 0x2c, 0x46, 0x23, 0x81, 0x61, 0xf0, 0x0d, 0x80, 0x82];

fn ecb_enc(key: &[u8; 16], data: &mut [u8]) {
    let c = Aes128::new(GenericArray::from_slice(key));
    for ch in data.chunks_mut(16) {
        if ch.len() == 16 {
            c.encrypt_block(GenericArray::from_mut_slice(ch));
        }
    }
}

fn ecb_dec(key: &[u8; 16], data: &mut [u8]) {
    let c = Aes128::new(GenericArray::from_slice(key));
    for ch in data.chunks_mut(16) {
        if ch.len() == 16 {
            c.decrypt_block(GenericArray::from_mut_slice(ch));
        }
    }
}

fn rand16() -> [u8; 16] {
    // any 16 bytes work; the camera treats them as a one-time key
    let mut b = [0u8; 16];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        let _ = f.read_exact(&mut b);
    }
    for x in b.iter_mut() {
        // keep them printable-ish, harmless
        *x = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789"
            [(*x as usize) % 62];
    }
    b
}

fn password_blob(password: &str) -> ([u8; 16], [u8; 48]) {
    let mut pw = [0u8; 48];
    let pb = password.as_bytes();
    let n = pb.len().min(48);
    pw[..n].copy_from_slice(&pb[..n]);
    ecb_enc(STATIC_KEY, &mut pw);
    let rk = rand16();
    ecb_enc(&rk, &mut pw);
    (rk, pw)
}

pub struct Login {
    pub result: i32,
    pub dev_ver: u8,
    pub ticket: u32,
}

/// Command login (1167, LAN-direct type 1022), on its own connection.
pub async fn login(ip: &str, dev: u32, user: &str, password: &str) -> io::Result<Login> {
    let mut s = TcpStream::connect((ip, 8800)).await?;
    let mut p = vec![0u8; 520];
    p[0..4].copy_from_slice(&1167i32.to_le_bytes());
    p[4..8].copy_from_slice(&1022u32.to_le_bytes());
    p[8] = 31;
    p[9..13].copy_from_slice(&1u32.to_le_bytes());
    p[13..17].copy_from_slice(&dev.to_le_bytes());
    let ub = user.as_bytes();
    p[49..49 + ub.len().min(31)].copy_from_slice(&ub[..ub.len().min(31)]);
    let (rk, blob) = password_blob(password);
    p[81..97].copy_from_slice(&rk);
    p[97..145].copy_from_slice(&blob);
    s.write_all(&p).await?;
    let mut r = [0u8; 64];
    s.read_exact(&mut r).await?;
    Ok(Login {
        result: i32::from_le_bytes(r[4..8].try_into().unwrap()),
        dev_ver: r[12],
        ticket: u32::from_le_bytes(r[13..17].try_into().unwrap()),
    })
}

pub struct StreamInfo {
    pub width: u32,
    pub height: u32,
    pub comm_ver: u16,
}

/// Open a stream connection (301 + 303). Returns the live socket and stream info.
pub async fn open_stream(ip: &str, dev: u32, ticket: u32, hi: bool) -> io::Result<(TcpStream, StreamInfo)> {
    let mut s = TcpStream::connect((ip, 8800)).await?;
    s.set_nodelay(true).ok();
    let mut p = vec![0u8; 256];
    p[0..4].copy_from_slice(&301u32.to_le_bytes());
    p[4..8].copy_from_slice(&dev.to_le_bytes());
    p[12..14].copy_from_slice(&20u16.to_le_bytes());
    p[14..18].copy_from_slice(&ticket.to_le_bytes());
    p[22..26].copy_from_slice(&0x1001u32.to_le_bytes());
    p[26..30].copy_from_slice(&(if hi { 1u32 } else { 0 }).to_le_bytes());
    s.write_all(&p).await?;
    let mut r = [0u8; 24];
    s.read_exact(&mut r).await?;
    let info = StreamInfo {
        comm_ver: u16::from_le_bytes(r[8..10].try_into().unwrap()),
        width: u32::from_le_bytes(r[10..14].try_into().unwrap()),
        height: u32::from_le_bytes(r[14..18].try_into().unwrap()),
    };
    let mut b = vec![0u8; 256];
    b[0..4].copy_from_slice(&303u32.to_le_bytes());
    b[4..6].copy_from_slice(&0x3001u16.to_le_bytes());
    s.write_all(&b).await?;
    let mut ack = [0u8; 8];
    s.read_exact(&mut ack).await?;
    Ok((s, info))
}

/// One video frame: decoded Annex-B bytes, and when the camera filmed it.
pub struct Frame {
    pub data: Vec<u8>,
    /// The camera's own clock, in ms. It may be hours off; only the differences matter.
    pub cam_ms: u64,
}

/// Read one assembled video frame from the stream, or None to skip.
pub async fn read_video_frame<R: AsyncReadExt + Unpin>(
    rd: &mut R,
    media_key: &[u8; 16],
    decrypt: bool,
    vbuf: &mut Vec<u8>,
    started: &mut bool,
) -> io::Result<Option<Frame>> {
    let mut hd = [0u8; 12];
    rd.read_exact(&mut hd).await?;
    if hd[0] != 0x7f {
        if hd[0] == 0x1f || hd[0] == 0x6f {
            return Ok(None);
        }
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad marker"));
    }
    let typ = hd[1];
    let total = u16::from_le_bytes(hd[3..5].try_into().unwrap());
    let cur = u16::from_le_bytes(hd[5..7].try_into().unwrap());
    let len = u16::from_le_bytes(hd[7..9].try_into().unwrap()) as usize;
    if len == 0 || len > 20000 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad frag len"));
    }
    let mut pl = vec![0u8; len];
    rd.read_exact(&mut pl).await?;
    let is_video = matches!(typ, 0x00 | 0x01 | 0x28 | 0x29);
    if !is_video {
        return Ok(None); // audio/other: ignored for now
    }
    vbuf.extend_from_slice(&pl);
    if cur != total.wrapping_sub(1) {
        return Ok(None);
    }
    let frame = std::mem::take(vbuf);
    if frame.len() <= 16 {
        return Ok(None);
    }
    // 16-byte inner header: counters, then the capture time
    let cam_ms = u64::from_le_bytes(frame[8..16].try_into().unwrap());
    let mut payload = frame[16..].to_vec();
    if decrypt {
        let mut off = 0usize;
        while off + 64 <= payload.len() {
            ecb_dec(media_key, &mut payload[off..off + 64]);
            off += 80;
        }
    }
    // find Annex-B start code
    let i = payload.windows(3).position(|w| w == [0, 0, 1]);
    let i = match i {
        Some(x) => x,
        None => return Ok(None),
    };
    let key_frame = matches!(typ, 0x00 | 0x28);
    if key_frame {
        *started = true;
    }
    if !*started {
        return Ok(None);
    }
    Ok(Some(Frame { data: payload[i..].to_vec(), cam_ms }))
}

pub fn media_key(ticket: u32) -> [u8; 16] {
    let mut k = [0u8; 16];
    k[0..4].copy_from_slice(&ticket.to_le_bytes());
    k[4..16].copy_from_slice(&MEDIA_TAIL);
    k
}
