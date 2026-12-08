//! Time-lapse: a stretch of one camera's recordings (a day by default, or an
//! evening-to-morning window; each camera can have its own) squeezed into a
//! short video (one picture every so many seconds, played at 30 per second).
//! Made each night for the latest finished stretch, or on request, into
//! `<data>/timelapse/<camera>/<date>.mp4`.
//!
//! Only keyframes are decoded (the recordings are never decoded in full):
//! the sub stream when it was recorded all day, else the main stream.

use super::*;
use chrono::{Local, NaiveDate, TimeZone, Timelike};
use std::collections::HashSet;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

const FPS: u32 = 30;
const MAX_WIDTH: u32 = 1280;

/// A child process that is stopped and reaped if still held when dropped
/// (an early return on an error must not leave ffmpeg running).
struct Reap(Option<std::process::Child>);

impl Drop for Reap {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// Time-lapses being made now, as (camera slug, date).
fn making() -> &'static Mutex<HashSet<(String, NaiveDate)>> {
    static M: OnceLock<Mutex<HashSet<(String, NaiveDate)>>> = OnceLock::new();
    M.get_or_init(Default::default)
}

/// Local `hour`:00 on `date`, ms since the epoch (in a DST gap, the instant
/// the clocks jump to).
fn at_hour(date: NaiveDate, hour: u32) -> i64 {
    let at = date.and_hms_opt(hour.min(23), 0, 0).unwrap();
    Local
        .from_local_datetime(&at)
        .earliest()
        .map(|t| t.timestamp_millis())
        .unwrap_or_else(|| at.and_utc().timestamp_millis())
}

/// The stretch a time-lapse of `date` covers, ms since the epoch.
///
/// `from_hour` to `to_hour`, local: `to_hour` before `from_hour` is the next
/// morning (16 to 8 = 4pm until 8am) and the video is then dated by that
/// morning. Equal hours are a whole day, and 0 to 0 is the calendar day.
pub fn window_bounds(date: NaiveDate, from_hour: u32, to_hour: u32) -> (i64, i64) {
    let (from_hour, to_hour) = (from_hour.min(23), to_hour.min(23));
    if to_hour < from_hour {
        (at_hour(date.pred_opt().unwrap_or(date), from_hour), at_hour(date, to_hour))
    } else if to_hour == from_hour {
        (at_hour(date, from_hour), at_hour(date.succ_opt().unwrap_or(date), from_hour))
    } else {
        (at_hour(date, from_hour), at_hour(date, to_hour))
    }
}

/// The stretch that is over by `now`: its date (a night window is named for
/// the morning it ends on) and its end, ms since the epoch.
fn latest_finished(now: chrono::DateTime<Local>, from_hour: u32, to_hour: u32) -> (NaiveDate, i64) {
    let today = now.date_naive();
    let end_today = window_bounds(today, from_hour, to_hour).1;
    if now.timestamp_millis() >= end_today {
        (today, end_today)
    } else {
        let date = today.pred_opt().unwrap_or(today);
        (date, window_bounds(date, from_hour, to_hour).1)
    }
}

/// Width and height of a recording's video, from ffmpeg's description of it.
fn video_size(path: &std::path::Path) -> Option<(u32, u32)> {
    let out = crate::child::ffmpeg().args(["-hide_banner", "-i"]).arg(path).stdout(Stdio::null()).stderr(Stdio::piped()).output().ok()?;
    let text = String::from_utf8_lossy(&out.stderr);
    let line = text.lines().find(|l| l.contains("Video:"))?;
    line.split([',', ' ']).find_map(|w| {
        let (a, b) = w.split_once('x')?;
        let (a, b) = (a.parse::<u32>().ok()?, b.parse::<u32>().ok()?);
        (a >= 16 && b >= 16).then_some((a, b))
    })
}

/// Output size: at most MAX_WIDTH wide, the recording's shape, even numbers.
fn output_size(w: u32, h: u32) -> (u32, u32) {
    let ow = w.min(MAX_WIDTH) & !1;
    let oh = ((ow as f64 * h as f64 / w as f64).round() as u32).max(2) & !1;
    (ow, oh)
}

/// The decoder's filters for one pass: `fit`, then the camera's text when it
/// is burned into pictures, then a date-and-time stamp when asked for. The
/// clip shows the recording at `start_ms + t * speed` (t: its own time), so
/// its clock is sped up by `speed` for the text.
///
/// The second value is true when the first is a `-filter_complex` graph
/// (`[0:v]` to `[out]`) rather than a simple `-vf` chain: the stamp's box has
/// rounded corners, which needs the frame split, masked and overlaid.
fn frame_filter(fit: &str, cfg: Option<&CameraConfig>, start_ms: i64, speed: u32, timestamp: bool) -> (String, bool) {
    let base_s = start_ms as f64 / 1000.0;
    let mut chain = vec![fit.to_string(), format!("setpts=PTS*{speed}")];
    if let Some(t) = cfg.and_then(|c| crate::picture_text::text_filter(c, crate::picture_text::Clock::Pts { base_s })) {
        chain.push(t);
    }
    // The camera's own text may already show the time: one clock is enough.
    let shows_time = cfg.is_some_and(|c| {
        crate::picture_text::burns_text(c) && c.overlay_text.as_deref().is_some_and(|t| t.contains("{time}"))
    });
    if !(timestamp && !shows_time && crate::picture_text::drawtext_available()) {
        if chain.len() == 2 {
            return (fit.to_string(), false);
        }
        return (chain.join(","), false);
    }
    // The box is the stamp drawn invisibly on white. Its alpha is extracted
    // and blurred so the corners come out round (the live overlay's 3 px
    // radius); it is then painted black at half opacity and laid under the
    // text, which keeps the recording's own clock.
    let boxed = super::worker::stamp_box_drawtext(base_s);
    let text = super::worker::stamp_drawtext(base_s);
    let graph = format!(
        "[0:v]{},format=rgba,split=3[b1][b2][b3];\
         [b2]colorchannelmixer=aa=0,{boxed},alphaextract,boxblur=3,lut=y='if(gt(val,127),255,0)'[mask];\
         [b3]colorchannelmixer=rr=0:gg=0:bb=0[black];\
         [black][mask]alphamerge,colorchannelmixer=aa=0.5[box];\
         [b1][box]overlay=0:0,{text},format=yuv420p[out]",
        chain.join(",")
    );
    (graph, true)
}

impl Engine {
    pub fn timelapse_dir(&self) -> PathBuf {
        self.data_dir.join("timelapse")
    }

    pub fn timelapse_path(&self, camera_slug: &str, date: NaiveDate) -> PathBuf {
        self.timelapse_dir().join(camera_slug).join(format!("{date}.mp4"))
    }

    /// Delete a time-lapse (and the note 0.11.1 kept beside it of the
    /// privacy masks in it, `<date>.masks`, no longer read).
    pub fn remove_timelapse(&self, camera_slug: &str, date: NaiveDate) {
        let path = self.timelapse_path(camera_slug, date);
        let _ = std::fs::remove_file(path.with_extension("masks"));
        let _ = std::fs::remove_file(path);
    }

    /// Make (or remake) one camera's time-lapse for `date`. Blocking; takes
    /// a minute or two for a full day.
    pub fn make_timelapse(&self, camera: &str, date: NaiveDate) -> anyhow::Result<PathBuf> {
        let cam = slug(camera);
        {
            let mut m = making().lock().unwrap();
            if !m.insert((cam.clone(), date)) {
                anyhow::bail!("already being made");
            }
        }
        // One at a time (each is two ffmpeg runs over a day of recordings).
        static JOBS: super::playback::Gate = super::playback::Gate::new(1);
        let r = match JOBS.enter(Duration::from_secs(3 * 3600)) {
            Some(_slot) => self.make_timelapse_inner(camera, &cam, date),
            None => Err(anyhow::anyhow!("another time-lapse took too long")),
        };
        making().lock().unwrap().remove(&(cam, date));
        r
    }

    fn make_timelapse_inner(&self, camera: &str, cam: &str, date: NaiveDate) -> anyhow::Result<PathBuf> {
        let (seconds, from_hour, to_hour, timestamp) = {
            let c = self.config.lock().unwrap();
            let (from_hour, to_hour, _) = c.timelapse.schedule(camera);
            (c.timelapse.seconds.clamp(10, 600), from_hour, to_hour, c.timelapse.stamps(camera))
        };
        let (from, window_end) = window_bounds(date, from_hour, to_hour);
        let to = window_end.min(Utc::now().timestamp_millis());
        if to <= from {
            anyhow::bail!("{date} has not started yet");
        }
        // The sub stream when it was recorded: far less to decode.
        let segs = super::playback::sources_q(&self.db, cam, from, to, true, |r| self.segment_path(r))?;
        let Some(first) = segs.first() else { anyhow::bail!("no recordings of {camera} for {date}") };
        // A day recorded only in part (or today so far) still fills the length.
        let from = from.max(first.start_ms);
        let (w, h) = video_size(&first.path).ok_or_else(|| anyhow::anyhow!("cannot read the size of {}", first.path.display()))?;
        let (ow, oh) = output_size(w, h);
        // One picture per `step` of the day; plan_trick's frame length is
        // only pacing (the encoder sets the real rate).
        let frames = (seconds * FPS) as f64;
        let step_ms = ((to - from) as f64 / frames).max(1000.0);
        const FRAME_MS: u32 = 100;
        let speed = (step_ms / FRAME_MS as f64).round().max(1.0) as u32;

        let dest = self.timelapse_path(cam, date);
        std::fs::create_dir_all(dest.parent().unwrap())?;
        let tmp = dest.with_extension("part.mp4");
        // Whatever goes wrong, no half-written file is left behind.
        struct Partial(PathBuf, bool);
        impl Drop for Partial {
            fn drop(&mut self) {
                if !self.1 {
                    let _ = std::fs::remove_file(&self.0);
                }
            }
        }
        let mut partial = Partial(tmp.clone(), false);
        let mut enc = crate::child::ffmpeg()
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "rawvideo", "-pix_fmt", "yuv420p"])
            .args(["-s", &format!("{ow}x{oh}"), "-r", &FPS.to_string(), "-i", "-"])
            .args(["-c:v", "libx264", "-preset", "veryfast", "-crf", "30", "-threads", "2", "-pix_fmt", "yuv420p", "-movflags", "+faststart", "-f", "mp4"])
            .arg(&tmp)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| anyhow::anyhow!("cannot run ffmpeg: {e}"))?;
        let mut enc_in = enc.stdin.take().expect("piped stdin");
        let mut enc = Reap(Some(enc));
        let mut cur = from;
        let mut pictures = 0usize;
        let fit = format!("scale={ow}:{oh}:force_original_aspect_ratio=decrease,pad={ow}:{oh}:(ow-iw)/2:(oh-ih)/2,format=yuv420p");
        // The camera's text with each picture's own time.
        let look = self.picture_cfg(camera);
        // Normally one pass; another only where the recording's format changed.
        while cur < to {
            let Some(clip) = crate::ingest::splice::VirtualClip::plan_trick(&segs, cur, to, speed, FRAME_MS)? else { break };
            let (vf, complex) = frame_filter(&fit, look.as_ref(), clip.start_ms, speed, timestamp);
            let mut cmd = crate::child::ffmpeg();
            cmd.args(["-hide_banner", "-loglevel", "error", "-i", "-"]);
            if complex {
                cmd.args(["-filter_complex", &vf, "-map", "[out]"]);
            } else {
                cmd.args(["-vf", &vf]);
            }
            let mut dec = cmd
                .args(crate::ffmpeg_bin::passthrough_args())
                .args(["-f", "rawvideo", "-"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| anyhow::anyhow!("cannot run ffmpeg: {e}"))?;
            let mut dec_in = dec.stdin.take().expect("piped stdin");
            let mut out = dec.stdout.take().expect("piped stdout");
            let mut dec = Reap(Some(dec));
            let feed = clip.clone();
            let feeder = std::thread::spawn(move || {
                let len = feed.len();
                let mut pos = 0;
                while pos < len {
                    let end = (pos + (1 << 20)).min(len);
                    match feed.read_range(pos, end) {
                        Ok(b) if dec_in.write_all(&b).is_ok() => pos = end,
                        _ => break,
                    }
                }
            });
            let mut buf = vec![0u8; 1 << 20];
            let frame_bytes = (ow * oh * 3 / 2) as usize;
            let mut bytes = 0usize;
            loop {
                let n = out.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                bytes += n;
                enc_in.write_all(&buf[..n]).map_err(|e| anyhow::anyhow!("encoder stopped: {e}"))?;
            }
            let _ = feeder.join();
            if let Some(mut d) = dec.0.take() {
                let _ = d.wait();
            }
            pictures += bytes / frame_bytes.max(1);
            if clip.end_ms <= cur {
                break;
            }
            cur = clip.end_ms;
        }
        drop(enc_in);
        let res = enc.0.take().expect("encoder").wait_with_output()?;
        if !res.status.success() || pictures == 0 {
            let _ = std::fs::remove_file(&tmp);
            anyhow::bail!("ffmpeg could not make it: {}", String::from_utf8_lossy(&res.stderr).lines().next().unwrap_or("no pictures"));
        }
        let _ = std::fs::remove_file(&dest);
        std::fs::rename(&tmp, &dest)?;
        partial.1 = true;
        // (A note of the masks in the one it replaces, from 0.11.1, says nothing of this one.)
        let _ = std::fs::remove_file(dest.with_extension("masks"));
        info!("time-lapse: {camera} {date}: {pictures} pictures, {:.1} MB", std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0) as f64 / 1048576.0);
        Ok(dest)
    }

    /// Make one in the background (admin "make now").
    pub fn start_timelapse(self: &Arc<Self>, camera: String, date: NaiveDate) -> bool {
        if making().lock().unwrap().contains(&(slug(&camera), date)) {
            return false;
        }
        let engine = self.clone();
        thread::spawn(move || {
            if let Err(e) = engine.make_timelapse(&camera, date) {
                warn!("time-lapse: {camera} {date}: {e:#}");
            }
        });
        true
    }

    /// Every time-lapse on disk, plus those being made: (slug, date, bytes, making).
    pub fn timelapses(&self) -> Vec<(String, NaiveDate, u64, bool)> {
        let mut out = Vec::new();
        if let Ok(rd) = std::fs::read_dir(self.timelapse_dir()) {
            for cam in rd.filter_map(|e| e.ok()).filter(|e| e.path().is_dir()) {
                let s = cam.file_name().to_string_lossy().into_owned();
                for f in std::fs::read_dir(cam.path()).into_iter().flatten().filter_map(|e| e.ok()) {
                    let name = f.file_name().to_string_lossy().into_owned();
                    let Some(d) = name.strip_suffix(".mp4").and_then(|d| NaiveDate::parse_from_str(d, "%Y-%m-%d").ok()) else { continue };
                    out.push((s.clone(), d, f.metadata().map(|m| m.len()).unwrap_or(0), false));
                }
            }
        }
        for (s, d) in making().lock().unwrap().iter() {
            match out.iter_mut().find(|x| &x.0 == s && x.1 == *d) {
                Some(x) => x.3 = true,
                None => out.push((s.clone(), *d, 0, true)),
            }
        }
        out.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        out
    }
}

/// Each night after [timelapse] hour: the latest finished stretch for every
/// chosen camera, and old ones deleted.
pub fn timelapse_loop(engine: Arc<Engine>) {
    let mut tried: HashSet<(String, NaiveDate)> = HashSet::new();
    thread::sleep(Duration::from_secs(120));
    loop {
        let (tl, cams) = {
            let c = engine.config.lock().unwrap();
            (c.timelapse.clone(), c.cameras.clone())
        };
        let now = Local::now();
        if tl.enabled {
            for cam in cams.iter().filter(|c| tl.wants(c)) {
                // Each camera keeps its own hours: a night window is made in
                // the morning while an all-day one can be made at night.
                let (from_hour, to_hour, hour) = tl.schedule(&cam.name);
                if now.hour() < hour {
                    continue;
                }
                // The latest stretch whose end has passed: a window that ends
                // today is dated today (a night window is named for its
                // morning); one still running is yesterday's, already made.
                let (date, window_end) = latest_finished(now, from_hour, to_hour);
                let key = (slug(&cam.name), date);
                // A file made before the stretch was over ("Make now" during
                // it) is only part of it: made again.
                let done = std::fs::metadata(engine.timelapse_path(&key.0, date))
                    .and_then(|m| m.modified())
                    .is_ok_and(|t| chrono::DateTime::<Utc>::from(t).timestamp_millis() >= window_end);
                if done || !tried.insert(key) {
                    continue;
                }
                match engine.make_timelapse(&cam.name, date) {
                    Ok(_) => {}
                    Err(e) => info!("time-lapse: {} {date}: {e:#}", cam.name),
                }
            }
        }
        if tl.keep_days > 0 {
            let oldest = now.date_naive() - chrono::Duration::days(tl.keep_days as i64);
            for (s, d, _, busy) in engine.timelapses() {
                if d < oldest && !busy {
                    engine.remove_timelapse(&s, d);
                }
            }
        }
        tried.retain(|(_, d)| *d >= now.date_naive() - chrono::Duration::days(3));
        thread::sleep(Duration::from_secs(600));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_keeps_the_shape_and_even_sizes() {
        assert_eq!(output_size(2560, 1440), (1280, 720));
        assert_eq!(output_size(4608, 1728), (1280, 480));
        assert_eq!(output_size(640, 360), (640, 360));
        assert_eq!(output_size(1001, 563), (1000, 562));
    }

    #[test]
    fn frames_get_the_text_on_the_recordings_clock() {
        let mut c: CameraConfig = toml::from_str("name = \"Porch\"\nurl = \"rtsp://192.0.2.10/s\"").unwrap();
        assert_eq!(frame_filter("scale=fit", Some(&c), 1_700_000_000_000, 300, false), ("scale=fit".into(), false));
        if !crate::picture_text::drawtext_available() {
            // (No ffmpeg, or one that can't draw text: the frames come without the text.)
            c.overlay_text = Some("{short} {time}".into());
            assert_eq!(frame_filter("scale=fit", Some(&c), 1_700_000_000_000, 300, false), ("scale=fit".into(), false));
            assert_eq!(frame_filter("scale=fit", None, 1_700_000_000_000, 300, true), ("scale=fit".into(), false));
            return;
        }
        c.overlay_text = Some("{short} {time}".into());
        let (f, complex) = frame_filter("scale=fit", Some(&c), 1_700_000_000_000, 300, false);
        assert!(!complex, "{f}");
        assert!(f.starts_with("scale=fit,setpts=PTS*300,drawtext="), "{f}");
        assert!(f.contains("Porch %{pts\\:localtime\\:1700000000.000\\:%T}"), "{f}");
        assert_eq!(frame_filter("scale=fit", None, 0, 1, false), ("scale=fit".into(), false));
        // Asked for, the stamp carries the recording's date and time, even
        // without the camera's own text, on a rounded box the live overlay's
        // size (12 px at 1280 wide).
        let (f, complex) = frame_filter("scale=fit", None, 1_700_000_000_000, 300, true);
        assert!(complex, "{f}");
        assert!(f.starts_with("[0:v]scale=fit,setpts=PTS*300,"), "{f}");
        assert!(f.contains("%{pts\\:localtime\\:1700000000.000\\:%F %T}"), "{f}");
        assert!(f.contains("boxborderw=5"), "{f}");
        assert!(f.contains("fontsize=w*3/320"), "{f}");
        assert!(f.contains("x=w-tw-15:y=h-th-15"), "{f}");
        assert!(f.contains("boxblur=3"), "{f}");
        assert!(f.ends_with("[out]"), "{f}");
        // The camera's text already shows the time: no second clock.
        let (f, complex) = frame_filter("scale=fit", Some(&c), 1_700_000_000_000, 300, true);
        assert!(!complex, "{f}");
        assert_eq!(f.matches("drawtext=").count(), 1, "{f}");
    }

    #[test]
    fn a_day_is_about_24_hours() {
        let d = NaiveDate::from_ymd_opt(2026, 6, 15).unwrap();
        let (a, b) = window_bounds(d, 0, 0);
        assert_eq!(b - a, 24 * 3600 * 1000);
    }

    #[test]
    fn a_window_can_span_the_night_and_is_dated_by_its_morning() {
        let d = NaiveDate::from_ymd_opt(2026, 6, 15).unwrap();
        let (a, b) = window_bounds(d, 16, 8);
        assert_eq!(b - a, 16 * 3600 * 1000);
        let (start, end) = (Local.timestamp_millis_opt(a).earliest().unwrap(), Local.timestamp_millis_opt(b).earliest().unwrap());
        assert_eq!((start.date_naive(), start.hour()), (d.pred_opt().unwrap(), 16));
        assert_eq!((end.date_naive(), end.hour()), (d, 8));
        // An evening-only window ends at midnight.
        let (a, b) = window_bounds(d, 16, 0);
        assert_eq!(b - a, 8 * 3600 * 1000);
        assert_eq!(Local.timestamp_millis_opt(b).earliest().unwrap().hour(), 0);
        // A daytime window stays on its date.
        let (a, b) = window_bounds(d, 6, 18);
        assert_eq!(b - a, 12 * 3600 * 1000);
        assert_eq!(Local.timestamp_millis_opt(a).earliest().unwrap().hour(), 6);
    }

    #[test]
    fn a_timelapse_window_parses_per_camera() {
        let tl: crate::config::TimelapseConfig =
            toml::from_str("hour = 2\n\n[windows.Driveway]\nfrom_hour = 16\nto_hour = 8\nhour = 8\ntimestamp = true\n").unwrap();
        assert_eq!(tl.schedule("Driveway"), (16, 8, 8));
        assert_eq!(tl.schedule("Yard"), (0, 0, 2));
        assert!(tl.stamps("Driveway"));
        assert!(!tl.stamps("Yard"));
    }

    #[test]
    fn a_camera_can_have_its_own_window_and_hour() {
        use crate::config::{TimelapseConfig, TimelapseWindow};
        let mut tl = TimelapseConfig::default();
        tl.hour = 2;
        assert_eq!(tl.schedule("Yard"), (0, 0, 2));
        tl.windows.insert("Driveway".into(), TimelapseWindow { from_hour: 16, to_hour: 8, hour: Some(8), timestamp: Some(true) });
        assert_eq!(tl.schedule("Driveway"), (16, 8, 8));
        assert!(tl.stamps("Driveway"));
        // A camera with a stretch but no time follows the shared hour, and no
        // choice of its own follows the shared timestamp.
        tl.windows.insert("Gate".into(), TimelapseWindow { from_hour: 6, to_hour: 18, hour: None, timestamp: None });
        assert_eq!(tl.schedule("Gate"), (6, 18, 2));
        assert!(!tl.stamps("Gate"));
        tl.timestamp = true;
        assert!(tl.stamps("Gate"));
        // Its own choice still wins.
        tl.windows.get_mut("Gate").unwrap().timestamp = Some(false);
        assert!(!tl.stamps("Gate"));
    }

    #[test]
    fn the_latest_finished_window_is_dated_by_its_end() {
        let d = NaiveDate::from_ymd_opt(2026, 6, 15).unwrap();
        let at = |h, m| Local.with_ymd_and_hms(2026, 6, 15, h, m, 0).earliest().unwrap();
        // 16 to 8: after 8am today's (last night's) is the one to make.
        assert_eq!(latest_finished(at(8, 5), 16, 8).0, d);
        assert_eq!(latest_finished(at(7, 55), 16, 8).0, d.pred_opt().unwrap());
        // The default day: yesterday's is the latest finished one all day.
        assert_eq!(latest_finished(at(23, 0), 0, 0).0, d.pred_opt().unwrap());
        assert_eq!(latest_finished(at(0, 30), 0, 0).0, d.pred_opt().unwrap());
    }
}
