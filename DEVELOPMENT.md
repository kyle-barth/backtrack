# Developing Backtrack

Backtrack is a [Tauri v2](https://tauri.app) app: a Rust backend and a plain HTML/CSS/JS frontend. There's no bundler and no npm. It's built with plain `cargo`, not the Tauri CLI.

## How it works

- **Library, editor and exporter:**
  - It scans clip folders, probes them with ffprobe and caches the results.
  - It reads the metadata SteelSeries GG writes: game names, trim points, thumbnails and the separate Game / Chat / Mic audio tracks.
  - Exports are two-pass x264, sized to fit a file-size limit.
  - **Faster exports** (experimental, off by default: Settings → Experimental): the first pass is made in the background while you're still in the editor, the graphics card reads the clip, and x264 works a little less hard (`fast` instead of `medium`). Aiming closer to Discord's limit, counted in MiB, makes up for what that costs in quality. It's `Way::Faster` in `export.rs`; with it off, FFmpeg gets exactly the commands it always did.
- **Replay buffer:**
  - FFmpeg captures the screen and encodes it on the GPU: AMD AMF, or NVIDIA NVENC through Desktop Duplication, or x264 on the CPU as a fallback.
  - To record NVENC below the monitor's own size, FFmpeg's `scale_d3d11` resizes on the GPU. It's broken in FFmpeg 8.1 to 9.0 at least (Direct3D refuses its textures), so `recorder.rs` tries it with one frame first, and if it fails NVENC gets its frames as AMD does: through Windows Graphics Capture, resized by Windows.
  - The stream is kept in RAM as MPEG-TS chunks that start on a keyframe.
  - Saving a clip copies the last N seconds into an MP4 without re-encoding.
- **Backtrack's own screen recorder** (experimental, off by default: Settings → Experimental). It takes FFmpeg's place for recording the screen, and only for that; see [Our own screen recorder](#our-own-screen-recorder).
- **Audio:**
  - WASAPI per-process loopback gives three tracks: Game (every app except the chat app), Voice chat (Discord) and Mic.
  - The tracks reach FFmpeg through named pipes, paced on a wall clock.
- **Everything stays local.** Nothing is uploaded, and the only network request is opening Discord when you ask it to.

## Layout

| Path | What |
|---|---|
| `ui/` | The frontend. It talks to Rust only through `ui/bridge.js`. Opened in a plain browser, it runs on a mock backend (`ui/mock.js`); see [ui/README.md](ui/README.md). |
| `API.md` | The contract between the UI and Rust: commands, events and types |
| `src-tauri/src/main.rs` | Tauri setup, commands, folder watcher, thumbnail worker |
| `src-tauri/src/library.rs` | Folder scan, cached ffprobe, GG metadata, names / favourites / edits / export history |
| `src-tauri/src/icons.rs` | Game icons: from Windows' list of installed programs, Steam's files, or the game's program when a clip is saved |
| `src-tauri/src/export.rs` | Discord size maths, exact copies (cut on a keyframe, marked to open on the In point), two-pass x264, audio mixing, progress, cancel, lossless trim |
| `src-tauri/src/ahead.rs` | Faster exports (experimental): an export's first pass, made at the lowest priority once the selection has settled, and when it has to stop |
| `src-tauri/src/trim_bin.rs` | Trimming a clip in place, and the Trim bin that keeps full versions for 24 hours |
| `src-tauri/src/media.rs` | Waveforms, per-track preview audio, keyframe index (with sizes), generated thumbnails |
| `src-tauri/src/sys.rs` | Copying a file to the clipboard, Explorer, Discord, Recycle Bin |
| `src-tauri/src/recorder.rs` | Replay buffer: the FFmpeg capture/encode pipeline, the in-RAM ring of keyframe chunks, saving clips |
| `src-tauri/src/capture/` | Backtrack's own screen recorder: Windows Graphics Capture, the GPU encoders (AMF, NVENC, Media Foundation), AAC and MPEG-TS |
| `src-tauri/src/audio.rs` | WASAPI capture for Game / Voice chat / Mic, streamed to FFmpeg over named pipes |
| `src-tauri/src/rec_app.rs` | Recorder commands, global hotkeys, tray, the corner pop-up, the status pump |
| `src-tauri/src/winutil.rs` | Foreground-game detection, local time, the chime, start with Windows |
| `ui/toast.html` | The corner pop-up shown in-game when a clip is saved |
| `tools/cdp.ps1` | Drives a running build through WebView2's DevTools protocol, for testing |
| `tools/stage-ffmpeg.ps1` | Puts the pinned, checksum-verified FFmpeg build that the installer ships into `src-tauri/ffmpeg/` |
| `src-tauri/tauri.installer.conf.json` | Installer-only Tauri settings (NSIS, per-user, bundled FFmpeg), merged in by `--config` |
| `src-tauri/installer-hooks.nsh` | Installer hooks: stop the app and its FFmpeg before files are replaced; clean up on uninstall |

## Our own screen recorder

`src-tauri/src/capture/` does what `recorder.rs` otherwise has FFmpeg do, and writes the same kind of stream, so the ring buffer, saving and restarting are the same for both. It's a process of its own, like FFmpeg: `backtrack.exe --record-screen …`. A graphics driver that crashes takes the recording with it, not the app.

- **Picking frames** (`screen.rs`, `pace.rs`): Windows Graphics Capture hands over frames as the screen changes, and each 1/60 s of the clip gets the one nearest to it. A still screen repeats the last one. Most games' frames come twice: when the screen first shows them, and again when the game has made the next one. So the graphics card compares a frame that's left over with the clip's last picture, and it goes first if it shows anything new. Windows copies every frame it hands over, and a game that needs the whole graphics card pays for that. So while a game has frames to spare (new ones: the graphics card compares each with the one before), Windows gets room for just one at the start of each slot (`Gate`).
- **Colours and size** (`convert.rs`): shaders resize the frame and turn it into NV12, BT.709. The frames never leave the graphics card.
- **Encoding** (`encode/`): each graphics card is tried in turn, the one the monitor is plugged into first.

  | Card | First | If that fails |
  |---|---|---|
  | AMD | AMF (`amf.rs`) | Media Foundation |
  | NVIDIA | NVENC (`nvenc.rs`) | Media Foundation |
  | Intel | Media Foundation (`mf.rs`), which is Quick Sync | |

  AMF and NVENC come with the graphics driver and are called directly, through the few declarations of theirs that are needed. There's nothing to install or to ship.
- **When the card can't keep up:** the clip misses a frame here and there and stays on time (`slow_encoder` tests it).
- **When it doesn't work:** if it never got going, or two restarts in a row didn't help (five after a graphics driver crash), FFmpeg records until Backtrack restarts or the setting is turned off and on. Settings → Experimental says why, and so does the log. The CPU encoder (x264) is always FFmpeg's.

What the recorder's process uses, next to FFmpeg's, on an RX 7900 XTX with a small window changing 144 times a second (no game running, two or three runs each):

| | Own, 1080p60 | FFmpeg, 1080p60 | Own, 1440p60 | FFmpeg, 1440p60 |
|---|---|---|---|---|
| Processor, of one core | 3–4% | 14–18% | 2–4% | 17–20% |
| Memory, at most | 130 MB | 295 MB | 160 MB | 445 MB |
| Graphics card, 3D | 0.5% | 3.7% | 0.6% | 5.3% |
| Graphics card, video encoder | 36% | 36% | 60% | 60% |

So far it has been tested on AMD (an RX 7900 XTX, and a Ryzen's built-in graphics) and on NVIDIA (an RTX 3080 and an RTX 2070 SUPER), not yet on an Intel card.

## Requirements

- Windows 11, 64-bit.
- Rust (stable, MSVC toolchain) and the Visual Studio Build Tools.
- FFmpeg, for running from source: `winget install Gyan.FFmpeg.Essentials`, or `ffmpeg.exe` and `ffprobe.exe` in an `ffmpeg` folder next to `backtrack.exe`. Backtrack looks there first, then on PATH and in the winget install folder. The installer ships its own copy.
- WebView2, which comes with Windows 11.

## Build and run

```powershell
cd src-tauri
cargo run              # debug build, with a console that shows logs
cargo build --release  # optimised exe → src-tauri/target/release/backtrack.exe
```

If linking fails with `LNK1104: cannot open file`, the checkout folder is too deep for Windows' 260-character path limit. Build into a shorter folder instead:

```powershell
$env:CARGO_TARGET_DIR = 'C:\bt-target'
```

## Building the installer

The installer is an NSIS setup made by the Tauri CLI. It installs for the current user, without admin rights, into `%LOCALAPPDATA%\Backtrack`, and puts FFmpeg in an `ffmpeg` folder next to `backtrack.exe`. The app looks there first.

```powershell
cargo install tauri-cli --version 2.12.6 --locked   # once
.\tools\stage-ffmpeg.ps1                              # or: -From <an extracted FFmpeg 9.0.2 essentials build>
cd src-tauri
cargo tauri build --config tauri.installer.conf.json
# → target\release\bundle\nsis\Backtrack_<version>_x64-setup.exe
```

The plain `cargo build` doesn't need FFmpeg staged: the bundle settings only apply when they're merged in with `--config`.

## Tests

```powershell
cargo test                             # unit tests: export ladder, audio mix graph, date and keyframe parsing, performance guards
cargo test -- --ignored --nocapture    # end to end on the clips in your own library: scan, waveform, two 20 MB exports
cargo test colour -- --ignored --nocapture   # recorded colours match the screen (covers a monitor for ~20 s)
cargo test frame_rate -- --ignored --nocapture --test-threads=1   # recordings don't drop frames (covers a monitor for ~4 min)
cargo test probe -- --ignored          # the graphics-driver-reset probe (gpu.rs) works on this GPU
cargo test d3d11_scaler -- --ignored --nocapture   # which way NVENC resizes with this ffmpeg (any GPU)
cargo test every_encoder -- --ignored --nocapture  # our own recorder's encoders on each graphics card here (draws nothing on screen)
cargo test own_recorder -- --ignored --nocapture --test-threads=1   # our own recorder: saves a clip, survives a crash, makes way for ffmpeg
cargo test slow_encoder -- --ignored --nocapture   # our own recorder stays on time when the encoder can't keep up (45 s)
```

Some unit tests guard against costs that once came back unnoticed. They need no GPU, screen or running app:
- `ui_test.rs` reads the pages' CSS. No animation repeats forever, except on the short-lived states listed with a reason in `FOREVER_OK` (loading spinners and the like), because while any CSS animation runs, WebView2 draws the page at the monitor's refresh rate. The recording dot is static: any pulse, even a stepped one or a 10 Hz timer, kept the page drawing. The corner pop-up animates for at most 0.5 s at a time.
- Helper ffmpeg and ffprobe processes start below normal priority, and only the recorder starts at normal priority (`ffmpeg.rs`; the test starts cmd.exe with each builder's flags). Thumbnails decode, scale and encode on one thread each (`media.rs`).
- Windows Graphics Capture asks for frames at 4× the clip's rate; `select` drops the extra frames before `hwdownload`, and `fps` fills a still screen's gaps only after it, with copies that share one frame. Made before `hwdownload`, each copy was its own 8 MB in memory: 12 GB after a couple of idle minutes (`recorder.rs`, `a_still_screen_doesnt_fill_memory`).
- The recorder's ffmpeg runs in a Job Object capped at 3 GB (it needs ~330 MB): past that it stops and the replay buffer restarts, instead of taking the PC's memory. Its peak is logged whenever it stops. Ring chunks keep only the memory they use (`recorder.rs`).
- The tray is updated only when its tooltip or check mark changes (`rec_app.rs`). index.json is rewritten only when the index changed, and a new thumbnail updates just its own clip (`library.rs`). Two-pass logs are deleted when an export ends, and stale ones at startup (`export.rs`).

The colour and frame-rate tests draw on a monitor, so close Backtrack first (a second capture of the same monitor skews the frame-rate results) and run them one at a time. `BACKTRACK_TEST_MONITOR` picks the monitor (default 0).

The colour test fills a monitor with colour swatches through a game-like swap chain (RGBA, then BGRA), records it with the recorder's own pipeline, saves it the way a clip is saved, and checks each swatch's colour and warmth (red minus blue). Set `BACKTRACK_TEST_CAPTURE=vsrc_amf` to try AMD's old capture, which fails it.

The frame-rate tests cover a monitor with a frame counter that changes on every frame the window presents: with vsync at fractions of the refresh rate, without vsync at 144, 100, 75, 65 and 58 fps, and (`frame_rate_under_gpu_load`) as fast as it can while keeping the GPU busy like a demanding game (`BACKTRACK_TEST_LOAD=<copies a frame>`, default 12). Each recording is decoded and its repeated frames (visible hitches) are compared with the ones it couldn't avoid: 60 fps slots in which the window presented nothing new. v0.4.0's pipeline is recorded alongside for comparison: it let Windows hand over frames only at the clip's rate, held back any that came a little early, and repeated up to a third of frames from games with vsync off. `frame_rate_zero_shows_the_last_frame` has the window stop, as a game does that starts to load, and checks that the clip ends on its last frame.

After a graphics driver crash the recorder gets itself going again: `gpu.rs` notices the reset (a small Direct3D device of Backtrack's own reports itself lost) and stops the recorder's ffmpeg, which may otherwise hang, still "recording". Backtrack's own recorder usually notices first and stops by itself (`own_recorder_comes_back_after_a_driver_crash` tests both ways). `recorder.rs` then restarts it with longer and longer waits (about four minutes in all) before it gives up and the app offers Restart Backtrack. To try it, with no game open, run `dxcap -forcetdr` in an administrator PowerShell (DXCap comes with Windows' optional Graphics Tools). The screen goes black for a moment, and the corner pop-up says "Graphics driver reset", then "Replay buffer back on". The page's restarting and failed states can be seen without a GPU: `index.html?mock=driverreset` and `?mock=driverfail`.

`trim_bin/tests.rs` trims, restores and expires generated clips in a temp folder with the real ffmpeg, and starts again after a power cut at each step. Whatever happens, the full version has to survive until its 24 hours are up or it's deleted by hand.

`every_encoder` sends numbered, coloured pictures through every encoder of every graphics card, and checks that they come out in order, once each and in the right colours. Every other picture goes in as the frame that came before, which tests that comparison too, and each is counted twice, as Windows hands them over. It fails if no card could be tried. It's the quickest way to find out whether our own recorder works on a card. `BACKTRACK_TEST_GPU=<n>` picks one card. `own_recorder` records the screen (nothing is shown, and the clip is deleted) through the whole replay buffer. The colour and frame-rate tests cover both recorders.

To run a debug build on its own data instead of your library, set `BACKTRACK_HOME` to an empty folder: settings, the store, the caches and the log all go there. Release builds ignore it.

To drive a running app from a script, start it with `$env:WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS = '--remote-debugging-port=9222'`. Then use `tools/cdp.ps1 -Eval "<js>"` or `-Shot out.png`.

## Releasing

There are two ways to make a release. Either way, the **Release** workflow tests and builds on GitHub, then publishes these on the Releases page:
- `backtrack-vX.Y.Z-windows-x64-setup.exe`, the installer, with FFmpeg included;
- `backtrack-vX.Y.Z-windows-x64.zip`, a portable copy without FFmpeg;
- `SHA256SUMS.txt`, the checksums for both.

- **Push a tag:**
  ```powershell
  git tag v0.2.0
  git push origin v0.2.0
  ```
  The workflow sets the version from the tag before it builds.
- **From GitHub:** go to **Actions → Release → Run workflow** and enter a version such as `0.2.0`. The workflow updates the version in `Cargo.toml` and `tauri.conf.json`, commits, tags and publishes.

A version with a suffix, such as `0.2.0-beta.1`, is published as a pre-release.

## Where data lives

- Settings, clip names, favourites, edits, export history and the log: `%APPDATA%\Backtrack\`
- Cache (probe index, generated thumbnails, game icons, preview audio): `%LOCALAPPDATA%\Backtrack\`
- Recordings: `Videos\Backtrack\Clips`
- Full versions of trimmed clips: a `Backtrack Trim bin` folder next to the clip, there only while it has something in it. Its list is `trim-bin.json` in `%APPDATA%\Backtrack\`
- Exports: `Videos\Backtrack\Exports` (changeable in Settings)
