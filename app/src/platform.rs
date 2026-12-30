//! Twitch and Kick: sign-in, tokens, the channel's category/title/tags, viewers, chat and moderation.
//! Requests don't wait for each other: only renewing the sign-in is one at a time.
use crate::util::*;
use serde_json::{Map, Value as V, json};
use std::collections::HashSet;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const TWITCH_CLIENT_ID: &str = "bx6wngghort5hzinkao14iokr4gj43";
pub const KICK_CLIENT_ID: &str = "01MAQQXW0CT1YSVV770XC7VB6M"; // public, from kick.com/settings/developer
const KICK_RELAY: &str = "https://gamecue-kick.gamecue.workers.dev"; // relay/worker.mjs, which holds the Client Secret
pub const KICK_CDN: [&str; 2] = ["https://files.kick.com/", "https://ext.cdn.kick.com/"];
const HELIX: &str = "https://api.twitch.tv/helix";
const KICK_API: &str = "https://api.kick.com/public";
const FALLBACK_TTL: f64 = 3.0 * 24.0 * 3600.0; // look "Games + Demos" games up again after 3 days
const MATCH_VERSION: i64 = 2; // bump when matching gets smarter: "Games + Demos" answers are asked again

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind { Twitch, Kick }

impl Kind {
    pub const ALL: [Kind; 2] = [Kind::Twitch, Kind::Kick];
    pub fn key(self) -> &'static str { if self == Kind::Twitch { "twitch" } else { "kick" } }
    pub fn name(self) -> &'static str { if self == Kind::Twitch { "Twitch" } else { "Kick" } }
    pub fn from_key(k: &str) -> Option<Kind> { Self::ALL.into_iter().find(|x| x.key() == k) }
    fn just_chatting(self) -> (&'static str, &'static str) { (if self == Kind::Twitch { "509658" } else { "15" }, "Just Chatting") }
    fn fallback(self) -> (&'static str, &'static str) { (if self == Kind::Twitch { "66082" } else { "242" }, "Games + Demos") }
    /// Where the browser comes back to. The address is registered with each platform, so it can't be another one.
    pub fn port(self) -> u16 { if self == Kind::Twitch { 3000 } else { 47616 } }
    pub fn back_path(self) -> &'static str { if self == Kind::Twitch { "/" } else { "/callback" } }
    fn redirect(self) -> String { format!("http://localhost:{}{}", self.port(), self.back_path()) }
    fn client_id(self) -> &'static str { if self == Kind::Twitch { TWITCH_CLIENT_ID } else { KICK_CLIENT_ID } }
    /// Required: older sign-ins have only these.
    fn needs(self) -> &'static [&'static str] {
        if self == Kind::Twitch { &["channel:manage:broadcast"] } else { &["user:read", "channel:read", "channel:write"] }
    }
    /// Optional: type, time out and ban in the Chat tab.
    fn chat_scopes(self) -> &'static [&'static str] {
        if self == Kind::Twitch { &["user:write:chat", "moderator:manage:banned_users"] } else { &["chat:write", "moderation:ban"] }
    }
    /// What the platform calls a game when it isn't the game's own name.
    fn query(self, game: &str) -> String {
        let clean = clean_name(game);
        let low = clean.to_lowercase();
        match (self, low.as_str()) {
            (Kind::Twitch, "counter-strike 2" | "counter-strike: global offensive") => "Counter-Strike",
            (Kind::Twitch, "little nightmares enhanced edition") => "Little Nightmares II Enhanced Edition",
            (Kind::Twitch, "pubg") => "PUBG: BATTLEGROUNDS",
            (Kind::Kick, "counter-strike") => "Counter-Strike 2", // what cs2.exe is called on Twitch
            (Kind::Kick, "grand theft auto v" | "grand theft auto v legacy" | "grand theft auto v enhanced") => "Grand Theft Auto V (GTA)",
            (Kind::Kick, "grand theft auto vi") => "Grand Theft Auto VI (GTA)",
            (Kind::Kick, "pubg") => "PUBG: Battlegrounds",
            (Kind::Kick, "tom clancy's rainbow six siege") => "Rainbow Six Siege",
            _ => return clean,
        }.into()
    }
}

#[derive(Default, Clone)]
pub struct Auth {
    pub login: String,
    pub user_id: String,
    pub access: Option<String>,
    pub refresh: Option<String>,
    pub scopes: HashSet<String>,
    pub validated_at: f64,
    pub expires_at: f64,
    pub lost_login: bool,
    pub app_set_id: Option<String>, // category this app last set on the channel (None = nothing yet)
    pub last_title: String,         // the newest title this app saw or set
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Channel { pub game_id: String, pub game_name: String, pub title: String, pub tags: Vec<String> }

#[derive(Debug, Clone, PartialEq, Default)]
pub struct StreamInfo { pub live: bool, pub viewers: i64, pub since: i64 }

/// A sign-in that's waiting for you to approve it in the browser.
pub struct Flow { pub uri: String, pub expires_at: f64, srv: TcpListener, verifier: String, state: String }

pub struct Platform {
    pub kind: Kind,
    http: Http,
    dir: PathBuf,
    pub auth: Mutex<Auth>,
    upkeep: Mutex<()>, // one token check or renewal at a time
    pub categories: Mutex<Map<String, V>>,
}

type Reply = Result<V, String>;

impl Platform {
    pub fn new(kind: Kind, dir: PathBuf, http: Http) -> Self {
        let p = Platform { kind, http, dir, auth: Default::default(), upkeep: Mutex::new(()), categories: Default::default() };
        let c = read_json(&p.file("config")).unwrap_or(V::Null);
        let (access, refresh) = (unprotect(c.s("access_token")), unprotect(c.s("refresh_token")));
        *lock(&p.auth) = Auth {
            login: c.s("channel_name").into(), user_id: id_str(&c["user_id"]),
            lost_login: !c.s("access_token").is_empty() && access.is_none() && refresh.is_none(), // couldn't be read: ask to reconnect
            access, refresh, ..Default::default()
        };
        // name_key -> {id, name, art, at, fallback}. Twitch Game Changer 2.0.0 stored [id, name, art?] lists: kept, but checked
        // against today's rules the next time they're used
        if let Some(V::Object(raw)) = read_json(&p.file("cache")) {
            for (k, v) in raw {
                if let Some(a) = v.as_array().filter(|a| a.len() >= 2) {
                    let id = id_str(&a[0]);
                    let old = json!({"id": id, "name": a[1], "art": a.get(2), "at": 0, "fallback": id == kind.fallback().0, "legacy": true});
                    lock(&p.categories).insert(k, old);
                } else if !id_str(&v["id"]).is_empty() && !v.s("name").is_empty() {
                    lock(&p.categories).insert(k, v);
                }
            }
        }
        p
    }

    fn file(&self, what: &str) -> PathBuf {
        self.dir.join(match (self.kind, what) {
            (Kind::Twitch, "config") => "twitch_config.json",
            (Kind::Twitch, "cache") => "category_cache.json",
            (Kind::Twitch, _) => "title_before_game.json",
            (Kind::Kick, "config") => "kick_config.json",
            (Kind::Kick, "cache") => "kick_category_cache.json",
            (Kind::Kick, _) => KICK_TITLE_FILE,
        })
    }
    pub fn title_file(&self) -> PathBuf { self.file("title") }
    pub fn name(&self) -> &'static str { self.kind.name() }
    pub fn a(&self) -> Auth { lock(&self.auth).clone() }
    pub fn connected(&self) -> bool { let a = lock(&self.auth); a.access.is_some() || a.refresh.is_some() }
    pub fn can_chat(&self) -> bool { let a = lock(&self.auth); self.kind.chat_scopes().iter().all(|s| a.scopes.contains(*s)) }
    pub fn can_followers(&self) -> bool { self.kind == Kind::Kick || lock(&self.auth).scopes.contains("moderator:read:followers") }

    fn save(&self) {
        let a = self.a();
        let on = a.access.is_some() || a.refresh.is_some();
        let id = if a.user_id.is_empty() { V::Null } else { a.user_id.into() };
        write_json(&self.file("config"), &json!({"version": 2, "enabled": on, "channel_name": a.login, "user_id": id,
            "access_token": protect(a.access.as_deref()), "refresh_token": protect(a.refresh.as_deref())}));
    }

    /// Forget the tokens now; revoke the old one in the background.
    pub fn disconnect(&self) {
        let tok = {
            let mut a = lock(&self.auth);
            let tok = a.access.take();
            *a = Auth::default();
            tok
        };
        self.save();
        if let Some(tok) = tok {
            let http = self.http.clone();
            let req = if self.kind == Kind::Twitch { Req::post("https://id.twitch.tv/oauth2/revoke").field("client_id", TWITCH_CLIENT_ID) }
                      else { Req::post(format!("{KICK_RELAY}/revoke")) };
            spawn(move || { http(req.field("token", tok).timeout(6)); });
        }
    }

    // ------------------------------------------------------------ sign-in
    /// You approve it on the platform's own site, and the browser comes back to this PC with a one-time code (OAuth
    /// with PKCE). Twitch needs no secret for that; Kick does, so its last step goes through the relay.
    pub fn start_sign_in(&self) -> Result<Flow, &'static str> {
        use base64::Engine;
        use sha2::Digest;
        let enc = |b: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b);
        let rand = |n: usize| -> Result<String, &'static str> { let mut b = vec![0; n]; getrandom::fill(&mut b).map_err(|_| "refused")?; Ok(enc(&b)) };
        let (verifier, state) = (rand(48)?, rand(24)?);
        let port = self.kind.port();
        // "localhost" can also mean ::1, where another program (a web developer's test server, say) would get the answer
        let taken = std::net::TcpStream::connect_timeout(&(std::net::Ipv6Addr::LOCALHOST, port).into(), Duration::from_millis(300)).is_ok();
        let srv = exclusive_listener(port).filter(|_| !taken).ok_or("busy")?;
        let mut scope: Vec<&str> = self.kind.needs().iter().chain(self.kind.chat_scopes()).copied().collect();
        if self.kind == Kind::Twitch { scope.push("moderator:read:followers") }
        scope.sort();
        let site = if self.kind == Kind::Twitch { "https://id.twitch.tv/oauth2/authorize" } else { "https://id.kick.com/oauth/authorize" };
        let uri = url::Url::parse_with_params(site, [("response_type", "code"), ("client_id", self.kind.client_id()),
            ("redirect_uri", &self.kind.redirect()), ("scope", &scope.join(" ")), ("code_challenge", &enc(&sha2::Sha256::digest(&verifier))),
            ("code_challenge_method", "S256"), ("state", &state)]).unwrap();
        Ok(Flow { uri: uri.into(), expires_at: now() + 600.0, srv, verifier, state })
    }

    /// Wait until you approve it in the browser.
    pub fn finish_sign_in(&self, f: Flow, cancel: &AtomicBool) -> Result<(), &'static str> {
        let got = loop {
            if cancel.load(Ordering::Relaxed) { return Err("cancelled") }
            if now() > f.expires_at { return Err("expired") }
            match f.srv.accept() {
                Ok((s, _)) => if let Some(q) = answer_browser(s, self.kind.back_path(), &f.state) { break q },
                Err(_) => std::thread::sleep(Duration::from_millis(100)),
            }
        };
        drop(f.srv);
        let get = |k: &str| got.iter().find(|x| x.0 == k).map(|x| x.1.as_str()).unwrap_or("");
        if get("code").is_empty() { return Err(if get("error") == "access_denied" { "denied" } else { "refused" }) }
        let (st, t) = (self.http)(self.token_request().field("grant_type", "authorization_code").field("code", get("code"))
            .field("redirect_uri", self.kind.redirect()).field("code_verifier", f.verifier));
        if st == 200 && !t.s("access_token").is_empty() { return self.accept(&t) }
        Err(if st == 0 { "offline" } else { "refused" })
    }

    fn token_request(&self) -> Req {
        if self.kind == Kind::Twitch { Req::post("https://id.twitch.tv/oauth2/token").field("client_id", TWITCH_CLIENT_ID) } else { Req::post(format!("{KICK_RELAY}/token")) }
    }

    /// Who a token belongs to: (status, still valid, belongs to this app with the permission we need, answer).
    fn check(&self, tok: &str) -> (u16, bool, bool, V) {
        let (st, d) = if self.kind == Kind::Twitch {
            (self.http)(Req::get("https://id.twitch.tv/oauth2/validate").auth(format!("OAuth {tok}")).timeout(8))
        } else {
            let mut r = Req::post("https://id.kick.com/oauth/token/introspect").auth(format!("Bearer {tok}")).timeout(8);
            r.form = Some(vec![]);
            let (st, mut d) = (self.http)(r);
            (st, d["data"].take())
        };
        let ours = d.s("client_id") == self.kind.client_id() && { let s = scopes(&d); self.kind.needs().iter().all(|n| s.contains(*n)) };
        (st, st == 200 && !d.is_null() && (self.kind == Kind::Twitch || d.b("active")), ours, d)
    }

    fn expiry(&self, d: &V) -> f64 {
        let e = if self.kind == Kind::Twitch { d.n("expires_in") } else { d.n("exp") };
        if e <= 0.0 { 0.0 } else if self.kind == Kind::Twitch { now() + e } else { e }
    }

    /// Keep new tokens only after the platform confirms they belong to this app and carry the permission we asked for.
    fn accept(&self, t: &V) -> Result<(), &'static str> {
        let _g = lock(&self.upkeep);
        let (st, active, ours, info) = self.check(t.s("access_token"));
        if st != 200 { return Err(if st == 0 { "offline" } else { "refused" }) }
        if !active || !ours { return Err("wrong_token") }
        let before = self.a();
        {
            let mut a = lock(&self.auth);
            a.access = Some(t.s("access_token").into());
            a.refresh = Some(t.s("refresh_token").to_string()).filter(|r| !r.is_empty());
            a.scopes = scopes(&info);
            a.expires_at = self.expiry(&info);
            a.validated_at = now();
            if self.kind == Kind::Twitch { a.user_id = id_str(&info["user_id"]); a.login = info.s("login").into() }
        }
        if self.kind == Kind::Kick && !self.whoami() {
            *lock(&self.auth) = before;
            return Err("refused");
        }
        lock(&self.auth).lost_login = false;
        self.save();
        Ok(())
    }

    fn whoami(&self) -> bool {
        let (_, d) = self.call(Req::get(format!("{KICK_API}/v1/channels")), true);
        let c = &d["data"][0];
        let mut a = lock(&self.auth);
        if c.is_object() { a.user_id = id_str(&c["broadcaster_user_id"]); a.login = c.s("slug").into() }
        c.is_object() && !a.user_id.is_empty() && !a.login.is_empty()
    }

    // ------------------------------------------------------------ token upkeep (both need the `upkeep` lock)
    fn sign_out_lost(&self) {
        { let mut a = lock(&self.auth); a.access = None; a.refresh = None; a.lost_login = true; }
        self.save();
    }

    fn refresh(&self) -> bool {
        let Some(old) = self.a().refresh else { return false };
        let (st, d) = (self.http)(self.token_request().field("grant_type", "refresh_token").field("refresh_token", &old));
        if self.a().refresh.as_ref() != Some(&old) { return false } // you disconnected meanwhile
        if st == 200 && !d.s("access_token").is_empty() {
            {
                let mut a = lock(&self.auth);
                a.access = Some(d.s("access_token").into());
                if !d.s("refresh_token").is_empty() { a.refresh = Some(d.s("refresh_token").into()) }
                a.expires_at = now() + Some(d.n("expires_in")).filter(|x| *x > 0.0).unwrap_or(14000.0);
                a.validated_at = now();
                let s = scopes(&d);
                if !s.is_empty() { a.scopes = s }
            }
            self.save();
            return true;
        }
        if st == 400 || st == 401 { self.sign_out_lost() }
        false
    }

    pub fn validate(&self, force: bool) -> bool {
        let a = self.a();
        if a.access.is_none() && a.refresh.is_none() { return false }
        let fresh = |a: &Auth| !force && a.access.is_some() && !a.user_id.is_empty() && now() - a.validated_at < 3000.0
            && now() < if a.expires_at == 0.0 && self.kind == Kind::Twitch { f64::MAX } else { a.expires_at - 600.0 };
        if fresh(&a) { return true } // the usual case: no waiting at all
        let _g = lock(&self.upkeep);
        let a = self.a();
        if fresh(&a) { return true }
        let mut expired = a.access.is_none();
        if let Some(tok) = a.access.as_ref().filter(|_| force || now() - a.validated_at > 3000.0 || a.expires_at == 0.0) {
            let (st, active, ours, d) = self.check(tok);
            if self.a().access.as_ref() != Some(tok) { return false } // you disconnected meanwhile
            if active {
                if !ours { self.sign_out_lost(); return false } // permission was changed or removed
                let changed = {
                    let mut a = lock(&self.auth);
                    a.validated_at = now();
                    a.scopes = scopes(&d);
                    a.expires_at = self.expiry(&d);
                    let (id, login) = (id_str(&d["user_id"]), d.s("login").to_string());
                    let changed = self.kind == Kind::Twitch && !id.is_empty() && (&id, &login) != (&a.user_id, &a.login);
                    if changed { a.user_id = id; a.login = login }
                    changed
                };
                if changed { self.save() }
            } else if st == 200 || st == 401 {
                expired = true;
            } else {
                return st == 0; // offline: keep the token, the request will be retried
            }
        }
        let a = self.a();
        if (expired || (a.expires_at > 0.0 && now() > a.expires_at - 600.0)) && !self.refresh() && (expired || now() > a.expires_at) { return false }
        let a = self.a();
        if !a.user_id.is_empty() { return true }
        if self.kind == Kind::Kick { return self.whoami() }
        let (_, _, ours, d) = self.check(a.access.as_deref().unwrap_or(""));
        if ours { let mut a = lock(&self.auth); a.user_id = id_str(&d["user_id"]); a.login = d.s("login").into(); a.scopes = scopes(&d) }
        ours
    }

    /// An API request; an expired token is renewed once and the request sent again.
    fn call(&self, req: Req, held: bool) -> (u16, V) {
        let tok = self.a().access.unwrap_or_default();
        let (st, d) = (self.http)(req.clone().auth(format!("Bearer {tok}")));
        if st != 401 { return (st, d) }
        let renewed = {
            let _g = (!held).then(|| lock(&self.upkeep));
            self.a().access.is_some_and(|a| a != tok) || self.refresh() // another request may have renewed it already
        };
        if !renewed { return (st, d) }
        (self.http)(req.auth(format!("Bearer {}", self.a().access.unwrap_or_default())))
    }

    fn api(&self, req: Req) -> (u16, V) { self.call(req, false) }
    /// Signed in, with the account's id; None when that can't be checked right now.
    fn ready(&self) -> Option<String> { self.validate(false).then(|| self.a().user_id).filter(|u| !u.is_empty()) }

    // ------------------------------------------------------------ categories
    fn save_categories(&self) {
        let c = V::Object(lock(&self.categories).clone());
        write_json(&self.file("cache"), &c);
    }

    /// The remembered category for `game` if it's still good (otherwise it's dropped).
    fn cached(&self, game: &str) -> Option<V> {
        let key = name_key(game);
        let mut all = lock(&self.categories);
        let e = all.get_mut(&key)?;
        let legacy = e.b("legacy");
        let good = if e.b("fallback") { !legacy && e["mv"] == MATCH_VERSION && now() - e.n("at") < FALLBACK_TTL }
                   else { !legacy || same_game(&self.kind.query(game), e.s("name")) };
        if good && !legacy { return Some(e.clone()) }
        let out = if good {
            e.as_object_mut()?.remove("legacy");
            e["at"] = now().into();
            Some(e.clone())
        } else {
            all.remove(&key);
            None
        };
        drop(all);
        self.save_categories();
        out
    }

    /// Ask the platform. None if it couldn't be reached.
    fn lookup(&self, query: &str) -> Option<V> {
        let mut names: Vec<String> = vec![];
        for n in known_names(query) { // today's name first, then older names the platform may still use
            let bare = strip_edition(&n);
            for q in [Some(n.clone()), Some(bare.clone()), numeral_variant(&n), numeral_variant(&bare)].into_iter().flatten() {
                if !names.iter().any(|x| name_key(x) == name_key(&q)) { names.push(q) }
            }
        }
        let art = if self.kind == Kind::Twitch { "box_art_url" } else { "thumbnail" };
        let hit = |i: &V| Some(json!({"id": id_str(&i["id"]), "name": i["name"], "art": i.s(art), "fallback": false}));
        let ok = |i: &&V| !id_str(&i["id"]).is_empty() && !i.s("name").is_empty();
        let best = |d: &V, exact: &str| -> Option<V> {
            let items: Vec<&V> = d.list("data").iter().filter(ok).collect();
            items.iter().find(|i| name_key(i.s("name")) == name_key(exact)).or_else(|| items.iter().find(|i| same_game(query, i.s("name")))).and_then(|i| hit(i))
        };
        let none = || Some(json!({"id": self.kind.fallback().0, "name": self.kind.fallback().1, "art": "", "fallback": true}));
        if self.kind == Kind::Kick {
            // /v1 is the older word search: Kick calls it deprecated, so it's only a second try and may disappear
            for (path, key) in [("/v2/categories", "name"), ("/v1/categories", "q")] {
                for q in &names {
                    let (st, d) = self.api(Req::get(format!("{KICK_API}{path}")).q(key, q.replace(',', " ")));
                    if matches!(st, 0 | 401 | 403 | 429) || st >= 500 { return None }
                    if st == 200 { if let Some(b) = best(&d, q) { return Some(b) } }
                }
            }
            return none();
        }
        for q in &names {
            let (st, d) = self.api(Req::get(format!("{HELIX}/games")).q("name", q));
            if st == 200 { if let Some(g) = d.list("data").iter().filter(ok).find(|g| same_game(query, g.s("name"))) { return hit(g) } }
            else if st != 400 { return None } // offline or an error: don't remember anything
        }
        for n in known_names(query) {
            let (st, d) = self.api(Req::get(format!("{HELIX}/search/categories")).q("query", &n).q("first", 20));
            if st != 200 { return None }
            if let Some(b) = best(&d, &n) { return Some(b) }
        }
        // Last try: the name before a subtitle, when Twitch lists it under exactly that name. Two words at
        // least, so a bare series name like "Halo" is never picked for a spin-off.
        let clean = clean_name(query);
        let head = re!(r"\s*(?::|\s[-\u{2013}\u{2014}]\s)\s*").splitn(&clean, 2).next().unwrap_or("").to_string();
        if head != clean && words(&head).len() >= 2 {
            for q in [Some(head.clone()), numeral_variant(&head)].into_iter().flatten() {
                let (st, d) = self.api(Req::get(format!("{HELIX}/games")).q("name", q));
                if st == 200 { if let Some(g) = d.list("data").iter().filter(ok).find(|g| category_matches(&head, g.s("name"))) { return hit(g) } }
                else if st != 400 { return None }
            }
        }
        none()
    }

    pub fn find_category(&self, game: &str) -> Option<(String, String)> {
        let pair = |e: &V| (id_str(&e["id"]), e.s("name").to_string());
        if let Some(e) = self.cached(game) { return Some(pair(&e)) }
        let mut e = self.lookup(&self.kind.query(game))?;
        e["at"] = now().into();
        e["mv"] = MATCH_VERSION.into();
        let out = pair(&e);
        lock(&self.categories).insert(name_key(game), e);
        self.save_categories();
        Some(out)
    }

    /// The game's Twitch box art (portrait cover).
    pub fn box_art(&self, game: &str, w: u32, h: u32) -> Option<String> {
        let mut e = self.cached(game);
        if e.is_none() && self.ready().is_some() { self.find_category(game); e = self.cached(game) }
        let mut e = e.filter(|e| !e.b("fallback"))?;
        if e["art"].is_null() && self.ready().is_some() {
            let (st, d) = self.api(Req::get(format!("{HELIX}/games")).q("id", id_str(&e["id"])));
            if st == 200 && d["data"][0].is_object() {
                e["art"] = d["data"][0].s("box_art_url").into();
                lock(&self.categories).insert(name_key(game), e.clone());
                self.save_categories();
            }
        }
        Some(e.s("art")).filter(|a| !a.is_empty()).map(|a| a.replace("{width}", &w.to_string()).replace("{height}", &h.to_string()))
    }

    // ------------------------------------------------------------ the channel
    /// Change the channel; what's empty is never sent. Returns the HTTP status (204 = done).
    fn patch(&self, category: Option<&str>, title: &str, tags: &V) -> u16 {
        let tw = self.kind == Kind::Twitch;
        let mut b = Map::new();
        if let Some(c) = category { b.insert(if tw { "game_id" } else { "category_id" }.into(), if tw { c.into() } else { c.parse::<i64>().unwrap_or(0).into() }); }
        if !title.is_empty() { b.insert(if tw { "title" } else { "stream_title" }.into(), title.into()); }
        if tags.as_array().is_some_and(|t| !t.is_empty()) { b.insert(if tw { "tags" } else { "custom_tags" }.into(), tags.clone()); }
        let req = if tw { Req::new("PATCH", format!("{HELIX}/channels")).q("broadcaster_id", self.a().user_id) } else { Req::new("PATCH", format!("{KICK_API}/v1/channels")) };
        let st = self.api(req.json(V::Object(b))).0;
        if st == 204 && !title.is_empty() { lock(&self.auth).last_title = title.into() }
        st
    }

    fn unreachable(&self) -> String {
        if self.connected() { format!("Can't reach {}", self.name()) } else { format!("Please reconnect {}", self.name()) }
    }

    /// Set the channel's category for `game` (None = Just Chatting), plus the profile's title and tags if it
    /// has them. Returns the category's name.
    pub fn apply(&self, game: Option<&str>, profile: &V) -> Result<String, String> {
        if !self.connected() { return Err(format!("{} isn't connected", self.name())) }
        if self.ready().is_none() { return Err(self.unreachable()) }
        let jc = self.kind.just_chatting();
        let Some((id, name)) = (match game { None => Some((jc.0.into(), jc.1.into())), Some(g) => self.find_category(g) }) else {
            return Err(format!("Can't reach {}", self.name()));
        };
        match self.patch(Some(&id), profile.s("title").trim(), &profile["tags"]) {
            204 => { lock(&self.auth).app_set_id = Some(id); Ok(name) }
            0 => Err(format!("Can't reach {}", self.name())),
            st => Err(format!("{} said no (error {st})", self.name())),
        }
    }

    pub fn set_title(&self, title: &str) -> bool { self.ready().is_some() && self.patch(None, title, &V::Null) == 204 }

    fn kick_channel(&self) -> Option<V> {
        self.ready()?;
        let (st, mut d) = self.api(Req::get(format!("{KICK_API}/v1/channels")));
        Some(d["data"][0].take()).filter(|c| st == 200 && c.is_object())
    }

    /// The channel as it's set right now, None if it can't be read.
    pub fn get_channel(&self) -> Option<Channel> {
        let tags = |v: &V, k: &str| v.list(k).iter().filter_map(|t| t.as_str().map(String::from)).collect();
        if self.kind == Kind::Twitch {
            let id = self.ready()?;
            let (st, d) = self.api(Req::get(format!("{HELIX}/channels")).q("broadcaster_id", id));
            let c = &d["data"][0];
            return (st == 200 && c.is_object()).then(|| Channel { game_id: id_str(&c["game_id"]), game_name: c.s("game_name").into(), title: c.s("title").into(), tags: tags(c, "tags") });
        }
        let c = self.kick_channel()?;
        let mut game_id = id_str(&c["category"]["id"]);
        if game_id == "0" { game_id.clear() }
        let mut title = c.s("stream_title").to_string();
        let mut a = lock(&self.auth);
        if !c["stream"].b("is_live") { // offline, Kick reports both as blank whatever they are: not a change you made
            if game_id.is_empty() { game_id = a.app_set_id.clone().unwrap_or_default() }
            if title.is_empty() { title = a.last_title.clone() }
        }
        if !title.is_empty() { a.last_title = title.clone() }
        Some(Channel { game_id, game_name: c["category"].s("name").into(), title, tags: tags(&c["stream"], "custom_tags") })
    }

    /// None if it can't be checked right now.
    pub fn stream_info(&self) -> Option<StreamInfo> {
        if self.kind == Kind::Kick {
            let c = self.kick_channel()?;
            let s = &c["stream"];
            return Some(if s.b("is_live") { StreamInfo { live: true, viewers: s.n("viewer_count") as i64, since: unix_time(s.s("start_time")) } } else { Default::default() });
        }
        let id = self.ready()?;
        let (st, d) = self.api(Req::get(format!("{HELIX}/streams")).q("user_id", id));
        if st != 200 { return None }
        let live = d["data"].as_array()?.iter().find(|x| x["type"].as_str().unwrap_or("live") == "live");
        Some(live.map_or_else(Default::default, |s| StreamInfo { live: true, viewers: s.n("viewer_count") as i64, since: unix_time(s.s("started_at")) }))
    }

    /// Newest followers (id, name), newest first. Kick only publishes how many you have, not who: each new
    /// highest count is one entry.
    pub fn followers(&self) -> Option<Vec<(String, String)>> {
        if self.kind == Kind::Kick {
            let c = kick_site(&self.http, &self.a().login)?;
            let n = c.n("followers_count") as i64;
            return (!c["followers_count"].is_null()).then(|| ((n - 20).max(0) + 1..=n).rev().map(|i| (i.to_string(), "Someone".into())).collect());
        }
        let id = self.ready().filter(|_| self.can_followers())?;
        let (st, d) = self.api(Req::get(format!("{HELIX}/channels/followers")).q("broadcaster_id", id).q("first", 20));
        if st != 200 { return None }
        Some(d["data"].as_array()?.iter().map(|x| {
            let name = [x.s("user_name"), x.s("user_login"), "Someone"].into_iter().find(|n| !n.is_empty()).unwrap();
            (id_str(&x["user_id"]), name.to_string())
        }).collect())
    }

    /// Ask Twitch to tell this WebSocket session about new followers the moment they follow.
    pub fn subscribe_follows(&self, session: &str) -> bool {
        let Some(id) = self.ready() else { return false };
        self.api(Req::post(format!("{HELIX}/eventsub/subscriptions")).json(json!({"type": "channel.follow", "version": "2",
            "condition": {"broadcaster_user_id": id, "moderator_user_id": id}, "transport": {"method": "websocket", "session_id": session}}))).0 == 202
    }

    // ------------------------------------------------------------ chat: Err says why it failed
    fn chat_call(&self, make: impl FnOnce(&str) -> Req) -> Reply {
        let Some(id) = self.ready() else { return Err(self.unreachable()) };
        let (st, d) = self.api(make(&id));
        match st {
            0 => Err(format!("Can't reach {}", self.name())),
            200..300 => Ok(d),
            _ if !d.s("message").is_empty() => Err(format!("{}: {}", self.name(), d.s("message"))),
            _ => Err(format!("{}: error {st}", self.name())),
        }
    }

    pub fn send_chat(&self, text: &str) -> Result<(), String> {
        let d = self.chat_call(|id| if self.kind == Kind::Twitch {
            Req::post(format!("{HELIX}/chat/messages")).json(json!({"broadcaster_id": id, "sender_id": id, "message": text}))
        } else {
            Req::post(format!("{KICK_API}/v1/chat")).json(json!({"broadcaster_user_id": id.parse::<i64>().unwrap_or(0), "content": text, "type": "user"}))
        })?;
        let got = if d["data"].is_array() { &d["data"][0] } else { &d["data"] };
        if got.b("is_sent") { return Ok(()) }
        let why = got["drop_reason"].s("message");
        Err(format!("{}: {}", self.name(), if why.is_empty() { "the message wasn't sent" } else { why }))
    }

    fn moderate(&self, method: &str, uid: &str, minutes: Option<u32>) -> Result<(), String> {
        self.chat_call(|id| if self.kind == Kind::Twitch {
            let r = Req::new(method, format!("{HELIX}/moderation/bans")).q("broadcaster_id", id).q("moderator_id", id);
            if method == "DELETE" { return r.q("user_id", uid) }
            let mut data = json!({"user_id": uid});
            if let Some(m) = minutes { data["duration"] = (m * 60).into() }
            r.json(json!({"data": data}))
        } else {
            let n = |s: &str| s.parse::<i64>().unwrap_or(0);
            let mut b = json!({"broadcaster_user_id": n(id), "user_id": n(uid)});
            if let Some(m) = minutes { b["duration"] = m.into() } // Kick counts minutes
            Req::new(method, format!("{KICK_API}/v1/moderation/bans")).json(b)
        }).map(|_| ())
    }
    /// Time `uid` out for `minutes`, or ban them when it's None.
    pub fn ban(&self, uid: &str, minutes: Option<u32>) -> Result<(), String> { self.moderate("POST", uid, minutes) }
    pub fn unban(&self, uid: &str) -> Result<(), String> { self.moderate("DELETE", uid, None) }

    /// Badge images. Twitch: "set/version" -> url (global ones and your channel's own). Kick: months -> url of
    /// the channel's subscriber badges.
    pub fn chat_badges(&self) -> Vec<(String, String)> {
        let mut out = vec![];
        if self.kind == Kind::Kick {
            let d = kick_site(&self.http, &self.a().login).unwrap_or(V::Null);
            for b in d.list("subscriber_badges") {
                let src = b["badge_image"].s("src");
                if b.n("months") > 0.0 && KICK_CDN.iter().any(|c| src.starts_with(c)) { out.push(((b.n("months") as i64).to_string(), src.into())) }
            }
            return out;
        }
        let Some(id) = self.ready() else { return out };
        for req in [Req::get(format!("{HELIX}/chat/badges/global")), Req::get(format!("{HELIX}/chat/badges")).q("broadcaster_id", id)] {
            for set in self.api(req).1.list("data") {
                for v in set.list("versions") {
                    if v.s("image_url_1x").starts_with("https://") { out.push((format!("{}/{}", set.s("set_id"), v.s("id")), v.s("image_url_1x").into())) }
                }
            }
        }
        out
    }
}

const KICK_TITLE_FILE: &str = "kick_title_before_game.json";

/// Permissions in an answer: Twitch sends a list ("scopes" or "scope"), Kick a string.
fn scopes(d: &V) -> HashSet<String> {
    let v = if d["scopes"].is_array() { &d["scopes"] } else { &d["scope"] };
    match v {
        V::Array(a) => a.iter().filter_map(|s| s.as_str().map(String::from)).collect(),
        V::String(s) => s.split_whitespace().map(String::from).collect(),
        _ => HashSet::new(),
    }
}

/// A channel's public page data from kick.com (what a logged-out visitor's browser loads). The official API has
/// no chat room id, follower count or sub badges; without this only those are missing.
pub fn kick_site(http: &Http, slug: &str) -> Option<V> {
    if slug.is_empty() || !slug.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') { return None }
    let (st, d) = http(Req::get(format!("https://kick.com/api/v2/channels/{slug}")));
    (st == 200 && d.is_object()).then_some(d)
}

/// A local port nobody else can share (Windows lets another program in unless you ask for that).
fn exclusive_listener(port: u16) -> Option<TcpListener> {
    use std::os::windows::io::FromRawSocket;
    use windows_sys::Win32::Networking::WinSock::*;
    static START: std::sync::Once = std::sync::Once::new();
    START.call_once(|| { let _ = TcpListener::bind(("127.0.0.1", 0)); }); // Rust's own socket set-up
    unsafe {
        let s = WSASocketW(AF_INET as i32, SOCK_STREAM, IPPROTO_TCP, std::ptr::null(), 0, WSA_FLAG_OVERLAPPED | WSA_FLAG_NO_HANDLE_INHERIT);
        if s == INVALID_SOCKET { return None }
        let l = TcpListener::from_raw_socket(s as u64); // closes the socket on every way out
        let one = 1i32;
        let addr = SOCKADDR_IN { sin_family: AF_INET, sin_port: port.to_be(), sin_addr: IN_ADDR { S_un: IN_ADDR_0 { S_addr: u32::from_ne_bytes([127, 0, 0, 1]) } }, sin_zero: [0; 8] };
        let ok = setsockopt(s, SOL_SOCKET, SO_EXCLUSIVEADDRUSE, &one as *const i32 as *const u8, 4) == 0
            && bind(s, &addr as *const SOCKADDR_IN as *const SOCKADDR, size_of::<SOCKADDR_IN>() as i32) == 0 && listen(s, 8) == 0;
        (ok && l.set_nonblocking(true).is_ok()).then_some(l)
    }
}

/// The browser coming back from Kick. Only an answer with our own one-time `state` counts.
fn answer_browser(mut s: std::net::TcpStream, back: &str, state: &str) -> Option<Vec<(String, String)>> {
    let _ = s.set_nonblocking(false);
    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
    let mut buf = vec![0; 8192];
    let mut n = 0;
    while n < buf.len() && !buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
        match s.read(&mut buf[n..]) { Ok(0) | Err(_) => break, Ok(k) => n += k }
    }
    let head = String::from_utf8_lossy(&buf[..n]).into_owned();
    let path = head.strip_prefix("GET ").and_then(|h| h.split(' ').next()).unwrap_or("");
    let u = url::Url::parse(&format!("http://localhost{path}")).ok();
    let q: Vec<(String, String)> = u.iter().flat_map(|u| u.query_pairs().into_owned()).collect();
    let ok = u.is_some_and(|u| u.path() == back) && q.iter().any(|(k, v)| k == "state" && v == state);
    let body = if ok { include_str!("signed_in.html") } else { "Not found" };
    let _ = write!(s, "HTTP/1.1 {}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                   if ok { "200 OK" } else { "404 Not Found" }, body.len());
    ok.then_some(q)
}

pub fn all(dir: &std::path::Path, http: &Http) -> [Arc<Platform>; 2] {
    Kind::ALL.map(|k| Arc::new(Platform::new(k, dir.to_path_buf(), http.clone())))
}
