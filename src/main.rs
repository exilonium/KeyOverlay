// keyviz: a minimal-flat keycast overlay for streaming, showing recent
// keyboard combos and mouse clicks/scroll.
//
// Reads raw input events directly from /dev/input/event* via the `evdev`
// crate. This works reliably under both X11 and Wayland (where most
// "global hotkey" libraries like rdev silently fail to receive events,
// since compositors restrict that kind of input grabbing).
// `egui`/`eframe` render the floating overlay.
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

use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clap::Parser;
use eframe::egui;
use evdev::{Device, InputEventKind, Key, RelativeAxisType};

#[derive(Parser, Debug)]
#[command(name = "keyviz", about = "Minimal keycast overlay: keyboard + mouse")]
struct Args {
    /// Comma-separated list of keys to ignore (e.g. "shift,ctrl,capslock")
    #[arg(long, value_delimiter = ',')]
    ignore: Vec<String>,

    /// Keyboard layout remap to apply for display purposes
    #[arg(long, default_value = "qwerty")]
    layout: String,

    /// How many recent combos to keep on screen
    #[arg(long, default_value_t = 5)]
    history: usize,

    /// How long (ms) an entry stays highlighted before fading
    #[arg(long, default_value_t = 1500)]
    fade_ms: u64,
}

// ---------- Domain types ----------

/// A single rendered entry in the keyboard combo log, e.g. "Ctrl + Shift + S".
struct ComboEvent {
    label: String,
    pressed_at: Instant,
}

/// What kind of mouse event just happened, for picking an icon/label.
#[derive(Clone, Copy, PartialEq, Eq)]
enum MouseKind {
    Left,
    Right,
    Middle,
    ScrollUp,
    ScrollDown,
}

struct MouseEvent {
    kind: MouseKind,
    at: Instant,
}

struct SharedState {
    combos: Vec<ComboEvent>,
    mouse: Vec<MouseEvent>,
}

enum RawEvent {
    KeyDown(Key),
    KeyUp(Key),
    MouseButton(MouseKind),
    Scroll(MouseKind),
}

// ---------- Layout remap ----------

fn colemak_dh_map() -> HashMap<&'static str, &'static str> {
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

fn apply_layout(label: &str, layout: &str) -> String {
    if layout == "colemak_dh" {
        let map = colemak_dh_map();
        if let Some(mapped) = map.get(label) {
            return mapped.to_string();
        }
    }
    label.to_string()
}

// ---------- Key labeling ----------

/// True for keys we treat as "modifiers" — they get merged into a combo
/// label instead of being logged as their own entry.
fn is_modifier(key: Key) -> bool {
    matches!(
        key,
        Key::KEY_LEFTSHIFT
            | Key::KEY_RIGHTSHIFT
            | Key::KEY_LEFTCTRL
            | Key::KEY_RIGHTCTRL
            | Key::KEY_LEFTALT
            | Key::KEY_RIGHTALT
            | Key::KEY_LEFTMETA
            | Key::KEY_RIGHTMETA
    )
}

/// Canonical modifier label, collapsing left/right variants.
fn modifier_label(key: Key) -> &'static str {
    match key {
        Key::KEY_LEFTSHIFT | Key::KEY_RIGHTSHIFT => "Shift",
        Key::KEY_LEFTCTRL | Key::KEY_RIGHTCTRL => "Ctrl",
        Key::KEY_LEFTALT | Key::KEY_RIGHTALT => "Alt",
        Key::KEY_LEFTMETA | Key::KEY_RIGHTMETA => "Super",
        _ => "",
    }
}

/// Stable ordering for displaying modifiers in a combo, e.g. always
/// "Ctrl + Shift + S" rather than "Shift + Ctrl + S".
fn modifier_sort_rank(label: &str) -> u8 {
    match label {
        "Ctrl" => 0,
        "Super" => 1,
        "Alt" => 2,
        "Shift" => 3,
        _ => 9,
    }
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

// ---------- Combo builder ----------

/// Tracks which modifiers are currently held, and turns key-down events
/// into either a standalone modifier change or a full combo label once a
/// non-modifier key is pressed while modifiers are held.
struct ComboBuilder {
    held_modifiers: Vec<&'static str>,
    layout: String,
}

impl ComboBuilder {
    fn new(layout: String) -> Self {
        Self {
            held_modifiers: Vec::new(),
            layout,
        }
    }

    /// Returns Some(label) if a key-down should be logged as a combo/keypress.
    fn on_key_down(&mut self, key: Key) -> Option<String> {
        if is_modifier(key) {
            let label = modifier_label(key);
            if !self.held_modifiers.contains(&label) {
                self.held_modifiers.push(label);
            }
            return None; // modifiers alone aren't logged until paired with a key
        }

        let raw_label = key_label(key)?;
        let mapped = apply_layout(&raw_label, &self.layout);

        if self.held_modifiers.is_empty() {
            Some(mapped)
        } else {
            let mut mods: Vec<String> = self.held_modifiers.iter().map(|s| s.to_string()).collect();
            mods.sort_by_key(|m| modifier_sort_rank(m));
            mods.push(mapped);
            Some(mods.join(" + "))
        }
    }

    fn on_key_up(&mut self, key: Key) {
        if is_modifier(key) {
            let label = modifier_label(key);
            self.held_modifiers.retain(|m| *m != label);
        }
    }
}

// ---------- Device discovery ----------

enum DeviceRole {
    Keyboard,
    Mouse,
}

fn classify_device(dev: &Device) -> Option<DeviceRole> {
    let supports_keys = dev
        .supported_keys()
        .map(|keys| keys.contains(Key::KEY_A) || keys.contains(Key::KEY_SPACE))
        .unwrap_or(false);
    if supports_keys {
        return Some(DeviceRole::Keyboard);
    }

    let has_mouse_buttons = dev
        .supported_keys()
        .map(|keys| keys.contains(Key::BTN_LEFT) || keys.contains(Key::BTN_RIGHT))
        .unwrap_or(false);
    let has_rel_axes = dev
        .supported_relative_axes()
        .map(|axes| {
            axes.contains(RelativeAxisType::REL_X) || axes.contains(RelativeAxisType::REL_WHEEL)
        })
        .unwrap_or(false);

    if has_mouse_buttons || has_rel_axes {
        return Some(DeviceRole::Mouse);
    }

    None
}

fn discover_devices() -> (Vec<Device>, Vec<Device>) {
    let mut keyboards = Vec::new();
    let mut mice = Vec::new();

    let paths = match std::fs::read_dir("/dev/input") {
        Ok(entries) => entries,
        Err(e) => {
            eprintln!("keyviz: cannot read /dev/input: {e}");
            eprintln!("keyviz: are you in the 'input' group? (sudo usermod -aG input $USER, then log out/in)");
            return (keyboards, mice);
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

        let dev = match Device::open(&path) {
            Ok(d) => d,
            Err(_) => continue, // usually a permissions error on this node; skip
        };

        match classify_device(&dev) {
            Some(DeviceRole::Keyboard) => keyboards.push(dev),
            Some(DeviceRole::Mouse) => mice.push(dev),
            None => {}
        }
    }

    (keyboards, mice)
}

// ---------- Event plumbing ----------

fn spawn_keyboard_readers(devices: Vec<Device>, tx: Sender<RawEvent>) {
    for mut dev in devices {
        let tx = tx.clone();
        std::thread::spawn(move || loop {
            match dev.fetch_events() {
                Ok(events) => {
                    for ev in events {
                        if let InputEventKind::Key(key) = ev.kind() {
                            match ev.value() {
                                1 => {
                                    let _ = tx.send(RawEvent::KeyDown(key));
                                }
                                0 => {
                                    let _ = tx.send(RawEvent::KeyUp(key));
                                }
                                _ => {} // 2 = autorepeat, ignored
                            }
                        }
                    }
                }
                Err(e) => {
                    eprintln!("keyviz: keyboard device read error, stopping: {e}");
                    break;
                }
            }
        });
    }
}

fn spawn_mouse_readers(devices: Vec<Device>, tx: Sender<RawEvent>) {
    for mut dev in devices {
        let tx = tx.clone();
        std::thread::spawn(move || loop {
            match dev.fetch_events() {
                Ok(events) => {
                    for ev in events {
                        match ev.kind() {
                            InputEventKind::Key(key) if ev.value() == 1 => {
                                let kind = match key {
                                    Key::BTN_LEFT => Some(MouseKind::Left),
                                    Key::BTN_RIGHT => Some(MouseKind::Right),
                                    Key::BTN_MIDDLE => Some(MouseKind::Middle),
                                    _ => None,
                                };
                                if let Some(k) = kind {
                                    let _ = tx.send(RawEvent::MouseButton(k));
                                }
                            }
                            InputEventKind::RelAxis(RelativeAxisType::REL_WHEEL) => {
                                let kind = if ev.value() > 0 {
                                    MouseKind::ScrollUp
                                } else {
                                    MouseKind::ScrollDown
                                };
                                let _ = tx.send(RawEvent::Scroll(kind));
                            }
                            _ => {}
                        }
                    }
                }
                Err(e) => {
                    eprintln!("keyviz: mouse device read error, stopping: {e}");
                    break;
                }
            }
        });
    }
}

/// Consumes the merged raw event stream, building combos for keyboard
/// events and pushing mouse events straight through, into shared state
/// for the UI thread to render.
fn drain_into_state(
    rx: Receiver<RawEvent>,
    state: Arc<Mutex<SharedState>>,
    history: usize,
    ignore_keys: Vec<String>,
    layout: String,
) {
    std::thread::spawn(move || {
        let ignore_lower: HashSet<String> = ignore_keys.iter().map(|s| s.to_lowercase()).collect();
        let mut builder = ComboBuilder::new(layout);

        while let Ok(event) = rx.recv() {
            match event {
                RawEvent::KeyDown(key) => {
                    if let Some(label) = builder.on_key_down(key) {
                        if ignore_lower.contains(&label.to_lowercase()) {
                            continue;
                        }
                        let mut s = state.lock().unwrap();
                        s.combos.push(ComboEvent {
                            label,
                            pressed_at: Instant::now(),
                        });
                        let cap = history + 3;
                        if s.combos.len() > cap {
                            let excess = s.combos.len() - cap;
                            s.combos.drain(0..excess);
                        }
                    }
                }
                RawEvent::KeyUp(key) => {
                    builder.on_key_up(key);
                }
                RawEvent::MouseButton(kind) | RawEvent::Scroll(kind) => {
                    let mut s = state.lock().unwrap();
                    s.mouse.push(MouseEvent {
                        kind,
                        at: Instant::now(),
                    });
                    let cap = 8;
                    if s.mouse.len() > cap {
                        let excess = s.mouse.len() - cap;
                        s.mouse.drain(0..excess);
                    }
                }
            }
        }
    });
}

fn spawn_input_pipeline(args: &Args, state: Arc<Mutex<SharedState>>) {
    let (keyboards, mice) = discover_devices();

    if keyboards.is_empty() && mice.is_empty() {
        eprintln!("keyviz: no readable input devices found under /dev/input.");
        eprintln!("keyviz: check permissions (you likely need to be in the 'input' group).");
        return;
    }
    eprintln!(
        "keyviz: listening on {} keyboard(s), {} mouse/pointer device(s)",
        keyboards.len(),
        mice.len()
    );

    let (tx, rx) = std::sync::mpsc::channel::<RawEvent>();
    spawn_keyboard_readers(keyboards, tx.clone());
    spawn_mouse_readers(mice, tx);
    drain_into_state(
        rx,
        state,
        args.history,
        args.ignore.clone(),
        args.layout.clone(),
    );
}

// ---------- UI ----------

// Minimal-flat palette: solid fills, no gradients/glow, sharp-ish corners.
mod palette {
    use eframe::egui::Color32;
    pub const BG: Color32 = Color32::from_rgb(24, 24, 27); // near-black panel
    pub const KEY_FILL: Color32 = Color32::from_rgb(64, 132, 245); // flat blue
    pub const KEY_FILL_DIM: Color32 = Color32::from_rgb(44, 49, 61);
    pub const MOUSE_FILL: Color32 = Color32::from_rgb(244, 114, 76); // flat orange
    pub const MOUSE_FILL_DIM: Color32 = Color32::from_rgb(50, 45, 42);
    pub const TEXT: Color32 = Color32::from_rgb(245, 245, 247);
    pub const LABEL: Color32 = Color32::from_rgb(140, 140, 148);
}

struct KeyVizApp {
    state: Arc<Mutex<SharedState>>,
    history: usize,
    fade: Duration,
}

fn fade_alpha(age: Duration, fade: Duration, min: u8, max: u8) -> u8 {
    if age >= fade {
        min
    } else {
        let t = 1.0 - (age.as_secs_f32() / fade.as_secs_f32());
        (min as f32 + (max - min) as f32 * t) as u8
    }
}

fn mouse_glyph(kind: MouseKind) -> &'static str {
    match kind {
        MouseKind::Left => "L",
        MouseKind::Right => "R",
        MouseKind::Middle => "M",
        MouseKind::ScrollUp => "▲",
        MouseKind::ScrollDown => "▼",
    }
}

impl eframe::App for KeyVizApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        ctx.request_repaint_after(Duration::from_millis(50));

        let panel_frame = egui::Frame::none()
            .fill(palette::BG)
            .rounding(6.0)
            .inner_margin(egui::Margin::symmetric(16.0, 12.0));

        egui::CentralPanel::default()
            .frame(panel_frame)
            .show(ctx, |ui| {
                let state = self.state.lock().unwrap();
                let now = Instant::now();

                ui.horizontal(|ui| {
                    // ---- Keyboard combo log ----
                    ui.vertical(|ui| {
                        ui.label(
                            egui::RichText::new("KEYBOARD")
                                .size(10.0)
                                .color(palette::LABEL)
                                .strong(),
                        );
                        ui.add_space(6.0);

                        ui.horizontal(|ui| {
                            if state.combos.is_empty() {
                                ui.label(
                                    egui::RichText::new("waiting...")
                                        .size(13.0)
                                        .color(palette::LABEL),
                                );
                            }
                            for c in state.combos.iter().rev().take(self.history).rev() {
                                let age = now.duration_since(c.pressed_at);
                                let fill = if age >= self.fade {
                                    palette::KEY_FILL_DIM
                                } else {
                                    let a = fade_alpha(age, self.fade, 60, 255);
                                    egui::Color32::from_rgba_unmultiplied(
                                        palette::KEY_FILL.r(),
                                        palette::KEY_FILL.g(),
                                        palette::KEY_FILL.b(),
                                        a,
                                    )
                                };

                                egui::Frame::none()
                                    .fill(fill)
                                    .rounding(3.0)
                                    .inner_margin(egui::Margin::symmetric(10.0, 6.0))
                                    .show(ui, |ui| {
                                        ui.label(
                                            egui::RichText::new(&c.label)
                                                .size(15.0)
                                                .strong()
                                                .color(palette::TEXT),
                                        );
                                    });
                                ui.add_space(5.0);
                            }
                        });
                    });

                    ui.add_space(18.0);
                    ui.separator();
                    ui.add_space(18.0);

                    // ---- Mouse panel ----
                    ui.vertical(|ui| {
                        ui.label(
                            egui::RichText::new("MOUSE")
                                .size(10.0)
                                .color(palette::LABEL)
                                .strong(),
                        );
                        ui.add_space(6.0);

                        ui.horizontal(|ui| {
                            if state.mouse.is_empty() {
                                ui.label(
                                    egui::RichText::new("--").size(13.0).color(palette::LABEL),
                                );
                            }
                            for m in state.mouse.iter().rev().take(5).rev() {
                                let age = now.duration_since(m.at);
                                let fill = if age >= self.fade {
                                    palette::MOUSE_FILL_DIM
                                } else {
                                    let a = fade_alpha(age, self.fade, 60, 255);
                                    egui::Color32::from_rgba_unmultiplied(
                                        palette::MOUSE_FILL.r(),
                                        palette::MOUSE_FILL.g(),
                                        palette::MOUSE_FILL.b(),
                                        a,
                                    )
                                };

                                egui::Frame::none()
                                    .fill(fill)
                                    .rounding(3.0)
                                    .inner_margin(egui::Margin::symmetric(10.0, 6.0))
                                    .show(ui, |ui| {
                                        ui.label(
                                            egui::RichText::new(mouse_glyph(m.kind))
                                                .size(15.0)
                                                .strong()
                                                .color(palette::TEXT),
                                        );
                                    });
                                ui.add_space(5.0);
                            }
                        });
                    });
                });
            });
    }
}

fn main() -> eframe::Result<()> {
    let args = Args::parse();

    let state = Arc::new(Mutex::new(SharedState {
        combos: Vec::new(),
        mouse: Vec::new(),
    }));

    spawn_input_pipeline(&args, state.clone());

    let viewport = egui::ViewportBuilder::default()
        .with_decorations(false)
        .with_transparent(true)
        .with_always_on_top()
        .with_inner_size([560.0, 90.0])
        .with_resizable(false)
        .with_position([40.0, 40.0]);

    let native_options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    let fade_ms = args.fade_ms;
    let history = args.history;

    eframe::run_native(
        "keyviz",
        native_options,
        Box::new(move |_cc| {
            Ok(Box::new(KeyVizApp {
                state,
                history,
                fade: Duration::from_millis(fade_ms),
            }))
        }),
    )
}
