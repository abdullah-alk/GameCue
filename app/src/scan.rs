//! The game library: the game list, and finding installed games in every launcher.
use crate::util::*;
use serde_json::{Value as V, json};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use winreg::{RegKey, enums::*};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Game {
    pub name: String,
    pub platforms: Vec<String>,
    pub dirs: Vec<String>,
    pub exes: Vec<String>,
    pub manual: bool,
}

impl Game {
    pub fn new(name: &str) -> Self { Game { name: name.into(), ..Default::default() } }

    pub fn add(&mut self, platform: Option<&str>, d: Option<&str>, exe: Option<&str>) {
        if let Some(p) = platform.filter(|p| !p.is_empty() && !self.platforms.iter().any(|x| x == p)) { self.platforms.push(p.into()) }
        if let Some(d) = d.filter(|d| !d.is_empty() && !self.dirs.iter().any(|x| npath(x) == npath(d))) { self.dirs.push(d.into()) }
        if let Some(e) = exe.filter(|e| !e.is_empty() && !self.exes.iter().any(|x| npath(x) == npath(e))) { self.exes.push(e.into()) }
    }

    pub fn to_json(&self) -> V {
        json!({"name": self.name, "platforms": self.platforms, "dirs": self.dirs, "exes": self.exes, "manual": self.manual})
    }

    fn from_json(d: &V) -> Option<Game> {
        let strs = |k: &str| d.list(k).iter().filter_map(|x| x.as_str().map(String::from)).collect::<Vec<_>>();
        if d.get("platforms").is_some() {
            return Some(Game { name: d["name"].as_str()?.into(), platforms: strs("platforms"), dirs: strs("dirs"),
                               exes: strs("exes"), manual: d.b("manual") });
        }
        // v1 format: name/path/platform/exe_path/alt_paths
        d.as_object()?;
        let mut g = Game::new(d["name"].as_str().unwrap_or("?"));
        g.manual = d.s("platform") == "Other";
        for p in Some(d.s("platform")).filter(|p| !p.is_empty()).unwrap_or("Other").split(" + ") { g.add(Some(p.trim()), None, None) }
        for p in [d.s("path").to_string()].into_iter().chain(strs("alt_paths")) {
            if p.to_lowercase().ends_with(".exe") { g.add(None, None, Some(&p)) } else { g.add(None, Some(&p), None) }
        }
        g.add(None, None, Some(d.s("exe_path")));
        g.dirs.retain(|x| is_specific_dir(x));
        Some(g)
    }
}

pub fn load_games(file: &Path) -> Option<Vec<Game>> {
    let data = read_json(file)?;
    let items = if data.is_object() { data.list("games") } else { data.as_array().map(|a| &a[..]).unwrap_or(&[]) };
    let mut out: Vec<Game> = vec![];
    for d in items {
        let Some(mut g) = Game::from_json(d) else { continue };
        if launcher_only(&g.name) { g.dirs.clear(); g.exes.clear() }
        g.name = current_name(&g.name); // a renamed game keeps its folders, just gets today's name
        if let Some(have) = out.iter_mut().find(|x| name_key(&x.name) == name_key(&g.name)) {
            for x in &g.dirs { have.add(None, Some(x), None) }
            for x in &g.exes { have.add(None, None, Some(x)) }
            for x in &g.platforms { have.add(Some(x), None, None) }
        } else {
            out.push(g);
        }
    }
    Some(out)
}

pub fn save_games(file: &Path, games: &[Game]) {
    write_json(file, &json!({"version": 2, "games": games.iter().map(Game::to_json).collect::<Vec<_>>()}));
}

/// Folders that are too broad to treat as "this folder = this game".
const BROAD_DIRS: [&str; 21] = ["program files", "program files (x86)", "windows", "users", "games", "steamlibrary", "steam",
    "steamapps", "common", "epic games", "xboxgames", "riot games", "gog galaxy", "gog games", "programdata", "ea games", "ubisoft",
    "ubisoft game launcher", "battle.net", "windowsapps", "appdata"];

pub fn is_specific_dir(d: &str) -> bool {
    let n = npath(d);
    let parts: Vec<&str> = n.split('\\').filter(|p| !p.is_empty()).collect();
    let Some(last) = parts.last() else { return false };
    let win = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into());
    parts.len() >= 2 && !BROAD_DIRS.contains(last) && !["desktop", "downloads", "documents"].contains(last)
        && n != npath(&home().to_string_lossy()) && n != npath(&win)
}

/// One thing a launcher says is installed.
pub type Found = (String, &'static str, Option<String>, Option<String>); // name, launcher, folder, exe

/// Combine scan results; the same game on several launchers becomes one entry.
pub fn merge_games(raw: &[Found], excluded: &HashSet<String>) -> Vec<Game> {
    let mut games: Vec<Game> = vec![];
    let mut at: HashMap<String, usize> = HashMap::new();
    for (name, platform, d, exe) in raw {
        let clean = clean_name(name);
        let only = launcher_only(&clean);
        let name = current_name(&clean);
        let k = name_key(&name);
        if name.is_empty() || excluded.contains(&k) { continue }
        let mut d = d.as_deref().filter(|d| is_specific_dir(d));
        let mut exe = exe.as_deref();
        if only { d = None; exe = None } else if d.is_none() && exe.is_none() { continue }
        let i = *at.entry(k).or_insert_with(|| { games.push(Game::new(&name)); games.len() - 1 });
        games[i].add(Some(platform), d, exe);
    }
    games.sort_by_key(|g| g.name.to_lowercase());
    games
}

// ---------------------------------------------------------------- the registry (a trait so tests can fake it)
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Hive { Lm64, Lm32, Cu }

pub trait Reg: Send {
    fn value(&self, hive: Hive, path: &str, name: &str) -> Option<String>;
    fn subkeys(&self, hive: Hive, path: &str) -> Vec<String>;
}

pub struct WinReg;
impl WinReg {
    fn open(hive: Hive, path: &str) -> Option<RegKey> {
        let (h, view) = match hive {
            Hive::Lm64 => (HKEY_LOCAL_MACHINE, KEY_WOW64_64KEY),
            Hive::Lm32 => (HKEY_LOCAL_MACHINE, KEY_WOW64_32KEY),
            Hive::Cu => (HKEY_CURRENT_USER, 0),
        };
        RegKey::predef(h).open_subkey_with_flags(path, KEY_READ | view).ok()
    }
}
impl Reg for WinReg {
    fn value(&self, hive: Hive, path: &str, name: &str) -> Option<String> { Self::open(hive, path)?.get_value(name).ok() }
    fn subkeys(&self, hive: Hive, path: &str) -> Vec<String> {
        Self::open(hive, path).map(|k| k.enum_keys().flatten().collect()).unwrap_or_default()
    }
}

fn get_drives() -> Vec<String> {
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};
    let mask = unsafe { GetLogicalDrives() };
    (0..26u8).filter(|i| mask & (1 << i) != 0).map(|i| format!("{}:\\", (b'A' + i) as char))
        .filter(|r| matches!(unsafe { GetDriveTypeW(wide(r).as_ptr()) }, 2 | 3)) // removable / fixed only
        .collect()
}

fn strip(p: Option<String>) -> Option<String> {
    let s = p?.trim().trim_matches('"').trim_end_matches(['\\', '/']).to_string();
    (!s.is_empty()).then_some(s)
}

pub fn programdata() -> String {
    std::env::var("PROGRAMDATA").unwrap_or_else(|_| r"C:\ProgramData".into())
}

pub fn vdf_field(txt: &str, key: &str) -> Option<String> {
    let r = regex::Regex::new(&format!(r#"(?i)"{key}"\s+"((?:[^"\\]|\\.)*)""#)).ok()?;
    Some(r.captures(txt)?[1].replace("\\\"", "\"").replace("\\\\", "\\"))
}

pub fn steam_root(reg: &dyn Reg) -> Option<String> {
    [(Hive::Cu, r"Software\Valve\Steam", "SteamPath"), (Hive::Lm32, r"SOFTWARE\Valve\Steam", "InstallPath"),
     (Hive::Lm64, r"SOFTWARE\Valve\Steam", "InstallPath")].iter().filter_map(|(h, p, v)| reg.value(*h, p, v))
        .chain([r"C:\Program Files (x86)\Steam".to_string(), r"C:\Program Files\Steam".to_string()]).find(|p| is_dir(p))
}

/// A Steam game's app id, from its install folder (steamapps/common/<dir>).
pub fn steam_appid(game: &Game) -> Option<String> {
    for d in &game.dirs {
        let d = normpath(d);
        let (common, folder) = (dirname(&d), basename(&d));
        let apps = dirname(common);
        if !basename(common).eq_ignore_ascii_case("common") || !basename(apps).eq_ignore_ascii_case("steamapps") { continue }
        for f in listdir(apps) {
            let Some(id) = f.strip_prefix("appmanifest_").and_then(|x| x.strip_suffix(".acf")) else { continue };
            let txt = read_text(Path::new(&join(apps, &f)));
            if vdf_field(&txt, "installdir").unwrap_or_default().to_lowercase() == folder.to_lowercase() {
                return vdf_field(&txt, "appid").or_else(|| Some(id.into()));
            }
        }
    }
    None
}

fn blizzard(name: &str) -> Option<&'static str> {
    Some(match name.to_lowercase().as_str() {
        "overwatch" | "overwatch 2" => "Overwatch", "world of warcraft" => "World of Warcraft", "diablo iii" => "Diablo III",
        "diablo iv" => "Diablo IV", "hearthstone" => "Hearthstone", "starcraft ii" => "StarCraft II", "starcraft" => "StarCraft",
        "warcraft iii" => "Warcraft III: Reforged", "heroes of the storm" => "Heroes of the Storm",
        "diablo ii resurrected" => "Diablo II: Resurrected", "call of duty" => "Call of Duty", _ => return None,
    })
}

#[derive(Default, Clone)]
struct Installed { key: String, name: String, publisher: String, location: Option<String> }

pub struct Scanner<'a> { pub reg: &'a dyn Reg, pub drives: Vec<String>, pub programdata: String }

impl Scanner<'_> {
    pub fn real() -> Scanner<'static> { Scanner { reg: &WinReg, drives: get_drives(), programdata: programdata() } }

    pub fn scan(&self, excluded: &HashSet<String>, mut progress: impl FnMut(&str)) -> Vec<Game> {
        type Step<'s> = (&'static str, &'s dyn Fn() -> Vec<Found>);
        let apps = self.uninstall();
        let steps: [Step; 8] = [("Steam", &|| self.steam()), ("Epic Games", &|| self.epic()), ("GOG", &|| self.gog()),
            ("Battle.net", &|| self.battlenet(&apps)), ("Riot Games", &|| self.riot()), ("Xbox", &|| self.xbox()),
            ("EA", &|| self.ea(&apps)), ("Ubisoft", &|| self.ubisoft(&apps))];
        let mut raw = vec![];
        for (label, f) in steps {
            progress(label);
            // one launcher with broken files never stops the others
            raw.extend(std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or_default());
        }
        merge_games(&raw, excluded)
    }

    /// "Programs and Features" entries (used by Battle.net, EA and Ubisoft).
    fn uninstall(&self) -> Vec<Installed> {
        let base = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall";
        let (mut out, mut seen) = (vec![], HashSet::new());
        for hive in [Hive::Lm64, Hive::Lm32, Hive::Cu] {
            for sub in self.reg.subkeys(hive, base) {
                if !seen.insert(sub.to_lowercase()) { continue }
                let v = |n: &str| self.reg.value(hive, &format!("{base}\\{sub}"), n);
                out.push(Installed { name: clean_name(&v("DisplayName").unwrap_or_default()), publisher: v("Publisher").unwrap_or_default().to_lowercase(),
                                     location: strip(v("InstallLocation")).filter(|l| is_dir(l)), key: sub.to_lowercase() });
            }
        }
        out
    }

    fn steam(&self) -> Vec<Found> {
        let Some(root) = steam_root(self.reg) else { return vec![] };
        let mut libs = vec![normpath(&root)];
        let vdf = read_text(Path::new(&join(&root, r"steamapps\libraryfolders.vdf")));
        for m in re!(r#""path"\s+"([^"]+)""#).captures_iter(&vdf) {
            let p = normpath(&m[1].replace("\\\\", "\\"));
            if !libs.iter().any(|x| npath(x) == npath(&p)) { libs.push(p) }
        }
        let skip = re!(concat!(r"(?i)redistributable|dedicated server|\bsdk\b|soundtrack|^proton|steam linux runtime|steamvr|",
            r"wallpaper engine|steamworks|^spacewar$|\btest server\b|\bpublic test\b"));
        let mut out = vec![];
        for lib in libs {
            let apps = join(&lib, "steamapps");
            for f in listdir(&apps) {
                if !f.starts_with("appmanifest_") || !f.ends_with(".acf") { continue }
                let txt = read_text(Path::new(&join(&apps, &f)));
                let (Some(name), Some(inst)) = (vdf_field(&txt, "name"), vdf_field(&txt, "installdir")) else { continue };
                let dir = join(&join(&apps, "common"), &inst);
                if !name.is_empty() && !inst.is_empty() && !skip.is_match(&name) && is_dir(&dir) { out.push((name, "Steam", Some(dir), None)) }
            }
        }
        out
    }

    fn epic(&self) -> Vec<Found> {
        let base = join(&self.programdata, r"Epic\EpicGamesLauncher\Data\Manifests");
        let mut out = vec![];
        for f in listdir(&base).iter().filter(|f| f.to_lowercase().ends_with(".item")) {
            let Some(d) = read_json(Path::new(&join(&base, f))) else { continue };
            let cats = d.list("AppCategories");
            let (app, main) = (d.s("AppName"), d.s("MainGameAppName"));
            if d.b("bIsIncompleteInstall")
                || (!cats.is_empty() && !cats.iter().any(|c| c.as_str().is_some_and(|c| c.eq_ignore_ascii_case("games")))) // Unreal Engine, ...
                || (!app.is_empty() && !main.is_empty() && app != main) { continue } // DLC
            let Some(loc) = strip(Some(d.s("InstallLocation").into())).filter(|l| is_dir(l)) else { continue };
            if d.s("DisplayName").is_empty() { continue }
            let exe = Some(d.s("LaunchExecutable")).filter(|e| !e.is_empty()).map(|e| join(&loc, e));
            out.push((d.s("DisplayName").into(), "Epic Games", Some(loc), exe));
        }
        out
    }

    fn gog(&self) -> Vec<Found> {
        let base = r"SOFTWARE\GOG.com\Games";
        let mut out = vec![];
        for hive in [Hive::Lm32, Hive::Lm64] {
            for sub in self.reg.subkeys(hive, base) {
                let v = |n: &str| self.reg.value(hive, &format!("{base}\\{sub}"), n).filter(|x| !x.is_empty());
                if v("dependsOn").is_some() { continue } // DLC
                let (Some(name), Some(path)) = (v("gameName"), strip(v("path")).filter(|p| is_dir(p))) else { continue };
                out.push((name, "GOG", Some(path.clone()), v("exe").map(|e| join(&path, &e))));
            }
        }
        out
    }

    fn riot(&self) -> Vec<Found> {
        let meta = join(&self.programdata, r"Riot Games\Metadata");
        let mut out: Vec<Found> = vec![];
        for prod in listdir(&meta).iter().filter(|p| !p.starts_with("riot_client")) {
            let txt = read_text(Path::new(&join(&meta, &format!("{prod}\\{prod}.product_settings.yaml"))));
            let Some(m) = re!(r#"(?m)product_install_full_path:\s*"?([^"\r\n]+?)"?\s*$"#).captures(&txt) else { continue };
            let path = normpath(m[1].trim());
            if !is_dir(&path) { continue }
            let mut folder = basename(&path);
            if folder.eq_ignore_ascii_case("live") { folder = basename(dirname(&path)) }
            let name = match prod.split('.').next().unwrap_or("").to_lowercase().as_str() {
                "valorant" => "VALORANT", "league_of_legends" => "League of Legends", "bacon" | "lor" => "Legends of Runeterra", _ => folder,
            }.to_string();
            out.push((name, "Riot Games", Some(path), None));
        }
        for drive in &self.drives { // fallback: look for "Riot Games" folders
            for base in ["", "Program Files", "Program Files (x86)", "Games"] {
                let root = join(&join(drive, base), "Riot Games");
                for sub in listdir(&root) {
                    let low = sub.to_lowercase();
                    let dir = join(&root, &sub);
                    if ["riot client", "metadata", "vanguard", "riot vanguard"].contains(&&low[..]) || !is_dir(&dir) { continue }
                    let name = match &low[..] { "valorant" => "VALORANT", "lor" => "Legends of Runeterra", _ => &sub };
                    out.push((name.into(), "Riot Games", Some(dir), None));
                }
            }
        }
        out
    }

    fn battlenet(&self, apps: &[Installed]) -> Vec<Found> {
        let mut out: Vec<Found> = apps.iter()
            .filter(|e| e.publisher.contains("blizzard") && !e.name.is_empty() && !e.name.to_lowercase().starts_with("battle.net") && e.location.is_some())
            .map(|e| (blizzard(&e.name).unwrap_or(&e.name).into(), "Battle.net", e.location.clone(), None)).collect();
        for drive in &self.drives {
            for base in ["", "Program Files (x86)", "Program Files", "Games"] {
                let root = join(drive, base);
                for sub in listdir(&root) {
                    let dir = join(&root, &sub);
                    if let Some(name) = blizzard(&sub).filter(|_| is_dir(&dir)) { out.push((name.into(), "Battle.net", Some(dir), None)) }
                }
            }
        }
        out
    }

    fn xbox(&self) -> Vec<Found> {
        let mut roots = vec![];
        for drive in &self.drives {
            if let Some(d) = std::fs::read(join(drive, ".GamingRoot")).ok().filter(|d| d.len() > 8 && d.starts_with(b"RGBX")) {
                let u: Vec<u16> = d[8..].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
                roots.extend(String::from_utf16_lossy(&u).split('\0').map(|r| r.trim().trim_start_matches(['\\', '/']).to_string())
                    .filter(|r| !r.is_empty()).map(|r| join(drive, &r)));
            }
            roots.extend(["XboxGames", "Xbox Games", "Xbox", r"Games\Xbox"].map(|r| join(drive, r)));
        }
        let (mut out, mut seen) = (vec![], HashSet::new());
        for root in roots {
            if !is_dir(&root) || !seen.insert(npath(&root)) { continue }
            for sub in listdir(&root) {
                let content = join(&join(&root, &sub), "Content");
                if !is_dir(&content) { continue }
                let cfg = read_text(Path::new(&join(&content, "MicrosoftGame.config")));
                let name = re!(r#"DefaultDisplayName\s*=\s*"([^"]+)""#).captures(&cfg).map(|m| m[1].to_string())
                    .filter(|n| !n.to_lowercase().starts_with("ms-resource")).unwrap_or(sub);
                let exe = re!(r#"<Executable\b[^>]*\bName\s*=\s*"([^"]+)""#).captures(&cfg).map(|m| join(&content, &m[1]));
                out.push((name, "Xbox", Some(content), exe));
            }
        }
        out
    }

    fn ea(&self, apps: &[Installed]) -> Vec<Found> {
        apps.iter().filter(|e| {
            let n = e.name.to_lowercase();
            e.publisher.contains("electronic arts") && !n.is_empty() && !["ea desktop", "origin", "ea"].contains(&&n[..])
                && !n.starts_with("ea app") && e.location.is_some()
        }).map(|e| (e.name.clone(), "EA", e.location.clone(), None)).collect()
    }

    fn ubisoft(&self, apps: &[Installed]) -> Vec<Found> {
        let base = r"SOFTWARE\Ubisoft\Launcher\Installs";
        self.reg.subkeys(Hive::Lm32, base).iter().filter_map(|sub| {
            let d = strip(self.reg.value(Hive::Lm32, &format!("{base}\\{sub}"), "InstallDir")).filter(|d| is_dir(d))?;
            let d = normpath(&d);
            let key = format!("uplay install {sub}").to_lowercase();
            let name = apps.iter().find(|e| e.key == key && !e.name.is_empty()).map(|e| e.name.clone()).unwrap_or_else(|| basename(&d).into());
            Some((name, "Ubisoft", Some(d), None))
        }).collect()
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[derive(Default)]
    struct Fake(BTreeMap<String, BTreeMap<String, String>>);
    impl Fake {
        fn key(h: Hive, p: &str) -> String { format!("{}\\{p}", if h == Hive::Cu { "hkcu" } else { "hklm" }).to_lowercase() }
        fn set(&mut self, h: Hive, p: &str, vals: &[(&str, &str)]) {
            self.0.entry(Self::key(h, p)).or_default().extend(vals.iter().map(|(a, b)| (a.to_string(), b.to_string())));
        }
    }
    impl Reg for Fake {
        fn value(&self, h: Hive, p: &str, n: &str) -> Option<String> { self.0.get(&Self::key(h, p))?.get(n).cloned() }
        fn subkeys(&self, h: Hive, p: &str) -> Vec<String> {
            let pre = Self::key(h, p) + "\\";
            let mut v: Vec<String> = self.0.keys().filter_map(|k| k.strip_prefix(&pre)).map(|r| r.split('\\').next().unwrap().into()).collect();
            v.dedup();
            v
        }
    }

    #[test]
    fn every_launcher() {
        let t = tempfile::tempdir().unwrap();
        let t = t.path().to_str().unwrap().to_string();
        let mk = |p: &str| { let d = join(&t, p); std::fs::create_dir_all(&d).unwrap(); d };
        let wr = |p: &str, s: &[u8]| { std::fs::create_dir_all(dirname(p)).unwrap(); std::fs::write(p, s).unwrap() };
        let mut reg = Fake::default();
        let (steam, lib2) = (mk("Steam"), mk(r"D\SteamLibrary"));
        reg.set(Hive::Cu, r"Software\Valve\Steam", &[("SteamPath", &steam)]);
        wr(&join(&steam, r"steamapps\libraryfolders.vdf"), format!("\"libraryfolders\"\n{{ \"0\" {{ \"path\"  \"{}\" }}\n \"1\" {{ \"path\" \"{}\" }} }}",
            steam.replace('\\', "\\\\"), lib2.replace('\\', "\\\\")).as_bytes());
        for (lib, id, name, inst) in [(&steam, 730, "Counter-Strike 2", "Counter-Strike Global Offensive"), (&lib2, 2767030, "Marvel Rivals", "MarvelRivals"),
            (&lib2, 228980, "Steamworks Common Redistributables", "Steamworks Shared"), (&lib2, 1, "Wallpaper Engine", "wallpaper_engine"),
            (&lib2, 2, "Half-Life 2: Soundtrack", "hl2ost")] {
            wr(&join(lib, &format!(r"steamapps\appmanifest_{id}.acf")),
               format!("\"AppState\"\n{{\n\t\"appid\"\t\t\"{id}\"\n\t\"name\"\t\t\"{name}\"\n\t\"installdir\"\t\t\"{inst}\"\n}}").as_bytes());
            std::fs::create_dir_all(join(lib, &format!(r"steamapps\common\{inst}"))).unwrap();
        }
        let pd = mk("ProgramData");
        let (fnd, mrd, ue) = (mk(r"Epic Games\Fortnite"), mk(r"Epic Games\MarvelRivalsjKtnW"), mk("UE_5.4"));
        for (f, j) in [("a", json!({"DisplayName":"Fortnite","InstallLocation":fnd,"LaunchExecutable":"FortniteGame/x.exe","AppCategories":["public","games"],"AppName":"Fortnite","MainGameAppName":"Fortnite"})),
            ("b", json!({"DisplayName":"Marvel Rivals","InstallLocation":mrd,"AppCategories":["games"]})),
            ("c", json!({"DisplayName":"Unreal Engine","InstallLocation":ue,"AppCategories":["engines"]})),
            ("d", json!({"DisplayName":"Some DLC","InstallLocation":fnd,"AppName":"dlc1","MainGameAppName":"Fortnite","AppCategories":["games"]})), ("e", json!("junk"))] {
            wr(&join(&pd, &format!(r"Epic\EpicGamesLauncher\Data\Manifests\{f}.item")), j.to_string().as_bytes());
        }
        let w3 = mk(r"GOG Games\The Witcher 3 Wild Hunt GOTY");
        reg.set(Hive::Lm64, r"SOFTWARE\GOG.com\Games\1495134320", &[("gameName", "The Witcher® 3: Wild Hunt"), ("path", &w3), ("exe", &join(&w3, "witcher3.exe"))]);
        reg.set(Hive::Lm64, r"SOFTWARE\GOG.com\Games\999", &[("gameName", "Witcher DLC"), ("path", &w3), ("dependsOn", "1495134320")]);
        let val = mk(r"Riot Games\VALORANT\live");
        wr(&join(&pd, r"Riot Games\Metadata\valorant.live\valorant.live.product_settings.yaml"),
           format!("product_install_full_path: \"{val}\"\nproduct_install_root: \"x\"\n").as_bytes());
        let u = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall";
        let app = |reg: &mut Fake, k: &str, n: &str, p: &str, l: &str| reg.set(Hive::Lm64, &format!("{u}\\{k}"), &[("DisplayName", n), ("Publisher", p), ("InstallLocation", l)]);
        app(&mut reg, "Overwatch", "Overwatch", "Blizzard Entertainment", &mk("Overwatch"));
        app(&mut reg, "Battle.net", "Battle.net", "Blizzard Entertainment", &mk("Battle.net"));
        app(&mut reg, "{apex}", "Apex Legends", "Electronic Arts", &format!("\"{}\\\"", mk(r"EA Games\Apex")));
        app(&mut reg, "EA app", "EA app", "Electronic Arts", &mk("EA app"));
        app(&mut reg, "Uplay Install 7014", "Assassin's Creed Mirage", "Ubisoft", "");
        app(&mut reg, "Broad", "Weird Blizzard Thing", "Blizzard", &mk("Program Files (x86)"));
        reg.set(Hive::Lm32, r"SOFTWARE\Ubisoft\Launcher\Installs\7014", &[("InstallDir", &(mk(r"Ubisoft Games\Assassin's Creed Mirage") + "/"))]);
        let drive = mk("drive");
        let mut root = b"RGBX\x01\0\0\0".to_vec();
        root.extend("XboxGames\0".encode_utf16().flat_map(u16::to_le_bytes));
        wr(&join(&drive, ".GamingRoot"), &root);
        let mut cfg = vec![0xff, 0xfe];
        cfg.extend(r#"<Game><ExecutableList><Executable Name="ForzaHorizon5.exe" Id="Game"/></ExecutableList><ShellVisuals DefaultDisplayName="Forza Horizon 5" /></Game>"#.encode_utf16().flat_map(u16::to_le_bytes));
        wr(&join(&drive, r"XboxGames\Forza Horizon 5\Content\MicrosoftGame.config"), &cfg);
        mk(r"drive\XboxGames\GameSave");

        let mut labels = vec![];
        let games = Scanner { reg: &reg, drives: vec![drive], programdata: pd }.scan(&HashSet::new(), |l| labels.push(l.to_string()));
        let names: Vec<&str> = games.iter().map(|g| &g.name[..]).collect();
        assert_eq!(names, ["Apex Legends", "Assassin's Creed Mirage", "Counter-Strike 2", "Fortnite", "Forza Horizon 5", "Marvel Rivals",
                           "Overwatch", "The Witcher 3: Wild Hunt", "VALORANT"]);
        let mr = &games[5];
        assert!(mr.platforms == ["Steam", "Epic Games"] && mr.dirs.len() == 2);
        assert_eq!(steam_appid(mr).as_deref(), Some("2767030"));
        assert_eq!(labels, ["Steam", "Epic Games", "GOG", "Battle.net", "Riot Games", "Xbox", "EA", "Ubisoft"]);
    }

    #[test]
    fn old_libraries_and_renames() {
        let t = tempfile::tempdir().unwrap();
        let f = t.path().join("g.json");
        write_json(&f, &json!([{"name":"Old","path":"C:/Games/Old","platform":"Steam + Epic Games","exe_path":"C:/Games/Old/old.exe","alt_paths":["D:/Old2","D:/Old2/x.exe"]}]));
        let g = &load_games(&f).unwrap()[0];
        assert!(g.platforms == ["Steam", "Epic Games"] && g.dirs.len() == 2 && g.exes.len() == 2, "{g:?}");
        write_json(&f, &json!({"version": 2, "games": [
            {"name": "Overwatch 2", "platforms": ["Battle.net"], "dirs": ["C:/bn/Overwatch"], "exes": [], "manual": false},
            {"name": "Overwatch", "platforms": ["Steam"], "dirs": ["C:/st/Overwatch"], "exes": [], "manual": false},
            {"name": "Minecraft Launcher", "platforms": ["Xbox"], "dirs": ["C:\\XboxGames\\Minecraft Launcher\\Content"], "exes": []}]}));
        let l = load_games(&f).unwrap();
        assert!(l.len() == 2 && l[0].dirs.len() == 2 && l[0].platforms.len() == 2 && l[1].name == "Minecraft" && l[1].dirs.is_empty(), "{l:?}");
        assert!(!is_specific_dir("C:\\") && !is_specific_dir(&home().to_string_lossy()) && !is_specific_dir("C:\\Program Files") && is_specific_dir("C:\\Games\\Hades"));
        let mc = |n: &str, d: Option<&str>| (n.to_string(), "Xbox", d.map(String::from), None);
        let raw = [mc("Minecraft Launcher", Some(r"C:\XboxGames\Minecraft Launcher\Content")),
                   mc("Minecraft for Windows", Some(r"C:\XboxGames\Minecraft for Windows\Content")), mc("Minecraft: Java Edition", None)];
        let m = merge_games(&raw, &HashSet::new());
        assert!(m.len() == 1 && m[0].name == "Minecraft" && m[0].dirs == [r"C:\XboxGames\Minecraft for Windows\Content"], "{m:?}");
        let m = merge_games(&raw[..1], &HashSet::new());
        assert!(m.len() == 1 && m[0].dirs.is_empty()); // just the launcher: still listed, no folders
    }
}
