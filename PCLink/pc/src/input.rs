//! Everything the phone (or Claude) types, clicks and holds on this PC goes
//! through one thread, in order. It remembers which keys and buttons are
//! held and for whom, so none stays down when a phone goes quiet, and it
//! notices when Windows is ignoring the input and says why.

use crate::link::Link;
use crate::platform::{self, Blocked, InputCmd, SendFailed};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

/// A held key or button is let go when the phone hasn't mentioned it for
/// this long (it repeats what is held every second).
const HOLD_TTL: Duration = Duration::from_secs(4);
/// How often held keys, owed releases and a block are looked at again.
const TICK: Duration = Duration::from_millis(250);
/// While input stays blocked the phone is reminded this often, the log less.
const REMIND: Duration = Duration::from_secs(3);
const RELOG: Duration = Duration::from_secs(60);

/// Where input goes: Windows, or a recorder in tests.
pub trait Sink {
    fn run(&mut self, cmd: &InputCmd) -> Result<()>;
    /// Why Windows would drop input right now: to the window in front or, for
    /// the mouse, to the one at `at`.
    fn blocked(&mut self, at: Option<(i32, i32)>) -> Option<Blocked>;
    /// The character needs Shift on this keyboard layout ("?" on "/").
    fn needs_shift(&self, _key: &str) -> bool {
        false
    }
}

/// Something that can be held down.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Press {
    Key(String),
    Button(String),
}

impl Press {
    fn cmd(&self, down: bool) -> InputCmd {
        match self {
            Press::Key(k) => InputCmd::KeyState { key: k.clone(), down },
            Press::Button(b) => InputCmd::Button { button: b.clone(), down },
        }
    }
}

/// One spelling per key, so a release always matches its press.
fn key_name(name: &str) -> String {
    let lower = name.to_lowercase();
    match lower.as_str() {
        "control" => "ctrl",
        "meta" | "super" => "win",
        "return" => "enter",
        "escape" => "esc",
        "del" => "delete",
        "ins" => "insert",
        "prtsc" => "printscreen",
        other => other,
    }
    .to_string()
}

fn button_name(name: &str) -> String {
    if name.is_empty() { "left".into() } else { name.into() }
}

pub enum Action {
    Do(InputCmd),
    /// Mouse work at a place on the desktop: the pointer goes there first.
    At { x: i32, y: i32, cmd: Option<InputCmd>, expires: bool },
    /// What the phone still holds. Anything else it held is let go.
    Hold { keys: Vec<String>, pointer: bool },
    /// Let go of everything this phone holds.
    Release,
    /// Only look whether input is blocked, and tell the phone.
    Probe,
}

struct Held {
    owner: u64,
    press: Press,
    seen: Instant,
    /// Old apps don't repeat what they hold, so their mouse button may stay
    /// down as long as the connection does.
    expires: bool,
}

struct Report {
    owner: u64,
    link: Weak<Link>,
    blocked: Blocked,
    told: Instant,
    logged: Instant,
}

struct Worker<S: Sink> {
    sink: S,
    held: Vec<Held>,
    /// Releases Windows dropped: done as soon as it listens again.
    owed: Vec<Press>,
    reports: Vec<Report>,
}

fn refused(r: &Result<()>) -> bool {
    r.as_ref().err().is_some_and(|e| e.is::<SendFailed>())
}

impl<S: Sink> Worker<S> {
    fn new(sink: S) -> Self {
        Self { sink, held: vec![], owed: vec![], reports: vec![] }
    }

    fn busy(&self) -> bool {
        !self.held.is_empty() || !self.owed.is_empty() || !self.reports.is_empty()
    }

    fn is_held(&self, press: &Press) -> bool {
        self.held.iter().any(|h| h.press == *press)
    }

    fn handle(&mut self, from: Option<&Arc<Link>>, action: Action, now: Instant) -> Result<()> {
        let owner = from.map_or(0, |l| l.uid);
        let mut at = None;
        let mut only_moved = false;
        let result = match action {
            Action::Do(cmd) => self.act(owner, cmd, false, now),
            Action::At { x, y, cmd, expires } => {
                at = Some((x, y));
                only_moved = cmd.is_none();
                let moved = self.sink.run(&InputCmd::MoveTo { x, y });
                let up = matches!(cmd, Some(InputCmd::Button { down: false, .. }));
                match cmd {
                    // A release must happen even when the pointer can't move;
                    // a press in the wrong place must not.
                    Some(cmd) if up || moved.is_ok() => self.act(owner, cmd, expires, now).and(moved),
                    _ => moved,
                }
            }
            Action::Hold { keys, pointer } => {
                self.still_held(from, owner, &keys, pointer, now);
                return Ok(());
            }
            Action::Release => {
                self.release(owner);
                self.reports.retain(|r| r.owner != owner);
                return Ok(());
            }
            Action::Probe => Ok(()),
        };
        // Moving the pointer is only worth a look when it failed.
        if let Some(l) = from.filter(|_| !only_moved || refused(&result)) {
            let mut why = self.sink.blocked(at);
            if why.is_none() && refused(&result) {
                why = Some(Blocked { reason: "failed", ..Default::default() });
            }
            self.report(l, why, now);
        }
        result
    }

    fn act(&mut self, owner: u64, cmd: InputCmd, expires: bool, now: Instant) -> Result<()> {
        match cmd {
            InputCmd::KeyState { key, down } => {
                let press = Press::Key(key_name(&key));
                if down { self.press(owner, press, true, now) } else { self.let_go(owner, &press) }
            }
            InputCmd::Button { button, down } => {
                let press = Press::Button(button_name(&button));
                if down {
                    self.press(owner, press, expires, now)
                } else if self.is_held(&press) {
                    self.let_go(owner, &press)
                } else {
                    self.lift(&press)
                }
            }
            InputCmd::Click { button, double } => {
                let press = Press::Button(button_name(&button));
                let r = self.sink.run(&InputCmd::Click { button, double });
                self.owe_if_blocked(&press, &r);
                r
            }
            InputCmd::Key { key, modifiers } => self.tap(&key, &modifiers),
            other => self.sink.run(&other),
        }
    }

    /// A whole keypress, with modifiers. Ones already held stay held.
    fn tap(&mut self, key: &str, modifiers: &[String]) -> Result<()> {
        let shift = self.sink.needs_shift(key).then_some("shift");
        let mut keys: Vec<Press> = vec![];
        for m in modifiers.iter().map(String::as_str).chain(shift) {
            let p = Press::Key(key_name(m));
            if !self.is_held(&p) && !keys.contains(&p) {
                keys.push(p);
            }
        }
        keys.push(Press::Key(key_name(key)));
        let mut result = Ok(());
        let mut pressed = vec![];
        for p in keys {
            result = self.sink.run(&p.cmd(true));
            if result.is_err() {
                break;
            }
            self.owed.retain(|o| *o != p);
            pressed.push(p);
        }
        for p in pressed.iter().rev() {
            let up = self.lift(p);
            result = result.and(up);
        }
        result
    }

    /// Presses and remembers it. Pressing again while held is auto-repeat.
    fn press(&mut self, owner: u64, press: Press, expires: bool, now: Instant) -> Result<()> {
        self.sink.run(&press.cmd(true))?;
        self.owed.retain(|o| *o != press);
        match self.held.iter_mut().find(|h| h.owner == owner && h.press == press) {
            Some(h) => h.seen = now,
            None => self.held.push(Held { owner, press, seen: now, expires }),
        }
        Ok(())
    }

    /// `owner` lets go; it comes up unless someone else holds it too.
    fn let_go(&mut self, owner: u64, press: &Press) -> Result<()> {
        let before = self.held.len();
        self.held.retain(|h| !(h.owner == owner && h.press == *press));
        if self.held.len() == before || self.is_held(press) {
            return Ok(());
        }
        self.lift(press)
    }

    fn lift(&mut self, press: &Press) -> Result<()> {
        let r = self.sink.run(&press.cmd(false));
        self.owe_if_blocked(press, &r);
        r
    }

    /// Ctrl+Shift+Esc opens Task Manager, and from then on Windows ignores
    /// the releases: without this Ctrl and Shift would stay down.
    fn owe_if_blocked(&mut self, press: &Press, r: &Result<()>) {
        if (refused(r) || self.sink.blocked(None).is_some()) && !self.owed.contains(press) {
            self.owed.push(press.clone());
        }
    }

    fn still_held(&mut self, from: Option<&Arc<Link>>, owner: u64, keys: &[String], pointer: bool, now: Instant) {
        let keys: Vec<Press> = keys.iter().map(|k| Press::Key(key_name(k))).collect();
        let mut gone = vec![];
        for h in self.held.iter_mut().filter(|h| h.owner == owner) {
            let still = match &h.press {
                Press::Key(_) => keys.contains(&h.press),
                Press::Button(_) => pointer || !h.expires,
            };
            if still {
                h.seen = now;
            } else {
                gone.push(h.press.clone());
            }
        }
        for p in gone {
            let _ = self.let_go(owner, &p);
        }
        // Something the phone shows as held timed out here: it should let go too.
        let lost = keys.iter().any(|k| !self.held.iter().any(|h| h.owner == owner && h.press == *k));
        if let Some(l) = from.filter(|_| lost) {
            l.try_event("input.released", json!({}));
        }
    }

    fn release(&mut self, owner: u64) {
        // Last pressed, first released, like fingers would.
        let mine: Vec<Press> = self.held.iter().rev().filter(|h| h.owner == owner).map(|h| h.press.clone()).collect();
        for p in mine {
            let _ = self.let_go(owner, &p);
        }
    }

    fn release_all(&mut self) {
        while let Some(owner) = self.held.last().map(|h| h.owner) {
            self.release(owner);
        }
    }

    fn tick(&mut self, now: Instant) {
        let stale: Vec<(u64, Press)> = self
            .held
            .iter()
            .filter(|h| h.expires && now.duration_since(h.seen) >= HOLD_TTL)
            .map(|h| (h.owner, h.press.clone()))
            .collect();
        for (owner, press) in stale {
            tracing::info!("[input] let go of {press:?}: the phone went quiet");
            let _ = self.let_go(owner, &press);
        }
        if (self.owed.is_empty() && self.reports.is_empty()) || self.sink.blocked(None).is_some() {
            return;
        }
        for p in std::mem::take(&mut self.owed) {
            if !self.is_held(&p) {
                let _ = self.sink.run(&p.cmd(false));
            }
        }
        for r in std::mem::take(&mut self.reports) {
            works_again(r);
        }
    }

    /// Tells the phone (and the log) that input is blocked, or works again.
    fn report(&mut self, link: &Arc<Link>, why: Option<Blocked>, now: Instant) {
        let known = self.reports.iter().position(|r| r.owner == link.uid).map(|i| self.reports.swap_remove(i));
        let Some(blocked) = why else {
            if let Some(r) = known {
                works_again(r);
            }
            return;
        };
        let known = known.filter(|r| r.blocked == blocked);
        let due = |last: Option<Instant>, every| last.is_none_or(|t| now.duration_since(t) >= every);
        let (told, logged) = (known.as_ref().map(|r| r.told), known.as_ref().map(|r| r.logged));
        let (tell, log) = (due(told, REMIND), due(logged, RELOG));
        if tell {
            link.try_event(
                "input.state",
                json!({"ok": false, "reason": blocked.reason, "window": blocked.window, "process": blocked.process, "text": blocked.text()}),
            );
        }
        if log {
            tracing::warn!("[input] input from {} is ignored: {} [{}]", link.device_name, blocked.text(), blocked.process);
        }
        self.reports.push(Report {
            owner: link.uid,
            link: Arc::downgrade(link),
            blocked,
            told: told.filter(|_| !tell).unwrap_or(now),
            logged: logged.filter(|_| !log).unwrap_or(now),
        });
    }
}

fn works_again(r: Report) {
    tracing::info!("[input] input works again");
    if let Some(l) = r.link.upgrade() {
        l.try_event("input.state", json!({"ok": true}));
    }
}

// ---------------------------------------------------------------------------
// The thread

enum Msg {
    Do { from: Option<Arc<Link>>, action: Action, reply: Option<mpsc::Sender<Result<()>>> },
    ReleaseAll(mpsc::Sender<()>),
}

fn thread() -> &'static Mutex<mpsc::Sender<Msg>> {
    static TX: OnceLock<Mutex<mpsc::Sender<Msg>>> = OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("pclink-input".into())
            .spawn(move || match std::env::var_os("PCLINK_FAKE_INPUT") {
                // For testing without touching the real desktop.
                Some(path) => serve(Worker::new(FakeSink(path.into())), rx),
                None => serve(Worker::new(platform::InputSink::new()), rx),
            })
            .expect("input thread");
        Mutex::new(tx)
    })
}

fn serve<S: Sink>(mut w: Worker<S>, rx: mpsc::Receiver<Msg>) {
    let mut ticked = Instant::now();
    loop {
        // Asleep unless something is held or owed.
        let wait = if w.busy() { TICK } else { Duration::from_secs(3600) };
        match rx.recv_timeout(wait) {
            Ok(Msg::Do { from, action, reply }) => {
                let r = w.handle(from.as_ref(), action, Instant::now());
                match (reply, r) {
                    (Some(reply), r) => drop(reply.send(r)),
                    (None, Err(e)) => tracing::debug!("[input] {e:#}"),
                    _ => {}
                }
            }
            Ok(Msg::ReleaseAll(done)) => {
                w.release_all();
                let _ = done.send(());
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        if w.busy() && ticked.elapsed() >= TICK {
            ticked = Instant::now();
            w.tick(ticked);
        }
    }
}

fn send(msg: Msg) -> Result<()> {
    thread().lock().unwrap().send(msg).map_err(|_| anyhow!("input thread stopped"))
}

/// Queues an action without waiting for it. Actions run in the order they're queued.
pub fn queue(from: &Arc<Link>, action: Action) -> Result<()> {
    send(Msg::Do { from: Some(from.clone()), action, reply: None })
}

/// Runs an input event of the PC's own (Claude's tools) and waits for it to finish.
pub fn blocking(cmd: InputCmd) -> Result<()> {
    let (tx, rx) = mpsc::channel();
    send(Msg::Do { from: None, action: Action::Do(cmd), reply: Some(tx) })?;
    rx.recv().map_err(|_| anyhow!("input thread stopped"))?
}

/// The phone stopped watching or went away: nothing it held stays down.
pub fn release(link: &Arc<Link>) {
    let _ = queue(link, Action::Release);
}

/// The agent is about to exit: everything comes up first.
pub fn release_all() {
    let (tx, rx) = mpsc::channel();
    if send(Msg::ReleaseAll(tx)).is_ok() {
        let _ = rx.recv_timeout(Duration::from_millis(500));
    }
}

// ---------------------------------------------------------------------------
// Messages from the phone

/// The requests that are input and must run in arrival order (typed text
/// then Enter; down, moves, up).
pub fn is_input(op: &str) -> bool {
    matches!(op, "input" | "media" | "screen.pointer")
}

/// Queues an input message, without waiting, so the touchpad never stalls.
/// The phone numbers them (`n`) and sends them again over the connection when
/// the WebRTC channel stops delivering: a number already done is skipped.
pub fn from_phone(link: &Arc<Link>, op: &str, args: &Value) -> Result<Value> {
    let action = match op {
        "screen.pointer" => crate::screen::pointer(args),
        "input" => parse_input(args),
        "media" => match args["cmd"].as_str() {
            Some(c @ ("play_pause" | "next" | "prev" | "vol_up" | "vol_down" | "mute")) => {
                Ok(Action::Do(InputCmd::Key { key: c.to_string(), modifiers: vec![] }))
            }
            other => Err(anyhow!("unknown media command {other:?}")),
        },
        other => Err(anyhow!("{other} is not input")),
    }?;
    // Held while queueing: both paths can deliver at the same moment.
    let mut last = link.last_input.lock().unwrap();
    if let Some(n) = args["n"].as_u64() {
        if n <= *last {
            return Ok(json!({}));
        }
        *last = n;
    }
    queue(link, action)?;
    Ok(json!({}))
}

fn parse_input(args: &Value) -> Result<Action> {
    use InputCmd::*;
    let i = |k: &str| args[k].as_f64().unwrap_or(0.0).round() as i32;
    let text = |k: &str| args[k].as_str().map(str::to_string).ok_or_else(|| anyhow!("missing `{k}`"));
    let flag = |k: &str| args[k].as_bool().unwrap_or(false);
    let list = |k: &str| -> Vec<String> {
        args[k]
            .as_array()
            .map(|a| a.iter().filter_map(|m| m.as_str().map(str::to_string)).collect())
            .unwrap_or_default()
    };
    let button = || args["button"].as_str().unwrap_or("left").to_string();
    Ok(Action::Do(match args["kind"].as_str().unwrap_or("") {
        "move" => Move { dx: i("dx"), dy: i("dy") },
        "click" => Click { button: button(), double: flag("double") },
        "button" => Button { button: button(), down: flag("down") },
        "scroll" => Scroll { dx: i("dx"), dy: i("dy") },
        "text" => Text(text("text")?),
        "key" => Key { key: text("key")?, modifiers: list("modifiers") },
        "keydown" => KeyState { key: text("key")?, down: true },
        "keyup" => KeyState { key: text("key")?, down: false },
        "hold" => return Ok(Action::Hold { keys: list("keys"), pointer: flag("pointer") }),
        "release" => return Ok(Action::Release),
        other => bail!("unknown input kind {other}"),
    }))
}

// ---------------------------------------------------------------------------

/// `PCLINK_FAKE_INPUT=<file>`: writes each event to the file instead of doing
/// it. While `<file>.blocked` exists it plays a window (named in the file)
/// that Windows protects.
struct FakeSink(std::path::PathBuf);

impl Sink for FakeSink {
    fn run(&mut self, cmd: &InputCmd) -> Result<()> {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&self.0)?;
        f.write_all(format!("{cmd:?}\n").as_bytes())?;
        Ok(())
    }

    fn blocked(&mut self, _at: Option<(i32, i32)>) -> Option<Blocked> {
        let mut name = self.0.clone().into_os_string();
        name.push(".blocked");
        let window = std::fs::read_to_string(name).ok()?;
        Some(Blocked { reason: "elevated", window: window.trim().into(), process: "fake.exe".into() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Rec {
        log: Vec<String>,
        block: bool,
        fail_move: bool,
    }

    impl Sink for Rec {
        fn run(&mut self, cmd: &InputCmd) -> Result<()> {
            if self.fail_move && matches!(cmd, InputCmd::MoveTo { .. }) {
                return Err(SendFailed("no").into());
            }
            // What Windows does: says yes and drops it.
            if self.block {
                return Ok(());
            }
            self.log.push(match cmd {
                InputCmd::KeyState { key, .. } if key == "nokey" => bail!("unknown key"),
                InputCmd::KeyState { key, down } => format!("{}{key}", if *down { "+" } else { "-" }),
                InputCmd::Button { button, down } => format!("{}{button}", if *down { "+" } else { "-" }),
                InputCmd::MoveTo { x, y } => format!("{x},{y}"),
                other => format!("{other:?}"),
            });
            Ok(())
        }

        fn blocked(&mut self, _at: Option<(i32, i32)>) -> Option<Blocked> {
            self.block.then(|| Blocked { reason: "elevated", window: "Task Manager".into(), process: "Taskmgr.exe".into() })
        }

        fn needs_shift(&self, key: &str) -> bool {
            key == "?"
        }
    }

    type Rx = tokio::sync::mpsc::Receiver<Vec<u8>>;

    fn link() -> (Arc<Link>, Rx) {
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        (Arc::new(Link::new("p1".into(), "phone".into(), "192.168.1.5:1".parse().unwrap(), tx)), rx)
    }

    /// The events the phone got since last time.
    fn events(rx: &mut Rx) -> Vec<Value> {
        std::iter::from_fn(|| rx.try_recv().ok()).map(|b| serde_json::from_slice(&b[5..]).unwrap()).collect()
    }

    fn key(k: &str, down: bool) -> Action {
        Action::Do(InputCmd::KeyState { key: k.into(), down })
    }

    fn tap(k: &str, mods: &[&str]) -> Action {
        Action::Do(InputCmd::Key { key: k.into(), modifiers: mods.iter().map(|m| m.to_string()).collect() })
    }

    fn button(down: bool, expires: bool) -> Action {
        Action::At { x: 5, y: 6, cmd: Some(InputCmd::Button { button: "left".into(), down }), expires }
    }

    fn hold(keys: &[&str], pointer: bool) -> Action {
        Action::Hold { keys: keys.iter().map(|k| k.to_string()).collect(), pointer }
    }

    fn worker() -> Worker<Rec> {
        Worker::new(Rec::default())
    }

    #[test]
    fn holds_a_chord_and_repeats() {
        let (mut w, (l, _rx), t) = (worker(), link(), Instant::now());
        for (k, down) in [("Control", true), ("shift", true), ("left", true), ("left", true), ("left", false), ("shift", false), ("ctrl", false)] {
            w.handle(Some(&l), key(k, down), t).unwrap();
        }
        assert_eq!(w.sink.log, ["+ctrl", "+shift", "+left", "+left", "-left", "-shift", "-ctrl"]);
        assert!(!w.busy());
    }

    #[test]
    fn a_tap_leaves_held_modifiers_down() {
        let (mut w, (l, _rx), t) = (worker(), link(), Instant::now());
        w.handle(Some(&l), key("ctrl", true), t).unwrap();
        w.handle(Some(&l), tap("c", &["ctrl", "alt"]), t).unwrap();
        assert_eq!(w.sink.log, ["+ctrl", "+alt", "+c", "-c", "-alt"]);
        w.sink.log.clear();
        w.handle(Some(&l), tap("?", &[]), t).unwrap();
        assert_eq!(w.sink.log, ["+shift", "+?", "-?", "-shift"]);
    }

    #[test]
    fn a_failed_tap_lets_go_of_its_modifiers() {
        let mut w = worker();
        assert!(w.handle(None, tap("nokey", &["ctrl"]), Instant::now()).is_err());
        assert_eq!(w.sink.log, ["+ctrl", "-ctrl"]);
        assert!(!w.busy());
    }

    #[test]
    fn goes_up_when_the_phone_goes_quiet() {
        let (mut w, (l, _rx), t) = (worker(), link(), Instant::now());
        w.handle(Some(&l), key("alt", true), t).unwrap();
        w.handle(Some(&l), button(true, true), t).unwrap();
        // Mentioned at 3 s: both live on.
        w.handle(Some(&l), hold(&["alt"], true), t + Duration::from_secs(3)).unwrap();
        w.tick(t + Duration::from_secs(5));
        assert_eq!(w.held.len(), 2);
        w.tick(t + Duration::from_secs(8));
        assert_eq!(w.sink.log, ["+alt", "5,6", "+left", "-alt", "-left"]);
    }

    #[test]
    fn an_old_apps_drag_ends_with_the_link_not_a_timeout() {
        let (mut w, (l, _rx), t) = (worker(), link(), Instant::now());
        w.handle(Some(&l), button(true, false), t).unwrap();
        w.tick(t + Duration::from_secs(60));
        assert_eq!(w.sink.log, ["5,6", "+left"]);
        w.handle(Some(&l), Action::Release, t).unwrap();
        assert_eq!(w.sink.log.last().unwrap(), "-left");
    }

    #[test]
    fn the_phones_list_heals_both_sides() {
        let (mut w, (l, mut rx), t) = (worker(), link(), Instant::now());
        w.handle(Some(&l), key("ctrl", true), t).unwrap();
        w.handle(Some(&l), key("c", true), t).unwrap();
        // The release of C got lost.
        w.handle(Some(&l), hold(&["ctrl"], false), t).unwrap();
        assert_eq!(w.sink.log, ["+ctrl", "+c", "-c"]);
        assert!(events(&mut rx).is_empty());
        // Ctrl timed out here while the phone still shows it.
        w.tick(t + HOLD_TTL);
        w.handle(Some(&l), hold(&["ctrl"], false), t + HOLD_TTL).unwrap();
        assert_eq!(events(&mut rx)[0]["ev"], "input.released");
    }

    #[test]
    fn two_phones_hold_the_same_key() {
        let (mut w, (a, _ra), (b, _rb), t) = (worker(), link(), link(), Instant::now());
        w.handle(Some(&a), key("ctrl", true), t).unwrap();
        w.handle(Some(&b), key("ctrl", true), t).unwrap();
        w.handle(Some(&a), Action::Release, t).unwrap();
        assert!(!w.sink.log.contains(&"-ctrl".to_string()));
        w.release_all();
        assert_eq!(w.sink.log.last().unwrap(), "-ctrl");
    }

    #[test]
    fn a_blocked_release_happens_once_windows_listens() {
        let (mut w, (l, mut rx), t) = (worker(), link(), Instant::now());
        w.handle(Some(&l), key("ctrl", true), t).unwrap();
        w.handle(Some(&l), key("esc", true), t).unwrap();
        w.sink.block = true; // Task Manager came to the front.
        w.handle(Some(&l), key("esc", false), t).unwrap();
        w.handle(Some(&l), key("ctrl", false), t).unwrap();
        w.tick(t);
        assert_eq!(w.sink.log, ["+ctrl", "+esc"]);
        let told = events(&mut rx);
        assert_eq!(told.len(), 1, "told once, not per key: {told:?}");
        assert_eq!(told[0]["data"]["ok"], false);
        assert!(told[0]["data"]["text"].as_str().unwrap().contains("Task Manager"));
        w.sink.block = false;
        w.tick(t);
        assert_eq!(w.sink.log, ["+ctrl", "+esc", "-esc", "-ctrl"]);
        assert_eq!(events(&mut rx)[0]["data"]["ok"], true);
        assert!(!w.busy());
    }

    #[test]
    fn reminds_while_blocked() {
        let (mut w, (l, mut rx), t) = (worker(), link(), Instant::now());
        w.sink.block = true;
        for ms in [0, 500, 1000, 3100, 3200] {
            w.handle(Some(&l), tap("a", &[]), t + Duration::from_millis(ms)).unwrap();
        }
        assert_eq!(events(&mut rx).len(), 2);
    }

    #[test]
    fn a_pointer_that_cannot_move_still_releases_but_never_presses() {
        let (mut w, (l, mut rx), t) = (worker(), link(), Instant::now());
        w.handle(Some(&l), button(true, true), t).unwrap();
        w.sink.fail_move = true;
        assert!(w.handle(Some(&l), button(false, true), t).is_err());
        assert_eq!(w.sink.log, ["5,6", "+left", "-left"]);
        assert!(w.handle(Some(&l), button(true, true), t).is_err());
        assert_eq!(w.sink.log.len(), 3);
        assert_eq!(events(&mut rx)[0]["data"]["reason"], "failed");
    }

    #[test]
    fn parses_old_and_new_messages() {
        let p = |v: Value| parse_input(&v);
        assert!(matches!(p(json!({"kind": "key", "key": "c", "modifiers": ["ctrl"]})), Ok(Action::Do(InputCmd::Key { .. }))));
        assert!(matches!(p(json!({"kind": "keydown", "key": "ctrl"})), Ok(Action::Do(InputCmd::KeyState { down: true, .. }))));
        assert!(matches!(p(json!({"kind": "keyup", "key": "ctrl"})), Ok(Action::Do(InputCmd::KeyState { down: false, .. }))));
        assert!(matches!(p(json!({"kind": "release"})), Ok(Action::Release)));
        assert!(p(json!({"kind": "keydown"})).is_err());
        assert!(p(json!({"kind": "later"})).is_err());
    }
}
