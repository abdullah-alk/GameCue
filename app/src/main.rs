//! GameCue: your Twitch and Kick category follows the game you're playing.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
mod app;
mod art;
mod chat;
mod launch;
mod monitor;
mod platform;
mod scan;
mod update;
mod util;
mod worker;

use app::{App, Host, Hub, Shared};
use serde_json::{Value as V, json};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, RunEvent, WebviewUrl, WebviewWindowBuilder, WindowEvent, Wry};
use util::*;

const AUMID: &str = "M84T1.GameCue"; // what Windows files the notifications under
static HUB: OnceLock<Hub> = OnceLock::new();
fn post(f: impl FnOnce(&mut App) + Send + 'static) { if let Some(h) = HUB.get() { h.post(f) } }

struct Window { app: AppHandle, front: Arc<AtomicBool>, check: CheckMenuItem<Wry> }

impl Host for Window {
    fn push(&self, kind: &str, data: V) { let _ = self.app.emit_to("main", kind, data); }

    fn show(&self) {
        if let Some(w) = self.app.get_webview_window("main") {
            let _ = w.unminimize();
            let _ = w.show();
            let _ = w.set_focus();
            return;
        }
        // built when it's needed and thrown away when it's closed: in the tray there's no browser engine in memory
        let web = std::env::var_os("LOCALAPPDATA").map_or(APP_DIR.clone(), Into::into).join("GameCue");
        let b = WebviewWindowBuilder::new(&self.app, "main", WebviewUrl::default()).title(APP_NAME).theme(Some(tauri::Theme::Dark)).inner_size(1240.0, 800.0).min_inner_size(960.0, 640.0)
            .center().decorations(false).shadow(true).visible(false).data_directory(web).disable_drag_drop_handler()
            .on_page_load(|w, p| if p.event() == tauri::webview::PageLoadEvent::Finished { let _ = w.show(); let _ = w.set_focus(); });
        let b = if glass() { b.transparent(true).effects(tauri::utils::config::WindowEffectsConfig { effects: vec![tauri::window::Effect::Acrylic], ..Default::default() }) }
                else { b.background_color(tauri::window::Color(14, 9, 24, 255)) };
        if let Err(e) = b.build() { eprintln!("window: {e}") }
    }

    fn in_front(&self) -> bool { self.front.load(Ordering::Relaxed) }

    fn notify(&self, title: &str, text: &str) {
        let _ = tauri_winrt_notification::Toast::new(AUMID).title(title).text1(text).sound(None).on_activated(|_| { post(App::show); Ok(()) }).show();
    }

    fn tray(&self, tooltip: &str, detection: bool) {
        if let Some(t) = self.app.tray_by_id("tray") { let _ = t.set_tooltip(Some(tooltip.chars().take(120).collect::<String>())); }
        let _ = self.check.set_checked(detection);
    }

    fn open(&self, url: &str) { if url.starts_with("https://") { shell_open(url, "", ""); } }

    fn quit(&self) { self.app.exit(0) }
}

/// Windows 11 blurs what's behind the window itself. Older versions get a solid dark background.
fn glass() -> bool {
    let build: Option<String> = winreg::RegKey::predef(winreg::enums::HKEY_LOCAL_MACHINE).open_subkey(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion")
        .and_then(|k| k.get_value("CurrentBuildNumber")).ok();
    build.and_then(|b| b.parse::<u32>().ok()).is_some_and(|b| b >= 22000)
}

/// Notifications carry the app's own name and icon.
fn register_notifications() {
    let icon = APP_DIR.join("icon.png");
    let png = include_bytes!("../icons/small.png");
    if std::fs::metadata(&icon).map(|m| m.len()).ok() != Some(png.len() as u64) { let _ = std::fs::write(&icon, png); }
    if let Ok((k, _)) = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER).create_subkey(format!(r"Software\Classes\AppUserModelId\{AUMID}")) {
        let _ = k.set_value("DisplayName", &APP_NAME);
        let _ = k.set_value("IconUri", &icon.to_string_lossy().as_ref());
    }
}

/// What the page needs when it opens: the state, and the chat so far.
#[tauri::command]
async fn init(hub: tauri::State<'_, Hub>, shared: tauri::State<'_, Arc<Shared>>) -> Result<V, String> {
    let state = hub.ask(|a| a.snapshot()).ok_or("closing")?;
    Ok(json!({"state": state, "chat": lock(&shared.chat).1, "glass": glass()}))
}

#[tauri::command]
async fn act(name: String, args: V, hub: tauri::State<'_, Hub>) -> Result<V, String> {
    hub.ask(move |a| a.act(&name, &args)).ok_or("closing".into())
}

#[tauri::command]
async fn pick_folder(window: tauri::WebviewWindow) -> Option<String> {
    let d = rfd::AsyncFileDialog::new().set_parent(&window).set_title("Choose the game's install folder").pick_folder().await?;
    Some(d.path().to_string_lossy().into_owned())
}

/// The listener that marks this as the running copy, or None when another one was asked to show itself.
fn single_instance() -> Option<Option<TcpListener>> {
    let port = std::env::var("GAMECUE_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(47615); // another port lets a test copy run beside yours
    if let Ok(l) = TcpListener::bind(("127.0.0.1", port)) { return Some(Some(l)) }
    let told = TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_secs(2)).and_then(|mut s| s.write_all(b"show"));
    if told.is_ok() { None } else { Some(None) } // the port belongs to something else: start anyway
}

fn main() {
    let Some(instance) = single_instance() else { return };
    let hidden = std::env::args().any(|a| a == "--startup");
    let front = Arc::new(AtomicBool::new(false));
    let f2 = front.clone();
    let app = tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![init, act, pick_folder])
        .register_asynchronous_uri_scheme_protocol("art", |ctx, req, out| {
            // art://localhost/cover/<game>: ready-made images only; a missing one is made, and the page is told
            let app = ctx.app_handle().clone();
            tauri::async_runtime::spawn_blocking(move || {
                let path = url::form_urlencoded::parse(req.uri().path().trim_start_matches('/').as_bytes()).next().map_or(String::new(), |p| p.0.into_owned()); // undoes %20 and the like
                let img = path.split_once('/').filter(|(k, _)| matches!(*k, "icon" | "cover")).and_then(|(kind, key)| {
                    let game = lock(&app.try_state::<Arc<Shared>>()?.games).iter().find(|g| name_key(&g.name) == key).cloned()?;
                    app.try_state::<Arc<art::ArtStore>>()?.get(kind, &game)
                });
                let mime = if path.starts_with("icon") { "image/png" } else { "image/jpeg" };
                let r = tauri::http::Response::builder();
                out.respond(match img {
                    Some(b) => r.header("Content-Type", mime).header("Cache-Control", "max-age=86400").body(b),
                    None => r.status(404).header("Cache-Control", "no-store").body(vec![]),
                }.unwrap());
            });
        })
        .setup(move |app| {
            register_notifications();
            let h = app.handle();
            let check = CheckMenuItem::with_id(h, "toggle", "Game detection", true, true, None::<&str>)?;
            let menu = Menu::with_items(h, &[&MenuItem::with_id(h, "open", format!("Open {APP_NAME}"), true, None::<&str>)?, &check,
                &PredefinedMenuItem::separator(h)?, &MenuItem::with_id(h, "quit", "Quit", true, None::<&str>)?])?;
            TrayIconBuilder::with_id("tray").icon(app.default_window_icon().cloned().ok_or("no icon")?).tooltip(APP_NAME).menu(&menu).show_menu_on_left_click(false)
                .on_menu_event(|_, e| match e.id().as_ref() {
                    "open" => post(App::show),
                    "toggle" => post(App::toggle_detection),
                    "quit" => post(App::quit),
                    _ => {}
                })
                .on_tray_icon_event(|_, e| if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e { post(App::show) })
                .build(app)?;
            let (hub, shared, art) = app::start(Arc::new(Window { app: h.clone(), front: f2, check }));
            app.manage(hub.clone());
            app.manage(shared);
            app.manage(art);
            let _ = HUB.set(hub);
            if !hidden { post(App::show) }
            if let Some(l) = instance {
                spawn(move || for mut s in l.incoming().flatten() {
                    let mut b = [0; 4];
                    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
                    if s.read_exact(&mut b).is_ok() && &b == b"show" { post(App::show) }
                });
            }
            Ok(())
        })
        .on_window_event(move |_, e| match e {
            WindowEvent::Focused(f) => front.store(*f, Ordering::Relaxed),
            WindowEvent::Destroyed => { front.store(false, Ordering::Relaxed); post(App::closed) }
            _ => {}
        })
        .build(tauri::generate_context!());
    match app {
        Ok(app) => app.run(|_, e| if let RunEvent::ExitRequested { api, code: None, .. } = e { api.prevent_exit() }), // closing the window keeps it in the tray
        Err(e) => eprintln!("{e}"),
    }
}
