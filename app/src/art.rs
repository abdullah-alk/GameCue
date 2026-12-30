//! Game icons and covers: found, resized and cached by background threads. The window only ever loads small
//! ready-made images from disk.
use crate::launch::find_main_exe;
use crate::monitor::ignored_exe;
use crate::platform::Platform;
use crate::scan::{Game, WinReg, steam_appid, steam_root};
use crate::util::*;
use image::{DynamicImage, ImageFormat, RgbaImage, imageops::FilterType};
use serde_json::{Map, Value as V, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};

const RETRY_AFTER: f64 = 7.0 * 24.0 * 3600.0;
const VERSION: i64 = 4; // bump when art gets better or changes size: older images and misses are made again
const ICON: u32 = 128;
const COVER: (u32, u32) = (360, 480);

#[derive(Default)]
struct State { q: VecDeque<(String, Game)>, pending: HashSet<String>, index: Map<String, V>, seen_exe: HashMap<String, String> }

pub struct ArtStore { dir: PathBuf, twitch: Arc<Platform>, http: Http, st: Mutex<State>, cv: Condvar, post: Box<dyn Fn(&str, &str) + Send + Sync> }

impl ArtStore {
    pub fn new(twitch: Arc<Platform>, http: Http, post: Box<dyn Fn(&str, &str) + Send + Sync>) -> Arc<Self> {
        let dir = APP_DIR.join("art");
        let _ = std::fs::create_dir_all(&dir);
        let index = match read_json(&dir.join("index.json")) { Some(V::Object(m)) => m, _ => Map::new() };
        let me = Arc::new(ArtStore { dir, twitch, http, st: Mutex::new(State { index, ..Default::default() }), cv: Condvar::new(), post });
        for i in 0..2 {
            let me = me.clone();
            spawn(move || { if i == 0 { me.clean_old() } me.run() });
        }
        me
    }

    fn path(&self, kind: &str, key: &str) -> PathBuf {
        self.dir.join(format!("{kind}_{key}_v{VERSION}.{}", if kind == "icon" { "png" } else { "jpg" }))
    }

    /// The ready-made image, or None (and the work is queued).
    pub fn get(&self, kind: &str, game: &Game) -> Option<Vec<u8>> {
        let key = name_key(&game.name);
        if let Ok(b) = std::fs::read(self.path(kind, &key)) { return Some(b) }
        let e = lock(&self.st).index.get(&format!("{kind}:{key}")).cloned().unwrap_or(V::Null);
        let known_miss = !e.b("ok") && now() - e.n("t") < RETRY_AFTER && e["v"] == VERSION;
        if !known_miss || (kind == "cover" && self.twitch.connected() && !e.b("tw")) { self.request(kind, game) }
        None
    }

    fn request(&self, kind: &str, game: &Game) {
        let mut s = lock(&self.st);
        if !s.pending.insert(format!("{kind}:{}", name_key(&game.name))) { return }
        let job = (kind.to_string(), game.clone());
        if kind == "icon" { s.q.push_front(job) } else { s.q.push_back(job) }
        self.cv.notify_one();
    }

    /// The game was seen running from `exe`. If it has no icon yet, try that exe.
    pub fn note_exe(&self, game: &Game, exe: &str) {
        let key = name_key(&game.name);
        let miss = {
            let mut s = lock(&self.st);
            s.seen_exe.insert(key.clone(), exe.into()).as_deref() != Some(exe) && s.index.get(&format!("icon:{key}")).is_some_and(|e| !e.b("ok"))
        };
        if miss { self.request("icon", game) }
    }

    /// Delete art made by older versions (it's only a cache; it's made again, better).
    fn clean_old(&self) {
        for f in listdir(&self.dir) {
            let ours = (f.starts_with("icon_") || f.starts_with("cover_")) && (f.ends_with(".png") || f.ends_with(".jpg"));
            if ours && !f.contains(&format!("_v{VERSION}.")) { let _ = std::fs::remove_file(self.dir.join(f)); }
        }
    }

    fn run(&self) {
        loop {
            let mut s = lock(&self.st);
            while s.q.is_empty() { s = self.cv.wait(s).unwrap_or_else(|e| e.into_inner()) }
            let (kind, game) = s.q.pop_front().unwrap();
            let seen = s.seen_exe.get(&name_key(&game.name)).cloned();
            drop(s);
            let key = name_key(&game.name);
            let dst = self.path(&kind, &key);
            let tw = self.twitch.connected();
            let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if kind == "icon" { icon_sources(&game, seen).iter().any(|s| make_icon(s, &dst)) } else { self.make_cover(&game, &dst) }
            })).unwrap_or(false);
            let index = {
                let mut s = lock(&self.st);
                s.pending.remove(&format!("{kind}:{key}"));
                s.index.insert(format!("{kind}:{key}"), json!({"ok": ok, "t": now(), "tw": tw, "v": VERSION}));
                V::Object(s.index.clone())
            };
            write_json(&self.dir.join("index.json"), &index);
            if ok { (self.post)(&kind, &key) }
        }
    }

    fn make_cover(&self, game: &Game, dst: &Path) -> bool {
        let steam = game.platforms.iter().any(|p| p == "Steam").then(|| steam_appid(game)).flatten();
        if let (Some(id), Some(root)) = (&steam, steam_root(&WinReg)) {
            let mut files = vec![];
            let users = join(&root, "userdata"); // the cover you picked yourself in Steam comes first
            for u in listdir(&users) { for ext in ["png", "jpg", "jpeg"] { files.push(join(&users, &format!(r"{u}\config\grid\{id}p.{ext}"))) } }
            let lc = join(&root, r"appcache\librarycache");
            files.push(join(&lc, &format!("{id}_library_600x900_2x.jpg")));
            files.push(join(&lc, &format!("{id}_library_600x900.jpg")));
            let own = join(&lc, id); // newer Steam: librarycache/<appid>/..., sometimes one folder deeper
            for d in [own.clone()].into_iter().chain(listdir(&own).into_iter().map(|s| join(&own, &s))) {
                let mut f = listdir(&d);
                f.sort();
                files.extend(f.iter().filter(|f| f.starts_with("library_600x900")).map(|f| join(&d, f)));
            }
            if files.iter().filter(|f| is_file(f)).any(|f| std::fs::read(f).is_ok_and(|b| fit_cover(&b, dst))) { return true }
        }
        let fetch = |u: &str| download(u).is_some_and(|b| fit_cover(&b, dst));
        if steam.as_ref().is_some_and(|id| self.steam_covers(id).iter().any(|u| fetch(u))) { return true }
        if self.twitch.box_art(&game.name, 570, 760).is_some_and(|u| fetch(&u)) { return true }
        // Epic / GOG / Xbox... games that are also on Steam
        steam.is_none() && self.store_appid(&game.name).is_some_and(|id| self.steam_covers(&id).iter().any(|u| fetch(u)))
    }

    /// Only an exact (or edition-suffix) name match counts, like categories.
    fn store_appid(&self, name: &str) -> Option<String> {
        for term in known_names(name) {
            let (st, d) = (self.http)(Req::get("https://store.steampowered.com/api/storesearch/").q("term", term).q("l", "english").q("cc", "US").timeout(8));
            if st != 200 { return None }
            if let Some(i) = d.list("items").iter().find(|i| i["id"].is_u64() && same_game(name, i.s("name"))) { return Some(id_str(&i["id"])) }
        }
        None
    }

    fn steam_covers(&self, id: &str) -> Vec<String> {
        let mut out = asset_covers(&self.http, id);
        out.push(format!("https://shared.akamai.steamstatic.com/store_item_assets/steam/apps/{id}/library_600x900_2x.jpg"));
        out.push(format!("https://cdn.cloudflare.steamstatic.com/steam/apps/{id}/library_600x900_2x.jpg"));
        out.push(format!("https://cdn.cloudflare.steamstatic.com/steam/apps/{id}/library_600x900.jpg"));
        out
    }
}

/// Newer Steam games keep their cover under a hashed path that only the store API knows.
fn asset_covers(http: &Http, id: &str) -> Vec<String> {
    let q = json!({"ids": [{"appid": id.parse::<u64>().unwrap_or(0)}], "context": {"language": "english", "country_code": "US"}, "data_request": {"include_assets": true}});
    let (_, d) = http(Req::get("https://api.steampowered.com/IStoreBrowseService/GetItems/v1/").q("input_json", q).timeout(8));
    let a = &d["response"]["store_items"][0]["assets"];
    let fmt = a.s("asset_url_format");
    if !fmt.starts_with(&format!("steam/apps/{id}/")) { return vec![] }
    ["library_capsule_2x", "library_capsule"].iter().map(|k| a.s(k)).filter(|f| re!(r"^[0-9a-f]{40}/[\w.-]+$").is_match(f))
        .map(|f| format!("https://shared.akamai.steamstatic.com/store_item_assets/{}", fmt.replace("${FILENAME}", f))).collect()
}

fn download(url: &str) -> Option<Vec<u8>> {
    let r = CLIENT.get(url).timeout(std::time::Duration::from_secs(15)).send().ok().filter(|r| r.status() == 200)?;
    read_limited(r, 8 * 1024 * 1024).filter(|b| b.len() >= 256)
}

fn decode(b: &[u8]) -> Option<DynamicImage> {
    let mut r = image::ImageReader::new(std::io::Cursor::new(b)).with_guessed_format().ok()?;
    let mut lim = image::Limits::default();
    lim.max_alloc = Some(256 * 1024 * 1024);
    r.limits(lim);
    r.decode().ok()
}

/// Written under another name first, so the window never reads half an image.
fn save(img: &DynamicImage, dst: &Path, f: ImageFormat) -> bool {
    let tmp = dst.with_extension("tmp");
    img.save_with_format(&tmp, f).is_ok() && std::fs::rename(&tmp, dst).is_ok()
}

fn fit_cover(b: &[u8], dst: &Path) -> bool {
    decode(b).is_some_and(|i| save(&i.resize_to_fill(COVER.0, COVER.1, FilterType::CatmullRom).to_rgb8().into(), dst, ImageFormat::Jpeg))
}

fn make_icon(src: &str, dst: &Path) -> bool {
    let low = src.to_lowercase();
    let img = if low.ends_with(".exe") || low.ends_with(".ico") { exe_icon(src) } else { std::fs::read(src).ok().and_then(|b| decode(&b)) };
    img.is_some_and(|i| save(&i.resize_to_fill(ICON, ICON, FilterType::CatmullRom), dst, ImageFormat::Png))
}

/// The largest icon in an exe or .ico file.
fn exe_icon(path: &str) -> Option<DynamicImage> {
    use windows_sys::Win32::{Graphics::Gdi::*, UI::WindowsAndMessaging::*};
    unsafe {
        let mut file = [0u16; 260]; // Windows wants exactly this much room
        let w = wide(path);
        if w.len() > 260 { return None }
        file[..w.len()].copy_from_slice(&w);
        let mut icon: HICON = std::ptr::null_mut();
        let n = PrivateExtractIconsW(file.as_ptr(), 0, 256, 256, &mut icon, std::ptr::null_mut(), 1, 0);
        if n == 0 || n == u32::MAX || icon.is_null() { return None }
        let mut ii: ICONINFO = std::mem::zeroed();
        let got = GetIconInfo(icon, &mut ii) != 0;
        let mut out = None;
        if got && !ii.hbmColor.is_null() {
            let mut bm: BITMAP = std::mem::zeroed();
            GetObjectW(ii.hbmColor as _, size_of::<BITMAP>() as i32, &mut bm as *mut _ as _);
            let (w, h) = (bm.bmWidth, bm.bmHeight.abs());
            let dc = GetDC(std::ptr::null_mut());
            let bits = |b: HBITMAP| -> Option<Vec<u8>> {
                let mut bi: BITMAPINFO = std::mem::zeroed();
                bi.bmiHeader = BITMAPINFOHEADER { biSize: 40, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, ..std::mem::zeroed() }; // top-down rows
                let mut buf = vec![0u8; (w * h * 4) as usize];
                (GetDIBits(dc, b, 0, h as u32, buf.as_mut_ptr() as _, &mut bi, DIB_RGB_COLORS) != 0).then_some(buf)
            };
            if let Some(mut px) = bits(ii.hbmColor).filter(|p| !p.is_empty()) {
                if px.iter().skip(3).step_by(4).all(|a| *a == 0) { // an old icon without alpha: use its mask
                    let mask = bits(ii.hbmMask);
                    for i in (0..px.len()).step_by(4) { px[i + 3] = if mask.as_ref().is_some_and(|m| m[i] != 0) { 0 } else { 255 } }
                }
                px.chunks_exact_mut(4).for_each(|p| p.swap(0, 2)); // BGRA -> RGBA
                out = RgbaImage::from_raw(w as u32, h as u32, px).map(Into::into);
            }
            ReleaseDC(std::ptr::null_mut(), dc);
        }
        if got { DeleteObject(ii.hbmColor as _); DeleteObject(ii.hbmMask as _); }
        DestroyIcon(icon);
        out
    }
}

/// Files a game's icon can come from, best first: the exe it really ran from, its launch exe, an exe named like
/// the game, the main exe, its .ico files, then Xbox logos.
fn icon_sources(game: &Game, seen: Option<String>) -> Vec<String> {
    let top = |d: &str, ext: &str| -> Vec<String> { listdir(d).into_iter().take(200).filter(|f| f.to_lowercase().ends_with(ext)).map(|f| join(d, &f)).collect() };
    let gk = name_key(&game.name);
    let mut all: Vec<String> = seen.into_iter().chain(game.exes.clone()).collect();
    for d in &game.dirs {
        all.extend(top(d, ".exe").into_iter().filter(|e| {
            let b = basename(e);
            let stem = name_key(&b[..b.len() - 4]);
            stem.len() >= 3 && (gk.contains(&stem) || stem.contains(&gk))
        }));
    }
    all.extend(find_main_exe(&Game { exes: vec![], ..game.clone() })); // the folder's main exe, by its own merits
    for d in &game.dirs {
        let mut icos = top(d, ".ico");
        icos.sort_by_key(|f| (!basename(f).to_lowercase().starts_with("goggame"), f.clone()));
        all.extend(icos);
        all.extend(xbox_logos(d));
    }
    let mut had = HashSet::new();
    all.retain(|p| is_file(p) && !ignored_exe(basename(p)) && had.insert(npath(p)));
    all
}

/// Logo images listed in an Xbox / Game Pass game's MicrosoftGame.config (largest first).
fn xbox_logos(d: &str) -> Vec<String> {
    let cfg = read_text(Path::new(&join(d, "MicrosoftGame.config")));
    let mut out = vec![];
    for m in ["Square150x150Logo", "StoreLogo", "Square44x44Logo"].iter().filter_map(|a| regex::Regex::new(&format!(r#"{a}\s*=\s*"([^"]+)""#)).ok()?.captures(&cfg).map(|m| m[1].to_string())) {
        let full = normpath(&join(d, &m));
        let (folder, file) = (dirname(&full), basename(&full).to_lowercase());
        let (stem, ext) = file.rsplit_once('.').unwrap_or((&file, "png"));
        let mut found: Vec<String> = listdir(folder).into_iter().filter(|f| { let f = f.to_lowercase(); f.starts_with(stem) && f.ends_with(ext) }).map(|f| join(folder, &f)).collect();
        found.sort_by_key(|f| std::cmp::Reverse(std::fs::metadata(f).map(|m| m.len()).unwrap_or(0)));
        out.extend(found);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icons_and_covers() {
        let t = tempfile::tempdir().unwrap();
        let win = std::env::var("WINDIR").unwrap();
        let icon = t.path().join("i.png");
        assert!(make_icon(&format!(r"{win}\explorer.exe"), &icon));
        let i = image::open(&icon).unwrap().to_rgba8();
        assert!(i.dimensions() == (ICON, ICON) && i.pixels().any(|p| p[3] == 255) && i.pixels().any(|p| p[3] == 0));
        let cover = t.path().join("c.jpg");
        assert!(fit_cover(&std::fs::read(&icon).unwrap(), &cover) && !fit_cover(b"not an image", &cover));
        assert_eq!(image::image_dimensions(&cover).unwrap(), COVER);
    }

    #[test]
    fn hashed_steam_paths() {
        let h = "d2b2ab54dfdf9304856d25867bb6d659562d6d10";
        let http: Http = Arc::new(move |_| (200, json!({"response": {"store_items": [{"assets": {"asset_url_format": "steam/apps/3265700/${FILENAME}?t=1",
            "library_capsule_2x": format!("{h}/library_capsule_2x.jpg"), "library_capsule": "../../x"}}]}})));
        assert_eq!(asset_covers(&http, "3265700"), [format!("https://shared.akamai.steamstatic.com/store_item_assets/steam/apps/3265700/{h}/library_capsule_2x.jpg?t=1")]);
        assert!(asset_covers(&http, "570").is_empty()); // an answer for another app: ignored
    }
}
