/* =====================================================================
   What's new: Backtrack's release notes, shipped inside the app (no network, works offline).
   One entry per release, newest first. Written for people (not commits) as part of making each release,
   and kept for every release so a catch-up across several versions, and browsing old ones, both work.

   release  { version, date: 'YYYY-MM-DD', title: a few words that sum it up, items: [item, …] }
   item     { kind:  'new' | 'improved' | 'fixed'
              text:  the change itself, one short sentence-case line
              more:  optional second line, said plainly
              keys:  optional key chips, e.g. ['Ctrl', 'K']
              go:    optional link into the app: a route ('#settings', '#settings-encoder') or the action 'find' (Find a setting)
              goLabel: optional button text for the link (default 'Show me')
              highlight: true when it's worth telling people about by itself. A release with no highlight is a quiet
                     one: the version number changes and its notes are there to read, but nothing asks for attention,
                     and its notes wait to be shown with the next release that has one. }
   ===================================================================== */
window.BT_NOTES = [
  { version: '0.7.3', date: '2027-01-02', title: 'Name your clips', items: [
    { kind: 'new', text: 'Rename your clips', more: 'Right-click a clip and choose Rename, or click its title in the editor. Search finds clips by name, and the videos you export are named after them.', highlight: true },
    { kind: 'improved', text: 'The play button on a clip plays it', more: 'Click it in the middle of a thumbnail and the clip opens already playing. Click anywhere else on the thumbnail to just open it.' },
  ] },
  { version: '0.7.2', date: '2027-01-02', title: 'Faster exports to try', items: [
    { kind: 'new', text: 'Try faster exports', more: 'Backtrack gets started while you’re still picking your selection, so there’s less left to do when you press Export. On our test PC, 30 seconds of video took 5 seconds instead of 9.5. It’s experimental, so it’s off until you turn it on.', go: '#settings-experimental', highlight: true },
    { kind: 'new', text: 'They use more of Discord’s size limit', more: 'Your videos get about 8% more data, so they look a little sharper. Sizes in Backtrack look about 5% smaller while it’s on, because it then counts megabytes the way Discord and Windows do.' },
  ] },
  { version: '0.7.1', date: '2026-12-31', title: 'Our own recorder works on NVIDIA', items: [
    { kind: 'fixed', text: 'Backtrack’s own screen recorder works on NVIDIA cards', more: 'Clips could show some frames at the wrong moment. It’s now been tested on an RTX 3080 and an RTX 2070 SUPER. It’s still experimental, and if you haven’t turned it on, your recordings are made exactly as before.', go: '#settings-experimental', highlight: true },
    { kind: 'fixed', text: 'Its clips are smoother', more: 'They could repeat frames when a game ran at 45 to 117 fps, or freeze for a moment when a game used the whole processor.' },
    { kind: 'improved', text: 'It leaves more of your graphics card to the game', more: 'On an RTX 3080, a demanding game at 300 fps lost about 5% of its frame rate while recording, instead of 11%.' },
    { kind: 'fixed', text: 'Tooltips no longer cover the switch you’re pointing at', more: 'On the replay buffer and microphone switches, the text ran over the switch.' },
  ] },
  { version: '0.7.0', date: '2026-12-29', title: 'A lighter screen recorder to try', items: [
    { kind: 'new', text: 'Try Backtrack’s own screen recorder', more: 'It records your screen instead of FFmpeg and is lighter on your PC while you play. It’s experimental, so it’s off until you turn it on. If it doesn’t work on your PC, FFmpeg takes over.', go: '#settings-experimental', highlight: true },
    { kind: 'new', text: 'It uses less than half the memory and about a quarter of the processor time', more: 'Recording 1080p at 60 fps on our AMD test PC took 130 MB of memory instead of 295 MB, and 3% of one processor core instead of 15%. It also leaves more of the graphics card to your game. It hasn’t been tested on NVIDIA or Intel cards yet.', highlight: true },
    { kind: 'new', text: 'Settings has an Experimental page', more: 'It’s for testing features we’re still working on, and everything on it is off. Leave it that way unless you know what you’re doing.' },
  ] },
  { version: '0.6.2', date: '2026-12-29', title: 'Resolution works on NVIDIA', items: [
    { kind: 'fixed', text: 'NVIDIA cards record at the resolution you pick', more: 'On a monitor bigger than 1080p, clips came out at the monitor’s full size whatever you chose. If your card ever can’t resize the video, Settings now says so.', go: '#settings-video', highlight: true },
  ] },
  { version: '0.6.1', date: '2026-12-29', title: 'Real game icons', items: [
    { kind: 'improved', text: 'Games show their own icon', more: 'Your library used a picture from one of your clips before. A game Backtrack can’t find an icon for gets one the next time you save a clip of it.', highlight: true },
    { kind: 'improved', text: 'Nothing covers your video while it plays', more: 'The label in the preview’s top left corner is gone. The selection’s times are under the video.' },
  ] },
  { version: '0.6.0', date: '2026-12-28', title: 'Trim clips to save space', items: [
    { kind: 'new', text: 'Trim a clip down to the part you want', more: 'Set In and Out in the editor, then click “Trim to”. Everything outside the selection is deleted, and what’s left looks exactly the same.', highlight: true },
    { kind: 'new', text: 'Get the full clip back for 24 hours', more: 'It waits in the Trim bin, in your library’s sidebar. Restore it from there, or delete it straight away to free the space sooner.', highlight: true },
    { kind: 'improved', text: 'Exports start at the size you used last', more: 'Export a clip at 50 MB and the next one starts at 50 MB too. You can still change it in Settings.', go: '#settings-exports', goLabel: 'Open export settings', highlight: true },
    { kind: 'improved', text: 'Your library opens the way you left it', more: 'By game or By date, whichever you used last.' },
    { kind: 'improved', text: 'Next clip follows By date', more: 'With By date on, the editor’s Previous and Next buttons go through your clips by date instead of staying in one game.' },
    { kind: 'improved', text: 'A tidier library', more: 'The By game / By date switch is gone from a single game’s page, where it did nothing.' },
    { kind: 'fixed', text: 'Deleting a clip can’t freeze the window any more', more: 'It could, very rarely, if the library was being refreshed at the same moment.' },
  ] },
  { version: '0.5.6', date: '2026-12-28', title: 'A bigger ultrawide preview', items: [
    { kind: 'improved', text: 'Ultrawide clips fill the editor’s preview', more: 'The black bars above and below them are gone, so the video is bigger. Clips in other shapes, like 4:3, lose their bars too.', highlight: true },
    { kind: 'new', text: 'Reset a crop with one click', more: 'Once you’ve moved or resized a crop, a reset button next to its label puts it back in the centre at full height.' },
  ] },
  { version: '0.5.5', date: '2026-12-25', title: 'Exports that fit', items: [
    { kind: 'fixed', text: 'Discord exports no longer come out over the size limit', more: 'A clip that starts quiet and then gets busy could come out too big to send, even when Backtrack said it fits. It now measures the part you picked, and makes the file smaller if it has to.', highlight: true },
    { kind: 'fixed', text: 'Exports without a re-encode start where you trimmed', more: 'They could start up to two seconds early, with no sound until your In point. Trimmed copies start in the right place too.', highlight: true },
    { kind: 'improved', text: 'Quiet parts of a clip keep their original quality more often', more: 'If the part you picked already fits, it’s copied exactly instead of being re-encoded.' },
  ] },
  { version: '0.5.4', date: '2026-12-10', title: 'Lighter on memory', items: [
    { kind: 'fixed', text: 'Recording no longer fills your memory after a still screen', more: 'After a few idle minutes (a menu, a loading screen, a break), the recorder could take many gigabytes of RAM once the picture moved again. Now its memory stays flat. Just in case, it’s also capped at 3 GB, where the replay buffer restarts.', highlight: true },
    { kind: 'improved', text: 'The replay buffer takes about half the memory', more: 'A 60-second buffer at 15 Mbps now uses about 120 MB instead of 250 MB.' },
    { kind: 'improved', text: 'A simpler title bar and sidebar', more: 'The replay buffer pill and the Save now button are gone. Save a clip with your hotkey, or with Save clip in the tray menu.', highlight: true },
    { kind: 'improved', text: 'Storage is in Settings now', more: 'See how much space your clips take, and which games take the most, in Settings → Folders.', go: '#settings-storage' },
  ] },
  { version: '0.5.3', date: '2026-12-03', title: '20 MB for Discord', items: [
    { kind: 'improved', text: 'Discord exports can be 20 MB now', more: 'Discord doubled its free upload limit, so clips you share without Nitro can be longer or sharper. Your default size moves from 10 MB to 20 MB.', go: '#settings-exports', goLabel: 'Open export settings', highlight: true },
  ] },
  { version: '0.5.2', date: '2026-12-03', title: 'A Support button', items: [
    { kind: 'new', text: 'A Support button in the title bar', more: 'If you’d like to help keep Backtrack free. It opens the support page in your browser.' },
  ] },
  { version: '0.5.1', date: '2026-12-02', title: 'A sharper icon', items: [
    { kind: 'improved', text: 'The icon’s corners are cut like the website’s buttons', more: 'If Backtrack is pinned to your taskbar, Windows may show the old icon there until you restart your PC.' },
    { kind: 'improved', text: 'The Backtrack name in the title bar is as tall as the logo' },
  ] },
  { version: '0.5.0', date: '2026-12-02', title: 'A new look', items: [
    { kind: 'improved', text: 'A new look', more: 'Backtrack is orange now, with a new icon, to match its website. Everything is still where it was.', highlight: true },
    { kind: 'improved', text: 'The mic track is lavender', more: 'So it can’t be mistaken for the orange game track, or for the blue voice track.' },
  ] },
  { version: '0.4.10', date: '2026-11-30', title: 'Keeps recording when a monitor switches off', items: [
    { kind: 'fixed', text: 'Switching a monitor off no longer leaves clips with no picture', more: 'The replay buffer used to carry on with sound alone, so a clip saved afterwards could be hours long with nothing to see. Now recording starts again by itself, and goes back to that monitor when you switch it on.', highlight: true },
    { kind: 'improved', text: 'A clip is never much longer than your replay buffer', more: 'Even if recording goes wrong, a saved clip stays about the length you set.' },
  ] },
  { version: '0.4.9', date: '2026-11-27', title: 'Ultrawide crops and safer saves', items: [
    { kind: 'new', text: 'Crop ultrawide clips to 16:9', more: 'In the editor’s Canvas, drag the crop onto your game and resize it to fit, so the export shows just the game. Backtrack remembers it for each clip.', highlight: true },
    { kind: 'fixed', text: 'Saving a clip no longer fails with “being used by another process”', more: 'Clips that didn’t finish saving because of it are recovered when Backtrack starts.', highlight: true },
    { kind: 'improved', text: 'Thumbnails show how a clip will export', more: 'Cropped clips show just the cropped part, and ultrawide ones show the whole frame with black bars.' },
    { kind: 'improved', text: 'Clips are named after your game even when another window is in front', more: 'As long as the game is still open. Once it’s closed, clips are desktop captures.' },
  ] },
  { version: '0.4.8', date: '2026-11-25', title: 'Thumbnails follow your trim', items: [
    { kind: 'improved', text: 'A trimmed clip’s thumbnail shows where it starts', more: 'Move the In point and the thumbnail becomes the first frame of your trim, the one your export starts on. Clips you’ve already trimmed get theirs too.', highlight: true },
  ] },
  { version: '0.4.7', date: '2026-11-24', title: 'Updates tell you what’s new', items: [
    { kind: 'new', text: 'See what’s new after an update', more: 'The version in the title bar says when Backtrack has updated. Click it for what changed.', highlight: true },
    { kind: 'improved', text: 'Updates wait until you’re out of your game', more: 'Backtrack won’t restart to install one while a game is in front, so the replay buffer never empties mid-match.', highlight: true },
    { kind: 'improved', text: 'The “updated” pop-up only shows on your desktop', more: 'Never over a game, and with its own icon so it can’t pass for “Clip saved”.' },
  ] },
  { version: '0.4.6', date: '2026-11-24', title: 'A tidier Settings', items: [
    { kind: 'new', text: 'Find a setting', keys: ['Ctrl', 'K'], more: 'Type what you want, like “make clips smaller”, and jump straight to it.', go: 'find', goLabel: 'Try it', highlight: true },
    { kind: 'improved', text: 'A new layout for Settings', more: 'Six short pages with a sidebar, instead of one long scroll.', go: '#settings', goLabel: 'Open Settings', highlight: true },
    { kind: 'new', text: 'Problems show in the Settings sidebar', more: 'A recorder error, a hotkey clash, missing FFmpeg or a missing folder gets a badge.', go: '#settings', goLabel: 'Open Settings' },
    { kind: 'improved', text: 'Pick the encoder from one dropdown', go: '#settings-encoder' },
    { kind: 'improved', text: 'The replay buffer menu works with the keyboard' },
  ] },
  { version: '0.4.5', date: '2026-11-24', title: 'Recovers from driver crashes', items: [
    { kind: 'improved', text: 'Recovers from graphics driver crashes', more: 'If your driver crashes or resets, the replay buffer restarts by itself and a pop-up tells you.', highlight: true },
    { kind: 'new', text: 'Restart Backtrack', more: 'From the tray menu, or from the replay buffer menu when something goes wrong.' },
  ] },
  { version: '0.4.4', date: '2026-11-22', title: 'Version in the title bar', items: [
    { kind: 'new', text: 'The version number shows in the title bar' },
  ] },
  { version: '0.4.3', date: '2026-11-22', title: 'No more stutter in long sessions', items: [
    { kind: 'fixed', text: 'Clips no longer stutter after about an hour of recording', more: 'Sound and picture slowly drifted apart.', highlight: true },
  ] },
  { version: '0.4.2', date: '2026-11-22', title: 'Lighter in the background', items: [
    { kind: 'improved', text: 'Backtrack does less work in the tray and while you play' },
  ] },
  { version: '0.4.1', date: '2026-11-22', title: 'Smoother clips', items: [
    { kind: 'improved', text: 'Smoother clips from busy games and games with uncapped frame rates', highlight: true },
    { kind: 'improved', text: 'The window stops drawing when it’s hidden', more: 'Less work for your graphics card.' },
  ] },
  { version: '0.4.0', date: '2026-11-22', title: 'Updates itself', items: [
    { kind: 'new', text: 'Backtrack updates itself', more: 'It installs a new version when it starts. You can turn this off.', go: '#settings-updates', highlight: true },
    { kind: 'new', text: 'Drag an export straight into Discord', more: 'From the screen you see when an export is done.', highlight: true },
    { kind: 'improved', text: 'Small improvements to the editor' },
  ] },
];
