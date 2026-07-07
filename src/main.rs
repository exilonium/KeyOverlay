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
// Run `keyviz --help` for the full, always-up-to-date flag list — it's
// generated from the Args struct below by clap, so it can't drift out of
// sync the way a hand-written comment here would.

use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clap::Parser;
use eframe::egui;
use evdev::{Device, InputEventKind, Key, RelativeAxisType};

#[derive(Parser, Debug)]
#[command(
    name = "keyviz",
    about = "Minimal keycast overlay for streaming: keyboard combos + mouse clicks/scroll",
    long_about = "keyviz shows your recent keypresses and mouse clicks/scroll as a small \
floating overlay, great for screen recordings and streams.\n\n\
Reads input directly from /dev/input/event* (Linux), so it works under both \
X11 and Wayland. The running user must be in the 'input' group:\n\
  sudo usermod -aG input $USER   (then log out and back in)",
    after_help = "EXAMPLES:\n  \
keyviz                                   run with defaults\n  \
keyviz --layout colemak_dh                remap displayed keys for Colemak-DH\n  \
keyviz --layout dvorak                    remap displayed keys for Dvorak\n  \
keyviz --ignore shift,ctrl                don't log these keys/modifiers\n  \
keyviz --history 8 --fade-ms 2500         keep more entries, fade slower\n  \
keyviz --transparent-bg                   tiles only, no panel/border/labels\n  \
keyviz --show mouse                       hide the keyboard row entirely\n  \
keyviz --show keyboard                    hide the mouse row entirely"
)]
struct Args {
    /// Comma-separated list of keys to ignore (e.g. "shift,ctrl,capslock")
    #[arg(long, value_delimiter = ',')]
    ignore: Vec<String>,

    /// Keyboard layout remap to apply for display purposes (qwerty, colemak_dh, dvorak)
    #[arg(long, default_value = "qwerty")]
    layout: String,

    /// How many recent combos to keep on screen
    #[arg(long, default_value_t = 5)]
    history: usize,

    /// How long (ms) an entry stays highlighted before fading
    #[arg(long, default_value_t = 1500)]
    fade_ms: u64,

    /// Hide the panel background/border so only the key/mouse tiles are
    /// visible, floating directly over whatever's behind the window
    /// (your game, desktop, etc). Without this flag, a dark panel with an
    /// accent border is drawn so you can see and grab the window to
    /// reposition it.
    #[arg(long, default_value_t = false)]
    transparent_bg: bool,

    /// Which row(s) to display: "both" (default), "keyboard" only, or
    /// "mouse" only. Useful if you only care about one input device, or
    /// want a smaller/narrower overlay.
    #[arg(long, value_enum, default_value_t = ShowMode::Both)]
    show: ShowMode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum ShowMode {
    Both,
    Keyboard,
    Mouse,
}

// ---------- Domain types ----------

/// A single rendered entry in the keyboard combo log, e.g. "Ctrl + Shift + S".
struct ComboEvent {
    label: String,
    keys: Vec<Key>,
    pressed_at: Instant,
    released_at: Option<Instant>,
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
    pressed_at: Instant,
    released_at: Option<Instant>,
}

struct SharedState {
    combos: Vec<ComboEvent>,
    mouse: Vec<MouseEvent>,
}

enum RawEvent {
    KeyDown(Key),
    KeyUp(Key),
    MouseButtonDown(MouseKind),
    MouseButtonUp(MouseKind),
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

fn dvorak_map() -> HashMap<&'static str, &'static str> {
    HashMap::from([
        ("Q", "'"),
        ("W", ","),
        ("E", "."),
        ("R", "P"),
        ("T", "Y"),
        ("Y", "F"),
        ("U", "G"),
        ("I", "C"),
        ("O", "R"),
        ("P", "L"),
        ("[", "/"),
        ("]", "="),
        ("A", "A"),
        ("S", "O"),
        ("D", "E"),
        ("F", "U"),
        ("G", "I"),
        ("H", "D"),
        ("J", "H"),
        ("K", "T"),
        ("L", "N"),
        (";", "S"),
        ("'", "-"),
        ("Z", ";"),
        ("X", "Q"),
        ("C", "J"),
        ("V", "K"),
        ("B", "X"),
        ("N", "B"),
        ("M", "M"),
        (",", "W"),
        (".", "V"),
        ("/", "Z"),
        ("-", "["),
        ("=", "]"),
    ])
}

fn apply_layout(label: &str, layout: &str) -> String {
    match layout {
        "colemak_dh" => {
            let map = colemak_dh_map();
            if let Some(mapped) = map.get(label) {
                return mapped.to_string();
            }
        }
        "dvorak" => {
            let map = dvorak_map();
            if let Some(mapped) = map.get(label) {
                return mapped.to_string();
            }
        }
        _ => {}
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
        Key::KEY_GRAVE => "`",
        Key::KEY_INSERT => "Ins",
        Key::KEY_PAUSE => "Pause",
        Key::KEY_PRINT => "Print",
        Key::KEY_NUMLOCK => "NumLock",
        Key::KEY_SCROLLLOCK => "ScrollLock",
        Key::KEY_KP0 => "KP0",
        Key::KEY_KP1 => "KP1",
        Key::KEY_KP2 => "KP2",
        Key::KEY_KP3 => "KP3",
        Key::KEY_KP4 => "KP4",
        Key::KEY_KP5 => "KP5",
        Key::KEY_KP6 => "KP6",
        Key::KEY_KP7 => "KP7",
        Key::KEY_KP8 => "KP8",
        Key::KEY_KP9 => "KP9",
        Key::KEY_KPASTERISK => "KP*",
        Key::KEY_KPMINUS => "KP-",
        Key::KEY_KPPLUS => "KP+",
        Key::KEY_KPDOT => "KP.",
        Key::KEY_KPENTER => "KPEnter",
        Key::KEY_KPSLASH => "KP/",
        Key::KEY_KPEQUAL => "KP=",
        _ => return None,
    };
    Some(s.to_string())
}

// ---------- Combo builder ----------

/// What a key-down should do to the on-screen combo log.
enum ComboAction {
    /// Push a brand new entry, e.g. a standalone modifier tap or a plain key.
    Push(String),
    /// Replace the most recently pushed entry with a new label, e.g. turning
    /// a standalone "Super" tile into "Super + S" once S is pressed while
    /// Super is still held.
    Upgrade(String),
}

/// Tracks which modifiers are currently held, and turns key-down events
/// into either a standalone modifier tap or a full combo once a
/// non-modifier key is pressed while modifiers are held.
struct ComboBuilder {
    held_modifiers: Vec<&'static str>,
    /// True if the most recently logged entry was a bare modifier tap that
    /// hasn't yet been combined with another key — lets the next key-down
    /// upgrade it in place instead of adding a second tile.
    last_was_bare_modifier: bool,
    layout: String,
}

impl ComboBuilder {
    fn new(layout: String) -> Self {
        Self {
            held_modifiers: Vec::new(),
            last_was_bare_modifier: false,
            layout,
        }
    }

    fn sorted_mod_labels(&self) -> Vec<String> {
        let mut mods: Vec<String> = self.held_modifiers.iter().map(|s| s.to_string()).collect();
        mods.sort_by_key(|m| modifier_sort_rank(m));
        mods
    }

    /// Returns the action to take for a key-down, if any.
    fn on_key_down(&mut self, key: Key) -> Option<ComboAction> {
        if is_modifier(key) {
            let label = modifier_label(key);
            let already_held = self.held_modifiers.contains(&label);
            if !already_held {
                self.held_modifiers.push(label);
            }

            if already_held {
                // Autorepeat-ish re-trigger; nothing new to show.
                return None;
            }

            let combo_label = self.sorted_mod_labels().join(" + ");
            if self.last_was_bare_modifier {
                // e.g. Ctrl was held bare, now Shift joins it: upgrade
                // "Ctrl" into "Ctrl + Shift" rather than adding a new tile.
                Some(ComboAction::Upgrade(combo_label))
            } else {
                self.last_was_bare_modifier = true;
                Some(ComboAction::Push(combo_label))
            }
        } else {
            let raw_label = key_label(key)?;
            let mapped = apply_layout(&raw_label, &self.layout);

            let action = if self.held_modifiers.is_empty() {
                ComboAction::Push(mapped)
            } else {
                let mut mods = self.sorted_mod_labels();
                mods.push(mapped);
                let full = mods.join(" + ");
                if self.last_was_bare_modifier {
                    ComboAction::Upgrade(full)
                } else {
                    ComboAction::Push(full)
                }
            };
            // A real key was pressed, so any modifier currently shown is
            // now "locked in" — further keys add new tiles, not upgrades,
            // until all modifiers are released.
            self.last_was_bare_modifier = false;
            Some(action)
        }
    }

    fn on_key_up(&mut self, key: Key) {
        if is_modifier(key) {
            let label = modifier_label(key);
            self.held_modifiers.retain(|m| *m != label);
            if self.held_modifiers.is_empty() {
                self.last_was_bare_modifier = false;
            }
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
                            InputEventKind::Key(key) => {
                                let kind = match key {
                                    Key::BTN_LEFT => Some(MouseKind::Left),
                                    Key::BTN_RIGHT => Some(MouseKind::Right),
                                    Key::BTN_MIDDLE => Some(MouseKind::Middle),
                                    _ => None,
                                };
                                if let Some(k) = kind {
                                    if ev.value() == 1 {
                                        let _ = tx.send(RawEvent::MouseButtonDown(k));
                                    } else if ev.value() == 0 {
                                        let _ = tx.send(RawEvent::MouseButtonUp(k));
                                    }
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

fn get_combo_keys(label: &str, held_keys: &HashSet<Key>, layout: &str) -> Vec<Key> {
    let parts: HashSet<&str> = label.split(" + ").collect();
    let mut keys = Vec::new();
    for &key in held_keys {
        if is_modifier(key) {
            let mod_lbl = modifier_label(key);
            if parts.contains(mod_lbl) {
                keys.push(key);
            }
        } else if let Some(lbl) = key_label(key) {
            let mapped = apply_layout(&lbl, layout);
            if parts.contains(mapped.as_str()) {
                keys.push(key);
            }
        }
    }
    keys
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
        let mut last_was_pushed_modifier = false;
        let mut held_keys = HashSet::new();

        while let Ok(event) = rx.recv() {
            match event {
                RawEvent::KeyDown(key) => {
                    held_keys.insert(key);
                    if let Some(action) = builder.on_key_down(key) {
                        let mut s = state.lock().unwrap();
                        let resolved_action = match action {
                            ComboAction::Upgrade(label) if !last_was_pushed_modifier => {
                                ComboAction::Push(label)
                            }
                            other => other,
                        };

                        match resolved_action {
                            ComboAction::Push(label) => {
                                if ignore_lower.contains(&label.to_lowercase()) {
                                    last_was_pushed_modifier = false;
                                    continue;
                                }
                                last_was_pushed_modifier = is_modifier_only_label(&label);
                                let combo_keys = get_combo_keys(&label, &held_keys, &builder.layout);
                                s.combos.push(ComboEvent {
                                    label,
                                    keys: combo_keys,
                                    pressed_at: Instant::now(),
                                    released_at: None,
                                });
                                let cap = history + 3;
                                if s.combos.len() > cap {
                                    let excess = s.combos.len() - cap;
                                    s.combos.drain(0..excess);
                                }
                            }
                            ComboAction::Upgrade(label) => {
                                if ignore_lower.contains(&label.to_lowercase()) {
                                    last_was_pushed_modifier = false;
                                    s.combos.pop();
                                    continue;
                                }
                                last_was_pushed_modifier = is_modifier_only_label(&label);
                                let combo_keys = get_combo_keys(&label, &held_keys, &builder.layout);
                                if let Some(last) = s.combos.last_mut() {
                                    last.label = label;
                                    last.keys = combo_keys;
                                    last.pressed_at = Instant::now();
                                    last.released_at = None;
                                } else {
                                    s.combos.push(ComboEvent {
                                        label,
                                        keys: combo_keys,
                                        pressed_at: Instant::now(),
                                        released_at: None,
                                    });
                                }
                            }
                        }
                    }
                }
                RawEvent::KeyUp(key) => {
                    held_keys.remove(&key);
                    builder.on_key_up(key);

                    let mut s = state.lock().unwrap();
                    for combo in &mut s.combos {
                        if combo.released_at.is_none() {
                            let still_held = combo.keys.iter().all(|k| held_keys.contains(k));
                            if !still_held {
                                combo.released_at = Some(Instant::now());
                            }
                        }
                    }
                }
                RawEvent::MouseButtonDown(kind) => {
                    let mut s = state.lock().unwrap();
                    s.mouse.push(MouseEvent {
                        kind,
                        pressed_at: Instant::now(),
                        released_at: None,
                    });
                    let cap = 8;
                    if s.mouse.len() > cap {
                        let excess = s.mouse.len() - cap;
                        s.mouse.drain(0..excess);
                    }
                }
                RawEvent::MouseButtonUp(kind) => {
                    let mut s = state.lock().unwrap();
                    if let Some(m) = s.mouse.iter_mut().rev().find(|m| m.kind == kind && m.released_at.is_none()) {
                        m.released_at = Some(Instant::now());
                    }
                }
                RawEvent::Scroll(kind) => {
                    let mut s = state.lock().unwrap();
                    s.mouse.push(MouseEvent {
                        kind,
                        pressed_at: Instant::now(),
                        released_at: Some(Instant::now()),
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
    let (mut keyboards, mut mice) = discover_devices();

    if args.show == ShowMode::Mouse {
        keyboards.clear();
    }
    if args.show == ShowMode::Keyboard {
        mice.clear();
    }

    if keyboards.is_empty() && mice.is_empty() {
        eprintln!(
            "keyviz: no readable input devices found under /dev/input (or all hidden by --show)."
        );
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

mod palette {
    use eframe::egui::Color32;
    pub const BG: Color32 = Color32::from_rgb(18, 18, 21); // near-black panel
    pub const BORDER: Color32 = Color32::from_rgb(64, 132, 245); // accent edge
    pub const KEY_FILL: Color32 = Color32::from_rgb(64, 132, 245); // flat blue: letters/numbers
    pub const MOD_FILL: Color32 = Color32::from_rgb(173, 90, 245); // flat violet: modifiers
    pub const MOUSE_FILL: Color32 = Color32::from_rgb(255, 122, 61); // flat orange: clicks
    pub const SCROLL_FILL: Color32 = Color32::from_rgb(64, 222, 168); // flat teal: scroll
    pub const TEXT: Color32 = Color32::from_rgb(248, 248, 250);
    pub const LABEL: Color32 = Color32::from_rgb(120, 122, 134);
}

struct KeyVizApp {
    state: Arc<Mutex<SharedState>>,
    history: usize,
    fade: Duration,
    transparent_bg: bool,
    show: ShowMode,
}

fn fade_alpha(age: Duration, fade: Duration, min: u8, max: u8) -> u8 {
    if fade.is_zero() || age >= fade {
        min
    } else {
        let t = 1.0 - (age.as_secs_f32() / fade.as_secs_f32());
        (min as f32 + (max - min) as f32 * t) as u8
    }
}

fn is_modifier_only_label(label: &str) -> bool {
    label
        .split(" + ")
        .all(|tok| matches!(tok, "Ctrl" | "Shift" | "Alt" | "Super"))
}

fn entrance_scale(age: Duration) -> f32 {
    const POP_MS: f32 = 120.0;
    let t = (age.as_secs_f32() * 1000.0 / POP_MS).min(1.0);
    let eased = 1.0 - (1.0 - t).powi(3);
    0.85 + 0.15 * eased
}

fn mouse_glyph(kind: MouseKind) -> &'static str {
    match kind {
        MouseKind::Left => "L",
        MouseKind::Right => "R",
        MouseKind::Middle => "M",
        MouseKind::ScrollUp => "WU",
        MouseKind::ScrollDown => "WD",
    }
}

fn draw_tile(
    ui: &mut egui::Ui,
    label: &str,
    base_color: egui::Color32,
    pop_age: Duration,
    fade_age: Duration,
    fade: Duration,
) {
    let a = fade_alpha(fade_age, fade, 0, 255);
    let fill = egui::Color32::from_rgba_unmultiplied(base_color.r(), base_color.g(), base_color.b(), a);
    let text_color = egui::Color32::from_rgba_unmultiplied(palette::TEXT.r(), palette::TEXT.g(), palette::TEXT.b(), a);

    let pop = entrance_scale(pop_age);
    let font_size = 15.0 * pop;
    let pad_x = 11.0 * pop;
    let pad_y = 7.0 * pop;

    egui::Frame::none()
        .fill(fill)
        .rounding(3.0)
        .inner_margin(egui::Margin::symmetric(pad_x, pad_y))
        .show(ui, |ui| {
            ui.label(
                egui::RichText::new(label)
                    .size(font_size)
                    .strong()
                    .color(text_color),
            );
        });
    ui.add_space(5.0);
}

impl eframe::App for KeyVizApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        ctx.request_repaint();

        let panel_frame = if self.transparent_bg {
            egui::Frame::none().inner_margin(egui::Margin::symmetric(18.0, 14.0))
        } else {
            egui::Frame::none()
                .fill(palette::BG)
                .stroke(egui::Stroke::new(1.5, palette::BORDER))
                .rounding(4.0)
                .inner_margin(egui::Margin::symmetric(18.0, 14.0))
        };

        egui::CentralPanel::default()
            .frame(panel_frame)
            .show(ctx, |ui| {
                let now = Instant::now();
                let fade = self.fade;

                let mut state = self.state.lock().unwrap();
                state.combos.retain(|c| {
                    match c.released_at {
                        None => true,
                        Some(t) => now.duration_since(t) < fade,
                    }
                });
                state.mouse.retain(|m| {
                    match m.released_at {
                        None => true,
                        Some(t) => now.duration_since(t) < fade,
                    }
                });

                ui.vertical(|ui| {
                    let show_keyboard = self.show != ShowMode::Mouse;
                    let show_mouse = self.show != ShowMode::Keyboard;

                    // ---- Keyboard combo row ----
                    if show_keyboard {
                        if !self.transparent_bg {
                            ui.label(
                                egui::RichText::new("KEYBOARD")
                                    .size(10.0)
                                    .color(palette::LABEL)
                                    .strong()
                                    .monospace(),
                            );
                            ui.add_space(7.0);
                        }

                        ui.horizontal(|ui| {
                            if state.combos.is_empty() && !self.transparent_bg {
                                ui.label(
                                    egui::RichText::new("ready")
                                        .size(13.0)
                                        .color(palette::LABEL)
                                        .italics(),
                                );
                            }
                            for c in state.combos.iter().rev().take(self.history).rev() {
                                let pop_age = now.duration_since(c.pressed_at);
                                let fade_age = match c.released_at {
                                    None => Duration::ZERO,
                                    Some(t) => now.duration_since(t),
                                };
                                let base = if is_modifier_only_label(&c.label) {
                                    palette::MOD_FILL
                                } else {
                                    palette::KEY_FILL
                                };
                                draw_tile(
                                    ui,
                                    &c.label,
                                    base,
                                    pop_age,
                                    fade_age,
                                    fade,
                                );
                            }
                        });
                    }

                    // Fixed gap + separator between the two rows — only
                    // drawn when both rows are actually visible.
                    if show_keyboard && show_mouse {
                        ui.add_space(14.0);
                        if !self.transparent_bg {
                            ui.separator();
                            ui.add_space(10.0);
                        }
                    }

                    // ---- Mouse row ----
                    if show_mouse {
                        if !self.transparent_bg {
                            ui.label(
                                egui::RichText::new("MOUSE")
                                    .size(10.0)
                                    .color(palette::LABEL)
                                    .strong()
                                    .monospace(),
                            );
                            ui.add_space(7.0);
                        }

                        ui.horizontal(|ui| {
                            if state.mouse.is_empty() && !self.transparent_bg {
                                ui.label(
                                    egui::RichText::new("ready")
                                        .size(13.0)
                                        .color(palette::LABEL)
                                        .italics(),
                                );
                            }
                            for m in state.mouse.iter().rev().take(5).rev() {
                                let pop_age = now.duration_since(m.pressed_at);
                                let fade_age = match m.released_at {
                                    None => Duration::ZERO,
                                    Some(t) => now.duration_since(t),
                                };
                                let is_scroll =
                                    matches!(m.kind, MouseKind::ScrollUp | MouseKind::ScrollDown);
                                let base = if is_scroll {
                                    palette::SCROLL_FILL
                                } else {
                                    palette::MOUSE_FILL
                                };
                                draw_tile(
                                    ui,
                                    mouse_glyph(m.kind),
                                    base,
                                    pop_age,
                                    fade_age,
                                    fade,
                                );
                            }
                        });
                    }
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
        .with_inner_size([480.0, 170.0])
        .with_min_inner_size([300.0, 140.0])
        .with_resizable(true)
        .with_position([40.0, 40.0]);

    let native_options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    let fade_ms = args.fade_ms;
    let history = args.history;
    let transparent_bg = args.transparent_bg;
    let show = args.show;

    eframe::run_native(
        "keyviz",
        native_options,
        Box::new(move |_cc| {
            Ok(Box::new(KeyVizApp {
                state,
                history,
                fade: Duration::from_millis(fade_ms),
                transparent_bg,
                show,
            }))
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_apply_layout() {
        // QWERTY to Colemak-DH
        assert_eq!(apply_layout("E", "colemak_dh"), "F");
        assert_eq!(apply_layout("R", "colemak_dh"), "P");
        assert_eq!(apply_layout("A", "colemak_dh"), "A");

        // QWERTY to Dvorak
        assert_eq!(apply_layout("Q", "dvorak"), "'");
        assert_eq!(apply_layout("W", "dvorak"), ",");
        assert_eq!(apply_layout("S", "dvorak"), "O");
        assert_eq!(apply_layout("-", "dvorak"), "[");
    }

    #[test]
    fn test_combo_builder_basic() {
        let mut builder = ComboBuilder::new("qwerty".to_string());
        
        // Single normal key press
        let act = builder.on_key_down(Key::KEY_A);
        assert!(matches!(act, Some(ComboAction::Push(ref s)) if s == "A"));
        
        // Modifier press
        let act = builder.on_key_down(Key::KEY_LEFTCTRL);
        assert!(matches!(act, Some(ComboAction::Push(ref s)) if s == "Ctrl"));

        // Another key down while Ctrl is held
        let act = builder.on_key_down(Key::KEY_B);
        assert!(matches!(act, Some(ComboAction::Upgrade(ref s)) if s == "Ctrl + B"));

        // Release keys
        builder.on_key_up(Key::KEY_LEFTCTRL);
        builder.on_key_up(Key::KEY_B);
    }

    #[test]
    fn test_is_modifier_only_label() {
        assert!(is_modifier_only_label("Ctrl"));
        assert!(is_modifier_only_label("Ctrl + Shift"));
        assert!(is_modifier_only_label("Ctrl + Shift + Alt + Super"));
        assert!(!is_modifier_only_label("Ctrl + A"));
        assert!(!is_modifier_only_label("A"));
    }

    #[test]
    fn test_ignored_modifier_logic() {
        let (tx, rx) = std::sync::mpsc::channel();
        let state = Arc::new(Mutex::new(SharedState {
            combos: Vec::new(),
            mouse: Vec::new(),
        }));

        // Spawn the drain loop (this function spawns its own thread)
        drain_into_state(
            rx,
            state.clone(),
            5,
            vec!["ctrl".to_string()],
            "qwerty".to_string(),
        );

        // 1. Press Key::KEY_B (should be pushed normally)
        tx.send(RawEvent::KeyDown(Key::KEY_B)).unwrap();
        std::thread::sleep(Duration::from_millis(10));
        {
            let s = state.lock().unwrap();
            assert_eq!(s.combos.len(), 1);
            assert_eq!(s.combos[0].label, "B");
        }

        // 2. Press LeftCtrl (ignored modifier). It shouldn't overwrite "B".
        tx.send(RawEvent::KeyDown(Key::KEY_LEFTCTRL)).unwrap();
        std::thread::sleep(Duration::from_millis(10));
        {
            let s = state.lock().unwrap();
            // It should still just be "B"
            assert_eq!(s.combos.len(), 1);
            assert_eq!(s.combos[0].label, "B");
        }

        // 3. Press Key::KEY_A while holding LeftCtrl.
        // It should resolve as Push("Ctrl + A") instead of Upgrade.
        tx.send(RawEvent::KeyDown(Key::KEY_A)).unwrap();
        std::thread::sleep(Duration::from_millis(10));
        {
            let s = state.lock().unwrap();
            assert_eq!(s.combos.len(), 2);
            assert_eq!(s.combos[0].label, "B");
            assert_eq!(s.combos[1].label, "Ctrl + A");
        }
    }

    #[test]
    fn test_held_key_does_not_expire() {
        let (tx, rx) = std::sync::mpsc::channel();
        let state = Arc::new(Mutex::new(SharedState {
            combos: Vec::new(),
            mouse: Vec::new(),
        }));

        drain_into_state(
            rx,
            state.clone(),
            5,
            vec![],
            "qwerty".to_string(),
        );

        // 1. Press Key::KEY_B (held down)
        tx.send(RawEvent::KeyDown(Key::KEY_B)).unwrap();
        std::thread::sleep(Duration::from_millis(10));
        {
            let s = state.lock().unwrap();
            assert_eq!(s.combos.len(), 1);
            assert_eq!(s.combos[0].label, "B");
            assert!(s.combos[0].released_at.is_none());
        }

        // 2. Wait longer than fade time
        let now = Instant::now();
        let fade = Duration::from_millis(5);
        std::thread::sleep(Duration::from_millis(10));
        {
            let mut s = state.lock().unwrap();
            s.combos.retain(|c| {
                match c.released_at {
                    None => true,
                    Some(t) => now.duration_since(t) < fade,
                }
            });
            assert_eq!(s.combos.len(), 1); // Still here because it is held!
        }

        // 3. Release Key::KEY_B
        tx.send(RawEvent::KeyUp(Key::KEY_B)).unwrap();
        std::thread::sleep(Duration::from_millis(10));
        {
            let s = state.lock().unwrap();
            assert_eq!(s.combos.len(), 1);
            assert!(s.combos[0].released_at.is_some());
        }

        // 4. Wait again, it should now expire because it's released
        std::thread::sleep(Duration::from_millis(10));
        let now = Instant::now();
        {
            let mut s = state.lock().unwrap();
            s.combos.retain(|c| {
                match c.released_at {
                    None => true,
                    Some(t) => now.duration_since(t) < fade,
                }
            });
            assert_eq!(s.combos.len(), 0); // Expired!
        }
    }

    #[test]
    fn test_remapped_held_key_expires() {
        let (tx, rx) = std::sync::mpsc::channel();
        let state = Arc::new(Mutex::new(SharedState {
            combos: Vec::new(),
            mouse: Vec::new(),
        }));

        // Dvorak layout: QWERTY 'S' maps to Dvorak 'O'
        drain_into_state(
            rx,
            state.clone(),
            5,
            vec![],
            "dvorak".to_string(),
        );

        // 1. Press Key::KEY_S
        tx.send(RawEvent::KeyDown(Key::KEY_S)).unwrap();
        std::thread::sleep(Duration::from_millis(10));
        {
            let s = state.lock().unwrap();
            assert_eq!(s.combos.len(), 1);
            // Label is remapped to 'O'
            assert_eq!(s.combos[0].label, "O");
            // Associated key is the physical KEY_S
            assert_eq!(s.combos[0].keys, vec![Key::KEY_S]);
            assert!(s.combos[0].released_at.is_none());
        }

        // 2. Release Key::KEY_S
        tx.send(RawEvent::KeyUp(Key::KEY_S)).unwrap();
        std::thread::sleep(Duration::from_millis(10));
        {
            let s = state.lock().unwrap();
            assert_eq!(s.combos.len(), 1);
            // It should successfully recognize that KEY_S was released and set released_at
            assert!(s.combos[0].released_at.is_some());
        }
    }
}
