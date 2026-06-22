// keyviz: a small always-on-top overlay that shows recent keypresses.
//
// Replaces the original keyd-monitor bash script. Instead of piping
// `keyd monitor`, this reads raw key events directly from
// /dev/input/event* via the `evdev` crate. This works reliably under
// both X11 and Wayland (where most "global hotkey" libraries like rdev
// silently fail to receive events, since compositors restrict that
// kind of input grabbing). `egui`/`eframe` render the floating overlay.
//
// Requires the running user to be in the `input` group:
//   sudo usermod -aG input $USER   (then log out and back in)
//
// Usage:
//   keyviz [--ignore key1,key2,...] [--layout colemak_dh] [--history N]
//
// Examples:
//   keyviz --layout colemak_dh
//   keyviz --ignore shift,ctrl --history 6

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clap::Parser;
use eframe::egui;
use evdev::{Device, InputEventKind, Key};

#[derive(Parser, Debug)]
#[command(name = "keyviz", about = "Floating overlay showing recent keypresses")]
struct Args {
    /// Comma-separated list of keys to ignore (e.g. "shift,ctrl,capslock")
    #[arg(long, value_delimiter = ',')]
    ignore: Vec<String>,

    /// Keyboard layout remap to apply for display purposes
    #[arg(long, default_value = "qwerty")]
    layout: String,

    /// How many recent keys to keep on screen
    #[arg(long, default_value_t = 5)]
    history: usize,

    /// How long (ms) a key stays highlighted before fading
    #[arg(long, default_value_t = 1500)]
    fade_ms: u64,
}

/// One entry in the on-screen key history.
struct KeyEvent {
    label: String,
    pressed_at: Instant,
}

/// Shared state mutated by the evdev reader threads, read by the egui UI thread.
struct SharedState {
    keys: Vec<KeyEvent>,
}

fn colemak_dh_map() -> HashMap<&'static str, &'static str> {
    // QWERTY label -> Colemak-DH label, mirroring the bash associative array.
    HashMap::from([
        ("Q", "Q"),
        ("W", "W"),
        ("E", "F"),
        ("R", "P"),
        ("T", "B"),
        ("Y", "J"),
        ("U", "L"),
        ("I", "U"),
        ("O", "Y"),
        ("P", ";"),
        ("A", "A"),
        ("S", "R"),
        ("D", "S"),
        ("F", "T"),
        ("G", "G"),
        ("H", "M"),
        ("J", "N"),
        ("K", "E"),
        ("L", "I"),
        (";", "O"),
        ("Z", "X"),
        ("X", "C"),
        ("C", "D"),
        ("V", "V"),
        ("B", "Z"),
        ("N", "K"),
        ("M", "H"),
        (",", ","),
        (".", "."),
        ("/", "/"),
    ])
}

/// Convert an evdev::Key into a short display label, e.g. "A", "Space", "Enter".
fn key_label(key: Key) -> Option<String> {
    let s = match key {
        Key::KEY_A => "A",
        Key::KEY_B => "B",
        Key::KEY_C => "C",
        Key::KEY_D => "D",
        Key::KEY_E => "E",
        Key::KEY_F => "F",
        Key::KEY_G => "G",
        Key::KEY_H => "H",
        Key::KEY_I => "I",
        Key::KEY_J => "J",
        Key::KEY_K => "K",
        Key::KEY_L => "L",
        Key::KEY_M => "M",
        Key::KEY_N => "N",
        Key::KEY_O => "O",
        Key::KEY_P => "P",
        Key::KEY_Q => "Q",
        Key::KEY_R => "R",
        Key::KEY_S => "S",
        Key::KEY_T => "T",
        Key::KEY_U => "U",
        Key::KEY_V => "V",
        Key::KEY_W => "W",
        Key::KEY_X => "X",
        Key::KEY_Y => "Y",
        Key::KEY_Z => "Z",
        Key::KEY_0 => "0",
        Key::KEY_1 => "1",
        Key::KEY_2 => "2",
        Key::KEY_3 => "3",
        Key::KEY_4 => "4",
        Key::KEY_5 => "5",
        Key::KEY_6 => "6",
        Key::KEY_7 => "7",
        Key::KEY_8 => "8",
        Key::KEY_9 => "9",
        Key::KEY_SPACE => "Space",
        Key::KEY_ENTER => "Enter",
        Key::KEY_ESC => "Esc",
        Key::KEY_BACKSPACE => "Backspace",
        Key::KEY_TAB => "Tab",
        Key::KEY_LEFTSHIFT | Key::KEY_RIGHTSHIFT => "Shift",
        Key::KEY_LEFTCTRL | Key::KEY_RIGHTCTRL => "Ctrl",
        Key::KEY_LEFTALT | Key::KEY_RIGHTALT => "Alt",
        Key::KEY_LEFTMETA | Key::KEY_RIGHTMETA => "Super",
        Key::KEY_CAPSLOCK => "CapsLock",
        Key::KEY_UP => "Up",
        Key::KEY_DOWN => "Down",
        Key::KEY_LEFT => "Left",
        Key::KEY_RIGHT => "Right",
        Key::KEY_COMMA => ",",
        Key::KEY_DOT => ".",
        Key::KEY_SLASH => "/",
        Key::KEY_SEMICOLON => ";",
        Key::KEY_APOSTROPHE => "'",
        Key::KEY_LEFTBRACE => "[",
        Key::KEY_RIGHTBRACE => "]",
        Key::KEY_MINUS => "-",
        Key::KEY_EQUAL => "=",
        Key::KEY_BACKSLASH => "\\",
        Key::KEY_DELETE => "Del",
        Key::KEY_HOME => "Home",
        Key::KEY_END => "End",
        Key::KEY_PAGEUP => "PgUp",
        Key::KEY_PAGEDOWN => "PgDn",
        Key::KEY_F1 => "F1",
        Key::KEY_F2 => "F2",
        Key::KEY_F3 => "F3",
        Key::KEY_F4 => "F4",
        Key::KEY_F5 => "F5",
        Key::KEY_F6 => "F6",
        Key::KEY_F7 => "F7",
        Key::KEY_F8 => "F8",
        Key::KEY_F9 => "F9",
        Key::KEY_F10 => "F10",
        Key::KEY_F11 => "F11",
        Key::KEY_F12 => "F12",
        _ => return None,
    };
    Some(s.to_string())
}

fn apply_layout(label: &str, layout: &str) -> String {
    if layout == "colemak_dh" {
        let map = colemak_dh_map();
        if let Some(mapped) = map.get(label) {
            return mapped.to_string();
        }
    }
    label.to_string()
}

struct KeyVizApp {
    state: Arc<Mutex<SharedState>>,
    history: usize,
    fade: Duration,
}

impl eframe::App for KeyVizApp {
    // Transparent clear color so the overlay only shows the rendered widgets,
    // not a window background.
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Keep redrawing so fade-out animations and incoming key events show up
        // immediately rather than waiting for the next OS repaint trigger.
        ctx.request_repaint_after(Duration::from_millis(50));

        let panel_frame = egui::Frame::none()
            .fill(egui::Color32::from_black_alpha(160))
            .rounding(12.0)
            .inner_margin(egui::Margin::same(14.0));

        egui::CentralPanel::default()
            .frame(panel_frame)
            .show(ctx, |ui| {
                ui.vertical_centered(|ui| {
                    ui.label(
                        egui::RichText::new("Recent keys")
                            .size(13.0)
                            .color(egui::Color32::from_gray(170)),
                    );
                    ui.add_space(8.0);

                    let state = self.state.lock().unwrap();
                    let now = Instant::now();

                    ui.horizontal(|ui| {
                        for k in state.keys.iter().rev().take(self.history).rev() {
                            let age = now.duration_since(k.pressed_at);
                            let alpha = if age >= self.fade {
                                40
                            } else {
                                let t = 1.0 - (age.as_secs_f32() / self.fade.as_secs_f32());
                                (40.0 + 215.0 * t) as u8
                            };

                            let bg = egui::Color32::from_rgba_unmultiplied(60, 130, 246, alpha);
                            let frame = egui::Frame::none()
                                .fill(bg)
                                .rounding(8.0)
                                .inner_margin(egui::Margin::symmetric(12.0, 8.0));

                            frame.show(ui, |ui| {
                                ui.label(
                                    egui::RichText::new(&k.label)
                                        .size(20.0)
                                        .strong()
                                        .color(egui::Color32::WHITE),
                                );
                            });
                            ui.add_space(6.0);
                        }

                        if state.keys.is_empty() {
                            ui.label(
                                egui::RichText::new("Press any key...")
                                    .size(14.0)
                                    .color(egui::Color32::from_gray(150)),
                            );
                        }
                    });
                });
            });
    }
}

/// Find all /dev/input/event* devices that look like keyboards (i.e. they
/// support EV_KEY events and have at least a few letter keys), and open them.
///
/// Requires the running user to be in the `input` group, or root.
fn discover_keyboards() -> Vec<Device> {
    let mut devices = Vec::new();

    let paths = match std::fs::read_dir("/dev/input") {
        Ok(entries) => entries,
        Err(e) => {
            eprintln!("keyviz: cannot read /dev/input: {e}");
            eprintln!("keyviz: are you in the 'input' group? (sudo usermod -aG input $USER, then log out/in)");
            return devices;
        }
    };

    for entry in paths.flatten() {
        let path = entry.path();
        let is_event_node = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.starts_with("event"))
            .unwrap_or(false);
        if !is_event_node {
            continue;
        }

        match Device::open(&path) {
            Ok(dev) => {
                let supports_keys = dev
                    .supported_keys()
                    .map(|keys| keys.contains(Key::KEY_A) || keys.contains(Key::KEY_SPACE))
                    .unwrap_or(false);
                if supports_keys {
                    devices.push(dev);
                }
            }
            Err(_) => {
                // Usually a permissions error on a specific device node; skip it.
                continue;
            }
        }
    }

    devices
}

fn spawn_listener(tx: Sender<String>, ignore_keys: Vec<String>, layout: String) {
    let devices = discover_keyboards();

    if devices.is_empty() {
        eprintln!("keyviz: no readable keyboard devices found under /dev/input.");
        eprintln!("keyviz: check permissions (you likely need to be in the 'input' group).");
        return;
    }

    eprintln!("keyviz: listening on {} keyboard device(s)", devices.len());

    let ignore_lower: Vec<String> = ignore_keys.iter().map(|s| s.to_lowercase()).collect();

    for mut dev in devices {
        let tx = tx.clone();
        let ignore_lower = ignore_lower.clone();
        let layout = layout.clone();

        std::thread::spawn(move || loop {
            match dev.fetch_events() {
                Ok(events) => {
                    for ev in events {
                        if let InputEventKind::Key(key) = ev.kind() {
                            // value: 1 = key down, 2 = autorepeat, 0 = key up.
                            // Only react to the initial press.
                            if ev.value() == 1 {
                                if let Some(raw_label) = key_label(key) {
                                    let label = apply_layout(&raw_label, &layout);
                                    if ignore_lower.contains(&label.to_lowercase()) {
                                        continue;
                                    }
                                    let _ = tx.send(label);
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    eprintln!("keyviz: device read error, stopping this device thread: {e}");
                    break;
                }
            }
        });
    }
}

fn drain_into_state(rx: Receiver<String>, state: Arc<Mutex<SharedState>>, history: usize) {
    std::thread::spawn(move || {
        while let Ok(label) = rx.recv() {
            let mut s = state.lock().unwrap();
            s.keys.push(KeyEvent {
                label,
                pressed_at: Instant::now(),
            });
            // Keep a bit more than `history` so the fade-out tail can still render
            // briefly after scrolling off the visible window.
            let cap = history + 3;
            if s.keys.len() > cap {
                let excess = s.keys.len() - cap;
                s.keys.drain(0..excess);
            }
        }
    });
}

fn main() -> eframe::Result<()> {
    let args = Args::parse();

    let state = Arc::new(Mutex::new(SharedState { keys: Vec::new() }));
    let (tx, rx) = std::sync::mpsc::channel::<String>();

    spawn_listener(tx, args.ignore.clone(), args.layout.clone());
    drain_into_state(rx, state.clone(), args.history);

    let viewport = egui::ViewportBuilder::default()
        .with_decorations(false)
        .with_transparent(true)
        .with_always_on_top()
        .with_inner_size([420.0, 90.0])
        .with_resizable(false)
        .with_position([40.0, 40.0]);

    let native_options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "keyviz",
        native_options,
        Box::new(move |_cc| {
            Ok(Box::new(KeyVizApp {
                state,
                history: args.history,
                fade: Duration::from_millis(args.fade_ms),
            }))
        }),
    )
}
