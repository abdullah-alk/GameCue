//! Live chat, stream events, new followers and viewers. Everything is passed on the moment it arrives. Each one
//! only runs while it's switched on: off = no thread and no connection.
use crate::platform::{KICK_CDN, Kind, Platform, StreamInfo, kick_site};
use crate::util::*;
use serde_json::{Value as V, json};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use tungstenite::{Message, WebSocket, client::IntoClientRequest, stream::MaybeTlsStream};

pub enum Out {
    State(&'static str),
    Msg(V),
    /// One person's messages (their login), or everyone's.
    Clear(Option<String>),
    Delete(String),
    Event(V),
    Viewers(Option<StreamInfo>),
}
pub type Post = Arc<dyn Fn(Out) + Send + Sync>;
type Res<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Stops a tool at once, also while it waits for its connection.
#[derive(Clone, Default)]
pub struct Stop(Arc<(Mutex<(bool, Option<TcpStream>)>, Condvar)>);
impl Stop {
    pub fn stop(&self) {
        let mut s = lock(&self.0.0);
        s.0 = true;
        if let Some(c) = s.1.take() { let _ = c.shutdown(Shutdown::Both); }
        self.0.1.notify_all();
    }
    fn stopped(&self) -> bool { lock(&self.0.0).0 }
    /// True when it was stopped while waiting.
    fn wait(&self, d: Duration) -> bool {
        let s = lock(&self.0.0);
        self.0.1.wait_timeout_while(s, d, |s| !s.0).unwrap_or_else(|e| e.into_inner()).0.0
    }
    fn hold(&self, c: &TcpStream) {
        let mut s = lock(&self.0.0);
        if s.0 { let _ = c.shutdown(Shutdown::Both); } else { s.1 = c.try_clone().ok() }
    }
}

fn dial(host: &str, port: u16, stop: &Stop, idle: u64) -> Res<TcpStream> {
    let mut last = None;
    for a in (host, port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&a, Duration::from_secs(8)) {
            Ok(s) => {
                s.set_nodelay(true)?;
                s.set_read_timeout(Some(Duration::from_secs(idle)))?;
                s.set_write_timeout(Some(Duration::from_secs(15)))?;
                stop.hold(&s);
                return Ok(s);
            }
            Err(e) => last = Some(e),
        }
    }
    Err(last.map_or("no address".into(), Into::into))
}

type Ws = WebSocket<MaybeTlsStream<TcpStream>>;
fn websocket(url: &str, origin: &str, hosts: &str, stop: &Stop, idle: u64) -> Res<Ws> {
    let u = url::Url::parse(url)?;
    let host = u.host_str().unwrap_or("");
    if u.scheme() != "wss" || !host.ends_with(hosts) { return Err("not the platform's address".into()) }
    let mut req = url.into_client_request()?;
    if !origin.is_empty() { req.headers_mut().insert("Origin", origin.parse()?); }
    let cfg = tungstenite::protocol::WebSocketConfig::default().max_message_size(Some(4 << 20));
    let s = dial(host, u.port().unwrap_or(443), stop, idle)?;
    Ok(tungstenite::client_tls_with_config(req, s, Some(cfg), None).map_err(|e| e.to_string())?.0)
}

/// Keeps a connection open: `session` reads until it ends, then it's opened again, waiting longer while it fails.
fn keep(stop: &Stop, mut session: impl FnMut(&mut u64) -> Res, mut lost: impl FnMut()) {
    let mut wait = 1;
    while !stop.stopped() {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| session(&mut wait)));
        if stop.stopped() { return }
        lost();
        if stop.wait(Duration::from_secs(wait)) { return }
        wait = (wait * 2).min(60);
    }
}

// ---------------------------------------------------------------- emotes
/// 7TV and BetterTTV names: code -> (moving image, still image). The page loads the images themselves.
type Names = HashMap<String, (String, String)>;

/// The names, and whether every list answered.
fn load_names(http: &Http, kind: Kind, user_id: &str) -> (Names, bool) {
    let whole = std::cell::Cell::new(true);
    let get = |u: String| { // big lists: a slow connection gets the time
        let (st, d) = http(Req::get(u).timeout(40));
        if st == 0 || st == 429 || st >= 500 { whole.set(false) }
        d
    };
    let mut out = Names::new();
    let mut bttv = get("https://api.betterttv.net/3/cached/emotes/global".into()).as_array().cloned().unwrap_or_default();
    if kind == Kind::Twitch { // BetterTTV has no Kick channels, only its global emotes work there
        let u = get(format!("https://api.betterttv.net/3/cached/users/twitch/{user_id}"));
        bttv.extend(u.list("channelEmotes").iter().chain(u.list("sharedEmotes")).cloned());
    }
    for e in &bttv {
        let id = e.s("id");
        if !e.s("code").is_empty() && !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric()) {
            let url = format!("https://cdn.betterttv.net/emote/{id}/");
            out.insert(e.s("code").into(), (format!("{url}1x"), format!("{url}{}", if e.b("animated") { "static/1x.webp" } else { "1x" })));
        }
    }
    let global = get("https://7tv.io/v3/emote-sets/global".into());
    let mine = get(format!("https://7tv.io/v3/users/{}/{user_id}", kind.key()));
    for e in global.list("emotes").iter().chain(mine["emote_set"].list("emotes")) { // last: a channel's 7TV emote wins
        let host = &e["data"]["host"];
        let base = host.s("url").trim_start_matches("https:");
        let has = |n: &str| host.list("files").iter().any(|f| f.s("name") == n);
        if e.s("name").is_empty() || !base.starts_with("//cdn.7tv.app/") || !has("1x.webp") { continue }
        let still = if e["data"].b("animated") { "1x_static.webp" } else { "1x.webp" };
        out.insert(e.s("name").into(), (format!("https:{base}/1x.webp"), format!("https:{base}/{still}")));
    }
    (out, whole.get())
}

/// Split a message into ["t", text] and ["e", image, code, still image] parts. Twitch's own emotes come by
/// position in the emotes tag; 7TV/BetterTTV emotes are whole words found in `names`.
fn chat_parts(text: &str, tag: &str, names: &Names, out: &mut Vec<V>) {
    fn plain(out: &mut Vec<V>, s: &str) {
        if s.is_empty() { return }
        if let Some(V::Array(a)) = out.last_mut().filter(|p| p[0] == "t") {
            a[1] = format!("{}{s}", a[1].as_str().unwrap_or("")).into();
        } else {
            out.push(json!(["t", s]));
        }
    }
    let words = |out: &mut Vec<V>, s: &str| for w in s.split_inclusive(char::is_whitespace) {
        let bare = w.trim_end();
        match names.get(bare).filter(|_| !bare.is_empty()) {
            Some((url, still)) => { out.push(json!(["e", url, bare, still])); plain(out, &w[bare.len()..]) }
            None => plain(out, w),
        }
    };
    let mut spans: Vec<(usize, usize, &str)> = tag.split('/').filter_map(|p| p.split_once(':'))
        .filter(|(id, _)| !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
        .flat_map(|(id, r)| r.split(',').filter_map(move |r| { let (a, b) = r.split_once('-')?; Some((a.parse().ok()?, b.parse().ok()?, id)) })).collect();
    spans.sort();
    let chars: Vec<char> = text.chars().collect();
    let part = |a: usize, b: usize| chars[a..b].iter().collect::<String>();
    let mut i = 0;
    for (a, b, id) in spans {
        if a < i || b < a || b >= chars.len() { continue }
        words(out, &part(i, a));
        let url = |k: &str| format!("https://static-cdn.jtvnw.net/emoticons/v2/{id}/{k}/dark/1.0");
        out.push(json!(["e", url("default"), part(a, b + 1), url("static")]));
        i = b + 1;
    }
    words(out, &part(i, chars.len()));
}

// ---------------------------------------------------------------- chat
/// Reads your channel's chat like a visitor would, without signing in. Messages go to the chat; subs, gifts,
/// raids and cheers also go to the activity feed.
pub struct Chat { kind: Kind, login: String, post: Post, http: Http, images: Option<Mutex<(Names, HashMap<String, String>)>>, stop: Stop }

impl Chat {
    pub fn start(api: Arc<Platform>, http: Http, images: bool, post: Post) -> (Stop, String) {
        let a = api.a();
        let stop = Stop::default();
        let c = Arc::new(Chat { kind: api.kind, login: a.login.to_lowercase(), post, http, images: images.then(Default::default), stop: stop.clone() });
        let login = c.login.clone();
        if images { // loaded beside the chat, which never waits for it
            let c = c.clone();
            spawn(move || {
                for again in [30, 120, 600, 1800] { // a list that didn't load is asked for again
                    let (names, whole) = load_names(&c.http, c.kind, &a.user_id);
                    if let Some(i) = &c.images { lock(i).0.extend(names) }
                    if whole || c.stop.wait(Duration::from_secs(again)) { return }
                }
            });
        }
        if images {
            let c = c.clone();
            spawn(move || { let b = api.chat_badges().into_iter().collect(); if let Some(i) = &c.images { lock(i).1 = b } });
        }
        spawn(move || {
            (c.post)(Out::State("connecting"));
            keep(&c.stop, |wait| if c.kind == Kind::Twitch { c.twitch(wait) } else { c.kick(wait) }, || (c.post)(Out::State("offline")));
        });
        (stop, login)
    }

    fn event(&self, kind: &str, text: &str, msg: &str) { (self.post)(Out::Event(json!({"kind": kind, "text": text, "msg": msg}))) }

    fn parts(&self, text: &str, tag: &str, out: &mut Vec<V>) {
        match &self.images {
            Some(i) => chat_parts(text, tag, &lock(i).0, out),
            None => chat_parts(text, "", &Names::new(), out),
        }
    }

    // -------------------------------------------------------- Twitch (IRC over TLS)
    fn twitch(&self, wait: &mut u64) -> Res {
        let host = "irc.chat.twitch.tv";
        let raw = dial(host, 6697, &self.stop, 400)?; // Twitch pings about every 5 minutes
        let mut s = native_tls::TlsConnector::new()?.connect(host, raw).map_err(|e| e.to_string())?;
        let mut r = [0; 2];
        getrandom::fill(&mut r).map_err(|e| e.to_string())?;
        write!(s, "CAP REQ :twitch.tv/tags twitch.tv/commands\r\nPASS SCHMOOPIIE\r\nNICK justinfan{}\r\nJOIN #{}\r\n", 10000 + u16::from_le_bytes(r) as u32, self.login)?;
        let (mut buf, mut chunk) = (vec![], [0; 16384]);
        loop {
            let n = s.read(&mut chunk)?;
            if n == 0 { return Ok(()) }
            buf.extend_from_slice(&chunk[..n]);
            while let Some(i) = buf.windows(2).position(|w| w == b"\r\n") {
                let line = String::from_utf8_lossy(&buf[..i]).into_owned();
                buf.drain(..i + 2);
                if line.starts_with("PING") { s.write_all(b"PONG :tmi.twitch.tv\r\n")? } else if !self.line(&line) { return Ok(()) }
            }
            if buf.len() > 1 << 20 { return Err("line too long".into()) }
            *wait = 1;
        }
    }

    /// False when Twitch asks to connect again.
    fn line(&self, line: &str) -> bool {
        let (tags, nick, cmd, text) = parse_irc(line);
        let tag = |k: &str| tags.get(k).map(String::as_str).unwrap_or("");
        let name = if tag("display-name").is_empty() { nick.as_str() } else { tag("display-name") };
        let text = text.as_deref();
        match cmd.as_str() {
            "RECONNECT" => return false,
            "ROOMSTATE" | "366" => (self.post)(Out::State("connected")),
            "PRIVMSG" => if let Some(text) = text {
                let text = text.strip_prefix("\x01ACTION ").and_then(|t| t.strip_suffix('\x01')).unwrap_or(text);
                let mut m = self.irc_msg(&tags, &nick, name, text);
                if let Some(to) = tags.get("reply-parent-display-name") { m["reply"] = to.as_str().into() }
                (self.post)(Out::Msg(m));
                if !tag("bits").is_empty() {
                    let n = tag("bits").parse().unwrap_or(0);
                    self.event("cheer", &format!("{name} cheered {} bit{}", commas(n), if n == 1 { "" } else { "s" }), text);
                }
                if tag("first-msg") == "1" { self.event("first", &format!("{name} chatted for the first time"), text) } // their first message ever in this channel
            },
            "USERNOTICE" => {
                let kind = match tag("msg-id") {
                    "sub" | "resub" | "giftpaidupgrade" | "primepaidupgrade" => "sub", "subgift" | "submysterygift" => "gift",
                    "raid" => "raid", "announcement" => "note", _ => return true,
                };
                let mut m = self.irc_msg(&tags, &nick, name, text.unwrap_or(""));
                m["event"] = tag("system-msg").into();
                (self.post)(Out::Msg(m));
                self.event(kind, tag("system-msg"), text.unwrap_or(""));
            }
            "CLEARCHAT" => (self.post)(Out::Clear(text.map(str::to_lowercase))),
            "CLEARMSG" => (self.post)(Out::Delete(tag("target-msg-id").into())),
            _ => {}
        }
        true
    }

    fn irc_msg(&self, tags: &HashMap<String, String>, nick: &str, name: &str, text: &str) -> V {
        let tag = |k: &str| tags.get(k).map(String::as_str).unwrap_or("");
        let mut parts = vec![];
        self.parts(text, tag("emotes"), &mut parts);
        let badges: Vec<String> = self.images.as_ref().map(|i| {
            let i = lock(i);
            tag("badges").split(',').filter_map(|b| i.1.get(b).cloned()).take(4).collect()
        }).unwrap_or_default();
        json!({"id": tag("id"), "uid": tag("user-id"), "login": if tag("login").is_empty() { nick } else { tag("login") }, "name": name,
               "badges": badges, "color": tag("color"), "parts": parts})
    }

    // -------------------------------------------------------- Kick
    /// Read like a logged-out visitor on kick.com does (its official API only sends chat to web servers). Kick
    /// can change this without notice; the category, title and tags don't depend on it.
    fn kick(&self, wait: &mut u64) -> Res {
        const API: &str = "https://web.kick.com/api/v1/realtime";
        let site = kick_site(&self.http, &self.login).ok_or("no page")?;
        let (room, chan) = (id_str(&site["chatroom"]["id"]), id_str(&site["id"]));
        let mut b = [0u8; 16];
        getrandom::fill(&mut b).map_err(|e| e.to_string())?;
        b[6] = b[6] & 15 | 64;
        b[8] = b[8] & 63 | 128;
        let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
        let cid = format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..]);
        let token = || -> Res<String> {
            let d = (self.http)(Req::post(format!("{API}/auth/connection")).json(json!({"client_id": cid}))).1;
            Some(d["data"].s("token").to_string()).filter(|t| !t.is_empty()).ok_or("no token".into())
        };
        let d = (self.http)(Req::post(format!("{API}/connection")).json(json!({"client": {"id": cid, "type": "web"},
            "capabilities": {"accepted_providers": [{"provider": "centrifugo"}]}}))).1;
        let conns = d["data"].list("connections");
        let url = conns.iter().find(|c| c.s("provider") == "centrifugo").map(|c| c["credentials"].s("url")).ok_or("no address")?;
        let mut ws = websocket(url, "https://kick.com", ".kick.com", &self.stop, 90)?; // the server pings about every 25 seconds
        let send = |ws: &mut Ws, v: V| ws.send(Message::text(v.to_string()));
        send(&mut ws, json!({"id": 1, "connect": {"token": token()?, "name": "js"}}))?;
        let mut renew: Option<Instant> = None;
        loop {
            let msg = ws.read()?;
            let Message::Text(text) = msg else { if msg.is_close() { return Ok(()) } continue };
            for line in text.lines().filter(|l| !l.trim().is_empty()) {
                let m: V = serde_json::from_str(line)?;
                if m.as_object().is_some_and(|o| o.is_empty()) { // {} is a ping, answered the same way
                    send(&mut ws, json!({}))?;
                    if renew.is_some_and(|t| Instant::now() > t) { renew = None; send(&mut ws, json!({"id": 3, "refresh": {"token": token()?}}))? }
                } else if m.get("error").is_some() {
                    return Err("refused".into());
                } else if let Some(r) = m.get("connect").or(m.get("refresh")) {
                    if r.n("ttl") > 0.0 { renew = Some(Instant::now() + Duration::from_secs((r.n("ttl") as u64).saturating_sub(120).max(60))) }
                    if m.get("connect").is_some() {
                        for s in [format!("chatrooms.{room}.v2"), format!("chatrooms.{room}"), format!("chatroom_{room}"), format!("channel_{chan}")] {
                            send(&mut ws, json!({"id": 2, "subscribe": {"channel": s}}))?;
                        }
                        (self.post)(Out::State("connected"));
                        *wait = 1;
                    }
                } else {
                    let ev = &m["push"]["pub"]["data"];
                    let data = match &ev["data"] { V::String(s) => serde_json::from_str(s).unwrap_or(V::Null), d => d.clone() };
                    self.kick_event(ev.s("event"), &data);
                }
            }
        }
    }

    fn kick_event(&self, name: &str, d: &V) {
        let or = |s: &str, o: &str| if s.is_empty() { o.to_string() } else { s.to_string() };
        let plural = |n: i64| if n == 1 { "" } else { "s" };
        let act = |kind: &str, who: &str, text: String, msg: &str| {
            let mut parts = vec![];
            self.parts(msg, "", &mut parts);
            (self.post)(Out::Msg(json!({"id": "", "uid": "", "login": who.to_lowercase(), "name": who, "badges": [], "color": "", "parts": parts, "event": text})));
            self.event(kind, &text, msg);
        };
        match name.rsplit('\\').next().unwrap_or("") {
            "ChatMessageEvent" => if d["sender"].is_object() { (self.post)(Out::Msg(self.kick_msg(d))) },
            "MessageDeletedEvent" => (self.post)(Out::Delete(id_str(&d["message"]["id"]))),
            "UserBannedEvent" => if !d["user"].s("slug").is_empty() { (self.post)(Out::Clear(Some(d["user"].s("slug").to_lowercase()))) },
            "ChatroomClearEvent" => (self.post)(Out::Clear(None)),
            "SubscriptionEvent" => {
                let (who, n) = (or(d.s("username"), "Someone"), d.n("months") as i64);
                act("sub", &who, format!("{who} subscribed{}", if n > 1 { format!(" for {n} months") } else { String::new() }), "");
            }
            "GiftedSubscriptionsEvent" if d["chunk_details"].n("chunk_index") == 0.0 => { // a big gift comes in parts: only the first one counts
                let who = or(d.s("gifter_username"), "Someone");
                let n = (d.n("gifted_total") as i64).max(d.list("gifted_usernames").len() as i64).max(1);
                act("gift", &who, format!("{who} gifted {} sub{}", commas(n), plural(n)), "");
            }
            "StreamHostedEvent" => {
                let (who, n) = (or(d["user"].s("username"), "Someone"), d["message"].n("numberOfViewers") as i64);
                act("raid", &who, format!("{who} is hosting you with {} viewer{}", commas(n), plural(n)), "");
            }
            "KicksGifted" => {
                let who = or(d["sender"].s("username"), "Someone");
                act("cheer", &who, format!("{who} sent {} ({} Kicks)", or(d["gift"].s("name"), "a gift"), commas(d["gift"].n("amount") as i64)), d.s("message"));
            }
            _ => {}
        }
    }

    fn kick_msg(&self, d: &V) -> V {
        let (who, text) = (&d["sender"], d.s("content"));
        let (mut parts, mut at) = (vec![], 0);
        for e in re!(r"\[emote:(\d+):([^\]]*)\]").captures_iter(text) {
            let all = e.get(0).unwrap();
            self.parts(&text[at..all.start()], "", &mut parts);
            let url = format!("{}emotes/{}/fullsize", KICK_CDN[0], &e[1]);
            parts.push(if self.images.is_some() { json!(["e", url, e[2], url]) } else { json!(["t", e[2]]) });
            at = all.end();
        }
        self.parts(&text[at..], "", &mut parts);
        let mut badges: Vec<String> = vec![];
        if let Some(i) = &self.images {
            let i = lock(i);
            for b in who["identity"].list("badges").iter().filter(|b| b.s("type") == "subscriber") {
                let best = i.1.iter().filter_map(|(m, u)| Some((m.parse::<i64>().ok()?, u))).filter(|(m, _)| *m <= b.n("count") as i64).max();
                badges.extend(best.map(|b| b.1.clone()));
            }
            badges.extend(who["identity"].list("badges_v2").iter().filter(|b| b["selected"].as_bool().unwrap_or(true))
                .map(|b| b.s("image_url")).filter(|u| KICK_CDN.iter().any(|c| u.starts_with(c))).map(String::from));
            badges.truncate(4);
        }
        let login = if who.s("slug").is_empty() { who.s("username") } else { who.s("slug") };
        json!({"id": id_str(&d["id"]), "uid": id_str(&who["id"]), "login": login.to_lowercase(), "name": who.s("username"), "badges": badges,
               "color": who["identity"].s("color"), "parts": parts})
    }
}

/// '@tags :prefix CMD params :trailing' -> (tags, nick, cmd, trailing).
fn parse_irc(line: &str) -> (HashMap<String, String>, String, String, Option<String>) {
    let mut rest = line;
    let mut tags = HashMap::new();
    if let Some((raw, r)) = rest.strip_prefix('@').and_then(|l| l.split_once(' ')) {
        for kv in raw.split(';') {
            let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
            let (mut out, mut it) = (String::new(), v.chars());
            while let Some(c) = it.next() {
                if c != '\\' { out.push(c); continue }
                match it.next() { Some('s') => out.push(' '), Some(':') => out.push(';'), Some('r') => out.push('\r'), Some('n') => out.push('\n'), Some(x) => out.push(x), None => {} }
            }
            tags.insert(k.to_string(), out);
        }
        rest = r;
    }
    let mut nick = String::new();
    if let Some((p, r)) = rest.strip_prefix(':').and_then(|l| l.split_once(' ')) {
        nick = p.split('!').next().unwrap_or("").into();
        rest = r;
    }
    let (head, text) = match rest.split_once(" :") { Some((h, t)) => (h, Some(t.to_string())), None => (rest, None) };
    (tags, nick, head.split(' ').next().unwrap_or("").into(), text)
}

// ---------------------------------------------------------------- followers and viewers
/// New followers. Twitch tells us the moment someone follows; Kick only publishes a count, which is looked up
/// every 20 seconds. The first look only notes who's already there.
pub fn watch_followers(api: Arc<Platform>, post: Post) -> Stop {
    let stop = Stop::default();
    let mine = stop.clone();
    spawn(move || {
        let seen = Mutex::new(None);
        let look = || if let Some(got) = api.followers() { news(&mut lock(&seen), got).iter().for_each(|n| follow(&post, n)) };
        look();
        if api.kind == Kind::Kick {
            while !mine.wait(Duration::from_secs(20)) { look() }
            return;
        }
        keep(&mine, |wait| {
            let mut ws = websocket("wss://eventsub.wss.twitch.tv/ws", "", "eventsub.wss.twitch.tv", &mine, 30)?; // it sends something every 10 seconds
            loop {
                let msg = ws.read()?;
                let Message::Text(text) = msg else { if msg.is_close() { return Ok(()) } continue };
                let m: V = serde_json::from_str(&text)?;
                match m["metadata"].s("message_type") {
                    "session_welcome" => {
                        if !api.subscribe_follows(m["payload"]["session"].s("id")) { return Err("refused".into()) }
                        *wait = 1;
                        look(); // whoever followed while it wasn't connected
                    }
                    "notification" => {
                        let e = &m["payload"]["event"];
                        let name = if e.s("user_name").is_empty() { e.s("user_login") } else { e.s("user_name") };
                        for n in news(&mut lock(&seen), vec![(id_str(&e["user_id"]), name.into())]) { follow(&post, &n) }
                    }
                    "session_reconnect" | "revocation" => return Ok(()),
                    _ => {}
                }
            }
        }, look);
    });
    stop
}

fn follow(post: &Post, name: &str) { post(Out::Event(json!({"kind": "follow", "text": format!("{name} followed"), "msg": ""}))) }

/// Names that weren't there before, oldest first. An unfollow and refollow isn't news.
fn news(seen: &mut Option<HashSet<String>>, got: Vec<(String, String)>) -> Vec<String> {
    let new = match seen { Some(s) => got.iter().rev().filter(|g| !s.contains(&g.0)).map(|g| g.1.clone()).collect(), None => vec![] };
    let s = seen.get_or_insert_default();
    if s.len() > 5000 { s.clear() }
    s.extend(got.into_iter().map(|g| g.0));
    new
}

/// Your viewer count and uptime. The platforms refresh it themselves about this often, or slower.
pub fn watch_viewers(api: Arc<Platform>, post: Post) -> Stop {
    let stop = Stop::default();
    let mine = stop.clone();
    spawn(move || loop {
        let info = api.stream_info();
        if mine.stopped() { return }
        post(Out::Viewers(info));
        if mine.wait(Duration::from_secs(10)) { return }
    });
    stop
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chat(kind: Kind) -> (Chat, Arc<Mutex<Vec<Out>>>) {
        let got = Arc::new(Mutex::new(vec![]));
        let g = got.clone();
        let names = Names::from([("catJAM".to_string(), ("https://a/1".to_string(), "https://a/s".to_string()))]);
        let badges = HashMap::from([("vip/1", "https://v"), ("1", "https://files.kick.com/b1.png"), ("6", "https://files.kick.com/b6.png"), ("12", "https://files.kick.com/b12.png")]
            .map(|(a, b)| (a.to_string(), b.to_string())));
        (Chat { kind, login: "me".into(), post: Arc::new(move |o| lock(&g).push(o)), http: Arc::new(|_| (404, V::Null)), images: Some(Mutex::new((names, badges))), stop: Stop::default() }, got)
    }
    fn texts(got: &Arc<Mutex<Vec<Out>>>) -> Vec<String> {
        lock(got).drain(..).map(|o| match o {
            Out::State(s) => format!("state {s}"),
            Out::Msg(m) => format!("msg {} {}", m.s("name"), m["parts"]),
            Out::Clear(w) => format!("clear {w:?}"),
            Out::Delete(i) => format!("delete {i}"),
            Out::Event(e) => format!("{}: {} | {}", e.s("kind"), e.s("text"), e.s("msg")),
            Out::Viewers(_) => "viewers".into(),
        }).collect()
    }

    #[test]
    fn twitch_lines() {
        let (c, got) = chat(Kind::Twitch);
        c.line("@badges=vip/1,x/2;color=#FF0000;display-name=Bob;emotes=25:5-9;id=m1;user-id=7;first-msg=1 :bob!bob@x PRIVMSG #me :سلام Kappa catJAM ok");
        let Out::Msg(m) = lock(&got).remove(0) else { panic!() };
        let tw = |k: &str| format!("https://static-cdn.jtvnw.net/emoticons/v2/25/{k}/dark/1.0");
        // the emote's position counts letters, not bytes
        assert_eq!(m["parts"], json!([["t", "سلام "], ["e", tw("default"), "Kappa", tw("static")], ["t", " "], ["e", "https://a/1", "catJAM", "https://a/s"], ["t", " ok"]]));
        assert!(m["badges"] == json!(["https://v"]) && m["login"] == "bob" && m["uid"] == "7");
        assert_eq!(texts(&got), ["first: Bob chatted for the first time | سلام Kappa catJAM ok"]);
        c.line("@bits=1500;display-name=Al :al!al@x PRIVMSG #me :gg");
        c.line("@msg-id=raid;display-name=R;system-msg=5\\sraiders\\:\\sR :tmi USERNOTICE #me");
        c.line(":tmi CLEARCHAT #me :Bob");
        c.line(":tmi CLEARCHAT #me");
        c.line("@target-msg-id=m1 :tmi CLEARMSG #me :x");
        c.line("@room-id=1 :tmi.twitch.tv ROOMSTATE #me");
        assert_eq!(texts(&got), ["msg Al [[\"t\",\"gg\"]]", "cheer: Al cheered 1,500 bits | gg", "msg R []", "raid: 5 raiders; R | ",
                                 "clear Some(\"bob\")", "clear None", "delete m1", "state connected"]);
        assert!(!c.line(":tmi.twitch.tv RECONNECT"));
    }

    #[test]
    fn kick_events() {
        let (c, got) = chat(Kind::Kick);
        let e = |n: &str| format!("App\\Events\\{n}");
        c.kick_event(&e("ChatMessageEvent"), &json!({"id": "m1", "content": "hi [emote:37226:KEKW] catJAM", "sender": {"id": 1, "username": "nixo_m5", "slug": "nixo-m5",
            "identity": {"color": "#4CFF75", "badges": [{"type": "subscriber", "count": 11}, {"type": "vip"}], "badges_v2": [
                {"image_url": "https://ext.cdn.kick.com/chat/badges/43.png", "selected": true}, {"image_url": "https://evil.example/x.png"}]}}}));
        let Out::Msg(m) = lock(&got).remove(0) else { panic!() };
        let k = "https://files.kick.com/emotes/37226/fullsize";
        assert_eq!(m["parts"], json!([["t", "hi "], ["e", k, "KEKW", k], ["t", " "], ["e", "https://a/1", "catJAM", "https://a/s"]]));
        assert_eq!(m["badges"], json!(["https://files.kick.com/b6.png", "https://ext.cdn.kick.com/chat/badges/43.png"]));
        assert!(m["login"] == "nixo-m5" && m["uid"] == "1");
        c.kick_event(&e("MessageDeletedEvent"), &json!({"message": {"id": "m1"}}));
        c.kick_event(&e("UserBannedEvent"), &json!({"user": {"slug": "nixo-m5"}}));
        c.kick_event(&e("ChatroomClearEvent"), &json!({"id": "x"}));
        c.kick_event(&e("SubscriptionEvent"), &json!({"username": "STARK8l8", "months": 25}));
        for i in 0..2 { c.kick_event("GiftedSubscriptionsEvent", &json!({"gifter_username": "G", "gifted_usernames": ["a"], "gifted_total": 50, "chunk_details": {"chunk_index": i}})) }
        c.kick_event(&e("StreamHostedEvent"), &json!({"user": {"username": "H"}, "message": {"numberOfViewers": 1200}}));
        c.kick_event("KicksGifted", &json!({"sender": {"username": "K"}, "gift": {"name": "Hell Yeah", "amount": 500}, "message": "gg"}));
        c.kick_event(&e("ChatMessageEvent"), &json!("odd")); // one odd event never drops the connection
        assert_eq!(texts(&got), ["delete m1", "clear Some(\"nixo-m5\")", "clear None", "msg STARK8l8 []", "sub: STARK8l8 subscribed for 25 months | ",
            "msg G []", "gift: G gifted 50 subs | ", "msg H []", "raid: H is hosting you with 1,200 viewers | ", "msg K [[\"t\",\"gg\"]]", "cheer: K sent Hell Yeah (500 Kicks) | gg"]);
    }

    #[test]
    fn followers_and_addresses() {
        let f = |v: &[i32]| v.iter().map(|i| (i.to_string(), format!("u{i}"))).collect::<Vec<_>>();
        let mut seen = None;
        assert!(news(&mut seen, f(&[2, 1])).is_empty()); // the first look only notes who's there
        assert_eq!(news(&mut seen, f(&[4, 3, 2])), ["u3", "u4"]);
        assert!(news(&mut seen, f(&[2, 1])).is_empty());
        for bad in ["ws://a.kick.com/", "wss://kick.com.evil.example/"] { assert!(websocket(bad, "", ".kick.com", &Stop::default(), 1).is_err()) }
        let s = Stop::default();
        let t = Instant::now();
        let s2 = s.clone();
        spawn(move || { std::thread::sleep(Duration::from_millis(50)); s2.stop() });
        assert!(s.wait(Duration::from_secs(9)) && t.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn emote_lists_that_fail_are_asked_for_again() {
        let http: Http = Arc::new(|r| if r.url.contains("7tv") { (0, V::Null) } else { (200, json!([{"id": "a1", "code": "OMG", "animated": true}])) });
        let (names, whole) = load_names(&http, Kind::Kick, "1");
        assert!(!whole && names["OMG"].1 == "https://cdn.betterttv.net/emote/a1/static/1x.webp"); // what did load is used meanwhile
        assert!(load_names(&(Arc::new(|_| (404u16, V::Null)) as Http), Kind::Kick, "1").1); // no 7TV account: nothing to ask again
    }

    /// Real public channels, read like a logged-out visitor: cargo test live_chat -- --ignored --nocapture
    #[test]
    #[ignore = "needs the internet"]
    fn live_chat() {
        let ts: Vec<_> = [(Kind::Twitch, "xqc", "71092938"), (Kind::Twitch, "caedrel", "92038375"), (Kind::Kick, "xqc", "676"), (Kind::Kick, "adinross", "904")].into_iter().map(|(kind, who, id)| std::thread::spawn(move || {
            let got = Arc::new(Mutex::new(vec![]));
            let c = Arc::new(Chat { kind, login: who.into(), post: { let g = got.clone(); Arc::new(move |o| lock(&g).push(o)) }, http: Arc::new(real_http), images: Some(Default::default()), stop: Stop::default() });
            let names = load_names(&c.http, kind, id).0.len();
            let (c2, t) = (c.clone(), Instant::now());
            spawn(move || { let mut wait = 1; let r = if kind == Kind::Twitch { c2.twitch(&mut wait) } else { c2.kick(&mut wait) }; if let Err(e) = r { println!("{who} ended after {}s: {e:?}", t.elapsed().as_secs()) } });
            std::thread::sleep(Duration::from_secs(60)); // longer than two of the servers' pings
            c.stop.stop();
            let got = lock(&got);
            let ok = got.iter().any(|o| matches!(o, Out::State("connected")));
            println!("{kind:?} {who}: connected {ok}, {names} emotes, {} messages", got.iter().filter(|o| matches!(o, Out::Msg(_))).count());
            ok && names > 50
        })).collect();
        assert!(ts.into_iter().all(|t| t.join().unwrap()));
    }
}
