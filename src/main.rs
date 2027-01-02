//! Voice typing for X11: one press starts listening, the next stops. Runs only while dictating.
//!
//! mindu setup [xx]  download languages and add the shortcut
//! mindu doctor      check that everything it needs is there
//! mindu             start, or stop and type what is left
//! mindu cancel     stop without typing the rest
//! mindu lang [xx]  show or set the language (en, ml, ...); "next": the next one in `languages`
//! mindu words      list your own words; add W / remove W: change the list
//! mindu status     the indicator, for i3blocks and other bars
//! mindu type S     type S into the focused window (for testing)
//! mindu file F [live]  print the text of raw f32le 16 kHz mono audio (for testing)

mod models;
mod setup;

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU8, AtomicU32, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use tinyasr::{Files, Models, Transcription, Word};
use x11rb::connection::Connection as _;
use x11rb::protocol::Event;
use x11rb::protocol::xinput::{self, ConnectionExt as _, XIEventMask};
use x11rb::protocol::xkb::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{AtomEnum, ChangeWindowAttributesAux, ClientMessageEvent, ConnectionExt as _, EventMask, KEY_PRESS_EVENT, KEY_RELEASE_EVENT, KeyButMask, ModMask, PropMode};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

type Res<T> = Result<T, Box<dyn std::error::Error>>;

const VAD: &[u8] = include_bytes!("../assets/silero_vad.onnx");
/// People press the key on their last syllable.
const TAIL: Duration = Duration::from_millis(250);
/// The longest stretch recognized at once: bounds the time an update takes.
const PIECE: f32 = 7.0;
/// Silence after which the last word counts as fully heard (s).
const PAUSE: f32 = 0.48;
/// A forgotten microphone turns itself off after this long without words.
const IDLE: Duration = Duration::from_secs(60);
/// The i3blocks block's `signal=`.
const BAR_SIGNAL: &str = "-RTMIN+3";

/// How long an app may take to read a typed key.
const SETTLE: Duration = Duration::from_millis(250);
/// As many as tinyasr takes.
const MAX_WORDS: usize = 64;

const HELP: &str = "\
Offline voice typing. Put `mindu` on a keyboard shortcut: press it, speak, and press it again.

mindu                start, or stop and type what is left
mindu cancel         stop without typing the rest
mindu setup [ml en]  download languages
mindu lang [ml]      show or set the language; `lang next` goes to the next one
mindu words          list your own words; `add WORD` and `remove WORD` change them
mindu status         the indicator, for i3blocks and other bars
mindu doctor         check that everything it needs is there";

const LISTEN: u8 = 0;
const STOP: u8 = 1;
const CANCEL: u8 = 2;
static STATE: AtomicU8 = AtomicU8::new(LISTEN);

extern "C" fn on_signal(sig: libc::c_int) {
    // only async-signal-safe work here
    STATE.fetch_max(if sig == libc::SIGUSR1 { STOP } else { CANCEL }, Ordering::Relaxed);
}

fn home(rest: &str) -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(rest)
}

fn data() -> PathBuf {
    std::env::var_os("MINDU_DATA").map_or_else(|| home(".local/share/mindu"), PathBuf::from)
}

fn lock_path() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR").map_or_else(std::env::temp_dir, PathBuf::from).join("mindu.lock")
}

/// Opens the lock file; true if this process now holds it. It frees itself when the holder dies.
fn lock() -> Res<(File, bool)> {
    let f = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(lock_path())?;
    // SAFETY: a valid descriptor, owned by `f`
    let held = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
    Ok((f, held))
}

/// Writes "<pid> <state>" for the other invocations, and shows it.
fn publish(mut f: &File, state: &str) -> Res<()> {
    use std::io::Seek;
    f.rewind()?;
    f.set_len(0)?;
    write!(f, "{} {state}", std::process::id())?;
    let (state, lang) = state.split_once(' ').unwrap_or((state, ""));
    show(&format!("{} {}", if state == "listening" { "● Listening:" } else { "○ Finishing:" }, models::name(lang)), "0");
    Ok(())
}

/// Whether a bar shows the state. Otherwise notifications do.
fn has_bar() -> bool {
    match fs::read_to_string(data().join("indicator")).unwrap_or_default().trim() {
        "bar" | "none" => true,
        "notify" => false,
        _ => fs::read_to_string(home(".config/i3blocks/config")).is_ok_and(|s| s.contains("mindu status")),
    }
}

/// The notification that is up. 0: none.
static NOTE: AtomicU32 = AtomicU32::new(0);

/// Shows the state for `ms` (0: until the next one) where the user looks for it.
fn show(text: &str, ms: &str) {
    if has_bar() {
        return refresh_bar();
    }
    let old = NOTE.load(Ordering::Relaxed).to_string();
    let args = ["-a", "mindu", "-h", "string:x-dunst-stack-tag:mindu", "-h", "int:transient:1", "Mindu", text];
    let id = Command::new("notify-send").args(["-p", "-r", &old, "-t", ms]).args(args).stderr(Stdio::null()).output();
    match id {
        Ok(o) if o.status.success() => NOTE.store(String::from_utf8_lossy(&o.stdout).trim().parse().unwrap_or(0), Ordering::Relaxed),
        // before libnotify 0.8 it can't replace a notification, so none may stay up
        Ok(_) => drop(Command::new("notify-send").args(["-t", "1500"]).args(args).status()),
        Err(_) => {}
    }
}

fn refresh_bar() {
    let _ = Command::new("pkill").args([BAR_SIGNAL, "-x", "i3blocks"]).status();
}

/// The running dictation: its pid and state.
fn running() -> Res<Option<(i32, String)>> {
    let (mut f, free) = lock()?;
    if free {
        // whatever is in it was left by a killed dictation
        f.set_len(0)?;
        return Ok(None);
    }
    let mut s = String::new();
    f.read_to_string(&mut s)?;
    let mut it = s.split_whitespace();
    let pid = it.next().and_then(|p| p.parse().ok()).filter(|p| *p > 1);
    Ok(pid.map(|p| (p, it.collect::<Vec<_>>().join(" "))))
}

fn lang() -> String {
    fs::read_to_string(data().join("lang")).map(|s| s.trim().to_string()).ok().filter(|s| !s.is_empty()).unwrap_or("en".into())
}

/// The items without repeats, in order.
fn once_each<T: PartialEq>(items: impl Iterator<Item = T>) -> Vec<T> {
    let mut v = Vec::new();
    items.for_each(|i| if !v.contains(&i) { v.push(i) });
    v
}

/// The languages the shortcut goes through.
fn languages() -> Vec<String> {
    let s = fs::read_to_string(data().join("languages")).unwrap_or_default();
    let l = once_each(s.split_whitespace().map(String::from));
    if l.is_empty() { vec![lang()] } else { l }
}

/// The user's own words and names, one per line, which recognition leans toward.
fn my_words() -> Vec<String> {
    let s = fs::read_to_string(data().join("words.txt")).unwrap_or_default();
    s.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).map(String::from).collect()
}

fn save_words(words: &[String]) -> Res<()> {
    fs::create_dir_all(data())?; // there is none before the setup
    let tmp = data().join("words.part");
    fs::write(&tmp, words.iter().map(|w| format!("{w}\n")).collect::<String>())?;
    Ok(fs::rename(tmp, data().join("words.txt"))?)
}

fn transcription<'m>(models: &'m Models, lang: &str) -> Res<Transcription<'m>> {
    let mut t = Transcription::new(models, lang, beam())?;
    let words = my_words();
    t.set_context_phrases(&words.iter().map(String::as_str).collect::<Vec<_>>(), 0.0);
    Ok(t)
}

/// A short note that replaces the one before it.
fn note(text: &str) {
    let _ = Command::new("notify-send").args(["-a", "mindu", "-t", "1500", "-h", "string:x-dunst-stack-tag:mindu", "Mindu", text]).status();
}

/// The model file that has the language, e.g. "ta-te-kn-ml.tzf" for "ml".
fn model_for(lang: &str) -> Res<PathBuf> {
    let m = models::find(lang).ok_or_else(|| format!("There is no language \"{lang}\". See them all with: mindu setup"))?;
    let p = m.path();
    if p.exists() { Ok(p) } else { Err(format!("{} is not downloaded yet. Run: mindu setup {lang}", models::name(lang)).into()) }
}

fn load(lang: &str) -> Res<Models> {
    let asr = fs::read(model_for(lang)?)?;
    let mut m = Models::load(Files { asr: &asr, vad: VAD })?;
    m.set_threads(std::env::var("MINDU_THREADS").ok().and_then(|s| s.parse().ok()).unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get().min(4))));
    Ok(m)
}

fn beam() -> usize {
    std::env::var("MINDU_BEAM").ok().and_then(|s| s.parse().ok()).unwrap_or(tinyasr::DEFAULT_BEAM)
}

fn piece() -> f32 {
    std::env::var("MINDU_PIECE").ok().and_then(|s| s.parse().ok()).unwrap_or(PIECE)
}

/// The Malayalam model likes to end with a quote that nothing opened, and the engine may add a full stop: "?'" or "?'."
fn drop_stray_quote(s: &mut String) {
    let end = s.strip_suffix('.').unwrap_or(s);
    if let Some(q) = end.chars().last().filter(|c| matches!(c, '\'' | '"'))
        && end[..end.len() - 1].ends_with(['.', '?', '!'])
        && end.matches(q).count() % 2 == 1
    {
        s.truncate(end.len() - 1);
    }
}

/// Never holds a newline: Enter would send a half-finished message.
fn text(words: &[Word]) -> String {
    let mut s = String::new();
    for w in words {
        if !w.join && !s.is_empty() {
            s.push(' ');
        }
        s.extend(w.text.chars().map(|c| if c.is_control() { ' ' } else { c }));
    }
    drop_stray_quote(&mut s);
    s
}

/// The words `want` has beyond those of `typed`, to go on after them.
fn new_words(typed: &str, want: &str) -> String {
    let mut s = String::new();
    for w in want.split_whitespace().skip(typed.split_whitespace().count()) {
        s.push(' ');
        s.push_str(w);
    }
    if !s.is_empty() && want.ends_with(' ') {
        s.push(' ');
    }
    s
}

/// How to turn `typed` into `want` when only what follows `own` can be erased: from where to erase, and what to type.
fn change(typed: &str, own: usize, want: &str) -> (usize, String) {
    let same: usize = typed.chars().zip(want.chars()).take_while(|(a, b)| a == b).map(|(a, _)| a.len_utf8()).sum();
    if same == typed.len() || same >= own && own < typed.len() {
        (same, want[same..].into())
    } else {
        // out of reach: only the words that are new
        (typed.len(), new_words(typed, want))
    }
}

/// Types into the focused window, and corrects what it typed of the sentence being spoken.
struct Writer {
    x: RustConnection,
    root: u32,
    backspace: u8,
    /// What is typed of the current piece, and into which window.
    typed: String,
    window: u32,
    /// Where in `typed` the part begins that is right before the cursor for sure, so that Backspace may take it back.
    /// What came before is in another window, or the user has clicked or typed since.
    own: usize,
    /// Keys the layout leaves unused, and the letter each one types now, last used when.
    spare: Vec<(u8, Option<(char, Instant)>)>,
    /// Whether an input method (IBus, Fcitx) is in use. It inserts letters the layout lacks itself, but hands spaces and
    /// Backspace back to the app, which puts them behind the keys it has yet to read: later letters would overtake them.
    im: bool,
    /// Whether the last key was one of those.
    plain: bool,
    ping: Ping,
    user: User,
}

/// Notices clicks and typing that are not this program's.
struct User {
    /// Devices whose keys come from programs.
    fake: Vec<u16>,
    /// The first keysym of each keycode, from `min` on.
    syms: Vec<u32>,
    min: u8,
    /// Modifiers held: with those, keys are shortcuts, such as the one that ends dictation.
    held: Vec<u32>,
    acted: bool,
}

impl User {
    fn new(x: &RustConnection, root: u32, syms: Vec<u32>, min: u8) -> User {
        let mut u = User { fake: Vec::new(), syms, min, held: Vec::new(), acted: false };
        // an X server without XInput 2 only loses this check
        let _ = u.listen(x, root);
        u
    }

    fn listen(&mut self, x: &RustConnection, root: u32) -> Res<()> {
        x.xinput_xi_query_version(2, 2)?.reply()?;
        let all = x.xinput_xi_query_device(xinput::Device::ALL)?.reply()?.infos;
        self.fake = all.iter().filter(|d| d.name.starts_with(b"Virtual core XTEST")).map(|d| d.deviceid).collect();
        let mask = XIEventMask::RAW_KEY_PRESS | XIEventMask::RAW_KEY_RELEASE | XIEventMask::RAW_BUTTON_PRESS;
        x.xinput_xi_select_events(root, &[xinput::EventMask { deviceid: xinput::Device::ALL_MASTER.into(), mask: vec![mask] }])?.check()?;
        Ok(())
    }

    fn see(&mut self, e: &Event) {
        match e {
            // not the wheel
            Event::XinputRawButtonPress(b) if !self.fake.contains(&b.sourceid) => self.acted |= b.detail <= 3,
            Event::XinputRawKeyPress(k) if !self.fake.contains(&k.sourceid) => match self.sym(k.detail) {
                // Shift and Caps Lock go with typing
                0xffe1 | 0xffe2 | 0xffe5 | 0xffe6 => {}
                0xffe3..=0xffee | 0xfe03 => self.held.push(k.detail),
                // characters, Backspace, Tab, Enter, Delete, arrows, Home, End, Page Up and Down, the keypad
                0x20..=0xff | 0x0100_0000.. | 0xff08..=0xff0d | 0xffff | 0xff50..=0xff58 | 0xff8d..=0xffb9 => self.acted |= self.held.is_empty(),
                _ => {}
            },
            Event::XinputRawKeyRelease(k) => self.held.retain(|h| *h != k.detail),
            _ => {}
        }
    }

    fn sym(&self, key: u32) -> u32 {
        (key as usize).checked_sub(self.min.into()).and_then(|i| self.syms.get(i)).copied().unwrap_or(0)
    }
}

/// Asks an app whether it has read all its keys, as window managers do to find frozen ones.
struct Ping {
    protocols: u32,
    ping: u32,
    count: u32,
    /// The window that last failed to answer. It is not asked again: each time would take the whole wait.
    deaf: u32,
}

impl Ping {
    fn new(x: &RustConnection, root: u32) -> Res<Ping> {
        let atom = |name: &str| -> Res<u32> { Ok(x.intern_atom(false, name.as_bytes())?.reply()?.atom) };
        // the answers go to the root window
        x.change_window_attributes(root, &ChangeWindowAttributesAux::new().event_mask(EventMask::SUBSTRUCTURE_NOTIFY))?;
        Ok(Ping { protocols: atom("WM_PROTOCOLS")?, ping: atom("_NET_WM_PING")?, count: 0, deaf: 0 })
    }

    /// The window that answers for `window`: itself or one around it.
    fn target(&self, x: &RustConnection, mut window: u32, root: u32) -> Option<u32> {
        while window > 1 && window != root {
            let p = x.get_property(false, window, self.protocols, AtomEnum::ATOM, 0, 32).ok()?.reply().ok()?;
            if p.value32().is_some_and(|mut v| v.any(|a| a == self.ping)) {
                return Some(window);
            }
            window = x.query_tree(window).ok()?.reply().ok()?.parent;
        }
        None
    }

    /// Waits for the answer. False: there is none.
    fn wait(&mut self, x: &RustConnection, window: u32, root: u32, user: &mut User) -> Res<bool> {
        if window == self.deaf {
            return Ok(false);
        }
        self.count += 1;
        x.send_event(false, window, EventMask::NO_EVENT, ClientMessageEvent::new(32, window, self.protocols, [self.ping, self.count, window, 0, 0]))?;
        x.flush()?;
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(1) {
            while let Some(e) = x.poll_for_event()? {
                user.see(&e);
                if let Event::ClientMessage(m) = e
                    && m.window == root
                    && m.data.as_data32()[..2] == [self.ping, self.count]
                {
                    return Ok(true);
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        self.deaf = window;
        Ok(false)
    }
}

impl Writer {
    fn new() -> Res<Writer> {
        let (x, screen) = x11rb::connect(None)?;
        let root = x.setup().roots[screen].root;
        let min = x.setup().min_keycode;
        let map = x.get_keyboard_mapping(min, x.setup().max_keycode - min + 1)?.reply()?;
        const BACKSPACE: u32 = 0xff08;
        let i = map.keysyms.chunks(map.keysyms_per_keycode as usize).position(|k| k[0] == BACKSPACE).ok_or("The keyboard has no Backspace.")?;
        // a run that was killed left its letters on these
        let mark = x.intern_atom(false, b"_MINDU_KEYS")?.reply()?.atom;
        let left = x.get_property(false, root, mark, AtomEnum::CARDINAL, 0, 64)?.reply()?.value;
        let ours = |c: u8, k: &[u32]| left.contains(&c) && k[0] == k[1] && matches!(k[0], 0x20..=0xff | 0x0100_0000..);
        let keys = || map.keysyms.chunks(map.keysyms_per_keycode as usize).zip(min..=u8::MAX);
        let spare: Vec<_> = keys().filter(|(k, c)| k.iter().all(|s| *s == 0) || ours(*c, k)).map(|(_, c)| (c, None)).collect();
        x.change_property8(PropMode::REPLACE, root, mark, AtomEnum::CARDINAL, &spare.iter().map(|(c, _)| *c).collect::<Vec<u8>>())?;
        let user = User::new(&x, root, keys().map(|(k, _)| k[0]).collect(), min);
        x.xkb_use_extension(1, 0)?.reply()?;
        let im = ["GTK_IM_MODULE", "QT_IM_MODULE", "XMODIFIERS"].iter().any(|v| std::env::var(v).is_ok_and(|v| v.contains("ibus") || v.contains("fcitx")));
        Ok(Writer { root, backspace: min + i as u8, typed: String::new(), window: 0, own: 0, user, spare, im, plain: false, ping: Ping::new(&x, root)?, x })
    }

    /// Makes the current piece read `want`. Backspaces only over its own text, in the window it typed it into.
    fn set(&mut self, want: &str) -> Res<()> {
        if self.typed.starts_with(want) {
            return Ok(());
        }
        if !self.no_modifiers()? {
            return Ok(());
        }
        // Caps Lock would change the letters
        let caps = u16::from(self.x.query_pointer(self.root)?.reply()?.mask) & u16::from(KeyButMask::LOCK) != 0;
        if caps {
            self.caps_lock(false)?;
        }
        let done = self.replace(want);
        if caps {
            self.caps_lock(true)?;
        }
        done
    }

    fn caps_lock(&self, on: bool) -> Res<()> {
        let to = if on { ModMask::LOCK } else { ModMask::default() };
        self.x.xkb_latch_lock_state(xkb::ID::USE_CORE_KBD.into(), ModMask::LOCK, to, false, xkb::Group::M1, ModMask::default(), false, 0)?;
        self.x.sync()?;
        Ok(())
    }

    /// Finds out whether `typed` is still right before the cursor. Returns the window with the focus.
    fn look(&mut self) -> Res<u32> {
        while let Some(e) = self.x.poll_for_event()? {
            self.user.see(&e);
        }
        let window = self.x.get_input_focus()?.reply()?.focus;
        if std::mem::take(&mut self.user.acted) || window != self.window {
            self.own = self.typed.len();
        }
        Ok(window)
    }

    fn replace(&mut self, want: &str) -> Res<()> {
        self.window = self.look()?;
        let (from, add) = change(&self.typed, self.own, want);
        self.erase(self.typed[from..].chars().count())?;
        self.put(&add)?;
        if from < self.typed.len() || want.starts_with(&self.typed) {
            self.own = self.own.min(want.len());
        } else {
            // of what was typed before, some stays wrong: only the new words can still change
            self.own = if want.ends_with(&add) { want.len() - add.len() } else { want.len() };
        }
        self.typed = want.into();
        Ok(())
    }

    /// The piece is final.
    fn commit(&mut self, text: &str) -> Res<()> {
        if text.trim().is_empty() {
            return Ok(());
        }
        let text = format!("{text} ");
        // it can end before the last words typed: those begin the next piece
        if let Some(rest) = self.typed.strip_prefix(&text) {
            self.typed = rest.into();
            self.own = self.own.saturating_sub(text.len());
            return Ok(());
        }
        self.set(&text)?;
        self.typed.clear();
        self.own = 0;
        Ok(())
    }

    /// The end: words typed early that the final text doesn't have go away.
    fn finish(&mut self) -> Res<()> {
        if !self.typed.is_empty() && self.no_modifiers()? {
            self.look()?;
            self.erase(self.typed[self.own..].chars().count())?;
        }
        self.typed.clear();
        self.own = 0;
        Ok(())
    }

    fn erase(&mut self, n: usize) -> Res<()> {
        if n == 0 {
            return Ok(());
        }
        self.plain = true;
        for _ in 0..n {
            self.x.xtest_fake_input(KEY_PRESS_EVENT, self.backspace, 0, self.root, 0, 0, 0)?;
            self.x.xtest_fake_input(KEY_RELEASE_EVENT, self.backspace, 0, self.root, 0, 0, 0)?;
            self.x.sync()?;
            std::thread::sleep(Duration::from_millis(3));
        }
        Ok(())
    }

    /// Waits until the app has inserted the last space, or done the last Backspace.
    fn catch_up(&mut self) -> Res<()> {
        if !self.im {
            return Ok(());
        }
        let focus = self.x.get_input_focus()?.reply()?.focus;
        let app = self.ping.target(&self.x, focus, self.root);
        // it has read the key and asked the input method; gets the answer; has acted on it
        for pause in [25, 0] {
            if !app.is_some_and(|w| self.ping.wait(&self.x, w, self.root, &mut self.user).unwrap_or(false)) {
                std::thread::sleep(Duration::from_millis(60));
            }
            std::thread::sleep(Duration::from_millis(pause));
        }
        Ok(())
    }

    /// Waits until no modifier is down: with Ctrl held, letters would be shortcuts. False: cancelled.
    fn no_modifiers(&self) -> Res<bool> {
        let mods = KeyButMask::SHIFT | KeyButMask::CONTROL | KeyButMask::MOD1 | KeyButMask::MOD4;
        while u16::from(self.x.query_pointer(self.root)?.reply()?.mask) & u16::from(mods) != 0 {
            if STATE.load(Ordering::Relaxed) == CANCEL {
                return Ok(false);
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        Ok(true)
    }

    fn put(&mut self, s: &str) -> Res<()> {
        if s.is_empty() {
            return Ok(());
        }
        if !s.is_ascii() {
            return self.put_unicode(s);
        }
        self.plain = true;
        let ok = Command::new("xdotool").args(["type", "--delay", "3", "--file", "-"]).stdin(Stdio::piped()).spawn().and_then(|mut c| {
            c.stdin.take().unwrap().write_all(s.as_bytes())?;
            c.wait()
        })?;
        if ok.success() { Ok(()) } else { Err("xdotool could not type".into()) }
    }

    /// Types letters the keyboard layout lacks, through its unused keys. xdotool remaps one key for every letter, and
    /// apps that read the new mapping late get the wrong ones; here letters keep their keys while those last, and a
    /// run of new ones is mapped before the first is typed.
    fn put_unicode(&mut self, s: &str) -> Res<()> {
        if self.spare.is_empty() {
            return Err("The keyboard layout has no unused keys to type this language with.".into());
        }
        let mut rest = s.chars().peekable();
        while rest.peek().is_some() {
            let mut run: Vec<usize> = Vec::new();
            let mut new: Vec<(usize, char)> = Vec::new();
            let mut free_at = Instant::now();
            while let Some(&c) = rest.peek() {
                let has = self.spare.iter().position(|(_, m)| m.is_some_and(|(k, _)| k == c));
                // else the key unused for longest, unless this run needs it
                let i = match has.or_else(|| (0..self.spare.len()).filter(|i| !run.contains(i)).min_by_key(|i| self.spare[*i].1.map(|(_, t)| t))) {
                    Some(i) => i,
                    None => break,
                };
                if has.is_none() {
                    if let Some((_, t)) = self.spare[i].1 {
                        free_at = free_at.max(t + SETTLE);
                    }
                    self.spare[i].1 = Some((c, Instant::now()));
                    new.push((i, c));
                }
                run.push(i);
                rest.next();
            }
            if !new.is_empty() {
                // the app may still be reading what these keys typed before
                std::thread::sleep(free_at.saturating_duration_since(Instant::now()));
                for (i, c) in new {
                    // Latin-1 letters are their own keysyms, all others are offset
                    let c = c as u32;
                    self.map(self.spare[i].0, if c < 0x100 { c } else { 0x0100_0000 | c })?;
                }
                self.x.sync()?;
                std::thread::sleep(Duration::from_millis(150));
            }
            for i in run {
                let plain = self.spare[i].1.is_some_and(|(c, _)| c.is_ascii());
                if self.plain && !plain {
                    self.catch_up()?;
                }
                self.plain = plain;
                self.x.xtest_fake_input(KEY_PRESS_EVENT, self.spare[i].0, 0, self.root, 0, 0, 0)?;
                self.x.xtest_fake_input(KEY_RELEASE_EVENT, self.spare[i].0, 0, self.root, 0, 0, 0)?;
                self.x.sync()?;
                if let Some((_, t)) = &mut self.spare[i].1 {
                    *t = Instant::now();
                }
                std::thread::sleep(Duration::from_millis(4));
            }
        }
        Ok(())
    }

    fn map(&self, key: u8, sym: u32) -> Res<()> {
        self.x.change_keyboard_mapping(1, key, 2, &[sym, sym])?;
        Ok(())
    }
}

impl Drop for Writer {
    /// Gives the keys back, once the app has read what they typed.
    fn drop(&mut self) {
        let Some(last) = self.spare.iter().filter_map(|(_, m)| m.map(|(_, t)| t)).max() else { return };
        std::thread::sleep((last + SETTLE).saturating_duration_since(Instant::now()));
        for (key, m) in &self.spare {
            if m.is_some() {
                let _ = self.map(*key, 0);
            }
        }
        if let Ok(Ok(a)) = self.x.intern_atom(false, b"_MINDU_KEYS").map(|c| c.reply()) {
            let _ = self.x.delete_property(self.root, a.atom);
        }
        let _ = self.x.sync();
    }
}

/// The microphone, stopped even on an error.
struct Mic(Child);

impl Drop for Mic {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Words of the sentence being spoken, let through once they are unlikely to change.
struct Live {
    before: Vec<String>,
    /// Samples received, and when the next update is due.
    now: usize,
    due: usize,
    /// When the last update was, if it was in a pause.
    paused: Option<usize>,
}

impl Live {
    fn new() -> Live {
        Live { before: Vec::new(), now: 0, due: 0, paused: None }
    }

    /// The piece's text so far, if there is an update.
    fn update(&mut self, t: &mut Transcription) -> Option<String> {
        if self.now < self.due && !t.at_pause() {
            return None;
        }
        let silent = t.quiet()?;
        // nothing new since the last update; or a pause has just begun, and may end the sentence, which decodes it anyway
        if !t.at_pause() && (self.paused.is_some_and(|at| silent * 16000.0 >= (self.now - at) as f32) || (0.1..PAUSE).contains(&silent)) {
            return None;
        }
        let start = Instant::now();
        let (words, quiet) = t.partial()?;
        self.paused = (quiet >= PAUSE).then_some(self.now);
        // a slow update leaves half its time for everything else
        let gap = (start.elapsed().as_secs_f32() * 0.5).max(0.25);
        self.due = self.now + (gap * 16000.0) as usize;
        let mut sure = words.iter().zip(&self.before).take_while(|(a, b)| a == b).count();
        if quiet >= PAUSE {
            // every word is over, though not yet what follows them
            sure = words.len();
        } else {
            // the last one may be half a word
            sure = sure.min(words.len().saturating_sub(1));
        }
        let mut s = words[..sure].join(" ");
        if sure == words.len() {
            s.truncate(s.trim_end_matches(['.', ',', '?', '!', '…', '\'', '"']).len());
        }
        self.before = words;
        // where Backspace is known to take back one character at a time: Latin and Indic scripts. Others wait for the
        // final text
        let known = |c: char| matches!(c, ' '..='\u{24f}' | '\u{900}'..='\u{d7f}' | '\u{2000}'..='\u{206f}') && !c.is_control();
        (!s.is_empty() && s.chars().all(known)).then_some(s)
    }

    fn next_piece(&mut self) {
        self.before.clear();
        self.due = 0;
        self.paused = None;
    }
}

fn dictate(lock: &File) -> Res<()> {
    let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
    for s in [libc::SIGUSR1, libc::SIGTERM, libc::SIGINT] {
        // SAFETY: the handler only touches an atomic
        unsafe { libc::signal(s, handler) };
    }

    setup::needs_x11()?;
    let lang = lang();
    model_for(&lang)?;
    // the microphone opens before the model loads, so the first words are not lost
    let mut mic = Mic(Command::new("parec").args(["--format=float32le", "--rate=16000", "--channels=1", "--latency-msec=40", "--client-name=mindu"]).stdout(Stdio::piped()).spawn().map_err(|e| format!("parec: {e}"))?);
    let mut out = mic.0.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel::<Vec<f32>>();
    std::thread::spawn(move || {
        let (mut buf, mut have) = ([0u8; 8192], 0);
        while let Ok(n) = out.read(&mut buf[have..]) {
            if n == 0 {
                break;
            }
            have += n;
            let whole = have / 4 * 4;
            let pcm = buf[..whole].chunks_exact(4).map(|b| f32::from_le_bytes(b.try_into().unwrap())).collect();
            buf.copy_within(whole..have, 0);
            have -= whole;
            if tx.send(pcm).is_err() {
                break;
            }
        }
    });
    publish(lock, &format!("listening {lang}"))?;

    let models = load(&lang)?;
    let mut t = transcription(&models, &lang)?;
    t.set_live(piece());
    let (mut live, mut out) = (Live::new(), Writer::new()?);
    let (mut deadline, mut last, mut heard) = (None, Instant::now(), false);
    loop {
        let mut state = STATE.load(Ordering::Relaxed);
        if state == LISTEN && last.elapsed() > IDLE {
            STATE.fetch_max(STOP, Ordering::Relaxed);
            state = STOP;
        }
        if state == CANCEL {
            return Ok(());
        }
        if state == STOP && deadline.is_none() {
            deadline = Some(Instant::now() + TAIL);
        }
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(mut pcm) => {
                pcm.extend(rx.try_iter().flatten());
                heard |= pcm.iter().any(|x| *x != 0.0);
                live.now += pcm.len();
                t.push(&pcm);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Err("The microphone stopped.".into()),
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            break;
        }
        while let Some(words) = t.next() {
            if STATE.load(Ordering::Relaxed) == CANCEL {
                return Ok(());
            }
            out.commit(&text(&words))?;
            live.next_piece();
            last = Instant::now();
        }
        if deadline.is_none() && let Some(s) = live.update(&mut t) && STATE.load(Ordering::Relaxed) != CANCEL {
            out.set(&s)?;
            last = Instant::now();
        }
    }
    drop(mic);
    publish(lock, &format!("finishing {lang}"))?;
    rx.iter().for_each(|pcm| t.push(&pcm));
    t.finish();
    for words in t {
        if STATE.load(Ordering::Relaxed) == CANCEL {
            return Ok(());
        }
        out.commit(&text(&words))?;
    }
    out.finish()?;
    if heard { Ok(()) } else { Err("The microphone gave only silence. Is it muted?".into()) }
}

fn run() -> Res<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] | ["toggle"] => {
            // the indicator holds the lock for an instant too: try again then
            for _ in 0..20 {
                let (f, held) = lock()?;
                if held {
                    let done = dictate(&f);
                    f.set_len(0)?;
                    drop(f);
                    if has_bar() {
                        refresh_bar();
                    } else if done.is_ok() {
                        show("Done", "800");
                    }
                    return done;
                }
                if let Some((pid, _)) = running()? {
                    // SAFETY: the pid holds our lock
                    unsafe { libc::kill(pid, libc::SIGUSR1) };
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        ["cancel"] => {
            if let Some((pid, _)) = running()? {
                // SAFETY: as above
                unsafe { libc::kill(pid, libc::SIGTERM) };
            }
        }
        ["status"] => match running()? {
            Some((_, s)) => {
                let (state, lang) = s.split_once(' ').unwrap_or((&s, ""));
                let dot = if state == "finishing" { '○' } else { '●' };
                println!("<span foreground=\"#ff3b30\">{dot}</span> {}", lang.to_uppercase());
            }
            None => println!(),
        },
        ["lang"] => println!("{}", lang()),
        ["lang", "next"] => {
            let all = languages();
            let i = all.iter().position(|l| *l == lang()).map_or(0, |i| (i + 1) % all.len());
            model_for(&all[i])?;
            fs::write(data().join("lang"), &all[i])?;
            let when = if running()?.is_some() { " from the next dictation" } else { "" };
            note(&format!("Language: {}{when}", models::name(&all[i])));
        }
        ["setup", ref langs @ ..] => setup::setup(langs)?,
        ["doctor"] => setup::doctor()?,
        ["words"] => my_words().iter().for_each(|w| println!("{w}")),
        ["add", ref new @ ..] if !new.is_empty() => {
            let (mut all, w) = (my_words(), new.join(" "));
            if w.starts_with('#') || w.chars().any(char::is_control) {
                return Err("That can't be a word.".into());
            }
            if !all.contains(&w) {
                if all.len() >= MAX_WORDS {
                    return Err(format!("The list is full ({MAX_WORDS} words). Remove one first.").into());
                }
                all.push(w);
                save_words(&all)?;
            }
        }
        ["remove", ref old @ ..] if !old.is_empty() => {
            let (mut all, w) = (my_words(), old.join(" "));
            let n = all.len();
            all.retain(|x| *x != w);
            if all.len() == n {
                return Err(format!("\"{w}\" is not in the list.").into());
            }
            save_words(&all)?;
        }
        ["lang", l] => {
            let l = models::code(l).unwrap_or(l);
            model_for(l)?;
            fs::write(data().join("lang"), l)?;
        }
        ["type", s] => Writer::new()?.set(s)?,
        ["file", path, "live"] => {
            // as dictated, at the speed of speech
            let pcm: Vec<f32> = fs::read(path)?.chunks_exact(4).map(|b| f32::from_le_bytes(b.try_into().unwrap())).collect();
            let models = load(&lang())?;
            let mut t = transcription(&models, &lang())?;
            t.set_live(piece());
            let (mut live, start, mut shown) = (Live::new(), Instant::now(), String::new());
            let at = || start.elapsed().as_secs_f32();
            while live.now < pcm.len() {
                std::thread::sleep(Duration::from_millis(20));
                let to = ((at() * 16000.0) as usize).min(pcm.len());
                t.push(&pcm[live.now..to]);
                live.now = to;
                while let Some(w) = t.next() {
                    println!("{:5.1} = {}", at(), text(&w));
                    live.next_piece();
                }
                if let Some(s) = live.update(&mut t).filter(|s| *s != shown) {
                    println!("{:5.1}   {s}", at());
                    shown = s;
                }
            }
            t.finish();
            let end = at();
            for w in t {
                println!("{:5.1} = {}", at(), text(&w));
            }
            eprintln!("finished {:.2} s after the end", at() - end);
        }
        ["file", path] => {
            let pcm: Vec<f32> = fs::read(path)?.chunks_exact(4).map(|b| f32::from_le_bytes(b.try_into().unwrap())).collect();
            let start = Instant::now();
            let (lang, secs) = (lang(), pcm.len() as f32 / 16000.0);
            let models = load(&lang)?;
            let loaded = start.elapsed();
            let mut t = transcription(&models, &lang)?;
            t.push(&pcm);
            t.finish();
            for w in t {
                println!("{}", text(&w));
            }
            eprintln!("{secs:.1} s of audio: load {loaded:.2?}, recognize {:.2?}", start.elapsed() - loaded);
        }
        ["help" | "--help" | "-h"] => println!("{HELP}"),
        ["--version" | "-V"] => println!("mindu {}", env!("CARGO_PKG_VERSION")),
        _ => return Err("There is no such command. See: mindu help".into()),
    }
    Ok(())
}

fn main() {
    if let Err(e) = run() {
        eprintln!("mindu: {e}");
        // started by a key, there is no terminal to read
        let _ = Command::new("notify-send").args(["-a", "mindu", "Mindu", &e.to_string()]).status();
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_go_on_after_typed_ones() {
        assert_eq!(new_words("ask not", "Ask not what your"), " what your");
        assert_eq!(new_words("ask not", "Ask not what. "), " what. ");
        assert_eq!(new_words("ask not", "Ask not"), "");
        assert_eq!(new_words("ask nod what", "Ask not "), "");
    }

    #[test]
    fn only_own_text_is_erased() {
        // all of it is in reach
        assert_eq!(change("ask nod", 0, "ask not what"), (6, "t what".into()));
        assert_eq!(change("ask", 0, "ask not"), (3, " not".into()));
        assert_eq!(change("ask", 3, "ask not"), (3, " not".into()));
        // another window since "ask not": the mistake before stays, that after goes
        assert_eq!(change("ask not wat", 7, "ask not what"), (9, "hat".into()));
        assert_eq!(change("ask not what", 7, "Asked nod what you"), (12, " you".into()));
        assert_eq!(change("ask not", 7, "ask nod what"), (7, " what".into()));
    }

    #[test]
    fn languages_do_not_repeat() {
        assert_eq!(once_each(["ml", "ml", "en", "ml"].iter()), [&"ml", &"en"]);
    }

    #[test]
    fn stray_quotes_go() {
        for (from, to) in [("ആണോ?'.", "ആണോ?"), ("ആണ്.'", "ആണ്."), ("He said \"go.\"", "He said \"go.\""), ("the dogs'.", "the dogs'."), ("Yes.", "Yes."), ("", "")] {
            let mut s = from.to_string();
            drop_stray_quote(&mut s);
            assert_eq!(s, to);
        }
    }
}
