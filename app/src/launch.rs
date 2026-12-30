//! Starting a game: through its own launcher when there is one (so sign-in, DRM and updates work), otherwise
//! its exe. Only links and exes built from local launcher data.
use crate::monitor::ignored_exe;
use crate::scan::*;
use crate::util::*;
use std::path::Path;

const SCHEMES: [&str; 3] = ["steam://rungameid/", "com.epicgames.launcher://apps/", "uplay://launch/"];

/// Best guess at the game's main executable.
pub fn find_main_exe(game: &Game) -> Option<String> {
    if let Some(e) = game.exes.iter().find(|e| is_file(e) && !ignored_exe(basename(e))) { return Some(e.clone()) }
    let gk = name_key(&game.name);
    let mut best: Option<(f64, String)> = None;
    for d in &game.dirs {
        let mut seen = 0;
        let mut todo = vec![(d.clone(), 0)];
        while let Some((dir, depth)) = todo.pop().filter(|_| seen <= 400) {
            for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                let Ok(name) = e.file_name().into_string() else { continue };
                let (low, path) = (name.to_lowercase(), join(&dir, &name));
                let Ok(kind) = e.file_type() else { continue };
                if kind.is_dir() {
                    let skip = ["redist", "_commonredist", "redistributables", "directx", "vcredist", "dotnet", "support", "installers",
                                "easyanticheat", "battleye", "engine", "__installer", "_installer", "prereqs"];
                    if depth < 4 && !skip.contains(&&low[..]) { todo.push((path, depth + 1)) }
                } else if low.ends_with(".exe") && !ignored_exe(&name) {
                    seen += 1;
                    let stem = name_key(&low[..low.len() - 4].replace("-win64-shipping", ""));
                    let size = e.metadata().map(|m| m.len()).unwrap_or(0) as f64;
                    let score = (size / 1e6).min(60.0) + if !stem.is_empty() && (gk.contains(&stem) || stem.contains(&gk)) { 100.0 } else { 0.0 }
                        + if low.contains("shipping") { 25.0 } else { 0.0 } - depth as f64 * 3.0;
                    if best.as_ref().is_none_or(|b| score > b.0) { best = Some((score, path)) }
                }
            }
        }
    }
    best.map(|b| b.1)
}

fn in_dirs(path: &str, dirs: &[String]) -> bool {
    let n = npath(path);
    dirs.iter().any(|d| { let d = npath(d); n == d || n.starts_with(&(d.trim_end_matches('\\').to_string() + "\\")) })
}

fn epic_uri(game: &Game, pd: &str) -> Option<String> {
    let base = join(pd, r"Epic\EpicGamesLauncher\Data\Manifests");
    let q = |s: &str| url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>().replace('+', "%20");
    listdir(&base).iter().filter(|f| f.to_lowercase().ends_with(".item")).find_map(|f| {
        let d = read_json(Path::new(&join(&base, f)))?;
        let loc = d.s("InstallLocation").trim_end_matches(['\\', '/']);
        if loc.is_empty() || d.s("AppName").is_empty() || !in_dirs(loc, &game.dirs) { return None }
        let (ns, item, app) = (q(d.s("CatalogNamespace")), q(d.s("CatalogItemId")), q(d.s("AppName")));
        let id = if ns.is_empty() || item.is_empty() { app } else { format!("{ns}%3A{item}%3A{app}") };
        Some(format!("com.epicgames.launcher://apps/{id}?action=launch&silent=true"))
    })
}

fn riot_client(pd: &str) -> Option<String> {
    let d = read_json(Path::new(&join(pd, r"Riot Games\RiotClientInstalls.json")))?;
    ["rc_default", "rc_live"].iter().map(|k| d.s(k)).find(|p| p.to_lowercase().ends_with(".exe") && is_file(p)).map(normpath)
}

fn battlenet_exe(reg: &dyn Reg) -> Option<String> {
    let key = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\Battle.net";
    let x86 = std::env::var("ProgramFiles(x86)").unwrap_or_else(|_| r"C:\Program Files (x86)".into());
    [Hive::Lm32, Hive::Lm64, Hive::Cu].iter().filter_map(|h| reg.value(*h, key, "InstallLocation"))
        .map(|p| p.trim().trim_matches('"').to_string()).chain([join(&x86, "Battle.net")]).filter(|p| !p.is_empty())
        .map(|p| join(&p, "Battle.net.exe")).find(|p| is_file(p))
}

fn ubisoft_uri(game: &Game, reg: &dyn Reg) -> Option<String> {
    let base = r"SOFTWARE\Ubisoft\Launcher\Installs";
    reg.subkeys(Hive::Lm32, base).into_iter().find(|sub| {
        sub.chars().all(|c| c.is_ascii_digit())
            && reg.value(Hive::Lm32, &format!("{base}\\{sub}"), "InstallDir").is_some_and(|d| !d.is_empty() && in_dirs(&d, &game.dirs))
    }).map(|sub| format!("uplay://launch/{sub}/0"))
}

enum Way { Uri(String), Launcher(String, String), Exe(String) }

/// Ways to start `game`, best first.
fn ways(game: &Game, reg: &dyn Reg, pd: &str) -> Vec<Way> {
    let on = |p: &str| game.platforms.iter().any(|x| x == p);
    let mut out = vec![];
    if on("Steam") { out.extend(steam_appid(game).filter(|a| a.chars().all(|c| c.is_ascii_digit())).map(|a| Way::Uri(format!("steam://rungameid/{a}")))) }
    if on("Epic Games") { out.extend(epic_uri(game, pd).map(Way::Uri)) }
    let riot = match game.name.as_str() { "VALORANT" => "valorant", "League of Legends" => "league_of_legends", "Legends of Runeterra" => "bacon", _ => "" };
    if on("Riot Games") && !riot.is_empty() {
        out.extend(riot_client(pd).map(|c| Way::Launcher(c, format!("--launch-product={riot} --launch-patchline=live"))));
    }
    let bnet = match game.name.as_str() {
        "Overwatch" => "Pro", "World of Warcraft" => "WoW", "Diablo IV" => "Fen", "Diablo III" => "D3", "Hearthstone" => "WTCG", "StarCraft II" => "S2",
        "StarCraft" => "S1", "Heroes of the Storm" => "Hero", "Diablo II: Resurrected" => "OSI", "Warcraft III: Reforged" => "W3", _ => "",
    };
    if on("Battle.net") && !bnet.is_empty() { out.extend(battlenet_exe(reg).map(|b| Way::Launcher(b, format!("--exec=\"launch {bnet}\"")))) }
    if on("Ubisoft") { out.extend(ubisoft_uri(game, reg).map(Way::Uri)) }
    if on("Xbox") { out.extend(game.dirs.iter().map(|d| join(d, "gamelaunchhelper.exe")).filter(|h| is_file(h)).map(Way::Exe)) } // PC Game Pass titles start through their helper
    out.extend(find_main_exe(game).map(Way::Exe));
    out
}

/// Runs one way, if it's allowed: a known launcher link, a launcher's exe, or an exe that belongs to the game.
fn try_way(game: &Game, way: Way, open: &mut dyn FnMut(&str, &str, &str) -> bool) -> bool {
    match way {
        Way::Uri(u) => SCHEMES.iter().any(|s| u.starts_with(s)) && open(&u, "", ""),
        Way::Launcher(p, args) => is_file(&p) && open(&p, &args, dirname(&p)),
        Way::Exe(p) => p.to_lowercase().ends_with(".exe") && is_file(&p)
            && (in_dirs(&p, &game.dirs) || game.exes.iter().any(|e| npath(e) == npath(&p))) && open(&p, "", dirname(&p)),
    }
}

pub fn launch_game(game: &Game) -> bool {
    ways(game, &WinReg, &programdata()).into_iter().any(|w| try_way(game, w, &mut |t, a, c| shell_open(t, a, c)))
}

#[cfg(test)]
mod tests {
    use super::*;
    struct NoReg;
    impl Reg for NoReg {
        fn value(&self, _: Hive, _: &str, _: &str) -> Option<String> { None }
        fn subkeys(&self, _: Hive, _: &str) -> Vec<String> { vec![] }
    }

    #[test]
    fn every_launcher_and_nothing_else() {
        let t = tempfile::tempdir().unwrap();
        let t = t.path().to_str().unwrap().to_string();
        let mk = |p: &str| { let d = join(&t, p); std::fs::create_dir_all(&d).unwrap(); d };
        let wr = |p: String, b: &[u8]| { std::fs::create_dir_all(dirname(&p)).unwrap(); std::fs::write(&p, b).unwrap(); p };
        let pd = mk("ProgramData");
        let run = |g: &Game, fail: &str| {
            let mut opened = None;
            let ok = ways(g, &NoReg, &pd).into_iter().any(|w| try_way(g, w, &mut |t, a, _| {
                if !fail.is_empty() && t.starts_with(fail) { return false }
                opened = Some((t.to_string(), a.to_string()));
                true
            }));
            assert_eq!(ok, opened.is_some());
            opened
        };
        let game = |n: &str, p: &str, dirs: &[&str]| Game { name: n.into(), platforms: vec![p.into()], dirs: dirs.iter().map(|d| d.to_string()).collect(), ..Default::default() };
        wr(join(&t, r"Steam\steamapps\appmanifest_1145360.acf"), b"\"AppState\"\n{\n \"appid\" \"1145360\"\n \"installdir\" \"Hades\"\n}");
        let hades = mk(r"Steam\steamapps\common\Hades");
        assert_eq!(run(&game("Hades", "Steam", &[&hades]), "").unwrap().0, "steam://rungameid/1145360");
        let fnd = mk(r"Epic\Fortnite");
        let item = serde_json::json!({"InstallLocation": fnd, "AppName": "Fortnite", "CatalogNamespace": "fn", "CatalogItemId": "4fe7"}).to_string();
        wr(join(&pd, r"Epic\EpicGamesLauncher\Data\Manifests\a.item"), item.as_bytes());
        assert_eq!(run(&game("Fortnite", "Epic Games", &[&fnd]), "").unwrap().0, "com.epicgames.launcher://apps/fn%3A4fe7%3AFortnite?action=launch&silent=true");
        let rc = wr(join(&t, r"Riot Client\RiotClientServices.exe"), b"x");
        wr(join(&pd, r"Riot Games\RiotClientInstalls.json"), serde_json::json!({"rc_default": rc}).to_string().as_bytes());
        assert_eq!(run(&game("VALORANT", "Riot Games", &[&mk("VALORANT")]), ""), Some((rc, "--launch-product=valorant --launch-patchline=live".into())));
        let content = mk(r"XboxGames\Forza\Content");
        let helper = wr(join(&content, "gamelaunchhelper.exe"), b"x");
        assert_eq!(run(&game("Forza Horizon 5", "Xbox", &[&content]), "").unwrap().0, helper);
        let cel = mk("Celeste");
        let main = wr(join(&cel, "Celeste.exe"), &[0; 1000]);
        wr(join(&cel, "UnityCrashHandler64.exe"), &[0; 9000]); // never the crash handler
        assert_eq!(run(&game("Celeste", "Other", &[&cel]), "").unwrap().0, main);
        assert_eq!(run(&game("Hades", "Steam", &[&hades, &cel]), "steam://").unwrap().0, main); // Steam refuses: the next way
        assert_eq!(run(&game("Ghost", "Steam", &[&mk("Empty")]), ""), None);
        let evil = wr(join(&t, r"Elsewhere\evil.exe"), b"x");
        let g = game("Celeste", "Other", &[&cel]);
        for w in [Way::Exe(evil), Way::Uri("file:///C:/evil.exe".into()), Way::Uri("javascript:alert(1)".into())] {
            assert!(!try_way(&g, w, &mut |_, _, _| panic!("must never run")));
        }
    }
}
