//! v380rs — a self-contained V380 camera app: discover, live view, record, control.
//! Replaces the vendor phone app for day-to-day use. LAN only, no cloud.
mod clips;
mod discovery;
mod flv;
mod proto;
mod ptz;

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{mpsc, Mutex};
use tokio::time::{sleep, timeout, Duration};

/// How long a camera may take to let us in.
const CONNECT: Duration = Duration::from_secs(10);
/// It sends 10 to 20 pictures a second. When nothing comes for this long, a new connection brings
/// the picture back sooner than waiting for the old one.
const SILENT: Duration = Duration::from_secs(6);
/// FLV counts time in 32 bits of ms (49 days), so ffmpeg gets a fresh start before that.
const MAX_RUN: Duration = Duration::from_secs(40 * 86400);

/// A line in the log, with the local time.
macro_rules! log {
    ($($arg:tt)*) => { eprintln!("{} {}", clips::now(), format_args!($($arg)*)) };
}

type Ctrl = Arc<Mutex<HashMap<String, mpsc::Sender<Vec<u8>>>>>;

#[derive(Clone)]
struct Cam {
    name: String,
    ip: String,
    dev: u32,
    user: String,
    pass: String,
}

struct App {
    base: PathBuf,
    /// Grows when a camera is added from the web page.
    cams: std::sync::RwLock<Vec<Cam>>,
    port: u16,
    record: bool,
    clip_minutes: u32,
    /// Cameras whose newest part is still being written.
    writing: std::sync::Mutex<HashSet<String>>,
}

impl App {
    fn cams(&self) -> Vec<Cam> {
        self.cams.read().unwrap().clone()
    }

    /// Where a camera's clips are.
    fn rec(&self, cam: &str) -> PathBuf {
        self.base.join("rec").join(cam)
    }

    fn clip_secs(&self) -> u32 {
        self.clip_minutes * 60
    }

    /// The parts of every clip that is over, and those of the clip being recorded now.
    fn parts(&self, cam: &str) -> (Vec<Vec<PathBuf>>, Vec<PathBuf>) {
        let mut all = clips::parts(&self.rec(cam).join("parts"), self.clip_secs());
        // checked after listing: a part that starts in between is not in the list, so it can't be
        // mistaken for a completed one
        let writing = self.writing.lock().unwrap().contains(cam);
        let now = clips::place(&clips::now(), self.clip_secs()).map(|(slot, _)| slot);
        let running = all.last_entry().filter(|e| writing || Some(e.key()) >= now.as_ref())
            .map(|e| e.remove()).unwrap_or_default();
        (all.into_values().collect(), running)
    }
}

fn load(base: &PathBuf) -> App {
    let txt = std::fs::read_to_string(base.join("cameras.json")).expect("cameras.json");
    let v: serde_json::Value = serde_json::from_str(&txt).expect("bad cameras.json");
    let mut cams = Vec::new();
    for c in v["cameras"].as_array().cloned().unwrap_or_default() {
        let dev = c["dev"].as_u64().unwrap_or(0) as u32;
        let key = dev.to_string();
        let cred = &v[&key];
        cams.push(Cam {
            name: c["name"].as_str().unwrap_or("cam").to_string(),
            ip: c["ip"].as_str().unwrap_or("").to_string(),
            dev,
            user: cred["user"].as_str().unwrap_or("admin").to_string(),
            pass: cred["password"].as_str().unwrap_or("").to_string(),
        });
    }
    App {
        base: base.clone(),
        cams: cams.into(),
        port: 8089,
        record: true,
        clip_minutes: 30,
        writing: Default::default(),
    }
}

fn spawn_ffmpeg(app: &App, name: &str) -> Child {
    let web = app.base.join("web").join(name);
    let rec = app.rec(name).join("parts");
    std::fs::create_dir_all(&web).ok();
    std::fs::create_dir_all(&rec).ok();
    let mut cmd = Command::new("nice");
    cmd.args(["-n", "19", "ffmpeg", "-hide_banner", "-loglevel", "error",
              "-analyzeduration", "500000", "-f", "flv", "-i", "pipe:0",
              "-c", "copy", "-f", "hls", "-hls_time", "2", "-hls_list_size", "6",
              "-hls_flags", "delete_segments+append_list+omit_endlist"]);
    cmd.arg(web.join("index.m3u8"));
    if app.record {
        // cut by the clock, so clips start at :00 and :30 whatever the frame rate, but a tenth of a
        // second late: the clock that names the files lags a few ms, and a name from before the mark
        // would put the part in the wrong half hour
        cmd.args(["-c", "copy", "-f", "segment", "-segment_atclocktime", "1",
                  "-segment_clocktime_offset", "0.1", "-segment_time"]);
        cmd.arg(app.clip_secs().to_string());
        cmd.args(["-segment_format", "mp4", "-segment_format_options",
                  "movflags=+frag_keyframe+empty_moov+default_base_moof:flush_packets=1",
                  "-strftime", "1", "-reset_timestamps", "1"]);
        cmd.arg(rec.join("%Y-%m-%d_%H-%M-%S.mp4"));
    }
    cmd.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
    cmd.spawn().expect("ffmpeg (install it)")
}

/// The ffmpeg that turns the frames of one connection into the live view and the parts on disk.
struct Recorder {
    ff: Child,
    stdin: ChildStdin,
    params: (Vec<u8>, Vec<u8>),
    clock: flv::Clock,
    began: Instant,
}

impl Recorder {
    async fn start(app: &App, name: &str, params: (Vec<u8>, Vec<u8>)) -> Recorder {
        if app.record {
            app.writing.lock().unwrap().insert(name.to_string());
        }
        let mut ff = spawn_ffmpeg(app, name);
        let mut stdin = ff.stdin.take().unwrap();
        // a failure here shows up again on the first frame
        let _ = stdin.write_all(&flv::HEADER).await;
        let _ = stdin.write_all(&flv::config_tag(&params.0, &params.1)).await;
        Recorder { ff, stdin, params, clock: flv::Clock::default(), began: Instant::now() }
    }

    async fn write(&mut self, f: &proto::Frame) -> io::Result<()> {
        let now = self.began.elapsed().as_secs_f64() * 1000.0;
        match flv::frame_tag(self.clock.stamp(now, f.cam_ms), &f.data) {
            Some(tag) => self.stdin.write_all(&tag).await,
            None => Ok(()),
        }
    }

    /// Let ffmpeg write out what it still holds and close the part.
    async fn stop(mut self, app: &App, name: &str) {
        drop(self.stdin);
        if timeout(Duration::from_secs(20), self.ff.wait()).await.is_err() {
            let _ = self.ff.kill().await;
        }
        app.writing.lock().unwrap().remove(name);
    }
}

/// Wait for the camera, but not forever: one that loses power never closes the connection.
async fn answer<T>(limit: Duration, work: impl Future<Output = io::Result<T>>) -> io::Result<T> {
    timeout(limit, work).await.unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()))
}

/// Log in and open the video stream.
async fn connect(cam: &Cam) -> io::Result<(TcpStream, proto::Login, proto::StreamInfo)> {
    let lg = proto::login(&cam.ip, cam.dev, &cam.user, &cam.pass).await?;
    if lg.result != 1001 {
        let msg = format!("login refused ({})", lg.result);
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, msg));
    }
    let (stream, info) = proto::open_stream(&cam.ip, cam.dev, lg.ticket, true).await?;
    Ok((stream, lg, info))
}

async fn camera_task(app: Arc<App>, cam: Cam, ctrl: Ctrl) {
    let mut last_frame: Option<Instant> = None;
    let mut unreachable = false;
    loop {
        let (stream, lg, info) = match answer(CONNECT, connect(&cam)).await {
            Ok(x) => x,
            Err(e) => {
                // once is enough: this can go on for hours
                if !std::mem::replace(&mut unreachable, true) {
                    log!("[{}] can't connect: {e}", cam.name);
                }
                let refused = e.kind() == io::ErrorKind::PermissionDenied;
                sleep(Duration::from_secs(if refused { 10 } else { 2 })).await;
                continue;
            }
        };
        unreachable = false;
        let gap = last_frame.map(|t| format!(", {} s without a picture", t.elapsed().as_secs()));
        log!("[{}] live {}x{} dev_ver={} comm_ver={}{}", cam.name, info.width, info.height,
             lg.dev_ver, info.comm_ver, gap.unwrap_or_default());
        let (mut rd, mut wr) = stream.into_split();

        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(16);
        ctrl.lock().await.insert(cam.name.clone(), tx);
        let writer = tokio::spawn(async move {
            while let Some(b) = rx.recv().await {
                if wr.write_all(&b).await.is_err() {
                    break;
                }
            }
        });

        let key = proto::media_key(lg.ticket);
        let decrypt = lg.dev_ver > 30 && info.comm_ver != 21;
        let mut vbuf = Vec::new();
        let mut started = false;
        let mut rec: Option<Recorder> = None;
        let why = loop {
            let frame = proto::read_video_frame(&mut rd, &key, decrypt, &mut vbuf, &mut started);
            let f = match answer(SILENT, frame).await {
                Ok(Some(f)) => f,
                Ok(None) => continue,
                Err(e) => break e,
            };
            last_frame = Some(Instant::now());
            if let Some(params) = flv::param_sets(&f.data) {
                // same ffmpeg as long as the picture format stays the same
                let stale = |r: &mut Recorder| r.params != params || r.began.elapsed() > MAX_RUN;
                if let Some(r) = rec.take_if(stale) {
                    r.stop(&app, &cam.name).await;
                }
                if rec.is_none() {
                    rec = Some(Recorder::start(&app, &cam.name, params).await);
                }
            }
            let Some(r) = rec.as_mut() else { continue };
            if r.write(&f).await.is_err() {
                log!("[{}] ffmpeg stopped, starting it again", cam.name);
                if let Some(r) = rec.take() {
                    r.stop(&app, &cam.name).await;
                }
            }
        };
        log!("[{}] connection lost: {why}", cam.name);
        writer.abort();
        ctrl.lock().await.remove(&cam.name);
        if let Some(r) = rec {
            r.stop(&app, &cam.name).await;
        }
        // parts are named by the second, so never two in the same one
        sleep(Duration::from_secs(1)).await;
    }
}

/// Make one clip of the parts of every half hour that is over.
async fn finish_loop(app: Arc<App>) {
    // clips left unfinished by an older version of this app, or when joining failed
    for cam in &app.cams() {
        let dir = app.rec(&cam.name);
        std::fs::create_dir_all(dir.join("parts")).ok();
        for p in clips::list(&dir) {
            if clips::info(&p).is_some_and(|i| !i.finished) {
                std::fs::rename(&p, dir.join("parts").join(clips::name(&p))).ok();
            }
        }
    }
    loop {
        let mut pause = 2;
        for cam in &app.cams() {
            for parts in app.parts(&cam.name).0 {
                if let Err(e) = clips::store(&parts, app.clip_secs(), &app.rec(&cam.name)).await {
                    log!("[{}] could not join {} parts from {}: {e}",
                         cam.name, parts.len(), clips::name(&parts[0]));
                    pause = 60;
                }
            }
            // copies made by copy_so_far; two hours is long enough to have watched one
            for p in clips::list(&app.base.join("web").join(&cam.name)) {
                let age = p.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
                if age.is_some_and(|a| a.as_secs() > 7200) {
                    std::fs::remove_file(&p).ok();
                }
            }
        }
        sleep(Duration::from_secs(pause)).await;
    }
}

/// A playable copy of the clip being recorded, as far as it goes. Returns its web path.
async fn copy_so_far(app: &App, cam: &str) -> Option<String> {
    let cam = &app.cams().into_iter().find(|c| c.name == cam)?.name;
    let mut parts = Vec::new();
    for p in app.parts(cam).1 {
        parts.extend(clips::Part::read(&p).await);
    }
    let ms = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_millis();
    let name = format!("so-far-{ms}.mp4");
    let to = app.base.join("web").join(cam).join(&name);
    let copied = !parts.is_empty() && clips::join(&parts, app.clip_secs(), &to).await;
    copied.then(|| format!("/{cam}/{name}"))
}

fn rclone_path() -> String {
    std::env::var("HOME").map(|h| format!("{h}/.local/bin/rclone")).unwrap_or("rclone".into())
}

async fn has_drive() -> bool {
    let out = Command::new(rclone_path()).arg("listremotes").output().await;
    matches!(out, Ok(o) if String::from_utf8_lossy(&o.stdout).contains("gdrive:"))
}

/// Upload finished recordings to Drive (if connected), keep only 3 days.
async fn storage_loop(app: Arc<App>) {
    const KEEP_DAYS: u64 = 3;
    let rc = rclone_path();
    loop {
        sleep(Duration::from_secs(120)).await;
        let drive = has_drive().await;
        for cam in &app.cams() {
            let local = app.rec(&cam.name);
            if !local.is_dir() {
                continue;
            }
            if drive {
                let dst = format!("gdrive:cctv/{}", cam.name);
                let _ = Command::new("nice").args(["-n", "19"]).arg(&rc)
                    .arg("move").arg(&local).arg(&dst)
                    // not the parts: they are still needed here
                    .args(["--max-depth", "1", "--min-age", "2m", "--transfers", "1", "--no-traverse", "-q"])
                    .status().await;
                let _ = Command::new("nice").args(["-n", "19"]).arg(&rc)
                    .arg("delete").arg(&dst)
                    .args(["--min-age", &format!("{}h", KEEP_DAYS * 24), "-q"])
                    .status().await;
            } else if let Ok(rd) = std::fs::read_dir(&local) {
                let cut = std::time::SystemTime::now()
                    - Duration::from_secs(KEEP_DAYS * 86400);
                for e in rd.flatten() {
                    if let Ok(m) = e.metadata() {
                        if m.modified().map(|t| t < cut).unwrap_or(false) {
                            let _ = std::fs::remove_file(e.path());
                        }
                    }
                }
            }
        }
    }
}

async fn send_ctrl(ctrl: &Ctrl, cam: &str, bytes: Vec<u8>) -> bool {
    let g = ctrl.lock().await;
    if let Some(tx) = g.get(cam) {
        tx.send(bytes).await.is_ok()
    } else {
        false
    }
}

fn ctype(path: &str) -> &'static str {
    if path.ends_with(".m3u8") {
        "application/vnd.apple.mpegurl"
    } else if path.ends_with(".ts") {
        "video/mp2t"
    } else if path.ends_with(".js") {
        "application/javascript"
    } else if path.ends_with(".json") {
        "application/json"
    } else if path.ends_with(".mp4") {
        "video/mp4"
    } else if path.ends_with(".jpg") || path.ends_with(".jpeg") {
        "image/jpeg"
    } else if path.ends_with(".png") {
        "image/png"
    } else {
        "text/html; charset=utf-8"
    }
}

/// The body of a request whose head (and maybe more) is in `buf`. None if empty, too long or cut off.
async fn read_body(sock: &mut TcpStream, buf: &[u8], max: usize) -> Option<Vec<u8>> {
    let hend = buf.windows(4).position(|w| w == b"\r\n\r\n")? + 4;
    let head = String::from_utf8_lossy(&buf[..hend]);
    let clen: usize = head.lines()
        .find(|l| l.to_ascii_lowercase().starts_with("content-length:"))
        .and_then(|l| l.split(':').nth(1))
        .and_then(|v| v.trim().parse().ok())
        .filter(|n| (1..=max).contains(n))?;
    let mut body = buf[hend..].to_vec();
    let mut tmp = [0u8; 8192];
    while body.len() < clen {
        match sock.read(&mut tmp).await {
            Ok(n) if n > 0 => body.extend_from_slice(&tmp[..n]),
            _ => return None,
        }
    }
    body.truncate(clen);
    Some(body)
}

async fn send_json(sock: &mut TcpStream, v: &serde_json::Value) {
    let j = v.to_string();
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n{}",
        j.len(), j);
    let _ = sock.write_all(resp.as_bytes()).await;
}

/// Check the password with the camera, save it in cameras.json and start watching it.
/// The address comes from a scan, never from the request.
async fn add_camera(app: &Arc<App>, ctrl: &Ctrl, req: &serde_json::Value) -> Result<String, String> {
    static ONE_AT_A_TIME: Mutex<()> = Mutex::const_new(());
    let _one = ONE_AT_A_TIME.lock().await;
    let text = |k: &str| req[k].as_str().unwrap_or("").to_string();
    let name = text("name").trim().replace(' ', "-");
    if name.is_empty() || name.len() > 24
        || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Err("Name: use up to 24 English letters, numbers, - or _".into());
    }
    // a folder that is already there may hold recordings, and old files in it would get deleted
    let taken = app.cams().iter().any(|c| c.name.eq_ignore_ascii_case(&name));
    if taken || ["rec", "api"].contains(&name.as_str())
        || app.rec(&name).exists() || app.base.join("web").join(&name).exists() {
        return Err("This name is already used, choose another".into());
    }
    let dev = req["dev"].as_u64().and_then(|d| u32::try_from(d).ok()).unwrap_or(0);
    if app.cams().iter().any(|c| c.dev == dev) {
        return Err("This camera is already added".into());
    }
    let found = discovery::discover(2500).await.map_err(|e| format!("Scan failed: {e}"))?;
    let ip = found.into_iter().find(|f| f.dev == dev).map(|f| f.ip)
        .ok_or("The camera did not answer, scan again")?;
    let cam = Cam { name: name.clone(), ip, dev, user: text("user"), pass: text("password") };
    let login = answer(CONNECT, proto::login(&cam.ip, dev, &cam.user, &cam.pass)).await
        .map_err(|e| format!("Could not connect to the camera: {e}"))?;
    if login.result != 1001 {
        return Err(format!("The camera refused this username or password (code {})", login.result));
    }
    save_camera(&app.base, &cam).map_err(|e| format!("Could not save cameras.json: {e}"))?;
    app.cams.write().unwrap().push(cam.clone());
    write_page(app);
    log!("[{name}] added");
    tokio::spawn(camera_task(app.clone(), cam, ctrl.clone()));
    Ok(name)
}

/// Written to a new file first, so a crash can't leave half a cameras.json.
fn save_camera(base: &Path, cam: &Cam) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let (file, new) = (base.join("cameras.json"), base.join("cameras.json.new"));
    let mut v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&file)?)?;
    let bad = || io::Error::new(io::ErrorKind::InvalidData, "unexpected content");
    let top = v.as_object_mut().ok_or_else(bad)?;
    top.insert(cam.dev.to_string(), serde_json::json!({ "user": cam.user, "password": cam.pass }));
    top.entry("cameras").or_insert_with(|| serde_json::json!([])).as_array_mut().ok_or_else(bad)?
        .push(serde_json::json!({ "name": cam.name, "ip": cam.ip, "dev": cam.dev }));
    std::fs::remove_file(&new).ok();
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&new)?;
    f.write_all(serde_json::to_string_pretty(&v)?.as_bytes())?;
    f.sync_all()?;
    std::fs::rename(&new, &file)
}

async fn handle(mut sock: TcpStream, app: Arc<App>, ctrl: Ctrl) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 2048];
    // read request head
    loop {
        match sock.read(&mut tmp).await {
            Ok(0) => return,
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() > 8192 {
                    break;
                }
            }
            Err(_) => return,
        }
    }
    let head = String::from_utf8_lossy(&buf);
    let line = head.lines().next().unwrap_or("");
    let mut it = line.split_whitespace();
    let method = it.next().unwrap_or("");
    let raw = it.next().unwrap_or("/");
    let path = raw.split('?').next().unwrap_or("/");

    // snapshot upload: POST /snap/<cam>?name=snap_<ts>.jpg  (body = image bytes)
    if method == "POST" && path.starts_with("/snap/") {
        let cam = path.trim_start_matches("/snap/");
        if cam.is_empty() || cam.contains('/') || cam.contains("..") {
            let _ = sock.write_all(b"HTTP/1.1 400 Bad\r\nConnection: close\r\n\r\n").await;
            return;
        }
        // requested filename from query, sanitized
        let q = raw.split('?').nth(1).unwrap_or("");
        let reqname = q.split('&').find_map(|kv| kv.strip_prefix("name="))
            .map(|v| v.to_string()).unwrap_or_default();
        let safe: String = reqname.chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-' || *c == '.')
            .collect();
        let fname = if safe.ends_with(".jpg") && safe.len() <= 48 && !safe.contains("..") {
            safe
        } else {
            let secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
            format!("snap_{secs}.jpg")
        };
        let Some(body) = read_body(&mut sock, &buf, 8_000_000).await else {
            let _ = sock.write_all(b"HTTP/1.1 400 Bad\r\nConnection: close\r\n\r\n").await;
            return;
        };
        let dir = app.rec(cam);
        std::fs::create_dir_all(&dir).ok();
        let ok = std::fs::write(dir.join(&fname), &body).is_ok();
        let body = if ok { "ok" } else { "no" };
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
        let _ = sock.write_all(resp.as_bytes()).await;
        return;
    }

    // cameras on this network: GET /api/scan -> JSON [{dev,ip,name}], name is null for a new one
    if method == "GET" && path == "/api/scan" {
        let body = match discovery::discover(2500).await {
            Ok(list) => {
                let cams = app.cams();
                let list: Vec<_> = list.iter().map(|f| serde_json::json!({
                    "dev": f.dev, "ip": f.ip,
                    "name": cams.iter().find(|c| c.dev == f.dev).map(|c| &c.name),
                })).collect();
                serde_json::json!({ "cameras": list })
            }
            Err(e) => serde_json::json!({ "error": format!("Scan failed: {e}") }),
        };
        send_json(&mut sock, &body).await;
        return;
    }

    // add a camera: POST /api/cameras {dev,name,user,password}
    if method == "POST" && path == "/api/cameras" {
        // a page of another site can't send this type without asking first, so it can't add cameras
        let json = head.lines().any(|l| {
            let l = l.to_ascii_lowercase();
            l.starts_with("content-type:") && l.contains("application/json")
        });
        let body = if json { read_body(&mut sock, &buf, 4096).await } else { None };
        let req = body.and_then(|b| serde_json::from_slice(&b).ok());
        let done = match req {
            Some(req) => add_camera(&app, &ctrl, &req).await,
            None => Err("Bad request".into()),
        };
        let body = match done {
            Ok(name) => serde_json::json!({ "name": name }),
            Err(e) => serde_json::json!({ "error": e }),
        };
        send_json(&mut sock, &body).await;
        return;
    }

    // watch the clip that is still being recorded: POST /now/<cam> -> path of a copy of it so far
    if let Some(cam) = path.strip_prefix("/now/").filter(|_| method == "POST") {
        let body = copy_so_far(&app, cam).await.unwrap_or_else(|| "no".into());
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
        let _ = sock.write_all(resp.as_bytes()).await;
        return;
    }

    // control endpoints
    if method == "POST" {
        let seg: Vec<&str> = path.trim_matches('/').split('/').collect();
        let ok = if seg.len() == 3 && seg[0] == "ptz" && seg[2] == "stop" {
            send_ctrl(&ctrl, seg[1], ptz::stop().to_vec()).await
        } else if seg.len() == 3 && seg[0] == "ptz" {
            if let Some((pan, tilt)) = ptz::dir_from_str(seg[2]) {
                let cam = seg[1].to_string();
                let c2 = ctrl.clone();
                send_ctrl(&ctrl, &cam, ptz::pantilt(pan, tilt).to_vec()).await;
                tokio::spawn(async move {
                    sleep(Duration::from_millis(600)).await;
                    send_ctrl(&c2, &cam, ptz::stop().to_vec()).await;
                });
                true
            } else {
                false
            }
        } else if seg.len() == 3 && seg[0] == "light" {
            let mode = match seg[2] {
                "on" => 0xe9,
                "off" => 0xea,
                _ => 0xeb,
            };
            send_ctrl(&ctrl, seg[1], ptz::light(mode).to_vec()).await
        } else if seg.len() == 2 && seg[0] == "flip" {
            send_ctrl(&ctrl, seg[1], ptz::flip().to_vec()).await
        } else if seg.len() == 3 && seg[0] == "image" {
            let sel = match seg[2] {
                "color" => 0xe9,
                "bw" => 0xea,
                _ => 0xeb,
            };
            send_ctrl(&ctrl, seg[1], ptz::image_mode(sel).to_vec()).await
        } else if seg.len() == 3 && seg[0] == "siren" {
            send_ctrl(&ctrl, seg[1], ptz::siren(seg[2] == "on").to_vec()).await
        } else if seg.len() == 3 && seg[0] == "track" {
            let flag = app.base.join("web").join(seg[1]).join("track.flag");
            if seg[2] == "on" {
                let _ = std::fs::write(&flag, b"1");
            } else {
                let _ = std::fs::remove_file(&flag);
            }
            true
        } else if seg.len() == 3 && seg[0] == "delrec"
            && !seg[1].contains("..") && !seg[2].contains("..")
            && (seg[2].ends_with(".mp4") || seg[2].ends_with(".jpg")) {
            let f = app.rec(seg[1]).join(seg[2]);
            std::fs::remove_file(&f).is_ok()
        } else {
            false
        };
        let body = if ok { "ok" } else { "no" };
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(), body);
        let _ = sock.write_all(resp.as_bytes()).await;
        return;
    }

    // recordings listing API: GET /api/rec/<cam>  -> JSON [{name,size,mtime,secs,missing,live}]
    if let Some(cam) = path.strip_prefix("/api/rec/") {
        if cam.contains("..") || cam.contains('/') {
            let _ = sock.write_all(b"HTTP/1.1 400 Bad\r\nConnection: close\r\n\r\n").await;
            return;
        }
        let mut items: Vec<(String, u64, u64, u64, u64, bool)> = Vec::new();
        let mut add = |files: &[PathBuf], secs: u64, missing: u64, live: bool| {
            let all: Vec<_> = files.iter().filter_map(|p| p.metadata().ok()).collect();
            let (Some(first), Some(last)) = (files.first(), all.last()) else { return };
            let mt = last.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok());
            items.push((clips::name(first), all.iter().map(|m| m.len()).sum(),
                        mt.map_or(0, |d| d.as_secs()), secs, missing, live));
        };
        for p in clips::list(&app.rec(cam)) {
            // no index = unplayable, no length = empty (or still in parts: those could not be joined)
            if let Some(i) = clips::info(&p).filter(|i| i.secs > 0 || !i.finished) {
                add(&[p], i.secs, i.missing, false);
            }
        }
        // the parts of the clip being recorded count as one
        let running = app.parts(cam).1;
        if let Some(first) = running.first() {
            let second = |t: &str| clips::place(t, 24 * 3600).map_or(0, |(_, s)| u64::from(s));
            let secs = second(&clips::now()).saturating_sub(second(&clips::name(first)));
            add(&running, secs, 0, true);
        }
        for e in std::fs::read_dir(app.rec(cam)).into_iter().flatten().flatten() {
            if e.file_name().to_string_lossy().ends_with(".jpg") {
                add(&[e.path()], 0, 0, false);
            }
        }
        items.sort_by(|a, b| b.0.cmp(&a.0));
        let mut j = String::from("[");
        for (i, (n, sz, mt, secs, missing, live)) in items.iter().enumerate() {
            if i > 0 { j.push(','); }
            j.push_str(&format!(
                "{{\"name\":\"{n}\",\"size\":{sz},\"mtime\":{mt},\"secs\":{secs},\"missing\":{missing},\"live\":{live}}}"));
        }
        j.push(']');
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n{}",
            j.len(), j);
        let _ = sock.write_all(resp.as_bytes()).await;
        return;
    }

    // static files: recordings from rec/, everything else from web/
    let rel = if path == "/" { "index.html" } else { path.trim_start_matches('/') };
    // prevent path traversal
    if rel.contains("..") {
        let _ = sock.write_all(b"HTTP/1.1 400 Bad\r\nConnection: close\r\n\r\n").await;
        return;
    }
    let file = if rel.starts_with("rec/") {
        app.base.join(rel)
    } else {
        app.base.join("web").join(rel)
    };
    // optional byte-range (needed for video seeking)
    let range = head.lines()
        .find(|l| l.to_ascii_lowercase().starts_with("range:"))
        .and_then(|l| l.split_once('='))
        .map(|(_, r)| r.trim());
    if send_file(&mut sock, &file, ctype(rel), range).await.is_err() {
        let _ = sock.write_all(b"HTTP/1.1 404 Not Found\r\nConnection: close\r\n\r\n").await;
    }
}

/// First and last byte of a "0-499", "500-" or "-500" range. None if it lies outside the file.
fn byte_range(r: &str, total: u64) -> Option<(u64, u64)> {
    let (a, b) = r.split_once('-')?;
    let last = total.checked_sub(1)?;
    let (start, end) = match (a.trim().parse::<u64>(), b.trim().parse::<u64>()) {
        (Ok(s), Ok(e)) => (s, e.min(last)),
        (Ok(s), Err(_)) => (s, last),
        (Err(_), Ok(n)) => (total.saturating_sub(n), last),
        _ => return None,
    };
    (start <= end).then_some((start, end))
}

/// Send a file, or the part of it asked for, without loading it: a clip can be 150 MB.
/// Errors only if the file can't be opened, i.e. before anything was sent.
async fn send_file(sock: &mut TcpStream, file: &Path, ctype: &str, range: Option<&str>) -> io::Result<()> {
    let mut f = tokio::fs::File::open(file).await?;
    let meta = f.metadata().await?;
    if !meta.is_file() {
        return Err(io::ErrorKind::NotFound.into());
    }
    let total = meta.len();
    let (status, extra, start, len) = match range.map(|r| byte_range(r, total)) {
        None => ("200 OK", String::new(), 0, total),
        Some(Some((a, b))) => ("206 Partial Content",
                               format!("Content-Range: bytes {a}-{b}/{total}\r\n"), a, b - a + 1),
        Some(None) => ("416 Range Not Satisfiable",
                       format!("Content-Range: bytes */{total}\r\n"), 0, 0),
    };
    f.seek(io::SeekFrom::Start(start)).await?;
    let hdr = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nAccept-Ranges: bytes\r\n{extra}Content-Length: {len}\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n");
    // from here on an error only means the viewer closed the connection
    if sock.write_all(hdr.as_bytes()).await.is_ok() {
        let mut part = tokio::io::BufReader::with_capacity(256 * 1024, f.take(len));
        let _ = tokio::io::copy_buf(&mut part, sock).await;
    }
    Ok(())
}

fn write_page(app: &App) {
    let web = app.base.join("web");
    std::fs::create_dir_all(&web).ok();
    let names: Vec<String> = app.cams().into_iter().map(|c| c.name).collect();
    let cams_json = serde_json::to_string(&names).unwrap();
    let page = PAGE.replace("{cams_json}", &cams_json);
    std::fs::write(web.join("index.html"), page).ok();
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let base = PathBuf::from(
        std::env::var("V380_BASE").unwrap_or_else(|_| ".".into()),
    );

    // `discover` subcommand
    if args.iter().any(|a| a == "discover") {
        match discovery::discover(2500).await {
            Ok(list) => {
                for f in list {
                    println!("{}  device={}  mac={}", f.ip, f.dev, f.mac);
                }
            }
            Err(e) => eprintln!("discover err: {e}"),
        }
        return;
    }

    let mut app = load(&base);
    if let Some(i) = args.iter().position(|a| a == "--port") {
        if let Some(p) = args.get(i + 1) {
            app.port = p.parse().unwrap_or(8089);
        }
    }
    if args.iter().any(|a| a == "--no-record") {
        app.record = false;
    }
    if let Some(i) = args.iter().position(|a| a == "--clip-minutes") {
        if let Some(m) = args.get(i + 1).and_then(|m| m.parse().ok()).filter(|m| (1..=1440).contains(m)) {
            app.clip_minutes = m;
        }
    }
    write_page(&app);
    let app = Arc::new(app);
    let ctrl: Ctrl = Arc::new(Mutex::new(HashMap::new()));

    for cam in app.cams() {
        let a = app.clone();
        let c = ctrl.clone();
        tokio::spawn(camera_task(a, cam, c));
    }
    if app.record {
        tokio::spawn(storage_loop(app.clone()));
        tokio::spawn(finish_loop(app.clone()));
    }

    let listener = TcpListener::bind(("0.0.0.0", app.port)).await.expect("bind");
    log!("v380rs live: http://localhost:{}/   cameras: {}",
         app.port,
         app.cams().into_iter().map(|c| c.name).collect::<Vec<_>>().join(", "));
    loop {
        if let Ok((sock, _)) = listener.accept().await {
            let a = app.clone();
            let c = ctrl.clone();
            tokio::spawn(handle(sock, a, c));
        }
    }
}

const PAGE: &str = r###"<!doctype html><html lang="en"><head><meta charset=utf-8>
<meta name=viewport content="width=device-width,initial-scale=1,viewport-fit=cover">
<title>Home Cameras</title>
<script src="/hls.min.js"></script>
<style>
 :root{--bg:#0b0f17;--panel:#121926;--panel2:#1a2433;--line:#263141;--line2:#33425a;--ink:#eef3f9;--mut:#93a4b8;--mut2:#5e6e82;--acc:#3b82f6;--ok:#22c55e;--warn:#f59e0b;--danger:#ef4444}
 *{box-sizing:border-box}
 html,body{height:100%}
 body{margin:0;background:var(--bg);background-image:radial-gradient(900px 480px at 85% -8%,rgba(59,130,246,.13),transparent 60%),radial-gradient(760px 420px at -5% 108%,rgba(34,197,94,.06),transparent 55%);color:var(--ink);font-family:system-ui,-apple-system,"Segoe UI",Roboto,Arial,sans-serif;min-height:100vh;-webkit-font-smoothing:antialiased}
 header{position:sticky;top:0;z-index:5;display:grid;grid-template-columns:1fr auto 1fr;align-items:center;gap:12px;padding:12px 20px;background:rgba(11,15,23,.8);backdrop-filter:blur(12px);border-bottom:1px solid var(--line)}
 .brand{display:flex;align-items:center;gap:11px;min-width:0}
 .brand .logo{width:36px;height:36px;border-radius:10px;background:linear-gradient(140deg,var(--acc),#1e40af);display:grid;place-items:center;box-shadow:0 5px 16px rgba(59,130,246,.4);flex:none}
 .brand .logo svg{width:20px;height:20px;stroke:#fff;fill:none;stroke-width:2}
 .brand b{font-weight:700;font-size:15px;letter-spacing:.2px;display:block;line-height:1.15}
 .brand small{font-size:11px;color:var(--mut)}
 .tabs{display:flex;gap:4px;background:var(--panel);border:1px solid var(--line);padding:4px;border-radius:12px;justify-self:center}
 .tabs button{display:flex;align-items:center;gap:7px;background:transparent;border:0;color:var(--mut);padding:8px 16px;border-radius:9px;font-size:13px;font-weight:600;cursor:pointer;transition:.15s}
 .tabs button svg{width:15px;height:15px;fill:none;stroke:currentColor;stroke-width:2}
 .tabs button:hover{color:var(--ink)}
 .tabs button.on{background:var(--acc);color:#fff;box-shadow:0 3px 10px rgba(59,130,246,.4)}
 .pill{justify-self:end;display:flex;align-items:center;gap:8px;font-size:12px;font-weight:600;color:var(--ink);background:var(--panel);border:1px solid var(--line);padding:7px 13px;border-radius:999px}
 .hright{justify-self:end;display:flex;align-items:center;gap:8px}
 .addbtn{display:flex;align-items:center;gap:6px;background:var(--acc);border:0;color:#fff;font-size:12px;font-weight:700;padding:9px 14px;border-radius:999px;cursor:pointer;white-space:nowrap}
 .addbtn:hover{filter:brightness(1.12)}
 .addbtn:disabled{opacity:.5;cursor:default}
 .dot{width:8px;height:8px;border-radius:50%;background:var(--ok);box-shadow:0 0 0 0 rgba(34,197,94,.5);animation:pulse 2s infinite;flex:none}
 @keyframes pulse{0%{box-shadow:0 0 0 0 rgba(34,197,94,.5)}70%{box-shadow:0 0 0 7px rgba(34,197,94,0)}100%{box-shadow:0 0 0 0 rgba(34,197,94,0)}}
 main{display:flex;flex-direction:column;gap:18px;padding:20px;max-width:1140px;margin:0 auto;width:100%}
 .cam{background:linear-gradient(180deg,var(--panel),#0e1420);border:1px solid var(--line);border-radius:18px;overflow:hidden;box-shadow:0 18px 50px rgba(0,0,0,.4);display:grid;grid-template-columns:minmax(0,1fr) 312px;grid-template-areas:"head head" "stage ctrl";align-items:start}
 .chead{grid-area:head;display:flex;align-items:center;gap:11px;padding:13px 16px;border-bottom:1px solid var(--line)}
 .chead .title{font-weight:600;font-size:14px}
 .chead .meta{display:flex;align-items:center;gap:9px;font-size:11px;color:var(--mut)}
 .chead .meta i{width:3px;height:3px;border-radius:50%;background:var(--mut2)}
 .chead .meta .rec b{color:var(--danger);font-size:9px;vertical-align:middle}
 .chead .sp{flex:1}
 .icbtn{display:grid;place-items:center;width:36px;height:36px;border-radius:10px;background:var(--panel2);border:1px solid var(--line);color:var(--mut);cursor:pointer;transition:.15s}
 .icbtn svg{width:17px;height:17px;fill:none;stroke:currentColor;stroke-width:2;stroke-linecap:round;stroke-linejoin:round}
 .icbtn:hover{background:var(--acc);border-color:var(--acc);color:#fff}
 .stage{grid-area:stage;position:relative;background:#000;align-self:stretch;height:100%;min-height:360px;min-width:0}
 .stage video{width:100%;height:100%;display:block;object-fit:contain;background:#000}
 .badge{position:absolute;top:12px;left:12px;display:flex;align-items:center;gap:6px;font-size:11px;font-weight:800;letter-spacing:.6px;background:rgba(239,68,68,.95);padding:5px 10px;border-radius:8px;box-shadow:0 2px 10px rgba(0,0,0,.35)}
 .badge .d{width:7px;height:7px;border-radius:50%;background:#fff;animation:pulse 1.5s infinite}
 .mbadge{position:absolute;top:12px;right:12px;display:none;align-items:center;gap:6px;font-size:11px;font-weight:800;letter-spacing:.5px;background:rgba(245,158,11,.96);color:#111;padding:5px 10px;border-radius:8px}
 .mbadge.on{display:flex}
 .mbox{position:absolute;border:2px solid var(--warn);border-radius:4px;display:none;pointer-events:none}
 .mbox.on{display:block}
 .controls{grid-area:ctrl;padding:16px;border-left:1px solid var(--line);display:flex;flex-direction:column;gap:15px}
 .dpad{display:grid;grid-template-columns:repeat(3,1fr);gap:8px;max-width:188px;width:100%;margin:2px auto 0}
 .dpad button{aspect-ratio:1;border:1px solid var(--line);background:var(--panel2);color:var(--ink);border-radius:12px;cursor:pointer;display:grid;place-items:center;transition:.12s}
 .dpad button svg{width:19px;height:19px;fill:none;stroke:currentColor;stroke-width:2.5;stroke-linecap:round;stroke-linejoin:round}
 .dpad button:active,.dpad button:hover{background:var(--acc);border-color:var(--acc);color:#fff}
 .dpad .stop{color:var(--danger)}
 .dpad .stop svg{fill:currentColor;stroke:none;width:15px;height:15px}
 .dpad .stop:hover{background:var(--danger);border-color:var(--danger);color:#fff}
 .sets{display:flex;flex-direction:column;gap:12px}
 .grp{display:flex;flex-direction:column;gap:6px}
 .grp label{font-size:10px;color:var(--mut);text-transform:uppercase;letter-spacing:.7px;font-weight:700;display:flex;align-items:center;gap:6px}
 .grp label svg{width:13px;height:13px;fill:none;stroke:currentColor;stroke-width:2;stroke-linecap:round;stroke-linejoin:round;opacity:.85}
 .seg{display:flex;background:var(--panel2);border:1px solid var(--line);border-radius:10px;padding:3px;gap:3px}
 .seg button{flex:1;border:0;background:transparent;color:var(--mut);padding:7px 6px;font-size:12px;font-weight:600;cursor:pointer;border-radius:7px;transition:.12s}
 .seg button:hover{color:var(--ink)}
 .seg button.on{background:var(--acc);color:#fff}
 .toggles{display:flex;flex-direction:column;gap:8px}
 .tg{border:1px solid var(--line);background:var(--panel2);color:var(--ink);border-radius:10px;padding:10px 12px;font-size:12.5px;font-weight:600;cursor:pointer;display:flex;align-items:center;gap:9px;transition:.12s}
 .tg svg{width:16px;height:16px;fill:none;stroke:currentColor;stroke-width:2;stroke-linecap:round;stroke-linejoin:round;flex:none}
 .tg:hover{border-color:var(--line2);background:#1f2b3b}
 .tg .st{margin-left:auto;font-size:10px;font-weight:800;letter-spacing:.5px;color:var(--mut2)}
 .tg.track.on{background:rgba(34,197,94,.14);border-color:var(--ok);color:#86efac}
 .tg.track.on .st{color:var(--ok)}
 .tg.flip.on{background:rgba(59,130,246,.16);border-color:var(--acc);color:#93c5fd}
 .tg.alarm.on{background:rgba(239,68,68,.14);border-color:var(--danger);color:#fca5a5}
 .tg.alarm.on .st{color:var(--danger)}
 .toast{position:fixed;bottom:20px;left:50%;transform:translateX(-50%);background:var(--panel2);border:1px solid var(--line2);padding:10px 18px;border-radius:12px;font-size:13px;font-weight:600;opacity:0;transition:.25s;pointer-events:none;box-shadow:0 8px 24px rgba(0,0,0,.4)}
 .toast.show{opacity:1}
 #recs{padding:20px;max-width:1000px;margin:0 auto;width:100%}
 .rcam{margin-bottom:26px}
 .rcam>h2{font-size:14px;margin:0 0 12px;display:flex;align-items:center;gap:8px;font-weight:600}
 .datebar{display:flex;gap:8px;overflow-x:auto;padding-bottom:14px;scrollbar-width:thin}
 .datechip{flex:none;background:var(--panel);border:1px solid var(--line);color:var(--mut);padding:10px 18px;border-radius:999px;font-size:13px;font-weight:600;cursor:pointer;transition:.15s}
 .datechip:hover{color:var(--ink);border-color:var(--line2)}
 .datechip.on{background:var(--acc);border-color:var(--acc);color:#fff;box-shadow:0 3px 10px rgba(59,130,246,.35)}
 .dayhint{color:var(--mut);font-size:12.5px;margin:2px 0 12px}
 .grid{display:grid;grid-template-columns:repeat(auto-fill,minmax(158px,1fr));gap:13px}
 .rcard{background:var(--panel);border:1px solid var(--line);border-radius:14px;overflow:hidden;transition:.15s}
 .rcard:hover{border-color:var(--line2);transform:translateY(-2px)}
 .thumb{position:relative;aspect-ratio:16/9;background:#090d13;cursor:pointer;display:grid;place-items:center;overflow:hidden}
 .thumb img{width:100%;height:100%;object-fit:cover}
 .thumb video{width:100%;height:100%;object-fit:cover;background:#090d13}
 .vtile{display:grid;place-items:center;width:100%;height:100%;background:linear-gradient(135deg,#17222f,#0c131c)}
 .playo{position:absolute;inset:0;display:grid;place-items:center;pointer-events:none}
 .playo svg{width:46px;height:46px;filter:drop-shadow(0 2px 6px rgba(0,0,0,.6))}
 .thumb:hover .playo svg{transform:scale(1.08)}
 .ptype{position:absolute;top:8px;left:8px;font-size:10px;font-weight:800;letter-spacing:.4px;background:rgba(0,0,0,.6);padding:3px 8px;border-radius:7px;color:#fff}
 .ptype.photo{background:rgba(245,158,11,.95);color:#111}
 .ptype.live{background:rgba(239,68,68,.95)}
 .pdur{position:absolute;right:8px;bottom:8px;font-size:11px;font-weight:700;background:rgba(0,0,0,.7);padding:3px 8px;border-radius:7px;color:#fff}
 .pmiss{position:absolute;left:8px;bottom:8px;font-size:11px;font-weight:700;background:rgba(245,158,11,.95);padding:3px 8px;border-radius:7px;color:#111}
 .rinfo{display:flex;align-items:center;justify-content:space-between;padding:10px 12px;gap:6px}
 .rtime{font-size:13.5px;font-weight:700}
 .racts{display:flex;gap:5px}
 .rnow{font-size:12px;font-weight:600;color:#fca5a5;line-height:30px}
 .racts a,.racts button{display:grid;place-items:center;width:30px;height:30px;border:1px solid var(--line);background:var(--panel2);color:var(--ink);border-radius:8px;font-size:13px;cursor:pointer;text-decoration:none}
 .racts a:hover{border-color:var(--acc);background:var(--acc);color:#fff}
 .racts .del:hover{border-color:var(--danger);background:var(--danger);color:#fff}
 .empty{color:var(--mut);padding:14px 2px;font-size:13.5px}
 .modal{position:fixed;inset:0;background:rgba(0,0,0,.82);backdrop-filter:blur(4px);display:none;align-items:center;justify-content:center;z-index:20;padding:20px}
 .modal.on{display:flex}
 .mwrap{position:relative;max-width:900px;width:100%}
 .mwrap video{width:100%;border-radius:14px;background:#000;box-shadow:0 20px 60px rgba(0,0,0,.6)}
 .abox{position:relative;width:100%;max-width:440px;max-height:90vh;overflow:auto;background:var(--panel);border:1px solid var(--line2);border-radius:18px;padding:20px}
 .abox h3{margin:0 0 4px;font-size:17px}
 .abox p{margin:0 0 14px;color:var(--mut);font-size:13px;line-height:1.45}
 .abox .x{position:absolute;top:14px;right:14px;width:32px;height:32px;border-radius:50%;border:1px solid var(--line2);background:var(--panel2);color:var(--ink);cursor:pointer}
 .found{display:flex;align-items:center;gap:10px;background:var(--panel2);border:1px solid var(--line);border-radius:12px;padding:11px 13px;margin-bottom:8px;font-size:13.5px}
 .found div{flex:1;min-width:0}
 .found small{display:block;color:var(--mut);font-size:12px;margin-top:2px}
 .found .have{color:var(--ok);font-size:12px;font-weight:700}
 .abox label{display:block;font-size:12px;font-weight:600;color:var(--mut);margin-bottom:12px}
 .abox input{display:block;width:100%;margin-top:5px;padding:11px 12px;font-size:16px;color:var(--ink);background:var(--panel2);border:1px solid var(--line2);border-radius:10px}
 .aerr{color:#fca5a5;font-size:13px;margin-bottom:12px}
 .aerr:empty{display:none}
 .arow{display:flex;gap:8px;justify-content:flex-end;margin-top:6px}
 .ghost{background:transparent;border:1px solid var(--line2);color:var(--ink);font-size:12px;font-weight:700;padding:9px 14px;border-radius:999px;cursor:pointer}
 .mclose{position:absolute;top:-14px;right:-10px;width:36px;height:36px;border-radius:50%;border:1px solid var(--line2);background:var(--panel2);color:var(--ink);cursor:pointer;font-size:15px}
 @media(max-width:780px){
  header{grid-template-columns:1fr auto;row-gap:10px}
  .brand small{display:none}
  .tabs{grid-column:1/-1;justify-self:stretch;order:1}
  .hright .pill{display:none}
  .tabs button{flex:1;justify-content:center}
  .cam{grid-template-columns:1fr;grid-template-areas:"head" "stage" "ctrl"}
  .controls{border-left:0;border-top:1px solid var(--line)}
  main{padding:14px}
 }
</style></head><body>
<header>
 <div class=brand><span class=logo><svg viewBox="0 0 24 24"><path d="M23 7l-7 5 7 5V7z"/><rect x=1 y=5 width=15 height=14 rx=2 /></svg></span><span><b>Home Cameras</b><small>Home Security</small></span></div>
 <nav class=tabs>
  <button id=tabLive class=on><svg viewBox="0 0 24 24"><circle cx=12 cy=12 r=2.5 /><path d="M16.5 7.5a6 6 0 010 9M7.5 16.5a6 6 0 010-9"/></svg>Live</button>
  <button id=tabRec><svg viewBox="0 0 24 24"><circle cx=12 cy=12 r=9 /><path d="M12 7v5l3 2"/></svg>Recordings</button>
 </nav>
 <div class=hright><div class=pill><span class=dot></span><span id=cnt></span></div><button class=addbtn id=addbtn>+ Add camera</button></div>
</header>
<main id=g></main>
<section id=recs style="display:none"></section>
<div class=modal id=modal><div class=mwrap><button class=mclose id=mclose>&#10005;</button><video id=mvid controls autoplay></video><img id=mimg style="display:none;width:100%;border-radius:14px"></div></div>
<div class=modal id=addm><div class=abox role=dialog aria-label="Add camera"><button class=x id=addx aria-label=Close>&#10005;</button><div id=addc></div></div></div>
<div class=toast id=toast></div>
<script>
const cams={cams_json};
const g=document.getElementById('g');
document.getElementById('cnt').textContent=cams.length+' camera'+(cams.length>1?'s':'')+' live';
const toast=document.getElementById('toast');let tt;
function note(m){toast.textContent=m;toast.classList.add('show');clearTimeout(tt);tt=setTimeout(()=>toast.classList.remove('show'),1400);}
function post(u,msg){fetch(u,{method:'POST'}).then(()=>{if(msg)note(msg)}).catch(()=>note('Failed'));}
function cap(x){return x.charAt(0).toUpperCase()+x.slice(1);}
const ar={up:'\u25B2',down:'\u25BC',left:'\u25C0',right:'\u25B6'};
for(const c of cams){
 const s=document.createElement('section');s.className='cam';
 s.innerHTML=`
  <div class=chead><span class=dot></span><span class=title>${c}</span>
    <span class=meta><span class=rec><b>&#9679;</b> REC</span><i></i><span class=res>HD</span></span>
    <span class=sp></span>
    <button class=icbtn title=Snapshot data-snap><svg viewBox="0 0 24 24"><path d="M23 19a2 2 0 01-2 2H3a2 2 0 01-2-2V8a2 2 0 012-2h3l2-3h6l2 3h3a2 2 0 012 2z"/><circle cx=12 cy=13 r=4 /></svg></button>
    <button class=icbtn title=Fullscreen data-full><svg viewBox="0 0 24 24"><path d="M8 3H5a2 2 0 00-2 2v3M21 8V5a2 2 0 00-2-2h-3M16 21h3a2 2 0 002-2v-3M3 16v3a2 2 0 002 2h3"/></svg></button></div>
  <div class=stage><video id="v_${c}" muted autoplay playsinline></video><div class=badge><span class=d></span>LIVE</div><div class=mbadge><svg viewBox="0 0 24 24" width=12 height=12 fill=none stroke="currentColor" stroke-width=2.5 stroke-linecap=round><path d="M12 9v4M12 17h.01M10.3 3.9L1.8 18a2 2 0 001.7 3h17a2 2 0 001.7-3L13.7 3.9a2 2 0 00-3.4 0z"/></svg>MOTION</div><div class=mbox></div></div>
  <div class=controls>
    <div class=dpad>
      <span></span><button data-d=up><svg viewBox="0 0 24 24"><path d="M6 15l6-6 6 6"/></svg></button><span></span>
      <button data-d=left><svg viewBox="0 0 24 24"><path d="M15 6l-6 6 6 6"/></svg></button><button class=stop data-d=stop><svg viewBox="0 0 24 24"><rect x=5 y=5 width=14 height=14 rx=3 /></svg></button><button data-d=right><svg viewBox="0 0 24 24"><path d="M9 6l6 6-6 6"/></svg></button>
      <span></span><button data-d=down><svg viewBox="0 0 24 24"><path d="M6 9l6 6 6-6"/></svg></button><span></span>
    </div>
    <div class=sets>
      <div class=grp><label><svg viewBox="0 0 24 24"><path d="M9 18h6M10 22h4M12 2a7 7 0 00-4 12.7V17h8v-2.3A7 7 0 0012 2z"/></svg>Light</label><div class="seg" data-seg=light>
        <button data-v=on>On</button><button data-v=off>Off</button><button data-v=auto class=on>Auto</button></div></div>
      <div class=grp><label><svg viewBox="0 0 24 24"><path d="M21 12.8A9 9 0 1111.2 3 7 7 0 0021 12.8z"/></svg>Day / Night</label><div class="seg" data-seg=image>
        <button data-v=color>Color</button><button data-v=bw>B&amp;W</button><button data-v=auto class=on>Auto</button></div></div>
      <div class=toggles>
        <button class="tg track" data-track><svg viewBox="0 0 24 24"><path d="M1 12s4-7 11-7 11 7 11 7-4 7-11 7-11-7-11-7z"/><circle cx=12 cy=12 r=3 /></svg>Auto-track<span class=st>OFF</span></button>
        <button class="tg flip" data-flip><svg viewBox="0 0 24 24"><path d="M3 12a9 9 0 019-9 9 9 0 016.7 3M21 12a9 9 0 01-9 9 9 9 0 01-6.7-3"/><path d="M21 3v5h-5M3 21v-5h5"/></svg>Flip Image</button>
        <button class="tg alarm" data-siren><svg viewBox="0 0 24 24"><path d="M18 8a6 6 0 00-12 0c0 7-3 9-3 9h18s-3-2-3-9M13.7 21a2 2 0 01-3.4 0"/></svg>Siren<span class=st>OFF</span></button>
      </div>
    </div>
  </div>`;
 g.appendChild(s);
 const v=s.querySelector('video');
 v.addEventListener('loadedmetadata',()=>{const r=s.querySelector('.res');if(r&&v.videoHeight)r.textContent=v.videoHeight+'p';});
 s.querySelectorAll('.dpad button').forEach(b=>b.onclick=()=>{const d=b.dataset.d;post(d==='stop'?`/ptz/${c}/stop`:`/ptz/${c}/${d}`,d==='stop'?'Stopped':'Move '+d);});
 s.querySelectorAll('.seg').forEach(seg=>{const kind=seg.dataset.seg;seg.querySelectorAll('button').forEach(b=>b.onclick=()=>{seg.querySelectorAll('button').forEach(x=>x.classList.remove('on'));b.classList.add('on');post(`/${kind}/${c}/${b.dataset.v}`,cap(kind==='image'?'Day/Night':kind)+': '+cap(b.dataset.v));});});
 const flip=s.querySelector('[data-flip]');flip.onclick=()=>{flip.classList.add('on');setTimeout(()=>flip.classList.remove('on'),500);post(`/flip/${c}`,'Image flipped');};
 const siren=s.querySelector('[data-siren]');siren.onclick=()=>{siren.classList.toggle('on');const on=siren.classList.contains('on');siren.querySelector('.st').textContent=on?'ON':'OFF';post(`/siren/${c}/${on?'on':'off'}`,'Siren '+(on?'ON':'OFF'));};
 const trackb=s.querySelector('[data-track]');trackb.onclick=()=>{trackb.classList.toggle('on');const on=trackb.classList.contains('on');trackb.querySelector('.st').textContent=on?'ON':'OFF';post(`/track/${c}/${on?'on':'off'}`,'Auto-track '+(on?'ON':'OFF'));};
 const mbadge=s.querySelector('.mbadge');const mbox=s.querySelector('.mbox');const stage=s.querySelector('.stage');
 setInterval(()=>{fetch(`/${c}/motion.json?t=`+Date.now()).then(r=>r.ok?r.json():null).then(m=>{
   if(!m){mbadge.classList.remove('on');mbox.classList.remove('on');return;}
   mbadge.classList.toggle('on',!!m.motion);
   if(m.motion&&m.box){const r=stage.getBoundingClientRect();mbox.style.left=(m.box[0]*100)+'%';mbox.style.top=(m.box[1]*100)+'%';mbox.style.width=(m.box[2]*100)+'%';mbox.style.height=(m.box[3]*100)+'%';mbox.classList.add('on');}
   else{mbox.classList.remove('on');}
 }).catch(()=>{});},700);
 s.querySelector('[data-snap]').onclick=()=>{const cv=document.createElement('canvas');cv.width=v.videoWidth||1280;cv.height=v.videoHeight||720;cv.getContext('2d').drawImage(v,0,0,cv.width,cv.height);const d=new Date(),p=n=>String(n).padStart(2,'0');const name='snap_'+d.getFullYear()+'-'+p(d.getMonth()+1)+'-'+p(d.getDate())+'_'+p(d.getHours())+'-'+p(d.getMinutes())+'-'+p(d.getSeconds())+'.jpg';cv.toBlob(b=>{if(!b){note('Snapshot failed');return;}fetch('/snap/'+c+'?name='+name,{method:'POST',body:b}).then(r=>r.text()).then(t=>note(t==='ok'?'Snapshot saved':'Snapshot failed')).catch(()=>note('Snapshot failed'));},'image/jpeg',0.92);};
 s.querySelector('[data-full]').onclick=()=>{if(v.requestFullscreen)v.requestFullscreen();};
 const src='/'+c+'/index.m3u8';
 function load(){
  if(v.canPlayType('application/vnd.apple.mpegurl')){v.onerror=()=>setTimeout(load,2000);v.src=src;v.play().catch(()=>{});}
  else if(window.Hls&&Hls.isSupported()){const h=new Hls({liveSyncDuration:3,lowLatencyMode:true});h.loadSource(src);h.attachMedia(v);h.on(Hls.ERROR,(e,d)=>{if(d.fatal){h.destroy();setTimeout(load,2000);}});}
 }
 load();
}
// ---- tabs + recordings browser ----
const tabLive=document.getElementById('tabLive'),tabRec=document.getElementById('tabRec');
const recs=document.getElementById('recs'),mainEl=document.getElementById('g');
const modal=document.getElementById('modal'),mvid=document.getElementById('mvid'),mimg=document.getElementById('mimg');
function closeModal(){mvid.pause();mvid.removeAttribute('src');mvid.load();mimg.removeAttribute('src');modal.classList.remove('on');}
document.getElementById('mclose').onclick=closeModal;
modal.onclick=e=>{if(e.target===modal)closeModal();};
function fmtSize(b){return b>1048576?(b/1048576).toFixed(1)+' MB':(b/1024).toFixed(0)+' KB';}
function isImg(n){return /\.(jpg|jpeg|png)$/i.test(n);}
function parseName(n){const m=n.match(/(\d{4}-\d{2}-\d{2})_(\d{2})-(\d{2})-(\d{2})/);return m?{day:m[1],hour:m[2],time:m[2]+':'+m[3]+':'+m[4]}:{day:'?',hour:'?',time:n};}
function play(cam,name){show('/rec/'+cam+'/'+name);}
function playNow(cam){note('Opening\u2026');fetch('/now/'+cam,{method:'POST'}).then(r=>r.text()).then(u=>{if(u[0]==='/')show(u);else note('Just started, try again in a moment');}).catch(()=>note('Failed'));}
function show(u){if(isImg(u)){mimg.src=u;mimg.style.display='';mvid.style.display='none';}else{mvid.src=u;mvid.style.display='';mimg.style.display='none';}modal.classList.add('on');}
function delClip(cam,name,el){if(!confirm('Delete this clip?\n'+name))return;fetch('/delrec/'+cam+'/'+name,{method:'POST'}).then(r=>r.text()).then(t=>{if(t==='ok'){el.remove();note('Deleted');}else note('Delete failed');});}
function fmtTime(hh,mm){let h=+hh;const ap=h<12?'AM':'PM';h=h%12;if(h===0)h=12;return h+':'+mm+' '+ap;}
function fmtDur(s){const m=Math.round(s/60);if(m<1)return Math.round(s)+' sec';return m<60?m+' min':Math.floor(m/60)+' h'+(m%60?' '+m%60+' min':'');}
function dayLabel(day){const d=new Date(day+'T00:00:00'),t=new Date();t.setHours(0,0,0,0);const diff=Math.round((t-d)/86400000);if(diff===0)return 'Today';if(diff===1)return 'Yesterday';return d.toLocaleDateString(undefined,{weekday:'short',day:'numeric',month:'short'});}
const PLAYSVG='<svg viewBox="0 0 24 24"><circle cx=12 cy=12 r=12 fill="rgba(0,0,0,.45)"/><path d="M10 8l6 4-6 4z" fill="#fff"/></svg>';
async function loadRecs(){
 recs.innerHTML='<div class=empty>Loading...</div>';
 const store={};
 for(const c of cams){
   let list=[];try{list=await fetch('/api/rec/'+c).then(r=>r.json());}catch(e){}
   const byDay={};
   for(const it of list){const p=parseName(it.name);(byDay[p.day]=byDay[p.day]||[]).push({it,p});}
   store[c]={byDay,days:Object.keys(byDay).sort().reverse()};
 }
 recs.innerHTML='';
 for(const c of cams){
   const {byDay,days}=store[c];
   const box=document.createElement('div');box.className='rcam';
   if(cams.length>1){const h=document.createElement('h2');h.innerHTML='<span class=dot></span>'+c;box.appendChild(h);}
   if(!days.length){const e=document.createElement('div');e.className='empty';e.textContent='No recordings yet.';box.appendChild(e);recs.appendChild(box);continue;}
   const bar=document.createElement('div');bar.className='datebar';
   const hint=document.createElement('div');hint.className='dayhint';
   const grid=document.createElement('div');grid.className='grid';
   function renderDay(day){
     grid.innerHTML='';
     const items=byDay[day].slice().sort((a,b)=>(b.it.live-a.it.live)||(a.p.time<b.p.time?1:-1));
     hint.textContent=items.length+' item'+(items.length>1?'s':'')+' \u2014 tap any to watch';
     for(const o of items){
       const img=isImg(o.it.name),live=o.it.live,tt=o.p.time.split(':'),u='/rec/'+c+'/'+o.it.name;
       const card=document.createElement('div');card.className='rcard';
       const thumbInner=img
         ? '<img loading=lazy src="'+u+'">'
         : '<div class=vtile></div><div class=playo>'+PLAYSVG+'</div><span class=pdur>'+fmtDur(o.it.secs)+(live?' so far':'')+'</span>'
          +(o.it.missing>=30?'<span class=pmiss title="The camera or this computer was offline for this long">'+fmtDur(o.it.missing)+' missing</span>':'');
       const type=img?'<span class="ptype photo">PHOTO</span>':live?'<span class="ptype live">&#9679; REC</span>':'<span class=ptype>VIDEO</span>';
       card.innerHTML='<div class=thumb>'+thumbInner+type+'</div>'
         +'<div class=rinfo><span class=rtime>'+fmtTime(tt[0],tt[1])+'</span>'
         +(live?'<span class=rnow>Recording</span></div>'
         :'<span class=racts><a href="'+u+'" download title=Save>&#8681;</a>'
         +'<button class=del title=Delete>&#128465;</button></span></div>');
       card.querySelector('.thumb').onclick=()=>live?playNow(c):play(c,o.it.name);
       if(!live)card.querySelector('.del').onclick=e=>{e.stopPropagation();delClip(c,o.it.name,card);};
       grid.appendChild(card);
     }
   }
   days.forEach((day,i)=>{
     const b=document.createElement('button');b.className='datechip'+(i===0?' on':'');b.textContent=dayLabel(day);
     b.onclick=()=>{bar.querySelectorAll('button').forEach(x=>x.classList.remove('on'));b.classList.add('on');renderDay(day);};
     bar.appendChild(b);
   });
   box.appendChild(bar);box.appendChild(hint);box.appendChild(grid);recs.appendChild(box);
   renderDay(days[0]);
 }
}
tabLive.onclick=()=>{tabLive.classList.add('on');tabRec.classList.remove('on');mainEl.style.display='';recs.style.display='none';};
tabRec.onclick=()=>{tabRec.classList.add('on');tabLive.classList.remove('on');mainEl.style.display='none';recs.style.display='';loadRecs();};
// ---- add camera ----
const addm=document.getElementById('addm'),addc=document.getElementById('addc');
let addBusy=false,scanNo=0;
function closeAdd(){if(addBusy)return;scanNo++;addm.classList.remove('on');addc.innerHTML='';}
document.getElementById('addx').onclick=closeAdd;
document.getElementById('addbtn').onclick=()=>{addm.classList.add('on');scan();};
async function scan(){
 const my=++scanNo;
 addc.innerHTML='<h3>Add camera</h3><p>Searching your Wi-Fi for cameras\u2026</p>';
 let r;try{r=await fetch('/api/scan').then(x=>x.json());}catch(e){r={error:'Could not reach the app'};}
 if(my!==scanNo)return;
 const list=(r.cameras||[]).sort((a,b)=>!!a.name-!!b.name),fresh=list.filter(x=>!x.name).length;
 addc.innerHTML='<h3>Add camera</h3><p></p><div class=list></div><div class=arow><button class=ghost>Scan again</button></div>';
 addc.querySelector('p').textContent=r.error||(fresh?fresh+' new camera'+(fresh>1?'s':'')+' found.':'No new camera found. Check that it is on and connected to the same Wi-Fi as this computer.');
 addc.querySelector('.ghost').onclick=scan;
 for(const f of list){
  const d=document.createElement('div');d.className='found';
  d.innerHTML='<div><b></b><small></small></div>';
  d.querySelector('b').textContent=f.name||'New camera';d.querySelector('small').textContent='ID '+f.dev+' \u00b7 '+f.ip;
  if(f.name){const h=document.createElement('span');h.className='have';h.textContent='Added';d.appendChild(h);}
  else{const b=document.createElement('button');b.className='addbtn';b.textContent='Add';b.onclick=()=>addForm(f);d.appendChild(b);}
  addc.querySelector('.list').appendChild(d);
 }
}
function addForm(f){
 addc.innerHTML='<h3>Add camera</h3><p></p><form><label>Name<input name=name maxlength=24 placeholder="e.g. gate" required></label><label>Username<input name=user value=admin autocapitalize=off autocomplete=off required></label><label>Camera password (set in the V380 app)<input name=password type=password autocomplete=new-password></label><div class=aerr role=alert></div><div class=arow><button type=button class=ghost>Back</button><button class=addbtn>Add camera</button></div></form>';
 addc.querySelector('p').textContent='ID '+f.dev+' \u00b7 '+f.ip;
 const fm=addc.querySelector('form'),er=addc.querySelector('.aerr'),ok=fm.querySelector('.addbtn');
 fm.querySelector('.ghost').onclick=()=>{if(!addBusy)scan();};fm.elements.name.focus();
 fm.onsubmit=async e=>{
  e.preventDefault();if(addBusy)return;addBusy=true;ok.disabled=true;ok.textContent='Checking\u2026';er.textContent='';
  let r;try{r=await fetch('/api/cameras',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({dev:f.dev,name:fm.elements.name.value,user:fm.elements.user.value.trim(),password:fm.elements.password.value})}).then(x=>x.json());}catch(x){r={error:'Could not reach the app'};}
  if(r.error){er.textContent=r.error;ok.disabled=false;ok.textContent='Add camera';addBusy=false;return;}
  ok.textContent='Starting\u2026';
  for(let i=0;i<20;i++){try{if((await fetch('/'+r.name+'/index.m3u8')).ok)break;}catch(x){}await new Promise(z=>setTimeout(z,1000));}
  location.reload();
 };
}
</script></body></html>"###;
