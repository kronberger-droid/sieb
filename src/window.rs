//! The Wayland side: a fullscreen overlay that dims the output and catches
//! clicks outside the panel, with the panel itself as a subsurface on top.

use std::error::Error;
use std::io::{self, BufReader};
use std::path::Path;
use std::process::Child;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use smithay_client_toolkit::{
    activation::{ActivationHandler, ActivationState, RequestData},
    compositor::{CompositorHandler, CompositorState, FrameCallbackData, Region},
    data_device_manager::{
        DataDeviceManagerState,
        data_device::{DataDevice, DataDeviceHandler},
        data_offer::{DataOfferHandler, DragOffer},
    },
    delegate_registry,
    output::{OutputHandler, OutputState},
    primary_selection::{
        PrimarySelectionManagerState,
        device::{PrimarySelectionDevice, PrimarySelectionDeviceHandler},
    },
    reexports::{
        calloop::{
            EventLoop, LoopHandle, RegistrationToken, channel,
            ping::{PingSource, make_ping},
            timer::{TimeoutAction, Timer},
        },
        calloop_wayland_source::WaylandSource,
        client::{
            Connection, Dispatch, QueueHandle, delegate_noop,
            globals::registry_queue_init,
            protocol::{
                wl_data_device::WlDataDevice, wl_data_device_manager::DndAction, wl_keyboard,
                wl_output, wl_pointer, wl_seat, wl_shm, wl_subsurface, wl_surface,
            },
        },
        protocols::ext::background_effect::v1::client::{
            ext_background_effect_manager_v1::ExtBackgroundEffectManagerV1,
            ext_background_effect_surface_v1::ExtBackgroundEffectSurfaceV1,
        },
        protocols::wp::{
            cursor_shape::v1::client::wp_cursor_shape_device_v1::{Shape, WpCursorShapeDeviceV1},
            fractional_scale::v1::client::{
                wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
                wp_fractional_scale_v1::{self, WpFractionalScaleV1},
            },
            primary_selection::zv1::client::zwp_primary_selection_device_v1::ZwpPrimarySelectionDeviceV1,
            viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter},
        },
    },
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        Capability, SeatHandler, SeatState,
        keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers, RawModifiers},
        pointer::{
            BTN_LEFT, BTN_MIDDLE, PointerEvent, PointerEventKind, PointerHandler,
            cursor_shape::CursorShapeManager,
        },
    },
    shell::{
        WaylandSurface,
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
    },
    shm::{
        Shm, ShmHandler,
        slot::{Buffer, SlotPool},
    },
    subcompositor::SubcompositorState,
};

use crate::format::{self, Format};
use crate::keys::{self, Binding};
use crate::layout::Layout;
use crate::matcher::{self, Matcher, Print};
use crate::paste;
use crate::picker::{Accept, Picker, Wheel};
use crate::render::{self, Theme, View};
use crate::script::{self, Call, Mode, Retv};
use crate::secret::Secret;
use crate::session::{Done, FirstRow, Session, Shown};
use crate::text::Text;
use nucleo::pattern::CaseMatching;
use smithay_client_toolkit::reexports::calloop::channel::Sender;
use zeroize::Zeroizing;

pub struct Options {
    pub prompt: Option<String>,
    pub case: CaseMatching,
    pub font: String,
    pub layout: Layout,
    pub theme: Theme,
}

/// What fills the list.
pub enum Input {
    /// dmenu mode: rows from stdin, JSON records shown by `field`, and the
    /// pick printed as `print` says.
    Stdin {
        format: Format,
        field: Option<String>,
        print: Print,
    },
    /// Script mode: run a script for each menu, starting with the first.
    /// More than one makes them modes with buttons to switch between.
    Script(Vec<Mode>),
    /// Password mode: no list, the typing shown as dots, and `message` in
    /// the message box. Enter hands back the secret, never as text.
    Secret { message: Option<String> },
    /// Something to read and dismiss, as why sieb could not start: `title`
    /// where the query would be and `text` as rows, wrapped to the panel.
    /// Nothing can be typed or picked; Enter and Escape close it.
    Notice { title: String, text: String },
}

/// Where a left press landed. A click needs press and release on the same.
#[derive(Clone, Copy, PartialEq)]
enum Press {
    Row(usize),
    Button(usize),
}

/// Menu options and script progress, into the event loop.
enum Event {
    /// A menu option from stdin, which has no calls to tie it to.
    Option(String, String),
    /// Stdin is read to its end: every row is in.
    End,
    /// A selection that was asked for with a paste, read off its pipe.
    Paste(Zeroizing<String>),
    Script(script::Event),
}

/// How the window was closed.
pub enum Outcome {
    Cancel,
    /// Print this and exit with this code: 0 for Enter, 10 for Ctrl+Enter.
    Accept(String, u8),
    /// Exit 0 without printing: a script finished its action.
    Quit,
    /// Password mode's Enter. Wiped when dropped.
    Secret(Secret),
    Failed(String),
    /// A script exited with an error before it had a menu up. `stderr` is
    /// the end of what it wrote there, which sieb's own stderr has had
    /// already.
    ScriptFailed {
        reason: String,
        stderr: String,
    },
}

/// Options a script sets for its menu with `\0key\x1fvalue` lines, or
/// JSON input with an object without `text`.
#[derive(Default)]
struct Menu {
    prompt: Option<String>,
    /// Text above the list, wrapped to the panel's width.
    message: Option<String>,
    /// Rank to select, once the row is there.
    new_selection: Option<u32>,
    /// Typed text that matches nothing cannot be submitted.
    no_custom: bool,
    /// Keep the query when this menu replaces the previous one.
    keep_filter: bool,
    /// Typing marks matching rows instead of filtering, and Enter with
    /// text typed submits the text.
    no_filter: bool,
    /// The script completes the query while the user types; Tab puts a
    /// completion in.
    complete: bool,
    /// Handed to the next call as `ROFI_DATA`.
    data: Option<String>,
    /// sieb's own: the keys that send `kb-custom-2` and up.
    custom_keys: Vec<Binding>,
    /// sieb's own: rows in the list, for a menu shorter or longer than the
    /// theme's `lines`.
    lines: Option<u32>,
}

impl Menu {
    /// Whether `key` is an option sieb knows here. Only the ones in
    /// [`format::MENU_OPTIONS`] count, the list that also decides what JSON
    /// input sets options, so a key missing there fails in both formats
    /// alike; a test holds every listed key to an arm here.
    fn set(&mut self, key: &str, value: String) -> bool {
        if !format::MENU_OPTIONS.contains(&key) {
            return false;
        }
        match key {
            "prompt" => self.prompt = Some(value),
            "message" => self.message = Some(value),
            "new-selection" => self.new_selection = value.parse().ok(),
            "no-custom" => self.no_custom = value == "true",
            "keep-filter" => self.keep_filter = value == "true",
            "no-filter" => self.no_filter = value == "true",
            "complete" => self.complete = value == "true",
            "data" => self.data = Some(value),
            "custom-keys" => self.custom_keys = keys::parse_list(&value),
            // Not 0: a script's menu always has its list.
            "lines" => self.lines = value.parse().ok().filter(|&lines| lines > 0),
            // markup-rows is applied while reading rows (format::feed).
            // urgent, active, use-hot-keys, keep-selection, delim, theme:
            // not yet.
            _ => return false,
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_takes_every_json_option() {
        // `sieb` marks JSON output, `markup-rows` applies while reading.
        for key in crate::format::MENU_OPTIONS {
            let known = Menu::default().set(key, "true".into());
            assert!(known || ["sieb", "markup-rows"].contains(key), "{key}");
        }
    }

    #[test]
    fn menu_lines_have_to_be_a_count() {
        let mut menu = Menu::default();
        menu.set("lines", "2".into());
        assert_eq!(menu.lines, Some(2));
        // The theme's stay for what is no number of rows.
        for value in ["0", "-1", "two"] {
            menu.set("lines", value.into());
            assert_eq!(menu.lines, None, "{value}");
        }
    }

    /// Wraps with every character one unit wide.
    fn wrapped(message: Option<&str>, room: f32) -> Vec<String> {
        Wrapped::new(message, room, |line| line.chars().count() as f32).lines
    }

    #[test]
    fn message_wraps_into_its_box() {
        assert!(wrapped(None, 10.0).is_empty());
        assert_eq!(wrapped(Some(""), 10.0), [""]);
        assert_eq!(wrapped(Some("fits"), 10.0), ["fits"]);
        assert_eq!(
            wrapped(Some("Enter: type  Alt+s: sync"), 12.0),
            ["Enter: type", "Alt+s: sync"]
        );
    }

    #[test]
    fn message_keeps_what_is_past_its_last_line() {
        let lines = wrapped(Some("a b c d e f"), 1.0);
        assert_eq!(lines, ["a", "b", "c", "d e f"]);
        // Its spacing stays, on the lines that are not cut.
        assert_eq!(wrapped(Some("a: b    c: d"), 12.0), ["a: b    c: d"]);
    }

    #[test]
    fn message_box_shows_completions_then_their_note_then_the_menu() {
        let wrapped = Wrapped::new(Some("Enter: copy"), 20.0, |line| line.len() as f32);
        let mut completions = Completions::default();
        assert_eq!(message(&wrapped, &completions), (vec!["Enter: copy"], None));
        assert!(!completions.shown());

        completions.note = Some("unknown unit".into());
        assert_eq!(
            message(&wrapped, &completions),
            (vec!["unknown unit"], None)
        );
        assert!(completions.shown());

        completions.items = vec![script::Completion {
            label: "3 m".into(),
            query: "3 m".into(),
        }];
        completions.labels = "3 m".into();
        completions.marks.push(0..3);
        assert_eq!(message(&wrapped, &completions), (vec!["3 m"], Some(0..3)));

        // A new query drops both, and the menu's message is back.
        completions.forget();
        assert_eq!(message(&wrapped, &completions), (vec!["Enter: copy"], None));
    }
}

/// The menu of a call that is not shown yet: the rows printed so far and
/// the options set for them. [`Session`] decides when it goes up.
struct Incoming {
    matcher: Matcher,
    menu: Menu,
    /// The call set an option of its menu, which makes a first call
    /// without rows a menu with an empty list rather than nothing.
    options: bool,
}

impl Incoming {
    /// Whether the row this menu wants selected has been printed. Ticks
    /// the matcher, which is not on screen and so not ticked otherwise.
    fn has_wanted_row(&mut self) -> bool {
        self.matcher.tick(0);
        let rows = self.matcher.counts().1;
        self.menu.new_selection.is_none_or(|rank| rank < rows)
    }
}

/// What password mode shows for each typed character.
const DOT: &str = "\u{2022}";

/// What password mode shows in place of the dots while another surface has
/// the keyboard, so the password is not typed blind into it.
const NO_FOCUS: &str = "no keyboard: typing goes elsewhere";

/// The message box's lines: completions while there are any, so they show
/// where the script's own words would be, else the note their call left on
/// the query, else the menu's message. With completions, also the span of
/// the one Tab puts in next. Fields rather than the app, so drawing can
/// hold it while the matcher lends out rows.
fn message<'a>(
    wrapped: &'a Wrapped,
    completions: &'a Completions,
) -> (Vec<&'a str>, Option<std::ops::Range<usize>>) {
    if !completions.items.is_empty() {
        let next = completions.marks.get(completions.next).cloned();
        (vec![&completions.labels], next)
    } else if let Some(note) = &completions.note {
        (vec![note], None)
    } else {
        (wrapped.lines.iter().map(String::as_str).collect(), None)
    }
}

/// The most lines a message box grows to. What is left over stays on the
/// last one, which ends in an ellipsis.
const MESSAGE_LINES: usize = 4;

/// A menu's message as its box shows it, kept so it is wrapped once
/// rather than with every frame.
#[derive(Default)]
struct Wrapped {
    /// The message the lines were made from.
    from: Option<String>,
    lines: Vec<String>,
}

impl Wrapped {
    /// `message` in lines no wider than `room` as `measure` sees them.
    fn new(message: Option<&str>, room: f32, measure: impl FnMut(&str) -> f32) -> Self {
        let mut lines = message.map_or_else(Vec::new, |message| {
            crate::text::wrap_spaced(message, room, measure)
        });
        if lines.len() > MESSAGE_LINES {
            let rest = lines.split_off(MESSAGE_LINES - 1).join(" ");
            lines.push(rest);
        }
        // An empty message still has its box.
        if message.is_some() && lines.is_empty() {
            lines.push(String::new());
        }
        Self {
            from: message.map(str::to_owned),
            lines,
        }
    }
}

/// How long typing pauses before the script is asked for completions, so a
/// word typed in one go costs one call.
const COMPLETE_AFTER: Duration = Duration::from_millis(150);

/// How long a menu that asks for a selection waits for that row before it
/// is shown without it. Long enough for a script that prints its rows in
/// one go, short enough that a slow one does not look stuck.
const HOLD: Duration = Duration::from_millis(150);

/// How long the panel waits for a script's first menu before it opens
/// empty. The backdrop is up meanwhile and has the keyboard, so nothing
/// typed is lost; past this, an empty panel says sieb is there.
const OPEN_AFTER: Duration = Duration::from_millis(150);

/// How long a script may work before the panel marks it. Most answer well
/// inside this, and a mark that flashes with every pick is worse than none.
const BUSY_AFTER: Duration = Duration::from_millis(150);

/// The most rows a notice shows at once. A longer one scrolls.
const NOTICE_LINES: u32 = 12;

/// Completions of the query, for a menu with the `complete` option.
#[derive(Default)]
struct Completions {
    /// Bumped by every edit of the query; an answer for an older one is
    /// dropped.
    generation: u32,
    /// The pause timer, while it runs.
    timer: Option<RegistrationToken>,
    items: Vec<script::Completion>,
    /// The labels as the message box shows them, joined once on arrival,
    /// and where in it each one is, to mark the one Tab puts in next.
    labels: String,
    marks: Vec<std::ops::Range<usize>>,
    /// The `message` of the call that answered: a note on the query, one
    /// line, shown while there is nothing to complete it with.
    note: Option<String>,
    /// The one the next Tab puts in. Repeated Tabs cycle, since putting one
    /// in does not ask again.
    next: usize,
    /// Tab put one in and nothing was typed since, so Enter accepts it
    /// rather than submitting the query.
    cycling: bool,
    /// The script asked last, killed once its answer is in or no longer
    /// wanted, so a slow one does not pile up behind fast typing.
    child: Option<Child>,
}

impl Completions {
    /// Drops the shown ones and any answer still on its way.
    fn forget(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.items.clear();
        self.note = None;
        self.next = 0;
        self.cycling = false;
        self.reap();
    }

    /// Whether the message box is theirs: for completions or for the note.
    fn shown(&self) -> bool {
        !self.items.is_empty() || self.note.is_some()
    }

    fn reap(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

struct ScriptState {
    modes: Vec<Mode>,
    /// The mode whose script runs.
    active: usize,
    events: Sender<Event>,
    case: CaseMatching,
    notify: Arc<dyn Fn() + Send + Sync>,
    /// Which call is on screen and which is on its way in.
    session: Session<Incoming>,
    /// The call started last, stopped when the next one replaces it.
    running: Option<script::Running>,
    /// When the script side last went from idle to having work.
    since: Instant,
}

/// Wakes the event loop when the matcher has new results.
pub struct Wake {
    pending: Arc<AtomicBool>,
    source: PingSource,
    notify: Arc<dyn Fn() + Send + Sync>,
}

/// The notify callback for [`Matcher::new`] and the event source it wakes.
///
/// nucleo calls notify for every pushed line, so a plain ping would cost one
/// eventfd write per input line. The flag collapses those into one wakeup
/// until the UI has picked the results up.
pub fn wake() -> io::Result<Wake> {
    let (ping, source) = make_ping()?;
    let pending = Arc::new(AtomicBool::new(false));
    let flag = pending.clone();
    let notify = Arc::new(move || {
        if !flag.swap(true, Ordering::AcqRel) {
            ping.ping();
        }
    });
    Ok(Wake {
        pending,
        source,
        notify,
    })
}

pub fn run(mut options: Options, input: Input, wake: Wake) -> Result<Outcome, Box<dyn Error>> {
    // fontconfig is what the first frame waits for longest, and it needs
    // nothing from the compositor: it starts first and runs alongside
    // everything up to the first configure.
    let font = options.font.clone();
    let text = std::thread::spawn(move || Text::load(&font).map_err(|err| err.to_string()));

    // Input starts streaming right after, so it arrives while fonts load
    // and the window maps.
    let (events, event_channel) = channel::channel();
    let pasted = events.clone();
    let mut script = None;
    let mut secret = None;
    let mut notice = None;
    let mut menu = Menu::default();
    let mut print = Print::Text;
    let mut matcher = match input {
        Input::Stdin {
            format,
            field,
            print: how,
        } => {
            print = how;
            let matcher = Matcher::new(options.case, wake.notify.clone());
            // Read errors just end the list; there is no one to report
            // them to mid-pick.
            let ended = events.clone();
            let _ = matcher::spawn_reader(
                BufReader::new(io::stdin()),
                matcher.injector(),
                format,
                field,
                move |key, value| {
                    let _ = events.send(Event::Option(key, value));
                },
                move || {
                    let _ = ended.send(Event::End);
                },
            );
            matcher
        }
        Input::Script(modes) => {
            let mut state = ScriptState {
                modes,
                active: 0,
                events,
                case: options.case,
                notify: wake.notify.clone(),
                session: Session::default(),
                running: None,
                since: Instant::now(),
            };
            // No token: the first menu launches nothing. A script that
            // cannot start is the caller's to report, like one that fails.
            if let Err(err) = state.start(Call::initial()) {
                return Ok(Outcome::Failed(err));
            }
            script = Some(state);
            // Shown until the first menu arrives.
            Matcher::new(options.case, wake.notify.clone())
        }
        Input::Secret { message } => {
            // Whatever the theme says: there is nothing to list or count.
            options.layout.lines = 0;
            options.theme.counter = false;
            menu.message = message;
            secret = Some(Secret::new());
            // Stays empty, so rows and clicks on them have nothing to hit.
            Matcher::new(options.case, wake.notify.clone())
        }
        Input::Notice { title, text } => {
            // The rows are not a list to count or scroll through.
            options.theme.counter = false;
            options.theme.scrollbar = false;
            notice = Some((title, text));
            // Filled once the font is there to wrap the text with.
            Matcher::new(options.case, wake.notify.clone())
        }
    };
    let conn = Connection::connect_to_env()?;
    let (globals, event_queue) = registry_queue_init(&conn)?;
    let qh = event_queue.handle();
    let mut event_loop: EventLoop<App> = EventLoop::try_new()?;

    let compositor = CompositorState::bind(&globals, &qh)?;
    let subcompositor =
        SubcompositorState::bind(compositor.wl_compositor().clone(), &globals, &qh)?;
    let layer_shell = LayerShell::bind(&globals, &qh)?;
    let shm = Shm::bind(&globals, &qh)?;
    let viewporter: WpViewporter = globals.bind(&qh, 1..=1, ())?;
    // Optional: without it we fall back to the integer scale.
    let fractional_manager: Option<WpFractionalScaleManagerV1> = globals.bind(&qh, 1..=1, ()).ok();
    // Optional too: without it, launched apps open the way they always did.
    let activation = ActivationState::bind(&globals, &qh).ok();
    // Optional as well: without them there is nothing to paste from.
    let clipboards = DataDeviceManagerState::bind(&globals, &qh).ok();
    let primaries = PrimarySelectionManagerState::bind(&globals, &qh).ok();

    // The backdrop covers the whole output, bars included, and takes the
    // keyboard. Every click outside the panel lands on it.
    let backdrop = compositor.create_surface(&qh);
    let layer = layer_shell.create_layer_surface(&qh, backdrop, Layer::Overlay, Some("sieb"), None);
    layer.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
    layer.set_exclusive_zone(-1);
    layer.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
    let backdrop_viewport = viewporter.get_viewport(layer.wl_surface(), &qh, ());
    // Requested on the backdrop, since the panel always shares its output.
    let fractional = fractional_manager
        .as_ref()
        .map(|m| m.get_fractional_scale(layer.wl_surface(), &qh, ()));

    // Optional as well, and only asked for by a theme that wants blur. It
    // goes on the backdrop: the panel is a subsurface, and compositors
    // take a background effect on the surface with the role.
    let background_effect = options
        .theme
        .blur
        .then(|| globals.bind::<ExtBackgroundEffectManagerV1, _, _>(&qh, 1..=1, ()))
        .and_then(Result::ok)
        .map(|manager| manager.get_background_effect(layer.wl_surface(), &qh, ()));

    let (panel_subsurface, panel) =
        subcompositor.create_subsurface(layer.wl_surface().clone(), &qh);
    let panel_viewport = viewporter.get_viewport(&panel, &qh, ());

    // Initial commit without a buffer: the compositor answers with a
    // configure carrying the output size, and the first frame follows that.
    layer.commit();

    let mut text = text.join().expect("font thread panicked")?;
    // A notice's rows are its text, wrapped to the room a row has, which
    // takes the font to measure.
    let notice = notice.map(|(title, body)| {
        let layout = &mut options.layout;
        let room = layout.width - 2.0 * (layout.padding + layout.row_padding);
        // Measured at scale 1. Glyphs at another scale may come out a hair
        // wider, so the lines are kept a little short of the room.
        let lines = text.wrap(layout.font_size, room * 0.98, &body);
        layout.lines = (lines.len() as u32).clamp(1, NOTICE_LINES);
        let injector = matcher.injector();
        for (index, line) in lines.into_iter().enumerate() {
            let mut row = format::Row::plain(line);
            row.selectable = false;
            matcher::push(&injector, index as u32, row);
        }
        // Ranked before the first frame, so the panel opens with its text.
        matcher.settle(Duration::from_millis(50));
        title
    });

    let (pw, ph) = options.layout.size();
    // Room for two buffers at scale 2 before the pool has to grow.
    let pool = SlotPool::new(pw as usize * ph as usize * 4 * 8, &shm)?;
    let mut app = App {
        registry: RegistryState::new(&globals),
        seats: SeatState::new(&globals, &qh),
        outputs: OutputState::new(&globals, &qh),
        shm,
        pool,
        loop_handle: event_loop.handle(),
        qh: qh.clone(),
        cursor_shapes: CursorShapeManager::bind(&globals, &qh).ok(),
        activation,
        clipboards,
        primaries,
        clipboard: None,
        primary: None,
        pasted,

        layer,
        backdrop_viewport,
        backdrop_buffer: None,
        panel,
        panel_subsurface,
        panel_viewport,
        panel_buffer: None,
        fractional,
        compositor,
        background_effect,
        blurred: None,

        picker: Picker::new(options.layout.lines),
        script,
        secret,
        notice,
        warned: Vec::new(),
        menu,
        wrapped: Wrapped::default(),
        print,
        wheel: Wheel::default(),
        hovered: None,
        pointer_at: None,
        press: None,
        options,
        matcher,
        text,
        frame_pending: false,
        dirty: false,

        size: None,
        scale: 1.0,
        seat: None,
        serial: 0,
        keyboard: None,
        released: Vec::new(),
        pointer: None,
        shape_device: None,
        modifiers: Modifiers::default(),
        focused: false,
        outcome: None,
        completions: Completions::default(),
    };

    let pending = wake.pending;
    event_loop
        .handle()
        .insert_source(wake.source, move |(), _, app: &mut App| {
            // Clear before ticking, so results landing during the tick ping
            // again instead of getting lost.
            pending.store(false, Ordering::Release);
            app.refresh();
        })
        .map_err(|err| err.error)?;
    event_loop
        .handle()
        .insert_source(event_channel, |event, _, app: &mut App| {
            if let channel::Event::Msg(event) = event {
                app.event(event);
            }
        })
        .map_err(|err| err.error)?;
    WaylandSource::new(conn, event_queue).insert(event_loop.handle())?;
    if app.opening() {
        let timer = Timer::from_duration(OPEN_AFTER);
        event_loop
            .handle()
            .insert_source(timer, |_, _, app| {
                app.open();
                TimeoutAction::Drop
            })
            .map_err(|err| err.error)?;
    }
    while app.outcome.is_none() {
        event_loop.dispatch(None, &mut app)?;
    }
    Ok(app.outcome.take().expect("loop exits with an outcome"))
}

struct App {
    registry: RegistryState,
    seats: SeatState,
    outputs: OutputState,
    shm: Shm,
    pool: SlotPool,
    loop_handle: LoopHandle<'static, App>,
    qh: QueueHandle<App>,
    cursor_shapes: Option<CursorShapeManager>,
    activation: Option<ActivationState>,
    clipboards: Option<DataDeviceManagerState>,
    primaries: Option<PrimarySelectionManagerState>,
    /// The keyboard seat's clipboard and primary selection, to paste from.
    /// sctk keeps the offer current in each; sieb only asks at a paste.
    clipboard: Option<DataDevice>,
    primary: Option<PrimarySelectionDevice>,
    /// Where a selection goes once it is read: back into the event loop.
    pasted: Sender<Event>,

    layer: LayerSurface,
    backdrop_viewport: WpViewport,
    backdrop_buffer: Option<Buffer>,
    panel: wl_surface::WlSurface,
    panel_subsurface: wl_subsurface::WlSubsurface,
    panel_viewport: WpViewport,
    // Held so the slot stays alive while the compositor may still read it.
    panel_buffer: Option<Buffer>,
    fractional: Option<WpFractionalScaleV1>,
    /// Kept for the regions the blur is described with.
    compositor: CompositorState,
    /// There when the theme asks for blur and the compositor offers it.
    background_effect: Option<ExtBackgroundEffectSurfaceV1>,
    /// The panel rectangle the compositor was last told to blur behind.
    blurred: Option<(i32, i32, u32, u32)>,

    options: Options,
    matcher: Matcher,
    picker: Picker,
    script: Option<ScriptState>,
    /// Password mode's typing, in place of the query.
    secret: Option<Secret>,
    /// A notice's title, in place of the query: see [`Input::Notice`].
    notice: Option<String>,
    /// Menu options a script set that nobody knows, already reported.
    warned: Vec<String>,
    /// Options of the script menu on screen.
    menu: Menu,
    /// Its message, in the lines of the frame on screen.
    wrapped: Wrapped,
    /// dmenu mode: what a pick prints.
    print: Print,
    wheel: Wheel,
    /// Visible row under the pointer, to act only when it changes.
    hovered: Option<usize>,
    /// Last pointer position on the panel.
    pointer_at: Option<(f64, f64)>,
    /// What a left press started on.
    press: Option<Press>,
    text: Text,
    /// A frame callback is outstanding; draw again when it fires.
    frame_pending: bool,
    /// Something changed since the last draw.
    dirty: bool,

    /// Logical output size, known after the first configure.
    size: Option<(u32, u32)>,
    scale: f64,
    /// The seat the keyboard is on, and the serial of its latest key press
    /// or click: what an activation token request has to show.
    seat: Option<wl_seat::WlSeat>,
    serial: u32,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    /// Keyboards that went away: see `remove_capability`.
    released: Vec<wl_keyboard::WlKeyboard>,
    pointer: Option<wl_pointer::WlPointer>,
    shape_device: Option<WpCursorShapeDeviceV1>,
    modifiers: Modifiers,
    /// Between the keyboard's enter and leave. Exclusive interactivity is a
    /// request: with another exclusive overlay up (a picker that was open
    /// when rbw asked for the password) the compositor may keep the
    /// keyboard there, so this starts false until the compositor says so.
    focused: bool,
    outcome: Option<Outcome>,
    completions: Completions,
}

impl App {
    fn set_scale(&mut self, scale: f64) {
        if scale != self.scale {
            self.scale = scale;
            self.redraw();
        }
    }

    /// Forgets the completions of the old query and, for a menu that wants
    /// them, asks for new ones once typing pauses.
    fn schedule_completions(&mut self) {
        let completions = &mut self.completions;
        completions.forget();
        if let Some(timer) = completions.timer.take() {
            self.loop_handle.remove(timer);
        }
        if !self.menu.complete || self.script.is_none() || self.picker.query().is_empty() {
            return;
        }
        // Rescheduling removes this timer, so when it fires its query is
        // still the current one.
        completions.timer = self
            .loop_handle
            .insert_source(Timer::from_duration(COMPLETE_AFTER), |_, _, app| {
                app.completions.timer = None;
                app.ask_completions();
                TimeoutAction::Drop
            })
            .ok();
    }

    fn ask_completions(&mut self) {
        let Some(script) = &self.script else {
            return;
        };
        let query = self.picker.query().to_owned();
        let call = Call {
            retv: Retv::Complete,
            arg: Some(query.clone()),
            query,
            data: self.menu.data.clone(),
            ..Call::initial()
        };
        let events = script.events.clone();
        let generation = self.completions.generation;
        // A script that cannot start already failed its menu call loudly;
        // completions just stay away.
        self.completions.child = script::complete(script.path(), call, generation, move |event| {
            let _ = events.send(Event::Script(event));
        })
        .ok();
    }

    /// Tab with completions up: puts the next one in. The query changes
    /// without asking again, so the next Tab moves on to the one after.
    fn next_completion(&mut self) -> bool {
        let completions = &mut self.completions;
        let Some(item) = completions.items.get(completions.next) else {
            return false;
        };
        let query = item.query.clone();
        completions.next = (completions.next + 1) % completions.items.len();
        completions.cycling = true;
        self.picker.clear();
        self.picker.insert(&query);
        self.apply_query();
        true
    }

    /// Enter while Tab cycles: keeps the completion that is in and closes
    /// the box, as a shell's completion menu does. The next Enter submits.
    /// Nothing asks again until the query is edited.
    fn accept_completion(&mut self) -> bool {
        if !self.completions.cycling {
            return false;
        }
        self.completions.forget();
        self.redraw();
        true
    }

    /// Hands `no-filter` to the matcher, for a new menu or the option
    /// arriving after the menu is up, as dmenu's JSON options do.
    fn apply_filter(&mut self) {
        self.matcher.set_filter(!self.menu.no_filter);
        self.matcher.set_query(self.picker.query());
        self.refresh();
    }

    /// Picks up new matcher results.
    fn refresh(&mut self) {
        // The wake is shared with a menu on its way in.
        self.release();
        let status = self.matcher.tick(0);
        self.picker.clamp(self.matcher.matched());
        if status.changed {
            self.redraw();
        }
    }

    fn query_changed(&mut self) {
        self.schedule_completions();
        self.apply_query();
    }

    fn apply_query(&mut self) {
        self.matcher.set_query(self.picker.query());
        // Starts the worker on the new pattern; results arrive via notify.
        self.refresh();
        self.redraw();
    }

    /// A key held down, repeating. Everything repeats but what answers a
    /// menu: held a moment too long, Enter would go on to answer the menu
    /// its first press brought up, "yes" in a confirmation, and a password
    /// prompt that comes back after a wrong try would be sent empty.
    fn repeat(&mut self, event: KeyEvent) {
        let custom = &self.menu.custom_keys;
        let answers = matches!(event.keysym, Keysym::Return | Keysym::KP_Enter)
            || custom
                .iter()
                .any(|binding| binding.matches(event.keysym, &self.modifiers));
        if !answers {
            self.key(event);
        }
    }

    fn key(&mut self, event: KeyEvent) {
        // Keys after Enter in the same batch would otherwise reach the
        // dmenu path below, which in password mode means drawing them as
        // plain text once the secret is gone.
        if self.outcome.is_some() {
            return;
        }
        if self.secret.is_some() {
            self.secret_key(event);
            return;
        }
        if self.notice.is_some() {
            self.notice_key(event);
            return;
        }
        let ctrl = self.modifiers.ctrl;
        let count = self.matcher.matched();
        // Letters compare both cases, since Caps Lock uppercases the keysym.
        let is =
            |lower: Keysym, upper: Keysym| ctrl && (event.keysym == lower || event.keysym == upper);

        // The menu's own keys come first, since the script asked for them
        // by name. The first is kb-custom-2, Ctrl+Enter being kb-custom-1.
        if let Some(index) = self
            .menu
            .custom_keys
            .iter()
            .position(|binding| binding.matches(event.keysym, &self.modifiers))
        {
            self.pick(Some(index as u8 + 2), false);
            return;
        }
        if let Some(primary) = self.paste_key(&event) {
            self.paste(primary);
            return;
        }

        match event.keysym {
            Keysym::Escape => self.outcome = Some(Outcome::Cancel),
            _ if is(Keysym::c, Keysym::C) || is(Keysym::g, Keysym::G) => {
                self.outcome = Some(Outcome::Cancel)
            }
            Keysym::Return | Keysym::KP_Enter
                if !ctrl && !self.modifiers.shift && self.accept_completion() => {}
            Keysym::Return | Keysym::KP_Enter => {
                self.pick(ctrl.then_some(1), self.modifiers.shift);
            }
            // rofi's mode keys. Before the plain Tab arms, which move.
            Keysym::Tab if ctrl && self.modifiers.shift => self.cycle_mode(-1),
            Keysym::ISO_Left_Tab if ctrl => self.cycle_mode(-1),
            Keysym::Tab if ctrl => self.cycle_mode(1),
            Keysym::Left | Keysym::KP_Left if self.modifiers.shift => self.cycle_mode(-1),
            Keysym::Right | Keysym::KP_Right if self.modifiers.shift => self.cycle_mode(1),
            // The cursor in the query, with a shell's keys for its ends.
            Keysym::Left | Keysym::KP_Left => self.move_cursor(Picker::left),
            Keysym::Right | Keysym::KP_Right => self.move_cursor(Picker::right),
            Keysym::Home | Keysym::KP_Home => self.move_cursor(Picker::home),
            Keysym::End | Keysym::KP_End => self.move_cursor(Picker::end),
            _ if is(Keysym::a, Keysym::A) => self.move_cursor(Picker::home),
            _ if is(Keysym::e, Keysym::E) => self.move_cursor(Picker::end),
            Keysym::Delete | Keysym::KP_Delete => self.edit(Picker::delete),
            Keysym::Tab if self.next_completion() => {}
            Keysym::Up | Keysym::KP_Up | Keysym::ISO_Left_Tab => self.move_by(-1, count),
            Keysym::Down | Keysym::KP_Down | Keysym::Tab => self.move_by(1, count),
            _ if is(Keysym::p, Keysym::P) || is(Keysym::k, Keysym::K) => self.move_by(-1, count),
            _ if is(Keysym::n, Keysym::N) || is(Keysym::j, Keysym::J) => self.move_by(1, count),
            Keysym::Page_Up | Keysym::KP_Page_Up => {
                self.picker.page(-1, count);
                self.redraw();
            }
            Keysym::Page_Down | Keysym::KP_Page_Down => {
                self.picker.page(1, count);
                self.redraw();
            }
            Keysym::BackSpace if ctrl => self.edit(Picker::delete_word),
            Keysym::BackSpace => self.edit(Picker::backspace),
            _ if is(Keysym::w, Keysym::W) => self.edit(Picker::delete_word),
            _ if is(Keysym::u, Keysym::U) => self.edit(Picker::clear),
            // A key held with Ctrl, Alt or Super is a shortcut, bound or
            // not, and never text.
            _ if !ctrl && !self.modifiers.alt && !self.modifiers.logo => {
                if let Some(text) = &event.utf8
                    && self.picker.insert(text)
                {
                    self.query_changed();
                }
            }
            _ => {}
        }
    }

    /// Password mode's keys: typing, deleting, Enter and the ways out.
    /// Nothing moves, since there is nothing to move through.
    fn secret_key(&mut self, event: KeyEvent) {
        let ctrl = self.modifiers.ctrl;
        // Held with any of these, a key is a shortcut and never text.
        let shortcut = ctrl || self.modifiers.alt || self.modifiers.logo;
        if let Some(primary) = self.paste_key(&event) {
            self.paste(primary);
            return;
        }
        let Some(secret) = &mut self.secret else {
            return;
        };
        let is =
            |lower: Keysym, upper: Keysym| ctrl && (event.keysym == lower || event.keysym == upper);
        let changed = match event.keysym {
            Keysym::Escape => {
                self.outcome = Some(Outcome::Cancel);
                return;
            }
            _ if is(Keysym::c, Keysym::C) || is(Keysym::g, Keysym::G) => {
                self.outcome = Some(Outcome::Cancel);
                return;
            }
            Keysym::Return | Keysym::KP_Enter => {
                self.outcome = self.secret.take().map(Outcome::Secret);
                return;
            }
            // Words mean nothing in text you cannot see, so the word
            // deletions clear it all, like Ctrl+U.
            Keysym::BackSpace if ctrl => secret.clear(),
            _ if is(Keysym::w, Keysym::W) || is(Keysym::u, Keysym::U) => secret.clear(),
            Keysym::BackSpace => secret.backspace(),
            // `utf8` is sctk's own String, which we cannot wipe. See
            // `secret` for what that leaves.
            _ if !shortcut => event
                .utf8
                .as_deref()
                .is_some_and(|text| secret.insert(text)),
            _ => false,
        };
        if changed {
            self.redraw();
        }
    }

    /// A notice's keys: the ways out, and moving through text longer than
    /// the panel. Other keys do nothing, so typing meant for the menu that
    /// did not come up cannot dismiss the reason unread.
    fn notice_key(&mut self, event: KeyEvent) {
        let ctrl = self.modifiers.ctrl;
        let count = self.matcher.matched();
        let lines = self.picker.lines() as i64;
        match event.keysym {
            Keysym::Escape | Keysym::Return | Keysym::KP_Enter => {
                self.outcome = Some(Outcome::Cancel);
            }
            Keysym::c | Keysym::C | Keysym::g | Keysym::G if ctrl => {
                self.outcome = Some(Outcome::Cancel);
            }
            // No row is marked, so the selection only serves to scroll:
            // it jumps to the far edge of what is shown and one beyond.
            Keysym::Up | Keysym::KP_Up | Keysym::Page_Up => {
                let top = self.picker.scroll() as i64 - 1;
                self.picker.select(top.max(0) as u32, count);
                self.redraw();
            }
            Keysym::Down | Keysym::KP_Down | Keysym::Page_Down => {
                let bottom = self.picker.scroll() as i64 + lines;
                self.picker.select(bottom.max(0) as u32, count);
                self.redraw();
            }
            _ => {}
        }
    }

    /// The match rank shown in visible row `row`, if that row has one.
    fn rank_at(&self, row: usize) -> Option<u32> {
        let rank = self.picker.scroll() + row as u32;
        (rank < self.matcher.matched()).then_some(rank)
    }

    /// Enter or a custom key on the selection. `typed` submits the query
    /// even when a row matches, as Shift+Enter does.
    fn pick(&mut self, kb: Option<u8>, typed: bool) {
        // Right after typing, the snapshot may still rank the previous
        // query, and Enter would pick from the wrong list.
        self.matcher.settle(Duration::from_millis(150));
        let count = self.matcher.matched();
        self.picker.clamp(count);
        // Unfiltered, the list never empties to say the text is
        // meant as typed, so any text is.
        let typed = typed || (self.menu.no_filter && !self.picker.query().is_empty());
        let accept = self.picker.accept(count, typed);
        self.accept(accept, kb);
    }

    /// Enter or a click: print and exit in dmenu mode, call the script in
    /// script mode. `kb` is rofi's `kb-custom-N`, 1 for Ctrl+Enter, which
    /// tells the script as `ROFI_RETV` 9+N, or the caller through that exit
    /// code, which other action the pick wants.
    fn accept(&mut self, accept: Accept, kb: Option<u8>) {
        // What may be picked at all is the same for stdin and scripts, so
        // it is settled before the two part ways.
        let refused = match accept {
            Accept::Match(rank) => !self
                .matcher
                .get(rank)
                .is_some_and(|entry| entry.row.selectable),
            Accept::Query => self.menu.no_custom,
        };
        if refused {
            return;
        }
        let Some(script) = &mut self.script else {
            let code = kb.map_or(0, |n| 9 + n);
            self.outcome = Some(Outcome::Accept(self.output(accept), code));
            return;
        };
        if !script.session.idle() {
            return;
        }
        let query = self.picker.query();
        let (retv, arg, info) = match accept {
            Accept::Match(rank) => match self.matcher.get(rank) {
                Some(entry) => (
                    Retv::Entry,
                    entry.row.text.as_str(),
                    entry.row.info().map(str::to_owned),
                ),
                None => return,
            },
            Accept::Query => (Retv::Custom, query, None),
        };
        let retv = kb.map_or(retv, Retv::Kb);
        let call = Call {
            retv,
            arg: Some(arg.to_owned()),
            query: query.to_owned(),
            info,
            data: self.menu.data.clone(),
            token: None,
        };
        // Any call may launch something, and only the script knows which.
        // The token comes back in `new_token`, which then starts the call.
        if self.activation.is_some() && self.seat.is_some() {
            self.expect_work();
        }
        let Some(script) = &mut self.script else {
            return;
        };
        if let (Some(activation), Some(seat)) = (&self.activation, &self.seat) {
            script.session.await_token(call);
            activation.request_token(
                &self.qh,
                RequestData {
                    app_id: None,
                    seat_and_serial: Some((seat.clone(), self.serial)),
                    surface: Some(self.layer.wl_surface().clone()),
                    udata: (),
                },
            );
        } else {
            self.start(call);
        }
    }

    /// The script side is about to get something to do. If it is still at
    /// it after [`BUSY_AFTER`], the panel says so; a script that answers
    /// faster never shows the mark.
    fn expect_work(&mut self) {
        let Some(script) = &mut self.script else {
            return;
        };
        // Already at work: the time it started is what counts.
        if !script.session.idle() {
            return;
        }
        script.since = Instant::now();
        let timer = Timer::from_duration(BUSY_AFTER);
        let _ = self.loop_handle.insert_source(timer, |_, _, app| {
            if app.busy() {
                app.redraw();
            }
            TimeoutAction::Drop
        });
    }

    /// A script has been working for long enough to say so: on a pick,
    /// which drops further Enters meanwhile, or on a menu that is slow to
    /// come.
    fn busy(&self) -> bool {
        let script = self.script.as_ref();
        script.is_some_and(|s| !s.session.idle() && s.since.elapsed() >= BUSY_AFTER)
    }

    /// Runs `call`, or ends sieb with the reason it could not.
    fn start(&mut self, call: Call) {
        self.expect_work();
        if let Some(script) = &mut self.script
            && let Err(err) = script.start(call)
        {
            self.outcome = Some(Outcome::Failed(err));
        }
    }

    /// Moves `delta` modes along, wrapping around.
    fn cycle_mode(&mut self, delta: isize) {
        let Some(script) = &self.script else {
            return;
        };
        let n = script.modes.len() as isize;
        self.switch_mode((script.active as isize + delta).rem_euclid(n) as usize);
    }

    /// Shows mode `to`, starting its script afresh. Whatever the mode on
    /// screen was waiting for is dropped.
    fn switch_mode(&mut self, to: usize) {
        let Some(script) = &mut self.script else {
            return;
        };
        if to == script.active || to >= script.modes.len() {
            return;
        }
        script.active = to;
        let call = Call {
            query: self.picker.query().to_owned(),
            ..Call::initial()
        };
        self.start(call);
        // The button follows right away, the list once rows arrive.
        self.redraw();
    }

    /// Puts a call's menu on screen, when the session says it is time.
    fn show(&mut self, shown: Shown<Incoming>) {
        let Incoming { matcher, menu, .. } = shown.menu;
        let keep_query = shown.keep_query || menu.keep_filter;
        self.matcher = matcher;
        self.menu = menu;
        if !keep_query {
            self.picker.clear();
        }
        self.picker.clamp(0);
        // A menu is shown on its first row, with the rest still on their
        // way, so the picker holds the rank until its row is in.
        self.want_selection();
        self.apply_filter();
        // Completions belonged to the old menu, and the query may be new.
        self.schedule_completions();
        self.redraw();
    }

    fn event(&mut self, event: Event) {
        let event = match event {
            Event::Option(key, value) => {
                self.menu.set(&key, value);
                if key == "no-filter" {
                    self.apply_filter();
                }
                self.option_changed(&key);
                self.redraw();
                return;
            }
            Event::End => {
                self.land();
                return;
            }
            Event::Paste(text) => {
                self.insert_pasted(&text);
                return;
            }
            Event::Script(event) => event,
        };
        let Some(script) = &mut self.script else {
            return;
        };
        match event {
            // Options for the call on its way in, or the one on screen.
            script::Event::Mode { call, key, value } => {
                // Once per key: a script prints its options with every menu.
                if !format::is_menu_option(&key) && !self.warned.contains(&key) {
                    eprintln!("sieb: unknown menu option {key:?}");
                    self.warned.push(key.clone());
                }
                if let Some(incoming) = script.session.pending_mut(call) {
                    incoming.options |= incoming.menu.set(&key, value);
                } else if script.session.is_visible(call) {
                    self.menu.set(&key, value);
                    if key == "no-filter" {
                        self.apply_filter();
                    }
                    self.option_changed(&key);
                    self.redraw();
                }
            }
            script::Event::Completions {
                generation,
                items,
                message,
            } => {
                let completions = &mut self.completions;
                if generation == completions.generation {
                    completions.reap();
                    completions.labels.clear();
                    completions.marks.clear();
                    for item in &items {
                        if !completions.labels.is_empty() {
                            completions.labels.push_str("  \u{b7}  ");
                        }
                        let start = completions.labels.len();
                        completions.labels.push_str(&item.label);
                        completions.marks.push(start..completions.labels.len());
                    }
                    completions.items = items;
                    completions.note = message;
                    self.redraw();
                }
            }
            script::Event::FirstRow { call } => {
                let wants_row = |incoming: &Incoming| incoming.menu.new_selection.is_some();
                match script.session.first_row(call, wants_row) {
                    FirstRow::Show(shown) => self.show(shown),
                    FirstRow::Hold => {
                        let timer = Timer::from_duration(HOLD);
                        let _ = self.loop_handle.insert_source(timer, move |_, _, app| {
                            let held = app.script.as_mut();
                            if let Some(shown) = held.and_then(|s| s.session.hold_expired(call)) {
                                app.show(shown);
                            }
                            TimeoutAction::Drop
                        });
                        // The row may have come in with the first one.
                        self.release();
                    }
                    FirstRow::Stale => {}
                }
            }
            script::Event::Done {
                call,
                status,
                rows,
                stderr,
            } => {
                let path = script.path().display().to_string();
                // A script that failed has no menu to show, whatever it set
                // on the way: its first call still ends in the error panel.
                let is_menu = |incoming: &Incoming| incoming.options && status.success();
                let on_screen = match script.session.done(call, is_menu) {
                    Done::Ended => {
                        debug_assert_eq!(rows, 0);
                        self.outcome = Some(if status.success() {
                            Outcome::Quit
                        } else {
                            Outcome::ScriptFailed {
                                reason: format!("{path} exited with {status}"),
                                stderr,
                            }
                        });
                        return;
                    }
                    Done::Show(shown) => {
                        self.show(shown);
                        true
                    }
                    Done::Complete => true,
                    Done::Stale => false,
                };
                if !status.success() {
                    eprintln!("sieb: {path} exited with {status}");
                }
                if on_screen {
                    self.land();
                }
            }
        }
    }

    /// The menu on screen has every row it is going to get: a selection
    /// it asked for past the end takes the last row.
    fn land(&mut self) {
        if self.picker.waiting() {
            // The last rows may not be ranked yet.
            self.matcher.settle(Duration::from_millis(50));
            self.refresh();
            self.picker.land(self.matcher.matched());
            self.redraw();
        }
    }

    /// Shows a held menu once the row it wants selected is in.
    fn release(&mut self) {
        let held = self.script.as_mut();
        if let Some(shown) = held.and_then(|s| s.session.rows(Incoming::has_wanted_row)) {
            self.show(shown);
        }
    }

    /// An option that arrived with its menu already up.
    fn option_changed(&mut self, key: &str) {
        if key == "new-selection" {
            self.want_selection();
            self.refresh();
        }
    }

    /// Hands the menu's `new-selection` to the picker. The rank counts the
    /// menu's rows as printed, which a query has filtered and reordered:
    /// with one typed, the best match stays selected instead.
    fn want_selection(&mut self) {
        let reordered = !self.menu.no_filter && !self.picker.query().is_empty();
        self.picker
            .want(self.menu.new_selection.filter(|_| !reordered));
    }

    fn move_by(&mut self, delta: i64, count: u32) {
        self.picker.move_by(delta, count);
        self.redraw();
    }

    /// Whether `event` is a paste key, and of the primary selection then:
    /// Ctrl+V takes the clipboard, Shift+Insert what is selected, as a
    /// terminal has it.
    fn paste_key(&self, event: &KeyEvent) -> Option<bool> {
        let modifiers = &self.modifiers;
        match event.keysym {
            Keysym::v | Keysym::V if modifiers.ctrl && !modifiers.alt => Some(false),
            Keysym::Insert | Keysym::KP_Insert if modifiers.shift => Some(true),
            _ => None,
        }
    }

    /// Asks for the clipboard, or the primary selection, to put in at the
    /// cursor. The owner writes it to a pipe once this request reaches it,
    /// so a thread reads it and hands it back as [`Event::Paste`]: reading
    /// here would wait on an owner that has not been asked yet.
    fn paste(&mut self, primary: bool) {
        let pipe = if primary {
            let offer = self
                .primary
                .as_ref()
                .and_then(|d| d.data().selection_offer());
            offer.and_then(|offer| {
                let mime = offer.with_mime_types(paste::pick_mime)?;
                offer.receive(mime).ok()
            })
        } else {
            let offer = self
                .clipboard
                .as_ref()
                .and_then(|d| d.data().selection_offer());
            offer.and_then(|offer| {
                let mime = offer.with_mime_types(paste::pick_mime)?;
                offer.receive(mime).ok()
            })
        };
        let Some(pipe) = pipe else {
            return;
        };
        let pasted = self.pasted.clone();
        std::thread::spawn(move || {
            let _ = pasted.send(Event::Paste(paste::read(pipe)));
        });
    }

    /// A selection asked for with [`App::paste`] has arrived.
    fn insert_pasted(&mut self, text: &str) {
        if self.outcome.is_some() || self.notice.is_some() {
            return;
        }
        if let Some(secret) = &mut self.secret {
            if secret.insert(paste::for_secret(text)) {
                self.redraw();
            }
        } else if self.picker.insert(&paste::for_query(text)) {
            self.query_changed();
        }
    }

    /// Moves the cursor in the query, which changes neither the query nor
    /// what it matches.
    fn move_cursor(&mut self, f: fn(&mut Picker) -> bool) {
        if f(&mut self.picker) {
            self.redraw();
        }
    }

    fn edit(&mut self, f: fn(&mut Picker) -> bool) {
        if f(&mut self.picker) {
            self.query_changed();
        }
    }

    fn output(&self, accept: Accept) -> String {
        match accept {
            Accept::Match(rank) => self
                .matcher
                .get(rank)
                .map_or_else(String::new, |entry| self.print.entry(entry)),
            Accept::Query => self.print.query(self.picker.query()),
        }
    }

    /// The row or mode button at surface position (`x`, `y`).
    fn press_at(&self, (x, y): (f64, f64)) -> Option<Press> {
        let layout = self.layout();
        layout
            .row_at(y)
            .map(Press::Row)
            .or_else(|| layout.button_at(x, y).map(Press::Button))
    }

    /// The layout of the frame on screen. Drawing and hit-testing both use
    /// it, so a click always lands where the last frame put things.
    fn layout(&self) -> Layout {
        let theme = self.options.layout;
        let layout = Layout {
            message: self.wrapped.lines.len() as u32,
            buttons: self.script.as_ref().map_or(0, |s| s.modes.len()),
            lines: self.menu.lines.unwrap_or(theme.lines),
            ..theme
        };
        // Completions and their note come and go while typing; in a box of
        // their own they take list rows, so the panel does not jump with
        // every keystroke.
        if self.completions.shown() {
            layout.message_over_list()
        } else {
            layout
        }
    }

    /// Only password mode shows focus, so only it redraws on a change.
    fn set_focused(&mut self, focused: bool) {
        if focused != self.focused {
            self.focused = focused;
            if self.secret.is_some() {
                self.redraw();
            }
        }
    }

    /// Draws now, or once the compositor wants the next frame. Keeps a
    /// fast stdin from rendering more often than the display refreshes.
    fn redraw(&mut self) {
        self.dirty = true;
        if !self.frame_pending {
            self.draw();
        }
    }

    /// [`OPEN_AFTER`] ran out: the panel opens on whatever is there. A menu
    /// held for its selection is left to show itself, within [`HOLD`].
    fn open(&mut self) {
        let script = self.script.as_mut();
        if script.is_some_and(|script| script.session.open_expired()) {
            self.redraw();
        }
    }

    /// A script's first menu is still on its way: the backdrop is up and
    /// the panel is not.
    fn opening(&self) -> bool {
        let script = self.script.as_ref();
        script.is_some_and(|script| script.session.opening())
    }

    /// Draws the panel, unless it still waits for the first menu, and
    /// commits it together with the backdrop.
    fn draw(&mut self) {
        let Some((width, height)) = self.size else {
            return;
        };
        self.dirty = false;
        if !self.opening() {
            self.draw_panel(width, height);
        }

        let backdrop = self.layer.wl_surface();
        if self.backdrop_buffer.is_none() {
            let (buffer, canvas) = self
                .pool
                .create_buffer(1, 1, 4, wl_shm::Format::Argb8888)
                .expect("allocate backdrop buffer");
            render::backdrop(&mut canvas[..4], self.options.theme.colors.backdrop);
            buffer.attach_to(backdrop).expect("attach backdrop buffer");
            backdrop.damage_buffer(0, 0, 1, 1);
            self.backdrop_buffer = Some(buffer);
        }
        self.backdrop_viewport
            .set_destination(width as i32, height as i32);
        // Every draw commits the parent, so that is where the callback goes.
        backdrop.frame(&self.qh, FrameCallbackData(backdrop.clone()));
        self.frame_pending = true;
        // The panel is a synced subsurface, so its own commit only becomes
        // visible here, together with the backdrop. No half-drawn first frame.
        self.layer.commit();
    }

    /// Wraps the menu's message to the room its box has, when it is not
    /// the one wrapped last.
    fn wrap_message(&mut self) {
        let message = self.menu.message.as_deref();
        if self.wrapped.from.as_deref() == message {
            return;
        }
        let layout = &self.options.layout;
        let room = layout.width - 2.0 * (layout.padding + layout.message_padding);
        let size = layout.font_size;
        // Measured at scale 1. Glyphs at another scale may come out a hair
        // wider, so the lines are kept a little short of the room.
        let text = &mut self.text;
        self.wrapped = Wrapped::new(message, room * 0.98, |line| text.width(size, line));
    }

    /// Draws the panel into a fresh buffer and commits it on its
    /// subsurface, centered on an output of `width` by `height`.
    fn draw_panel(&mut self, width: u32, height: u32) {
        self.wrap_message();
        let layout = self.layout();
        let (pw, ph) = layout.size();
        let (pw, ph) = (pw.min(width), ph.min(height));
        // Buffer sizes round half away from zero, as wp_fractional_scale asks.
        let bw = (pw as f64 * self.scale).round() as i32;
        let bh = (ph as f64 * self.scale).round() as i32;

        let (matched, total) = self.matcher.counts();
        self.picker.fit(layout.lines, matched);
        let scroll = self.picker.scroll();
        let busy = self.busy();
        // The bar says what Enter takes, so a row that cannot be picked
        // goes without it: a heading, or the text of a notice. The
        // selection is still there and moves the list along.
        let selected = self.picker.selected();
        let pickable = |entry: &matcher::Entry| entry.row.selectable;
        let selected = (matched > 0 && self.matcher.get(selected).is_some_and(pickable))
            .then(|| (selected - scroll) as usize);
        let (message, message_mark) = message(&self.wrapped, &self.completions);
        let rows = self.matcher.window(scroll, self.picker.lines());
        // Password mode draws a dot per character and never the secret, so
        // it stays out of shaping, glyph caches and the buffer alike.
        let dots = self.secret.as_ref().map(|secret| {
            if self.focused {
                DOT.repeat(secret.len())
            } else {
                NO_FOCUS.to_owned()
            }
        });
        // What stands where the query would be, in a mode without one.
        let shown = dots.as_deref().or(self.notice.as_deref());
        let view = View {
            // As in rofi, a mode's name is its prompt unless it sets one.
            prompt: self
                .menu
                .prompt
                .as_deref()
                .or(self.options.prompt.as_deref())
                .or(self
                    .script
                    .as_ref()
                    .map(|s| s.modes[s.active].label.as_str())),
            message,
            message_mark,
            query: shown.unwrap_or(self.picker.query()),
            // The dots of a password have their cursor at the end.
            cursor: shown.map_or(self.picker.cursor(), str::len),
            caret: self.notice.is_none(),
            busy,
            rows: rows
                .into_iter()
                .map(|(entry, indices)| render::RowView {
                    text: &entry.row.text,
                    styles: entry.row.styles(),
                    indices,
                    // A notice's rows are text to read, not rows to pick.
                    dim: !entry.row.selectable && self.notice.is_none(),
                })
                .collect(),
            selected,
            scroll,
            buttons: self.script.as_ref().map_or_else(Vec::new, |s| {
                s.modes.iter().map(|mode| mode.label.as_str()).collect()
            }),
            active: self.script.as_ref().map_or(0, |s| s.active),
            matched,
            total,
        };

        let (buffer, canvas) = self
            .pool
            .create_buffer(bw, bh, bw * 4, wl_shm::Format::Argb8888)
            .expect("allocate panel buffer");
        // Slots are rounded up to 64 byte alignment, so the canvas can be
        // longer than the buffer it backs.
        let canvas = &mut canvas[..(bw * bh * 4) as usize];
        render::panel(
            canvas,
            bw as u32,
            bh as u32,
            self.scale as f32,
            &layout,
            &self.options.theme,
            &mut self.text,
            &view,
        );
        self.panel_viewport.set_destination(pw as i32, ph as i32);
        buffer.attach_to(&self.panel).expect("attach panel buffer");
        self.panel.damage_buffer(0, 0, bw, bh);
        self.panel.commit();
        self.panel_buffer = Some(buffer);

        // Centered, like a dialog. Applied with the parent's commit.
        let (x, y) = (((width - pw) / 2) as i32, ((height - ph) / 2) as i32);
        self.panel_subsurface.set_position(x, y);
        self.blur_behind(x, y, pw, ph);
    }

    /// Tells the compositor to blur what is behind the panel, when the
    /// panel is somewhere else than last time. The region is in backdrop
    /// coordinates and takes effect with the backdrop's commit, like the
    /// panel's position.
    fn blur_behind(&mut self, x: i32, y: i32, width: u32, height: u32) {
        let Some(effect) = &self.background_effect else {
            return;
        };
        let rect = (x, y, width, height);
        if self.blurred == Some(rect) {
            return;
        }
        let Ok(region) = Region::new(&self.compositor) else {
            return;
        };
        let radius = self.options.theme.radius;
        for (rx, ry, rw, rh) in render::rounded_rows(width as i32, height as i32, radius) {
            region.add(x + rx, y + ry, rw, rh);
        }
        // The compositor copies the region, so it can go right after.
        effect.set_blur_region(Some(region.wl_region()));
        self.blurred = Some(rect);
    }
}

impl ScriptState {
    /// Starts the next call. Its rows go into a fresh matcher that replaces
    /// the visible one when the session says so.
    fn start(&mut self, call: Call) -> Result<(), String> {
        let matcher = Matcher::new(self.case, self.notify.clone());
        let injector = matcher.injector();
        let incoming = Incoming {
            matcher,
            menu: Menu::default(),
            options: false,
        };
        let id = self.session.begin(call.retv, incoming);
        let events = self.events.clone();
        let send = move |event| {
            let _ = events.send(Event::Script(event));
        };
        // The menu of the call before is on its way out, whatever it still
        // has to print.
        if let Some(replaced) = self.running.take() {
            replaced.stop();
        }
        let running = script::spawn(self.path(), call, id, injector, send)
            .map_err(|err| format!("{}: {err}", self.path().display()))?;
        self.running = Some(running);
        Ok(())
    }

    fn path(&self) -> &Path {
        &self.modes[self.active].path
    }
}

impl LayerShellHandler for App {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) {
        self.outcome = Some(Outcome::Cancel);
    }

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _: u32,
    ) {
        let (width, height) = configure.new_size;
        if width == 0 || height == 0 {
            // Anchored to all edges, the compositor has to pick the size.
            // Not getting one is a compositor bug, but don't spin on it.
            self.outcome = Some(Outcome::Cancel);
            return;
        }
        let size = Some((width, height));
        // A configure must be answered with a commit, frame callback or not.
        // The compositor sends a couple more of the same size once the
        // surface maps: those get the commit alone, since the frame on
        // screen is still right.
        if self.size == size && self.backdrop_buffer.is_some() && !self.dirty {
            self.layer.commit();
            return;
        }
        self.size = size;
        self.draw();
    }
}

// sieb only ever asks a device for its current selection, at a paste, so
// none of what the devices report needs acting on. The rest is drag and
// drop, which a panel that takes text from the keyboard has no use for.
impl DataDeviceHandler for App {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlDataDevice,
        _: f64,
        _: f64,
        _: &wl_surface::WlSurface,
    ) {
    }

    fn leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {}

    fn motion(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice, _: f64, _: f64) {}

    fn selection(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {}

    fn drop_performed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {}
}

impl DataOfferHandler for App {
    fn source_actions(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &mut DragOffer,
        _: DndAction,
    ) {
    }

    fn selected_action(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &mut DragOffer,
        _: DndAction,
    ) {
    }
}

impl PrimarySelectionDeviceHandler for App {
    fn selection(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &ZwpPrimarySelectionDeviceV1,
    ) {
    }
}

impl ActivationHandler for App {
    type RequestUdata = ();

    /// The compositor always answers, with a token it may later refuse to
    /// honor, so the waiting call never hangs here.
    fn new_token(&mut self, token: String, _: &RequestData<()>) {
        let Some(script) = &mut self.script else {
            return;
        };
        if let Some(call) = script.session.take_awaiting() {
            self.start(Call {
                token: Some(token),
                ..call
            });
        }
    }
}

impl Dispatch<WpFractionalScaleV1, ()> for App {
    fn event(
        app: &mut Self,
        _: &WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            app.set_scale(scale as f64 / 120.0);
        }
    }
}

delegate_noop!(App: ignore WpViewporter);
delegate_noop!(App: ignore WpViewport);
delegate_noop!(App: ignore WpFractionalScaleManagerV1);
// Its one event lists what the compositor can do. Blur is all there is to
// ask for, and asking a compositor without it changes nothing.
delegate_noop!(App: ignore ExtBackgroundEffectManagerV1);
delegate_noop!(App: ExtBackgroundEffectSurfaceV1);

impl CompositorHandler for App {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        factor: i32,
    ) {
        if self.fractional.is_none() {
            self.set_scale(factor as f64);
        }
    }

    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }

    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {
        self.frame_pending = false;
        if self.dirty {
            self.draw();
        }
    }

    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
}

impl SeatHandler for App {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seats
    }

    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}

    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard && self.keyboard.is_none() {
            self.seat = Some(seat.clone());
            // Selections belong to a seat, and are told to whoever has its
            // keyboard: this is the seat sieb will be typed into from.
            if self.clipboard.is_none() {
                let clipboards = self.clipboards.as_ref();
                self.clipboard = clipboards.map(|m| m.get_data_device(qh, &seat));
                let primaries = self.primaries.as_ref();
                self.primary = primaries.map(|m| m.get_selection_device(qh, &seat));
            }
            // niri's wl_seat predates compositor-side repeat, so sctk drives
            // repeat from a calloop timer and calls back into `key`.
            self.keyboard = self
                .seats
                .get_keyboard_with_repeat(
                    qh,
                    &seat,
                    None,
                    self.loop_handle.clone(),
                    Box::new(|app, _, event| app.repeat(event)),
                )
                .ok();
        }
        if capability == Capability::Pointer
            && self.pointer.is_none()
            && let Ok(pointer) = self.seats.get_pointer(qh, &seat)
        {
            self.shape_device = self
                .cursor_shapes
                .as_ref()
                .map(|m| m.get_shape_device(&pointer, qh));
            self.pointer = Some(pointer);
        }
    }

    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard
            && let Some(keyboard) = self.keyboard.take()
        {
            keyboard.release();
            // Kept until sieb exits, not dropped here. With the last handle
            // gone, the keyboard's data would be dropped when the server
            // confirms the release, which may be while calloop reads from
            // the socket: sctk 0.21 then removes its repeat timer from the
            // loop it is being called by, and calloop panics on the borrow.
            self.released.push(keyboard);
        }
        if capability == Capability::Pointer {
            if let Some(device) = self.shape_device.take() {
                device.destroy();
            }
            if let Some(pointer) = self.pointer.take() {
                pointer.release();
            }
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl KeyboardHandler for App {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
        _: &[u32],
        _: &[Keysym],
    ) {
        self.set_focused(true);
    }

    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
    ) {
        self.set_focused(false);
    }

    fn press_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        serial: u32,
        event: KeyEvent,
    ) {
        self.serial = serial;
        self.key(event);
    }

    fn repeat_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        self.repeat(event);
    }

    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        _: KeyEvent,
    ) {
    }

    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        modifiers: Modifiers,
        _: RawModifiers,
        _: u32,
    ) {
        self.modifiers = modifiers;
    }
}

impl PointerHandler for App {
    fn pointer_frame(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        for event in events {
            match event.kind {
                // The overlay sits under the pointer everywhere, so without
                // this the cursor is whatever the compositor last showed.
                PointerEventKind::Enter { serial } => {
                    if let Some(device) = &self.shape_device {
                        device.set_shape(serial, Shape::Default);
                    }
                    self.pointer_at = Some(event.position);
                }
                // A release always arrives on the surface that got the press
                // (implicit grab), so a release on the backdrop means the
                // press was outside too. Closing on release rather than press
                // keeps the release from reaching whatever is underneath.
                PointerEventKind::Release { .. } if &event.surface == self.layer.wl_surface() => {
                    self.outcome = Some(Outcome::Cancel);
                }
                _ if event.surface != self.panel => {}

                // Hover follows motion only. A panel mapping under a resting
                // pointer also sends a position, and acting on that would
                // silently override the keyboard selection.
                PointerEventKind::Motion { .. } => {
                    // Some compositors send a motion along with the enter of
                    // a surface mapping under a resting pointer. Only a
                    // position that actually changed counts as hovering.
                    if self.pointer_at.replace(event.position) == Some(event.position) {
                        continue;
                    }
                    let row = self.layout().row_at(event.position.1);
                    if row != self.hovered {
                        self.hovered = row;
                        if let Some(rank) = row.and_then(|row| self.rank_at(row)) {
                            let count = self.matcher.matched();
                            self.picker.select(rank, count);
                            self.redraw();
                        }
                    }
                }
                PointerEventKind::Leave { .. } => self.hovered = None,
                // The middle button pastes what is selected, as everywhere.
                PointerEventKind::Press {
                    button: BTN_MIDDLE, ..
                } => self.paste(true),
                PointerEventKind::Press {
                    button: BTN_LEFT,
                    serial,
                    ..
                } => {
                    self.serial = serial;
                    self.press = self.press_at(event.position);
                }
                // Single click accepts. Wayland has no double click, and
                // inventing a threshold would ignore the user's settings.
                PointerEventKind::Release {
                    button: BTN_LEFT, ..
                } => {
                    let press = self.press.take();
                    match self.press_at(event.position) {
                        released if released != press => {}
                        Some(Press::Button(button)) => self.switch_mode(button),
                        // The rank is what the user sees, so no settling:
                        // it comes from the snapshot that was drawn.
                        Some(Press::Row(row)) => {
                            if let Some(rank) = self.rank_at(row) {
                                self.accept(Accept::Match(rank), None);
                            }
                        }
                        None => {}
                    }
                }
                PointerEventKind::Axis { vertical, .. } => {
                    let steps = self.wheel.steps(
                        vertical.value120,
                        vertical.discrete,
                        vertical.absolute,
                        self.options.layout.row() as f64,
                    );
                    if steps != 0 {
                        let count = self.matcher.matched();
                        self.move_by(steps, count);
                    }
                }
                _ => {}
            }
        }
    }
}

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }

    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}

    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}

    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for App {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState, SeatState];
}

delegate_registry!(App);
smithay_client_toolkit::delegate_dispatch2!(App);
