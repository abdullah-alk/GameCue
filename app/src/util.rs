//! Names, files, encryption and HTTP: the small things everything else is built on.
use serde_json::Value as V;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const APP_NAME: &str = "GameCue"; // the data folder keeps the old name, so updates and sign-ins still work
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
/// 1.1.0 is released, and shown, as 1.1.
pub fn shown_version() -> &'static str { APP_VERSION.strip_suffix(".0").unwrap_or(APP_VERSION) }

pub static APP_DIR: LazyLock<PathBuf> = LazyLock::new(|| {
    #[cfg(not(test))]
    let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(home);
    #[cfg(test)] // tests never touch your real settings and sign-ins
    let base = tempfile::tempdir().unwrap().keep();
    let dir = base.join("TwitchGameChanger");
    let _ = std::fs::create_dir_all(&dir);
    dir
});

pub fn home() -> PathBuf {
    std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("C:\\"))
}

pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// A lock that keeps working after a thread panicked while holding it.
pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn spawn(f: impl FnOnce() + Send + 'static) {
    std::thread::spawn(f);
}

// ---------------------------------------------------------------- files
pub fn read_json(path: &Path) -> Option<V> {
    let raw = std::fs::read(path).ok()?;
    serde_json::from_slice(raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&raw)).ok()
}

pub fn write_json(path: &Path, data: &V) {
    static ONE: Mutex<()> = Mutex::new(()); // two threads never share the .tmp file
    let _g = lock(&ONE);
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    if let Ok(s) = serde_json::to_vec_pretty(data) {
        if std::fs::write(&tmp, s).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }
}

pub fn read_text(path: &Path) -> String {
    let Ok(raw) = std::fs::read(path) else { return String::new() };
    let wide = |le: bool| {
        let u: Vec<u16> = raw[2..].chunks_exact(2)
            .map(|c| if le { u16::from_le_bytes([c[0], c[1]]) } else { u16::from_be_bytes([c[0], c[1]]) }).collect();
        String::from_utf16_lossy(&u)
    };
    match raw.get(..2) {
        Some(b"\xff\xfe") => wide(true),
        Some(b"\xfe\xff") => wide(false),
        _ => String::from_utf8_lossy(raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&raw)).into_owned(),
    }
}

pub fn listdir(path: impl AsRef<Path>) -> Vec<String> {
    std::fs::read_dir(path).map(|d| d.flatten().filter_map(|e| e.file_name().into_string().ok()).collect()).unwrap_or_default()
}

/// The path without "." and "..", with single backslashes.
pub fn normpath(p: &str) -> String {
    let p = p.replace('/', "\\");
    let (root, rest) = if let Some(r) = p.strip_prefix("\\\\") {
        ("\\\\".to_string(), r.to_string())
    } else if p.as_bytes().get(1) == Some(&b':') {
        let abs = p[2..].starts_with('\\');
        (p[..2].to_string() + if abs { "\\" } else { "" }, p[2..].to_string())
    } else if let Some(r) = p.strip_prefix('\\') {
        ("\\".to_string(), r.to_string())
    } else {
        (String::new(), p.clone())
    };
    let mut out: Vec<&str> = vec![];
    for part in rest.split('\\') {
        match part {
            "" | "." => {}
            ".." if out.last().is_some_and(|x| *x != "..") => { out.pop(); }
            ".." if !root.is_empty() => {}
            x => out.push(x),
        }
    }
    let s = root + &out.join("\\");
    if s.is_empty() { ".".into() } else { s }
}

pub fn npath(p: &str) -> String {
    normpath(p).to_lowercase()
}

pub fn basename(p: &str) -> &str {
    p.rsplit(['\\', '/']).next().unwrap_or(p)
}

pub fn dirname(p: &str) -> &str {
    p.rfind(['\\', '/']).map(|i| &p[..i]).unwrap_or("")
}

pub fn join(a: &str, b: &str) -> String {
    if b.as_bytes().get(1) == Some(&b':') { return b.into() } // already a full path
    format!("{}\\{}", a.trim_end_matches(['\\', '/']), b.trim_start_matches(['\\', '/']))
}

pub fn is_dir(p: &str) -> bool { Path::new(p).is_dir() }
pub fn is_file(p: &str) -> bool { Path::new(p).is_file() }

// ---------------------------------------------------------------- names
macro_rules! re {
    ($s:expr) => {{
        static R: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new($s).unwrap());
        &*R
    }};
}
pub(crate) use re;

pub fn clean_name(name: &str) -> String {
    name.replace(['\u{2122}', '\u{ae}', '\u{a9}'], "").split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn name_key(name: &str) -> String {
    clean_name(name).to_lowercase().chars().filter(|c| c.is_ascii_alphanumeric()).collect()
}

// Games that were officially renamed: old name_key -> today's name. Saved libraries, hidden
// games and profiles under the old name are moved over when they load.
pub fn current_name(name: &str) -> String {
    match name_key(name).as_str() {
        "overwatch2" => "Overwatch".into(), // Blizzard dropped the "2" in February 2026
        // Java and Bedrock are one game (and one Twitch category): both editions show up as "Minecraft"
        "minecraftlauncher" | "minecraftjavaedition" | "minecraftbedrockedition" | "minecraftjavabedrockedition"
        | "minecraftjavabedrockeditionforpc" | "minecraftforwindows" | "minecraftwindows10edition"
        | "minecraftforwindows10" => "Minecraft".into(),
        _ => name.into(),
    }
}

/// Launchers that a scan lists as a game: they still put the game in your library, but their own
/// folders never count as playing it (Minecraft itself is found by its game window and exe).
pub fn launcher_only(name: &str) -> bool {
    name_key(name) == "minecraftlauncher"
}

/// The name, then older names Twitch or Steam may still list the game under.
pub fn known_names(name: &str) -> Vec<String> {
    let mut v = vec![name.to_string()];
    if name_key(name) == "overwatch" { v.push("Overwatch 2".into()) }
    v
}

pub fn same_game(name: &str, candidate: &str) -> bool {
    known_names(name).iter().any(|n| category_matches(n, candidate))
}

const ROMAN: [(&str, &str); 14] = [("ii", "2"), ("iii", "3"), ("iv", "4"), ("vi", "6"), ("vii", "7"), ("viii", "8"), ("ix", "9"),
    ("xi", "11"), ("xii", "12"), ("xiii", "13"), ("xiv", "14"), ("xv", "15"), ("xvi", "16"), ("", "")]; // not "i", "v" or "x": often words

fn from_roman(w: &str) -> Option<&'static str> {
    ROMAN.iter().find(|(r, _)| !r.is_empty() && *r == w).map(|x| x.1)
}

/// Comparable words: accents dropped, "&" is "and", Roman numerals are numbers.
pub fn words(name: &str) -> Vec<String> {
    use unicode_normalization::UnicodeNormalization;
    let s: String = clean_name(name).nfkd().filter(char::is_ascii).collect::<String>().to_lowercase();
    let s = s.replace('&', " and ").replace(['\'', '`'], "");
    s.split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| !w.is_empty())
        .map(|w| from_roman(w).unwrap_or(w).to_string()).collect()
}

/// The same name with its numbers written the other way ("Spire 2" <-> "Spire II"), or None.
pub fn numeral_variant(name: &str) -> Option<String> {
    let mut changed = false;
    let out: Vec<String> = name.split(' ').map(|tok| {
        if let Some(n) = from_roman(&tok.to_lowercase()) { changed = true; return n.to_string() }
        if let Some((r, _)) = ROMAN.iter().find(|(r, n)| !r.is_empty() && *n == tok) { changed = true; return r.to_uppercase() }
        tok.to_string()
    }).collect();
    changed.then(|| out.join(" "))
}

/// True if category `candidate` is clearly the game `query`: the same name, or the same name plus/minus
/// an edition suffix. "Portal 2" is not "Portal"; "Hades" is not "Hades II".
pub fn category_matches(query: &str, candidate: &str) -> bool {
    let (a, b) = (words(query), words(candidate));
    if a.is_empty() || b.is_empty() { return false }
    let (ka, kb) = (name_key(query), name_key(candidate));
    if a == b || ka == kb { return true }
    let (short, long) = if a.len() <= b.len() { (&a, &b) } else { (&b, &a) };
    long[..short.len()] == short[..]
        && re!(concat!(r"^(?:the )?(?:(?:digital )?(?:definitive|deluxe|complete|enhanced|ultimate|gold|standard|premium|special|",
            r"anniversary|collectors|legendary|launch|game of the year|goty|steam|windows|pc|java|bedrock) edition|",
            r"goty|game of the year|directors cut)$")).is_match(&long[short.len()..].join(" "))
}

/// 'Elden Ring Deluxe Edition' -> 'Elden Ring' (unchanged if there's no edition suffix).
pub fn strip_edition(name: &str) -> String {
    let clean = clean_name(name);
    let toks: Vec<&str> = clean.split(' ').collect();
    for i in 1..toks.len() {
        let base = toks[..i].join(" ");
        let base = base.trim_end_matches([' ', ':', '-', '\u{2013}', '\u{2014}', ',']);
        if !words(base).is_empty() && category_matches(base, name) && name_key(base) != name_key(name) {
            return base.into();
        }
    }
    clean
}

// ---------------------------------------------------------------- profiles
pub const TITLE_MAX: usize = 140;

/// Check a profile against Twitch's limits (Kick allows 10 tags too). Empty fields are left out;
/// a profile with nothing in it is None.
pub fn validate_profile(title: &str, tags_text: &str) -> Result<Option<V>, String> {
    let title = title.trim();
    let n = title.chars().count();
    if n > TITLE_MAX { return Err(format!("The title can be up to {TITLE_MAX} characters (it has {n}).")) }
    let mut tags: Vec<String> = vec![];
    for raw in tags_text.split([',', '\n']) {
        let tag = raw.trim().trim_start_matches('#');
        if tag.is_empty() { continue }
        if tag.contains(char::is_whitespace) {
            return Err(format!("Tags can't contain spaces: \"{tag}\". Separate tags with commas."));
        }
        if !tag.chars().all(char::is_alphanumeric) { return Err(format!("Tags can only use letters and numbers: \"{tag}\".")) }
        if tag.chars().count() > 25 { return Err(format!("Each tag can be up to 25 characters: \"{tag}\".")) }
        if !tags.iter().any(|t| t.to_lowercase() == tag.to_lowercase()) { tags.push(tag.into()) }
    }
    if tags.len() > 10 { return Err(format!("You can use up to 10 tags (you have {}).", tags.len())) }
    let mut p = serde_json::Map::new();
    if !title.is_empty() { p.insert("title".into(), title.into()); }
    if !tags.is_empty() { p.insert("tags".into(), tags.into()); }
    Ok((!p.is_empty()).then_some(V::Object(p)))
}

// ---------------------------------------------------------------- JSON access
pub trait J {
    fn s(&self, k: &str) -> &str;
    fn n(&self, k: &str) -> f64;
    fn b(&self, k: &str) -> bool;
    fn list(&self, k: &str) -> &[V];
}
impl J for V {
    fn s(&self, k: &str) -> &str { self[k].as_str().unwrap_or("") }
    /// A number, also when it's sent as text.
    fn n(&self, k: &str) -> f64 { self[k].as_f64().or_else(|| self[k].as_str()?.trim().parse().ok()).unwrap_or(0.0) }
    fn b(&self, k: &str) -> bool { self[k].as_bool().unwrap_or(false) }
    fn list(&self, k: &str) -> &[V] { self[k].as_array().map(|a| &a[..]).unwrap_or(&[]) }
}

/// An id that some APIs send as a number and others as text.
pub fn id_str(v: &V) -> String {
    match v { V::String(s) => s.clone(), V::Number(n) => n.to_string(), _ => String::new() }
}

/// '2026-12-24T10:00:00Z' as a Unix time, 0 if it isn't one.
pub fn unix_time(iso: &str) -> i64 {
    let Some(c) = re!(r"^(\d{4})-(\d\d)-(\d\d)T(\d\d):(\d\d):(\d\d)").captures(iso) else { return 0 };
    let g = |i: usize| c[i].parse::<i64>().unwrap_or(0);
    let (y, m) = if g(2) <= 2 { (g(1) - 1, g(2) + 9) } else { (g(1), g(2) - 3) };
    let days = 365 * y + y / 4 - y / 100 + y / 400 + (m * 306 + 5) / 10 + g(3) - 1 - 719468;
    (days * 86400 + g(4) * 3600 + g(5) * 60 + g(6)).max(0)
}

pub fn commas(n: i64) -> String {
    let s = n.abs().to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 { out.push(',') }
        out.push(c);
    }
    if n < 0 { format!("-{out}") } else { out }
}

// ---------------------------------------------------------------- HTTP
#[derive(Clone, Debug, Default)]
pub struct Req {
    pub method: String,
    pub url: String,
    pub params: Vec<(String, String)>,
    pub form: Option<Vec<(String, String)>>,
    pub json: Option<V>,
    pub auth: Option<String>,
    pub timeout: u64,
}
impl Req {
    pub fn new(method: &str, url: impl Into<String>) -> Self {
        Req { method: method.into(), url: url.into(), timeout: 10, ..Default::default() }
    }
    pub fn get(url: impl Into<String>) -> Self { Self::new("GET", url) }
    pub fn post(url: impl Into<String>) -> Self { Self::new("POST", url) }
    pub fn q(mut self, k: &str, v: impl ToString) -> Self { self.params.push((k.into(), v.to_string())); self }
    pub fn field(mut self, k: &str, v: impl ToString) -> Self {
        self.form.get_or_insert_default().push((k.into(), v.to_string())); self
    }
    pub fn json(mut self, v: V) -> Self { self.json = Some(v); self }
    pub fn auth(mut self, v: String) -> Self { self.auth = Some(v); self }
    pub fn timeout(mut self, s: u64) -> Self { self.timeout = s; self }
}

/// (status, answer). Status 0 = network error; the answer is null when it isn't JSON.
pub type Http = Arc<dyn Fn(Req) -> (u16, V) + Send + Sync>;

const TOKEN_HOSTS: [&str; 4] = ["id.twitch.tv", "api.twitch.tv", "id.kick.com", "api.kick.com"];

/// Connections stay open between requests, so most calls skip the TLS handshake. HTTPS only, redirects included.
pub static CLIENT: LazyLock<reqwest::blocking::Client> = LazyLock::new(|| {
    reqwest::blocking::Client::builder().https_only(true).user_agent(format!("{APP_NAME}/{APP_VERSION}")).tcp_nodelay(true)
        .connect_timeout(Duration::from_secs(8)).pool_idle_timeout(Duration::from_secs(300)).tcp_keepalive(Duration::from_secs(45))
        .build().expect("HTTP client")
});

pub fn real_http(r: Req) -> (u16, V) {
    let Ok(u) = url::Url::parse(&r.url) else { return (0, V::Null) };
    if u.scheme() != "https" { return (0, V::Null) } // never talk plain http
    if r.auth.is_some() && !TOKEN_HOSTS.contains(&u.host_str().unwrap_or("")) {
        return (0, V::Null); // a sign-in token is only ever sent to Twitch or Kick
    }
    let Ok(method) = r.method.parse::<reqwest::Method>() else { return (0, V::Null) };
    let twitch = u.host_str() == Some("api.twitch.tv");
    let mut q = CLIENT.request(method, u).header("Accept", "application/json").timeout(Duration::from_secs(r.timeout));
    if twitch { q = q.header("Client-Id", crate::platform::TWITCH_CLIENT_ID) }
    if !r.params.is_empty() { q = q.query(&r.params) }
    if let Some(a) = &r.auth { q = q.header("Authorization", a) }
    if let Some(j) = &r.json {
        q = q.header("Content-Type", "application/json").body(j.to_string());
    } else if let Some(f) = &r.form {
        q = q.header("Content-Type", "application/x-www-form-urlencoded")
            .body(url::form_urlencoded::Serializer::new(String::new()).extend_pairs(f).finish());
    }
    let Ok(resp) = q.send() else { return (0, V::Null) };
    let st = resp.status().as_u16();
    match read_limited(resp, 16 * 1024 * 1024) {
        Some(b) => (st, serde_json::from_slice(&b).unwrap_or(V::Null)),
        None => (0, V::Null),
    }
}

pub fn read_limited(resp: reqwest::blocking::Response, max: u64) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut b = vec![];
    resp.take(max + 1).read_to_end(&mut b).ok()?;
    (b.len() as u64 <= max).then_some(b)
}

// ---------------------------------------------------------------- encryption (Windows DPAPI, tied to your Windows account)
/// Mixed into the encryption, so other programs running as you can't simply ask Windows to
/// decrypt the token without knowing it belongs to this app.
const ENTROPY: &[u8] = b"TwitchGameChanger/token/v2";

fn dpapi(data: &[u8], encrypt: bool, entropy: Option<&[u8]>) -> Option<Vec<u8>> {
    use windows_sys::Win32::{Foundation::LocalFree, Security::Cryptography::*};
    let blob = |d: &[u8]| CRYPT_INTEGER_BLOB { cbData: d.len() as u32, pbData: d.as_ptr() as *mut u8 };
    let (input, ent) = (blob(data), entropy.map(blob));
    let ent = ent.as_ref().map_or(std::ptr::null(), |e| e as *const _);
    let mut out = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
    unsafe {
        let ok = if encrypt {
            CryptProtectData(&input, std::ptr::null(), ent, std::ptr::null(), std::ptr::null(), 1, &mut out)
        } else {
            CryptUnprotectData(&input, std::ptr::null_mut(), ent, std::ptr::null(), std::ptr::null(), 1, &mut out)
        };
        if ok == 0 { return None }
        let v = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        LocalFree(out.pbData as _);
        Some(v)
    }
}

pub fn b64(d: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(d)
}
pub fn unb64(s: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.decode(s).ok()
}

/// Null when Windows can't encrypt it: a token is never written to disk in plain text.
pub fn protect(text: Option<&str>) -> V {
    match text.filter(|t| !t.is_empty()).and_then(|t| dpapi(t.as_bytes(), true, Some(ENTROPY))) {
        Some(out) => format!("dpapi2:{}", b64(&out)).into(),
        None => V::Null,
    }
}

/// Reads what GameCue 1.0 and Twitch Game Changer 2.x saved. Older sign-ins ask to connect again.
pub fn unprotect(value: &str) -> Option<String> {
    let out = if let Some(v) = value.strip_prefix("dpapi2:") {
        dpapi(&unb64(v)?, false, Some(ENTROPY))
    } else if let Some(v) = value.strip_prefix("dpapi:") {
        dpapi(&unb64(v)?, false, None)
    } else {
        unb64(value.strip_prefix("b64:")?)
    };
    String::from_utf8(out?).ok().filter(|s| !s.is_empty())
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// Opens a link or starts a program, the way double-clicking it does (also for games that need admin).
pub fn shell_open(target: &str, args: &str, cwd: &str) -> bool {
    use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};
    let (op, t, a, c) = (wide("open"), wide(target), wide(args), wide(cwd));
    let opt = |s: &str, w: &Vec<u16>| if s.is_empty() { std::ptr::null() } else { w.as_ptr() };
    unsafe { ShellExecuteW(std::ptr::null_mut(), op.as_ptr(), t.as_ptr(), opt(args, &a), opt(cwd, &c), SW_SHOWNORMAL) as isize > 32 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn category_names() {
        let cm = category_matches;
        assert!(cm("Slay the Spire 2", "Slay the Spire II") && cm("Final Fantasy VII", "Final Fantasy 7"));
        assert!(cm("Pokémon Legends: Z-A", "Pokemon Legends: Z-A") && cm("Ratchet & Clank", "Ratchet and Clank"));
        assert!(!cm("Slay the Spire", "Slay the Spire II") && !cm("Mega Man X", "Mega Man 10"));
        assert!(cm("ELDEN RING Deluxe Edition", "Elden Ring"));
        assert!(cm("The Witcher 3: Wild Hunt - Game of the Year Edition", "The Witcher 3: Wild Hunt"));
        assert!(!cm("Portal 2", "Portal") && !cm("Portal", "Portal 2") && !cm("Hades", "Hades II") && !cm("Hades II", "Hades"));
        assert!(!cm("Skyrim", "Skyrim Remastered") && !cm("Counter-Strike", "Counter-Strike Sharpshooter"));
        assert_eq!(numeral_variant("Slay the Spire 2").as_deref(), Some("Slay the Spire II"));
        assert_eq!(numeral_variant("Hades II").as_deref(), Some("Hades 2"));
        assert_eq!(numeral_variant("Hades"), None);
        assert_eq!(strip_edition("Elden Ring Deluxe Edition"), "Elden Ring");
        assert!(same_game("Overwatch", "Overwatch 2") && !same_game("Portal", "Portal 2") && !same_game("Hades", "Hades II"));
        assert_eq!(current_name("Overwatch 2"), "Overwatch");
    }

    #[test]
    fn profiles() {
        let ok = |t: &str, g: &str| validate_profile(t, g).unwrap();
        assert_eq!(ok("", ""), None);
        assert_eq!(ok("  Chill run  ", ""), Some(serde_json::json!({"title": "Chill run"})));
        assert_eq!(ok("", "English, #FPS,english , Chill"), Some(serde_json::json!({"tags": ["English", "FPS", "Chill"]})));
        assert!(validate_profile(&"x".repeat(140), "").is_ok() && validate_profile(&"x".repeat(141), "").unwrap_err().contains("140"));
        assert!(validate_profile("", "No Backseat").unwrap_err().contains("spaces"));
        assert!(validate_profile("", "no-backseat").unwrap_err().contains("letters and numbers"));
        assert!(validate_profile("", &"a".repeat(26)).is_err() && validate_profile("", &"a".repeat(25)).is_ok());
        assert!(validate_profile("", &(0..11).map(|i| format!("t{i}")).collect::<Vec<_>>().join(",")).unwrap_err().contains("10 tags"));
        assert!(validate_profile("", "\u{639}\u{631}\u{628}\u{64a}").is_ok());
    }

    #[test]
    fn small_things() {
        assert_eq!(unix_time("2026-12-24T10:00:00Z"), 1798106400);
        assert_eq!(unix_time("0001-01-01T00:00:00Z"), 0);
        assert_eq!(npath("C:/Games\\a\\..\\Hades/"), "c:\\games\\hades");
        assert_eq!(commas(1234567), "1,234,567");
        let p = protect(Some("abc"));
        assert!(p.as_str().unwrap().starts_with("dpapi2:"));
        assert_eq!(unprotect(p.as_str().unwrap()).as_deref(), Some("abc"));
        // tokens never go to other hosts, and nothing goes over plain http
        assert_eq!(real_http(Req::get("https://example.com/x").auth("Bearer secret".into())).0, 0);
        assert_eq!(real_http(Req::get("http://id.twitch.tv/oauth2/validate")).0, 0);
    }
}
