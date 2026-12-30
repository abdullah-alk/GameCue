//! Updates from GitHub Releases: only the real installer is offered, and it's checked before it runs.
use crate::util::*;
use serde_json::{Value as V, json};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

const API_URL: &str = "https://api.github.com/repos/abdullah-alk/gamecue/releases/latest";
pub const RELEASES_URL: &str = "https://github.com/abdullah-alk/gamecue/releases";
const INSTALLER: &str = "GameCueInstaller.exe";
const OLD_INSTALLER: &str = "TwitchGameChangerInstaller.exe"; // releases that have it are the old app's
const SUMS: &str = "SHA256SUMS.txt";
pub const EVERY: f64 = 24.0 * 3600.0;

pub fn version(v: &str) -> [u32; 3] {
    let mut out = [0; 3];
    for (o, p) in out.iter_mut().zip(v.trim_start_matches(['v', 'V']).split('.')) {
        *o = p.chars().filter(char::is_ascii_digit).collect::<String>().parse().unwrap_or(0);
    }
    out
}

fn asset(release: &V, name: &str) -> Option<String> {
    release.list("assets").iter().find(|a| a.s("name") == name && a.s("browser_download_url").starts_with("https://"))
        .map(|a| a.s("browser_download_url").to_string())
}

fn file() -> PathBuf { APP_DIR.join("last_update_check.json") }

/// Seconds until the next automatic check is due.
pub fn due_in() -> f64 {
    let left = read_json(&file()).map_or(0.0, |d| d.n("last_check")) + EVERY - now();
    left.clamp(0.0, EVERY) // a clock that was set back never postpones it
}

/// The update found last time, if it's still newer than this version.
pub fn remembered() -> Option<V> {
    read_json(&file())?.get("found").filter(|f| version(f.s("version")) > version(APP_VERSION)).cloned()
}

/// "Later": quiet until the next daily check, also after a restart.
pub fn later() {
    if let Some(mut d) = read_json(&file()) { d["later"] = true.into(); write_json(&file(), &d) }
}
pub fn is_later() -> bool { read_json(&file()).is_some_and(|d| d.b("later")) }

/// Ask GitHub now. Err when it can't be reached; Ok(None) when you have the newest version.
pub fn check(http: &Http) -> Result<Option<V>, ()> {
    let (st, d) = http(Req::get(API_URL));
    if st != 200 || !d.is_object() { return Err(()) }
    let found = newer(&d);
    write_json(&file(), &json!({"last_check": now(), "found": found}));
    Ok(found)
}

fn newer(d: &V) -> Option<V> {
    let tag = d.s("tag_name");
    if version(tag) <= version(APP_VERSION) || asset(d, OLD_INSTALLER).is_some() { return None }
    let page = Some(d.s("html_url")).filter(|p| p.starts_with("https://github.com/")).unwrap_or(RELEASES_URL);
    Some(json!({"version": tag.trim_start_matches(['v', 'V']), "notes": d.s("body"), "url": asset(d, INSTALLER), "sums": asset(d, SUMS), "page": page}))
}

/// The SHA-256 listed for the installer.
fn parse_sums(text: &str) -> Option<String> {
    text.lines().find_map(|l| {
        let m = re!(r"^\s*([0-9A-Fa-f]{64})\s+\*?(.+?)\s*$").captures(l)?;
        (&m[2] == INSTALLER).then(|| m[1].to_lowercase())
    })
}

const FAILED: &str = "Download failed. Check your internet and try again.";
const BAD_SUMS: &str = "This release's checksum is missing or broken, so the update can't be verified and wasn't installed.";

type Open<'a> = &'a dyn Fn(&str, u64) -> Result<(u64, Box<dyn Read>), u16>;

/// The shared client refuses anything but HTTPS, redirects included.
fn open_url(url: &str, timeout: u64) -> Result<(u64, Box<dyn Read>), u16> {
    let r = CLIENT.get(url).timeout(std::time::Duration::from_secs(timeout)).send().map_err(|_| 0u16)?;
    if !r.status().is_success() { return Err(r.status().as_u16()) }
    Ok((r.content_length().unwrap_or(0), Box::new(r)))
}

/// Download the installer and check it against the release's SHA256SUMS.txt. A file that fails is deleted.
pub fn download(info: &V, progress: impl FnMut(f64)) -> Result<PathBuf, String> {
    download_with(&open_url, info, &APP_DIR, progress)
}

fn download_with(open: Open, info: &V, dir: &Path, progress: impl FnMut(f64)) -> Result<PathBuf, String> {
    let (url, sums) = (info.s("url"), info.s("sums"));
    if url.is_empty() { return Err("No installer attached to this release. Use the release page.".into()) }
    if sums.is_empty() { return Err(BAD_SUMS.into()) }
    if !url.starts_with("https://") || !sums.starts_with("https://") { return Err("The download tried to leave HTTPS, so it was stopped.".into()) }
    let mut raw = vec![];
    let (_, r) = open(sums, 20).map_err(|st| if st == 404 { BAD_SUMS } else { FAILED })?;
    r.take(65537).read_to_end(&mut raw).map_err(|_| FAILED)?;
    let want = Some(raw).filter(|r| r.len() <= 65536).and_then(|r| parse_sums(&String::from_utf8_lossy(&r))).ok_or(BAD_SUMS)?;
    let target = dir.join("TwitchGameChangerInstaller_Update.exe");
    let res = fetch(open, url, &target, &want, progress);
    if res.is_err() { let _ = std::fs::remove_file(&target); }
    res.map(|_| target)
}

fn fetch(open: Open, url: &str, target: &Path, want: &str, mut progress: impl FnMut(f64)) -> Result<(), String> {
    use sha2::Digest;
    let (total, mut r) = open(url, 1800).map_err(|_| FAILED)?;
    let mut f = std::fs::File::create(target).map_err(|_| FAILED)?;
    let (mut h, mut buf, mut done) = (sha2::Sha256::new(), vec![0; 65536], 0u64);
    loop {
        let n = r.read(&mut buf).map_err(|_| FAILED)?;
        if n == 0 { break }
        f.write_all(&buf[..n]).map_err(|_| FAILED)?;
        h.update(&buf[..n]);
        done += n as u64;
        if total > 0 { progress((done as f64 / total as f64).min(1.0)) }
    }
    if h.finalize().iter().map(|b| format!("{b:02x}")).collect::<String>() != want {
        return Err("The download doesn't match the release's checksum. It was deleted and not run. Get the update from the release page.".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_real_installer() {
        let rel = |tag: &str, assets: &[(&str, &str)]| newer(&json!({"tag_name": tag, "body": "notes", "html_url": "https://github.com/r/9",
            "assets": assets.iter().map(|(n, u)| json!({"name": n, "browser_download_url": u})).collect::<Vec<_>>()}));
        let good = "https://github.com/dl/GameCueInstaller.exe";
        assert_eq!(rel("v9.0.0", &[("Something.exe", "https://x/y"), (INSTALLER, good)]).unwrap()["url"], good);
        for bad in [("GameCueInstaller-portable.exe", good), ("gamecueinstaller.exe", good), (INSTALLER, "http://github.com/dl/x.exe")] {
            let i = rel("v9.0.0", &[bad]).unwrap();
            assert!(i["url"].is_null() && i["page"] == "https://github.com/r/9");
        }
        assert!(rel(APP_VERSION, &[(INSTALLER, good)]).is_none() && rel("v1.0", &[(INSTALLER, good)]).is_none());
        assert!(rel("99.0", &[(OLD_INSTALLER, good)]).is_none()); // the old app's releases are never offered
        assert!(version("v2.0.10") > version("2.0.9") && version(APP_VERSION) > version("1.0") && version(shown_version()) == version(APP_VERSION));
    }

    #[test]
    fn checked_before_it_runs() {
        use sha2::Digest;
        let exe = b"MZ fake installer ".repeat(5000);
        let good: String = sha2::Sha256::digest(&exe).iter().map(|b| format!("{b:02X}")).collect();
        let dir = tempfile::tempdir().unwrap();
        let run = |sums: Option<String>, info: V| {
            let opened = std::cell::RefCell::new(0);
            let r = download_with(&|u, _| {
                *opened.borrow_mut() += 1;
                let b = if u.ends_with(".txt") { sums.clone().ok_or(404u16)?.into_bytes() } else { exe.clone() };
                Ok((b.len() as u64, Box::new(std::io::Cursor::new(b))))
            }, &info, dir.path(), |_| {});
            (r, opened.into_inner())
        };
        let info = json!({"url": "https://g/GameCueInstaller.exe", "sums": "https://g/SHA256SUMS.txt"});
        let (ok, _) = run(Some(format!("{good}  {INSTALLER}\r\n")), info.clone());
        assert_eq!(std::fs::read(ok.as_ref().unwrap()).unwrap(), exe);
        std::fs::remove_file(ok.unwrap()).unwrap();
        let bad = |r: (Result<PathBuf, String>, i32), word: &str, n: i32| {
            assert!(r.0.unwrap_err().contains(word) && r.1 == n);
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0); // a file that wasn't verified is deleted
        };
        bad(run(Some(format!("{}  {INSTALLER}", "0".repeat(64))), info.clone()), "doesn't match", 2);
        for s in [None, Some(String::new()), Some(format!("{good}  Other.exe")), Some(format!("{}  {INSTALLER}", &good[1..])), Some("x".repeat(70000))] {
            bad(run(s, info.clone()), "missing or broken", 1); // the installer isn't even downloaded
        }
        bad(run(None, json!({"url": "https://g/x.exe"})), "missing or broken", 0);
        bad(run(None, json!({"url": "http://g/x.exe", "sums": "https://g/s"})), "HTTPS", 0);
        assert!(open_url("http://github.com/x", 5).is_err());
    }
}
