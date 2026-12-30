//! One background thread per platform that applies the newest wanted category, retrying if offline.
//!
//! A request is either *forced* (a game was just launched: set its category) or *protected* (switching back to
//! a game that was already running, or a game closed): then the channel's category is read first, and only
//! changed if it's still the one this app set. If you picked something else yourself, it's left alone.
//!
//! A launch also carries the game's profile (title/tags), so it's applied once per launch, together with the
//! category, never on an alt-tab. With "Only switch while I'm live" on, nothing is changed until you're live.
use crate::platform::Platform;
use crate::util::*;
use serde_json::{Value as V, json};
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq)]
pub enum Note {
    Busy(Option<String>),
    Category { ok: bool, info: String, game: Option<String> },
    Kept { category: String, game: Option<String> },
    LiveWait(Option<&'static str>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Request { pub game: Option<String>, pub force: bool, pub profile: V, pub category: bool }

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Done { Done, Retry, WaitLive }

#[derive(Default)]
struct Queue {
    pending: Option<Request>,
    held: Option<Request>, // being handled, or waiting to be tried again
    unapplied: HashMap<String, V>, // game -> profile: launches replaced before they could be applied
}

type Settings = Box<dyn Fn() -> (bool, String) + Send + Sync>; // (live only, fixed title)

pub struct Worker {
    pub api: Arc<Platform>,
    post: Box<dyn Fn(Note) + Send + Sync>,
    settings: Settings,
    q: Mutex<Queue>,
    cv: Condvar,
    retry: Duration,
    live_poll: Duration,
}

impl Worker {
    pub fn new(api: Arc<Platform>, settings: Settings, post: Box<dyn Fn(Note) + Send + Sync>) -> Self {
        Worker { api, post, settings, q: Default::default(), cv: Condvar::new(), retry: Duration::from_secs(20), live_poll: Duration::from_secs(60) }
    }

    pub fn start(self: &Arc<Self>) {
        let me = self.clone();
        spawn(move || me.run());
    }

    pub fn request(&self, mut r: Request) {
        let mut q = lock(&self.q);
        if let Some(p) = q.pending.as_ref().or(q.held.as_ref()).filter(|p| p.force).cloned() {
            if let Some(g) = p.game { q.unapplied.insert(g, p.profile); }
        }
        match &r.game {
            None => q.unapplied.clear(), // every game closed: those launches are over
            Some(g) => if let Some(p) = q.unapplied.remove(g).filter(|_| !r.force) {
                r.force = true; // its launch never went out (you weren't live yet, say): it still counts as one
                r.profile = p;
            }
        }
        q.pending = Some(r);
        self.cv.notify_all();
    }

    /// Settings changed, or you went live: try a waiting request again now.
    pub fn wake(&self) { self.cv.notify_all() }

    fn run(&self) {
        loop {
            let mut q = lock(&self.q);
            while q.pending.is_none() { q = self.cv.wait(q).unwrap_or_else(|e| e.into_inner()) }
            let req = q.pending.take().unwrap();
            q.held = Some(req.clone());
            drop(q);
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.process(&req))).unwrap_or(Done::Retry);
            let mut q = lock(&self.q);
            if res != Done::Done && self.api.connected() {
                if q.pending.is_none() {
                    let t = if res == Done::WaitLive { self.live_poll } else { self.retry };
                    q = self.cv.wait_timeout(q, t).unwrap_or_else(|e| e.into_inner()).0;
                }
                if q.pending.is_none() { q.pending = Some(req) } // a newer request replaces the retry
            }
            q.held = None;
        }
    }

    fn saved_title(&self) -> V { read_json(&self.api.title_file()).filter(V::is_object).unwrap_or_else(|| json!({})) }

    pub fn process(&self, req: &Request) -> Done {
        let (t, post) = (&self.api, &self.post);
        let game = &req.game;
        let fail = |info: String| post(Note::Category { ok: false, info, game: game.clone() });
        if !t.connected() { fail(format!("{} isn't connected", t.name())); return Done::Done }
        let (live_only, fixed) = (self.settings)();
        let fixed = fixed.trim();
        if !req.category && fixed.is_empty() && self.saved_title().s("title").is_empty() { return Done::Done } // nothing to put back
        if live_only {
            let live = t.stream_info().map(|i| i.live);
            if live != Some(true) {
                post(Note::LiveWait(Some(if live.is_some() { "offline" } else { "unknown" })));
                return Done::WaitLive; // change nothing until we know you're live
            }
        }
        post(Note::LiveWait(None));
        let res = self.titles(req, fixed);
        if res != Done::Done || !req.category { return res }
        post(Note::Busy(game.clone()));
        if !req.force {
            let Some(chan) = t.get_channel() else { // what's set now, to protect a category you picked yourself
                if !t.connected() { fail(format!("Please reconnect {}", t.name())); return Done::Done }
                fail(format!("Can't read your {} category, retrying", t.name()));
                return Done::Retry; // never change what we can't see
            };
            if t.a().app_set_id.is_none_or(|id| id != chan.game_id) {
                post(Note::Kept { category: chan.game_name, game: game.clone() });
                return Done::Done;
            }
        }
        match t.apply(game.as_deref(), &req.profile) {
            Err(e) => { fail(e); Done::Retry }
            Ok(info) => {
                let new_title = req.profile.s("title").trim();
                let mut saved = self.saved_title();
                if !new_title.is_empty() && saved.get("title").is_some() {
                    saved["set"] = new_title.into();
                    write_json(&t.title_file(), &saved);
                }
                {
                    let mut q = lock(&self.q);
                    if let Some(g) = game { q.unapplied.remove(g); }
                    if q.held.as_ref() == Some(req) { q.held = None } // applied: a newer request mustn't count it as unapplied
                }
                post(Note::Category { ok: true, info, game: game.clone() });
                Done::Done
            }
        }
    }

    /// Remember your title before a profile replaces it; put it back when the game closes (or a game without a
    /// profile title starts).
    fn titles(&self, req: &Request, fixed: &str) -> Done {
        let t = &self.api;
        let saved = self.saved_title();
        let has_saved = saved.get("title").is_some();
        if req.game.is_some() && !req.profile.s("title").trim().is_empty() {
            if !has_saved {
                let Some(chan) = t.get_channel() else { return Done::Retry }; // never overwrite a title we couldn't save first
                if !chan.title.is_empty() { write_json(&t.title_file(), &json!({"title": chan.title, "set": null})) } // Kick hides it while you're offline
            }
            return Done::Done; // apply() sends the profile title
        }
        if req.game.is_some() && !(req.force && has_saved) { return Done::Done } // alt-tab between running games: titles stay
        let fixed = if req.game.is_none() { fixed } else { "" };
        let target = if fixed.is_empty() { saved.s("title") } else { fixed };
        if target.is_empty() { return Done::Done }
        let Some(chan) = t.get_channel() else { return Done::Retry };
        // the saved title only comes back if the profile's title is still up (you didn't change it yourself)
        let ours = !fixed.is_empty() || saved["set"].is_null() || saved["set"] == chan.title.as_str();
        if ours && chan.title != target && !t.set_title(target) { return Done::Retry }
        if has_saved { write_json(&t.title_file(), &json!({})) }
        Done::Done
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::Kind;

    /// A fake Twitch or Kick that remembers the channel. No real network calls.
    struct Fake { id: String, name: String, title: String, tags: V, live: bool, blank: bool, read_fail: bool, stream_fail: bool, down: bool, lives: u32,
                  patches: Vec<V>, refresh_ok: bool, relay_down: bool, active: bool, expire_once: bool, scope: String, cats: Vec<(&'static str, &'static str)>, lookups: u32,
                  followers: Option<i64>, chat: (u16, V), reqs: Vec<Req> }
    type Shared = Arc<Mutex<Fake>>;

    fn fake(kind: Kind) -> (Shared, Http) {
        let tw = kind == Kind::Twitch;
        let f = Arc::new(Mutex::new(Fake { id: if tw { "509658" } else { "15" }.into(), name: "Just Chatting".into(), title: "old title".into(), tags: json!(["Old"]),
            live: false, blank: false, read_fail: false, stream_fail: false, down: false, lives: 0, patches: vec![], refresh_ok: true, relay_down: false, active: true, expire_once: false,
            scope: if tw { "channel:manage:broadcast" } else { "user:read channel:read channel:write" }.into(),
            cats: if tw { vec![("er", "ELDEN RING"), ("hd", "Hades"), ("art", "Art"), ("mc", "Minecraft"), ("sts2", "Slay the Spire II"), ("vc", "Vampire Crawlers"), ("halo", "Halo"), ("32399", "Counter-Strike")] }
                  else { vec![("9", "Counter-Strike 2"), ("7", "Hades"), ("109", "Red Dead Redemption II"), ("15", "Just Chatting"), ("242", "Games + Demos")] },
            lookups: 0, followers: Some(100), chat: (200, json!({"data": {"is_sent": true}})), reqs: vec![] }));
        let g = f.clone();
        let http: Http = Arc::new(move |r: Req| {
            let f = &mut *lock(&g);
            f.reqs.push(r.clone());
            if f.down { return (0, V::Null) }
            let p = |k: &str| r.params.iter().find(|x| x.0 == k).map(|x| x.1.clone()).unwrap_or_default();
            let form = |k: &str| r.form.iter().flatten().find(|x| x.0 == k).map(|x| x.1.clone()).unwrap_or_default();
            let url = r.url.as_str();
            let get = r.method == "GET";
            if url.ends_with("/oauth2/validate") {
                let s: Vec<&str> = f.scope.split(' ').collect();
                return if f.active { (200, json!({"client_id": crate::platform::TWITCH_CLIENT_ID, "scopes": s, "user_id": "42", "login": "streamer", "expires_in": 13000})) } else { (401, V::Null) };
            }
            if url.ends_with("/token/introspect") {
                return (200, if f.active { json!({"data": {"active": true, "client_id": crate::platform::KICK_CLIENT_ID, "scope": f.scope, "exp": now() + 7000.0}}) } else { json!({"data": {"active": false}}) });
            }
            if url.ends_with("/token") {
                if f.relay_down { return (502, V::Null) }
                assert!(r.auth.is_none() && form("client_secret").is_empty()); // the app has no secret to send
                return if f.refresh_ok { (200, json!({"access_token": "acc2", "refresh_token": "ref2", "expires_in": 14000})) } else { (400, json!({"message": "Invalid refresh token"})) };
            }
            if url.ends_with("/revoke") { return (200, V::Null) }
            if url.starts_with("https://kick.com/api/v2/channels/streamer") {
                return match f.followers { None => (404, V::Null), Some(n) => (200, json!({"id": 5, "chatroom": {"id": 6}, "followers_count": n.to_string(), "subscriber_badges": [
                    {"months": 1, "badge_image": {"src": "https://files.kick.com/b1.png"}}, {"months": 9, "badge_image": {"src": "https://evil.example/b9.png"}}]})) };
            }
            if url.ends_with("/chat/messages") || url.ends_with("/v1/chat") || url.ends_with("/moderation/bans") { return f.chat.clone() }
            if url.ends_with("/helix/games") || url.ends_with("/search/categories") || url.ends_with("/categories") {
                f.lookups += 1;
                let exact = url.ends_with("/helix/games") || url.contains("/v2/");
                let q = p("name") + &p("q") + &p("query");
                let hits: Vec<V> = f.cats.iter().filter(|c| if exact { c.1.eq_ignore_ascii_case(&q) } else { c.1.to_lowercase().contains(&q.to_lowercase()) })
                    .map(|c| json!({"id": if tw { json!(c.0) } else { json!(c.0.parse::<i64>().unwrap()) }, "name": c.1})).collect();
                return (200, json!({"data": hits}));
            }
            if url.ends_with("/helix/streams") {
                f.lives += 1;
                if f.stream_fail { return (0, V::Null) }
                return (200, json!({"data": if f.live { vec![json!({"type": "live", "viewer_count": 7, "started_at": "2026-12-24T10:00:00Z"})] } else { vec![] }}));
            }
            if url.ends_with("/helix/channels") || url.ends_with("/v1/channels") {
                if get {
                    if f.read_fail { return (0, V::Null) }
                    if tw { return (200, json!({"data": [{"game_id": f.id, "game_name": f.name, "title": f.title, "tags": f.tags}]})) }
                    let hide = f.blank && !f.live; // what the real API answers while you're offline
                    return (200, json!({"data": [{"broadcaster_user_id": 42, "slug": "streamer", "stream_title": if hide { "" } else { &f.title },
                        "category": if hide { json!({"id": 0, "name": ""}) } else { json!({"id": f.id.parse::<i64>().unwrap(), "name": f.name}) },
                        "stream": {"is_live": f.live, "viewer_count": 7, "start_time": "2026-12-24T10:00:00Z", "custom_tags": f.tags}}]}));
                }
                if f.expire_once { f.expire_once = false; return (401, V::Null) }
                let b = r.json.unwrap();
                let id = if tw { &b["game_id"] } else { &b["category_id"] };
                if !id.is_null() {
                    f.id = id_str(id);
                    f.name = f.cats.iter().find(|c| c.0 == f.id).map_or("Just Chatting", |c| c.1).into();
                }
                for k in ["title", "stream_title"] { if let Some(t) = b[k].as_str() { f.title = t.into() } }
                for k in ["tags", "custom_tags"] { if !b[k].is_null() { f.tags = b[k].clone() } }
                f.patches.push(b);
                return (204, V::Null);
            }
            (404, V::Null)
        });
        (f, http)
    }

    struct Rig { f: Shared, w: Arc<Worker>, posts: Arc<Mutex<Vec<Note>>>, set: Arc<Mutex<(bool, String)>>, http: Http, dir: tempfile::TempDir }
    fn rig(kind: Kind) -> Rig {
        let (f, http) = fake(kind);
        let dir = tempfile::tempdir().unwrap();
        let api = Arc::new(Platform::new(kind, dir.path().into(), http.clone()));
        *lock(&api.auth) = crate::platform::Auth { access: Some("acc".into()), refresh: Some("ref".into()), user_id: "42".into(), login: "streamer".into(),
                                                   validated_at: now(), expires_at: now() + 9000.0, ..Default::default() };
        let (posts, set) = (Arc::new(Mutex::new(vec![])), Arc::new(Mutex::new((false, String::new()))));
        let (p, s) = (posts.clone(), set.clone());
        let mut w = Worker::new(api, Box::new(move || lock(&s).clone()), Box::new(move |n| lock(&p).push(n)));
        w.live_poll = Duration::from_millis(200);
        w.retry = Duration::from_millis(200);
        Rig { f, w: Arc::new(w), posts, set, http, dir }
    }
    impl Rig {
        fn req(game: Option<&str>, force: bool, profile: V) -> Request { Request { game: game.map(Into::into), force, profile, category: true } }
        fn go(&self, game: Option<&str>, force: bool, profile: V) -> Done { lock(&self.posts).clear(); self.w.process(&Self::req(game, force, profile)) }
        fn open(&self, game: &str) -> Done { self.go(Some(game), true, V::Null) }
        fn close(&self) -> Done { self.go(None, false, V::Null) }
        fn send(&self, game: &str, force: bool, profile: V) { self.w.request(Self::req(Some(game), force, profile)); std::thread::sleep(Duration::from_millis(60)) }
        fn f(&self) -> std::sync::MutexGuard<'_, Fake> { lock(&self.f) }
        fn pick(&self, id: &str, name: &str) { let mut f = self.f(); f.id = id.into(); f.name = name.into(); f.patches.clear() }
    }
    fn nap(ms: u64) { std::thread::sleep(Duration::from_millis(ms)) }

    #[test]
    fn your_own_category_is_kept() {
        let r = rig(Kind::Twitch);
        assert!(r.open("ELDEN RING") == Done::Done && r.f().id == "er");
        assert!(r.close() == Done::Done && r.f().id == "509658"); // still what the app set -> Just Chatting
        r.open("ELDEN RING");
        r.pick("art", "Art"); // changed by hand while playing: closing the game leaves it alone
        assert!(r.close() == Done::Done && r.f().patches.is_empty());
        assert!(lock(&r.posts).contains(&Note::Kept { category: "Art".into(), game: None }));
        assert!(r.go(Some("Hades"), false, V::Null) == Done::Done && r.f().id == "art"); // alt-tab: protected the same way
        assert!(r.open("Hades") == Done::Done && r.f().id == "hd"); // a fresh launch still sets it
        r.f().read_fail = true;
        r.f().patches.clear();
        assert!(r.close() == Done::Retry && r.f().patches.is_empty()); // can't be read: nothing changes
        r.w.start(); // ...and that retry is dropped when a new game starts
        r.w.request(Rig::req(None, false, V::Null));
        nap(300);
        r.send("ELDEN RING", true, V::Null);
        r.f().read_fail = false;
        nap(400);
        assert_eq!(r.f().patches, [json!({"game_id": "er"})]);
    }

    #[test]
    fn titles_and_profiles() {
        let r = rig(Kind::Twitch);
        let ow = json!({"title": "Road to Top 500", "name": "x"});
        let fresh = || { let mut f = r.f(); f.title = "Good morning".into(); f.id = "509658".into(); f.patches.clear(); write_json(&r.w.api.title_file(), &json!({})); };
        r.open("ELDEN RING");
        assert_eq!(r.f().patches.last().unwrap(), &json!({"game_id": "er"})); // no profile: title and tags never touched
        r.go(Some("ELDEN RING"), true, json!({"tags": ["Souls", "Blind"]}));
        assert_eq!(r.f().patches.last().unwrap(), &json!({"game_id": "er", "tags": ["Souls", "Blind"]}));
        r.go(Some("Hades"), true, json!({"title": "   ", "tags": []}));
        assert_eq!(r.f().patches.last().unwrap(), &json!({"game_id": "hd"})); // blanks are never sent
        fresh();
        r.go(Some("Hades"), true, ow.clone());
        assert_eq!(r.f().title, "Road to Top 500");
        r.go(Some("Hades"), false, V::Null); // alt-tab back: title stays
        assert_eq!(r.f().title, "Road to Top 500");
        r.close();
        assert_eq!(r.f().title, "Good morning");
        fresh(); // Back to Just Chatting off: the title still comes back
        r.go(Some("Hades"), true, ow.clone());
        r.w.process(&Request { category: false, ..Rig::req(None, false, V::Null) });
        assert!(r.f().title == "Good morning" && r.f().name == "Hades");
        fresh(); // you changed the title yourself mid-game: kept
        r.go(Some("Hades"), true, ow.clone());
        r.f().title = "my own".into();
        r.close();
        assert_eq!(r.f().title, "my own");
        fresh(); // a game with no profile title gives yours back; two profiles in a row keep the first one
        r.go(Some("Hades"), true, ow.clone());
        r.open("Minecraft");
        assert_eq!(r.f().title, "Good morning");
        r.go(Some("Hades"), true, ow.clone());
        r.go(Some("Minecraft"), true, json!({"title": "Building"}));
        r.close();
        assert_eq!(r.f().title, "Good morning");
        fresh(); // a fixed title wins, on every close
        lock(&r.set).1 = "Chilling".into();
        r.open("Minecraft");
        r.close();
        assert_eq!(r.f().title, "Chilling");
        fresh(); // the channel can't be read: never overwrite the title
        r.f().read_fail = true;
        assert!(r.go(Some("Hades"), true, ow) == Done::Retry && r.f().title == "Good morning");
    }

    #[test]
    fn only_while_live() {
        let r = rig(Kind::Twitch);
        assert!(r.open("ELDEN RING") == Done::Done && r.f().lives == 0); // off: no live checks
        lock(&r.set).0 = true;
        r.f().patches.clear();
        assert!(r.open("Hades") == Done::WaitLive && lock(&r.posts).contains(&Note::LiveWait(Some("offline"))));
        r.f().stream_fail = true;
        assert!(r.close() == Done::WaitLive && lock(&r.posts).contains(&Note::LiveWait(Some("unknown"))) && r.f().patches.is_empty());
        r.f().stream_fail = false;
        r.w.start();
        // launches that waited while offline aren't lost when you alt-tab between games
        r.send("ELDEN RING", true, json!({"title": "souls"}));
        r.send("Hades", true, V::Null);
        r.send("ELDEN RING", false, V::Null);
        r.f().live = true;
        nap(400);
        assert_eq!(r.f().patches, [json!({"game_id": "er", "title": "souls"})]);
        let n = r.f().lives;
        nap(400);
        assert_eq!(r.f().lives, n); // nothing waiting: no more polling
        r.send("Hades", false, V::Null); // Hades' launch never went out either: set now
        nap(150);
        assert_eq!(r.f().patches.last().unwrap()["game_id"], "hd");
        r.f().live = false;
        r.f().patches.clear();
        r.send("Minecraft", true, V::Null);
        assert!(r.f().patches.is_empty());
        lock(&r.set).0 = false;
        r.w.wake(); // turning the setting off releases it right away
        nap(100);
        assert_eq!(r.f().patches, [json!({"game_id": "mc"})]);
    }

    #[test]
    fn kick_channel() {
        let r = rig(Kind::Kick);
        let k = &r.w.api;
        let cat = |g: &str| k.apply(Some(g), &V::Null).unwrap();
        assert!(cat("Counter-Strike") == "Counter-Strike 2" && r.f().patches.last().unwrap() == &json!({"category_id": 9}));
        assert_eq!(cat("Red Dead Redemption 2"), "Red Dead Redemption II");
        assert!(cat("My Weird Indie") == "Games + Demos" && r.f().patches.last().unwrap() == &json!({"category_id": 242}));
        k.apply(Some("Hades"), &json!({"title": " Runs ", "tags": ["Rogue"]})).unwrap();
        assert_eq!(r.f().patches.last().unwrap(), &json!({"category_id": 7, "stream_title": "Runs", "custom_tags": ["Rogue"]}));
        assert!(!r.dir.path().join("category_cache.json").exists() && r.dir.path().join("kick_category_cache.json").exists()); // ids never mix
        // offline, Kick reports a blank category and title: that isn't you picking another one
        { let mut f = r.f(); f.blank = true; f.title = "old title".into(); f.id = "15".into(); }
        lock(&k.auth).last_title.clear();
        write_json(&k.title_file(), &json!({}));
        r.open("Hades");
        assert!(r.close() == Done::Done && r.f().id == "15");
        r.go(Some("Hades"), true, json!({"title": "Runs"}));
        assert!(read_json(&k.title_file()).unwrap().get("title").is_none()); // a blank is never saved as your title
        { let mut f = r.f(); f.live = true; f.id = "109".into(); }
        r.close();
        assert_eq!(r.f().id, "109"); // live, your own pick stays
        assert_eq!(k.stream_info().unwrap(), crate::platform::StreamInfo { live: true, viewers: 7, since: 1798106400 });
        // followers: a count, not names
        assert_eq!(k.followers().unwrap()[0], ("100".to_string(), "Someone".to_string()));
        assert_eq!(k.chat_badges(), [("1".to_string(), "https://files.kick.com/b1.png".to_string())]);
        r.f().followers = None;
        assert!(k.followers().is_none());
    }

    #[test]
    fn categories_and_cache() {
        let r = rig(Kind::Twitch);
        let t = &r.w.api;
        let find = |g: &str| t.find_category(g).unwrap().1;
        assert_eq!(find("Slay the Spire 2"), "Slay the Spire II");
        assert_eq!(find("Vampire Crawlers: The Turbo Wildcard from Vampire Survivors"), "Vampire Crawlers");
        assert_eq!(find("Halo: Spartan Assault"), "Games + Demos"); // one word before the subtitle: not guessed
        assert_eq!(find("Counter-Strike 2"), "Counter-Strike");
        assert_eq!(find("Elden Ring Deluxe Edition"), "ELDEN RING");
        r.f().cats.push(("ow2", "Overwatch 2"));
        assert_eq!(find("Overwatch"), "Overwatch 2"); // Twitch may still list the old name
        assert_eq!(find("Hades II"), "Games + Demos"); // a sequel is never the first game
        let n = r.f().lookups;
        find("Hades II");
        assert_eq!(r.f().lookups, n); // remembered...
        lock(&t.categories)["hadesii"]["at"] = (now() - 4.0 * 86400.0).into();
        r.f().cats.push(("h2", "Hades II"));
        assert_eq!(find("Hades II"), "Hades II"); // ...for 3 days
        r.f().down = true;
        assert!(t.find_category("Brand New Game").is_none() && !lock(&t.categories).contains_key("brandnewgame")); // failures aren't
        assert_eq!(t.apply(Some("Brand New Game"), &V::Null), Err("Can't reach Twitch".into()));
        r.f().down = false;
        // files from Twitch Game Changer 2.0.0 still load; entries that break the new rules are looked up again
        write_json(&r.dir.path().join("category_cache.json"), &json!({"portal2": ["p1", "Portal", ""], "valorant": ["1", "VALORANT"], "junk": "x"}));
        let old = Platform::new(Kind::Twitch, r.dir.path().into(), r.http.clone());
        assert_eq!(old.find_category("VALORANT").unwrap().0, "1");
        lock(&old.auth).clone_from(&t.a());
        assert_eq!(old.find_category("Portal 2").unwrap().1, "Games + Demos");
    }

    #[test]
    fn sign_in_upkeep() {
        for kind in Kind::ALL {
            let r = rig(kind);
            let t = &r.w.api;
            r.f().expire_once = true; // an expired token is renewed, and the request sent again
            assert!(t.apply(Some("Hades"), &V::Null).is_ok() && t.a().access.as_deref() == Some("acc2"), "{kind:?}");
            let raw = std::fs::read_to_string(r.dir.path().join(format!("{}_config.json", kind.key()))).unwrap();
            assert!(!raw.contains("acc2") && !raw.contains("ref2")); // nothing in plain text
            let again = Platform::new(kind, r.dir.path().into(), r.http.clone());
            assert!(again.a().access.as_deref() == Some("acc2") && again.a().login == "streamer");
            r.f().down = true;
            lock(&t.auth).validated_at = 0.0;
            assert!(t.validate(false) && t.connected()); // offline: nobody is signed out
            r.f().down = false;
            r.f().active = false;
            r.f().relay_down = true;
            lock(&t.auth).validated_at = 0.0;
            assert!(!t.validate(false) && t.connected()); // the relay is broken: nobody is signed out
            r.f().relay_down = false;
            assert!(t.validate(true)); // expired: renewed
            r.f().refresh_ok = false;
            assert!(!t.validate(true) && !t.connected() && t.a().lost_login);
            r.f().active = true;
            r.f().scope = "user:read:email".into(); // the permission was removed
            assert!(!again.validate(true) && again.a().lost_login);
        }
    }

    #[test]
    fn browser_sign_in() {
        use std::io::{Read, Write};
        for kind in Kind::ALL {
        let (f, http) = fake(kind);
        let dir = tempfile::tempdir().unwrap();
        let k = Arc::new(Platform::new(kind, dir.path().into(), http));
        let stop = std::sync::atomic::AtomicBool::new(false);
        let flow = k.start_sign_in().unwrap();
        assert_eq!(k.start_sign_in().err(), Some("busy")); // the port is taken: a clear reason
        let u = url::Url::parse(&flow.uri).unwrap();
        let q: HashMap<String, String> = u.query_pairs().into_owned().collect();
        assert!(u.host_str() == Some(if kind == Kind::Twitch { "id.twitch.tv" } else { "id.kick.com" }) && q["redirect_uri"] == format!("http://localhost:{}{}", kind.port(), kind.back_path()) && q["code_challenge_method"] == "S256");
        let state = q["state"].clone();
        let browser = std::thread::spawn(move || {
            let ask = |path: String| {
                let mut s = std::net::TcpStream::connect(("127.0.0.1", kind.port())).unwrap();
                write!(s, "GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
                let mut out = String::new();
                s.read_to_string(&mut out).unwrap();
                out
            };
            assert!(ask(format!("{}?code=good&state=wrong", kind.back_path())).starts_with("HTTP/1.1 404")); // another page can't finish the sign-in
            assert!(ask(format!("{}?code=good&state={state}", kind.back_path())).starts_with("HTTP/1.1 200"));
        });
        assert_eq!(k.finish_sign_in(flow, &stop), Ok(()));
        browser.join().unwrap();
        assert!(k.connected() && k.a().login == "streamer" && !k.can_chat());
        lock(&f).scope = "user:read".into();
        assert_eq!({ let mut f = k.start_sign_in().unwrap(); f.expires_at = 0.0; k.finish_sign_in(f, &stop) }, Err("expired"));
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(k.finish_sign_in(k.start_sign_in().unwrap(), &stop), Err("cancelled"));
        k.disconnect();
        assert!(!k.connected());
        }
    }

    #[test]
    fn typing_and_moderation() {
        let r = rig(Kind::Kick);
        let k = &r.w.api;
        let last = || { let f = r.f(); let q = f.reqs.last().unwrap(); (q.method.clone(), q.json.clone().unwrap_or(V::Null)) };
        assert!(k.send_chat("hi").is_ok() && last() == ("POST".into(), json!({"broadcaster_user_id": 42, "content": "hi", "type": "user"})));
        assert!(k.ban("7", Some(10)).is_ok() && last().1 == json!({"broadcaster_user_id": 42, "user_id": 7, "duration": 10})); // Kick counts minutes
        assert!(k.unban("7").is_ok() && last() == ("DELETE".into(), json!({"broadcaster_user_id": 42, "user_id": 7})));
        r.f().chat = (403, V::Null);
        assert_eq!(k.ban("7", None), Err("Kick: error 403".into()));
        r.f().down = true;
        assert_eq!(k.send_chat("hi"), Err("Can't reach Kick".into()));
        let r = rig(Kind::Twitch);
        assert!(r.w.api.ban("7", Some(10)).is_ok());
        assert_eq!(r.f().reqs.last().unwrap().json, Some(json!({"data": {"user_id": "7", "duration": 600}}))); // Twitch counts seconds
        r.f().chat = (200, json!({"data": [{"is_sent": false, "drop_reason": {"message": "Slow down"}}]}));
        assert_eq!(r.w.api.send_chat("hi"), Err("Twitch: Slow down".into()));
    }
}
