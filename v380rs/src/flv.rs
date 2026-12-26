//! Hands ffmpeg every H.264 frame together with the moment it was filmed, as a small FLV stream.
//!
//! A bare H.264 pipe has no clock, so ffmpeg trusted the 20 fps written in the stream. The camera
//! really sends about 19 fps by day and 10 by night: "2 minute" clips took 2 to 4 minutes to fill,
//! and night footage played at double speed.

pub const HEADER: [u8; 13] = *b"FLV\x01\x01\x00\x00\x00\x09\x00\x00\x00\x00";

/// NAL units of an Annex-B frame, without start codes and zero padding.
fn nals(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i..i + 3] == [0, 0, 1] {
            starts.push(i);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::new();
    for (n, &s) in starts.iter().enumerate() {
        let mut unit = &data[s + 3..starts.get(n + 1).copied().unwrap_or(data.len())];
        while let [rest @ .., 0] = unit {
            unit = rest;
        }
        if !unit.is_empty() {
            out.push(unit);
        }
    }
    out
}

/// The stream's SPS and PPS, if this frame carries them (key frames do).
pub fn param_sets(frame: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let units = nals(frame);
    let find = |kind: u8| units.iter().find(|u| u[0] & 0x1f == kind).map(|u| u.to_vec());
    find(7).filter(|sps| sps.len() >= 4).zip(find(8))
}

fn tag(ts: u32, body: &[u8]) -> Vec<u8> {
    let len = body.len() as u32;
    let mut t = Vec::with_capacity(body.len() + 15);
    t.push(9); // video
    t.extend_from_slice(&len.to_be_bytes()[1..]);
    t.extend_from_slice(&ts.to_be_bytes()[1..]);
    t.push((ts >> 24) as u8);
    t.extend_from_slice(&[0, 0, 0]);
    t.extend_from_slice(body);
    t.extend_from_slice(&(len + 11).to_be_bytes());
    t
}

/// First tag of a stream: tells the decoder about the SPS and PPS.
pub fn config_tag(sps: &[u8], pps: &[u8]) -> Vec<u8> {
    let mut b = vec![0x17, 0, 0, 0, 0, 1, sps[1], sps[2], sps[3], 0xff, 0xe1];
    b.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    b.extend_from_slice(sps);
    b.push(1);
    b.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    b.extend_from_slice(pps);
    tag(0, &b)
}

/// One frame at `ts` ms. None if it holds no picture.
pub fn frame_tag(ts: u32, frame: &[u8]) -> Option<Vec<u8>> {
    let units = nals(frame);
    let has = |kind: u8| units.iter().any(|u| u[0] & 0x1f == kind);
    if !has(1) && !has(5) {
        return None;
    }
    let mut b = vec![if has(5) { 0x17 } else { 0x27 }, 1, 0, 0, 0];
    for u in units.iter().filter(|u| !matches!(u[0] & 0x1f, 7 | 8 | 9)) {
        b.extend_from_slice(&(u.len() as u32).to_be_bytes());
        b.extend_from_slice(u);
    }
    Some(tag(ts, &b))
}

/// Turns the camera's capture times into one steady, always increasing timeline (ms).
/// `now` is our own clock, also in ms.
#[derive(Default)]
pub struct Clock {
    out: f64,
    prev_now: f64,
    prev_cam: Option<u64>,
}

impl Clock {
    /// The next frame comes from a new connection: measure the gap on our own clock.
    pub fn reconnected(&mut self) {
        self.prev_cam = None;
    }

    pub fn stamp(&mut self, now: f64, cam: u64) -> u32 {
        let mut step = now - self.prev_now;
        if let Some(prev) = self.prev_cam {
            // the camera's own spacing is smoother than network arrival; ignore it only when
            // its clock was changed
            let d = cam as f64 - prev as f64;
            if d > 0.0 && d < 5000.0 {
                step = d;
            }
        }
        let mut t = self.out + step;
        if (now - t).abs() > 10_000.0 {
            t = now;
        } else {
            t += (now - t) * 0.002; // follow our clock gently, so the two never drift apart
        }
        self.out = t.max(self.out + 1.0);
        self.prev_now = now;
        self.prev_cam = Some(cam);
        self.out.round() as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_a_key_frame() {
        let f = [0, 0, 1, 0x67, 1, 2, 3, 0, 0, 0, 1, 0x68, 9, 0, 0, 1, 0x65, 7, 0, 0];
        assert_eq!(nals(&f), vec![&[0x67u8, 1, 2, 3][..], &[0x68, 9], &[0x65, 7]]);
        assert_eq!(param_sets(&f), Some((vec![0x67, 1, 2, 3], vec![0x68, 9])));
        let t = frame_tag(0x0102_0304, &f).unwrap();
        assert_eq!(&t[..8], &[9, 0, 0, 11, 2, 3, 4, 1]); // size, then time as low 24 bits + high 8
        assert_eq!(&t[11..], &[0x17, 1, 0, 0, 0, 0, 0, 0, 2, 0x65, 7, 0, 0, 0, 22]);
    }

    #[test]
    fn skips_frames_without_a_picture() {
        assert_eq!(frame_tag(0, &[0, 0, 1, 0x67, 1, 2, 3]), None);
        assert_eq!(param_sets(&[0, 0, 1, 0x41, 5]), None);
    }

    /// Feeds `n` frames `gap` ms apart; arrival is late by up to 150 ms. Returns the last stamp.
    fn run(c: &mut Clock, from: f64, cam0: u64, gap: f64, n: u32) -> u32 {
        let mut last = c.out.round() as u32;
        for i in 0..n {
            let t = f64::from(i) * gap;
            let late = f64::from((i * 37) % 150);
            let s = c.stamp(from + t + late, cam0 + t as u64);
            assert!(s > last || (i == 0 && s == last), "time went back at frame {i}: {last} -> {s}");
            last = s;
        }
        last
    }

    #[test]
    fn half_an_hour_lasts_half_an_hour() {
        for fps in [10.0, 19.0] {
            let n = (1800.0 * fps) as u32;
            let end = run(&mut Clock::default(), 0.0, 1_798_252_270_000, 1000.0 / fps, n);
            assert!((f64::from(end) - 1_800_000.0).abs() < 500.0, "{fps} fps ended at {end}");
        }
    }

    #[test]
    fn survives_reconnects_and_camera_clock_changes() {
        let mut c = Clock::default();
        run(&mut c, 0.0, 5_000_000, 100.0, 600); // one minute
        c.reconnected();
        let end = run(&mut c, 80_000.0, 5_090_000, 100.0, 600); // back 20 s later
        assert!((f64::from(end) - 140_000.0).abs() < 1000.0, "ended at {end}");
        let end = run(&mut c, 140_100.0, 1_000, 100.0, 600); // camera clock set back, no reconnect
        assert!((f64::from(end) - 200_000.0).abs() < 1000.0, "ended at {end}");
        let end = run(&mut c, 200_200.0, 9_000_000_000, 100.0, 600); // and far forward
        assert!((f64::from(end) - 260_000.0).abs() < 1000.0, "ended at {end}");
    }
}
