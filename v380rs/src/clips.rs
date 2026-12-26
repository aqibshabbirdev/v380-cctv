//! The clip files on disk.
//!
//! While a clip is being recorded it is a fragmented MP4: a crash or power cut loses only its last
//! few seconds. Browsers handle that format poorly (no length, no seeking), so every clip is
//! rewritten as a normal MP4 once it is complete.
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::process::Command;

pub struct Info {
    pub secs: u64,
    /// False while it is still fragmented: being recorded, or cut off by a crash.
    pub finished: bool,
}

/// Type and end of the MP4 box at `pos`, and where its content starts.
fn box_at(f: &mut File, pos: u64, limit: u64) -> Option<([u8; 4], u64, u64)> {
    let mut h = [0u8; 16];
    f.seek(SeekFrom::Start(pos)).ok()?;
    f.read_exact(&mut h[..8]).ok()?;
    let (size, head) = match u32::from_be_bytes(h[..4].try_into().unwrap()) {
        0 => (limit - pos, 8),
        1 => {
            f.read_exact(&mut h[8..]).ok()?;
            (u64::from_be_bytes(h[8..].try_into().unwrap()), 16)
        }
        n => (u64::from(n), 8),
    };
    if size < head {
        return None;
    }
    Some((h[4..8].try_into().unwrap(), pos.checked_add(size)?, pos + head))
}

/// Length and state of a clip, from its index alone. None if it can't be played.
pub fn info(path: &Path) -> Option<Info> {
    let mut f = File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let mut pos = 0;
    let (mut at, end) = loop {
        if pos + 8 > len {
            return None;
        }
        let (kind, end, body) = box_at(&mut f, pos, len)?;
        if &kind == b"moov" {
            break (body, end.min(len));
        }
        pos = end;
    };
    let mut out = Info { secs: 0, finished: true };
    while at + 8 <= end {
        let (kind, next, body) = box_at(&mut f, at, end)?;
        if &kind == b"mvhd" {
            let mut b = [0u8; 32];
            f.seek(SeekFrom::Start(body)).ok()?;
            f.read_exact(&mut b).ok()?;
            let u32_at = |i: usize| u64::from(u32::from_be_bytes(b[i..i + 4].try_into().unwrap()));
            let (scale, dur) = if b[0] == 1 {
                (u32_at(20), u64::from_be_bytes(b[24..32].try_into().unwrap()))
            } else {
                (u32_at(12), u32_at(16))
            };
            out.secs = (dur + scale / 2).checked_div(scale).unwrap_or(0);
        } else if &kind == b"mvex" {
            out.finished = false;
        }
        at = next;
    }
    Some(out)
}

/// Clip files of one camera, oldest first.
pub fn list(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir).into_iter().flatten().flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "mp4"))
        .collect();
    v.sort();
    v
}

/// Copy `src` into a normal MP4 (no re-encoding), with the index first so it starts at once.
pub async fn remux(src: &Path, dst: &Path) -> bool {
    let done = Command::new("nice")
        .args(["-n", "19", "ffmpeg", "-nostdin", "-y", "-loglevel", "error",
               "-fflags", "+discardcorrupt", "-i"])
        .arg(src)
        .args(["-map", "0:v", "-c", "copy", "-movflags", "+faststart", "-f", "mp4"])
        .arg(dst)
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
        .status().await;
    matches!(done, Ok(s) if s.success()) && info(dst).is_some_and(|i| i.finished && i.secs > 0)
}

/// Turn a completed fragmented clip into a normal MP4, in place.
pub async fn finish(path: &Path) -> bool {
    let tmp = path.with_extension("tmp");
    let Ok(old) = std::fs::metadata(path) else { return false };
    let mut ok = remux(path, &tmp).await
        // never swap in a copy that lost a good part of the footage
        && std::fs::metadata(&tmp).is_ok_and(|m| m.len() * 10 >= old.len() * 8);
    if ok {
        // keep the time the clip ended: clean-up goes by it
        if let (Ok(t), Ok(f)) = (old.modified(), File::options().write(true).open(&tmp)) {
            f.set_modified(t).ok();
        }
        ok = std::fs::rename(&tmp, path).is_ok();
    }
    if !ok {
        std::fs::remove_file(&tmp).ok();
    }
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mp4_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        [&(body.len() as u32 + 8).to_be_bytes()[..], kind, body].concat()
    }

    /// Writes the boxes to a file and reads them back as a clip: (seconds, finished).
    fn read(name: &str, boxes: &[Vec<u8>]) -> Option<(u64, bool)> {
        let p = std::env::temp_dir().join(format!("v380rs-{}-{name}.mp4", std::process::id()));
        std::fs::write(&p, boxes.concat()).unwrap();
        let i = info(&p);
        std::fs::remove_file(&p).ok();
        i.map(|i| (i.secs, i.finished))
    }

    #[test]
    fn reads_length_and_state() {
        let mut head = [0u8; 100];
        head[12..16].copy_from_slice(&1000u32.to_be_bytes());
        let empty = mp4_box(b"mvhd", &head);
        head[16..20].copy_from_slice(&1_799_600u32.to_be_bytes());
        let half_hour = mp4_box(b"mvhd", &head);
        let mut head = [0u8; 112];
        head[0] = 1; // 64-bit times
        head[20..24].copy_from_slice(&1000u32.to_be_bytes());
        head[24..32].copy_from_slice(&60_000u64.to_be_bytes());
        let minute = mp4_box(b"mvhd", &head);
        let (ftyp, data) = (mp4_box(b"ftyp", b"isom0000"), mp4_box(b"mdat", &[0; 5000]));

        let index_last = [ftyp.clone(), data.clone(), mp4_box(b"moov", &half_hour)];
        assert_eq!(read("last", &index_last), Some((1800, true)));
        assert_eq!(read("first", &[ftyp.clone(), mp4_box(b"moov", &minute), data.clone()]), Some((60, true)));
        let running = mp4_box(b"moov", &[empty.clone(), mp4_box(b"mvex", &[])].concat());
        assert_eq!(read("running", &[ftyp.clone(), running]), Some((0, false)));
        assert_eq!(read("empty", &[ftyp.clone(), mp4_box(b"moov", &empty)]), Some((0, true)));
        assert_eq!(read("no-index", &[ftyp.clone(), data]), None);
        assert_eq!(read("cut-off", &[ftyp, vec![0, 0]]), None);
        assert_eq!(read("nothing", &[]), None);
    }
}
