//! Game icons for the library, from what's already on this PC: Windows' list of installed programs, Steam's own files, and
//! the game's program itself when a clip of it is saved. Nothing is downloaded. Icons that were found are kept in the
//! cache folder, so a game keeps its icon after it's uninstalled.

use crate::util;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use windows_sys::core::PCWSTR;
use windows_sys::Win32::Foundation::{FreeLibrary, ERROR_SUCCESS, HMODULE};
use windows_sys::Win32::System::LibraryLoader::{
    EnumResourceNamesW, FindResourceW, LoadLibraryExW, LoadResource, LockResource, SizeofResource, LOAD_LIBRARY_AS_DATAFILE, LOAD_LIBRARY_AS_IMAGE_RESOURCE,
};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ,
};

/// Icons are shown at up to 36 px; this leaves room for scaled displays.
const WANTED: u32 = 64;
const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;

#[derive(Default)]
struct Known {
    /// Game id → its icon's file.
    files: HashMap<String, PathBuf>,
    /// Games without one, so they're looked for once per run.
    missing: HashSet<String>,
}

pub struct GameIcons {
    dir: PathBuf,
    known: Mutex<Known>,
}

impl GameIcons {
    pub fn load(cache: &Path) -> GameIcons {
        let dir = cache.join("icons");
        let _ = std::fs::create_dir_all(&dir);
        let files = std::fs::read_dir(&dir).into_iter().flatten().flatten().map(|e| e.path())
            .filter(|p| p.extension().map_or(false, |e| e == "ico" || e == "jpg"))
            .filter_map(|p| Some((p.file_stem()?.to_string_lossy().into_owned(), p)))
            .collect();
        GameIcons { dir, known: Mutex::new(Known { files, missing: HashSet::new() }) }
    }

    /// The icon files of these games (id, name), for the ones that have one.
    pub fn find(&self, games: &HashMap<String, String>) -> HashMap<String, String> {
        let mut known = self.known.lock().unwrap();
        let new: Vec<_> = games.iter().filter(|(id, _)| has_icon(id) && !known.files.contains_key(*id) && !known.missing.contains(*id)).collect();
        if !new.is_empty() {
            let installed = Installed::read();
            for (id, name) in new {
                match installed.icon(name).and_then(|i| self.keep(id, i)) {
                    Some(file) => known.files.insert(id.clone(), file).is_some(),
                    None => known.missing.insert(id.clone()),
                };
            }
        }
        games.keys().filter_map(|id| Some((id.clone(), known.files.get(id)?.to_string_lossy().into_owned()))).collect()
    }

    /// A clip of `game` was just saved, and `exe` is its program: take the icon from that if there's none from elsewhere, or
    /// only a small one (many of Steam's are 32 px).
    pub fn learn(&self, game: &str, exe: &str) {
        let id = util::slugify(game);
        // Java's icon isn't Minecraft's.
        let java = Path::new(exe).file_stem().map_or(false, |s| s.eq_ignore_ascii_case("javaw") || s.eq_ignore_ascii_case("java"));
        if java || !has_icon(&id) {
            return;
        }
        let old = self.find(&HashMap::from([(id.clone(), game.to_string())])).remove(&id).map(PathBuf::from);
        let width = old.as_deref().map_or(0, kept_width);
        if width >= WANTED {
            return;
        }
        if let Some(file) = program_icon(exe, 0).filter(|i| ico_width(&i.data) > width).and_then(|i| self.keep(&id, i)) {
            if let Some(old) = old.filter(|o| *o != file) {
                let _ = std::fs::remove_file(old);
            }
            let mut known = self.known.lock().unwrap();
            known.missing.remove(&id);
            known.files.insert(id, file);
        }
    }

    fn keep(&self, id: &str, icon: Icon) -> Option<PathBuf> {
        let file = self.dir.join(format!("{id}.{}", icon.ext));
        let tmp = file.with_extension("tmp");
        std::fs::write(&tmp, icon.data).and_then(|_| std::fs::rename(&tmp, &file)).map(|_| file)
            .map_err(|e| util::log("warn", &format!("keeping the icon of {id}: {e}"))).ok()
    }
}

/// How wide a kept icon is. The .jpg ones are Steam's, which are all 32 px.
fn kept_width(file: &Path) -> u32 {
    if file.extension().map_or(false, |e| e == "jpg") { 32 } else { std::fs::read(file).map_or(0, |d| ico_width(&d)) }
}

/// The width of an .ico with one picture (0 means 256).
fn ico_width(d: &[u8]) -> u32 {
    d.get(6).map_or(0, |w| if *w == 0 { 256 } else { *w as u32 })
}

/// "other" is every name without a letter or digit a-z, 0-9: more than one game.
fn has_icon(id: &str) -> bool {
    !matches!(id, "desktop-capture" | "other")
}

struct Icon {
    data: Vec<u8>,
    ext: &'static str,
}

/// What's installed, by name (as a game id).
struct Installed {
    /// From Windows' list: where each program's icon is.
    programs: HashMap<String, String>,
    /// Steam's games, and where Steam keeps their icons.
    steam: HashMap<String, PathBuf>,
}

impl Installed {
    fn read() -> Installed {
        const LIST: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall";
        const LIST_32: &str = r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall";
        let mut programs = HashMap::new();
        for (root, list) in [(HKEY_LOCAL_MACHINE, LIST), (HKEY_LOCAL_MACHINE, LIST_32), (HKEY_CURRENT_USER, LIST)] {
            for key in reg_keys(root, list) {
                let key = format!(r"{list}\{key}");
                if let (Some(name), Some(icon)) = (reg_text(root, &key, "DisplayName"), reg_text(root, &key, "DisplayIcon")) {
                    programs.entry(util::slugify(&name)).or_insert(icon);
                }
            }
        }
        let mut steam = HashMap::new();
        if let Some(root) = reg_text(HKEY_CURRENT_USER, r"Software\Valve\Steam", "SteamPath").map(PathBuf::from) {
            let folders = std::fs::read_to_string(root.join("steamapps").join("libraryfolders.vdf")).unwrap_or_default();
            let mut libraries: Vec<PathBuf> = vdf_values(&folders, "path").map(PathBuf::from).collect();
            libraries.push(root.clone());
            for l in libraries {
                for e in std::fs::read_dir(l.join("steamapps")).into_iter().flatten().flatten() {
                    let file = e.file_name().to_string_lossy().into_owned();
                    let Some(id) = file.strip_prefix("appmanifest_").and_then(|f| f.strip_suffix(".acf")) else { continue };
                    let text = std::fs::read_to_string(e.path()).unwrap_or_default();
                    let name = vdf_values(&text, "name").next();
                    if let Some(name) = name {
                        steam.entry(util::slugify(&name)).or_insert(root.join("appcache").join("librarycache").join(id));
                    }
                }
            }
        }
        Installed { programs, steam }
    }

    fn icon(&self, game: &str) -> Option<Icon> {
        let id = util::slugify(game);
        // Windows' list first: its icons are larger. Its names are from when the game was installed, so a game that was
        // renamed since (Counter-Strike 2) is only in Steam's, with its new icon.
        self.programs.get(&id).and_then(|i| listed_icon(i)).or_else(|| steam_icon(self.steam.get(&id)?))
    }
}

/// Steam names a game's icon after its SHA-1, next to the larger artwork (older versions: `<id>_icon.jpg`).
fn steam_icon(folder: &Path) -> Option<Icon> {
    let hash = |p: &Path| p.extension().map_or(false, |e| e == "jpg") && p.file_stem().map_or(false, |s| s.len() == 40 && s.to_string_lossy().bytes().all(|b| b.is_ascii_hexdigit()));
    let file = std::fs::read_dir(folder).into_iter().flatten().flatten().map(|e| e.path()).find(|p| hash(p))
        .unwrap_or_else(|| PathBuf::from(format!("{}_icon.jpg", folder.display())));
    std::fs::read(file).ok().filter(|d| d.starts_with(&[0xff, 0xd8])).map(|data| Icon { data, ext: "jpg" })
}

/// A DisplayIcon from Windows' list: `C:\a.ico`, `C:\a.exe`, `"C:\a.exe",0` or `C:\a.dll,-101`.
fn listed_icon(entry: &str) -> Option<Icon> {
    let (path, index) = icon_place(entry)?;
    if path.to_lowercase().ends_with(".ico") {
        let data = std::fs::read(path).ok()?;
        return best_of_ico(&data).map(|data| Icon { data, ext: "ico" });
    }
    program_icon(&path, index)
}

fn icon_place(entry: &str) -> Option<(String, i32)> {
    let entry = entry.trim();
    let (path, index) = match entry.rsplit_once(',') {
        Some((p, i)) if i.trim().parse::<i32>().is_ok() => (p, i.trim().parse().unwrap()),
        _ => (entry, 0),
    };
    let path = path.trim().trim_matches('"').to_string();
    // Only files on this PC
    (path.as_bytes().get(1) == Some(&b':')).then_some((path, index))
}

/// The picture to use from (width, bits per pixel): the smallest that's large enough, else the largest.
fn best(sizes: impl Iterator<Item = (u32, u16)>) -> Option<usize> {
    let rank = |(w, bits): (u32, u16)| (w >= WANTED, if w >= WANTED { -(w as i64) } else { w as i64 }, bits);
    sizes.enumerate().max_by_key(|(_, s)| rank(*s)).map(|(i, _)| i)
}

fn u16_at(d: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(d.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(d: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(d.get(at..at + 4)?.try_into().ok()?))
}

/// The entries of an icon's directory, which are `step` bytes apart: (width, bits per pixel), and where each is.
fn entries(dir: &[u8], step: usize) -> Vec<((u32, u16), usize)> {
    let n = if u16_at(dir, 2) == Some(1) { u16_at(dir, 4).unwrap_or(0) as usize } else { 0 };
    (0..n).map(|i| 6 + i * step).filter(|at| dir.len() >= at + step)
        .map(|at| ((if dir[at] == 0 { 256 } else { dir[at] as u32 }, u16_at(dir, at + 6).unwrap_or(0)), at)).collect()
}

/// An .ico file with one picture in it. `entry` is its directory entry's first 8 bytes.
fn ico(entry: &[u8], picture: &[u8]) -> Vec<u8> {
    let mut out = vec![0, 0, 1, 0, 1, 0];
    out.extend(&entry[..8]);
    out.extend((picture.len() as u32).to_le_bytes());
    out.extend(22u32.to_le_bytes());
    out.extend(picture);
    out
}

fn best_of_ico(d: &[u8]) -> Option<Vec<u8>> {
    let all = entries(d, 16);
    let at = all[best(all.iter().map(|e| e.0))?].1;
    let (len, from) = (u32_at(d, at + 8)? as usize, u32_at(d, at + 12)? as usize);
    Some(ico(&d[at..], d.get(from..from.checked_add(len)?)?))
}

/// The icon Explorer shows for a program (`index` 0), or another one in it. Its code is never run.
fn program_icon(path: &str, index: i32) -> Option<Icon> {
    let w = wide(path);
    let module = unsafe { LoadLibraryExW(w.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_AS_DATAFILE | LOAD_LIBRARY_AS_IMAGE_RESOURCE) };
    if module.is_null() {
        return None;
    }
    let data = (|| {
        let group = if index < 0 { Name::Id(index.unsigned_abs() as u16) } else { icon_groups(module).into_iter().nth(index as usize)? };
        let dir = resource(module, &group, RT_GROUP_ICON)?;
        // As in an .ico, but each entry ends with the picture's resource id instead of its place.
        let all = entries(dir, 14);
        let at = all[best(all.iter().map(|e| e.0))?].1;
        Some(ico(&dir[at..], resource(module, &Name::Id(u16_at(dir, at + 12)?), RT_ICON)?))
    })();
    unsafe { FreeLibrary(module) };
    data.map(|data| Icon { data, ext: "ico" })
}

enum Name {
    Id(u16),
    Text(Vec<u16>),
}

fn icon_groups(module: HMODULE) -> Vec<Name> {
    unsafe extern "system" fn add(_: HMODULE, _: PCWSTR, name: PCWSTR, list: isize) -> i32 {
        let list = &mut *(list as *mut Vec<Name>);
        list.push(if (name as usize) < 0x10000 {
            Name::Id(name as usize as u16)
        } else {
            let len = (0..).take_while(|i| *name.add(*i) != 0).count();
            Name::Text(std::slice::from_raw_parts(name, len + 1).to_vec())
        });
        1
    }
    let mut list: Vec<Name> = Vec::new();
    unsafe { EnumResourceNamesW(module, RT_GROUP_ICON as usize as PCWSTR, Some(add), &mut list as *mut _ as isize) };
    list
}

/// A resource's bytes. They're gone once the module is freed.
fn resource<'a>(module: HMODULE, name: &Name, kind: u16) -> Option<&'a [u8]> {
    let name = match name {
        Name::Id(id) => *id as usize as PCWSTR,
        Name::Text(t) => t.as_ptr(),
    };
    unsafe {
        let found = FindResourceW(module, name, kind as usize as PCWSTR);
        if found.is_null() {
            return None;
        }
        let (size, loaded) = (SizeofResource(module, found), LoadResource(module, found));
        if size == 0 || loaded.is_null() {
            return None;
        }
        let data = LockResource(loaded) as *const u8;
        (!data.is_null()).then(|| std::slice::from_raw_parts(data, size as usize))
    }
}

/// Every value of `key` in Valve's text format: `"key"  "value"` lines.
fn vdf_values<'a>(text: &'a str, key: &'a str) -> impl Iterator<Item = String> + 'a {
    text.lines().filter_map(move |l| {
        let rest = l.trim().strip_prefix('"')?.strip_prefix(key)?.strip_prefix('"')?.trim();
        Some(rest.strip_prefix('"')?.strip_suffix('"')?.replace(r"\\", r"\").replace("\\\"", "\""))
    })
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn reg_keys(root: HKEY, path: &str) -> Vec<String> {
    let mut out = Vec::new();
    unsafe {
        let mut key: HKEY = std::ptr::null_mut();
        if RegOpenKeyExW(root, wide(path).as_ptr(), 0, KEY_READ, &mut key) != ERROR_SUCCESS {
            return out;
        }
        for i in 0.. {
            let mut name = [0u16; 256];
            let mut len = name.len() as u32;
            let none = std::ptr::null_mut();
            if RegEnumKeyExW(key, i, name.as_mut_ptr(), &mut len, std::ptr::null(), none, std::ptr::null_mut(), std::ptr::null_mut()) != ERROR_SUCCESS {
                break;
            }
            out.push(String::from_utf16_lossy(&name[..len as usize]));
        }
        RegCloseKey(key);
    }
    out
}

fn reg_text(root: HKEY, path: &str, value: &str) -> Option<String> {
    let (path, value) = (wide(path), wide(value));
    let mut buf = [0u16; 2048];
    let mut size = std::mem::size_of_val(&buf) as u32;
    let kind = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ;
    let ok = unsafe { RegGetValueW(root, path.as_ptr(), value.as_ptr(), kind, std::ptr::null_mut(), buf.as_mut_ptr() as _, &mut size) };
    let text = &buf[..(size as usize / 2).min(buf.len())];
    let end = text.iter().position(|c| *c == 0).unwrap_or(text.len());
    (ok == ERROR_SUCCESS && end > 0).then(|| String::from_utf16_lossy(&text[..end]))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An icon with these (width, bits) pictures; each picture is just its own number, repeated.
    fn sample(sizes: &[(u8, u16)]) -> Vec<u8> {
        let mut d = vec![0, 0, 1, 0, sizes.len() as u8, 0];
        for (i, (w, bits)) in sizes.iter().enumerate() {
            d.extend([*w, *w, 0, 0, 1, 0, *bits as u8, 0, 4, 0, 0, 0]);
            d.extend(((6 + sizes.len() * 16 + i * 4) as u32).to_le_bytes());
        }
        (0..sizes.len()).for_each(|i| d.extend([i as u8; 4]));
        d
    }

    #[test]
    fn the_right_picture_is_taken_from_an_icon() {
        let pick = |sizes: &[(u8, u16)]| best_of_ico(&sample(sizes)).map(|d| (d[6], d.len(), d[22]));
        assert_eq!(pick(&[(16, 32), (0, 32), (128, 32), (64, 32), (48, 32)]), Some((64, 26, 3)), "large enough, no larger");
        assert_eq!(pick(&[(16, 32), (32, 8), (32, 32)]), Some((32, 26, 2)), "the largest, in full colour");
        assert_eq!(pick(&[(0, 32), (16, 32)]), Some((0, 26, 0)), "0 is 256");
        // Broken files
        let d = sample(&[(64, 32)]);
        assert!((0..d.len()).all(|n| best_of_ico(&d[..n]).is_none()));
        assert!(best_of_ico(b"not an icon at all, just some text").is_none());
    }

    #[test]
    fn where_windows_says_an_icon_is() {
        let at = |s| icon_place(s).map(|(p, i)| (p, i));
        assert_eq!(at(r"C:\Steam\steam\games\3ea0.ico"), Some((r"C:\Steam\steam\games\3ea0.ico".into(), 0)));
        assert_eq!(at(r#""C:\Games\Me, You\a.exe",0"#), Some((r"C:\Games\Me, You\a.exe".into(), 0)));
        assert_eq!(at(r"C:\Games\Me, You\a.exe"), Some((r"C:\Games\Me, You\a.exe".into(), 0)));
        assert_eq!(at(r"C:\a.dll,-101"), Some((r"C:\a.dll".into(), -101)));
        assert_eq!((at(r"\\server\share\a.ico"), at(""), at("a.exe")), (None, None, None));
    }

    #[test]
    fn steam_files() {
        let text = "\"AppState\"\n{\n\t\"appid\"\t\t\"730\"\n\t\"name\"\t\t\"Counter-Strike 2\"\n\t\t\"path\"\t\t\"D:\\\\Steam Library\"\n}";
        assert_eq!(vdf_values(text, "name").collect::<Vec<_>>(), ["Counter-Strike 2"]);
        assert_eq!(vdf_values(text, "path").collect::<Vec<_>>(), [r"D:\Steam Library"]);
    }

    /// From a program that's on every PC. It's kept, and still there at the next start.
    #[test]
    fn a_saved_clips_game_gives_its_icon() {
        let cache = std::env::temp_dir().join(format!("bt-icons-{}", std::process::id()));
        let icons = GameIcons::load(&cache);
        let game = HashMap::from([("no-such-game-9f3".to_string(), "No such game 9F3".to_string())]);
        assert!(icons.find(&game).is_empty());
        let windows = std::env::var("SystemRoot").unwrap();
        icons.learn("No such game 9F3", &format!(r"{windows}\explorer.exe"));
        let file = icons.find(&game).remove("no-such-game-9f3").expect("explorer.exe has an icon");
        let d = std::fs::read(&file).unwrap();
        assert!(file.ends_with("no-such-game-9f3.ico") && best_of_ico(&d).unwrap() == d);
        assert_eq!(GameIcons::load(&cache).find(&game).len(), 1);
        icons.learn("Desktop capture", &format!(r"{windows}\explorer.exe"));
        assert_eq!(std::fs::read_dir(cache.join("icons")).unwrap().count(), 1);

        // A small icon makes way for the program's, a large one stays.
        std::fs::write(cache.join("icons").join("small-9f3.jpg"), [0xff, 0xd8]).unwrap();
        std::fs::write(cache.join("icons").join("large-9f3.ico"), best_of_ico(&sample(&[(64, 32)])).unwrap()).unwrap();
        let icons = GameIcons::load(&cache);
        for game in ["Small 9F3", "Large 9F3"] {
            icons.learn(game, &format!(r"{windows}\explorer.exe"));
        }
        assert!(!cache.join("icons").join("small-9f3.jpg").exists() && kept_width(&cache.join("icons").join("small-9f3.ico")) >= WANTED);
        assert_eq!(std::fs::read(cache.join("icons").join("large-9f3.ico")).unwrap().len(), 26);
        let _ = std::fs::remove_dir_all(&cache);
    }
}
