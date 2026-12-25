//! v380rs — a self-contained V380 camera app: discover, live view, record, control.
//! Replaces the vendor phone app for day-to-day use. LAN only, no cloud.
mod discovery;
mod proto;
mod ptz;

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::Command;
use tokio::sync::{mpsc, Mutex};
use tokio::time::{sleep, Duration};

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
    cams: Vec<Cam>,
    port: u16,
    record: bool,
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
    App { base: base.clone(), cams, port: 8089, record: true }
}

fn spawn_ffmpeg(app: &App, name: &str) -> tokio::process::Child {
    let web = app.base.join("web").join(name);
    let rec = app.base.join("rec").join(name);
    std::fs::create_dir_all(&web).ok();
    std::fs::create_dir_all(&rec).ok();
    let mut cmd = Command::new("nice");
    cmd.args(["-n", "19", "ffmpeg", "-hide_banner", "-loglevel", "error",
              "-fflags", "nobuffer", "-f", "h264", "-i", "pipe:0",
              "-c", "copy", "-f", "hls", "-hls_time", "2", "-hls_list_size", "6",
              "-hls_flags", "delete_segments+append_list+omit_endlist"]);
    cmd.arg(web.join("index.m3u8"));
    if app.record {
        cmd.args(["-c", "copy", "-f", "segment", "-segment_time", "120",
                  "-segment_format", "mp4", "-strftime", "1",
                  "-reset_timestamps", "1"]);
        cmd.arg(rec.join("%Y-%m-%d_%H-%M-%S.mp4"));
    }
    cmd.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
    cmd.spawn().expect("ffmpeg (install it)")
}

async fn camera_task(app: Arc<App>, cam: Cam, ctrl: Ctrl) {
    loop {
        let lg = match proto::login(&cam.ip, cam.dev, &cam.user, &cam.pass).await {
            Ok(l) => l,
            Err(e) => {
                eprintln!("[{}] login err: {e}", cam.name);
                sleep(Duration::from_secs(5)).await;
                continue;
            }
        };
        if lg.result != 1001 {
            eprintln!("[{}] login refused ({})", cam.name, lg.result);
            sleep(Duration::from_secs(10)).await;
            continue;
        }
        let (stream, info) = match proto::open_stream(&cam.ip, cam.dev, lg.ticket, true).await {
            Ok(x) => x,
            Err(e) => {
                eprintln!("[{}] stream err: {e}", cam.name);
                sleep(Duration::from_secs(5)).await;
                continue;
            }
        };
        eprintln!("[{}] live {}x{} dev_ver={} comm_ver={}",
                  cam.name, info.width, info.height, lg.dev_ver, info.comm_ver);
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

        let mut ff = spawn_ffmpeg(&app, &cam.name);
        let mut stdin = ff.stdin.take().unwrap();
        let key = proto::media_key(lg.ticket);
        let decrypt = lg.dev_ver > 30 && info.comm_ver != 21;
        let mut vbuf = Vec::new();
        let mut started = false;
        loop {
            match proto::read_video_frame(&mut rd, &key, decrypt, &mut vbuf, &mut started).await {
                Ok(Some(f)) => {
                    if stdin.write_all(&f).await.is_err() {
                        break;
                    }
                }
                Ok(None) => {}
                Err(_) => break,
            }
        }
        writer.abort();
        ctrl.lock().await.remove(&cam.name);
        let _ = ff.kill().await;
        eprintln!("[{}] stream ended, retry in 3s", cam.name);
        sleep(Duration::from_secs(3)).await;
    }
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
        for cam in &app.cams {
            let local = app.base.join("rec").join(&cam.name);
            if !local.is_dir() {
                continue;
            }
            if drive {
                let dst = format!("gdrive:cctv/{}", cam.name);
                let _ = Command::new("nice").args(["-n", "19"]).arg(&rc)
                    .arg("move").arg(&local).arg(&dst)
                    .args(["--min-age", "2m", "--transfers", "1", "--no-traverse", "-q"])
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

/// A playable mp4 has a `moov` atom. A segment orphaned by a restart/crash
/// (ffmpeg killed before finalizing) has none, so it won't play — detect it
/// cheaply by scanning the tail (plain mp4 writes moov at the end).
fn mp4_playable(path: &std::path::Path, size: u64) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else { return false };
    let has = |b: &[u8]| b.windows(4).any(|w| w == b"moov");
    // head: faststart writes moov near the front
    let head_len = 65_536usize.min(size as usize);
    let mut head = vec![0u8; head_len];
    if f.read_exact(&mut head).is_ok() && has(&head) { return true; }
    // tail: plain mp4 writes moov at the end
    let window: u64 = 2_097_152.min(size);
    if size > window && f.seek(SeekFrom::Start(size - window)).is_err() { return false; }
    let mut tail = Vec::new();
    if f.read_to_end(&mut tail).is_err() { return false; }
    has(&tail)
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
        let clen: usize = head.lines()
            .find(|l| l.to_ascii_lowercase().starts_with("content-length:"))
            .and_then(|l| l.split(':').nth(1))
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0);
        if clen == 0 || clen > 8_000_000 {
            let _ = sock.write_all(b"HTTP/1.1 400 Bad\r\nConnection: close\r\n\r\n").await;
            return;
        }
        let hend = buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4).unwrap_or(buf.len());
        let mut body = buf[hend..].to_vec();
        while body.len() < clen {
            match sock.read(&mut tmp).await {
                Ok(0) => break,
                Ok(n) => body.extend_from_slice(&tmp[..n]),
                Err(_) => break,
            }
        }
        if body.len() < clen {
            let _ = sock.write_all(b"HTTP/1.1 400 Bad\r\nConnection: close\r\n\r\n").await;
            return;
        }
        body.truncate(clen);
        let dir = app.base.join("rec").join(cam);
        std::fs::create_dir_all(&dir).ok();
        let ok = std::fs::write(dir.join(&fname), &body).is_ok();
        let body = if ok { "ok" } else { "no" };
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
            let f = app.base.join("rec").join(seg[1]).join(seg[2]);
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

    // recordings listing API: GET /api/rec/<cam>  -> JSON [{name,size,mtime}]
    if let Some(cam) = path.strip_prefix("/api/rec/") {
        if cam.contains("..") || cam.contains('/') {
            let _ = sock.write_all(b"HTTP/1.1 400 Bad\r\nConnection: close\r\n\r\n").await;
            return;
        }
        let dir = app.base.join("rec").join(cam);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let mut items: Vec<(String, u64, u64)> = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                let is_vid = name.ends_with(".mp4");
                let is_img = name.ends_with(".jpg");
                if !is_vid && !is_img {
                    continue;
                }
                if let Ok(m) = e.metadata() {
                    if is_vid && m.len() < 20000 {
                        continue; // skip tiny/incomplete video segments
                    }
                    let mt = m.modified().ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_secs()).unwrap_or(0);
                    if is_vid && now.saturating_sub(mt) < 15 {
                        continue; // skip the clip still being recorded (not finalized yet)
                    }
                    if is_vid && !mp4_playable(&e.path(), m.len()) {
                        continue; // skip clips orphaned by a restart/crash (no moov = unplayable)
                    }
                    items.push((name, m.len(), mt));
                }
            }
        }
        items.sort_by(|a, b| b.0.cmp(&a.0));
        let mut j = String::from("[");
        for (i, (n, sz, mt)) in items.iter().enumerate() {
            if i > 0 { j.push(','); }
            j.push_str(&format!("{{\"name\":\"{}\",\"size\":{},\"mtime\":{}}}", n, sz, mt));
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
        .and_then(|l| l.split('=').nth(1))
        .map(|s| s.trim().to_string());
    match tokio::fs::read(&file).await {
        Ok(data) => {
            let total = data.len();
            if let Some(r) = range {
                let mut p = r.split('-');
                let start: usize = p.next().unwrap_or("").trim().parse().unwrap_or(0);
                let end: usize = p.next().unwrap_or("").trim().parse()
                    .unwrap_or(total.saturating_sub(1))
                    .min(total.saturating_sub(1));
                if total > 0 && start <= end && start < total {
                    let slice = &data[start..=end];
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Type: {}\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {}-{}/{}\r\nContent-Length: {}\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n",
                        ctype(rel), start, end, total, slice.len());
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    let _ = sock.write_all(slice).await;
                    return;
                }
            }
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n",
                ctype(rel), total);
            let _ = sock.write_all(hdr.as_bytes()).await;
            let _ = sock.write_all(&data).await;
        }
        Err(_) => {
            let _ = sock.write_all(b"HTTP/1.1 404 Not Found\r\nConnection: close\r\n\r\n").await;
        }
    }
}

fn write_page(app: &App) {
    let web = app.base.join("web");
    std::fs::create_dir_all(&web).ok();
    let names: Vec<String> = app.cams.iter().map(|c| c.name.clone()).collect();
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
    write_page(&app);
    let app = Arc::new(app);
    let ctrl: Ctrl = Arc::new(Mutex::new(HashMap::new()));

    for cam in app.cams.clone() {
        let a = app.clone();
        let c = ctrl.clone();
        tokio::spawn(camera_task(a, cam, c));
    }
    if app.record {
        tokio::spawn(storage_loop(app.clone()));
    }

    let listener = TcpListener::bind(("0.0.0.0", app.port)).await.expect("bind");
    eprintln!("v380rs live: http://localhost:{}/   cameras: {}",
              app.port,
              app.cams.iter().map(|c| c.name.as_str()).collect::<Vec<_>>().join(", "));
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
 .rinfo{display:flex;align-items:center;justify-content:space-between;padding:10px 12px;gap:6px}
 .rtime{font-size:13.5px;font-weight:700}
 .racts{display:flex;gap:5px}
 .racts a,.racts button{display:grid;place-items:center;width:30px;height:30px;border:1px solid var(--line);background:var(--panel2);color:var(--ink);border-radius:8px;font-size:13px;cursor:pointer;text-decoration:none}
 .racts a:hover{border-color:var(--acc);background:var(--acc);color:#fff}
 .racts .del:hover{border-color:var(--danger);background:var(--danger);color:#fff}
 .empty{color:var(--mut);padding:14px 2px;font-size:13.5px}
 .modal{position:fixed;inset:0;background:rgba(0,0,0,.82);backdrop-filter:blur(4px);display:none;align-items:center;justify-content:center;z-index:20;padding:20px}
 .modal.on{display:flex}
 .mwrap{position:relative;max-width:900px;width:100%}
 .mwrap video{width:100%;border-radius:14px;background:#000;box-shadow:0 20px 60px rgba(0,0,0,.6)}
 .mclose{position:absolute;top:-14px;right:-10px;width:36px;height:36px;border-radius:50%;border:1px solid var(--line2);background:var(--panel2);color:var(--ink);cursor:pointer;font-size:15px}
 @media(max-width:780px){
  header{grid-template-columns:1fr auto;row-gap:10px}
  .brand small{display:none}
  .tabs{grid-column:1/-1;justify-self:stretch}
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
 <div class=pill><span class=dot></span><span id=cnt></span></div>
</header>
<main id=g></main>
<section id=recs style="display:none"></section>
<div class=modal id=modal><div class=mwrap><button class=mclose id=mclose>&#10005;</button><video id=mvid controls autoplay></video><img id=mimg style="display:none;width:100%;border-radius:14px"></div></div>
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
  if(v.canPlayType('application/vnd.apple.mpegurl')){v.src=src;v.play().catch(()=>{});}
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
function play(cam,name){const u='/rec/'+cam+'/'+name;if(isImg(name)){mimg.src=u;mimg.style.display='';mvid.style.display='none';}else{mvid.src=u;mvid.style.display='';mimg.style.display='none';}modal.classList.add('on');}
function delClip(cam,name,el){if(!confirm('Delete this clip?\n'+name))return;fetch('/delrec/'+cam+'/'+name,{method:'POST'}).then(r=>r.text()).then(t=>{if(t==='ok'){el.remove();note('Deleted');}else note('Delete failed');});}
function fmtTime(hh,mm){let h=+hh;const ap=h<12?'AM':'PM';h=h%12;if(h===0)h=12;return h+':'+mm+' '+ap;}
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
     const items=byDay[day].slice().sort((a,b)=>a.it.name<b.it.name?1:-1);
     hint.textContent=items.length+' item'+(items.length>1?'s':'')+' \u2014 tap any to watch';
     for(const o of items){
       const img=isImg(o.it.name),tt=o.p.time.split(':'),u='/rec/'+c+'/'+o.it.name;
       const card=document.createElement('div');card.className='rcard';
       const thumbInner=img
         ? '<img loading=lazy src="'+u+'">'
         : '<div class=vtile></div><div class=playo>'+PLAYSVG+'</div>';
       card.innerHTML='<div class=thumb>'+thumbInner+'<span class="ptype'+(img?' photo':'')+'">'+(img?'PHOTO':'VIDEO')+'</span></div>'
         +'<div class=rinfo><span class=rtime>'+fmtTime(tt[0],tt[1])+'</span>'
         +'<span class=racts><a href="'+u+'" download title=Save>&#8681;</a>'
         +'<button class=del title=Delete>&#128465;</button></span></div>';
       card.querySelector('.thumb').onclick=()=>play(c,o.it.name);
       card.querySelector('.del').onclick=e=>{e.stopPropagation();delClip(c,o.it.name,card);};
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
</script></body></html>"###;
