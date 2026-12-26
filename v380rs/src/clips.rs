//! The clip files on disk.
//!
//! `rec/<camera>/` holds whole clips, one for every half hour. What is being recorded sits in
//! `rec/<camera>/parts/`: every connection to the camera starts a new part, so a dropout, a restart
//! or a crash ends a part, never a clip. Once the half hour is over, its parts become one clip.
//!
//! Parts are fragmented MP4s: a crash or power cut loses only their last few seconds. Browsers
//! handle that format poorly (no length, no seeking), so clips are normal MP4s.
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

/// Which clip: the day, and the clip's number on that day.
pub type Slot = (String, u32);

/// The local time, written the way clips are named: 2026-12-26_16-30-03.
pub fn now() -> String {
    // SAFETY: all zeros is a valid tm, and the two calls write to nothing else
    let t = unsafe {
        let mut t: libc::tm = std::mem::zeroed();
        libc::localtime_r(&libc::time(std::ptr::null_mut()), &mut t);
        t
    };
    format!("{:04}-{:02}-{:02}_{:02}-{:02}-{:02}",
            t.tm_year + 1900, t.tm_mon + 1, t.tm_mday, t.tm_hour, t.tm_min, t.tm_sec)
}

/// The clip that a file name (or time) belongs to when clips last `clip` seconds, and how many
/// seconds into that clip it lies.
pub fn place(name: &str, clip: u32) -> Option<(Slot, u32)> {
    let (day, time) = name.get(..19)?.split_once('_')?;
    let mut secs = 0;
    for n in time.split('-') {
        secs = secs * 60 + n.parse::<u32>().ok()?;
    }
    Some(((day.into(), secs / clip), secs % clip))
}

pub struct Info {
    pub secs: u64,
    /// How much of the half hour has no picture, because the camera or the app was away.
    pub missing: u64,
    /// False if it is still fragmented: cut off by a crash.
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
    let mut out = Info { secs: 0, missing: 0, finished: true };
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
        } else if &kind == b"udta" {
            let mut b = vec![0; next.min(end).saturating_sub(body).min(4096) as usize];
            f.seek(SeekFrom::Start(body)).ok()?;
            f.read_exact(&mut b).ok()?;
            let note = b.windows(MISSING.len()).position(|w| w == MISSING.as_bytes());
            out.missing = note.map_or(0, |i| {
                b[i + MISSING.len()..].iter().take_while(|c| c.is_ascii_digit())
                    .fold(0, |n, c| n * 10 + u64::from(c - b'0'))
            });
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

/// A camera's parts by the clip they belong to, oldest first.
pub fn parts(dir: &Path, clip: u32) -> BTreeMap<Slot, Vec<PathBuf>> {
    let mut all: BTreeMap<Slot, Vec<PathBuf>> = BTreeMap::new();
    for p in list(dir) {
        if let Some((slot, _)) = place(&name(&p), clip) {
            all.entry(slot).or_default().push(p);
        }
    }
    all
}

pub fn name(p: &Path) -> String {
    p.file_name().unwrap_or_default().to_string_lossy().into()
}

/// Where a file goes in `dir`. Never over another one: if the clock was set back, two clips can have
/// the same name.
fn free(dir: &Path, file: &Path) -> PathBuf {
    let stem = name(&file.with_extension(""));
    let other = |n: u32| dir.join(format!("{stem}-{n}.mp4"));
    std::iter::once(dir.join(format!("{stem}.mp4"))).chain((2..).map(other))
        .find(|p| !p.exists()).unwrap_or_default()
}

/// Length in seconds and number of pictures. None if there is no picture in the file.
async fn probe(path: &Path) -> Option<(f64, u64)> {
    let out = Command::new("nice")
        .args(["-n", "19", "ffprobe", "-v", "error", "-fflags", "+discardcorrupt",
               "-select_streams", "v:0", "-count_packets",
               "-show_entries", "stream=duration,nb_read_packets", "-of", "default=nw=1"])
        .arg(path)
        .stdin(Stdio::null()).stderr(Stdio::null())
        .output().await.ok()?;
    let txt = String::from_utf8_lossy(&out.stdout);
    let get = |key: &str| txt.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('='));
    let frames = get("nb_read_packets")?.parse().ok().filter(|n| *n > 0)?;
    Some((get("duration").and_then(|d| d.parse().ok()).unwrap_or(0.0), frames))
}

/// A stretch of recording without a break.
pub struct Part {
    path: PathBuf,
    /// The second of the day it began.
    start: u32,
    secs: f64,
    frames: u64,
}

impl Part {
    /// None if there is no picture in the file.
    pub async fn read(path: &Path) -> Option<Part> {
        let (secs, frames) = probe(path).await?;
        let start = place(&name(path), 24 * 3600)?.1;
        Some(Part { path: path.canonicalize().ok()?, start, secs, frames })
    }
}

/// The comment in a clip that says how much of it is missing.
const MISSING: &str = "seconds without a picture: ";

/// Join parts, oldest first, into one normal MP4 (no re-encoding), with the index first so it starts
/// at once. While the camera was away the last picture stands still: a minute of video is always a
/// minute on the clock. `clip` is how long the clip should be, in seconds.
pub async fn join(parts: &[Part], clip: u32, dst: &Path) -> bool {
    let mut script = String::from("ffconcat version 1.0\n");
    let (mut at, mut end, mut frames) = (0.0, 0.0, 0);
    for p in parts {
        let from = f64::from(p.start.saturating_sub(parts[0].start)).max(end);
        if frames > 0 {
            script += &format!("duration {:.3}\n", from - at);
        }
        script += &format!("file 'file:{}'\n", p.path.to_string_lossy().replace('\'', r"'\''"));
        (at, end, frames) = (from, from + p.secs, frames + p.frames);
    }
    let missing = f64::from(clip) - parts.iter().map(|p| p.secs).sum::<f64>();
    let run = async {
        let mut ff = Command::new("nice")
            .args(["-n", "19", "ffmpeg", "-y", "-loglevel", "error", "-fflags", "+discardcorrupt",
                   "-f", "concat", "-safe", "0", "-protocol_whitelist", "file,pipe", "-i", "pipe:0",
                   "-map", "0:v", "-c", "copy", "-movflags", "+faststart", "-metadata"])
            .arg(format!("comment={MISSING}{:.0}", missing.max(0.0)))
            .args(["-f", "mp4"])
            .arg(dst)
            .stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null())
            .spawn()?;
        if let Some(mut stdin) = ff.stdin.take() {
            stdin.write_all(script.as_bytes()).await?;
        }
        ff.wait().await
    };
    let done: io::Result<_> = run.await;
    done.is_ok_and(|s| s.success()) && probe(dst).await.is_some_and(|(_, n)| n >= frames)
}

/// Make one clip of `clip` seconds in `dir` of the parts of a half hour that is over. A part is
/// deleted only once all its pictures are in the clip; if they can't be joined, they move to `dir`
/// as they are.
pub async fn store(files: &[PathBuf], clip: u32, dir: &Path) -> io::Result<()> {
    let mut parts = Vec::new();
    for f in files {
        match Part::read(f).await {
            Some(p) => parts.push(p),
            // the connection broke before the first picture
            None if f.metadata()?.len() < 10_000 => std::fs::remove_file(f)?,
            None => std::fs::rename(f, free(dir, f))?,
        }
    }
    let (Some(first), Some(last)) = (parts.first(), parts.last()) else { return Ok(()) };
    let ended = last.path.metadata()?.modified()?;
    let frames: u64 = parts.iter().map(|p| p.frames).sum();

    // a crash right after the rename below leaves parts that are in the clip already
    let clip_file = dir.join(name(&first.path));
    let stored = clip_file.metadata().and_then(|m| m.modified()).is_ok_and(|t| t >= ended)
        && probe(&clip_file).await.is_some_and(|(_, n)| n >= frames);
    if !stored {
        let tmp = first.path.with_extension("tmp");
        if !join(&parts, clip, &tmp).await {
            std::fs::remove_file(&tmp).ok();
            for p in &parts {
                std::fs::rename(&p.path, free(dir, &p.path))?;
            }
            return Err(io::Error::other("ffmpeg failed"));
        }
        let f = File::options().write(true).open(&tmp)?;
        f.set_modified(ended)?; // clean-up goes by the time a clip ended
        f.sync_all()?;
        std::fs::rename(&tmp, free(dir, &first.path))?;
    }
    // the first one last: its name leads to the clip if this is interrupted
    for p in parts.iter().rev() {
        std::fs::remove_file(&p.path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mp4_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        [&(body.len() as u32 + 8).to_be_bytes()[..], kind, body].concat()
    }

    fn temp(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("v380rs-{}-{name}", std::process::id()))
    }

    /// Writes the boxes to a file and reads them back as a clip: (seconds, finished).
    fn read(name: &str, boxes: &[Vec<u8>]) -> Option<(u64, bool)> {
        let p = temp(name);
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

    #[test]
    fn finds_the_clip_of_a_part() {
        let on = |day: &str, n, secs| Some(((day.to_string(), n), secs));
        assert_eq!(place("2026-12-26_16-30-03.mp4", 1800), on("2026-12-26", 33, 3));
        assert_eq!(place("2026-12-26_16-59-59.mp4", 1800), on("2026-12-26", 33, 1799));
        assert_eq!(place("2026-12-27_00-00-00.mp4", 1800), on("2026-12-27", 0, 0));
        assert_eq!(place("so-far-1798286559503.mp4", 1800), None);
        assert_eq!(place("x.mp4", 1800), None);
        assert!(place(&now(), 1800).is_some_and(|(slot, _)| slot > ("2026-01-01".into(), 0)));
        assert!(("2026-12-26".to_string(), 47) < ("2026-12-27".to_string(), 0));
    }

    /// Records 3 seconds at 10 frames a second, the way the app does.
    fn record(file: &Path) {
        let ok = std::process::Command::new("ffmpeg")
            .args(["-nostdin", "-y", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc=s=160x120:r=10:d=3",
                   "-c:v", "libx264", "-bf", "0", "-g", "10", "-movflags",
                   "+frag_keyframe+empty_moov+default_base_moof"])
            .arg(file).status().unwrap();
        assert!(ok.success());
    }

    #[tokio::test]
    async fn makes_one_clip_of_many_parts() {
        let dir = temp("it's a camera");
        let parts = dir.join("parts");
        std::fs::create_dir_all(&parts).unwrap();
        let names = ["2026-01-01_10-00-02", "2026-01-01_10-00-10", "2026-01-01_10-00-15"];
        let files = names.map(|n| parts.join(format!("{n}.mp4")));
        let clip = dir.join("2026-01-01_10-00-02.mp4");
        let left = || super::parts(&parts, 1800).into_values().flatten().count();

        for f in &files {
            record(f);
        }
        let backup = files.each_ref().map(|f| std::fs::read(f).unwrap());
        std::fs::write(parts.join("2026-01-01_10-00-14.mp4"), [0; 48]).unwrap(); // broke at once
        std::fs::write(parts.join("2026-01-01_10-00-19.mp4"), [7; 20_000]).unwrap(); // unreadable
        let groups = super::parts(&parts, 1800);
        assert_eq!(groups.len(), 1);
        store(&groups[&("2026-01-01".into(), 20)], 1800, &dir).await.unwrap();
        let i = info(&clip).unwrap();
        // 3 s of video, 5 s away, 3 s, 2 s away, 3 s
        assert_eq!((i.secs, i.missing, i.finished), (16, 1791, true));
        assert_eq!(probe(&clip).await.unwrap().1, 90);
        assert_eq!(left(), 0);
        assert!(dir.join("2026-01-01_10-00-19.mp4").exists());

        // crashed while deleting the parts: they are in the clip already
        for (f, data) in files.iter().zip(&backup).take(2) {
            std::fs::write(f, data).unwrap();
            let ended = clip.metadata().unwrap().modified().unwrap();
            File::options().write(true).open(f).unwrap().set_modified(ended).unwrap();
        }
        store(&files[..2], 1800, &dir).await.unwrap();
        assert_eq!((info(&clip).unwrap().secs, left(), list(&dir).len()), (16, 0, 2));

        // the clock went back an hour: same names, other pictures
        std::fs::write(&files[0], &backup[0]).unwrap();
        store(&files[..1], 1800, &dir).await.unwrap();
        assert_eq!((info(&clip).unwrap().secs, left(), list(&dir).len()), (16, 0, 3));
        assert_eq!(info(&dir.join("2026-01-01_10-00-02-2.mp4")).unwrap().secs, 3);

        // power cut in the middle of a part: everything before it is kept
        std::fs::write(&files[1], &backup[1][..backup[1].len() * 2 / 3]).unwrap();
        std::fs::write(&files[2], &backup[2]).unwrap();
        store(&files[1..], 1800, &dir).await.unwrap();
        let i = info(&dir.join("2026-01-01_10-00-10.mp4")).unwrap();
        assert_eq!((i.secs, i.finished, left()), (8, true, 0));

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
