//! the XDG desktop portal: the desktop's appearance, which the warning and the tray icon
//! follow, and global shortcuts for the warning. each talks to D-Bus on a thread of its own,
//! and sends what it hears to the event loop.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use xkbcommon::xkb;
use zbus::blocking::{Connection, MessageIterator, Proxy};
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

use super::desktop::{Message, Waker};
use crate::app::WarningKey;
use crate::config::{Key, KeySpec};

const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PATH: &str = "/org/freedesktop/portal/desktop";
const SETTINGS: &str = "org.freedesktop.portal.Settings";
const SHORTCUTS: &str = "org.freedesktop.portal.GlobalShortcuts";
const REQUEST: &str = "org.freedesktop.portal.Request";
const SESSION: &str = "org.freedesktop.portal.Session";
const REGISTRY: &str = "org.freedesktop.host.portal.Registry";
/// the app id that omma gives the portal, which asks apps outside a sandbox for one. it matches
/// the launchd label on macOS
const APP_ID: &str = "com.museslabs.omma";

/// what the desktop asks of apps' looks
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Appearance {
    pub dark: bool,
    /// high contrast, which gets solid surfaces, as Increase Contrast does on macOS
    pub contrast: bool,
    pub reduce_motion: bool,
}

impl Default for Appearance {
    /// most Wayland desktops without a preference are dark
    fn default() -> Appearance {
        Appearance {
            dark: true,
            contrast: false,
            reduce_motion: false,
        }
    }
}

/// follows the desktop's appearance on a thread, which sends each change
pub fn watch_appearance(waker: Waker) {
    let spawned = std::thread::Builder::new()
        .name("omma-appearance".into())
        .spawn(move || {
            if let Err(e) = follow(&waker) {
                log!("can't read the desktop's appearance, so omma stays dark: {e}");
            }
        });
    if let Err(e) = spawned {
        log!("can't follow the desktop's appearance: {e}");
    }
}

fn follow(waker: &Waker) -> zbus::Result<()> {
    let bus = Connection::session()?;
    let settings = Proxy::new(&bus, PORTAL, PATH, SETTINGS)?;
    // subscribed before the first read, so no change falls between them
    let changes = settings.receive_signal("SettingChanged")?;
    let mut shown = read(&settings);
    waker.send(Message::Appearance(shown));
    for _ in changes {
        let now = read(&settings);
        if now != shown {
            shown = now;
            waker.send(Message::Appearance(now));
        }
    }
    Ok(())
}

fn read(settings: &Proxy) -> Appearance {
    let get = |namespace: &str, key: &str| -> Option<OwnedValue> {
        ["ReadOne", "Read"].into_iter().find_map(|method| {
            settings
                .call::<_, _, OwnedValue>(method, &(namespace, key))
                .ok()
        })
    };
    let number = |value: Option<OwnedValue>| value.and_then(|v| u32::try_from(inner(&v)).ok());
    let text = |value: Option<OwnedValue>| {
        value.and_then(|v| match inner(&v) {
            Value::Str(s) => Some(s.to_string()),
            _ => None,
        })
    };
    let gnome = "org.gnome.desktop.interface";
    let dark = match number(get("org.freedesktop.appearance", "color-scheme")) {
        Some(1) => true,
        Some(2) => false,
        // no preference: a GTK theme named dark says dark, one named otherwise says light
        _ => {
            text(get(gnome, "gtk-theme")).is_none_or(|theme| theme.to_lowercase().contains("dark"))
        }
    };
    let contrast = number(get("org.freedesktop.appearance", "contrast")) == Some(1);
    let animations_off =
        get(gnome, "enable-animations").is_some_and(|v| matches!(inner(&v), Value::Bool(false)));
    let reduce_motion =
        number(get("org.freedesktop.appearance", "reduced-motion")) == Some(1) || animations_off;
    Appearance {
        dark,
        contrast,
        reduce_motion,
    }
}

/// a value out of the variants older portals wrap it in
fn inner<'a>(value: &'a Value<'a>) -> &'a Value<'a> {
    match value {
        Value::Value(boxed) => inner(boxed),
        other => other,
    }
}

/// where global shortcuts stand
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Binding {
    /// none asked for
    None,
    /// asked for, with no answer yet
    Pending,
    /// the keys asked for, which act while the warning shows. `triggers` holds the trigger
    /// that the desktop gave each key, as it describes it. the user can pick a trigger other
    /// than the one omma asked for, and a desktop such as Hyprland leaves the triggers to its
    /// own config
    Held {
        keys: Vec<(WarningKey, KeySpec)>,
        triggers: Vec<(WarningKey, String)>,
    },
    Failed(Failure),
}

/// why the desktop did not bind the shortcuts
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub why: String,
    /// false when the user turned the shortcuts down. omma asks for the same keys again only
    /// when the problem may have gone away
    pub retry: bool,
}

impl Failure {
    fn new(why: impl Into<String>) -> Failure {
        Failure {
            why: why.into(),
            retry: true,
        }
    }
}

/// the warning's global shortcuts, through the GlobalShortcuts portal. they are bound once,
/// at startup and when the config changes them, because a desktop can ask the user to
/// confirm. they act only while the warning holds them
pub struct Shortcuts {
    requests: Option<Sender<Request>>,
    asked: Vec<(WarningKey, KeySpec)>,
    pub bound: Binding,
    /// the warning shows, and holds the shortcuts its buttons show
    holding: bool,
    /// keys that the config asked for while the warning held its shortcuts. they are bound
    /// when the warning lets go, so that an open warning keeps the shortcuts it shows
    deferred: Option<Vec<(WarningKey, KeySpec)>>,
    /// the keys pressed since the desktop bound them. a press shows that a key has a
    /// trigger, also on a desktop that does not describe it
    pressed: Vec<WarningKey>,
}

impl Shortcuts {
    pub fn new(waker: Waker) -> Shortcuts {
        let (tx, rx) = mpsc::channel();
        let lost = tx.clone();
        let spawned = std::thread::Builder::new()
            .name("omma-shortcuts".into())
            .spawn(move || serve(rx, lost, waker));
        Shortcuts::with(spawned.ok().map(|_| tx))
    }

    /// shortcuts that send their requests to `requests`
    fn with(requests: Option<Sender<Request>>) -> Shortcuts {
        Shortcuts {
            requests,
            asked: Vec::new(),
            bound: Binding::None,
            holding: false,
            deferred: None,
            pressed: Vec::new(),
        }
    }

    /// asks for `keys`, unless they are what was asked for last. while the warning holds its
    /// shortcuts, the request waits until it lets go
    pub fn bind(&mut self, keys: Vec<(WarningKey, KeySpec)>) {
        if self.holding {
            self.deferred = Some(keys);
        } else {
            self.send(keys);
        }
    }

    fn send(&mut self, keys: Vec<(WarningKey, KeySpec)>) {
        // keys that failed are asked for again, unless the user turned them down
        let settled = match &self.bound {
            Binding::None => false,
            Binding::Pending | Binding::Held { .. } => true,
            Binding::Failed(failure) => !failure.retry,
        };
        if keys == self.asked && settled {
            return;
        }
        self.asked = keys.clone();
        if keys.is_empty() {
            self.bound = Binding::None;
        }
        match &self.requests {
            Some(requests) if requests.send(Request::Bind(keys)).is_ok() => {
                if !self.asked.is_empty() {
                    self.bound = Binding::Pending;
                }
            }
            _ if !self.asked.is_empty() => {
                self.bound = Binding::Failed(Failure::new("can't listen for global shortcuts"));
            }
            _ => {}
        }
    }

    /// the warning shows, and its shortcuts act
    pub fn hold(&mut self) {
        self.holding = true;
    }

    /// the warning is gone. a request that waited for it goes out now. keys that failed are
    /// asked for again, for the warnings to come: the user can have installed the desktop
    /// file or a portal since
    pub fn release(&mut self) {
        self.holding = false;
        if let Some(keys) = self.deferred.take() {
            self.send(keys);
        } else if matches!(&self.bound, Binding::Failed(failure) if failure.retry) {
            self.send(self.asked.clone());
        }
    }

    pub fn holding(&self) -> bool {
        self.holding
    }

    /// the portal's answer to the latest request
    pub fn answered(&mut self, result: Result<Answer, Failure>) {
        self.pressed.clear();
        self.bound = match result {
            Ok((keys, _)) if keys.is_empty() => Binding::None,
            Ok((keys, triggers)) => Binding::Held { keys, triggers },
            Err(failure) => Binding::Failed(failure),
        };
    }

    /// a press of `key`, from any app, while the warning shows or not
    pub fn pressed(&mut self, key: WarningKey) {
        if !self.pressed.contains(&key) {
            self.pressed.push(key);
        }
    }

    /// what the menu says when the desktop bound some of `keys` with no trigger. the user
    /// gives them one in the desktop's settings, as on Hyprland, where omma's shortcuts have
    /// none until its config binds them
    pub fn untriggered_problem(&self, keys: &[(WarningKey, KeySpec)]) -> Option<String> {
        if !matches!(self.bound, Binding::Held { .. }) {
            return None;
        }
        let names: Vec<&str> = keys
            .iter()
            .filter(|(key, _)| self.trigger(*key).is_none() && !self.pressed.contains(key))
            .map(|(key, _)| match key {
                WarningKey::Skip => "warning_skip",
                WarningKey::Postpone => "warning_postpone",
            })
            .collect();
        let named = match names.as_slice() {
            [] => return None,
            [one] => (*one).to_owned(),
            [first @ .., last] => format!("{} and {last}", first.join(", ")),
        };
        Some(format!("{named} got no key from the desktop"))
    }

    /// the triggers that the user gave the shortcuts in the desktop's settings, for the hints
    /// of the warnings to come
    pub fn triggers_changed(&mut self, changed: Vec<(WarningKey, String)>) {
        if let Binding::Held { triggers, .. } = &mut self.bound {
            *triggers = changed;
        }
    }

    /// the key bound for `key`, when the desktop gave it a trigger
    pub fn held(&self, key: WarningKey) -> Option<KeySpec> {
        self.trigger(key)?;
        match &self.bound {
            Binding::Held { keys, .. } => keys.iter().find(|(k, _)| *k == key).map(|(_, s)| *s),
            _ => None,
        }
    }

    /// the trigger that the desktop gave `key`, as it describes it, for the button's hint
    pub fn trigger(&self, key: WarningKey) -> Option<&str> {
        match &self.bound {
            Binding::Held { triggers, .. } => triggers
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, trigger)| trigger.as_str()),
            _ => None,
        }
    }
}

/// the keys bound, and the trigger that the desktop gave each, as it describes it
pub type Answer = (Vec<(WarningKey, KeySpec)>, Vec<(WarningKey, String)>);

/// the shortcut's id with the portal
fn id(key: WarningKey) -> &'static str {
    match key {
        WarningKey::Skip => "skip",
        WarningKey::Postpone => "postpone",
    }
}

/// the shortcut as the portal's preferred trigger: modifiers, then an xkb key name
fn trigger(spec: KeySpec) -> String {
    let key = match spec.key {
        Key::Escape => "Escape".to_owned(),
        Key::Space => "space".to_owned(),
        Key::Enter => "Return".to_owned(),
        Key::Tab => "Tab".to_owned(),
        Key::Delete => "BackSpace".to_owned(),
        // a character by its keysym's name, as `semicolon` for `;`, which is what xkb looks up
        Key::Char(c) => xkb::keysym_get_name(xkb::utf32_to_keysym(u32::from(c))),
    };
    let mods = spec.mods;
    [
        (mods.ctrl, "CTRL+"),
        (mods.alt, "ALT+"),
        (mods.shift, "SHIFT+"),
        (mods.cmd, "LOGO+"),
    ]
    .into_iter()
    .filter_map(|(held, name)| held.then_some(name))
    .chain([key.as_str()])
    .collect()
}

/// what the shortcut worker is asked to do
#[derive(Debug, PartialEq, Eq)]
pub enum Request {
    /// bind these keys, in place of the ones bound before
    Bind(Vec<(WarningKey, KeySpec)>),
    /// the portal lost the session, as when it restarted: bind the same keys again
    Lost,
}

/// what a run of queued requests comes to: whether the session was lost, and the latest keys
/// asked for, if any were
fn coalesce(
    requests: impl IntoIterator<Item = Request>,
) -> (bool, Option<Vec<(WarningKey, KeySpec)>>) {
    requests
        .into_iter()
        .fold((false, None), |(lost, keys), request| match request {
            Request::Bind(asked) => (lost, Some(asked)),
            Request::Lost => (true, keys),
        })
}

/// what `request` says when the user cancelled the portal's dialog
const CANCELLED: &str = "the request was cancelled";

/// a connection to the session bus, and the threads that pass on its portal signals
struct Link {
    bus: Connection,
    /// whether the portal took omma's app id on this connection
    registered: bool,
    /// when omma's desktop file last changed, as it was when omma registered
    desktop_file: Option<SystemTime>,
    session: Arc<Mutex<Option<OwnedObjectPath>>>,
    /// set when a new link takes over, so that this one's threads stop passing signals on
    retired: Arc<AtomicBool>,
}

impl Link {
    fn open(lost: &Sender<Request>, waker: &Waker) -> zbus::Result<Link> {
        let bus = Connection::session()?;
        let desktop_file = desktop_file();
        let registered = register(&bus);
        let session = Arc::default();
        let retired = Arc::new(AtomicBool::new(false));
        listen(&bus, &session, waker);
        watch(&bus, &session, lost.clone(), &retired);
        Ok(Link {
            bus,
            registered,
            desktop_file,
            session,
            retired,
        })
    }

    fn retire(&self) {
        self.retired.store(true, Ordering::Relaxed);
    }
}

/// when omma's desktop file last changed, in the folders where the portal looks for it. None
/// when there is none
fn desktop_file() -> Option<SystemTime> {
    let absolute = |dir: PathBuf| dir.is_absolute().then_some(dir);
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .and_then(absolute)
        .or_else(|| std::env::home_dir().map(|home| home.join(".local/share")));
    let data_dirs = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|dirs| !dirs.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    data_home
        .into_iter()
        .chain(data_dirs.split(':').map(PathBuf::from).filter_map(absolute))
        .find_map(|dir| {
            let file = dir.join("applications").join(format!("{APP_ID}.desktop"));
            std::fs::metadata(file).and_then(|m| m.modified()).ok()
        })
}

/// registers omma's app id with the portal, which a portal needs before it gives global
/// shortcuts to an app outside a sandbox. it must come before any other portal call on the
/// connection. an older portal needs none. false when the portal refused it
fn register(bus: &Connection) -> bool {
    Proxy::new(bus, PORTAL, PATH, REGISTRY)
        .and_then(|registry| {
            let options: HashMap<&str, Value> = HashMap::new();
            registry.call_method("Register", &(APP_ID, options))
        })
        .is_ok()
}

/// binds each request's keys in a session of their own, and binds them again when the portal
/// loses the session. other threads send the presses and changed triggers of the session
fn serve(requests: Receiver<Request>, lost: Sender<Request>, waker: Waker) {
    let mut link = match Link::open(&lost, &waker) {
        Ok(link) => link,
        Err(e) => {
            for request in requests {
                if matches!(&request, Request::Bind(keys) if !keys.is_empty()) {
                    waker.send(Message::ShortcutsBound(Err(Failure::new(format!(
                        "can't take global shortcuts without a session bus: {e}"
                    )))));
                }
            }
            return;
        }
    };
    // the keys of the latest request, which a lost session binds again
    let mut keys = Vec::new();
    while let Ok(first) = requests.recv() {
        let (was_lost, asked) = coalesce(std::iter::once(first).chain(requests.try_iter()));
        let old = link.session.lock().expect("never poisoned").take();
        if was_lost {
            // the portal that comes back knows neither omma nor its session
            link.registered = register(&link.bus);
        } else if let Some(old) = old
            && let Ok(proxy) = Proxy::new(&link.bus, PORTAL, old, SESSION)
        {
            let _ = proxy.call_method("Close", &());
        }
        // a portal that refused omma's app id can take it once the desktop file is installed
        // or fixed. it takes an app id only on a connection that made no other portal call
        if !link.registered
            && desktop_file() != link.desktop_file
            && let Ok(new) = Link::open(&lost, &waker)
        {
            link.retire();
            link = new;
        }
        match asked {
            Some(asked) => keys = asked,
            None if keys.is_empty() => continue,
            None => {}
        }
        if keys.is_empty() {
            waker.send(Message::ShortcutsBound(Ok((Vec::new(), Vec::new()))));
            continue;
        }
        let result = bind(&link.bus, &keys).map(|(path, triggers)| {
            *link.session.lock().expect("never poisoned") = Some(path);
            (keys.clone(), triggers)
        });
        waker.send(Message::ShortcutsBound(result.map_err(|e| {
            let instead = "bind omma --skip and omma --postpone in your compositor";
            let why = if link.registered {
                format!("can't take global shortcuts: {e}. {instead} instead")
            } else {
                format!(
                    "can't take global shortcuts: the desktop portal doesn't know omma. install \
                     {APP_ID}.desktop as the README says, or {instead}"
                )
            };
            Failure {
                why,
                retry: e != CANCELLED,
            }
        })));
    }
}

/// signals that match `rule`, on a thread of their own named `name`, each handed to `each`
fn on_signals(
    bus: &Connection,
    rule: zbus::Result<zbus::MatchRule<'static>>,
    name: &str,
    mut each: impl FnMut(&zbus::Message) + Send + 'static,
) {
    let Ok(signals) = rule.and_then(|rule| MessageIterator::for_match_rule(rule, bus, None)) else {
        return;
    };
    let _ = std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            for signal in signals.flatten() {
                each(&signal);
            }
        });
}

/// a rule for the signals of `interface`
fn signals(interface: &'static str) -> zbus::Result<zbus::match_rule::Builder<'static>> {
    zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(interface)
}

/// sends the presses of the session's shortcuts, and the triggers the user gives them in the
/// desktop's settings. the rule names no sender, so it still matches after the portal restarts
fn listen(bus: &Connection, session: &Arc<Mutex<Option<OwnedObjectPath>>>, waker: &Waker) {
    let session = Arc::clone(session);
    let waker = waker.clone();
    let rule = signals(SHORTCUTS)
        .and_then(|rule| rule.path(PATH))
        .map(|rule| rule.build());
    on_signals(bus, rule, "omma-shortcut-signals", move |signal| {
        let header = signal.header();
        let current =
            |from: &OwnedObjectPath| session.lock().expect("never poisoned").as_ref() == Some(from);
        match header.member().map(|member| member.as_str()) {
            Some("Activated") => {
                let Ok((from, shortcut, _, _)) =
                    signal
                        .body()
                        .deserialize::<(OwnedObjectPath, String, u64, HashMap<String, OwnedValue>)>(
                        )
                else {
                    return;
                };
                let key = match shortcut.as_str() {
                    "skip" => WarningKey::Skip,
                    "postpone" => WarningKey::Postpone,
                    _ => return,
                };
                if current(&from) {
                    waker.send(Message::Shortcut(key));
                }
            }
            Some("ShortcutsChanged") => {
                let Ok((from, shortcuts)) = signal
                    .body()
                    .deserialize::<(OwnedObjectPath, Vec<(String, HashMap<String, OwnedValue>)>)>()
                else {
                    return;
                };
                if current(&from) {
                    waker.send(Message::ShortcutsChanged(triggers(shortcuts)));
                }
            }
            _ => {}
        }
    });
}

/// tells the worker when the portal loses the session: when the portal's bus name loses its
/// owner, as when it restarts, and when the portal closes the session
fn watch(
    bus: &Connection,
    session: &Arc<Mutex<Option<OwnedObjectPath>>>,
    lost: Sender<Request>,
    retired: &Arc<AtomicBool>,
) {
    let owner = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender("org.freedesktop.DBus")
        .and_then(|rule| rule.interface("org.freedesktop.DBus"))
        .and_then(|rule| rule.member("NameOwnerChanged"))
        .and_then(|rule| rule.add_arg(PORTAL))
        .map(|rule| rule.build());
    let restarted = lost.clone();
    let retired = Arc::clone(retired);
    on_signals(bus, owner, "omma-portal-owner", move |signal| {
        if retired.load(Ordering::Relaxed) {
            return;
        }
        // the name, the owner before and the owner after. a portal that starts on demand had
        // no owner before, and loses nothing
        if let Ok((_, before, _)) = signal.body().deserialize::<(String, String, String)>()
            && !before.is_empty()
        {
            let _ = restarted.send(Request::Lost);
        }
    });
    let session = Arc::clone(session);
    let closed = signals(SESSION)
        .and_then(|rule| rule.member("Closed"))
        .map(|rule| rule.build());
    on_signals(bus, closed, "omma-portal-sessions", move |signal| {
        let header = signal.header();
        let current = session.lock().expect("never poisoned").clone();
        // a session that omma closed itself is no longer the current one
        if header
            .path()
            .is_some_and(|path| current.as_deref() == Some(path))
        {
            let _ = lost.send(Request::Lost);
        }
    });
}

/// the trigger that the desktop gave each of omma's shortcuts in `shortcuts`, the list of a
/// session's shortcuts that the portal sends
fn triggers(shortcuts: Vec<(String, HashMap<String, OwnedValue>)>) -> Vec<(WarningKey, String)> {
    let bound = Value::from(shortcuts);
    [WarningKey::Skip, WarningKey::Postpone]
        .into_iter()
        .filter_map(|key| Some((key, trigger_of(&bound, id(key))?)))
        .collect()
}

/// a session with `keys` bound, and the trigger that the desktop gave each key
fn bind(
    bus: &Connection,
    keys: &[(WarningKey, KeySpec)],
) -> Result<(OwnedObjectPath, Vec<(WarningKey, String)>), String> {
    let portal = Proxy::new(bus, PORTAL, PATH, SHORTCUTS).map_err(|e| e.to_string())?;
    let token = next_token();
    let options: HashMap<&str, Value> = HashMap::from([
        ("handle_token", Value::from(token.as_str())),
        ("session_handle_token", Value::from(token.as_str())),
    ]);
    let results = request(bus, &token, || {
        portal
            .call::<_, _, OwnedObjectPath>("CreateSession", &(options,))
            .map_err(describe)
    })?;
    let handle = results
        .get("session_handle")
        .and_then(|v| match inner(v) {
            Value::Str(s) => OwnedObjectPath::try_from(s.as_str()).ok(),
            Value::ObjectPath(p) => Some(OwnedObjectPath::from(p.clone())),
            _ => None,
        })
        .ok_or("the portal made no session")?;

    let shortcuts: Vec<(&str, HashMap<&str, Value>)> = keys
        .iter()
        .map(|&(key, spec)| {
            let description = match key {
                WarningKey::Skip => "Skip the break the warning counts down to",
                WarningKey::Postpone => "Postpone the break the warning counts down to",
            };
            (
                id(key),
                HashMap::from([
                    ("description", Value::from(description)),
                    ("preferred_trigger", Value::from(trigger(spec))),
                ]),
            )
        })
        .collect();
    let token = next_token();
    let options: HashMap<&str, Value> =
        HashMap::from([("handle_token", Value::from(token.as_str()))]);
    let session_path: ObjectPath = handle.as_ref();
    let results = request(bus, &token, || {
        portal
            .call::<_, _, OwnedObjectPath>("BindShortcuts", &(session_path, shortcuts, "", options))
            .map_err(describe)
    })?;
    let triggers = keys
        .iter()
        .filter_map(|&(key, _)| {
            let bound = inner(results.get("shortcuts")?);
            Some((key, trigger_of(bound, id(key))?))
        })
        .collect();
    Ok((handle, triggers))
}

/// the trigger description of the shortcut `id`, in the portal's list of bound shortcuts.
/// None when the shortcut has no trigger
fn trigger_of(bound: &Value, id: &str) -> Option<String> {
    let Value::Array(bound) = bound else {
        return None;
    };
    bound.inner().iter().find_map(|shortcut| {
        let Value::Structure(shortcut) = inner(shortcut) else {
            return None;
        };
        let [Value::Str(name), Value::Dict(properties), ..] = shortcut.fields() else {
            return None;
        };
        if name.as_str() != id {
            return None;
        }
        properties
            .iter()
            .find_map(|(key, value)| match (key, inner(value)) {
                (Value::Str(k), Value::Str(text))
                    if k.as_str() == "trigger_description" && !text.is_empty() =>
                {
                    Some(text.to_string())
                }
                _ => None,
            })
    })
}

/// runs `call`, which starts a portal request with the handle token `token`, and waits for
/// the request's answer
fn request(
    bus: &Connection,
    token: &str,
    call: impl FnOnce() -> Result<OwnedObjectPath, String>,
) -> Result<HashMap<String, OwnedValue>, String> {
    // the request's path is known ahead, so its answer cannot come before omma listens
    let sender = bus
        .unique_name()
        .map(|name| name.trim_start_matches(':').replace('.', "_"))
        .ok_or("no name on the session bus")?;
    let expected = format!("{PATH}/request/{sender}/{token}");
    let answers = |path: &str| {
        Proxy::new(bus, PORTAL, path.to_owned(), REQUEST)
            .and_then(|proxy| proxy.receive_signal("Response"))
            .map_err(|e| e.to_string())
    };
    let mut responses = answers(&expected)?;
    let path = call()?;
    if path.as_str() != expected {
        // an older portal picks its own path
        responses = answers(path.as_str())?;
    }
    let response = responses.next().ok_or("the portal never answered")?;
    let (code, results) = response
        .body()
        .deserialize::<(u32, HashMap<String, OwnedValue>)>()
        .map_err(|e| e.to_string())?;
    match code {
        0 => Ok(results),
        1 => Err(CANCELLED.into()),
        _ => Err("the desktop refused".into()),
    }
}

fn describe(error: zbus::Error) -> String {
    match &error {
        zbus::Error::MethodError(name, ..)
            if name.as_str().ends_with("UnknownMethod")
                || name.as_str().ends_with("UnknownInterface")
                || name.as_str().ends_with("ServiceUnknown") =>
        {
            "this desktop has no global shortcuts portal".into()
        }
        _ => error.to_string(),
    }
}

fn next_token() -> String {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    format!(
        "omma_{}_{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn triggers_name_modifiers_then_an_xkb_key() {
        let t = |spec: &str| trigger(spec.parse().unwrap());
        assert_eq!(t("super+shift+alt+space"), "ALT+SHIFT+LOGO+space");
        assert_eq!(t("ctrl+p"), "CTRL+p");
        assert_eq!(t("ctrl+escape"), "CTRL+Escape");
        assert_eq!(t("ctrl+enter"), "CTRL+Return");
        assert_eq!(t("ctrl+delete"), "CTRL+BackSpace");
        assert_eq!(t("ctrl+;"), "CTRL+semicolon");
        assert_eq!(t("ctrl+/"), "CTRL+slash");
        assert_eq!(t("ctrl+1"), "CTRL+1");
    }

    fn keys(spec: &str) -> Vec<(WarningKey, KeySpec)> {
        vec![(WarningKey::Skip, spec.parse().unwrap())]
    }

    #[test]
    fn a_rebind_waits_until_the_warning_lets_go_of_its_shortcuts() {
        let (tx, rx) = mpsc::channel();
        let mut shortcuts = Shortcuts::with(Some(tx));
        shortcuts.bind(keys("ctrl+s"));
        assert_eq!(rx.try_recv(), Ok(Request::Bind(keys("ctrl+s"))));
        shortcuts.answered(Ok((
            keys("ctrl+s"),
            vec![(WarningKey::Skip, "Ctrl+S".into())],
        )));

        shortcuts.hold();
        shortcuts.bind(keys("ctrl+k"));
        // the open warning keeps the shortcut it shows
        assert!(rx.try_recv().is_err());
        assert_eq!(shortcuts.trigger(WarningKey::Skip), Some("Ctrl+S"));

        shortcuts.release();
        assert_eq!(rx.try_recv(), Ok(Request::Bind(keys("ctrl+k"))));
        assert_eq!(shortcuts.bound, Binding::Pending);
    }

    #[test]
    fn failed_keys_are_asked_for_again_unless_the_user_turned_them_down() {
        let (tx, rx) = mpsc::channel();
        let mut shortcuts = Shortcuts::with(Some(tx));
        shortcuts.bind(keys("ctrl+s"));
        assert_eq!(rx.try_recv(), Ok(Request::Bind(keys("ctrl+s"))));
        shortcuts.answered(Err(Failure::new("no portal")));
        // a config change with the same keys tries again
        shortcuts.bind(keys("ctrl+s"));
        assert_eq!(rx.try_recv(), Ok(Request::Bind(keys("ctrl+s"))));
        shortcuts.answered(Err(Failure::new("no portal")));
        // and so does the end of each warning
        shortcuts.hold();
        shortcuts.release();
        assert_eq!(rx.try_recv(), Ok(Request::Bind(keys("ctrl+s"))));

        shortcuts.answered(Err(Failure {
            why: CANCELLED.into(),
            retry: false,
        }));
        shortcuts.hold();
        shortcuts.release();
        shortcuts.bind(keys("ctrl+s"));
        assert!(rx.try_recv().is_err());
        // other keys are a new question
        shortcuts.bind(keys("ctrl+k"));
        assert_eq!(rx.try_recv(), Ok(Request::Bind(keys("ctrl+k"))));
    }

    #[test]
    fn a_key_with_no_trigger_is_a_problem_until_it_is_pressed() {
        let mut shortcuts = Shortcuts::with(None);
        let asked = vec![
            (WarningKey::Skip, "ctrl+s".parse().unwrap()),
            (WarningKey::Postpone, "ctrl+p".parse().unwrap()),
        ];
        shortcuts.answered(Ok((asked.clone(), Vec::new())));
        let problem = shortcuts.untriggered_problem(&asked).unwrap();
        assert_eq!(
            problem,
            "warning_skip and warning_postpone got no key from the desktop"
        );
        assert!(problem.chars().count() <= crate::app::MENU_CHARS);
        // a desktop that does not describe its triggers still sends the presses
        shortcuts.pressed(WarningKey::Skip);
        assert_eq!(
            shortcuts.untriggered_problem(&asked).as_deref(),
            Some("warning_postpone got no key from the desktop")
        );
        shortcuts.triggers_changed(vec![(WarningKey::Postpone, "Ctrl+P".into())]);
        assert_eq!(shortcuts.untriggered_problem(&asked), None);
    }

    #[test]
    fn a_hint_shows_the_trigger_the_desktop_chose() {
        let mut shortcuts = Shortcuts::with(None);
        let asked = vec![
            (WarningKey::Skip, "ctrl+s".parse().unwrap()),
            (WarningKey::Postpone, "ctrl+p".parse().unwrap()),
        ];
        // the user picked another key for skip, and none for postpone
        shortcuts.answered(Ok((asked, vec![(WarningKey::Skip, "Meta+K".into())])));
        assert_eq!(shortcuts.trigger(WarningKey::Skip), Some("Meta+K"));
        assert!(shortcuts.held(WarningKey::Skip).is_some());
        assert_eq!(shortcuts.trigger(WarningKey::Postpone), None);
        assert_eq!(shortcuts.held(WarningKey::Postpone), None);
    }

    #[test]
    fn queued_requests_come_to_the_latest_keys_and_whether_the_session_was_lost() {
        assert_eq!(coalesce([Request::Lost]), (true, None));
        assert_eq!(
            coalesce([Request::Bind(keys("ctrl+s")), Request::Bind(keys("ctrl+k"))]),
            (false, Some(keys("ctrl+k")))
        );
        assert_eq!(
            coalesce([Request::Bind(keys("ctrl+s")), Request::Lost]),
            (true, Some(keys("ctrl+s")))
        );
    }

    #[test]
    fn changed_triggers_replace_the_hints_of_warnings_to_come() {
        let mut shortcuts = Shortcuts::with(None);
        shortcuts.answered(Ok((
            keys("ctrl+s"),
            vec![(WarningKey::Skip, "Ctrl+S".into())],
        )));
        let changed = triggers(vec![(
            "skip".to_owned(),
            HashMap::from([(
                "trigger_description".to_owned(),
                OwnedValue::try_from(Value::from("Meta+J")).unwrap(),
            )]),
        )]);
        shortcuts.triggers_changed(changed);
        assert_eq!(shortcuts.trigger(WarningKey::Skip), Some("Meta+J"));
        // the user took the trigger away
        shortcuts.triggers_changed(triggers(Vec::new()));
        assert_eq!(shortcuts.trigger(WarningKey::Skip), None);
        assert_eq!(shortcuts.held(WarningKey::Skip), None);
    }

    #[test]
    fn a_trigger_comes_from_the_portal_answer() {
        // a(sa{sv}), as the portal sends it
        let shortcut = |id: &str, trigger: &str| {
            (
                id.to_owned(),
                HashMap::from([(
                    "trigger_description".to_owned(),
                    Value::from(trigger.to_owned()),
                )]),
            )
        };
        let bound = Value::from(vec![shortcut("skip", "Meta+K"), shortcut("postpone", "")]);
        assert_eq!(bound.value_signature().to_string(), "a(sa{sv})");
        assert_eq!(trigger_of(&bound, "skip"), Some("Meta+K".into()));
        assert_eq!(trigger_of(&bound, "postpone"), None);
        assert_eq!(trigger_of(&bound, "other"), None);
    }

    #[test]
    fn values_come_out_of_their_wrapping() {
        let wrapped = Value::Value(Box::new(Value::Value(Box::new(Value::U32(1)))));
        assert_eq!(inner(&wrapped), &Value::U32(1));
    }
}
