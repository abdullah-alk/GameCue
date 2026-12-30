//! Watches running processes. Only *new* processes are inspected each tick, so the loop costs
//! almost nothing even when it runs all day.
use crate::scan::Game;
use crate::util::*;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

const INTERVAL: Duration = Duration::from_secs(3);
const GRACE: f64 = 6.0; // seconds a game must be gone before we call it closed
const FOCUS_SWITCH: f64 = 15.0; // seconds another running game must stay focused before we switch to it
const FLUSH_EVERY: u64 = 100; // re-inspect every process every 5 minutes (handles PID reuse)

/// Popular games detected by their process name even if they were never scanned.
pub const KNOWN_EXES: [(&str, &str); 55] = [
    ("marvel-win64-shipping.exe", "Marvel Rivals"),
    ("marvelrivals-win64-shipping.exe", "Marvel Rivals"),
    ("valorant-win64-shipping.exe", "VALORANT"),
    ("fortniteclient-win64-shipping.exe", "Fortnite"),
    ("league of legends.exe", "League of Legends"),
    ("cs2.exe", "Counter-Strike"),
    ("dota2.exe", "Dota 2"),
    ("r5apex.exe", "Apex Legends"),
    ("r5apex_dx12.exe", "Apex Legends"),
    ("overwatch.exe", "Overwatch"),
    ("gta5.exe", "Grand Theft Auto V"),
    ("gta5_enhanced.exe", "Grand Theft Auto V"),
    ("rdr2.exe", "Red Dead Redemption 2"),
    ("rocketleague.exe", "Rocket League"),
    ("robloxplayerbeta.exe", "Roblox"),
    ("minecraft.windows.exe", "Minecraft"),
    ("eldenring.exe", "ELDEN RING"),
    ("nightreign.exe", "ELDEN RING NIGHTREIGN"),
    ("destiny2.exe", "Destiny 2"),
    ("tslgame.exe", "PUBG: BATTLEGROUNDS"),
    ("rainbowsix.exe", "Tom Clancy's Rainbow Six Siege"),
    ("rainbowsix_vulkan.exe", "Tom Clancy's Rainbow Six Siege"),
    ("project8.exe", "Deadlock"),
    ("wow.exe", "World of Warcraft"),
    ("hearthstone.exe", "Hearthstone"),
    ("diablo iv.exe", "Diablo IV"),
    ("sc2_x64.exe", "StarCraft II"),
    ("cyberpunk2077.exe", "Cyberpunk 2077"),
    ("witcher3.exe", "The Witcher 3: Wild Hunt"),
    ("rustclient.exe", "Rust"),
    ("deadbydaylight-win64-shipping.exe", "Dead by Daylight"),
    ("escapefromtarkov.exe", "Escape from Tarkov"),
    ("bg3.exe", "Baldur's Gate 3"),
    ("bg3_dx11.exe", "Baldur's Gate 3"),
    ("helldivers2.exe", "HELLDIVERS 2"),
    ("palworld-win64-shipping.exe", "Palworld"),
    ("genshinimpact.exe", "Genshin Impact"),
    ("starrail.exe", "Honkai: Star Rail"),
    ("zenlesszonezero.exe", "Zenless Zone Zero"),
    ("warframe.x64.exe", "Warframe"),
    ("fallguys_client_game.exe", "Fall Guys"),
    ("among us.exe", "Among Us"),
    ("phasmophobia.exe", "Phasmophobia"),
    ("lethal company.exe", "Lethal Company"),
    ("terraria.exe", "Terraria"),
    ("stardew valley.exe", "Stardew Valley"),
    ("lostark.exe", "Lost Ark"),
    ("huntgame.exe", "Hunt: Showdown 1896"),
    ("sotgame.exe", "Sea of Thieves"),
    ("osu!.exe", "osu!"),
    ("vrchat.exe", "VRChat"),
    ("narakabladepoint.exe", "NARAKA: BLADEPOINT"),
    ("monsterhunterwilds.exe", "Monster Hunter Wilds"),
    ("brawlhalla.exe", "Brawlhalla"),
    ("eurotrucks2.exe", "Euro Truck Simulator 2"),
];

/// Launchers, installers, crash reporters and other helpers that sit in game folders.
pub fn ignored_exe(name: &str) -> bool {
    re!(concat!(r"(?i)^unins|uninstall|crash(report|handler|pad|sender|_?reporter)|bugreport|errorreport|^setup|installer|redist|prereq|",
        r"dxsetup|launcher|updater|patcher|webhelper|easyanticheat|battleye|^beservice|cefprocess|cefsharp|webview|dotnet")).is_match(name)
}

/// What the monitor asks Windows (a trait so tests can fake it).
pub trait Sys: Send {
    fn pids(&self) -> Vec<u32>;
    fn exe(&self, pid: u32) -> Option<String>;
    fn titles(&self, pids: &HashSet<u32>) -> Vec<(u32, String)>;
    fn foreground(&self) -> Option<u32>;
}

pub struct Win;
impl Sys for Win {
    fn pids(&self) -> Vec<u32> {
        use windows_sys::Win32::System::ProcessStatus::K32EnumProcesses;
        let mut v = vec![0u32; 2048];
        loop {
            let mut got = 0;
            if unsafe { K32EnumProcesses(v.as_mut_ptr(), (v.len() * 4) as u32, &mut got) } == 0 { return vec![] }
            let n = got as usize / 4;
            if n < v.len() { v.truncate(n); return v }
            v = vec![0; v.len() * 2];
        }
    }
    fn exe(&self, pid: u32) -> Option<String> {
        use windows_sys::Win32::{Foundation::CloseHandle, System::Threading::*};
        if pid == 0 || pid == 4 { return None }
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() { return None }
            let (mut buf, mut n) = ([0u16; 1024], 1024u32);
            let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut n);
            CloseHandle(h);
            (ok != 0).then(|| String::from_utf16_lossy(&buf[..n as usize]))
        }
    }
    fn titles(&self, pids: &HashSet<u32>) -> Vec<(u32, String)> {
        use windows_sys::Win32::{Foundation::{HWND, LPARAM}, UI::WindowsAndMessaging::*};
        struct Ctx<'a>(&'a HashSet<u32>, Vec<(u32, String)>);
        unsafe extern "system" fn each(h: HWND, l: LPARAM) -> i32 {
            unsafe {
                let c = &mut *(l as *mut Ctx);
                let mut pid = 0;
                if IsWindowVisible(h) != 0 && GetWindowThreadProcessId(h, &mut pid) != 0 && c.0.contains(&pid) {
                    let mut buf = [0u16; 512];
                    let n = GetWindowTextW(h, buf.as_mut_ptr(), 512);
                    if n > 0 { c.1.push((pid, String::from_utf16_lossy(&buf[..n as usize]))) }
                }
                1
            }
        }
        let mut c = Ctx(pids, vec![]);
        unsafe { EnumWindows(Some(each), &mut c as *mut Ctx as LPARAM) };
        c.1
    }
    /// The window you're using right now.
    fn foreground(&self) -> Option<u32> {
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
        let mut pid = 0;
        unsafe {
            let h = GetForegroundWindow();
            if !h.is_null() { GetWindowThreadProcessId(h, &mut pid); }
        }
        (pid != 0).then_some(pid)
    }
}

/// Run the calling thread with the lowest CPU, disk and memory priority, so a scan never competes
/// with your game or OBS.
pub fn background_priority() {
    use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN};
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) };
}

#[derive(Debug, Clone, PartialEq)]
pub enum Seen {
    Running(Vec<String>),
    /// `launched`: this game wasn't "the" game yet since it started. Only then is its category (and
    /// profile) set no matter what; switching back to a game you already played is not.
    Game { game: Option<String>, prev: Option<String>, launched: bool },
}

#[derive(Default)]
struct State {
    dirs: Vec<(String, String)>,
    exes: HashMap<String, String>,
    known: HashMap<&'static str, String>,
    minecraft: Option<String>, // library name for Minecraft, None when it's hidden
    pid_game: HashMap<u32, Option<String>>,
    java: HashSet<u32>, // Java processes whose window hasn't said "Minecraft" (yet)
    seen_exe: HashMap<String, String>,
    running: Vec<(String, f64)>, // game, first seen (oldest first)
    current: Option<String>,
    empty_since: Option<f64>,
    last_names: Option<Vec<String>>,
    focus: Option<(String, f64)>, // another game you're focused on, since when
    had_turn: HashSet<String>,    // running games that have already been "the" game since they started
}

impl State {
    fn matches(&self, exe: &str) -> Option<String> {
        let n = npath(exe);
        let base = basename(exe).to_lowercase();
        if let Some(g) = self.exes.get(&n) { return Some(g.clone()) }
        if ignored_exe(&base) { return None }
        self.dirs.iter().find(|(p, _)| n.starts_with(p)).map(|x| x.1.clone()).or_else(|| self.known.get(&base[..]).cloned())
    }

    fn tick(&mut self, sys: &dyn Sys, flush: bool, now: f64) -> Vec<Seen> {
        if flush { self.pid_game.clear(); self.java.clear() }
        let pids = sys.pids();
        let alive: HashSet<u32> = pids.iter().copied().collect();
        self.pid_game.retain(|p, _| alive.contains(p));
        self.java.retain(|p| alive.contains(p));
        for pid in pids {
            if self.pid_game.contains_key(&pid) { continue }
            let exe = sys.exe(pid);
            let game = exe.as_deref().and_then(|e| self.matches(e));
            if let Some(e) = exe {
                let low = e.to_lowercase();
                match &game {
                    Some(g) if low.ends_with(".exe") => { self.seen_exe.entry(g.clone()).or_insert(e); }
                    None if matches!(basename(&low), "javaw.exe" | "java.exe") => { self.java.insert(pid); }
                    _ => {}
                }
            }
            self.pid_game.insert(pid, game);
        }
        if let Some(mc) = self.minecraft.clone().filter(|_| !self.java.is_empty()) {
            // Java's window can show up long after the process starts: look again every tick
            for (pid, title) in sys.titles(&self.java) {
                if is_minecraft_title(&title) { self.pid_game.insert(pid, Some(mc.clone())); self.java.remove(&pid); }
            }
        }
        let mut names: Vec<String> = self.pid_game.values().flatten().cloned().collect();
        names.sort();
        names.dedup();
        let focused = sys.foreground().and_then(|p| self.pid_game.get(&p).cloned().flatten());
        self.running.retain(|r| names.contains(&r.0));
        for n in &names { if !self.is_running(n) { self.running.push((n.clone(), now)) } }
        let running = &self.running;
        self.had_turn.retain(|g| running.iter().any(|r| r.0 == *g)); // a game that closed starts fresh next time

        let target = if !self.running.is_empty() {
            self.empty_since = None;
            Some(self.pick(focused, now))
        } else if self.current.is_some() && now - *self.empty_since.get_or_insert(now) < GRACE {
            self.current.clone()
        } else {
            None
        };
        if target.is_none() || self.running.len() < 2 { self.focus = None }

        let mut out = vec![];
        if self.last_names.as_ref() != Some(&names) {
            self.last_names = Some(names.clone());
            out.push(Seen::Running(names));
        }
        if target != self.current {
            let launched = target.as_ref().is_some_and(|t| self.had_turn.insert(t.clone()));
            out.push(Seen::Game { game: target.clone(), prev: std::mem::replace(&mut self.current, target), launched });
        }
        out
    }

    fn is_running(&self, g: &str) -> bool { self.running.iter().any(|r| r.0 == g) }

    /// Which running game is "the" game. `focused` is the game whose window has focus (None when it's
    /// OBS, Discord, a browser...).
    fn pick(&mut self, focused: Option<String>, now: f64) -> String {
        if self.running.len() == 1 { return self.running[0].0.clone() }
        let Some(cur) = self.current.clone().filter(|c| self.is_running(c)) else { // nothing yet, or the current game just closed
            self.focus = None;
            return focused.filter(|f| self.is_running(f)).unwrap_or_else(|| {
                let newest = self.running.iter().map(|r| r.1).fold(f64::MIN, f64::max);
                self.running.iter().find(|r| r.1 == newest).unwrap().0.clone()
            });
        };
        let Some(f) = focused.filter(|f| *f != cur) else { self.focus = None; return cur }; // a non-game window or the current game: keep it
        if self.focus.as_ref().is_none_or(|x| x.0 != f) { self.focus = Some((f.clone(), now)) } // another game got focus: start the clock
        if now - self.focus.as_ref().unwrap().1 >= FOCUS_SWITCH { self.focus = None; return f }
        cur
    }
}

/// Java Edition's game window ("Minecraft 1.21", "Minecraft* 1.20.1 - Singleplayer"), not the server or a launcher.
fn is_minecraft_title(t: &str) -> bool {
    let low = t.trim().to_lowercase();
    let Some(rest) = low.strip_prefix("minecraft") else { return false };
    let word = rest.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, ':' | '*' | '-'));
    !low.contains("launcher") && !word.starts_with("server") && (rest.is_empty() || rest.starts_with(|c: char| c.is_whitespace() || matches!(c, ':' | '*')))
}

#[derive(Default)]
pub struct Monitor { state: Mutex<State>, run: Mutex<u64>, wake: Condvar }

impl Monitor {
    pub fn set_games(&self, games: &[Game], excluded: &HashSet<String>) {
        let mut dirs: Vec<(String, String)> = games.iter()
            .flat_map(|g| g.dirs.iter().map(|d| (npath(d).trim_end_matches('\\').to_string() + "\\", g.name.clone()))).collect();
        dirs.sort_by_key(|d| std::cmp::Reverse(d.0.len()));
        let library: HashMap<String, &String> = games.iter().map(|g| (name_key(&g.name), &g.name)).collect();
        let named = |title: &str| {
            let k = name_key(title);
            (!excluded.contains(&k)).then(|| library.get(&k).map_or(title.to_string(), |n| n.to_string()))
        };
        let mut s = lock(&self.state);
        s.exes = games.iter().flat_map(|g| g.exes.iter().map(|e| (npath(e), g.name.clone()))).collect();
        s.known = KNOWN_EXES.iter().filter_map(|(e, t)| Some((*e, named(t)?))).collect();
        s.minecraft = named("Minecraft");
        s.dirs = dirs;
        s.pid_game.clear();
        s.java.clear();
    }

    pub fn current(&self) -> Option<String> { lock(&self.state).current.clone() }
    pub fn seen_exe(&self, game: &str) -> Option<String> { lock(&self.state).seen_exe.get(game).cloned() }

    pub fn start(self: &Arc<Self>, post: impl Fn(Seen) + Send + 'static) {
        let me = self.clone();
        let mine = { let mut r = lock(&self.run); *r += 1; *r };
        spawn(move || {
            let mut tick = 0;
            loop {
                let run = lock(&me.run);
                if *run != mine { return }
                drop(run);
                let out = lock(&me.state).tick(&Win, tick > 0 && tick % FLUSH_EVERY == 0, now());
                out.into_iter().for_each(&post);
                tick += 1;
                let run = lock(&me.run);
                if *run != mine { return }
                drop(me.wake.wait_timeout(run, INTERVAL));
            }
        });
    }

    pub fn stop(&self) {
        *lock(&self.run) += 1;
        self.wake.notify_all();
        let mut s = lock(&self.state);
        s.pid_game.clear(); s.java.clear(); s.running.clear(); s.had_turn.clear();
        s.last_names = None; s.focus = None; s.current = None; s.empty_since = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Fake { procs: Vec<(u32, &'static str)>, titles: Vec<(u32, &'static str)>, fg: Option<u32> }
    impl Sys for Fake {
        fn pids(&self) -> Vec<u32> { self.procs.iter().map(|p| p.0).collect() }
        fn exe(&self, pid: u32) -> Option<String> { self.procs.iter().find(|p| p.0 == pid).map(|p| p.1.into()) }
        fn titles(&self, pids: &HashSet<u32>) -> Vec<(u32, String)> {
            self.titles.iter().filter(|t| pids.contains(&t.0)).map(|t| (t.0, t.1.into())).collect()
        }
        fn foreground(&self) -> Option<u32> { self.fg }
    }

    fn state() -> (Monitor, Vec<Game>) {
        let games: Vec<Game> = ["Hades", "Celeste"].iter()
            .map(|n| Game { name: n.to_string(), dirs: vec![format!("C:\\G\\{n}")], ..Default::default() }).collect();
        let m = Monitor::default();
        m.set_games(&games, &HashSet::new());
        (m, games)
    }
    fn game(out: &[Seen]) -> Option<(Option<&str>, bool)> {
        out.iter().find_map(|s| match s { Seen::Game { game, launched, .. } => Some((game.as_deref(), *launched)), _ => None })
    }

    #[test]
    fn matching() {
        let (m, games) = state();
        let hit = |e: &str| lock(&m.state).matches(e);
        assert_eq!(hit("C:\\g\\hades\\x64\\Hades.exe").as_deref(), Some("Hades"));
        assert_eq!(hit("C:\\G\\Hades\\Hades_Launcher.exe"), None);
        assert_eq!(hit("C:\\G\\Hades\\UnityCrashHandler64.exe"), None);
        assert_eq!(hit("C:\\G\\Hades2\\Hades2.exe"), None);
        assert_eq!(hit("D:\\x\\VALORANT-Win64-Shipping.exe").as_deref(), Some("VALORANT")); // known exe, unscanned location
        m.set_games(&games, &HashSet::from(["rust".to_string()]));
        assert_eq!(lock(&m.state).matches("D:\\Rust\\RustClient.exe"), None); // hidden games aren't detected by exe either
    }

    #[test]
    fn launches_focus_and_closing() {
        let (m, _) = state();
        let s = &mut *lock(&m.state);
        let (h, c) = ((10, "C:\\G\\Hades\\Hades.exe"), (11, "C:\\G\\Celeste\\Celeste.exe"));
        let mut f = Fake { procs: vec![h], ..Default::default() };
        assert_eq!(game(&s.tick(&f, false, 0.0)), Some((Some("Hades"), true)));
        f.procs.push(c);
        f.fg = Some(11);
        assert_eq!(game(&s.tick(&f, false, 3.0)), None); // a second game must stay focused for a while
        assert_eq!(game(&s.tick(&f, false, 17.0)), None);
        assert_eq!(game(&s.tick(&f, false, 18.0)), Some((Some("Celeste"), true)));
        f.fg = Some(10);
        s.tick(&f, false, 20.0);
        assert_eq!(game(&s.tick(&f, false, 35.0)), Some((Some("Hades"), false))); // back to a game you already played
        f.procs = vec![c];
        assert_eq!(game(&s.tick(&f, false, 40.0)), Some((Some("Celeste"), false)));
        f.procs.clear();
        assert_eq!(game(&s.tick(&f, false, 50.0)), None); // the grace period
        assert_eq!(game(&s.tick(&f, false, 55.0)), None);
        assert_eq!(game(&s.tick(&f, false, 56.0)), Some((None, false)));
        f.procs = vec![h];
        assert_eq!(game(&s.tick(&f, false, 60.0)), Some((Some("Hades"), true))); // closed and opened again: a new launch
    }

    #[test]
    fn java_minecraft() {
        let (m, _) = state();
        let s = &mut *lock(&m.state);
        let mut f = Fake { procs: vec![(5, "C:\\java\\javaw.exe")], ..Default::default() };
        assert_eq!(game(&s.tick(&f, false, 0.0)), None);
        f.titles = vec![(5, "Minecraft* 1.20.1 - Singleplayer")];
        assert_eq!(game(&s.tick(&f, false, 3.0)), Some((Some("Minecraft"), true)));
        for (t, ok) in [("Minecraft 1.21", true), ("Minecraft", true), ("Minecraft server", false), ("Minecraft Launcher", false),
                        ("Minecraft: Server", false), ("MinecraftX", false), ("IntelliJ", false)] {
            assert_eq!(is_minecraft_title(t), ok, "{t}");
        }
    }
}
