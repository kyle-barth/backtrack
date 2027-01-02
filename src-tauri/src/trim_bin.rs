//! Trim and the Trim bin.
//!
//! Trimming a clip leaves its file with only the selection, copied without re-encoding. The full version waits next to
//! it, in a folder called "Backtrack Trim bin" (same drive, so moving it there is instant), and is deleted for good after 24 hours.
//! Until then it can take its place back. There's one full version per clip: trimming a trimmed clip again keeps the
//! first one and starts its 24 hours over.
//!
//! No step may lose footage, whatever fails and whenever the PC loses power:
//! - the trimmed file is written whole, checked and flushed to the disk before the full one is touched;
//! - what's about to happen is written down (`Full::next`) before any file moves, so `recover` can finish or undo it;
//! - a file is only ever replaced by one that holds all of its video, or by its own trimmed version while the full one is kept.

use crate::export::{Job, Trim};
use crate::ffmpeg::Tools;
use crate::library::{self, Clip, Edits, Library, UserEntry};
use crate::{media, sys, util};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

/// How long a full clip is kept.
const KEEP_MS: u64 = 24 * 3600 * 1000;
/// The folder, inside the clip's own. It's only there while something is in it.
const FOLDER: &str = "Backtrack Trim bin";
/// How often to look whether another program has let go of a file, 200 ms apart.
const TRIES: u32 = if cfg!(test) { 3 } else { 25 };

const CHANGED: &str = "Its file has just changed; try again in a moment";
const NAME_TAKEN: &str = "Another file has its name now";

/// The part of the full clip that its trimmed version holds.
#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct Kept {
    /// The selection, in seconds of the full clip: selected again when it's restored.
    at: f64,
    len: f64,
    /// Which moment of the full clip the trimmed file starts on. The same as `at`, except in files that keep a lead-in
    /// (export::Trim).
    zero: f64,
    /// The trimmed file's size: how it's told from another file of the same name.
    size: u64,
    trimmed_at: u64,
    /// The trimmed clip's edits.
    edits: Edits,
}

/// A full clip in the bin.
#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct Full {
    id: String,
    /// Where it was, and its trimmed version is.
    path: String,
    /// Where it is now.
    file: String,
    size: u64,
    /// None until its first trim is done.
    kept: Option<Kept>,
    /// A trim that's under way, or that couldn't be finished or undone yet (`finish`).
    next: Option<Kept>,
    /// The clip's name, favourite and exports, and the full version's edits.
    user: UserEntry,
    game: String,
    game_id: String,
    recorded_at: u64,
    width: u32,
    height: u32,
    duration: f64,
    thumb: String,
}

/// What the window shows of one (API.md: FullClip).
#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct FullClip {
    pub id: String,
    pub clip_id: String,
    pub file_name: String,
    /// The clip's name, if it was given one.
    pub name: Option<String>,
    pub game: String,
    pub game_id: String,
    pub recorded_at: u64,
    pub width: u32,
    pub height: u32,
    pub thumb: Option<String>,
    pub duration: f64,
    pub size_bytes: u64,
    pub trimmed_at: u64,
    /// None while it can't run out: its trim isn't finished, so it may be the only version of the clip.
    pub expires_at: Option<u64>,
}

/// A full clip that couldn't be restored or deleted, and why.
#[derive(Serialize, Debug)]
pub struct Failure {
    pub id: String,
    pub error: String,
}

impl Full {
    fn new(clip: &Clip, path: &Path, file: PathBuf, thumbs: &Path, now: u64) -> Full {
        let clip_id = util::fnv_hex(&util::path_key(path));
        let id = format!("{clip_id}-{now:x}");
        Full {
            thumb: thumbs.join(format!("{id}-full.jpg")).to_string_lossy().into_owned(),
            id,
            path: path.to_string_lossy().into_owned(),
            file: file.to_string_lossy().into_owned(),
            size: clip.size_bytes,
            kept: None,
            next: None,
            user: clip.into(),
            game: clip.game.clone(),
            game_id: clip.game_id.clone(),
            recorded_at: clip.recorded_at,
            width: clip.width,
            height: clip.height,
            duration: clip.duration,
        }
    }

    fn is_of(&self, path: &Path) -> bool {
        util::path_key(Path::new(&self.path)) == util::path_key(path)
    }

    fn expires_at(&self) -> Option<u64> {
        // A trim that isn't finished: the full clip may be the only version there is.
        if self.next.is_some() {
            return None;
        }
        self.kept.as_ref().map(|k| k.trimmed_at + KEEP_MS)
    }

    /// Is the clip's folder there? Not while its drive is unplugged.
    fn folder_is_there(&self) -> bool {
        Path::new(&self.path).parent().map_or(true, Path::is_dir)
    }

    /// Its file is gone, and not because the drive is unplugged or didn't answer.
    fn was_removed(&self) -> bool {
        std::fs::metadata(&self.file).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) && self.folder_is_there()
    }

    /// The full clip's edits once it's back: the part that was kept is selected, the frame is the trimmed clip's, and
    /// markers set in either are there. `cut`: the trimmed clip's edits.
    fn edits_back(&self, cut: Option<&Edits>) -> Edits {
        let own = self.user.edits.clone().unwrap_or_default();
        let Some(k) = &self.kept else {
            // Never trimmed: they're still the full clip's.
            return cut.cloned().or(self.user.edits.clone()).unwrap_or(Edits { out_t: self.duration, ..own });
        };
        let cut = cut.unwrap_or(&k.edits);
        let mut markers = own.markers;
        markers.extend(cut.markers.iter().map(|m| ms(m + k.zero)));
        markers.sort_by(f64::total_cmp);
        markers.dedup_by(|a, b| (*a - *b).abs() < 0.002);
        Edits { in_t: ms(k.at), out_t: ms(k.at + k.len).min(self.duration), markers, ..cut.clone() }
    }
}

/// Rounded to the millisecond, like the times the window sends.
fn ms(t: f64) -> f64 {
    (t * 1000.0).round() / 1000.0
}

fn size_of(path: &Path) -> Option<u64> {
    std::fs::metadata(path).ok().filter(|m| m.is_file()).map(|m| m.len())
}

fn folder_for(clip: &Path) -> PathBuf {
    clip.parent().unwrap_or(Path::new("")).join(FOLDER)
}

/// Does another program have the file open?
fn in_use(path: &Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    std::fs::File::options().read(true).share_mode(0).open(path).map_or_else(|e| matches!(e.raw_os_error(), Some(32 | 33)), |_| false)
}

/// Move a file, over any that's there. While another program has one of them open (an antivirus looking at a new file, a
/// thumbnail being made) it's tried again for a few seconds.
fn move_file(from: &Path, to: &Path) -> Result<(), String> {
    let mut tries = 0;
    loop {
        let e = match std::fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) => e,
        };
        tries += 1;
        if tries >= TRIES || !matches!(e.raw_os_error(), Some(5 | 32 | 33)) {
            util::log("warn", &format!("couldn't move {} to {}: {e}", from.display(), to.display()));
            // Replacing a file that's open is "access denied" to Windows.
            return Err(if in_use(from) || in_use(to) { "It's open in another program".into() } else { sys::io_reason(&e) });
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Give the finished file the clip's creation date (clips without a recording time in them are dated by it), and make
/// sure all of it is on the disk.
fn settle(part: &Path, clip: &Path) -> std::io::Result<()> {
    use std::os::windows::fs::FileTimesExt;
    let f = std::fs::File::options().write(true).open(part)?;
    if let Ok(created) = std::fs::metadata(clip).and_then(|m| m.created()) {
        f.set_times(std::fs::FileTimes::new().set_created(created))?;
    }
    f.sync_all()
}

pub struct TrimBin {
    /// The list, trim-bin.json.
    list: PathBuf,
    /// Held while files move, so nothing else looks at them halfway.
    fulls: Mutex<Vec<Full>>,
}

impl TrimBin {
    pub fn load(data: &Path) -> TrimBin {
        let list = data.join("trim-bin.json");
        TrimBin { fulls: Mutex::new(util::read_json_kept(&list)), list }
    }

    fn save(&self, fulls: &[Full]) -> Result<(), String> {
        util::write_json_synced(&self.list, &fulls).map_err(|e| {
            util::log("error", &format!("saving trim-bin.json: {e}"));
            format!("Couldn't write to the Trim bin: {e}")
        })
    }

    /// Cut `clip` down to `start`..`end`. On an error nothing has changed.
    pub fn trim(&self, lib: &Library, tools: &Tools, job: &Job, clip: &Clip, start: f64, end: f64) -> Result<(), String> {
        let path = Path::new(&clip.path);
        let (start, end) = (start.max(0.0), end.min(clip.duration));
        if !(end - start >= 0.2) {
            return Err("The selection is too short".into());
        }
        if start < 0.01 && end > clip.duration - 0.01 {
            return Err("The whole clip is selected".into());
        }
        if size_of(path) != Some(clip.size_bytes) {
            return Err(CHANGED.into());
        }
        let dir = folder_for(path);
        std::fs::create_dir_all(&dir).map_err(|e| sys::io_reason(&e))?;
        let name = |p: Option<&std::ffi::OsStr>| p.unwrap_or_default().to_string_lossy().into_owned();
        let (stem, ext) = (name(path.file_stem()), name(path.extension()));
        let part = dir.join(format!("{stem}.part.{ext}"));
        let full = util::unique_path(&dir, &stem, &ext);
        let done = self.trim_to(lib, tools, job, clip, start, end, &part, full);
        if done.is_err() {
            let _ = std::fs::remove_file(&part);
        }
        let _ = std::fs::remove_dir(&dir); // only goes if it's empty
        done
    }

    #[allow(clippy::too_many_arguments)]
    fn trim_to(&self, lib: &Library, tools: &Tools, job: &Job, clip: &Clip, start: f64, end: f64, part: &Path, file: PathBuf) -> Result<(), String> {
        let path = Path::new(&clip.path);
        let now = util::now_ms();
        let cut = Trim::new(tools, clip, start, end)?;
        let (in_t, len) = (ms(cut.in_t()), end - start);
        let zero = start - in_t;
        let old = clip.edits.clone().unwrap_or_default();
        let markers: Vec<f64> = old.markers.iter().filter(|m| (start - 0.001..=end + 0.001).contains(*m)).map(|m| ms((m - zero).max(0.0))).collect();

        // 1. The trimmed file, whole and checked, before anything else is touched.
        // The clip's own details stay in it; `trimmed` tells the library that GG's trim points and thumbnail aren't its.
        let mut meta = serde_json::json!({ "app": "Backtrack", "markers": markers, "trimmed": now });
        if clip.source != "gg" {
            meta["game"] = clip.game.clone().into();
            meta["recordedAt"] = clip.recorded_at.into();
        }
        cut.run(tools, clip, &meta.to_string(), part, job).map_err(short_reason)?;
        const WRONG: &str = "The trimmed video didn't come out right";
        let new = library::read_clip(tools, part).map_err(|e| {
            util::log("error", &format!("reading the trimmed {}: {e}", clip.path));
            WRONG.to_string()
        })?;
        let as_asked = (new.duration - (len + in_t)).abs() < 1.0
            && (new.width, new.height, new.audio_tracks.len()) == (clip.width, clip.height, clip.audio_tracks.len());
        if !as_asked {
            util::log("error", &format!("trimming {} to {start}..{end} made {new:?}", clip.path));
            return Err(WRONG.into());
        }
        settle(part, path).map_err(|e| sys::io_reason(&e))?;
        let out_t = if in_t > 0.0 { ms(in_t + len) } else { new.duration };
        let edits = Edits { in_t, out_t, markers, ..old };
        // The library leaves out anything smaller, so the clip would disappear from it.
        if new.size_bytes < library::MIN_SIZE {
            return Err("The selection is too short to keep as a clip".into());
        }
        // Its picture is the frame at the In point, which the clip may have been showing already.
        if let Some((_, name)) = library::trim_thumb(&clip.id, Some(now), Some(&edits)) {
            let (to, shown) = (lib.thumbs.join(name), library::trim_thumb(&clip.id, clip.trimmed, Some(&Edits { in_t: start, ..Edits::default() })));
            if !shown.map_or(false, |(_, n)| std::fs::copy(lib.thumbs.join(n), &to).is_ok()) {
                media::generate_thumb(tools, &clip.path, start, &to);
            }
        }

        // 2. The swap.
        let mut fulls = self.fulls.lock().unwrap();
        let _quiet = lib.hold_scans();
        if size_of(path) != Some(clip.size_bytes) {
            return Err(CHANGED.into());
        }
        let next = Kept { at: start, len, zero, size: new.size_bytes, trimmed_at: now, edits: edits.clone() };
        if let Some(i) = fulls.iter().position(|f| f.is_of(path) && Path::new(&f.file).is_file()) {
            // Trimmed before: the full version is in the bin already, so the new cut just replaces the old one.
            let was = fulls[i].kept.as_ref().filter(|k| k.size == clip.size_bytes).map(|k| k.zero);
            let Some(was) = was else {
                return Err("The Trim bin still has another clip of this name. Restore or delete that one first".into());
            };
            fulls[i].next = Some(Kept { at: was + next.at, zero: was + next.zero, ..next });
            let moved = self.save(&fulls).and_then(|_| move_file(part, path));
            let next = fulls[i].next.take();
            if let Err(e) = moved {
                let _ = self.save(&fulls);
                return Err(e);
            }
            fulls[i].kept = next;
        } else {
            fulls.retain(|f| !f.is_of(path)); // one whose file was removed by hand
            let mut f = Full::new(clip, path, file.clone(), &lib.thumbs, now);
            f.next = Some(next.clone());
            let shown = clip.thumb.as_ref().map_or(false, |t| std::fs::copy(t, &f.thumb).is_ok());
            if !shown {
                media::generate_thumb(tools, &clip.path, start, Path::new(&f.thumb));
            }
            fulls.push(f);
            let undo = |fulls: &mut Vec<Full>, e: String| {
                if let Some(f) = fulls.pop() {
                    let _ = std::fs::remove_file(f.thumb);
                }
                let _ = self.save(fulls);
                Err(e)
            };
            if let Err(e) = self.save(&fulls).and_then(|_| move_file(path, &file)) {
                return undo(&mut fulls, e);
            }
            if let Err(e) = move_file(part, path) {
                if move_file(&file, path).is_ok() {
                    return undo(&mut fulls, e);
                }
                // Neither fits. The full clip stays in the bin as an unfinished trim, until `expire` can put it back.
                return Err(format!("{e}. The full clip is in the Trim bin"));
            }
            if let Some(f) = fulls.last_mut() {
                f.kept = f.next.take();
            }
        }
        // 3. Both files are in place. If this is as far as it gets, `recover` does the rest at the next start.
        if lib.set_user(path, UserEntry { edits: Some(edits), ..clip.into() }).is_ok() {
            let _ = self.save(&fulls);
        }
        util::log("info", &format!("trimmed {} to {start:.3}..{end:.3} ({} → {} bytes)", clip.path, clip.size_bytes, new.size_bytes));
        Ok(())
    }

    /// The full clips, newest trim first.
    pub fn list(&self, lib: &Library) -> Vec<FullClip> {
        let fulls = self.fulls.lock().unwrap();
        let mut out: Vec<FullClip> = fulls
            .iter()
            .filter(|f| Path::new(&f.file).is_file())
            .filter_map(|f| {
                let path = Path::new(&f.path);
                Some(FullClip {
                    id: f.id.clone(),
                    clip_id: util::fnv_hex(&util::path_key(path)),
                    file_name: path.file_name()?.to_string_lossy().into_owned(),
                    // The trimmed clip's: it may have been renamed since. If that was deleted, the one it had.
                    name: lib.user(path).unwrap_or_else(|| f.user.clone()).name,
                    game: f.game.clone(),
                    game_id: f.game_id.clone(),
                    recorded_at: f.recorded_at,
                    width: f.width,
                    height: f.height,
                    thumb: Some(f.thumb.clone()).filter(|t| Path::new(t).is_file()),
                    duration: f.duration,
                    size_bytes: f.size,
                    trimmed_at: f.kept.as_ref().or(f.next.as_ref())?.trimmed_at,
                    expires_at: f.expires_at(),
                })
            })
            .collect();
        out.sort_by(|a, b| b.trimmed_at.cmp(&a.trimmed_at));
        out
    }

    /// Put full clips back where they were, in place of their trimmed versions. → the ones that are back, and the rest.
    pub fn restore(&self, lib: &Library, ids: &[String]) -> (Vec<String>, Vec<Failure>) {
        let mut fulls = self.fulls.lock().unwrap();
        let _quiet = lib.hold_scans();
        let (mut restored, mut failed) = (Vec::new(), Vec::new());
        for id in ids {
            let done = match fulls.iter().position(|f| f.id == *id) {
                None => Err("It's no longer in the Trim bin".to_string()),
                Some(i) => put_back(lib, &fulls[i]).map(|_| fulls.remove(i)),
            };
            match done {
                Ok(f) => {
                    let _ = self.save(&fulls);
                    tidy(&f);
                    util::log("info", &format!("restored the full version of {}", f.path));
                    restored.push(id.clone());
                }
                Err(error) => {
                    util::log("warn", &format!("couldn't restore full clip {id}: {error}"));
                    failed.push(Failure { id: id.clone(), error });
                }
            }
        }
        (restored, failed)
    }

    /// Delete full clips for good. One that's gone already is what was asked for.
    pub fn delete(&self, ids: &[String]) -> (Vec<String>, Vec<Failure>) {
        let mut fulls = self.fulls.lock().unwrap();
        let (mut deleted, mut failed) = (Vec::new(), Vec::new());
        for id in ids {
            match self.remove(&mut fulls, id) {
                Ok(()) => deleted.push(id.clone()),
                Err(error) => failed.push(Failure { id: id.clone(), error }),
            }
        }
        (deleted, failed)
    }

    fn remove(&self, fulls: &mut Vec<Full>, id: &str) -> Result<(), String> {
        let Some(i) = fulls.iter().position(|f| f.id == id) else { return Ok(()) };
        if let Some(Err(e)) = sys::delete_all(&[fulls[i].file.clone()]).pop() {
            util::log("warn", &format!("couldn't delete {}: {e}", fulls[i].file));
            return Err(e);
        }
        let f = fulls.remove(i);
        let _ = self.save(fulls);
        tidy(&f);
        util::log("info", &format!("deleted the full version of {}", f.path));
        Ok(())
    }

    /// Delete the full clips whose 24 hours are over. One that can't be deleted yet is tried again next time, and so is a
    /// trim that couldn't be finished or undone. Returns whether the bin changed.
    pub fn expire(&self, lib: &Library, now: u64) -> bool {
        let mut fulls = self.fulls.lock().unwrap();
        let state = |fulls: &[Full]| (fulls.len(), fulls.iter().filter(|f| f.next.is_some()).count());
        let before = state(&fulls);
        if before.1 > 0 {
            let _quiet = lib.hold_scans();
            fulls.retain_mut(|f| f.next.is_none() || finish(lib, f));
        }
        // Ones whose file was removed by hand only leave the list. Nothing is deleted on the strength of a file not being
        // found; if it's there after all, `adopt` finds it.
        fulls.retain(|f| {
            let gone = f.was_removed();
            if gone {
                tidy(f);
            }
            !gone
        });
        let mut changed = state(&fulls) != before;
        if changed {
            let _ = self.save(&fulls);
        }
        let over = |f: &Full| f.expires_at().map_or(false, |t| t <= now) && Path::new(&f.file).is_file();
        let ids: Vec<String> = fulls.iter().filter(|f| over(f)).map(|f| f.id.clone()).collect();
        for id in ids {
            changed |= self.remove(&mut fulls, &id).is_ok();
        }
        changed
    }

    /// How long to wait before looking for expired ones: until the next runs out, or a minute, so a clock that's changed or
    /// a PC that slept doesn't matter. One that's over but couldn't be deleted is tried once a minute.
    pub fn next_look(&self, now: u64) -> Duration {
        let next = self.fulls.lock().unwrap().iter().filter_map(Full::expires_at).min().unwrap_or(u64::MAX);
        Duration::from_millis(next.checked_sub(now).filter(|d| *d > 0).unwrap_or(u64::MAX).clamp(1_000, 60_000))
    }

    /// The trimmed version of a clip was deleted: remember its name, favourite, exports and edits for when the full one is
    /// restored.
    pub fn trimmed_deleted(&self, path: &Path, entry: Option<&UserEntry>) {
        let mut fulls = self.fulls.lock().unwrap();
        let (Some(f), Some(e)) = (fulls.iter_mut().find(|f| f.is_of(path)), entry) else { return };
        (f.user.name, f.user.fav, f.user.exports) = (e.name.clone(), e.fav, e.exports.clone());
        if let (Some(k), Some(edits)) = (&mut f.kept, &e.edits) {
            k.edits = edits.clone();
        }
        let _ = self.save(&fulls);
    }

    /// At startup, before the library looks: finish or undo a trim or restore that Backtrack didn't get to the end of.
    pub fn recover(&self, lib: &Library, clip_dirs: &[String]) {
        let mut fulls = self.fulls.lock().unwrap();
        let mut dirs: Vec<PathBuf> = clip_dirs.iter().map(|d| Path::new(d).join(FOLDER)).collect();
        dirs.extend(fulls.iter().map(|f| folder_for(Path::new(&f.path))));
        let (before, unfinished) = (fulls.len(), fulls.iter().any(|f| f.next.is_some()));
        fulls.retain_mut(|f| finish(lib, f));
        if unfinished || fulls.len() != before {
            let _ = self.save(&fulls);
        }
        for d in dirs {
            // A trimmed file that was never finished
            for e in std::fs::read_dir(&d).into_iter().flatten().flatten().filter(|e| util::is_partial(&e.path())) {
                let _ = std::fs::remove_file(e.path());
            }
            let _ = std::fs::remove_dir(&d);
        }
    }

    /// Full clips in the clip folders' bins that aren't on the list (it was lost, or the PC's Windows was reinstalled):
    /// list them again, with 24 hours from now. Without this they'd take up space for good. One without a trimmed version
    /// goes back to the library instead: it may be the only one there is. Returns whether there were any.
    pub fn adopt(&self, lib: &Library, tools: &Tools, clip_dirs: &[String]) -> bool {
        let mut fulls = self.fulls.lock().unwrap();
        let (before, mut back) = (fulls.len(), false);
        for dir in clip_dirs.iter().map(Path::new) {
            for e in std::fs::read_dir(dir.join(FOLDER)).into_iter().flatten().flatten() {
                let (file, path) = (e.path(), dir.join(e.file_name()));
                let known = |f: &Full| util::path_key(Path::new(&f.file)) == util::path_key(&file) || f.is_of(&path);
                if fulls.iter().any(known) || util::is_partial(&file) {
                    continue;
                }
                let Ok(clip) = library::read_clip(tools, &file) else { continue };
                let cut = size_of(&path).filter(|_| library::read_clip(tools, &path).map_or(false, |c| c.trimmed.is_some()));
                let Some(cut) = cut else {
                    // Beside a clip that has its name now, if there is one
                    let name = |p: Option<&std::ffi::OsStr>| p.unwrap_or_default().to_string_lossy().into_owned();
                    let to = util::unique_path(dir, &name(path.file_stem()), &name(path.extension()));
                    if move_file(&file, &to).is_ok() {
                        util::log("info", &format!("put a full clip that wasn't on the Trim bin's list back: {}", to.display()));
                        back = true;
                    }
                    continue;
                };
                let now = util::now_ms();
                let mut f = Full::new(&clip, &path, file, &lib.thumbs, now);
                let whole = Edits { out_t: clip.duration, ..Edits::default() };
                f.kept = Some(Kept { at: 0.0, len: clip.duration, zero: 0.0, size: cut, trimmed_at: now, edits: whole });
                media::generate_thumb(tools, &clip.path, (clip.duration * 0.3).min(3.0), Path::new(&f.thumb));
                util::log("info", &format!("found a full clip that wasn't on the Trim bin's list: {}", f.file));
                fulls.push(f);
            }
            let _ = std::fs::remove_dir(dir.join(FOLDER)); // only goes if it's empty
        }
        let found = fulls.len() != before;
        if found {
            let _ = self.save(&fulls);
        }
        found || back
    }
}

/// Finish or undo a trim or restore that Backtrack didn't get to the end of. → whether the full clip is still in the bin.
fn finish(lib: &Library, f: &mut Full) -> bool {
    if !f.folder_is_there() {
        return true; // its drive is unplugged: nothing can be told about it yet
    }
    let (path, file) = (PathBuf::from(&f.path), PathBuf::from(&f.file));
    let (now, full) = (size_of(&path), size_of(&file));
    let Some(next) = f.next.take() else {
        if full.is_some() || now != Some(f.size) {
            return true;
        }
        // Restored; only its edits and the list were left to do.
        let user = lib.user(&path).unwrap_or(f.user.clone());
        let edits = f.edits_back(user.edits.as_ref());
        let _ = lib.set_user(&path, UserEntry { edits: Some(edits), ..user });
        tidy(f);
        return false;
    };
    if full.is_some() && now == Some(next.size) {
        // Both files were in place; only the clip's edits and the list were left to do.
        let user = lib.user(&path).unwrap_or(f.user.clone());
        let _ = lib.set_user(&path, UserEntry { edits: Some(next.edits.clone()), ..user });
        f.kept = Some(next);
        util::log("info", &format!("finished trimming {}", f.path));
    } else if f.kept.is_none() {
        // A first trim that didn't happen: the full clip is in its place, or goes back there. If it can't (it's open
        // somewhere, or something else has its name), it stays in the bin, unfinished, and this is tried again.
        if full.is_some() && (now.is_some() || std::fs::rename(&file, &path).is_err()) {
            f.next = Some(next);
            return true;
        }
        util::log("info", &format!("undid an unfinished trim of {}", f.path));
        tidy(f);
        return false;
    }
    true
}

/// The full clip's file takes its place back, and its edits with it.
fn put_back(lib: &Library, f: &Full) -> Result<(), String> {
    let (path, file) = (Path::new(&f.path), Path::new(&f.file));
    if !file.is_file() {
        return Err("The file isn't there any more".into());
    }
    let trimmed = size_of(path);
    let ours = |size: u64| f.kept.iter().chain(&f.next).any(|k| k.size == size);
    if trimmed.map_or(false, |size| !ours(size)) {
        return Err(NAME_TAKEN.into());
    }
    let user = lib.user(path).unwrap_or(UserEntry { edits: None, ..f.user.clone() });
    let edits = f.edits_back(user.edits.as_ref());
    move_file(file, path)?;
    let _ = lib.set_user(path, UserEntry { edits: Some(edits), ..user });
    Ok(())
}

/// A full clip left the bin: so do its picture, and the folder if that's empty now.
fn tidy(f: &Full) {
    let _ = std::fs::remove_file(&f.thumb);
    let _ = std::fs::remove_dir(folder_for(Path::new(&f.path)));
}

/// ffmpeg's error in a few words (the whole of it is in the log).
fn short_reason(e: String) -> String {
    let has = |s: &str| e.contains(s);
    if has("No space left") {
        "There isn't enough free space on its drive".into()
    } else if has("Permission denied") {
        "Windows denied access to it".into()
    } else if has("cancelled") {
        "It was cancelled".into()
    } else if has("Couldn't start") {
        e
    } else {
        "FFmpeg couldn't cut this video".into()
    }
}

#[cfg(test)]
mod tests;
