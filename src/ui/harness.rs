//! Test-only: runs the real launcher off-screen and renders it to PNG.
//!
//! The window lives on a private desktop (never shown, no real input), with
//! `%APPDATA%`/`%LOCALAPPDATA%` pointed at a temporary folder so the user's
//! settings, history and clipboard are untouched, and in headless mode so
//! nothing system-wide is changed (startup entry, tray, hotkeys, hooks).
//!
//! `SIGMA5_SNAP_DIR=<dir> cargo test --release launcher_snapshots -- --ignored --nocapture`

use super::*;

#[link(name = "user32")]
unsafe extern "system" {
    fn CreateDesktopW(name: PCWSTR, dev: PCWSTR, mode: *const core::ffi::c_void, flags: u32, access: u32, sa: *const core::ffi::c_void) -> isize;
    fn SetThreadDesktop(desk: isize) -> i32;
    fn CloseDesktop(desk: isize) -> i32;
}

/// Processes window messages for `ms` milliseconds.
pub fn pump(ms: u64) {
    let until = Instant::now() + Duration::from_millis(ms);
    let mut msg = MSG::default();
    while Instant::now() < until {
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Runs `f` against a live launcher created with `config` (TOML).
pub fn run(name: &str, config: &str, f: impl FnOnce(&mut Launcher) + Send + 'static) {
    crate::ui::set_headless();
    let dir = std::env::temp_dir().join(format!("sigma5-harness-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("SIGMA5")).unwrap();
    std::fs::write(dir.join("SIGMA5").join("config.toml"), config).unwrap();
    unsafe {
        std::env::set_var("APPDATA", &dir);
        std::env::set_var("LOCALAPPDATA", &dir);
    }
    let desk_name = crate::util::wide(&format!("SIGMA5.Harness.{name}"));
    std::thread::spawn(move || unsafe {
        let desk = CreateDesktopW(PCWSTR(desk_name.as_ptr()), PCWSTR::null(), std::ptr::null(), 0, 0x1000_0000, std::ptr::null());
        assert!(desk != 0 && SetThreadDesktop(desk) != 0, "private desktop");
        let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
        let hwnd = create();
        pump(300);
        let ui = &mut *(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Launcher);
        f(ui);
        let _ = DestroyWindow(hwnd);
        pump(50);
        CloseDesktop(desk);
    })
    .join()
    .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

impl Launcher {
    /// Types into the search box as a user would.
    pub fn type_query(&mut self, text: &str) {
        let w = wide(text);
        unsafe {
            let _ = SetWindowTextW(self.edit, PCWSTR(w.as_ptr()));
        }
        self.on_query_changed();
        pump(30);
    }

    pub fn test_show(&mut self) {
        self.show();
        pump(50);
    }

    pub fn test_mode(&mut self, mode: Mode) {
        self.enter_mode(mode);
        pump(30);
    }

    pub fn test_add_color(&mut self, hex: &str) {
        self.colors.add(crate::colors::parse(hex).unwrap());
    }

    pub fn test_pulse(&mut self, row: Option<usize>, t: f32) {
        self.pulse_row = row;
        self.pulse_start = Some(Instant::now() - Duration::from_millis((t * m::PULSE_MS as f32) as u64));
    }

    /// Renders the window (including the search box) to a PNG.
    pub fn snapshot(&mut self, path: &std::path::Path) {
        let (w, h) = self.client_size();
        unsafe {
            let screen = GetDC(None);
            let dc = windows::Win32::Graphics::Gdi::CreateCompatibleDC(Some(screen));
            let info = windows::Win32::Graphics::Gdi::BITMAPINFO {
                bmiHeader: windows::Win32::Graphics::Gdi::BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<windows::Win32::Graphics::Gdi::BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            let bmp = windows::Win32::Graphics::Gdi::CreateDIBSection(Some(dc), &info, windows::Win32::Graphics::Gdi::DIB_RGB_COLORS, &mut bits, None, 0).unwrap();
            let old = SelectObject(dc, bmp.into());
            windows::Win32::Graphics::Gdi::SetBkMode(dc, windows::Win32::Graphics::Gdi::TRANSPARENT);
            paint::draw(self, dc, w, h);
            // The search box is a child control: print it in place.
            let mut rc = RECT::default();
            let _ = GetWindowRect(self.edit, &mut rc);
            let mut pt = POINT { x: rc.left, y: rc.top };
            let _ = windows::Win32::Graphics::Gdi::ScreenToClient(self.hwnd, &mut pt);
            let mut prev = POINT::default();
            let _ = windows::Win32::Graphics::Gdi::SetViewportOrgEx(dc, pt.x, pt.y, Some(&mut prev));
            SendMessageW(self.edit, WM_PRINT, Some(WPARAM(dc.0 as usize)), Some(LPARAM((PRF_CLIENT | PRF_ERASEBKGND) as isize)));
            let _ = windows::Win32::Graphics::Gdi::SetViewportOrgEx(dc, prev.x, prev.y, None);
            let _ = windows::Win32::Graphics::Gdi::GdiFlush();
            let px = std::slice::from_raw_parts(bits as *const u32, (w * h) as usize);
            crate::ui::draw::write_png(&path.to_string_lossy(), px, w as usize, h as usize, 1);
            SelectObject(dc, old);
            let _ = DeleteObject(bmp.into());
            let _ = windows::Win32::Graphics::Gdi::DeleteDC(dc);
            ReleaseDC(None, screen);
        }
    }
}

const BASE_CONFIG: &str = r#"
hotkey = "Ctrl+Alt+Shift+F24"
theme = "dark"
accent = "violet"
disabled_modules = ["clipboard"]
"#;

#[test]
#[ignore]
fn launcher_snapshots() {
    let Ok(dir) = std::env::var("SIGMA5_SNAP_DIR") else { return };
    let dir = std::path::PathBuf::from(dir);
    for (theme, cfg) in [("dark", BASE_CONFIG.to_string()), ("light", BASE_CONFIG.replace("\"dark\"", "\"light\""))] {
        let dir = dir.clone();
        run(theme, &cfg, move |ui| {
            ui.test_show();
            pump(2500); // app index, icons and file index arrive
            ui.snapshot(&dir.join(format!("{theme}-1-root.png")));
            ui.type_query("lab");
            ui.snapshot(&dir.join(format!("{theme}-2-search.png")));
            ui.type_query("#ab72ff");
            ui.snapshot(&dir.join(format!("{theme}-3-colour.png")));
            ui.type_query("3 kN * 0.5 m");
            ui.snapshot(&dir.join(format!("{theme}-4-calc.png")));
            ui.test_pulse(Some(1), 0.25);
            ui.snapshot(&dir.join(format!("{theme}-5-calc-pulse.png")));
            ui.type_query("");
            for c in ["#AB72FF", "#12AA9C", "#F58220", "#1C1C1F"] {
                ui.test_add_color(c);
            }
            ui.test_mode(Mode::Colors);
            ui.test_pulse(Some(3), 0.3);
            ui.snapshot(&dir.join(format!("{theme}-6-colours.png")));
            ui.test_mode(Mode::Files);
            ui.type_query("eng draw");
            ui.snapshot(&dir.join(format!("{theme}-7-files.png")));
            ui.test_mode(Mode::Root);
            ui.type_query("");
            ui.test_mode(Mode::Root);
            ui.start_pick(HWND::default());
            ui.type_query("col");
            ui.snapshot(&dir.join(format!("{theme}-8-pick.png")));
            ui.hide();
            ui.test_show();
            ui.test_mode(Mode::Suggest);
            ui.type_query("Spotify controls in the top bar");
            ui.snapshot(&dir.join(format!("{theme}-9-suggest.png")));
            println!("{theme}: top bar {:?}", ui.sysinfo);
        });
    }
    // A customised look: rounded corners, another font, custom colours.
    let custom = format!(
        "{BASE_CONFIG}
[appearance]
corner_radius = 8
font = \"Bahnschrift\"
search_font = \"Bahnschrift\"
font_scale = 110
         width = 820
row_height = 50
background = \"#0E1A24\"
accent_color = \"#FF8800\"
"
    );
    let d = dir.clone();
    run("custom", &custom, move |ui| {
        ui.test_show();
        pump(2500);
        ui.snapshot(&d.join("custom-1-root.png"));
        ui.type_query("3 kN * 0.5 m");
        ui.snapshot(&d.join("custom-2-calc.png"));
    });
}

impl Launcher {
    /// The web-search row, if present: (index, url).
    fn web_row(&self) -> Vec<(usize, String)> {
        let mut v = Vec::new();
        for (i, r) in self.rows.iter().enumerate() {
            if let Row::Item(it) = r {
                if let Action::Web(u) = &it.action {
                    v.push((i, u.clone()));
                }
            }
        }
        v
    }
}

#[test]
#[ignore]
fn web_search_rows() {
    let dir = std::env::var("SIGMA5_SNAP_DIR").ok().map(std::path::PathBuf::from);
    run("web", BASE_CONFIG, move |ui| {
        ui.test_show();
        pump(2500);
        ui.type_query("lab");
        let w = ui.web_row();
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].0, ui.rows.len() - 1, "web row last");
        assert!(w[0].1.ends_with("?q=lab"));
        assert!(ui.rows.len() > 2, "normal results still present");
        if let Some(d) = &dir {
            ui.snapshot(&d.join("web-1-normal.png"));
        }
        ui.type_query("qzxjvkwpq");
        let w = ui.web_row();
        assert_eq!(ui.rows.iter().filter(|r| r.selectable()).count(), 1);
        assert_eq!(ui.selected, Some(w[0].0));
        // Files found after typing take the selection back from the lone Google row.
        let files = ui.files.take();
        ui.type_query("zqxbracket");
        assert_eq!(ui.selected, Some(ui.web_row()[0].0));
        let late = std::env::temp_dir().join(format!("sigma5-late-{}", std::process::id()));
        std::fs::create_dir_all(&late).unwrap();
        std::fs::write(late.join("zqxbracket.txt"), "x").unwrap();
        ui.files = Some(crate::files::FileIndex::build(&[crate::files::Root::local(&late)]).into());
        ui.refresh_rows(true);
        assert!(matches!(ui.selected_action(), Some(Action::OpenFile { .. })), "late file selected");
        // ...but a Google row the user chose stays selected.
        let web = ui.web_row()[0].0;
        ui.selected = Some(web);
        ui.refresh_rows(true);
        assert_eq!(ui.selected, Some(web));
        let _ = std::fs::remove_dir_all(&late);
        ui.files = files;
        ui.type_query("g beam deflection");
        let w = ui.web_row();
        assert_eq!(w, vec![(0, "https://www.google.com/search?q=beam%20deflection".to_string())]);
        assert_eq!(ui.selected, Some(0));
        ui.type_query("G 5 kg");
        assert_eq!(ui.web_row()[0].0, 0, "explicit g beats the calculator");
        assert_eq!(ui.selected, Some(0));
        assert!(ui.rows.iter().any(|r| matches!(r, Row::Calc(_))), "calculator kept below");
        ui.type_query("g");
        let w = ui.web_row();
        assert!(w[0].1.ends_with("?q=g") && w[0].0 == ui.rows.len() - 1);
        ui.type_query("g beam deflection");
        if let Some(d) = &dir {
            ui.snapshot(&d.join("web-2-g-prefix.png"));
        }
        ui.type_query("");
        assert!(ui.web_row().is_empty());
    });
    let off = BASE_CONFIG.replace("[\"clipboard\"]", "[\"clipboard\", \"web\"]");
    run("web-off", &off, |ui| {
        ui.test_show();
        pump(300);
        for q in ["lab", "g beam deflection", "qzxjvkwpq"] {
            ui.type_query(q);
            assert!(ui.web_row().is_empty(), "web off: {q}");
        }
    });
}

impl Launcher {
    /// Pretends a track is playing (with gradient "album art" and some level history).
    pub fn test_media(&mut self, playing: bool) {
        let n = 256;
        let px = (0..n * n)
            .map(|i| {
                let (x, y) = (i % n, i / n);
                (40 + x * 160 / n) << 16 | (30 + y * 90 / n) << 8 | (150 + (x + y) * 90 / (2 * n))
            })
            .collect();
        let art = std::sync::Arc::new(crate::media::Art { size: n as i32, px });
        self.on_media(Some(crate::media::NowPlaying {
            title: "Midnight City".into(),
            artist: "M83".into(),
            album: "Hurry Up, We're Dreaming".into(),
            app: "Spotify.exe".into(),
            playing,
            position_ms: Some(83_000),
            duration_ms: Some(243_000),
            read_at: Instant::now(),
            art: Some(art),
        }));
        for i in 0..60 {
            let v = ((i as f32 * 0.7).sin() * 0.5 + 0.5) * 0.6 + ((i * 37 % 11) as f32 / 11.0) * 0.4;
            self.levels.push(v * v);
        }
    }

    /// Types into the Typing Test as a user would.
    pub fn test_type(&mut self, s: &str) {
        for c in s.encode_utf16() {
            self.on_type_char(c);
        }
    }
}

#[test]
#[ignore]
fn new_pages_snapshots() {
    let Ok(dir) = std::env::var("SIGMA5_SNAP_DIR") else { return };
    let dir = std::path::PathBuf::from(dir);
    let cfg = format!("{BASE_CONFIG}\n[top_bar]\nitems = [\"clock\", \"date\", \"media\", \"cpu\", \"ram\"]\n");
    for (theme, cfg) in [("dark", cfg.clone()), ("light", cfg.replace("\"dark\"", "\"light\""))] {
        let dir = dir.clone();
        run(&format!("pages-{theme}"), &cfg, move |ui| {
            ui.test_show();
            ui.snapshot(&dir.join(format!("{theme}-a-nothing-playing.png")));
            ui.test_media(true);
            ui.snapshot(&dir.join(format!("{theme}-b-topbar-media.png")));
            ui.test_mode(Mode::Media);
            ui.snapshot(&dir.join(format!("{theme}-c-now-playing.png")));
            ui.test_media(false);
            ui.snapshot(&dir.join(format!("{theme}-d-paused.png")));
            ui.go_back();
            ui.test_mode(Mode::Typing);
            ui.snapshot(&dir.join(format!("{theme}-e-typing-start.png")));
            let words: Vec<&str> = ui.typing.as_ref().unwrap().words[..10].to_vec();
            let mut s = String::new();
            for (i, w) in words[..9].iter().enumerate() {
                // A couple of mistakes: a wrong letter, then an extra one.
                let w = match i {
                    2 => w.replacen(|_| true, "x", 1),
                    4 => format!("{w}s"),
                    _ => w.to_string(),
                };
                s.push_str(&w);
                s.push(' ');
            }
            ui.test_type(&s);
            ui.test_type(&words[9][..2]);
            ui.snapshot(&dir.join(format!("{theme}-f-typing-run.png")));
            // Finish a 10-word run for the results screen.
            ui.set_typing_kind(crate::typing::Kind::Words(10));
            let words: Vec<&str> = ui.typing.as_ref().unwrap().words.clone();
            ui.typing.as_mut().unwrap().started = Some(Instant::now() - Duration::from_secs(9));
            ui.test_type(&words.join(" "));
            ui.snapshot(&dir.join(format!("{theme}-g-typing-results.png")));
            ui.go_back();
            ui.test_mode(Mode::Greek);
            ui.snapshot(&dir.join(format!("{theme}-h-greek.png")));
            ui.go_back();
            ui.type_query("theta");
            ui.snapshot(&dir.join(format!("{theme}-i-root-theta.png")));
        });
    }
}

#[test]
#[ignore]
fn harvest_snapshots() {
    let Ok(dir) = std::env::var("SIGMA5_SNAP_DIR") else { return };
    let dir = std::path::PathBuf::from(dir);
    run("harvest", BASE_CONFIG, move |ui| {
        ui.test_show();
        ui.test_mode(Mode::Typing);
        ui.snapshot(&dir.join("harvest-0-start.png"));
        ui.set_typing_kind(crate::typing::Kind::Words(25));
        pump(30);
        let words: Vec<&str> = ui.typing.as_ref().unwrap().words.clone();
        ui.typing.as_mut().unwrap().started = Some(Instant::now() - Duration::from_secs(20));
        let mut s = String::new();
        for (i, w) in words.iter().enumerate() {
            if i == 3 { s.push_str("xx") } else { s.push_str(w) }
            s.push(' ');
        }
        // Type all but the last word, draw a frame (records word positions), then finish.
        let cut = s.trim_end().rfind(' ').unwrap();
        ui.test_type(&s[..cut + 1]);
        ui.snapshot(&dir.join("harvest-1-before.png"));
        ui.test_type(words[24]);
        ui.snapshot(&dir.join("harvest-2-result.png"));
        println!("harvest: {:?}", ui.harvest);
        // The fly-off layer (built directly: headless runs skip the animation).
        let mut fx = ui.make_fly().expect("words to fly");
        println!("fly-off: {} pixels on a {}x{} layer", fx.parts.len(), fx.ov.gw, fx.ov.gh);
        assert!(fx.parts.len() > 300);
        fx.start = Instant::now() - Duration::from_millis(500);
        ui.fly = Some(fx);
        ui.on_fly_timer();
        let lit = ui.fly.as_ref().unwrap().ov.lit();
        println!("fly-off frame: {lit} pixels lit");
        {
            let ov = &mut ui.fly.as_mut().unwrap().ov;
            let (gw, gh) = (ov.gw, ov.gh);
            let px: Vec<u32> = ov.grid().iter().enumerate().map(|(i, &c)| if c == crate::ui::fidget::KEY { if (i % gw / 40 + i / gw / 40) % 2 == 0 { 0x2A2D38 } else { 0x23252E } } else { c }).collect();
            crate::ui::draw::write_png(&dir.join("harvest-3-flyoff.png").to_string_lossy(), &px, gw, gh, 2);
        }
        assert!(lit > 100);
        ui.fly.as_mut().unwrap().start = Instant::now() - Duration::from_secs(3);
        ui.on_fly_timer();
        assert!(ui.fly.is_none(), "it ends on its own");
        // A second test in the same hour is practice.
        ui.typing_restart();
        ui.snapshot(&dir.join("harvest-7-practice.png"));
    });
}

// ----- N5 ----------------------------------------------------------------------

const N5_CONFIG: &str = r#"
hotkey = "Ctrl+Alt+Shift+F24"
theme = "dark"
accent = "violet"
disabled_modules = ["clipboard", "files"]

[top_bar]
items = ["clock", "date", "n5"]
"#;

/// Made-up projects; never real ones.
const N5_STATUS: &str = r#"{"schema":1,"n5Version":"0.7.0","writtenAt":"2027-01-02T07:30:00Z","pid":4242,"exe":"C:\\Nowhere\\n5.exe","needsYou":3,
"projects":[
 {"id":"rocket-engine","name":"Rocket Engine","desk":2,"stage":"building","call":"go","headline":"Nozzle test cleared for Friday","folder":"C:\\Windows","site":"https://rocket.example","github":"https://github.com/example/rocket","waits":1},
 {"id":"lab-notes","name":"Lab Notes","desk":1,"stage":"planning","call":"hold","headline":"Waiting on the supplier's quote","waits":0},
 {"id":"wind-tunnel","name":"Wind Tunnel","desk":3,"call":"no-go","headline":"Fan motor failed","silencedUntil":"2027-01-09T00:00:00Z"},
 {"id":"thesis-draft","name":"Thesis Draft","desk":null,"call":null,"headline":null,"waits":2}],
"waiting":[]}"#;

fn n5_now() -> i64 {
    crate::n5::parse_time("2027-01-02T07:31:00Z").unwrap()
}

fn n5_later() -> i64 {
    crate::n5::parse_time("2027-01-02T07:40:00Z").unwrap()
}

fn n5_write(json: &str) {
    let path = crate::n5::status_path();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, json).unwrap();
}

impl Launcher {
    /// Row keys in order ("#Title" for headers).
    fn row_keys(&self) -> Vec<String> {
        self.rows
            .iter()
            .map(|r| match r {
                Row::Header(h) => format!("#{h}"),
                Row::Item(it) => it.key.clone(),
                Row::Calc(_) => "calc".into(),
            })
            .collect()
    }

    fn selected_key(&self) -> Option<String> {
        match self.rows.get(self.selected?)? {
            Row::Item(it) => Some(it.key.clone()),
            _ => None,
        }
    }

    fn row_item(&self, i: usize) -> &crate::providers::Item {
        match &self.rows[i] {
            Row::Item(it) => it,
            _ => panic!("row {i} is not an item"),
        }
    }

    /// Uses the injected process check and clock (and reads the file again).
    fn n5_test_setup(&mut self, clock: fn() -> i64) {
        self.n5.pid_is_n5 = |pid| pid == 4242;
        self.n5.clock = clock;
        self.n5_tick(true);
    }
}

fn no_n5_rows(ui: &Launcher, what: &str) {
    assert!(!ui.row_keys().iter().any(|k| k.starts_with("n5:") || k == "#N5"), "{what}: {:?}", ui.row_keys());
}

#[test]
#[ignore]
fn n5_rows() {
    let dir = std::env::var("SIGMA5_SNAP_DIR").ok().map(std::path::PathBuf::from);
    let d2 = dir.clone();
    run("n5", N5_CONFIG, move |ui| {
        let snap = |ui: &mut Launcher, name: &str| {
            if let Some(d) = &dir {
                ui.snapshot(&d.join(name));
            }
        };
        // No status file: completely invisible.
        ui.test_show();
        ui.n5_test_setup(n5_now);
        pump(300);
        for q in ["n5", "n5 lab notes", "n5 lab notes fix the icon", "rocket", "what needs you", "assistant"] {
            ui.type_query(q);
            no_n5_rows(ui, &format!("no file, {q:?}"));
        }
        assert!(ui.n5.view.is_none());
        ui.type_query("");
        snap(ui, "n5-0-no-file.png");

        // A late refresh: "n5 lab notes ..." was typed before N5 wrote its file.
        ui.type_query("n5 lab notes fix the icon");
        assert_eq!(ui.rows.iter().filter(|r| r.selectable()).count(), 1, "only the Google row");
        assert!(matches!(ui.selected_action(), Some(Action::Web(_))));
        n5_write(N5_STATUS);
        ui.n5_tick(true);
        let keys = ui.row_keys();
        assert_eq!(keys[..2], ["#N5", "n5:msg:lab-notes"], "{keys:?}");
        assert_eq!(ui.selected, Some(1), "the new top row gets the selection, not the Google row");
        assert!(matches!(ui.rows.last(), Some(Row::Item(it)) if matches!(it.action, Action::Web(_))), "Google stays last");

        // A project by name, ranking with everything else; never listed for an empty query.
        ui.type_query("rocket");
        let keys = ui.row_keys();
        assert!(keys.contains(&"n5:project:rocket-engine".to_string()), "{keys:?}");
        assert!(!keys.iter().any(|k| k == "#N5"), "no N5 header outside n5 queries");
        let i = ui.rows.iter().position(|r| matches!(r, Row::Item(it) if it.key == "n5:project:rocket-engine")).unwrap();
        assert_eq!(ui.selected, Some(i), "the best match is selected");
        let it = ui.row_item(i);
        assert_eq!((it.accessory.as_str(), it.subtitle.as_str()), ("N5", "Go · Nozzle test cleared for Friday"));
        assert_eq!(ui.action_verb(), Some("Open Desk"));
        snap(ui, "n5-1-project.png");
        ui.type_query("what needs");
        assert!(ui.row_keys().contains(&"n5:waiting".to_string()));
        ui.type_query("your n5 assi");
        assert!(ui.row_keys().contains(&"n5:assistant".to_string()));
        ui.type_query("");
        assert!(!ui.row_keys().iter().any(|k| k.starts_with("n5:")), "empty query lists no projects");

        // Enter opens the desk and remembers it (Recent finds it again).
        ui.type_query("rocket");
        ui.activate(ui.selected.unwrap(), false);
        assert_eq!(ui.n5_launched, [crate::n5::Op::Project("rocket-engine".into())]);
        ui.n5_launched.clear();
        ui.type_query("");
        assert!(ui.row_keys().contains(&"n5:project:rocket-engine".to_string()), "Recent rebuilds it from the key");

        // "n5": What needs you, then projects with something waiting, then desk order.
        ui.type_query("N5");
        let keys = ui.row_keys();
        assert_eq!(
            keys[..6],
            ["#N5", "n5:waiting", "n5:project:rocket-engine", "n5:project:thesis-draft", "n5:project:lab-notes", "n5:project:wind-tunnel"],
            "{keys:?}"
        );
        assert_eq!(ui.selected, Some(1));
        assert_eq!(keys.iter().filter(|k| *k == "n5:waiting").count(), 1, "no duplicate of What needs you");
        let it = ui.row_item(1);
        assert_eq!((it.title.as_str(), it.subtitle.as_str()), ("What needs you", "3 need you"));
        let it = ui.row_item(5);
        assert_eq!((it.accessory.as_str(), matches!(it.action, Action::N5 { dim: true, .. })), ("Silenced", true));
        assert!(matches!(ui.rows.last(), Some(Row::Item(it)) if matches!(it.action, Action::Web(_))));
        snap(ui, "n5-2-glance.png");
        ui.activate(1, false);
        assert_eq!(ui.n5_launched.pop(), Some(crate::n5::Op::Waiting));
        ui.type_query("n5 tunn");
        assert_eq!(ui.row_keys()[..2], ["#N5", "n5:project:wind-tunnel"]);

        // A user's own choice survives a late refresh; a top row they never chose doesn't.
        ui.type_query("n5");
        ui.selected = Some(4); // Lab Notes
        n5_write(&N5_STATUS.replace("Fan motor failed", "Fan motor replaced"));
        ui.n5_tick(true);
        assert_eq!(ui.selected_key().as_deref(), Some("n5:project:lab-notes"));
        ui.selected = Some(1);
        n5_write(&N5_STATUS.replace("\"needsYou\":3", "\"needsYou\":4"));
        ui.n5_tick(true);
        assert_eq!(ui.selected, Some(1));
        assert_eq!(ui.row_item(1).subtitle, "4 need you", "the list followed the file");

        // "n5 lab notes": Open desk first.
        ui.type_query("n5 lab notes");
        assert_eq!(ui.row_keys()[..2], ["#N5", "n5:project:lab-notes"]);
        assert_eq!(ui.selected, Some(1));
        ui.type_query("n5 Rocket-Engine");
        let keys = ui.row_keys();
        assert_eq!(keys[..5], ["#N5", "n5:project:rocket-engine", "n5:folder:rocket-engine", "n5:site:rocket-engine", "n5:github:rocket-engine"], "{keys:?}");
        assert_eq!(ui.selected, Some(1));
        snap(ui, "n5-3-desk.png");

        // "n5 lab notes fix the icon": a message row, selected; Enter starts N5 with it.
        ui.type_query("n5 lab notes fix the icon");
        let keys = ui.row_keys();
        assert_eq!(keys[..3], ["#N5", "n5:msg:lab-notes", "#Web"], "{keys:?}");
        assert_eq!(ui.selected, Some(1));
        assert_eq!(ui.action_verb(), Some("Draft in N5"));
        assert_eq!(ui.row_item(1).title, "Message Lab Notes: “fix the icon”");
        snap(ui, "n5-4-message.png");
        ui.activate(1, false);
        assert_eq!(ui.n5_launched.pop(), Some(crate::n5::Op::Message("lab-notes".into(), "fix the icon".into())));
        ui.n5_sent = true; // N5 has it, the launcher is flashing
        ui.activate(1, false);
        assert!(ui.n5_launched.is_empty(), "a second Enter doesn't send it twice");
        ui.n5_sent = false;
        assert_eq!(ui.query, "n5 lab notes fix the icon", "the text stays");
        ui.type_query("n5 lab fix x");
        assert_eq!(ui.row_keys()[..3], ["#N5", "n5:msg:lab-notes", "#Web"], "a unique prefix");
        ui.type_query("n5 lab notes 2+2");
        assert_eq!(ui.row_keys()[..2], ["#N5", "n5:msg:lab-notes"], "the calculator doesn't get in front");

        // N5 closed: the last known state, dimmed, never a live count.
        ui.type_query("n5");
        ui.n5_test_setup(n5_later);
        assert!(ui.n5.view.as_ref().unwrap().closed);
        assert_eq!(ui.row_item(1).subtitle, "N5 is closed");
        let all_dim = ui.rows.iter().filter_map(|r| if let Row::Item(it) = r { Some(it) } else { None }).filter(|it| it.key.starts_with("n5:")).all(|it| matches!(it.action, Action::N5 { dim: true, .. }));
        assert!(all_dim);
        assert_eq!(crate::n5::chip(ui.n5.view.as_ref().unwrap()).0, "N5 closed");
        snap(ui, "n5-5-closed.png");
        ui.type_query("n5 lab notes hello");
        ui.activate(1, false);
        assert_eq!(ui.n5_launched.pop(), Some(crate::n5::Op::Message("lab-notes".into(), "hello".into())), "opening still works when closed");

        // Quiet.
        n5_write(&N5_STATUS.replace("\"needsYou\":3", "\"needsYou\":0"));
        ui.n5_test_setup(n5_now);
        ui.type_query("n5");
        assert_eq!(ui.row_item(1).subtitle, "Nothing needs you");
        snap(ui, "n5-6-quiet.png");

        // A newer N5: one row.
        n5_write(r#"{"schema":2,"projects":[{"id":"a","name":"A"}]}"#);
        ui.n5_test_setup(n5_now);
        ui.type_query("n5");
        assert_eq!(ui.row_keys()[..2], ["#N5", "n5:update"]);
        snap(ui, "n5-7-newer-schema.png");
        // Broken JSON keeps the last good state.
        n5_write(N5_STATUS);
        ui.n5_test_setup(n5_now);
        n5_write("{ not json");
        ui.n5_tick(true);
        ui.type_query("n5");
        assert_eq!(ui.row_keys()[1], "n5:waiting");
    });

    // The module off: nothing, and the file is never read.
    let off = N5_CONFIG.replace("[\"clipboard\"", "[\"n5\", \"clipboard\"");
    run("n5-off", &off, move |ui| {
        n5_write(N5_STATUS);
        ui.test_show();
        ui.n5_test_setup(n5_now);
        for q in ["n5", "n5 lab notes fix x", "rocket", "what needs you"] {
            ui.type_query(q);
            no_n5_rows(ui, &format!("module off, {q:?}"));
        }
        assert!(ui.n5.view.is_none(), "not read while off");
        if let Some(d) = &d2 {
            ui.snapshot(&d.join("n5-8-module-off.png"));
        }
    });
}
