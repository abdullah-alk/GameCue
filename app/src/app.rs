//! The app itself: one logic thread owns all of its state. Everything else (the window, the monitor, the
//! platforms' threads) sends it small jobs, and it sends the window a fresh snapshot right after.
use crate::art::ArtStore;
use crate::chat::{self, Out, Stop};
use crate::monitor::{Monitor, Seen, background_priority};
use crate::platform::{self, Kind, Platform, StreamInfo};
use crate::scan::{self, Game, Scanner};
use crate::util::*;
use crate::worker::{Note, Request, Worker};
use crate::{launch, update};
use serde_json::{Map, Value as V, json};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

/// What the logic needs from the window, the tray and Windows.
pub trait Host: Send + Sync {
    /// Send something to the page (nothing happens while the window is closed).
    fn push(&self, kind: &str, data: V);
    fn show(&self);
    /// The window is open and you're using it.
    fn in_front(&self) -> bool;
    fn notify(&self, title: &str, text: &str);
    /// The tray icon's tooltip and its "Game detection" check mark.
    fn tray(&self, tooltip: &str, detection: bool);
    fn open(&self, url: &str);
    fn quit(&self);
}

pub type Job = Box<dyn FnOnce(&mut App) + Send>;
#[derive(Clone)]
pub struct Hub(mpsc::Sender<Job>);
impl Hub {
    pub fn post(&self, f: impl FnOnce(&mut App) + Send + 'static) { let _ = self.0.send(Box::new(f)); }
    pub fn ask<T: Send + 'static>(&self, f: impl FnOnce(&mut App) -> T + Send + 'static) -> Option<T> {
        let (tx, rx) = mpsc::channel();
        self.post(move |a| { let _ = tx.send(f(a)); });
        rx.recv().ok()
    }
}

/// What other threads read directly, so they never wait for the logic thread.
pub struct Shared { pub settings: Mutex<Map<String, V>>, pub games: Mutex<Vec<Game>>, pub chat: Mutex<(u64, VecDeque<V>)> }
const CHAT_KEEP: usize = 300;

struct Link {
    kind: Kind,
    api: Arc<Platform>,
    worker: Arc<Worker>,
    status: V, // the category line: name, at, busy, error, kept
    live_wait: Option<&'static str>,
    cancel: Option<Arc<AtomicBool>>, // a sign-in that's running
    device: V,
    error: Option<&'static str>,
    chat: Option<(Stop, String)>,
    chat_state: &'static str,
    viewers: Option<Stop>,
    follows: Option<Stop>,
    stream: Option<StreamInfo>,
}

type Undo = Box<dyn FnOnce(&mut App) + Send>;

pub struct App {
    hub: Hub,
    host: Arc<dyn Host>,
    http: Http,
    pub shared: Arc<Shared>,
    excluded: BTreeSet<String>,
    profiles: Map<String, V>,
    links: Vec<Link>,
    monitor: Arc<Monitor>,
    art: Arc<ArtStore>,
    running: Vec<String>,
    on_air_since: f64,
    scanning: Option<bool>, // Some(true) = the quiet hourly scan
    scan_label: Option<String>,
    scan_at: f64,
    hidden: HashMap<String, Game>, // hidden this session, so Restore brings it straight back
    events: VecDeque<V>,
    update: Option<V>,
    update_popup: bool,
    update_state: V,
    update_at: f64,
    actions: HashMap<u64, Undo>,
    next_id: u64,
    dirty: bool,
}

fn defaults() -> Map<String, V> {
    let V::Object(m) = json!({"detection": true, "back_to_chatting": true, "notifications": true, "tray_hint_shown": false, "setup_done": false, "view": "grid",
        "live_only": false, "fixed_title": "", "chat": false, "activity": false, "viewers": false, "chat_anim": true, // stream tools: off = never loaded
        "chat_font": 13, "live_box": [400, 380]}) else { unreachable!() }; // the right column's width and the boxes' height on Live
    m
}

fn file(name: &str) -> std::path::PathBuf { APP_DIR.join(name) }

fn load_profiles() -> Map<String, V> {
    let mut out = Map::new();
    for (k, v) in read_json(&file("game_profiles.json")).as_ref().and_then(|d| d["profiles"].as_object()).into_iter().flatten() {
        let tags: Vec<&str> = v.list("tags").iter().filter_map(V::as_str).collect();
        if let Ok(Some(mut p)) = validate_profile(v.s("title"), &tags.join(", ")) {
            let name = current_name(if v.s("name").is_empty() { k } else { v.s("name") });
            p["name"] = name.as_str().into();
            out.insert(name_key(&name), p); // a renamed game's profile moves to its new name
        }
    }
    out
}

const SCAN_EVERY: f64 = 3600.0; // look for newly installed games once an hour
const SCAN_BUSY: f64 = 600.0; // a game is running: try again in 10 minutes instead

/// Starts the logic thread.
pub fn start(host: Arc<dyn Host>) -> (Hub, Arc<Shared>, Arc<ArtStore>) {
    let (tx, rx) = mpsc::channel::<Job>();
    let hub = Hub(tx);
    let mut app = App::new(hub.clone(), host, Arc::new(real_http));
    let out = (hub.clone(), app.shared.clone(), app.art.clone());
    spawn(move || {
        app.startup();
        while let Ok(job) = rx.recv() {
            let mut job = Some(job);
            while let Some(j) = job.take() { // many changes in a row become one push
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| j(&mut app)));
                job = rx.try_recv().ok();
            }
            if std::mem::take(&mut app.dirty) { app.host.push("state", app.snapshot()) }
        }
    });
    spawn(move || loop {
        std::thread::sleep(Duration::from_secs(60));
        hub.post(App::minute);
    });
    out
}

impl App {
    pub fn new(hub: Hub, host: Arc<dyn Host>, http: Http) -> App {
        let mut settings = defaults();
        if let Some(V::Object(m)) = read_json(&file("settings.json")) { settings.extend(m) }
        let excluded: BTreeSet<String> = read_json(&file("excluded_games.json")).unwrap_or(V::Null).list("excluded").iter()
            .filter_map(V::as_str).filter(|n| !launcher_only(n)).map(current_name).collect(); // hiding the launcher never hides the game
        let keys: HashSet<String> = excluded.iter().map(|n| name_key(n)).collect();
        let mut games = scan::load_games(&file("games_cache.json")).unwrap_or_default();
        games.retain(|g| !keys.contains(&name_key(&g.name)));
        let shared = Arc::new(Shared { settings: Mutex::new(settings), games: Mutex::new(games), chat: Default::default() });
        let apis = platform::all(&APP_DIR, &http);
        let h = host.clone();
        let art = ArtStore::new(apis[0].clone(), http.clone(), Box::new(move |kind, key| h.push("art", json!({"kind": kind, "key": key}))));
        let links = apis.into_iter().map(|api| {
            let (kind, s, hub) = (api.kind, shared.clone(), hub.clone());
            let settings = move || { let s = lock(&s.settings); (s["live_only"] == true, s["fixed_title"].as_str().unwrap_or("").to_string()) };
            let worker = Arc::new(Worker::new(api.clone(), Box::new(settings), Box::new(move |n| hub.post(move |a| a.note(kind, n)))));
            Link { kind, api, worker, status: json!({}), live_wait: None, cancel: None, device: V::Null, error: None, chat: None, chat_state: "connecting",
                   viewers: None, follows: None, stream: None }
        }).collect();
        App { hub, host, http, shared, excluded, profiles: load_profiles(), links, monitor: Default::default(), art, running: vec![], on_air_since: 0.0,
              scanning: None, scan_label: None, scan_at: now() + SCAN_EVERY, hidden: HashMap::new(), events: VecDeque::new(),
              update: None, update_popup: false, update_state: json!({}), update_at: now() + update::due_in(), actions: HashMap::new(), next_id: 0, dirty: false }
    }

    fn startup(&mut self) {
        for l in &self.links { l.worker.start() }
        self.update_games();
        if self.on("detection") { self.start_monitor() }
        if !file("games_cache.json").exists() { self.scan(false) }
        for i in 0..self.links.len() { self.read_category(i) }
        self.upkeep();
        self.apply_extras(false);
        self.update_tray();
        // found earlier and not installed yet: "Later" keeps it quiet until the next daily check
        if let Some(u) = update::remembered() { let quiet = update::is_later(); self.update_found(u, !quiet) }
        self.check_updates_if_due();
    }

    fn minute(&mut self) {
        if now() >= self.scan_at { // skipped while you're playing, so it never touches a running game
            let busy = self.scanning.is_some() || !self.running.is_empty();
            if !busy { self.scan(true) }
            self.scan_at = now() + if busy { SCAN_BUSY } else { SCAN_EVERY };
        }
        self.upkeep();
        self.check_updates_if_due();
    }

    fn refresh(&mut self) { self.dirty = true }
    fn on(&self, key: &str) -> bool { lock(&self.shared.settings).get(key).is_some_and(|v| v == true) }
    fn games(&self) -> std::sync::MutexGuard<'_, Vec<Game>> { lock(&self.shared.games) }
    fn game(&self, key: &str) -> Option<Game> { self.games().iter().find(|g| name_key(&g.name) == key).cloned() }
    fn link(&mut self, kind: Kind) -> &mut Link { self.links.iter_mut().find(|l| l.kind == kind).unwrap() }
    fn hidden_keys(&self) -> HashSet<String> { self.excluded.iter().map(|n| name_key(n)).collect() }
    fn update_games(&self) { let g = self.games().clone(); self.monitor.set_games(&g, &self.hidden_keys()) }

    fn toast(&mut self, text: impl Into<String>, kind: &str) { self.host.push("toast", json!({"text": text.into(), "kind": kind})) }
    fn toast_undo(&mut self, text: String, kind: &str, ms: u32, undo: Undo) {
        self.next_id += 1;
        if self.actions.len() > 20 { self.actions.clear() }
        self.actions.insert(self.next_id, undo);
        self.host.push("toast", json!({"text": text, "kind": kind, "ms": ms, "action": "Undo", "id": self.next_id}));
    }
    fn notify(&self, title: &str, text: &str) { if self.on("notifications") && !self.host.in_front() { self.host.notify(title, text) } }
    fn update_tray(&self) {
        let tip = match self.monitor.current() { Some(g) => format!("{APP_NAME} - Playing {g}"), None => format!("{APP_NAME} - No game running") };
        self.host.tray(&tip, self.on("detection"));
    }

    pub fn snapshot(&self) -> V {
        let s = lock(&self.shared.settings).clone();
        let games: Vec<V> = self.games().iter().map(|g| {
            let k = name_key(&g.name);
            json!({"name": g.name, "platforms": if g.platforms.is_empty() { json!(["Other"]) } else { json!(g.platforms) }, "dirs": &g.dirs[..g.dirs.len().min(4)],
                   "playing": self.running.contains(&g.name), "profile": self.profiles.get(&k), "key": k})
        }).collect();
        let mut out = json!({
            "version": shown_version(), "hidden": self.excluded, "current": if s["detection"] == true { self.monitor.current() } else { None },
            "on_air_since": self.on_air_since, "scanning": self.scanning == Some(false), "scan_label": self.scan_label,
            "update": self.update, "update_popup": self.update_popup, "update_state": self.update_state,
            "events": if s["activity"] == true { json!(self.events) } else { json!([]) },
            "setup": {"account": self.links.iter().any(|l| l.api.connected()), "games": !games.is_empty()},
        });
        out["games"] = games.into();
        for l in &self.links {
            let a = l.api.a();
            out[l.kind.key()] = json!({"name": l.kind.name(), "connected": l.api.connected(), "login": a.login, "lost_login": a.lost_login,
                "followers_ok": l.api.can_followers(), "chat_ok": l.api.can_chat(), "checked": a.validated_at, "error": l.error, "device": l.device,
                "category": l.status, "live_wait": if s["live_only"] == true { l.live_wait } else { None },
                "chat_state": l.chat.as_ref().map(|_| l.chat_state),
                "stream": l.stream.as_ref().filter(|_| l.viewers.is_some()).map(|i| json!({"live": i.live, "viewers": i.viewers, "since": i.since}))});
        }
        out["settings"] = V::Object(s);
        out
    }

    // ------------------------------------------------------------ what happens in games
    fn start_monitor(&self) {
        let hub = self.hub.clone();
        self.monitor.start(move |s| hub.post(move |a| a.seen(s)));
    }

    fn seen(&mut self, s: Seen) {
        if !self.on("detection") { return } // it was switched off a moment ago
        match s {
            Seen::Running(names) => {
                for n in names.iter().filter(|n| !self.running.contains(n)) {
                    if let (Some(g), Some(exe)) = (self.game(&name_key(n)), self.monitor.seen_exe(n)) { self.art.note_exe(&g, &exe) }
                }
                self.running = names;
            }
            Seen::Game { game: Some(game), launched, .. } => {
                self.on_air_since = now();
                self.host.push("flash", V::Null);
                self.toast(format!("{game} detected"), "game");
                let on: Vec<&str> = self.links.iter().filter(|l| l.api.connected()).map(|l| l.kind.name()).collect();
                let extra = if on.is_empty() { String::new() } else { format!(", updating your {} category", on.join(" and ")) };
                self.notify(&format!("{game} detected"), &format!("Now playing {game}{extra}."));
                // a new launch always sets the category; going back to a game that was already running only does
                // if you haven't picked another category there yourself
                let profile = if launched { self.profiles.get(&name_key(&game)).cloned().unwrap_or(V::Null) } else { V::Null };
                self.request(Some(game), launched, profile, true);
            }
            Seen::Game { game: None, prev, .. } => {
                self.on_air_since = 0.0;
                if let Some(p) = prev { self.toast(format!("{p} closed"), "info") }
                self.request(None, false, V::Null, self.on("back_to_chatting"));
            }
        }
        self.update_tray();
        self.refresh();
    }

    fn request(&self, game: Option<String>, force: bool, profile: V, category: bool) {
        for l in self.links.iter().filter(|l| l.api.connected()) {
            l.worker.request(Request { game: game.clone(), force, profile: profile.clone(), category });
        }
    }

    /// News from a platform's category worker.
    fn note(&mut self, kind: Kind, n: Note) {
        let live_only = self.on("live_only");
        let l = self.link(kind);
        match n {
            Note::Busy(_) => { l.status["busy"] = true.into(); l.status["error"] = V::Null }
            Note::Category { ok: true, info, .. } => l.status = json!({"name": info, "at": now()}),
            Note::Category { info, .. } => {
                l.status["busy"] = false.into();
                l.status["error"] = info.as_str().into();
                let gone = !l.api.connected();
                self.notify(&format!("Couldn't change your {} category", kind.name()), &info);
                if gone { self.toast(format!("{} sign-in expired, reconnect to continue", kind.name()), "warn"); self.apply_extras(false) }
            }
            Note::Kept { category, .. } => {
                let name = if category.is_empty() { l.status["name"].clone() } else { category.into() };
                l.status = json!({"name": name, "at": now(), "kept": true});
            }
            Note::LiveWait(w) => l.live_wait = w.filter(|_| live_only),
        }
        self.refresh();
    }

    // ------------------------------------------------------------ the library
    fn save_library(&mut self) {
        write_json(&file("excluded_games.json"), &json!({"excluded": self.excluded}));
        scan::save_games(&file("games_cache.json"), &self.games());
        self.update_games();
        self.refresh();
    }

    pub fn scan(&mut self, auto: bool) {
        if let Some(quiet) = self.scanning {
            if quiet && !auto { self.scanning = Some(false); self.scan_label = Some("Scanning…".into()); self.refresh() } // you clicked Scan during a quiet scan: show it
            return;
        }
        self.scanning = Some(auto);
        if !auto { self.scan_label = Some("Scanning…".into()); self.refresh() }
        let (hub, hidden) = (self.hub.clone(), self.hidden_keys());
        spawn(move || {
            if auto { background_priority() }
            let found = Scanner::real().scan(&hidden, |label| {
                let label = format!("Looking for {label} games…");
                hub.post(move |a| if a.scanning == Some(false) { a.scan_label = Some(label); a.refresh() });
            });
            hub.post(move |a| a.finish_scan(found));
        });
    }

    fn finish_scan(&mut self, mut found: Vec<Game>) {
        let auto = self.scanning.take() == Some(true);
        self.scan_label = None;
        let hidden = self.hidden_keys();
        found.retain(|g| !hidden.contains(&name_key(&g.name))); // hidden while the scan ran
        let old = self.games().clone();
        let keys: HashSet<String> = found.iter().map(|g| name_key(&g.name)).collect();
        let new = keys.iter().filter(|k| !old.iter().any(|g| name_key(&g.name) == **k)).count();
        if auto && keys.is_empty() && old.iter().any(|g| !g.manual) { return } // nothing at all: a failed scan, not an empty PC
        found.extend(old.iter().filter(|g| g.manual && !keys.contains(&name_key(&g.name))).cloned()); // keep games you added yourself
        found.sort_by_key(|g| g.name.to_lowercase());
        if auto && found == old { return } // don't touch the file, the list or the monitor
        let n = found.len();
        *self.games() = found;
        self.save_library();
        let news = format!("Found {new} new game{}", if new == 1 { "" } else { "s" });
        if auto { if new > 0 { self.toast(news, "ok") } return }
        if self.setup_done() { return }
        if n == 0 { self.toast("No games found, add one manually", "warn") }
        else if new > 0 && !old.is_empty() { self.toast(news, "ok") }
        else { self.toast(format!("{n} game{} ready", if n == 1 { "" } else { "s" }), "ok") }
    }

    pub fn add_game(&mut self, name: String, folder: String) {
        let k = name_key(&name);
        {
            let mut games = self.games();
            if let Some(g) = games.iter_mut().find(|g| name_key(&g.name) == k) {
                g.add(Some("Other"), Some(&folder), None);
                g.manual = true;
            } else {
                games.push(Game { name: name.clone(), platforms: vec!["Other".into()], dirs: vec![folder], exes: vec![], manual: true });
                games.sort_by_key(|g| g.name.to_lowercase());
            }
        }
        self.excluded.retain(|n| name_key(n) != k);
        self.save_library();
        self.toast(format!("Added {name}"), "ok");
    }

    fn hide(&mut self, g: Game) {
        let at = self.games().iter().position(|x| x.name == g.name).unwrap_or(0);
        self.excluded.insert(g.name.clone());
        self.hidden.insert(name_key(&g.name), g.clone());
        self.games().retain(|x| x.name != g.name);
        self.save_library();
        self.toast_undo(format!("{} hidden", g.name), "info", 5000, Box::new(move |a| {
            a.excluded.remove(&g.name);
            if a.game(&name_key(&g.name)).is_none() { let mut gs = a.games(); let at = at.min(gs.len()); gs.insert(at, g) }
            a.save_library();
        }));
    }

    fn restore(&mut self, name: String) {
        self.excluded.remove(&name);
        let k = name_key(&name);
        match self.hidden.remove(&k).filter(|_| self.game(&k).is_none()) {
            Some(g) => {
                { let mut gs = self.games(); gs.push(g); gs.sort_by_key(|g| g.name.to_lowercase()); }
                self.save_library();
                self.toast(format!("{name} is back"), "ok");
            }
            None => {
                self.save_library();
                self.scan(false); // hidden in an earlier session: the scan finds it again
                self.toast(format!("{name} restored, looking for it…"), "ok");
            }
        }
    }

    /// Start a game from the library (its launcher does the rest; detection picks it up).
    fn play(&mut self, g: Game) {
        if self.running.contains(&g.name) { return self.toast(format!("{} is already running", g.name), "info") }
        self.toast(format!("Starting {}…", g.name), "game");
        let hub = self.hub.clone();
        spawn(move || if !launch::launch_game(&g) {
            hub.post(move |a| a.toast(format!("Couldn't start {}, open it from its launcher", g.name), "error"));
        });
    }

    /// Save (or with None, remove) the stream title and tags used when `game` launches.
    pub fn set_profile(&mut self, g: Game, profile: Option<V>) {
        let k = name_key(&g.name);
        let text = if profile.is_some() { "saved" } else { "cleared" };
        match profile { Some(mut p) => { p["name"] = g.name.as_str().into(); self.profiles.insert(k, p); } None => { self.profiles.remove(&k); } }
        write_json(&file("game_profiles.json"), &json!({"version": 1, "profiles": self.profiles}));
        self.toast(format!("Profile {text} for {}", g.name), "ok");
        self.refresh();
    }

    // ------------------------------------------------------------ settings
    pub fn set(&mut self, key: &str, value: V) {
        let all = {
            let mut s = lock(&self.shared.settings);
            s.insert(key.into(), value);
            V::Object(s.clone())
        };
        write_json(&file("settings.json"), &all);
        match key {
            "chat" | "activity" | "viewers" => self.apply_extras(key == "chat"),
            "live_only" => { // a change that was waiting goes out now (or waits, if turned on)
                if !self.on(key) { self.links.iter_mut().for_each(|l| l.live_wait = None) }
                self.links.iter().for_each(|l| l.worker.wake());
            }
            _ => {}
        }
        self.refresh();
    }

    fn set_detection(&mut self, on: bool, quiet: bool) {
        self.set("detection", on.into());
        if on {
            self.update_games();
            self.start_monitor();
            if !quiet && !self.setup_done() { self.toast("Game detection is on", "ok") }
        } else {
            self.monitor.stop();
            self.running.clear();
            self.on_air_since = 0.0;
            if !quiet { self.toast("Game detection is off", "info") }
        }
        self.update_tray();
    }
    pub fn toggle_detection(&mut self) { self.set_detection(!self.on("detection"), false) }

    fn setup_done(&mut self) -> bool {
        self.refresh();
        let all = self.links.iter().any(|l| l.api.connected()) && !self.games().is_empty() && self.on("detection");
        if !all || self.on("setup_done") { return false }
        self.set("setup_done", true.into());
        self.toast("All set, your category now follows your game", "ok");
        self.host.push("flash", V::Null);
        true
    }

    /// Start or stop the stream tools to match Settings. Off means no thread and no connection.
    fn apply_extras(&mut self, restart_chat: bool) {
        let (chat, activity, viewers) = (self.on("chat"), self.on("activity"), self.on("viewers"));
        for i in 0..self.links.len() {
            let (hub, host, shared, http) = (self.hub.clone(), self.host.clone(), self.shared.clone(), self.http.clone());
            let l = &mut self.links[i];
            let (kind, a, on) = (l.kind, l.api.a(), l.api.connected());
            let post: chat::Post = Arc::new(move |o| incoming(&hub, &*host, &shared, kind, o));
            let want = (chat || activity) && on && !a.login.is_empty();
            if l.chat.as_ref().is_some_and(|c| !want || restart_chat || c.1 != a.login.to_lowercase()) {
                l.chat.take().unwrap().0.stop();
                (post.clone())(Out::Clear(None)); // the other platform's messages stay
            }
            if want && l.chat.is_none() {
                l.chat_state = "connecting";
                l.chat = Some(chat::Chat::start(l.api.clone(), http, chat, post.clone()));
            }
            let (want_v, want_f) = (viewers && on, activity && on && l.api.can_followers());
            if !want_v { if let Some(s) = l.viewers.take() { s.stop(); l.stream = None } }
            else if l.viewers.is_none() { l.viewers = Some(chat::watch_viewers(l.api.clone(), post.clone())) }
            if !want_f { if let Some(s) = l.follows.take() { s.stop() } }
            else if l.follows.is_none() { l.follows = Some(chat::watch_followers(l.api.clone(), post)) }
        }
        if !activity { self.events.clear() }
        self.refresh();
    }

    // ------------------------------------------------------------ chat: plain requests, straight away
    fn chat_work(&self, kind: Kind, call: impl FnOnce(&Platform) -> Result<(), String> + Send + 'static, done: impl FnOnce(&mut App, Result<(), String>) + Send + 'static) {
        let (hub, api) = (self.hub.clone(), self.links.iter().find(|l| l.kind == kind).unwrap().api.clone());
        spawn(move || {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| call(&api))).unwrap_or(Err("Something went wrong, try again".into()));
            hub.post(move |a| done(a, r));
        });
    }

    fn send_chat(&mut self, kind: Kind, text: String) {
        let back = text.clone();
        self.chat_work(kind, move |p| p.send_chat(&text), |a, r| if let Err(e) = r {
            a.toast(e, "error");
            a.host.push("unsent", back.into());
        });
    }

    fn ban(&mut self, kind: Kind, uid: String, name: String, minutes: Option<u32>) {
        let id = uid.clone();
        self.chat_work(kind, move |p| p.ban(&id, minutes), move |a, r| match r {
            Err(e) => a.toast(e, "error"),
            Ok(()) => {
                let what = match minutes { Some(m) => format!("{name} timed out for {m} minutes"), None => format!("{name} banned") };
                a.toast_undo(what, "ok", 8000, Box::new(move |a| a.chat_work(kind, move |p| p.unban(&uid), move |a, r| match r {
                    Ok(()) => a.toast(format!("{name} can chat again"), "ok"),
                    Err(e) => a.toast(e, "error"),
                })));
            }
        });
    }

    // ------------------------------------------------------------ Twitch and Kick
    /// Keeps the sign-ins valid, and learns which permissions were given.
    fn upkeep(&mut self) {
        for l in self.links.iter().filter(|l| l.api.connected() && now() - l.api.a().validated_at > 1800.0) {
            let (api, hub) = (l.api.clone(), self.hub.clone());
            spawn(move || {
                let before = (api.connected(), api.a().scopes);
                api.validate(true);
                if before != (api.connected(), api.a().scopes) { hub.post(|a| a.apply_extras(false)) } else { hub.post(App::refresh) }
            });
        }
    }

    fn read_category(&self, i: usize) {
        let (api, kind, hub) = (self.links[i].api.clone(), self.links[i].kind, self.hub.clone());
        if !api.connected() { return }
        spawn(move || if let Some(c) = api.get_channel().filter(|c| !c.game_name.is_empty()) {
            hub.post(move |a| { let l = a.link(kind); if l.status["name"].is_null() { l.status["name"] = c.game_name.into() } a.refresh() });
        });
    }

    /// Start the sign-in: the platform's own site opens in the browser.
    fn connect(&mut self, kind: Kind) {
        let (hub, host) = (self.hub.clone(), self.host.clone());
        let l = self.link(kind);
        if l.cancel.is_some() { return }
        l.error = None;
        let cancel = Arc::new(AtomicBool::new(false));
        l.cancel = Some(cancel.clone());
        let api = l.api.clone();
        self.host.push("goto", "settings".into());
        self.refresh();
        spawn(move || {
            let res = api.start_sign_in().and_then(|f| {
                if cancel.load(Ordering::Relaxed) { return Err("cancelled") }
                let device = json!({"expires_at": f.expires_at, "uri": f.uri});
                host.open(&f.uri);
                let c = cancel.clone();
                hub.post(move |a| if !c.load(Ordering::Relaxed) { a.link(kind).device = device; a.refresh() });
                api.finish_sign_in(f, &cancel)
            });
            if cancel.load(Ordering::Relaxed) { return }
            hub.post(move |a| {
                let l = a.link(kind);
                l.device = V::Null;
                l.cancel = None;
                l.error = res.err();
                if res.is_ok() { a.connected(kind) }
                a.refresh();
            });
        });
    }

    fn cancel_connect(&mut self, kind: Kind) {
        let l = self.link(kind);
        if let Some(c) = l.cancel.take() { c.store(true, Ordering::Relaxed) }
        l.device = V::Null;
        l.error = None;
        self.refresh();
    }

    /// Signed in: bring the app back to the front and switch everything on.
    fn connected(&mut self, kind: Kind) {
        self.host.show();
        let i = self.links.iter().position(|l| l.kind == kind).unwrap();
        self.links[i].status = json!({});
        self.read_category(i);
        self.apply_extras(false);
        if !self.on("detection") { self.set_detection(true, true) }
        if self.games().is_empty() { self.scan(false) }
        if let Some(g) = self.monitor.current() {
            let profile = self.profiles.get(&name_key(&g)).cloned().unwrap_or(V::Null);
            self.links[i].worker.request(Request { game: Some(g), force: true, profile, category: true });
        }
        if !self.setup_done() { let who = self.links[i].api.a().login; self.toast(format!("{} connected as {who}", kind.name()), "ok") }
    }

    fn disconnect(&mut self, kind: Kind) {
        let l = self.link(kind);
        l.api.disconnect();
        l.status = json!({});
        self.apply_extras(false);
        self.toast(format!("{} disconnected, sign-in cancelled", kind.name()), "info");
    }

    // ------------------------------------------------------------ updates: once a day, also while it runs for weeks
    fn check_updates_if_due(&mut self) {
        if now() < self.update_at { return }
        self.update_at = now() + SCAN_EVERY; // no answer (offline, say): try again in an hour
        let (hub, http) = (self.hub.clone(), self.http.clone());
        spawn(move || if let Ok(found) = update::check(&http) {
            hub.post(move |a| {
                a.update_at = now() + update::EVERY;
                if let Some(u) = found { a.update_found(u, true) }
            });
        });
    }

    /// `popup`: tell you about it, in the window and (when that isn't in front) as a Windows notification.
    fn update_found(&mut self, u: V, popup: bool) {
        if popup && !self.update_state.b("busy") {
            self.update_popup = true;
            if !self.host.in_front() { self.host.notify(&format!("{APP_NAME} {} is available", u.s("version")), "Click to see what's new and install it.") }
        }
        self.update = Some(u);
        self.refresh();
    }

    fn check_updates_now(&mut self) {
        self.toast("Checking for updates…", "info");
        let (hub, http) = (self.hub.clone(), self.http.clone());
        spawn(move || {
            let r = update::check(&http);
            hub.post(move |a| {
                if r.is_ok() { a.update_at = now() + update::EVERY }
                match r {
                    Err(()) => a.toast("Couldn't check for updates", "error"),
                    Ok(None) => a.toast(format!("You're up to date ({})", shown_version()), "ok"),
                    Ok(Some(u)) => a.update_found(u, true),
                }
            });
        });
    }

    fn install_update(&mut self) {
        let Some(info) = self.update.clone().filter(|u| !u.s("url").is_empty() && !self.update_state.b("busy") && !self.update_state.b("done")) else { return };
        self.update_state = json!({"busy": true, "progress": 0});
        self.refresh();
        let hub = self.hub.clone();
        spawn(move || {
            let mut last = 0;
            let r = update::download(&info, |f| {
                let p = (f * 100.0) as i64;
                if p != last { last = p; hub.post(move |a| { a.update_state["progress"] = p.into(); a.refresh() }) }
            }).and_then(|path| std::process::Command::new(path).args(["/SILENT", "/CLOSEAPPLICATIONS", "/RESTARTAPPLICATIONS"]).spawn()
                .map_err(|_| "The installer couldn't be started. Get the update from the release page.".into()));
            let ok = r.is_ok();
            hub.post(move |a| { a.update_state = match r { Ok(_) => json!({"done": true}), Err(e) => json!({"error": e}) }; a.refresh() });
            if ok { std::thread::sleep(Duration::from_millis(1500)); hub.post(|a| a.quit()) }
        });
    }

    // ------------------------------------------------------------ the window
    /// The window was closed into the tray.
    pub fn closed(&mut self) {
        if !self.on("tray_hint_shown") {
            self.host.notify(APP_NAME, "Still running in the tray. Right-click the icon to quit.");
            self.set("tray_hint_shown", true.into());
        }
    }
    pub fn show(&mut self) { self.host.show() }
    pub fn quit(&mut self) {
        self.monitor.stop();
        for l in &mut self.links { [l.chat.take().map(|c| c.0), l.viewers.take(), l.follows.take()].into_iter().flatten().for_each(|s| s.stop()) }
        self.host.quit();
        std::thread::sleep(Duration::from_secs(10)); // the app is ending: the window closing now isn't "still running in the tray"
    }

    /// Everything the page can ask for. What the page sends is checked here.
    pub fn act(&mut self, name: &str, a: &V) -> V {
        let err = |e: String| json!({"error": e});
        let kind = Kind::from_key(a.s("platform"));
        match (name, kind) {
            ("set", _) => {
                let (key, v) = (a.s("key"), &a["value"]);
                let int = |v: &V, lo: i64, hi: i64| v.as_i64().filter(|n| (lo..=hi).contains(n));
                let ok = match key {
                    "back_to_chatting" | "live_only" | "notifications" | "chat_anim" | "chat" | "activity" | "viewers" => v.is_boolean(),
                    "view" => v == "grid" || v == "list",
                    "chat_font" => int(v, 10, 28).is_some(),
                    "live_box" => v.as_array().is_some_and(|b| b.len() == 2) && int(&v[0], 260, 4000).is_some() && int(&v[1], 200, 1200).is_some(),
                    "fixed_title" => {
                        let t = v.as_str().unwrap_or("").trim();
                        let n = t.chars().count();
                        if n > TITLE_MAX { return err(format!("The title can be up to {TITLE_MAX} characters (it has {n}).")) }
                        self.set(key, t.into());
                        return V::Null;
                    }
                    _ => false,
                };
                if ok { self.set(key, v.clone()) }
            }
            ("detection", _) => self.set_detection(a.b("on"), false),
            ("scan", _) => self.scan(false),
            ("play", _) => if let Some(g) = self.game(a.s("key")) { self.play(g) },
            ("hide", _) => if let Some(g) = self.game(a.s("key")) { self.hide(g) },
            ("restore", _) => if self.excluded.contains(a.s("name")) { self.restore(a.s("name").into()) },
            ("profile", _) => match validate_profile(a.s("title"), a.s("tags")) {
                Err(e) => return err(e),
                Ok(p) => if let Some(g) = self.game(a.s("key")) { self.set_profile(g, p) },
            },
            ("add", _) => {
                let (name, folder) = (clean_name(a.s("name")), normpath(a.s("folder")));
                if a.s("folder").is_empty() || !is_dir(&folder) { return err("Choose the folder the game is installed in".into()) }
                if !scan::is_specific_dir(&folder) { return err("That folder is too general (it holds many programs). Pick the game's own folder".into()) }
                if name_key(&name).is_empty() { return err("Type the game's name".into()) }
                self.add_game(name, folder);
            }
            ("connect", Some(k)) => self.connect(k),
            ("cancel", Some(k)) => self.cancel_connect(k),
            ("disconnect", Some(k)) => self.disconnect(k),
            ("activation", Some(k)) => { let u = self.link(k).device.s("uri").to_string(); if !u.is_empty() { self.host.open(&u) } }
            ("channel", Some(k)) => {
                let login: String = url::form_urlencoded::byte_serialize(self.link(k).api.a().login.as_bytes()).collect();
                if !login.is_empty() { self.host.open(&format!("https://{}/{login}", if k == Kind::Twitch { "twitch.tv" } else { "kick.com" })) }
            }
            ("send", Some(k)) => {
                let (t, max) = (a.s("text").trim(), 500); // on Twitch and Kick
                let n = t.chars().count();
                if n > max { return err(format!("A message can be up to {max} characters (it has {n})")) }
                if n > 0 { self.send_chat(k, t.into()) }
            }
            ("ban", Some(k)) => {
                let uid = a.s("uid");
                if !uid.is_empty() && uid.chars().all(|c| c.is_ascii_digit()) && uid != self.link(k).api.a().user_id {
                    self.ban(k, uid.into(), a.s("name").into(), a["minutes"].as_u64().map(|m| m.clamp(1, 10080) as u32));
                }
            }
            ("clear_chat", _) => lock(&self.shared.chat).1.clear(),
            ("test_notification", _) => {
                self.host.notify(APP_NAME, "Notifications work. You'll get one when a game is detected.");
                self.toast("Test notification sent. Nothing showed up? Check Windows' Do not disturb", "info");
            }
            ("check_updates", _) => self.check_updates_now(),
            ("install_update", _) => self.install_update(),
            ("update_later", _) => { self.update_popup = false; update::later(); self.refresh() }
            ("toast_action", _) => if let Some(f) = self.actions.remove(&(a.n("id") as u64)) { f(self) },
            ("release_page", _) => { let u = self.update.as_ref().map_or(update::RELEASES_URL.to_string(), |u| u.s("page").into()); self.host.open(&u) }
            ("feedback", _) => self.host.open("https://www.instagram.com/m84t1/"),
            _ => {}
        }
        V::Null
    }
}

/// From a platform's own threads. Chat goes straight to the page: it never waits for the logic thread.
fn incoming(hub: &Hub, host: &dyn Host, shared: &Shared, kind: Kind, o: Out) {
    let key = kind.key();
    match o {
        Out::Msg(mut m) => {
            if lock(&shared.settings)["chat"] != true { return }
            let mut c = lock(&shared.chat);
            c.0 += 1;
            m["platform"] = key.into();
            m["n"] = c.0.into();
            m["t"] = now().into();
            c.1.push_back(m.clone());
            if c.1.len() > CHAT_KEEP { c.1.pop_front(); }
            host.push("chat", m); // while it's locked, so messages stay in order
        }
        Out::Clear(who) => {
            lock(&shared.chat).1.retain(|m| m["platform"] != key || who.as_ref().is_some_and(|w| m["login"] != w.as_str()));
            host.push("chat_clear", json!({"platform": key, "login": who}));
        }
        Out::Delete(id) => if !id.is_empty() {
            lock(&shared.chat).1.retain(|m| m["id"] != id.as_str());
            host.push("chat_delete", id.into());
        },
        Out::State(s) => hub.post(move |a| { a.link(kind).chat_state = s; a.refresh() }),
        Out::Event(mut e) => hub.post(move |a| if a.on("activity") {
            a.next_id += 1;
            e["id"] = a.next_id.into();
            e["t"] = now().into();
            e["platform"] = kind.key().into();
            if e["kind"] == "raid" { a.notify("Incoming raid", e.s("text")) }
            a.events.push_front(e);
            a.events.truncate(50);
            a.refresh();
        }),
        Out::Viewers(i) => hub.post(move |a| {
            let l = a.link(kind);
            let live = |i: &Option<StreamInfo>| i.as_ref().is_some_and(|i| i.live);
            if live(&i) && !live(&l.stream) { l.worker.wake() } // you went live: a waiting change goes out now
            if l.viewers.is_some() && l.stream != i { l.stream = i; a.refresh() }
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Fake { log: Mutex<Vec<String>>, front: AtomicBool }
    impl Host for Fake {
        fn push(&self, k: &str, d: V) { lock(&self.log).push(format!("{k} {}", if k == "toast" { d.s("text").to_string() } else { d.to_string() })) }
        fn show(&self) {}
        fn in_front(&self) -> bool { self.front.load(Ordering::Relaxed) }
        fn notify(&self, t: &str, _: &str) { lock(&self.log).push(format!("notify {t}")) }
        fn tray(&self, _: &str, _: bool) {}
        fn open(&self, u: &str) { lock(&self.log).push(format!("open {u}")) }
        fn quit(&self) {}
    }

    /// One test, because every App shares the same (temporary) data folder.
    #[test]
    fn library_settings_updates_and_chat() {
        write_json(&file("settings.json"), &json!({"detection": false, "future_setting": 7}));
        write_json(&file("excluded_games.json"), &json!({"excluded": ["Overwatch 2", "Minecraft Launcher"]}));
        write_json(&file("game_profiles.json"), &json!({"version": 1, "profiles": {"overwatch2": {"name": "Overwatch 2", "title": "Ranked"}, "x": {"title": "y".repeat(500)},
            "ok": {"tags": ["A"]}, "bad": "str"}}));
        let host = Arc::new(Fake::default());
        let (tx, rx) = mpsc::channel();
        let mut a = App::new(Hub(tx), host.clone(), Arc::new(|_| (0, V::Null)));
        let log = |w: &str| { let mut l = lock(&host.log); let hit = l.iter().any(|x| x.contains(w)); l.clear(); hit };
        assert_eq!(a.excluded.iter().collect::<Vec<_>>(), ["Overwatch"]);
        assert_eq!(V::Object(a.profiles.clone()), json!({"overwatch": {"title": "Ranked", "name": "Overwatch"}, "ok": {"tags": ["A"], "name": "ok"}}));

        // the library: games you added stay, hidden ones don't come back, undo puts them where they were
        let g = |n: &str, manual: bool| Game { name: n.into(), platforms: vec!["Steam".into()], dirs: vec![format!("C:\\g\\{n}")], exes: vec![], manual };
        let names = |a: &App| a.games().iter().map(|g| g.name.clone()).collect::<Vec<_>>().join(",");
        a.finish_scan(vec![g("Hades", false), g("Overwatch", false), g("Celeste", false)]);
        assert!(names(&a) == "Celeste,Hades" && log("2 games ready"));
        *a.games() = vec![g("Celeste", false), g("Hades", false), g("Mine", true)];
        a.act("hide", &json!({"key": "hades"}));
        assert!(names(&a) == "Celeste,Mine" && log("Hades hidden"));
        let id = a.next_id;
        a.act("toast_action", &json!({"id": id}));
        assert_eq!(names(&a), "Celeste,Hades,Mine");
        a.scanning = Some(true);
        a.finish_scan(vec![]); // the hourly scan found nothing at all: keep the list
        assert_eq!(names(&a), "Celeste,Hades,Mine");
        a.scanning = Some(true);
        a.finish_scan(vec![g("HADES", false), g("New", false)]);
        assert!(names(&a) == "HADES,Mine,New" && log("Found 1 new game"));
        a.act("hide", &json!({"key": "new"}));
        a.act("restore", &json!({"name": "New"}));
        assert!(names(&a) == "HADES,Mine,New" && log("New is back"));
        assert!(a.act("profile", &json!({"key": "hades", "title": "x".repeat(141)}))["error"].is_string());
        a.act("profile", &json!({"key": "hades", "title": "Runs", "tags": "Rogue"}));
        assert_eq!(load_profiles()["hades"], json!({"title": "Runs", "tags": ["Rogue"], "name": "HADES"}));
        a.act("profile", &json!({"key": "hades"}));
        assert!(!load_profiles().contains_key("hades"));
        for (n, f) in [("X", ""), ("X", "C:\\"), ("", "C:\\Windows\\System32")] { assert!(a.act("add", &json!({"name": n, "folder": f}))["error"].is_string()) }

        // settings: checked, saved, and ones this version doesn't know are kept
        a.act("set", &json!({"key": "chat_font", "value": 18}));
        a.act("set", &json!({"key": "chat_font", "value": 900}));
        a.act("set", &json!({"key": "live_box", "value": [500, 600]}));
        a.act("set", &json!({"key": "detection", "value": "junk"}));
        let s = read_json(&file("settings.json")).unwrap();
        assert!(s["chat_font"] == 18 && s["live_box"] == json!([500, 600]) && s["detection"] == false && s["future_setting"] == 7);

        // an update pops up once: in the window, or as a notification when that isn't in front
        lock(&host.log).clear();
        a.update_found(json!({"version": "9.0"}), true);
        assert!(a.update_popup && log("notify GameCue 9.0 is available"));
        write_json(&file("last_update_check.json"), &json!({"last_check": now(), "found": {"version": "9.0"}}));
        a.act("update_later", &V::Null);
        assert!(!a.update_popup && a.update.is_some() && update::remembered().is_some() && update::is_later());
        assert!(update::due_in() > 86000.0); // the next one is a day away
        host.front.store(true, Ordering::Relaxed);
        a.update_found(json!({"version": "9.0"}), true); // the next daily check asks again
        assert!(a.update_popup && !log("notify"));

        // chat: in order, and moderation reaches what's kept for the next time the window opens
        a.act("set", &json!({"key": "chat", "value": true}));
        let msg = |k: Kind, id: &str, who: &str| incoming(&a.hub, &*host, &a.shared, k, Out::Msg(json!({"id": id, "login": who})));
        for i in 0..400 { msg(Kind::Twitch, &i.to_string(), "bob") }
        msg(Kind::Twitch, "del", "al");
        msg(Kind::Kick, "k", "bob");
        assert_eq!(lock(&a.shared.chat).1.len(), CHAT_KEEP);
        incoming(&a.hub, &*host, &a.shared, Kind::Twitch, Out::Clear(Some("bob".into())));
        let left = || lock(&a.shared.chat).1.iter().map(|m| m.s("id").to_string()).collect::<Vec<_>>();
        assert_eq!(left(), ["del", "k"]);
        incoming(&a.hub, &*host, &a.shared, Kind::Twitch, Out::Delete("del".into()));
        assert_eq!(left(), ["k"]);
        a.act("set", &json!({"key": "activity", "value": true}));
        incoming(&a.hub, &*host, &a.shared, Kind::Kick, Out::Event(json!({"kind": "raid", "text": "H is hosting"})));
        while let Ok(j) = rx.try_recv() { j(&mut a) }
        assert!(a.snapshot()["events"][0]["platform"] == "kick" && a.dirty);

        // a game starts: said in the window, and its category is asked for
        host.front.store(false, Ordering::Relaxed);
        lock(&a.shared.settings).insert("detection".into(), true.into());
        a.seen(Seen::Game { game: Some("HADES".into()), prev: None, launched: true });
        assert!(a.on_air_since > 0.0 && log("notify HADES detected"));
    }
}
