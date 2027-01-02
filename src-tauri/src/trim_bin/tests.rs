use super::*;
use std::os::windows::fs::OpenOptionsExt;

/// A clips folder with a data and a cache folder of its own, under the system temp folder.
struct Home {
    root: PathBuf,
    clips: PathBuf,
    lib: Library,
    bin: TrimBin,
    tools: Tools,
    job: Job,
}

impl Home {
    fn new(name: &str) -> Option<Home> {
        let Some(tools) = crate::ffmpeg::locate() else {
            eprintln!("skipped: no ffmpeg");
            return None;
        };
        let root = std::env::temp_dir().join(format!("bt-trim-{name}-{}-{}", std::process::id(), util::now_ms()));
        for d in ["clips", "data", "cache"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let (lib, bin) = (Library::at(&root.join("data"), &root.join("cache")), TrimBin::load(&root.join("data")));
        Some(Home { clips: root.join("clips"), root, lib, bin, tools, job: Job::default() })
    }

    /// Backtrack starts again: everything is read from the disk.
    fn restart(&mut self) {
        self.lib = Library::at(&self.root.join("data"), &self.root.join("cache"));
        self.bin = TrimBin::load(&self.root.join("data"));
        self.bin.recover(&self.lib, &self.dirs());
    }

    fn dirs(&self) -> Vec<String> {
        vec![self.clips.to_string_lossy().into_owned()]
    }

    fn scan(&self) -> Vec<Clip> {
        self.lib.scan(Some(&self.tools), &self.dirs())
    }

    fn clip(&self) -> Clip {
        let mut all = self.scan();
        assert_eq!(all.len(), 1, "one clip in the library");
        all.remove(0)
    }

    fn trim(&self, start: f64, end: f64) -> Result<(), String> {
        self.bin.trim(&self.lib, &self.tools, &self.job, &self.clip(), start, end)
    }

    fn folder(&self) -> PathBuf {
        self.clips.join(FOLDER)
    }

    /// A 12 s clip with two sound tracks and a keyframe a second. The picture's brightness says what time it is; the
    /// noise makes the file big enough for a clip.
    fn record(&self, name: &str, tags: &[&str]) -> PathBuf {
        let to = self.clips.join(name);
        let mut c = self.tools.ffmpeg_cmd();
        c.args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg("color=c=black:s=320x180:r=60:d=12,format=yuv420p,geq=lum='16+floor(T*10)*1.5':cb=128:cr=128,noise=alls=30:allf=t")
            .args(["-f", "lavfi", "-i", "sine=f=440:r=48000:d=12", "-map", "0:v", "-map", "1:a", "-map", "1:a"])
            .args(["-c:v", "libx264", "-preset", "ultrafast", "-crf", "12", "-g", "60", "-keyint_min", "60", "-sc_threshold", "0", "-c:a", "aac"])
            .args(["-metadata:s:a:0", "handler_name=Game", "-metadata:s:a:1", "handler_name=Mic", "-metadata:s:a:0", "title=Game", "-metadata:s:a:1", "title=Mic"]);
        for t in tags {
            c.args(["-metadata", t]);
        }
        if !name.ends_with("mkv") {
            c.args(["-movflags", "+faststart+use_metadata_tags"]);
        }
        let made = c.arg(&to).output().unwrap();
        assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
        // Recorded a while ago
        let f = std::fs::File::options().write(true).open(&to).unwrap();
        let then = std::time::SystemTime::now() - Duration::from_secs(5 * 24 * 3600);
        use std::os::windows::fs::FileTimesExt;
        f.set_times(std::fs::FileTimes::new().set_created(then).set_modified(then)).unwrap();
        to
    }

    /// The moment of the recording that `file` shows `at` seconds in, from its brightness (to a tenth of a second).
    fn shows(&self, file: &Path, at: f64) -> f64 {
        let f = self.tools.ffmpeg_cmd().args(["-v", "error", "-ss", &at.to_string(), "-i"]).arg(file)
            .args(["-map", "0:v:0", "-frames:v", "1", "-pix_fmt", "yuv420p", "-f", "rawvideo", "-"]).output().unwrap();
        let luma = f.stdout[..320 * 180].iter().map(|b| *b as f64).sum::<f64>() / (320.0 * 180.0);
        ((luma - 15.2) / 1.5).round() / 10.0 // 0.8 below what geq asks for, on average
    }

    fn done(self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

const META: &str = r#"BACKTRACK_META={"app":"Backtrack","game":"Rocket League","markers":[1.0,5.0,7.5],"recordedAt":1790000000000}"#;
const DAY: u64 = 24 * 3600 * 1000;

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 0.03
}

/// Trim, trim again, restore: the clip keeps its place in the library and everything the user did with it, and the full
/// version comes back byte for byte.
#[test]
fn trim_twice_and_restore() {
    let Some(h) = Home::new("twice") else { return };
    let path = h.record("Rocket-League__2026-09-21__14-13-20.mp4", &[META]);
    let bytes = std::fs::read(&path).unwrap();
    let was = h.clip();
    let shared = library::ExportRecord { path: "x.mp4".into(), size_bytes: 1, preset: "d20".into(), width: 1, height: 1, fps: 60, at: 5 };
    h.lib.set_fav(&was.id, true).unwrap();
    h.lib.add_export(&was.id, shared).unwrap();
    h.lib.set_name(&was.id, "Overtime winner").unwrap();
    h.lib.save_edits(&was.id, Edits { in_t: 4.25, out_t: 9.5, markers: vec![1.0, 5.0, 7.5], canvas: "9:16".into(), crop_x: 0.2, ..Edits::default() }).unwrap();

    h.trim(4.25, 9.5).unwrap();
    let c = h.clip();
    assert_eq!((&c.id, &c.path, c.recorded_at, &c.game, c.fav, c.exports.len()), (&was.id, &was.path, 1790000000000, &was.game, true, 1));
    assert_eq!(c.name.as_deref(), Some("Overtime winner"));
    assert_eq!(c.audio_tracks.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), ["Game", "Mic"]);
    assert!(close(c.duration, 5.25), "{}", c.duration);
    assert!(c.size_bytes < was.size_bytes && c.modified > was.modified);
    let e = c.edits.clone().unwrap();
    assert_eq!((e.in_t, e.out_t, e.markers, e.canvas.as_str(), e.crop_x), (0.0, c.duration, vec![0.75, 3.25], "9:16", 0.2));
    assert_eq!((h.shows(&path, 0.0), h.shows(&path, 2.0)), (4.2, 6.2), "opens exactly on the In point");
    let own = format!("{}-{:x}-in-0.jpg", c.id, c.trimmed.unwrap());
    assert!(c.thumb.as_deref().unwrap().ends_with(&own), "its own picture is there straight away: {:?}", c.thumb);

    let full = h.bin.list(&h.lib);
    assert_eq!(full.len(), 1);
    assert_eq!((&full[0].clip_id, full[0].size_bytes, full[0].duration, full[0].recorded_at), (&was.id, was.size_bytes, was.duration, was.recorded_at));
    assert_eq!(full[0].expires_at, Some(full[0].trimmed_at + DAY));
    assert!(full[0].thumb.is_some() && full[0].name.as_deref() == Some("Overtime winner"));
    assert!(!h.folder().join("Rocket-League__2026-09-21__14-13-20.part.mp4").exists());
    // Renamed while it's in the bin: both versions have the new name.
    h.lib.set_name(&was.id, "Overtime").unwrap();
    assert_eq!(h.bin.list(&h.lib)[0].name.as_deref(), Some("Overtime"));

    // Again, from the trimmed clip, with a marker added and one that falls outside. The bin keeps the first full version.
    h.lib.save_edits(&c.id, Edits { in_t: 0.0, out_t: 5.25, markers: vec![0.75, 2.0, 3.25], ..Edits::default() }).unwrap();
    std::thread::sleep(Duration::from_millis(20));
    h.trim(1.1, 3.0).unwrap();
    let c2 = h.clip();
    assert!(close(c2.duration, 1.9), "{}", c2.duration);
    assert_eq!(c2.edits.clone().unwrap().markers, vec![0.9]);
    assert_eq!((h.shows(&path, 0.0), h.shows(&path, 1.0)), (5.3, 6.3), "4.25 + 1.1 s into the full clip");
    let again = h.bin.list(&h.lib);
    assert_eq!((again.len(), &again[0].id, again[0].size_bytes), (1, &full[0].id, was.size_bytes));
    assert!(again[0].expires_at > full[0].expires_at, "its 24 hours start over");
    // Only the end, down to the first keyframe's lead-in: the start doesn't move.
    h.trim(0.0, 1.5).unwrap();
    assert_eq!(h.shows(&path, 0.0), 5.3);

    let (ok, failed) = h.bin.restore(&h.lib, &[full[0].id.clone()]);
    assert!(ok.len() == 1 && failed.is_empty(), "{failed:?}");
    assert!(std::fs::read(&path).unwrap() == bytes, "the full clip, byte for byte");
    let back = h.clip();
    assert_eq!(back.name.as_deref(), Some("Overtime"));
    assert_eq!((&back.id, back.duration, back.modified, back.recorded_at, back.fav, back.exports.len(), back.trimmed), (&was.id, was.duration, was.modified, was.recorded_at, true, 1, None));
    let e = back.edits.unwrap();
    assert!(close(e.in_t, 5.35) && close(e.out_t, 6.85), "the part that was kept is selected: {e:?}");
    assert_eq!(e.markers, vec![1.0, 5.0, 6.25, 7.5], "every marker, the added one too");
    assert!(h.bin.list(&h.lib).is_empty() && !h.folder().exists(), "the bin's folder goes with the last clip");
    h.done();
}

/// A clip from GG keeps GG's details, but not GG's trim points and thumbnail, which are of the full clip. One without
/// any details keeps its date and its name's game. An MKV can't open mid-way, so it keeps a short lead-in instead.
#[test]
fn clips_from_other_programs() {
    let Some(h) = Home::new("others") else { return };
    let pic = h.root.join("gg.jpg");
    std::fs::write(&pic, b"jpg").unwrap();
    let gg = serde_json::json!({ "last_game_name": "PEAK", "is_manually_trimmed": true, "clip_start_point": 2.0, "clip_end_point": 9.0,
        "thumbnail_path": pic.to_string_lossy(), "recording_timestamp": "2026-10-13T22:36:47Z" });
    let path = h.record("PEAK__2026-10-13__22-36-45.mp4", &[&format!("STEELSERIES_META0000={gg}")]);
    let was = h.clip();
    assert_eq!((was.source.as_str(), was.thumb.as_deref(), was.edits.as_ref().unwrap().in_t), ("gg", pic.to_str(), 2.0));
    h.trim(2.0, 9.0).unwrap();
    let c = h.clip();
    assert_eq!((c.source.as_str(), c.game.as_str(), c.recorded_at), ("gg", "PEAK", was.recorded_at));
    assert!(close(c.duration, 7.0) && c.edits.as_ref().unwrap().in_t == 0.0, "{:?}", c.edits);
    assert_ne!(c.thumb.as_deref(), pic.to_str());
    assert_eq!(h.shows(&path, 0.0), 2.0);
    // Even with everything Backtrack knows about it gone, the file says it's trimmed.
    let fresh = Library::at(&h.root.join("data2"), &h.root.join("cache2")).scan(Some(&h.tools), &h.dirs()).remove(0);
    assert_eq!((fresh.edits.is_none(), fresh.thumb), (true, None));
    std::fs::remove_file(&path).unwrap();
    h.bin.delete(&[h.bin.list(&h.lib)[0].id.clone()]);

    let path = h.record("Portal-2__clip.mp4", &[]);
    let was = h.clip();
    h.trim(3.0, 6.0).unwrap();
    let c = h.clip();
    assert_eq!((c.game.as_str(), c.recorded_at), ("Portal 2", was.recorded_at), "dated by the file, which keeps its creation date");
    std::fs::remove_file(&path).unwrap();
    h.bin.delete(&[h.bin.list(&h.lib)[0].id.clone()]);

    let path = h.record("obs.mkv", &[]);
    let was = h.clip();
    h.trim(3.5, 6.0).unwrap();
    let c = h.clip();
    let e = c.edits.clone().unwrap();
    assert!((c.duration - 3.0).abs() < 0.06 && close(e.in_t, 0.5) && close(e.out_t, 3.0), "{} {e:?}", c.duration);
    assert_eq!(h.shows(&path, e.in_t + 0.01), 3.5);
    assert_eq!((c.recorded_at, c.audio_tracks.len()), (was.recorded_at, 2));
    h.bin.restore(&h.lib, &[h.bin.list(&h.lib)[0].id.clone()]);
    let e = h.clip().edits.unwrap();
    assert!(close(e.in_t, 3.5) && close(e.out_t, 6.0), "{e:?}");
    h.done();
}

/// While another program has the clip open nothing is changed and no file is left behind, and it works once it's closed.
#[test]
fn a_clip_thats_in_use_stays_as_it_is() {
    let Some(h) = Home::new("busy") else { return };
    let path = h.record("a.mp4", &[META]);
    let bytes = std::fs::read(&path).unwrap();
    let hold = |p: &Path| std::fs::File::options().read(true).share_mode(1).open(p).unwrap(); // FILE_SHARE_READ
    let open = hold(&path);
    assert_eq!(h.trim(2.0, 5.0).unwrap_err(), "It's open in another program");
    assert!(h.bin.list(&h.lib).is_empty() && !h.folder().exists() && std::fs::read(&path).unwrap() == bytes);
    drop(open);
    assert!(h.trim(0.0, 12.0).is_err() && h.trim(3.0, 3.1).is_err() && h.trim(5.0, 3.0).is_err());

    h.trim(2.0, 5.0).unwrap();
    let (id, short) = (h.bin.list(&h.lib)[0].id.clone(), std::fs::read(&path).unwrap());
    let open = hold(&path);
    assert_eq!(h.trim(0.5, 2.0).unwrap_err(), "It's open in another program");
    let (ok, failed) = h.bin.restore(&h.lib, &[id.clone(), "gone".into()]);
    assert!(ok.is_empty() && failed.len() == 2, "{failed:?}");
    assert_eq!((failed[0].error.as_str(), failed[1].error.as_str()), ("It's open in another program", "It's no longer in the Trim bin"));
    drop(open);
    assert!(std::fs::read(&path).unwrap() == short, "still the trimmed clip");
    let file = h.folder().join("a.mp4");
    let open = hold(&file);
    assert_eq!(h.bin.delete(&[id.clone()]).1[0].error, "It's open in another program");
    drop(open);

    // Something else with the clip's name is never replaced.
    std::fs::write(&path, b"somebody else's file").unwrap();
    assert_eq!(h.bin.restore(&h.lib, &[id.clone()]).1[0].error, NAME_TAKEN);
    std::fs::write(&path, &short).unwrap();
    assert_eq!(h.bin.restore(&h.lib, &[id]).0.len(), 1);
    assert!(std::fs::read(&path).unwrap() == bytes);
    h.done();
}

/// The trimmed clip can be deleted and the full one restored after it, with the name, favourite and exports it had. Full
/// clips go by themselves after 24 hours, or when they're deleted, and the trimmed clip stays.
#[test]
fn deleting_and_running_out() {
    let Some(mut h) = Home::new("expire") else { return };
    let path = h.record("a.mp4", &[META]);
    h.trim(2.0, 5.0).unwrap();
    let c = h.clip();
    h.lib.set_fav(&c.id, true).unwrap();
    h.lib.set_name(&c.id, "Ace").unwrap();
    std::fs::remove_file(&path).unwrap();
    let f = h.lib.forget(&c.id).unwrap();
    h.bin.trimmed_deleted(&path, f.entry.as_ref());
    h.restart();
    assert_eq!(h.bin.list(&h.lib).iter().map(|f| f.name.as_deref()).collect::<Vec<_>>(), [Some("Ace")]);
    h.bin.restore(&h.lib, &[h.bin.list(&h.lib)[0].id.clone()]);
    let c = h.clip();
    assert!(c.fav && c.name.as_deref() == Some("Ace") && c.duration > 11.9 && close(c.edits.unwrap().in_t, 2.0));

    h.trim(2.0, 5.0).unwrap();
    let at = h.bin.list(&h.lib)[0].trimmed_at;
    assert_eq!(h.bin.next_look(at), Duration::from_secs(60));
    assert_eq!(h.bin.next_look(at + DAY - 5_000), Duration::from_secs(5));
    assert!(!h.bin.expire(&h.lib, at + DAY - 1));
    assert_eq!(h.bin.list(&h.lib).len(), 1);
    // It's open somewhere when its time is up: later, then.
    let open = std::fs::File::options().read(true).share_mode(1).open(h.folder().join("a.mp4")).unwrap();
    assert!(!h.bin.expire(&h.lib, at + DAY));
    assert_eq!(h.bin.next_look(at + DAY), Duration::from_secs(60));
    drop(open);
    assert!(h.bin.expire(&h.lib, at + DAY));
    assert!(h.bin.list(&h.lib).is_empty() && !h.folder().exists() && close(h.clip().duration, 3.0));

    // Its file was deleted in Explorer: it isn't listed, and trimming again keeps what's now the fullest version.
    h.trim(0.5, 2.5).unwrap();
    std::fs::remove_file(h.folder().join("a.mp4")).unwrap();
    assert!(h.bin.list(&h.lib).is_empty());
    h.trim(0.5, 1.5).unwrap();
    let l = h.bin.list(&h.lib);
    assert!(l.len() == 1 && close(l[0].duration, 2.0), "{l:?}");
    assert_eq!(h.bin.delete(&[l[0].id.clone(), "gone".into()]).0.len(), 2, "one that's gone already counts as deleted");
    assert!(h.bin.list(&h.lib).is_empty() && !h.folder().exists() && close(h.clip().duration, 1.0));
    h.done();
}

/// The PC loses power at each step of a trim or a restore: at the next start the clip is either as it was or trimmed
/// with its full version in the bin, never missing.
#[test]
fn power_cuts() {
    let Some(mut h) = Home::new("power") else { return };
    let path = h.record("a.mp4", &[META]);
    let list = h.root.join("data").join("trim-bin.json");
    let store = h.root.join("data").join("store.json");
    let was = h.clip();
    h.lib.save_edits(&was.id, Edits { in_t: 2.0, out_t: 5.0, ..Edits::default() }).unwrap();
    let (full, old_store) = (std::fs::read(&path).unwrap(), std::fs::read(&store).unwrap());
    h.trim(2.0, 5.0).unwrap();
    let (short, new_store) = (std::fs::read(&path).unwrap(), std::fs::read(&store).unwrap());
    let done = std::fs::read(&list).unwrap();
    let in_bin = h.folder().join("a.mp4");
    let part = h.folder().join("a.part.mp4");
    // The list as it is while the files move.
    let mut v: Vec<Full> = serde_json::from_slice(&done).unwrap();
    v[0].next = v[0].kept.take();
    let moving = serde_json::to_vec(&v).unwrap();
    let put = |p: &Path, b: Option<&Vec<u8>>| match b {
        Some(b) => {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, b).unwrap()
        }
        None => drop(std::fs::remove_file(p)),
    };
    // (clip's file, in the bin, half-written) → is it trimmed afterwards?
    for (at, clip, bin, part_, trimmed) in [
        ("before the full clip moved", Some(&full), None, Some(&short), false),
        ("between the two moves", None, Some(&full), Some(&short), false),
        ("before the edits were saved", Some(&short), Some(&full), None, true),
    ] {
        put(&path, clip);
        put(&in_bin, bin);
        put(&part, part_);
        std::fs::write(&list, &moving).unwrap();
        std::fs::write(&store, &old_store).unwrap();
        h.restart();
        let c = h.clip();
        let e = c.edits.unwrap();
        assert!(!part.exists(), "{at}");
        if trimmed {
            assert!(close(c.duration, 3.0) && e.in_t == 0.0 && close(e.out_t, 3.0), "{at}: {e:?}");
            assert_eq!(h.bin.list(&h.lib).len(), 1, "{at}");
            assert!(std::fs::read(&in_bin).unwrap() == full, "{at}");
        } else {
            assert!(std::fs::read(&path).unwrap() == full && (e.in_t, e.out_t) == (2.0, 5.0), "{at}: {e:?}");
            assert!(h.bin.list(&h.lib).is_empty() && !h.folder().exists(), "{at}");
        }
        h.restart(); // and that's settled
        assert_eq!(h.bin.list(&h.lib).len(), trimmed as usize, "{at}");
    }

    // The second trim of a clip: the old cut or the new one, and the same full version either way.
    std::fs::write(&store, &new_store).unwrap();
    h.restart();
    h.trim(1.0, 2.0).unwrap();
    let shorter = std::fs::read(&path).unwrap();
    let mut v: Vec<Full> = serde_json::from_slice(&std::fs::read(&list).unwrap()).unwrap();
    v[0].next = v[0].kept.take();
    v[0].kept = serde_json::from_slice::<Vec<Full>>(&done).unwrap()[0].kept.clone();
    for (clip, dur) in [(&short, 3.0), (&shorter, 1.0)] {
        put(&path, Some(clip));
        std::fs::write(&list, serde_json::to_vec(&v).unwrap()).unwrap();
        std::fs::write(&store, &new_store).unwrap();
        h.restart();
        let c = h.clip();
        assert!(close(c.duration, dur) && close(c.edits.unwrap().out_t, dur));
        assert!(h.bin.list(&h.lib).len() == 1 && std::fs::read(&in_bin).unwrap() == full);
    }

    // A restore: the full clip is back, but that wasn't saved.
    std::fs::rename(&in_bin, &path).unwrap();
    h.restart();
    let e = h.clip().edits.unwrap();
    assert!(close(e.in_t, 3.0) && close(e.out_t, 4.0), "{e:?}");
    assert!(h.bin.list(&h.lib).is_empty() && !h.folder().exists());

    // The list itself is lost: full clips that are found get 24 hours more.
    h.trim(2.0, 5.0).unwrap();
    std::fs::remove_file(&list).unwrap();
    h.restart();
    assert!(h.bin.list(&h.lib).is_empty());
    assert!(h.bin.adopt(&h.lib, &h.tools, &h.dirs()) && !h.bin.adopt(&h.lib, &h.tools, &h.dirs()));
    let l = h.bin.list(&h.lib);
    assert_eq!((l.len(), &l[0].clip_id, l[0].game.as_str(), l[0].expires_at), (1, &was.id, "Rocket League", Some(l[0].trimmed_at + DAY)));
    assert_eq!(h.bin.restore(&h.lib, &[l[0].id.clone()]).0.len(), 1);
    assert!(std::fs::read(&path).unwrap() == full);
    h.done();
}

/// A full clip that may be the only version there is never runs out: it's kept until it's back in its place.
#[test]
fn the_only_version_never_runs_out() {
    let Some(mut h) = Home::new("only") else { return };
    let path = h.record("a.mp4", &[META]);
    let list = h.root.join("data").join("trim-bin.json");
    let full = std::fs::read(&path).unwrap();
    h.trim(2.0, 5.0).unwrap();
    let in_bin = h.folder().join("a.mp4");
    let (done, short) = (std::fs::read(&list).unwrap(), std::fs::read(&path).unwrap());
    let mut v: Vec<Full> = serde_json::from_slice(&done).unwrap();
    v[0].next = v[0].kept.take();
    let moving = serde_json::to_vec(&v).unwrap();
    let year = util::now_ms() + 365 * DAY;
    let hold = |p: &Path| std::fs::File::options().read(true).share_mode(1).open(p).unwrap();

    // Power cut between the two moves, and the full clip is open somewhere at the next start, long after.
    std::fs::remove_file(&path).unwrap();
    std::fs::write(&list, &moving).unwrap();
    let open = hold(&in_bin);
    h.restart();
    assert!(!h.bin.expire(&h.lib, year));
    let l = h.bin.list(&h.lib);
    assert_eq!((l.len(), l[0].expires_at), (1, None), "listed, with no time left to show");
    h.restart();
    drop(open);
    assert!(h.bin.expire(&h.lib, year), "back in its place as soon as it can be");
    assert!(std::fs::read(&path).unwrap() == full && h.bin.list(&h.lib).is_empty() && !h.folder().exists());

    // The same, but it's restored by hand first.
    std::fs::create_dir_all(h.folder()).unwrap();
    std::fs::rename(&path, &in_bin).unwrap();
    std::fs::write(&list, &moving).unwrap();
    let open = hold(&in_bin);
    h.restart();
    drop(open);
    assert_eq!(h.bin.restore(&h.lib, &[v[0].id.clone()]).0.len(), 1);
    assert!(std::fs::read(&path).unwrap() == full && h.bin.list(&h.lib).is_empty());

    // The drive is unplugged at the next start. Once it's back: undone, or finished.
    let away = h.root.join("away");
    for clip in [None, Some(&short)] {
        std::fs::create_dir_all(h.folder()).unwrap();
        std::fs::write(&in_bin, &full).unwrap();
        match clip {
            Some(b) => std::fs::write(&path, b).unwrap(),
            None => std::fs::remove_file(&path).unwrap(),
        }
        std::fs::write(&list, &moving).unwrap();
        std::fs::rename(&h.clips, &away).unwrap();
        h.restart();
        assert!(!h.bin.expire(&h.lib, year));
        std::fs::rename(&away, &h.clips).unwrap();
        assert!(h.bin.expire(&h.lib, util::now_ms()));
        if clip.is_none() {
            assert!(std::fs::read(&path).unwrap() == full && h.bin.list(&h.lib).is_empty());
        } else {
            let l = h.bin.list(&h.lib);
            assert_eq!((l.len(), l[0].expires_at), (1, Some(l[0].trimmed_at + DAY)));
            let e = h.clip().edits.unwrap();
            assert!(e.in_t == 0.0 && close(e.out_t, 3.0), "the trimmed clip's own edits: {e:?}");
        }
    }

    // The list is lost. With no trimmed version there, the full clip goes back to the library, and never over another
    // clip that has its name.
    let adopt = |h: &mut Home| {
        std::fs::remove_file(&list).unwrap();
        h.restart();
        assert!(h.bin.adopt(&h.lib, &h.tools, &h.dirs()));
        assert!(h.bin.list(&h.lib).is_empty() && !h.folder().exists());
    };
    std::fs::remove_file(&path).unwrap();
    adopt(&mut h);
    assert!(std::fs::read(&path).unwrap() == full);
    std::fs::create_dir_all(h.folder()).unwrap();
    std::fs::rename(&path, &in_bin).unwrap();
    let other = std::fs::read(h.record("a.mp4", &[])).unwrap();
    std::fs::write(&list, "[]").unwrap();
    adopt(&mut h);
    assert!(std::fs::read(&path).unwrap() == other);
    assert!(std::fs::read(h.clips.join("a (2).mp4")).unwrap() == full);
    h.done();
}

/// A full clip that isn't found isn't deleted, only taken off the list, and a trim too small for the library to show
/// leaves the clip as it is.
#[test]
fn nothing_goes_that_shouldnt() {
    let Some(h) = Home::new("keep") else { return };
    let path = h.record("a.mp4", &[META]);
    h.trim(2.0, 5.0).unwrap();
    let in_bin = h.folder().join("a.mp4");
    std::fs::rename(&in_bin, h.root.join("b.mp4")).unwrap();
    assert!(h.bin.expire(&h.lib, util::now_ms()) && h.bin.list(&h.lib).is_empty());
    std::fs::create_dir_all(h.folder()).unwrap();
    std::fs::rename(h.root.join("b.mp4"), &in_bin).unwrap();
    assert!(h.bin.adopt(&h.lib, &h.tools, &h.dirs()) && h.bin.list(&h.lib).len() == 1);
    assert_eq!(h.bin.restore(&h.lib, &[h.bin.list(&h.lib)[0].id.clone()]).0.len(), 1);
    std::fs::remove_file(&path).unwrap();

    // A still picture with no noise: 12 s of it is just big enough because of its sound.
    let still = h.clips.join("still.mp4");
    let made = h.tools.ffmpeg_cmd()
        .args(["-v", "error", "-y", "-f", "lavfi", "-i", "color=c=black:s=320x180:r=60:d=12", "-f", "lavfi", "-i", "anoisesrc=r=48000:d=12"])
        .args(["-c:v", "libx264", "-preset", "ultrafast", "-g", "60", "-c:a", "aac", "-b:a", "96k"]).arg(&still).output().unwrap();
    assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
    let bytes = std::fs::read(&still).unwrap();
    assert_eq!(h.trim(2.0, 3.0).unwrap_err(), "The selection is too short to keep as a clip");
    assert!(std::fs::read(&still).unwrap() == bytes && h.bin.list(&h.lib).is_empty() && !h.folder().exists());
    h.done();
}
