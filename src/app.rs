//! Wayland layer-shell surface, event wiring and redraw scheduling.
//!
//! The bar is strictly event-driven: a redraw is queued by setting `dirty`, and is throttled to
//! the compositor's pace by a frame callback. With nothing happening, no work is done at all.

use anyhow::{Context as _, Result};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, FrameCallbackData},
    delegate_registry,
    error::GlobalError,
    globals::{GlobalData, ProvidesBoundGlobal},
    output::{OutputHandler, OutputState},
    reexports::protocols::xdg::shell::client::{xdg_positioner, xdg_wm_base},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        Capability, SeatHandler, SeatState,
        pointer::{AxisScroll, PointerEvent, PointerEventKind, PointerHandler},
    },
    shell::{
        WaylandSurface,
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
        xdg::{
            XdgPositioner, XdgShell,
            popup::{Popup, PopupConfigure, PopupHandler},
        },
    },
    shm::{Shm, ShmHandler, slot::SlotPool},
};
use wayland_client::{
    Connection, QueueHandle,
    globals::GlobalList,
    protocol::{wl_output, wl_pointer, wl_seat, wl_shm, wl_surface},
};

use crate::collect::{Registry, Which, watch};
use crate::config::{BarLayer, BarWidth, Button, Config, Edge};
use crate::desktop::{self, Desktop, DesktopEvent};
use crate::layout::{self, Frame, Inputs, MenuFrame, PlacedModule};
use crate::render;
use crate::status::{
    ActionTarget, ClickEvent, Control, I3BarProvider, StatusEvent, StatusItem, i3bar,
};
use crate::text::TextRenderer;

mod animation;

use animation::{Autohide, Travels};

/// How the i3bar protocol numbers a wheel notch, which is what click dispatch speaks.
const SCROLL_UP: u32 = 4;
const SCROLL_DOWN: u32 = 5;

/// Linux input button codes, as delivered by `wl_pointer`.
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;

/// How long a command's program runs before the bar says out loud that it is waiting.
///
/// Long enough that the scripts which answer straight away never animate at all, which is
/// what keeps a spinner from costing anything in the ordinary case, and short enough that
/// a slow one is admitted to before it reads as a bar that has hung.
const SPIN_AFTER: std::time::Duration = std::time::Duration::from_millis(400);
/// How long one step of a spinner's turn lasts, and so the only rate at which this bar
/// ever animates.
///
/// Sixteen a second is where the sweep stops reading as a sequence of positions. It is
/// also the whole price of the spinner, since every step is a redraw, which is why it is
/// paid only while a program is actually out and never at idle.
const SPIN_STEP: std::time::Duration = std::time::Duration::from_millis(60);
/// How often a travel on its way is moved along.
///
/// A fold or a wording lasts a fraction of a second and is the only thing on the bar that
/// has to look continuous, so it is stepped at about the rate a screen refreshes rather
/// than at the spinner's. The redraw it asks for is still held back by the frame callback,
/// so a compositor that draws more slowly than this simply drops the steps in between.
const TRAVEL_STEP: std::time::Duration = std::time::Duration::from_millis(16);
/// How long the pointer rests on a row before its submenu opens.
///
/// A small pause keeps a trip down a menu from opening every branch it crosses. This is
/// the same 225 ms convention GTK menus use, and therefore close to what a tray menu in
/// Waybar feels like without bringing GTK into dbar.
const SUBMENU_OPEN_AFTER: std::time::Duration = std::time::Duration::from_millis(225);
/// How long a submenu gets to receive the pointer after it left the menu that opened it.
///
/// Wayland reports the leave of the parent surface before the enter of the child. Keeping
/// the branch briefly gives that enter time to cancel the close, while still dismissing a
/// branch when the pointer really left the menu stack.
const SUBMENU_LEAVE_AFTER: std::time::Duration = std::time::Duration::from_millis(300);

/// What a menu hangs from.
enum Anchor2 {
    /// A tray icon on a bar.
    Bar { bar: usize, x: f32, width: f32 },
    /// A row of a menu that is already open.
    Row { level: usize, id: i32 },
}

/// One menu on screen: the rows it holds and the surface it draws them on.
///
/// A menu is a popup rather than a layer surface of its own, and deliberately: a popup is
/// the only thing on Wayland that comes with a grab, which is what makes a click anywhere
/// else close it. A menu that will not close is worse than no menu at all.
struct OpenMenu {
    /// The tray item this menu belongs to, so a choice can be sent back to it.
    key: String,
    /// The screen the menu stack is hanging from, so it can be taken down with the bar
    /// when that screen goes. Submenus inherit it from the menu that opened them.
    output: wl_output::WlOutput,
    rows: Vec<crate::tray::menu::Row>,
    popup: Popup,
    pool: SlotPool,
    frame: MenuFrame,
    /// Which row the pointer is on.
    hover: Option<usize>,
    /// Whether the pointer is currently on this popup's surface.
    inside: bool,
    /// The row of its parent menu that opened this one; absent for the root menu.
    opened_from: Option<i32>,
    /// The submenu asked for while the pointer sits on a row, until it arrives: the
    /// request which identifies its answer and the row the answer belongs to.
    ///
    /// An application answers when it answers, and the pointer has usually moved on by
    /// then. Without this, a slow reply would open a menu under a row nobody is pointing
    /// at any more.
    awaiting: Option<(u64, i32)>,
    width: u32,
    height: u32,
    scale: i32,
    configured: bool,
    dirty: bool,
}

/// What the submenu hover timer will do if the pointer does not change its mind first.
#[derive(Clone, Copy, Debug)]
enum MenuIntent {
    /// Open `row` below the menu at `level`.
    Open { level: usize, row: i32 },
    /// Close every submenu, leaving the root menu and its grab in place.
    Close,
}

/// One delayed submenu action.
#[derive(Clone, Copy, Debug)]
struct PendingMenuIntent {
    action: MenuIntent,
    due: std::time::Instant,
}

/// Constraint policy for a root menu or a submenu.
fn menu_constraints(submenu: bool) -> xdg_positioner::ConstraintAdjustment {
    let vertical =
        xdg_positioner::ConstraintAdjustment::FlipY | xdg_positioner::ConstraintAdjustment::SlideY;
    match submenu {
        true => {
            xdg_positioner::ConstraintAdjustment::FlipX
                | xdg_positioner::ConstraintAdjustment::SlideX
                | vertical
        }
        false => xdg_positioner::ConstraintAdjustment::SlideX | vertical,
    }
}

/// The enabled submenu currently under the pointer, if there is one.
fn pointed_submenu(rows: &[crate::tray::menu::Row], hover: Option<usize>) -> Option<i32> {
    hover
        .and_then(|row| rows.get(row))
        .filter(|row| row.selectable() && row.submenu)
        .map(|row| row.id)
}

/// Whether opening `row` would only replace the same mapped or in-flight submenu.
fn submenu_is_current(opened_from: Option<i32>, awaiting: Option<(u64, i32)>, row: i32) -> bool {
    opened_from == Some(row) || awaiting.is_some_and(|(_, parent)| parent == row)
}

/// Whether a pointer leave may be the crossing from one popup into another.
fn submenu_leave_needs_grace(level: usize, has_child: bool, awaiting: bool) -> bool {
    level > 0 || has_child || awaiting
}

/// Close every menu deeper than `level`, innermost first.
///
/// The order is the point. The stack holds a menu before anything it opened, and xdg-shell
/// requires a popup to be destroyed before its parent - `not_the_topmost_popup` is the
/// error for getting it wrong, and the answer to a protocol error is a closed connection.
/// Dropping the vector, or truncating it, destroys the outermost first; popping does not.
fn close_below(menus: &mut Vec<OpenMenu>, level: usize) {
    while menus.len() > level {
        menus.pop();
    }
}

/// The bound `xdg_wm_base`, which is all of the xdg shell a menu needs.
#[derive(Clone)]
struct WmBase(xdg_wm_base::XdgWmBase);

// The positioner asks for one version of the global and the popup for another, and both
// are the same object either way.
impl ProvidesBoundGlobal<xdg_wm_base::XdgWmBase, 6> for WmBase {
    fn bound_global(&self) -> Result<xdg_wm_base::XdgWmBase, GlobalError> {
        Ok(self.0.clone())
    }
}

impl ProvidesBoundGlobal<xdg_wm_base::XdgWmBase, 5> for WmBase {
    fn bound_global(&self) -> Result<xdg_wm_base::XdgWmBase, GlobalError> {
        Ok(self.0.clone())
    }
}

/// One bar: a layer surface on one screen, and what belongs to that surface rather than to
/// what is drawn on it.
///
/// Everything the bar shows is the app's and is shared by every screen; a bar keeps only
/// its own geometry, the frame it last laid out and where the pointer is over it.
struct Bar {
    output: wl_output::WlOutput,
    /// What the compositor calls this screen - "DP-1" - once it has said. Sway names its
    /// outputs the same way, which is how a bar knows which workspaces are its own.
    name: Option<String>,
    layer: LayerSurface,
    pool: SlotPool,
    /// The clip mask for this surface, which is the one thing the renderer keeps per screen.
    clip: render::Clip,
    frame: Frame,

    /// Surface size in logical pixels.
    width: u32,
    height: u32,
    scale: i32,
    /// The width asked of the compositor, or `None` while the bar stretches between the
    /// screen's sides. Kept so a screen change that leaves it alone commits nothing.
    span: Option<u32>,

    /// Pointer position in surface coordinates, while it is over this bar.
    pointer_at: Option<(f32, f32)>,
    /// Scrolling not yet worth a step, in steps.
    ///
    /// A wheel notch and a finger on a touchpad both arrive as a stream of small amounts,
    /// and acting on each one turns a flick of the wrist into thirty adjustments. What is
    /// left over is carried to the next event so slow scrolling still gets there.
    scrolled: f64,
    configured: bool,
    dirty: bool,
    frame_pending: bool,
    /// The size and scale of the last buffer actually put on screen, when there is one.
    ///
    /// A redraw whose frame paints the same as the one already up has nothing to send, and
    /// this is what says so safely: the first draw, and the first after a resize or a
    /// scale change, has to commit whatever the frame looks like.
    presented: Option<(u32, u32, i32)>,
    /// Whether this bar is out of sight and when it goes, for a config that hides it.
    autohide: Option<Autohide>,
}

impl Bar {
    /// Put a bar on one screen.
    ///
    /// The surface is bound to that output rather than left to the compositor's choice, so
    /// two bars cannot end up on the same screen with nothing on the other.
    fn new(
        app: &App,
        qh: &QueueHandle<App>,
        output: wl_output::WlOutput,
        name: Option<String>,
        width: u32,
        scale: i32,
        span: Option<u32>,
    ) -> Result<Bar> {
        let cfg = &app.config.bar;
        let stack = match cfg.layer {
            BarLayer::Background => Layer::Background,
            BarLayer::Bottom => Layer::Bottom,
            BarLayer::Top => Layer::Top,
            BarLayer::Overlay => Layer::Overlay,
        };

        let surface = app.compositor.create_surface(qh);
        let layer =
            app.layer_shell
                .create_layer_surface(qh, surface, stack, Some("dbar"), Some(&output));

        let autohide = cfg.autohide.map(Autohide::new);
        place(
            &layer,
            cfg,
            span,
            autohide.as_ref().is_some_and(Autohide::hidden),
        );
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        // The compositor counts the margin against the edge in on its own; the one across
        // the bar, facing the windows, is only kept clear if it is asked for here.
        layer.set_exclusive_zone(if cfg.exclusive {
            cfg.height as i32 + cfg.edge_margins().1
        } else {
            0
        });
        // The first commit must carry no buffer; the compositor answers with a configure.
        layer.commit();

        // Only a starting size: the pool grows itself when a buffer does not fit, so a
        // guess costs a resize at worst and an exactly-sized screen costs nothing.
        let bytes = (width as usize * scale.max(1) as usize).max(1)
            * cfg.height as usize
            * scale.max(1) as usize
            * 4;
        let pool = SlotPool::new(bytes, &app.shm).context("creating the shm pool")?;

        Ok(Bar {
            output,
            name,
            layer,
            pool,
            clip: render::Clip::default(),
            frame: Frame::default(),
            width: 0,
            height: cfg.height,
            scale: scale.max(1),
            span,
            pointer_at: None,
            scrolled: 0.0,
            configured: false,
            dirty: true,
            frame_pending: false,
            presented: None,
            autohide,
        })
    }

    fn hidden(&self) -> bool {
        self.autohide.as_ref().is_some_and(Autohide::hidden)
    }
}

/// How tall a hidden bar is: enough for the pointer to land on at the screen's edge, and
/// nothing to see, since what it draws is transparent.
const HIDDEN_HEIGHT: u32 = 1;

/// Where a bar sits in a surface that also holds `reach` pixels of its margin: the offset
/// from the surface's top, and the bar's own height.
///
/// The margin is the band nearest the edge, so it comes first on a top bar and last on a
/// bottom one.
fn inset(position: Edge, reach: u32, surface_height: u32) -> (u32, u32) {
    let height = surface_height.saturating_sub(reach);
    match position {
        Edge::Top => (surface_height - height, height),
        Edge::Bottom => (0, height),
    }
}

/// How wide a bar's surface is asked to be on a screen, or `None` to stretch it between the
/// screen's sides.
///
/// A share of a screen whose size is not known yet stretches until the size arrives, and
/// `update_output` narrows it then.
fn span_on(cfg: &crate::config::Bar, screen: Option<(i32, i32)>) -> Option<u32> {
    let width = cfg.width?;
    match (width, screen) {
        (_, Some((w, _))) if w > 0 => Some(width.on(w.unsigned_abs(), cfg.margin)),
        (BarWidth::Pixels(pixels), _) => Some(pixels),
        (BarWidth::Share(_), _) => None,
    }
}

/// Anchor a bar to its edge, and to both sides as well when it is to stretch between them.
///
/// A surface anchored to one edge alone is centred along it by the compositor, which is
/// what puts a bar with a width in the middle of the screen.
///
/// A hiding bar never stands off its edge. Hidden, it keeps its width but is a strip against
/// the edge itself; out, its margin towards the edge is a transparent band inside its own
/// surface. Either way the pointer pushed to the edge is over the bar, rather than in a gap
/// that would count as having left it.
fn place(layer: &LayerSurface, cfg: &crate::config::Bar, span: Option<u32>, hidden: bool) {
    let edge = match cfg.position {
        Edge::Top => Anchor::TOP,
        Edge::Bottom => Anchor::BOTTOM,
    };
    let (near, far) = cfg.edge_margins();
    let (height, near) = match (hidden, cfg.autohide) {
        (true, _) => (HIDDEN_HEIGHT, 0),
        (false, Some(_)) => (cfg.height + near.max(0) as u32, 0),
        (false, None) => (cfg.height, near),
    };
    let (left, right) = (cfg.margin.left, cfg.margin.right);
    match cfg.position {
        Edge::Top => layer.set_margin(near, right, far, left),
        Edge::Bottom => layer.set_margin(far, right, near, left),
    }
    match span {
        Some(width) => {
            layer.set_anchor(edge);
            layer.set_size(width, height);
        }
        None => {
            layer.set_anchor(edge | Anchor::LEFT | Anchor::RIGHT);
            // A zero width lets the compositor stretch us between the left and right anchors.
            layer.set_size(0, height);
        }
    }
}

/// Drop what was being kept for a module or group that a re-read config no longer has.
///
/// Everything a module keeps between frames is held by its name, so a module still in the
/// file keeps what it was doing and one that is gone takes its state with it. A renamed
/// module is a new module here, and starts open, unfolded and on its first page.
fn forget_missing(
    config: &Config,
    alt: &mut std::collections::HashMap<String, usize>,
    pages: &mut std::collections::HashMap<String, usize>,
    collapsed: &mut std::collections::HashSet<String>,
    collapsed_groups: &mut std::collections::HashSet<String>,
) {
    let modules: std::collections::HashSet<&str> =
        config.modules().map(|m| m.name.as_str()).collect();
    let groups: std::collections::HashSet<&str> = config
        .positions
        .iter()
        .flat_map(|p| &p.groups)
        .map(|g| g.name.as_str())
        .collect();
    alt.retain(|name, _| modules.contains(name.as_str()));
    pages.retain(|name, _| modules.contains(name.as_str()));
    collapsed.retain(|name| modules.contains(name.as_str()));
    collapsed_groups.retain(|name| groups.contains(name.as_str()));
}

pub struct App {
    registry_state: RegistryState,
    seat_state: SeatState,
    output_state: OutputState,
    shm: Shm,
    /// The buffer format the compositor takes, and what the renderer has to do to match it.
    format: wl_shm::Format,
    pixels: render::Pixels,
    compositor: CompositorState,
    layer_shell: LayerShell,
    /// The shell a menu's surface comes from, bound only when a tray is configured.
    ///
    /// Only the popup half of it is used, and it is bound by hand rather than through
    /// `XdgShell` so that dbar does not have to answer for window decorations it will
    /// never ask for. `None` where there is nothing to open a menu, which is every bar
    /// without a tray and every compositor that does not have the protocol.
    wm_base: Option<WmBase>,
    /// One per screen the config asks for, in the order the compositor announced them.
    bars: Vec<Bar>,
    conn: Connection,
    qh: QueueHandle<App>,

    config: Config,
    /// The file the config came from, for reading it again on a signal. `None` is the
    /// built-in default, and re-reading then looks where a config file would have been:
    /// one written since dbar started is found, rather than ignored until a restart.
    config_path: Option<std::path::PathBuf>,
    /// What the renderer keeps between frames: the text backend and its spare layer.
    painter: render::Painter,
    /// The external status provider, when the config asks for one.
    provider: Option<I3BarProvider>,
    items: Vec<StatusItem>,
    /// What dbar measures for itself.
    native: Registry,
    /// Modules showing their second wording, by name.
    alt: std::collections::HashMap<String, usize>,
    /// Which page each module is scrolled to, by name, for a source that says several
    /// things at once - the weather in three cities from one fetch.
    pages: std::collections::HashMap<String, usize>,
    /// Programs started by a click, kept only until they have been reaped.
    children: Vec<std::process::Child>,
    /// Modules a right click has folded down to their icon, by name.
    collapsed: std::collections::HashSet<String>,
    /// Group state is shared by all outputs and independent of child gestures.
    collapsed_groups: std::collections::HashSet<String>,
    /// Groups and modules still folding, and modules still travelling between wordings.
    travels: Travels,
    /// Which sources each realtime signal reads again.
    signals: std::collections::HashMap<i32, Vec<Which>>,
    /// The way to ask a worker for another reading, by source.
    triggers: std::collections::HashMap<Which, crate::collect::Trigger>,
    /// Command sources with a run on its way, and when that run started.
    ///
    /// A command that answers quickly is in here for a few milliseconds and never draws
    /// anything, which is the point: the spinner is what a slow command gets, and a fast
    /// one costs nothing to have waited.
    running: std::collections::HashMap<Which, std::time::Instant>,
    /// Command sources that have been waiting long enough to be drawing a spinner.
    waiting: std::collections::HashSet<Which>,
    /// Which step of its turn the spinner is on, and whether a timer is driving it.
    spin: usize,
    spin_scheduled: bool,
    /// Whether a timer is waiting to read collectors. False once every source left is
    /// watched, since then there is nothing to wait for.
    collect_scheduled: bool,
    /// The way into the PipeWire thread, when a module can change the volume.
    audio: Option<crate::collect::audio::Commands>,
    /// The way into the media thread, when a module can operate a player.
    media: Option<crate::collect::media::Commands>,
    /// Whether a failed control has already been reported, so a scroll logs once.
    control_warned: bool,
    /// Workspaces and the focused window, when a compositor is talking to us.
    desktop: Desktop,
    /// What the system tray is showing, when a module asks for one.
    tray: crate::tray::TrayState,
    /// The way into the tray thread, when a click has to reach an application.
    tray_commands: Option<crate::tray::Commands>,
    /// The way to run a compositor command, when there is a compositor to run one.
    desktop_commands: Option<desktop::Commands>,
    /// The menu a tray icon has open, and any submenus below it, outermost first.
    ///
    /// A stack rather than one surface, because a menu that opens another has to keep the
    /// first on screen: the second is anchored to a row of it.
    menus: Vec<OpenMenu>,
    /// The delayed open or close that makes crossing a submenu boundary forgiving.
    menu_intent: Option<PendingMenuIntent>,
    /// Whether the event loop already has a timer responsible for `menu_intent`.
    menu_timer_scheduled: bool,
    /// Whether the event loop has a timer counting down to a hiding bar's deadline.
    hide_timer_scheduled: bool,
    /// What the next menu asked for is called, so an answer can be matched to its ask.
    menu_request: u64,
    /// The item whose menu is being opened, while its rows are still being read.
    ///
    /// The screen is remembered as the output itself rather than a position in `bars`: a
    /// monitor unplugged between the ask and the answer moves every bar after it along,
    /// and an index kept across that would open the menu on the wrong screen or index
    /// past the end.
    opening: Option<(wl_output::WlOutput, String, f32, f32, u64)>,
    /// Item names from the last "nothing matched" warning, so it is not repeated per redraw.
    warned_names: Option<Vec<String>>,
    /// Whether the block-count mismatch has already been reported.
    name_count_warned: bool,
    /// Whether a config that names screens which are not here has been reported.
    no_output_warned: bool,

    pointer: Option<wl_pointer::WlPointer>,
    /// The seat the pointer belongs to, which is what a menu's grab is taken on.
    seat: Option<wl_seat::WlSeat>,
    /// The serial of the last button press, which is the only thing a grab is allowed to
    /// be asked for with.
    last_press: Option<u32>,
    pub exit: bool,
}

impl App {
    pub fn new(
        globals: &GlobalList,
        qh: &QueueHandle<App>,
        conn: Connection,
        config: Config,
        provider: Option<I3BarProvider>,
    ) -> Result<App> {
        let compositor =
            CompositorState::bind(globals, qh).context("wl_compositor is not available")?;
        let layer_shell = LayerShell::bind(globals, qh)
            .context("zwlr_layer_shell_v1 is not available; is this a wlroots compositor?")?;
        // Only a tray needs this, so a bar without one never asks for it, and a
        // compositor without it simply gets no menus rather than no bar.
        let wm_base = match config.needs_tray() {
            false => None,
            true => match globals.bind(qh, 1..=XdgShell::API_VERSION_MAX, GlobalData) {
                Ok(base) => Some(WmBase(base)),
                Err(e) => {
                    log::warn!("xdg_wm_base is not available, so tray menus cannot be opened: {e}");
                    None
                }
            },
        };
        let shm = Shm::bind(globals, qh).context("wl_shm is not available")?;

        let config_collectors = config.collectors();
        let config_signals = config.signals();
        let bar = &config.bar;
        let text = TextRenderer::new(&bar.font_family, bar.font_size, &bar.font_fallback)?;

        let items = if provider.is_none() {
            i3bar::unavailable(&config)
        } else {
            Vec::new()
        };
        Ok(App {
            registry_state: RegistryState::new(globals),
            seat_state: SeatState::new(globals, qh),
            output_state: OutputState::new(globals, qh),
            shm,
            // Until the compositor has said what it takes, the format every compositor
            // must offer. `choose_pixel_format` settles it once the formats have arrived.
            format: wl_shm::Format::Argb8888,
            pixels: render::Pixels::Swapped,
            compositor,
            layer_shell,
            wm_base,
            bars: Vec::new(),
            conn,
            qh: qh.clone(),
            config,
            config_path: None,
            painter: render::Painter::new(text),
            native: Registry::new(&config_collectors),
            alt: std::collections::HashMap::new(),
            pages: std::collections::HashMap::new(),
            children: Vec::new(),
            collapsed: std::collections::HashSet::new(),
            collapsed_groups: std::collections::HashSet::new(),
            travels: Travels::default(),
            signals: config_signals,
            triggers: std::collections::HashMap::new(),
            running: std::collections::HashMap::new(),
            waiting: std::collections::HashSet::new(),
            spin: 0,
            spin_scheduled: false,
            collect_scheduled: true,
            audio: None,
            media: None,
            control_warned: false,
            provider,
            items,
            desktop: Desktop::default(),
            tray: crate::tray::TrayState::default(),
            tray_commands: None,
            desktop_commands: None,
            menu_request: 0,
            menus: Vec::new(),
            menu_intent: None,
            menu_timer_scheduled: false,
            hide_timer_scheduled: false,
            opening: None,
            warned_names: None,
            name_count_warned: false,
            no_output_warned: false,
            pointer: None,
            seat: None,
            last_press: None,
            exit: false,
        })
    }

    /// Handle one message from the status provider.
    pub fn on_status(&mut self, event: StatusEvent) {
        match event {
            StatusEvent::Header(header) => {
                log::debug!(
                    "status header: version {}, clicks {}",
                    header.version,
                    header.click_events
                );
                if let Some(provider) = self.provider.as_mut() {
                    provider.set_accepts_clicks(header.click_events);
                }
            }
            StatusEvent::Blocks(blocks) => {
                self.warn_about_names(&blocks);
                self.items = i3bar::to_items(&blocks, &self.config.i3bar.names);
                self.invalidate();
            }
            StatusEvent::Stopped(reason) => {
                log::error!("status provider stopped: {reason}");
                self.provider = None;
                self.items = i3bar::unavailable(&self.config);
                self.invalidate();
            }
        }
    }

    /// Handle one message from the compositor.
    pub fn on_desktop(&mut self, event: DesktopEvent) {
        match event {
            DesktopEvent::State(state) => {
                self.desktop = *state;
                self.invalidate();
            }
            DesktopEvent::Stopped(reason) => {
                // The bar keeps working without the compositor; only its modules go quiet.
                log::warn!("compositor IPC stopped: {reason}");
                self.desktop = Desktop::default();
                self.invalidate();
            }
        }
    }

    /// Report a provider that sends a different number of blocks than the config names.
    ///
    /// The naming itself happens in the i3bar backend; this is only the explanation of why
    /// a config's names may not have taken effect.
    fn warn_about_names(&mut self, blocks: &[i3bar::I3BarBlock]) {
        let names = &self.config.i3bar.names;
        if names.is_empty() || blocks.len() == names.len() || self.name_count_warned {
            return;
        }
        if blocks.len() < names.len() {
            // Still starting up. The names are held back until the counts agree, because a
            // short list would show one block's value under another block's name.
            log::debug!(
                "provider sent {} block(s), {} named in the config; names are positional, so \
                 they are applied once the counts agree",
                blocks.len(),
                names.len()
            );
            return;
        }
        log::warn!(
            "provider sends {} block(s) but [i3bar] names {}; the extra blocks keep \
             the names the provider gave them",
            blocks.len(),
            names.len()
        );
        self.name_count_warned = true;
    }

    /// Remember how to ask a worker for another reading.
    pub fn set_trigger(&mut self, which: Which, trigger: crate::collect::Trigger) {
        self.triggers.insert(which, trigger);
    }

    /// Which file to read again when the reload signal arrives.
    pub fn set_config_path(&mut self, path: Option<std::path::PathBuf>) {
        self.config_path = path;
    }

    /// Read again whatever a signal asks for.
    ///
    /// The timer that was already scheduled still fires at its old deadline; it finds
    /// nothing due by then and simply asks for the next one, so it corrects itself rather
    /// than needing to be rescheduled from here.
    pub fn on_signal(&mut self, offset: i32) {
        if self.config.bar.autohide_signal == Some(offset) {
            self.toggle_pinned();
            return;
        }
        if self.config.bar.reload_signal == Some(offset) {
            self.reload();
            return;
        }
        let Some(sources) = self.signals.get(&offset) else {
            return;
        };
        log::debug!(
            "SIGRTMIN+{offset}: reading {} source(s) again",
            sources.len()
        );
        for which in sources.clone() {
            self.refresh_source(&which);
        }
        self.collect();
    }

    /// Ask one source for a fresh reading, however that source is read.
    ///
    /// A cheap collector is brought forward on the shared timer. A command or collector
    /// that can block runs on a thread of its own, so it is asked there instead and its
    /// reading arrives through the event loop.
    fn refresh_source(&mut self, which: &Which) {
        request_reading(&self.triggers, &mut self.native, which);
    }

    /// The source behind a module, by name.
    ///
    /// A click carries the module it landed on rather than what that module reads, since
    /// a source cloned into every module of every frame would be paid for on the path
    /// that runs forever.
    fn source_of(&self, module: &str) -> Option<Which> {
        self.config
            .modules()
            .find(|m| m.name == module)
            .and_then(|m| match &m.source {
                crate::config::Source::Native(which) => Some(which.clone()),
                _ => None,
            })
    }

    /// Read every collector that has come due, and say when the next one is.
    ///
    /// One pass over the whole set, then one redraw: ten modules sharing an interval cost
    /// one wake-up between them.
    pub fn on_collect(&mut self) -> Option<std::time::Instant> {
        let next = self.collect();
        // Only the timer's own callback can say whether the timer still exists, because
        // returning nothing from here is what stops it.
        self.collect_scheduled = next.is_some();
        next
    }

    /// Read what is due and redraw, without touching the timer.
    fn collect(&mut self) -> Option<std::time::Instant> {
        if self.native.tick() {
            self.invalidate();
        }
        self.native.next_due()
    }

    /// Change what a module is showing, because someone scrolled or clicked on it.
    ///
    /// The bar does not record what it asked for. The brightness comes back through the
    /// watcher and the volume through PipeWire, so what is drawn is what the hardware
    /// accepted rather than what dbar hoped for.
    fn control(&mut self, what: Control, step: f64, button: u32) {
        // The i3bar numbering the pointer handler already speaks: 4 is a notch up, 5 a
        // notch down, 2 the middle button.
        let delta = match button {
            4 => step,
            5 => -step,
            _ => 0.0,
        };
        match (what, button) {
            // A player has buttons rather than a range: the left one plays and pauses,
            // and the wheel moves between tracks the way it moves through a playlist.
            (Control::Media, 1) => self.tell_media(crate::collect::media::Command::PlayPause),
            (Control::Media, 4) => self.tell_media(crate::collect::media::Command::Next),
            (Control::Media, 5) => self.tell_media(crate::collect::media::Command::Previous),
            (Control::Volume, 4 | 5) => {
                self.tell_audio(crate::collect::audio::Command::Volume(delta))
            }
            (Control::Brightness, 4 | 5) => {
                if let Err(e) = crate::collect::backlight::adjust(delta) {
                    // Once: a scroll is a dozen notches, and a dozen identical lines say
                    // nothing the first did not.
                    if !self.control_warned {
                        log::warn!("the brightness could not be changed: {e:#}");
                        self.control_warned = true;
                    }
                    return;
                }
                self.control_warned = false;
                // The watcher reports this a moment later anyway; asking now means the
                // number moves with the scroll rather than after it.
                self.native.refresh(&Which::Backlight);
                self.collect();
            }
            _ => {}
        }
    }

    /// Take the buffer format the compositor offers that costs the least to produce.
    ///
    /// tiny-skia writes premultiplied RGBA, which is ABGR8888 in `wl_shm`'s naming. A
    /// compositor that takes it is a whole pass over every pixel of every frame saved;
    /// ARGB8888, which every compositor must offer, needs red and blue changing places
    /// first. Called once the formats have arrived, which is after the first round with
    /// the compositor rather than at bind time.
    pub fn choose_pixel_format(&mut self) {
        if self.shm.formats().contains(&wl_shm::Format::Abgr8888) {
            self.format = wl_shm::Format::Abgr8888;
            self.pixels = render::Pixels::AsWritten;
        }
        log::info!(
            "drawing into {:?} buffers{}",
            self.format,
            match self.pixels {
                render::Pixels::AsWritten => "",
                render::Pixels::Swapped => ", swapping red and blue on the way out",
            }
        );
    }

    /// Where to send what a click on a tray item asks for.
    pub fn set_tray(&mut self, commands: crate::tray::Commands) {
        self.tray_commands = Some(commands);
    }

    /// Where to send what a click on a workspace asks the compositor for.
    pub fn set_desktop_commands(&mut self, commands: desktop::Commands) {
        self.desktop_commands = Some(commands);
    }

    /// Take what the tray thread says is on the bus.
    pub fn on_tray(&mut self, event: crate::tray::Event) {
        match event {
            crate::tray::Event::State(state) => {
                self.tray = *state;
                self.invalidate();
            }
            crate::tray::Event::Menu {
                key,
                parent,
                request,
                rows,
            } => {
                let held = self.menu_held();
                self.open_menu(&key, parent, request, rows);
                // An empty answer, or a popup that could not be made, ends the request
                // just as closing a mapped menu does. The pointer may already have left
                // while it was being read, with its hiding countdown held off meanwhile.
                if held && !self.menu_held() {
                    self.menus_closed();
                }
            }
            crate::tray::Event::Stopped(reason) => {
                // The rest of the bar is unaffected; only the tray goes quiet.
                log::warn!("the tray has stopped: {reason}");
                self.tray = crate::tray::TrayState::default();
                self.close_menus();
                self.invalidate();
            }
        }
    }

    /// Ask the tray thread for an item's menu, remembering where to hang it.
    fn ask_for_menu(&mut self, bar: usize, key: String, x: f32, width: f32) {
        let Some(commands) = &self.tray_commands else {
            return;
        };
        let output = self.bars[bar].output.clone();
        let request = self.menu_request.wrapping_add(1);
        self.menu_request = request;
        close_below(&mut self.menus, 0);
        self.menu_intent = None;
        let accepted = commands.send(crate::tray::Command::Menu {
            key: key.clone(),
            parent: 0,
            request,
        });
        self.opening = accepted.then_some((output, key, x, width, request));
        if !accepted {
            self.menus_closed();
        }
    }

    /// Pass a click on a tray icon to the application it belongs to.
    fn tell_tray(&self, key: String, button: u32, x: f64, y: f64) {
        use crate::tray::Command;
        let (x, y) = (x as i32, y as i32);
        let command = match button {
            1 => Command::Activate { key, x, y },
            2 => Command::Secondary { key, x, y },
            // A wheel notch, in the direction the protocol numbers it.
            4 => Command::Scroll { key, delta: -1 },
            5 => Command::Scroll { key, delta: 1 },
            _ => return,
        };
        match &self.tray_commands {
            Some(commands) => {
                commands.send(command);
            }
            None => log::debug!("no tray thread to tell"),
        }
    }

    /// Put a menu on screen, under the icon it belongs to or beside the row that opened it.
    fn open_menu(
        &mut self,
        key: &str,
        parent: i32,
        request: u64,
        rows: Vec<crate::tray::menu::Row>,
    ) {
        // Where it hangs from: the module for an item's own menu, the row for a submenu.
        //
        // Both are matched on the ask this answers rather than on the item alone. An
        // application answers when it feels like it, so a second click can come first:
        // without the request, a slow answer for one item would take the place of a
        // newer click on another, and the menu the pointer is actually waiting for would
        // never open.
        let anchor = match parent {
            0 => {
                let asked = self
                    .opening
                    .take_if(|(_, opening_key, _, _, id)| *id == request && opening_key == key);
                let Some((output, _, x, width, _)) = asked else {
                    return;
                };
                // The screen may have gone while the rows were being read, in which case
                // there is nothing left to hang the menu from.
                match self.bars.iter().position(|b| b.output == output) {
                    Some(bar) => Anchor2::Bar { bar, x, width },
                    None => return,
                }
            }
            row => match self
                .menus
                .iter()
                .position(|m| m.awaiting == Some((request, row)) && m.key == key)
            {
                Some(level) => {
                    self.menus[level].awaiting = None;
                    Anchor2::Row { level, id: row }
                }
                // The pointer has moved on, or this is an answer nobody is waiting for.
                None => return,
            },
        };

        if rows.is_empty() {
            log::debug!("{key} has an empty menu, so there is nothing to open");
            return;
        }

        // A submenu replaces anything already open below the level it came from.
        match anchor {
            Anchor2::Row { level, .. } => close_below(&mut self.menus, level + 1),
            _ => close_below(&mut self.menus, 0),
        }

        let (line, icon_size) = (
            self.painter.text.line_height(),
            self.config.bar.icon_size.min(20.0),
        );
        let frame = layout::menu(
            &rows,
            &self.config.menu,
            icon_size,
            line,
            None,
            &mut self.painter.text,
        );
        let (width, height) = (frame.width.ceil() as u32, frame.height.ceil() as u32);

        // Cloned so that the borrow ends here: what follows needs `self` mutably.
        let Some(wm_base) = self.wm_base.clone() else {
            log::debug!("no xdg_wm_base was bound, so {key} cannot open a menu");
            return;
        };

        let positioner = match XdgPositioner::new(&wm_base) {
            Ok(positioner) => positioner,
            Err(e) => {
                log::warn!("a menu could not be positioned: {e}");
                return;
            }
        };
        positioner.set_size(width as i32, height as i32);

        let (parent_surface, scale) = match &anchor {
            Anchor2::Bar { bar, x, width: w } => {
                let bar = &self.bars[*bar];
                // A root menu stays under its tray item and slides along the bar when the
                // item is too close to an edge. Vertically it flips above a bottom bar.
                positioner.set_constraint_adjustment(menu_constraints(false));
                positioner.set_anchor_rect(*x as i32, 0, w.ceil() as i32, bar.height as i32);
                let (anchor, gravity) = match self.config.bar.position {
                    Edge::Top => (
                        xdg_positioner::Anchor::BottomLeft,
                        xdg_positioner::Gravity::BottomRight,
                    ),
                    Edge::Bottom => (
                        xdg_positioner::Anchor::TopLeft,
                        xdg_positioner::Gravity::TopRight,
                    ),
                };
                positioner.set_anchor(anchor);
                positioner.set_gravity(gravity);
                (None, bar.scale)
            }
            Anchor2::Row { level, id } => {
                let open = &self.menus[*level];
                // A submenu belongs beside its row. Flipping has protocol-defined
                // precedence over sliding, so one near the right edge opens to the left
                // instead of being slid back across the menu that owns it. Sliding is
                // retained as the fallback for a submenu wider or taller than the room
                // available on either side.
                positioner.set_constraint_adjustment(menu_constraints(true));
                let row = open
                    .rows
                    .iter()
                    .position(|r| r.id == *id)
                    .and_then(|index| open.frame.rows.get(index));
                let Some(row) = row else {
                    return;
                };
                positioner.set_anchor_rect(
                    0,
                    row.y as i32,
                    open.width as i32,
                    row.height.ceil() as i32,
                );
                positioner.set_anchor(xdg_positioner::Anchor::TopRight);
                positioner.set_gravity(xdg_positioner::Gravity::BottomRight);
                (Some(open.popup.xdg_surface().clone()), open.scale)
            }
        };

        let surface = self.compositor.create_surface(&self.qh);
        let popup = match Popup::from_surface(
            parent_surface.as_ref(),
            &positioner,
            &self.qh,
            surface,
            &wm_base,
        ) {
            Ok(popup) => popup,
            Err(e) => {
                log::warn!("a menu surface could not be made: {e}");
                return;
            }
        };

        match &anchor {
            // The item's own menu takes a grab, so a click anywhere else closes it. A
            // submenu inherits that grab by being a child of the popup that holds it.
            Anchor2::Bar { bar, .. } => {
                self.bars[*bar].layer.get_popup(popup.xdg_popup());
                if let (Some(seat), Some(serial)) = (&self.seat, self.last_press) {
                    popup.xdg_popup().grab(seat, serial);
                }
            }
            Anchor2::Row { .. } => {}
        }
        popup.wl_surface().commit();

        let physical = scale.max(1) as usize;
        let bytes = width as usize * height as usize * physical * physical * 4;
        let pool = match SlotPool::new(bytes.max(4096), &self.shm) {
            Ok(pool) => pool,
            Err(e) => {
                log::warn!("a menu could not be given a buffer: {e}");
                return;
            }
        };

        let output = match &anchor {
            Anchor2::Bar { bar, .. } => self.bars[*bar].output.clone(),
            Anchor2::Row { level, .. } => self.menus[*level].output.clone(),
        };
        let opened_from = match anchor {
            Anchor2::Bar { .. } => None,
            Anchor2::Row { id, .. } => Some(id),
        };
        self.menus.push(OpenMenu {
            key: key.to_string(),
            output,
            rows,
            popup,
            pool,
            frame,
            hover: None,
            inside: false,
            opened_from,
            awaiting: None,
            width,
            height,
            scale: scale.max(1),
            configured: false,
            dirty: true,
        });
    }

    /// Close every menu that is open.
    fn close_menus(&mut self) {
        close_below(&mut self.menus, 0);
        self.opening = None;
        self.menu_intent = None;
        self.menus_closed();
    }

    /// Which open menu a surface belongs to.
    fn menu_of(&self, surface: &wl_surface::WlSurface) -> Option<usize> {
        self.menus
            .iter()
            .position(|menu| menu.popup.wl_surface() == surface)
    }

    /// Draw the menus that have something to draw.
    fn draw_menus(&mut self) {
        let mut drawn = false;
        for index in 0..self.menus.len() {
            let menu = &self.menus[index];
            if !menu.dirty || !menu.configured || menu.width == 0 {
                continue;
            }
            match self.draw_menu(index) {
                Ok(()) => {
                    self.menus[index].dirty = false;
                    drawn = true;
                }
                Err(e) => log::error!("drawing a menu failed: {e}"),
            }
        }
        if drawn {
            let _ = self.conn.flush();
        }
    }

    fn draw_menu(&mut self, index: usize) -> Result<()> {
        // Laid out again rather than only repainted: the highlight moves with the pointer,
        // and a menu is small enough that measuring it again costs nothing worth saving.
        let line = self.painter.text.line_height();
        let icon_size = self.config.bar.icon_size.min(20.0);
        let App {
            menus,
            painter,
            config,
            format,
            pixels,
            ..
        } = self;
        let menu = &mut menus[index];
        painter.text.set_scale(menu.scale.max(1) as f32);
        menu.frame = layout::menu(
            &menu.rows,
            &config.menu,
            icon_size,
            line,
            menu.hover,
            &mut painter.text,
        );

        let scale = menu.scale.max(1);
        let pw = (menu.width * scale as u32) as i32;
        let ph = (menu.height * scale as u32) as i32;
        let (buffer, canvas) = menu
            .pool
            .create_buffer(pw, ph, pw * 4, *format)
            .context("creating a buffer for a menu")?;

        render::render_menu_to_buffer(
            render::Target {
                canvas,
                width: pw as u32,
                height: ph as u32,
                clip: &mut render::Clip::default(),
                pixels: *pixels,
            },
            &menu.frame,
            scale as f32,
            painter,
        )?;

        let surface = menu.popup.wl_surface();
        surface.set_buffer_scale(scale);
        surface.damage_buffer(0, 0, pw, ph);
        buffer
            .attach_to(surface)
            .context("attaching a menu buffer")?;
        surface.commit();
        Ok(())
    }

    /// Follow the pointer across a menu, and redraw only when the row under it changes.
    ///
    /// The pointer leaving is not the pointer moving elsewhere in the menu. Walking from a
    /// row into the submenu it opened leaves this surface for that one, and the leave
    /// arrives first: closing what the row opened on the way out would destroy the menu the
    /// pointer is on its way to, before the enter that says so. So a row with something
    /// open below it keeps its highlight and keeps what it opened, and the pointer landing
    /// on another row is what closes it.
    fn menu_pointer(&mut self, index: usize, at: Option<(f32, f32)>) {
        let entering = at.is_some() && !self.menus[index].inside;
        self.menus[index].inside = at.is_some();

        if entering
            && matches!(
                self.menu_intent.map(|intent| intent.action),
                Some(MenuIntent::Close)
            )
        {
            // A leave from one popup precedes the enter into another. Reaching any menu
            // in the same stack proves the pointer did not leave the stack after all.
            self.menu_intent = None;
        }

        if at.is_none() {
            let has_child = self.menus.len() > index + 1;
            let awaiting = self.menus[index].awaiting.is_some();
            if submenu_leave_needs_grace(index, has_child, awaiting) {
                self.menu_intent = Some(PendingMenuIntent {
                    // The root stays because its grab owns the whole interaction. An
                    // enter on an ancestor or descendant cancels this before it runs;
                    // without one, the pointer has left the whole nested branch.
                    action: MenuIntent::Close,
                    due: std::time::Instant::now() + SUBMENU_LEAVE_AFTER,
                });
                return;
            }
        }

        let menu = &mut self.menus[index];
        let was = menu.hover;
        menu.hover = at.and_then(|(_, y)| menu.frame.row_at(y));
        if menu.hover == was {
            return;
        }
        menu.dirty = true;

        // A different row no longer wants the old asynchronous answer or the branch that
        // is already below it. The newly pointed-at branch waits briefly before opening,
        // so travelling down the menu does not flash each submenu on the way past.
        self.menus[index].awaiting = None;
        close_below(&mut self.menus, index + 1);
        self.menu_intent =
            pointed_submenu(&self.menus[index].rows, self.menus[index].hover).map(|row| {
                PendingMenuIntent {
                    action: MenuIntent::Open { level: index, row },
                    due: std::time::Instant::now() + SUBMENU_OPEN_AFTER,
                }
            });
        self.draw_menus();
    }

    /// Perform a submenu request now, after proving the pointer still wants this row.
    fn open_submenu(&mut self, level: usize, row: i32) {
        let wanted = self.menus.get(level).is_some_and(|menu| {
            menu.inside && pointed_submenu(&menu.rows, menu.hover) == Some(row)
        });
        if !wanted {
            return;
        }

        let opened_from = self.menus.get(level + 1).and_then(|menu| menu.opened_from);
        if submenu_is_current(opened_from, self.menus[level].awaiting, row) {
            return;
        }

        let key = self.menus[level].key.clone();
        close_below(&mut self.menus, level + 1);
        self.menus[level].awaiting = None;
        if let Some(commands) = &self.tray_commands {
            let request = self.menu_request.wrapping_add(1);
            self.menu_request = request;
            let accepted = commands.send(crate::tray::Command::Menu {
                key,
                parent: row,
                request,
            });
            self.menus[level].awaiting = accepted.then_some((request, row));
        }
    }

    /// Run the delayed submenu action and say when this timer is next wanted.
    pub fn on_menu_timer(&mut self) -> Option<std::time::Instant> {
        let Some(intent) = self.menu_intent else {
            self.menu_timer_scheduled = false;
            return None;
        };
        let now = std::time::Instant::now();
        if intent.due > now {
            return Some(intent.due);
        }

        self.menu_intent = None;
        match intent.action {
            MenuIntent::Open { level, row } => self.open_submenu(level, row),
            MenuIntent::Close => {
                close_below(&mut self.menus, 1);
                for menu in &mut self.menus {
                    if !menu.inside {
                        menu.awaiting = None;
                        if menu.hover.take().is_some() {
                            menu.dirty = true;
                        }
                    }
                }
                self.draw_menus();
            }
        }
        self.menu_timer_scheduled = false;
        None
    }

    /// Claim responsibility for a delayed submenu action not already driven by a timer.
    pub fn take_menu_timer(&mut self) -> bool {
        let needed = self.menu_intent.is_some() && !self.menu_timer_scheduled;
        self.menu_timer_scheduled |= needed;
        needed
    }

    /// Give the submenu timer claim back when the event loop could not install it.
    pub fn release_menu_timer(&mut self) {
        self.menu_timer_scheduled = false;
    }

    /// Where a bar's content sits in its surface, or `None` while there is nothing to lay
    /// out: a hidden bar, or one the compositor has not yet made tall enough to hold it.
    fn content_of(&self, i: usize) -> Option<(u32, u32)> {
        let bar = &self.bars[i];
        if bar.hidden() {
            return None;
        }
        let reach = match bar.autohide {
            Some(_) => self.config.bar.edge_margins().0.max(0) as u32,
            None => 0,
        };
        let (offset, height) = inset(self.config.bar.position, reach, bar.height);
        (height > 0).then_some((offset, height))
    }

    /// Whether a menu is open or on its way, which keeps a hiding bar in view.
    fn menu_held(&self) -> bool {
        !self.menus.is_empty() || self.opening.is_some()
    }

    /// Ask the compositor for a bar's size now that it has hidden or come out.
    ///
    /// Nothing is drawn here: the compositor answers with a configure, and that is what
    /// redraws the bar at its new size.
    fn place_bar(&mut self, i: usize) {
        let bar = &self.bars[i];
        place(&bar.layer, &self.config.bar, bar.span, bar.hidden());
        bar.layer.commit();
    }

    /// The pointer has reached a bar, which brings a hiding one out.
    fn pointer_entered(&mut self, i: usize) {
        if self.bars[i].autohide.as_mut().is_some_and(Autohide::enter) {
            self.place_bar(i);
        }
    }

    /// The pointer has left a bar, which starts a hiding one counting down.
    fn pointer_left(&mut self, i: usize) {
        let held = self.menu_held();
        if let Some(autohide) = &mut self.bars[i].autohide {
            autohide.leave(std::time::Instant::now(), held);
        }
    }

    /// A menu has closed, so a hiding bar the pointer is not on can count down again.
    fn menus_closed(&mut self) {
        let held = self.menu_held();
        let now = std::time::Instant::now();
        for autohide in self.bars.iter_mut().filter_map(|bar| bar.autohide.as_mut()) {
            autohide.wait(now, held);
        }
    }

    /// Pin every hiding bar in view, or let them all hide again.
    fn toggle_pinned(&mut self) {
        let pinned = !self
            .bars
            .iter()
            .filter_map(|bar| bar.autohide.as_ref())
            .any(Autohide::pinned);
        log::debug!("the bar is {}", if pinned { "pinned" } else { "hiding" });
        let held = self.menu_held();
        let now = std::time::Instant::now();
        for i in 0..self.bars.len() {
            if self.bars[i]
                .autohide
                .as_mut()
                .is_some_and(|autohide| autohide.pin(pinned, now, held))
            {
                self.place_bar(i);
            }
        }
    }

    /// Read the config file again, and show what it now says.
    ///
    /// A file that no longer parses leaves the running config alone: what is on screen is
    /// the last version that made sense, and the error says what to fix. A reload is never
    /// allowed to take the bar down, which is the whole difference between reading a config
    /// at startup and reading one at three in the morning.
    pub fn reload(&mut self) {
        let new = match Config::load(self.config_path.as_deref()) {
            Ok(new) => new,
            Err(e) => {
                log::error!("the config was not re-read, so the bar is unchanged: {e:#}");
                return;
            }
        };
        if let Some(what) = self.config.needs_restart_for(&new) {
            log::warn!(
                "nothing was reloaded: {what} changed, which needs a restart; the bar is \
                 still showing the config it started with"
            );
            return;
        }
        if self.reconfigure(new) {
            log::info!("the config was read again");
        }
    }

    /// Take a config that only changed wording, colour and geometry.
    ///
    /// Everything a module keeps between frames is held by name - which wording it is
    /// showing, which page it is scrolled to, whether it is folded - so a module that is
    /// still in the file keeps what it was doing, and one that is gone takes its state with
    /// it. Nothing here starts, stops or asks anything of a worker: that is what
    /// `needs_restart_for` refused on the way in.
    fn reconfigure(&mut self, new: Config) -> bool {
        let refont = (
            self.config.bar.font_family.clone(),
            self.config.bar.font_size,
            self.config.bar.font_fallback.clone(),
        ) != (
            new.bar.font_family.clone(),
            new.bar.font_size,
            new.bar.font_fallback.clone(),
        );
        // A layer is chosen when a surface is made and cannot be moved afterwards, so this
        // is the one geometry change that costs new surfaces.
        let relayer = self.config.bar.layer != new.bar.layer;

        // The one thing here that can fail is asking for a font the machine may not have,
        // so it is done first, against the file that was just read and before anything has
        // been changed. A font that is not there refuses the whole reload rather than
        // leaving the geometry and colours of one file with the lettering of another - and
        // leaves the config alone, so installing the font and reloading the same file
        // again is a reload that has something to do.
        let text = match refont {
            true => match TextRenderer::new(
                &new.bar.font_family,
                new.bar.font_size,
                &new.bar.font_fallback,
            ) {
                Ok(text) => Some(text),
                Err(e) => {
                    log::error!("nothing was reloaded, so the bar is unchanged: {e:#}");
                    return false;
                }
            },
            false => None,
        };

        if self.provider.is_none() {
            // The provider slot may have moved or been renamed.
            self.items = i3bar::unavailable(&new);
        }
        self.config = new;
        self.travels = Travels::default();
        // A menu is laid out from the config it was opened with, and nothing re-places an
        // open one. Closing them is what keeps the reload's promise that what is on screen
        // is the file that was just read.
        self.close_menus();

        match text {
            // Shaped runs and rasterised icons were measured against the old font, so the
            // caches go with it. One shaping pass on the next frame, and nothing kept that
            // was made for a file that is gone.
            Some(text) => {
                self.painter = render::Painter::new(text);
                // Different fonts can have identical metrics and different pixels. The
                // old frame's geometry cannot prove the new lettering is already drawn.
                for bar in &mut self.bars {
                    bar.presented = None;
                }
            }
            None => self.painter.forget_icons(),
        }

        forget_missing(
            &self.config,
            &mut self.alt,
            &mut self.pages,
            &mut self.collapsed,
            &mut self.collapsed_groups,
        );
        match relayer {
            true => self.rebuild_bars(),
            false => self.replace_bars(),
        }
        self.warn_if_nowhere();
        self.invalidate();
        true
    }

    /// Give every bar new surfaces, for the one change a surface cannot be told about.
    ///
    /// The surfaces that exist go, and then every screen is judged again rather than only
    /// the ones that had a bar a moment ago: a reload that moved the layer may have named
    /// other outputs in the same breath, and putting the bars back where they already were
    /// would answer neither half of that.
    fn rebuild_bars(&mut self) {
        let outputs: Vec<wl_output::WlOutput> =
            self.bars.iter().map(|bar| bar.output.clone()).collect();
        for output in &outputs {
            self.drop_bar(output);
        }
        self.replace_bars();
    }

    /// Put the bars that exist where the new config wants them, and judge every screen
    /// again: a config that named other outputs moves the bar rather than only resizing it.
    fn replace_bars(&mut self) {
        for output in self.output_state.outputs().collect::<Vec<_>>() {
            let name = self
                .output_state
                .info(&output)
                .and_then(|info| info.name.clone());
            let here = self.bars.iter().any(|bar| bar.output == output);
            match (here, self.config.bar.shows_on(name.as_deref())) {
                (true, false) => self.drop_bar(&output),
                (false, true) => self.add_bar(output),
                _ => {}
            }
        }
        for i in 0..self.bars.len() {
            // A bar already hiding keeps where it is in that. Starting it again would put a
            // bar that is out, and under the pointer, back against its edge, which is not
            // something a config having been re-read should do.
            let wanted = self.config.bar.autohide;
            match (self.bars[i].autohide.as_mut(), wanted) {
                (Some(hiding), Some(delay)) => hiding.set_delay(delay),
                (Some(_), None) => self.bars[i].autohide = None,
                (None, Some(delay)) => self.bars[i].autohide = Some(Autohide::new(delay)),
                (None, None) => {}
            }
            let info = self.output_state.info(&self.bars[i].output);
            self.bars[i].span = span_on(
                &self.config.bar,
                info.as_ref().and_then(|info| info.logical_size),
            );
            // Keep the last configured surface height. A hidden strip or a bar
            // including its margin may get no new configure on a style reload.
            let cfg = &self.config.bar;
            self.bars[i].layer.set_exclusive_zone(if cfg.exclusive {
                cfg.height as i32 + cfg.edge_margins().1
            } else {
                0
            });
            self.place_bar(i);
        }
    }

    /// Hide the bars whose time has come, and say when this timer is next wanted.
    pub fn on_hide_timer(&mut self) -> Option<std::time::Instant> {
        let now = std::time::Instant::now();
        let held = self.menu_held();
        let mut next = None;
        for i in 0..self.bars.len() {
            let Some(autohide) = self.bars[i].autohide.as_mut() else {
                continue;
            };
            // A menu that opened while the bar was counting down keeps it; closing the
            // menu is what starts the count again.
            if held {
                autohide.wait(now, true);
                continue;
            }
            let hid = autohide.step(now);
            next = next.into_iter().chain(autohide.due()).min();
            if hid {
                self.place_bar(i);
            }
        }
        self.hide_timer_scheduled = next.is_some();
        next
    }

    /// Claim responsibility for a bar's hiding deadline not already driven by a timer.
    pub fn take_hide_timer(&mut self) -> bool {
        let needed = !self.hide_timer_scheduled
            && self
                .bars
                .iter()
                .any(|bar| bar.autohide.as_ref().is_some_and(|a| a.due().is_some()));
        self.hide_timer_scheduled |= needed;
        needed
    }

    /// Give the hide timer claim back when the event loop could not install it.
    pub fn release_hide_timer(&mut self) {
        self.hide_timer_scheduled = false;
    }

    /// Act on a click inside a menu.
    fn menu_click(&mut self, index: usize, at: (f32, f32)) {
        let menu = &self.menus[index];
        let Some(row) = menu.frame.row_at(at.1).and_then(|row| menu.rows.get(row)) else {
            return;
        };
        if !row.selectable() {
            return;
        }
        // Resting opens a submenu after a short pause; a deliberate click opens it now.
        if row.submenu {
            let id = row.id;
            self.menu_intent = None;
            self.open_submenu(index, id);
            return;
        }
        let (key, id) = (menu.key.clone(), row.id);
        if let Some(commands) = &self.tray_commands {
            commands.send(crate::tray::Command::Chose { key, id });
        }
        // The application acts on it; the menu has done its job either way.
        self.close_menus();
    }

    fn tell_audio(&self, command: crate::collect::audio::Command) {
        if let Some(commands) = &self.audio
            && commands.send(command).is_err()
        {
            log::warn!("the volume could not be changed: PipeWire is not listening");
        }
    }

    fn tell_media(&self, command: crate::collect::media::Command) {
        match &self.media {
            Some(commands) => commands.send(command),
            None => log::debug!("no player to tell: the media module is not running"),
        }
    }

    /// Run a module's program, keeping its handle until the child-exit notification.
    ///
    /// The child is detached the moment it starts: a bar must not wait on a calendar the
    /// user is still reading, and it has nothing to say about what the program printed, so
    /// the three standard streams go nowhere.
    ///
    /// SIGCHLD wakes the loop, which reaps only these handles. Ignoring the signal or
    /// sweeping with `waitpid(-1)` would take exit statuses from the provider and command
    /// workers, which wait on their own children.
    fn run(&mut self, argv: &[String]) {
        let Some((program, args)) = argv.split_first() else {
            return;
        };
        let spawned = std::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        match spawned {
            Ok(child) => {
                log::debug!("click ran {argv:?} as pid {}", child.id());
                self.children.push(child);
            }
            // A command that is not there is worth saying once per click rather than
            // taking the bar down: the rest of it still works.
            Err(e) => log::warn!("running {argv:?}: {e}"),
        }
    }

    /// A child exited, even if no collector or click has anything else to do.
    pub fn reap_children(&mut self) {
        crate::proc::reap(&mut self.children);
    }

    /// Where to send what a click on a volume module asks for.
    pub fn set_audio(&mut self, commands: crate::collect::audio::Commands) {
        self.audio = Some(commands);
    }

    /// Where to send what a click on a media module asks for.
    pub fn set_media(&mut self, commands: crate::collect::media::Commands) {
        self.media = Some(commands);
    }

    /// Take what the session bus says is playing.
    pub fn on_media(&mut self, reading: crate::collect::Reading) {
        // A player says what it is doing whenever it thinks something moved, which is more
        // often than the wording on the bar moves.
        if self.native.push(&Which::Media, vec![reading]) {
            self.invalidate();
        }
    }

    /// Take a reading a source pushed of its own accord, like the volume from PipeWire.
    pub fn on_audio(&mut self, reading: crate::collect::Reading) {
        if self.native.push(&Which::Audio, vec![reading]) {
            self.invalidate();
        }
    }

    /// Take what a command of your own published, routed to the module that runs it: one
    /// reading, or a page each.
    pub fn on_command(&mut self, which: &Which, readings: Vec<crate::collect::Reading>) {
        // The answer is here, so whatever was said about waiting for it stops being said.
        // The timer finds nothing left to do on its next firing and drops itself.
        self.running.remove(which);
        self.waiting.remove(which);
        // Always drawn again, whatever the reading came to: a run that has finished is a
        // spinner that has to stop, and that is a change even when the answer is the same
        // answer as last time.
        self.native.push(which, readings);
        self.invalidate();
    }

    /// Take a reading from a source read on a thread of its own.
    pub fn on_slow(&mut self, taken: crate::collect::slow::Taken) {
        if self.native.arrived(&taken.which, taken.read) {
            self.invalidate();
        }
    }

    /// Note that a command's program is running, and say whether a timer is now wanted.
    ///
    /// Nothing is drawn from here. The bar has no idea yet whether this run is one of the
    /// quick ones, and starting a spinner for a script that answers in ten milliseconds
    /// would be a flicker bought with a wake-up.
    pub fn on_command_started(&mut self, which: &Which) -> bool {
        self.running
            .insert(which.clone(), std::time::Instant::now());
        let needed = !self.spin_scheduled;
        self.spin_scheduled = true;
        needed
    }

    /// Advance the spinner if anything has been waiting long enough, and say when it is
    /// next wanted.
    ///
    /// Returning nothing stops the timer, which is what happens the moment the last
    /// command answers: a bar with nothing outstanding is back to costing nothing.
    pub fn on_spin(&mut self) -> Option<std::time::Instant> {
        let now = std::time::Instant::now();
        let was = self.waiting.len();
        self.waiting.clear();
        let mut soonest = None;
        for (which, started) in &self.running {
            match now.duration_since(*started) >= SPIN_AFTER {
                true => {
                    self.waiting.insert(which.clone());
                }
                // Not yet worth saying anything about, but worth waking for when it is.
                false => {
                    let due = *started + SPIN_AFTER;
                    soonest = Some(soonest.map_or(due, |s: std::time::Instant| s.min(due)));
                }
            }
        }
        if !self.waiting.is_empty() {
            self.spin = (self.spin + 1) % crate::icon::SPINNER_FRAMES;
        }
        // A spinner that has just appeared or just gone changes the bar as much as one
        // that has turned, so both are a redraw.
        if !self.waiting.is_empty() || was != self.waiting.len() {
            self.invalidate();
        }
        let next = match self.waiting.is_empty() {
            false => Some(now + SPIN_STEP),
            true => soonest,
        };
        self.spin_scheduled = next.is_some();
        next
    }

    /// Turn a group's fold around, and set it travelling if the config asked for that.
    ///
    /// The settled state flips at once whether or not anything is animated, so a click is
    /// never lost and a fold caught half way still knows which end it is heading for.
    fn fold_group(&mut self, name: String) {
        let shut = !self.collapsed_groups.remove(&name);
        if shut {
            self.collapsed_groups.insert(name.clone());
        }
        let Some(over) = self.fold_time(&name) else {
            // Nothing to unwind: a group whose config never asked for a fold cannot have
            // one in flight, but one whose config changed under a reload could.
            self.travels.settle_group(&name);
            return;
        };
        self.travels
            .turn_group(name, f32::from(u8::from(shut)), over);
    }

    /// Turn a module's fold around, and set it travelling if the config asked for that.
    ///
    /// The settled state flips at once whether or not anything is animated, the same way a
    /// group's does, so a click is never lost and a fold caught half way still knows which
    /// end it is heading for.
    fn fold_module(&mut self, name: String) {
        let shut = !self.collapsed.remove(&name);
        if shut {
            self.collapsed.insert(name.clone());
        }
        let Some(over) = self.module_fold_time(&name) else {
            // Nothing to unwind for a module whose config asks for no travel, but one
            // whose config changed under a reload could still have one in flight.
            self.travels.settle_module(&name);
            return;
        };
        self.travels
            .turn_module(name, f32::from(u8::from(shut)), over);
    }

    /// How long this module's fold is meant to take, if it takes any time at all.
    fn module_fold_time(&self, name: &str) -> Option<std::time::Duration> {
        self.config
            .positions
            .iter()
            .flat_map(|position| &position.groups)
            .flat_map(|group| &group.modules)
            .find(|module| module.name == name)
            .and_then(|module| module.collapse.as_ref())
            .and_then(|collapse| collapse.animation)
    }

    /// How long this group's fold is meant to take, if it takes any time at all.
    fn fold_time(&self, name: &str) -> Option<std::time::Duration> {
        self.config
            .positions
            .iter()
            .flat_map(|position| &position.groups)
            .find(|group| group.name == name)
            .and_then(|group| group.collapse.as_ref())
            .and_then(|collapse| collapse.animation)
    }

    /// How long this module's wordings take to swap, if they take any time at all.
    fn alt_time(&self, name: &str) -> Option<std::time::Duration> {
        self.config
            .positions
            .iter()
            .flat_map(|position| &position.groups)
            .flat_map(|group| &group.modules)
            .find(|module| module.name == name)
            .and_then(|module| module.alt_animation)
    }

    /// Move every travel along, and say when the next step is wanted.
    ///
    /// Returning nothing stops the timer, which is the frame the last one arrives on: a
    /// bar with nothing travelling is back to costing nothing.
    pub fn on_travel(&mut self) -> Option<std::time::Instant> {
        let now = std::time::Instant::now();
        let (travelling, changed) = self.travels.step(now);
        if changed {
            self.invalidate();
        }
        travelling.then(|| now + TRAVEL_STEP)
    }

    /// Whether a travel has started that nothing is moving along yet.
    pub fn take_travel_timer(&mut self) -> bool {
        self.travels.claim()
    }

    /// Give that job back, for a caller that claimed it and could not start the timer.
    pub fn release_travel_timer(&mut self) {
        self.travels.release()
    }

    /// Take the sources a watcher covers off the timer.
    pub fn on_watching(&mut self, covered: &[Which]) {
        for which in covered {
            self.native.set_watched(which, true);
        }
    }

    /// Act on what a watcher says, and report whether the timer has to be started again.
    ///
    /// A change is a reading brought forward; a lost watch puts its source back on its
    /// interval, which needs a timer if every remaining source was watched and the timer
    /// had therefore stopped.
    pub fn on_watch(&mut self, event: watch::Event) -> bool {
        route_watch_event(&self.triggers, &mut self.native, event);
        self.collect();
        let needed = !self.collect_scheduled && self.native.is_scheduled();
        self.collect_scheduled |= needed;
        needed
    }

    /// Mark every bar as needing a redraw.
    ///
    /// What changed is what the bars show, and they all show the same thing, so a reading
    /// arriving is a redraw on each screen. They are laid out separately because their
    /// widths differ, but the work of collecting was done once.
    ///
    /// Nothing is drawn from here. The loop draws what is dirty once a dispatch is done,
    /// so a burst of events - a player's metadata, a volume change and a uevent in the
    /// same wake-up - is one layout and one frame rather than one of each per message.
    /// Drawing here as well would lay the bar out again for every message in the batch,
    /// and a frame whose pixels did not move requests no callback to hold the next one
    /// back.
    fn invalidate(&mut self) {
        for bar in &mut self.bars {
            bar.dirty = true;
        }
    }

    /// Draw every bar that has something to draw and no frame callback outstanding.
    pub fn draw_if_needed(&mut self) {
        let mut drawn = false;
        for i in 0..self.bars.len() {
            let bar = &self.bars[i];
            if !bar.dirty || bar.frame_pending || !bar.configured || bar.width == 0 {
                continue;
            }
            match self.draw(i) {
                Ok(()) => {
                    self.bars[i].dirty = false;
                    drawn = true;
                }
                // Left dirty, so the next thing to happen tries it again.
                Err(e) => log::error!("draw failed: {e}"),
            }
        }
        if drawn {
            let _ = self.conn.flush();
        }
    }

    fn draw(&mut self, i: usize) -> Result<()> {
        // A hidden bar is still a surface, and needs a buffer for the pointer to find it;
        // an empty frame paints it transparent and gives a click nothing to land on.
        let content = self.content_of(i);
        let frame = match content {
            Some(_) => self.lay_out(i),
            None => Frame::default(),
        };
        let (offset, content_height) = content.unwrap_or((0, self.bars[i].height));
        let bar = &self.bars[i];
        let surface_now = (bar.width, bar.height, bar.scale);
        // Worked out against the frame that is on screen, which is the one still held: a
        // frame that was laid out but never reached the screen is not what the pixels show.
        let damage = frame.damage_since(&bar.frame, bar.presented, surface_now);

        // A source that came due and read the same value as last time invalidates the bar
        // all the same, and most of what a bar shows changes rarely. Nothing having moved
        // means the pixels on screen are already right, so the buffer is not painted, the
        // surface is not committed, and the compositor is not woken: what a redraw costs
        // then is one layout.
        //
        // The frame is still taken up: it paints the same, but a click on it may do
        // something else now, and that is answered from whatever frame is held.
        if matches!(&damage, layout::Damage::Rects(rects) if rects.is_empty()) {
            self.bars[i].frame = frame;
            return Ok(());
        }

        let App {
            bars,
            painter,
            qh,
            format,
            pixels,
            ..
        } = self;
        let bar = &mut bars[i];
        log::debug!(
            "draw {}: {}x{} scale {}, {} groups, {} modules",
            bar.name.as_deref().unwrap_or("?"),
            bar.width,
            bar.height,
            bar.scale,
            frame.groups.len(),
            frame.groups.iter().map(|g| g.modules.len()).sum::<usize>()
        );
        let scale = bar.scale.max(1);
        let pw = (bar.width * scale as u32) as i32;
        let ph = (bar.height * scale as u32) as i32;
        let stride = pw * 4;
        let (buffer, canvas) = bar
            .pool
            .create_buffer(pw, ph, stride, *format)
            .context("creating an shm buffer")?;
        // A hiding bar's margin belongs to its surface but stays clear, and the bar is
        // painted into the rows beside it as though they were the whole surface.
        let above = (offset * scale as u32) as usize * stride as usize;
        let rows = content_height * scale as u32;
        let (margin, canvas) = canvas.split_at_mut(above.min(canvas.len()));
        margin.fill(0);
        let (canvas, below) =
            canvas.split_at_mut((rows as usize * stride as usize).min(canvas.len()));
        below.fill(0);

        render::render_to_buffer(
            render::Target {
                canvas,
                width: pw as u32,
                height: rows,
                clip: &mut bar.clip,
                pixels: *pixels,
            },
            &frame,
            scale as f32,
            painter,
        )?;

        let surface = bar.layer.wl_surface();
        surface.set_buffer_scale(scale);
        // The whole buffer is painted either way; what is said here is only which of it
        // the compositor has to take again. On a large screen that is most of the cost of
        // a redraw, and nearly all of it is a strip the compositor already has.
        match &damage {
            layout::Damage::All => surface.damage_buffer(0, 0, pw, ph),
            layout::Damage::Rects(rects) => {
                for (x, y, w, h) in rects {
                    let y = y + offset as f32;
                    // Out to whole pixels on every side: a rectangle in logical pixels
                    // lands between them once the scale is applied, and antialiasing
                    // reaches a little past the shape that asked for it.
                    let scale = scale as f32;
                    let x0 = ((x * scale).floor() as i32 - 1).max(0);
                    let y0 = ((y * scale).floor() as i32 - 1).max(0);
                    let x1 = (((x + w) * scale).ceil() as i32 + 1).min(pw);
                    let y1 = (((y + h) * scale).ceil() as i32 + 1).min(ph);
                    if x1 > x0 && y1 > y0 {
                        surface.damage_buffer(x0, y0, x1 - x0, y1 - y0);
                    }
                }
            }
        }
        surface.frame(qh, FrameCallbackData(surface.clone()));
        bar.frame_pending = true;
        buffer.attach_to(surface).context("attaching the buffer")?;
        bar.layer.commit();
        // Only now: everything above can fail, and a frame that was laid out but never
        // painted is not what the screen is showing. Taking it up early would leave the
        // next draw comparing against a picture nobody ever saw, finding nothing to
        // repaint, and calling the bar clean over stale pixels.
        bar.frame = frame;
        bar.presented = Some(surface_now);
        Ok(())
    }

    /// Work out what one bar looks like at its own size and scale.
    ///
    /// Separate from drawing it because the warning below wants the whole app while the
    /// frame is being held, and because a bar's geometry is the only thing that differs:
    /// everything laid out here came from one round of collecting.
    fn lay_out(&mut self, i: usize) -> Frame {
        let height = self
            .content_of(i)
            .map_or(self.bars[i].height, |(_, height)| height) as f32;
        let App {
            bars,
            painter,
            config,
            items,
            native,
            desktop,
            alt,
            pages,
            collapsed,
            collapsed_groups,
            travels,
            waiting,
            spin,
            tray,
            ..
        } = self;
        let bar = &bars[i];
        painter.text.set_scale(bar.scale.max(1) as f32);
        let width = bar.width as f32;
        let inputs = Inputs {
            items,
            native,
            desktop,
            alt,
            pages,
            collapsed,
            collapsed_groups,
            switching: travels.switching(),
            folding: travels.folding(),
            module_folding: travels.module_folding(),
            waiting,
            spin: *spin,
            tray,
            output: bar.name.as_deref(),
        };
        let frame = layout::compute(
            config,
            &inputs,
            width,
            height,
            &mut painter.text,
            bar.pointer_at,
        );
        self.warn_if_nothing_matched(&frame);
        frame
    }

    /// Put a bar on a screen, if the config asks for one there.
    fn add_bar(&mut self, output: wl_output::WlOutput) {
        if self.bars.iter().any(|b| b.output == output) {
            return;
        }
        let info = self.output_state.info(&output);
        let name = info.as_ref().and_then(|i| i.name.clone());
        if !self.config.bar.shows_on(name.as_deref()) {
            log::debug!(
                "not showing on output {}: the config names other screens",
                name.as_deref().unwrap_or("?")
            );
            return;
        }
        // Only a hint for the first buffer, so an unknown width is not worth asking twice
        // about: the pool grows to whatever the compositor configures.
        let width = info
            .as_ref()
            .and_then(|i| i.logical_size)
            .map(|(w, _)| w.max(0) as u32)
            .unwrap_or(1920);
        let scale = info.as_ref().map_or(1, |i| i.scale_factor);
        let span = span_on(&self.config.bar, info.as_ref().and_then(|i| i.logical_size));
        match Bar::new(self, &self.qh, output, name.clone(), width, scale, span) {
            Ok(bar) => {
                log::info!("bar on output {}", name.as_deref().unwrap_or("?"));
                self.bars.push(bar);
                self.no_output_warned = false;
            }
            Err(e) => log::error!("no bar on output {}: {e:#}", name.as_deref().unwrap_or("?")),
        }
    }

    /// Take the bar off a screen that has gone, or that the config no longer wants.
    fn drop_bar(&mut self, output: &wl_output::WlOutput) {
        let Some(i) = self.bars.iter().position(|b| &b.output == output) else {
            return;
        };
        // A menu hangs from a bar's surface, and one being opened is waiting for a screen
        // that will not be there when the rows arrive. Both go with the bar.
        if self.menus.first().is_some_and(|m| &m.output == output)
            || self.opening.as_ref().is_some_and(|(o, ..)| o == output)
        {
            self.close_menus();
        }
        let bar = self.bars.remove(i);
        log::info!("bar off output {}", bar.name.as_deref().unwrap_or("?"));
        self.warn_if_nowhere();
    }

    /// Say once when a config names screens that are not here, which is otherwise a bar
    /// that simply never appears.
    ///
    /// Asked once the compositor has finished listing its outputs, and again whenever one
    /// goes: outputs are announced one at a time, and judging after the first would call a
    /// perfectly good config wrong because the screen it names had not arrived yet.
    pub fn warn_if_nowhere(&mut self) {
        if !self.bars.is_empty() || self.no_output_warned || self.config.bar.outputs.is_empty() {
            return;
        }
        let here: Vec<String> = self
            .output_state
            .outputs()
            .filter_map(|o| self.output_state.info(&o).and_then(|i| i.name))
            .collect();
        log::warn!(
            "no bar on any screen: [bar] outputs names {:?}, and the screens announced so \
             far are {:?}",
            self.config.bar.outputs,
            here
        );
        self.no_output_warned = true;
    }

    /// Which bar a surface belongs to.
    fn bar_of(&self, surface: &wl_surface::WlSurface) -> Option<usize> {
        self.bars
            .iter()
            .position(|b| b.layer.wl_surface() == surface)
    }

    /// Point out a group list that selects nothing, which would otherwise leave a blank bar
    /// with no explanation of why.
    fn warn_if_nothing_matched(&mut self, frame: &Frame) {
        let drawn: usize = frame.groups.iter().map(|g| g.modules.len()).sum();
        if drawn > 0 || self.items.is_empty() || !self.native.is_empty() {
            self.warned_names = None;
            return;
        }
        let names: Vec<String> = self
            .items
            .iter()
            .map(|i| i.id.clone().unwrap_or_else(|| "<unnamed>".to_string()))
            .collect();
        if self.warned_names.as_ref() == Some(&names) {
            return;
        }
        log::warn!(
            "no configured module matched any of the {} item(s) the status provider is \
             sending ({}); groups select items by name, and modules = [\"*\"] takes them all",
            names.len(),
            names.join(", ")
        );
        self.warned_names = Some(names);
    }

    /// Track the pointer, redrawing only when the module under it changes.
    ///
    /// Motion inside one module changes nothing that is drawn, and the bar is meant to sit
    /// idle, so a redraw per motion event would be wasted work.
    fn set_pointer(&mut self, i: usize, at: Option<(f32, f32)>) {
        let bar = &mut self.bars[i];
        let before = bar.frame.hover_key(bar.pointer_at);
        let after = bar.frame.hover_key(at);
        bar.pointer_at = at;
        if before != after {
            // Only the bar under the pointer has changed; the others are showing the same
            // thing they were.
            bar.dirty = true;
            self.draw_if_needed();
        }
    }

    fn on_click(&mut self, i: usize, x: f64, y: f64, button: u32) {
        let Some(i3_button) = i3bar_button(button) else {
            return;
        };
        self.dispatch_click(i, x, y, i3_button);
    }

    fn dispatch_click(&mut self, i: usize, x: f64, y: f64, button: u32) {
        let module = match self.bars[i].frame.click_at(x as f32, y as f32, button) {
            Some(layout::ClickTarget::Group(name)) => {
                let name = name.to_string();
                self.fold_group(name);
                self.invalidate();
                return;
            }
            Some(layout::ClickTarget::Module(module)) => module,
            None => return,
        };
        // Everything the module has to say about this press, taken before anything is
        // done about it: the module is borrowed out of the frame, and acting needs the
        // whole bar.
        let what = gesture(module, button);
        let (mx, my, mw, mh) = (module.x, module.y, module.width, module.height);
        let named = module.name.clone();
        let action = module.action.clone();
        let argv = match what {
            Gesture::Run(button) => module
                .on_click
                .as_ref()
                .and_then(|actions| actions.for_button(button))
                .map(<[String]>::to_vec),
            _ => None,
        };

        match what {
            // A program of the user's own, which the config asked for outright.
            Gesture::Run(_) => {
                if let Some(argv) = argv {
                    self.run(&argv);
                }
            }
            // Asking the source for a fresh reading. A weather script fetched over the
            // network is the case: it is worth a click far more often than it is worth an
            // interval, and the click is what says the answer is wanted now.
            Gesture::Refresh => {
                if let Some(which) = named.as_deref().and_then(|name| self.source_of(name)) {
                    self.refresh_source(&which);
                    self.collect();
                }
            }
            // Turning the pages of a source that said several things at once, which is
            // how one weather module covers three cities.
            Gesture::Page { count, forward } => {
                let Some(name) = named else {
                    return;
                };
                let showing = self.pages.get(&name).copied().unwrap_or(0);
                let next = match forward {
                    true => (showing + 1) % count,
                    false => (showing + count - 1) % count,
                };
                // The first page is held as no entry at all, so a bar scrolled back round
                // to where it started lays out as cheaply as one never scrolled.
                match next {
                    0 => self.pages.remove(&name),
                    next => self.pages.insert(name, next),
                };
                self.invalidate();
            }
            // Moving on to the next wording, and round to the first again.
            Gesture::Alt(views) => {
                let Some(name) = named else {
                    return;
                };
                let from = self.alt.get(&name).copied().unwrap_or(0);
                // The first wording is held as no entry at all, the same as the first page.
                match (from + 1) % views {
                    0 => self.alt.remove(&name),
                    next => self.alt.insert(name.clone(), next),
                };
                // The wording flips at once whether or not anything is animated, so a
                // click is never lost and a module caught part way still knows what it is
                // showing.
                match self.alt_time(&name) {
                    Some(over) => self.travels.start_wording(name, from, over),
                    // Nothing to unwind: a module whose config never asked for a travel
                    // cannot have one in flight, but one whose config changed under a
                    // reload could.
                    None => self.travels.settle_wording(&name),
                }
                self.invalidate();
            }
            // Muting, which the sound server reports back the way it reports a volume
            // changed from anywhere else, so what is drawn is what actually happened.
            Gesture::Mute => self.tell_audio(crate::collect::audio::Command::ToggleMute),
            // Folding a module down to its icon, and unfolding it.
            Gesture::Collapse => {
                let Some(name) = named else {
                    return;
                };
                self.fold_module(name);
                self.invalidate();
            }
            // Nothing on the module wanted the press, so whatever it is showing gets it.
            Gesture::Forward => {
                let Some(action) = action else {
                    return;
                };
                match action {
                    // A module backed by the compositor acts on its own rather than
                    // forwarding.
                    ActionTarget::Desktop(command) => {
                        if button == Button::Left.number() {
                            match &self.desktop_commands {
                                Some(commands) => commands.send(command),
                                None => log::debug!("no compositor to run {command:?}"),
                            }
                        }
                    }
                    ActionTarget::Control { what, step } => self.control(what, step, button),
                    // The application decides what a click means; the bar only says where
                    // it happened, in the coordinates the protocol asks for.
                    ActionTarget::Tray { key } => {
                        // A right click asks for the menu, and so does a left click on an
                        // item that says it is one: several offer no activation at all and
                        // that is how they say so.
                        let item = self.tray.items.iter().find(|i| i.key == key);
                        let wants_menu = item.is_some_and(|i| {
                            i.has_menu && (button == 3 || (button == 1 && i.is_menu))
                        });
                        match wants_menu {
                            true => self.ask_for_menu(i, key, mx, mw),
                            false => self.tell_tray(key, button, x, y),
                        }
                    }
                    ActionTarget::I3Bar { name, instance } => {
                        let event = ClickEvent {
                            name: name.as_deref(),
                            instance: instance.as_deref(),
                            button,
                            x: x as i32,
                            y: y as i32,
                            relative_x: (x as f32 - mx) as i32,
                            relative_y: (y as f32 - my) as i32,
                            width: mw as i32,
                            height: mh as i32,
                        };
                        log::debug!(
                            "click button {button} on block {:?} instance {:?}",
                            event.name,
                            event.instance
                        );
                        if let Some(provider) = self.provider.as_mut() {
                            provider.send_click(&event);
                        }
                    }
                }
            }
        }
    }
}

/// Route a kernel notification to the place that owns the source's next read.
///
/// Kept outside `App` so the important worker-versus-registry decision can be exercised
/// without constructing Wayland objects in a unit test.
fn route_watch_event(
    triggers: &std::collections::HashMap<Which, crate::collect::Trigger>,
    native: &mut Registry,
    event: watch::Event,
) {
    match event {
        watch::Event::Changed(which) => {
            log::debug!("{} changed", which.name());
            request_reading(triggers, native, &which);
        }
        watch::Event::Lost(which) => native.set_watched(&which, false),
    }
}

/// Ask a source wherever its collector lives.
fn request_reading(
    triggers: &std::collections::HashMap<Which, crate::collect::Trigger>,
    native: &mut Registry,
    which: &Which,
) {
    match triggers.get(which) {
        Some(trigger) => trigger.ask(),
        None => native.refresh(which),
    }
}

// ---------------------------------------------------------------------------
// Wayland handlers
// ---------------------------------------------------------------------------

impl CompositorHandler for App {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        new_factor: i32,
    ) {
        let Some(i) = self.bar_of(surface) else {
            return;
        };
        if new_factor.max(1) != self.bars[i].scale {
            self.bars[i].scale = new_factor.max(1);
            self.bars[i].dirty = true;
            self.draw_if_needed();
        }
    }

    fn transform_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _transform: wl_output::Transform,
    ) {
    }

    fn frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        _time: u32,
    ) {
        if let Some(i) = self.bar_of(surface) {
            self.bars[i].frame_pending = false;
        }
        self.draw_if_needed();
    }

    fn surface_enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }
}

impl LayerShellHandler for App {
    /// One surface has been taken away, which is a screen going rather than the bar
    /// stopping: the rest keep drawing, and the connection ending is what ends dbar.
    fn closed(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, layer: &LayerSurface) {
        let output = self
            .bar_of(layer.wl_surface())
            .map(|i| self.bars[i].output.clone());
        if let Some(output) = output {
            self.drop_bar(&output);
        }
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _serial: u32,
    ) {
        let Some(i) = self.bar_of(layer.wl_surface()) else {
            return;
        };
        let bar = &mut self.bars[i];
        let (w, h) = configure.new_size;
        if w != 0 {
            bar.width = w;
        }
        if h != 0 {
            bar.height = h;
        }
        bar.configured = true;
        // A configure invalidates any pending frame callback expectation.
        bar.frame_pending = false;
        bar.dirty = true;
        self.draw_if_needed();
    }
}

impl SeatHandler for App {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }

    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}

    fn new_capability(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Pointer && self.pointer.is_none() {
            match self.seat_state.get_pointer(qh, &seat) {
                Ok(pointer) => {
                    self.pointer = Some(pointer);
                    // Kept because a menu's grab is taken on the seat, not the pointer.
                    self.seat = Some(seat);
                }
                Err(e) => log::warn!("could not get a pointer: {e}"),
            }
        }
    }

    fn remove_capability(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Pointer
            && let Some(pointer) = self.pointer.take()
        {
            pointer.release();
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl PointerHandler for App {
    fn pointer_frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _pointer: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        for event in events {
            let (x, y) = event.position;
            // A menu is a surface of its own, and while one is open it is where the
            // pointer usually is.
            if let Some(menu) = self.menu_of(&event.surface) {
                match event.kind {
                    PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                        self.menu_pointer(menu, Some((x as f32, y as f32)));
                    }
                    PointerEventKind::Leave { .. } => self.menu_pointer(menu, None),
                    PointerEventKind::Press { serial, .. } => self.last_press = Some(serial),
                    PointerEventKind::Release {
                        button: BTN_LEFT, ..
                    } => self.menu_click(menu, (x as f32, y as f32)),
                    _ => {}
                }
                continue;
            }
            let Some(i) = self.bar_of(&event.surface) else {
                continue;
            };
            // Frames are laid out from the bar's own top, which a hiding bar's margin pushes
            // down inside its surface.
            let y = y - self.content_of(i).map_or(0, |(offset, _)| offset) as f64;
            match event.kind {
                PointerEventKind::Enter { .. } => {
                    self.pointer_entered(i);
                    self.set_pointer(i, Some((x as f32, y as f32)));
                }
                PointerEventKind::Motion { .. } => {
                    self.set_pointer(i, Some((x as f32, y as f32)));
                }
                PointerEventKind::Leave { .. } => {
                    self.set_pointer(i, None);
                    self.pointer_left(i);
                }
                PointerEventKind::Press { button, serial, .. } => {
                    // Kept because a menu may be about to be opened, and a grab can only
                    // be asked for with the serial of the press that opened it.
                    self.last_press = Some(serial);
                    self.on_click(i, x, y, button);
                }
                PointerEventKind::Axis { vertical, .. } => {
                    let steps = steps_of(&vertical, &mut self.bars[i].scrolled);
                    // i3bar encodes scroll as buttons 4 (up) and 5 (down).
                    let button = match steps.is_negative() {
                        true => SCROLL_UP,
                        false => SCROLL_DOWN,
                    };
                    for _ in 0..steps.unsigned_abs() {
                        self.dispatch_click(i, x, y, button);
                    }
                }
                _ => {}
            }
        }
    }
}

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, output: wl_output::WlOutput) {
        self.add_bar(output);
    }

    /// A screen has changed: its name may have only just arrived, and with it the answer
    /// to whether this config wanted a bar there at all.
    fn update_output(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        let info = self.output_state.info(&output);
        let name = info.as_ref().and_then(|info| info.name.clone());
        match self.bars.iter().position(|b| b.output == output) {
            Some(i) if self.config.bar.shows_on(name.as_deref()) => {
                // A screen that changed size, or whose size has only just arrived, wants its
                // width worked out again. The compositor answers with a configure, and that
                // is what redraws.
                let span = span_on(
                    &self.config.bar,
                    info.as_ref().and_then(|info| info.logical_size),
                );
                if self.bars[i].span != span {
                    place(
                        &self.bars[i].layer,
                        &self.config.bar,
                        span,
                        self.bars[i].hidden(),
                    );
                    self.bars[i].layer.commit();
                    self.bars[i].span = span;
                }
                if self.bars[i].name != name {
                    // The workspaces a bar lists follow its name, so a bar that has just
                    // learned one is showing the wrong screen's until it draws again.
                    self.bars[i].name = name;
                    self.bars[i].dirty = true;
                    self.draw_if_needed();
                }
            }
            Some(_) => self.drop_bar(&output),
            None => self.add_bar(output),
        }
    }

    fn output_destroyed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        self.drop_bar(&output);
    }
}

impl PopupHandler for App {
    fn configure(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        popup: &Popup,
        configure: PopupConfigure,
    ) {
        let Some(index) = self.menu_of(popup.wl_surface()) else {
            return;
        };
        let menu = &mut self.menus[index];
        if configure.width > 0 {
            menu.width = configure.width as u32;
        }
        if configure.height > 0 {
            menu.height = configure.height as u32;
        }
        menu.configured = true;
        menu.dirty = true;
        self.draw_menus();
    }

    /// The compositor took the menu away, which is what a click anywhere else looks like.
    fn done(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, popup: &Popup) {
        if let Some(index) = self.menu_of(popup.wl_surface()) {
            // Everything opened from it goes with it, innermost first.
            close_below(&mut self.menus, index);
            if index == 0 {
                self.menu_intent = None;
                self.menus_closed();
            }
        }
    }
}

impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for App {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState];
}

delegate_registry!(App);
smithay_client_toolkit::delegate_dispatch2!(App);

/// Map a Linux button code onto the i3bar protocol's button numbering.
fn i3bar_button(code: u32) -> Option<u32> {
    match code {
        BTN_LEFT => Some(1),
        BTN_MIDDLE => Some(2),
        BTN_RIGHT => Some(3),
        _ => None,
    }
}

/// What a press or a wheel notch on a module means.
///
/// Deciding is kept apart from doing: what a gesture means is about the module the pointer
/// landed on and nothing else, so it can be checked without a compositor, while acting on
/// it needs the whole bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Gesture {
    /// Run the program the config gave this button.
    Run(Button),
    /// Read the module's source again.
    Refresh,
    /// Turn to another of the readings its source published, of `count` in all.
    Page { count: usize, forward: bool },
    /// Move on to the next of `views` wordings.
    Alt(usize),
    /// Fold the module down to its icon, or unfold it.
    Collapse,
    /// Mute what the module is showing, or unmute it.
    Mute,
    /// Nothing here wanted it; whatever the module is showing gets it.
    Forward,
}

/// What this button does on this module.
///
/// A program of the user's own comes first: it is the one thing on a module that the
/// config asked for outright, so nothing built in may quietly take the button out from
/// under it. Two claims on one button never reach here - that is a startup error - so the
/// order below only decides between things that cannot collide.
fn gesture(module: &PlacedModule, button: u32) -> Gesture {
    if let Some(pressed) = button_of(button)
        && module
            .on_click
            .as_ref()
            .is_some_and(|actions| actions.for_button(pressed).is_some())
    {
        return Gesture::Run(pressed);
    }
    // Muting comes before the name test: it acts on the sound server rather than on
    // anything the bar remembers against a module, so a volume module that is otherwise
    // anonymous still answers to it.
    if let Some(mute) = module.mute
        && button == mute.number()
    {
        return Gesture::Mute;
    }
    // The rest are remembered against the module by name, so a module the frame did not
    // name has nothing here to do.
    if module.name.is_none() {
        return Gesture::Forward;
    }
    if let Some(refresh) = module.refresh
        && button == refresh.number()
    {
        return Gesture::Refresh;
    }
    // The wheel is not a button, so paging takes nothing away from what the presses do; a
    // module whose source published one reading has nothing to turn and lets it through.
    if let Some(count) = module.paged
        && matches!(button, SCROLL_UP | SCROLL_DOWN)
    {
        return Gesture::Page {
            count: count.max(1),
            forward: button == SCROLL_DOWN,
        };
    }
    if let Some(views) = module.alt
        && button == module.alt_button.number()
    {
        return Gesture::Alt(views.max(1));
    }
    if module.collapsible && button == module.collapse_button.number() {
        return Gesture::Collapse;
    }
    Gesture::Forward
}

/// Map the i3bar protocol's numbering back onto the buttons a config can name.
///
/// Scroll notches arrive here as 4 and 5 and have no name in the config, because a notch
/// is a step in a direction rather than a press.
fn button_of(number: u32) -> Option<Button> {
    match number {
        1 => Some(Button::Left),
        2 => Some(Button::Middle),
        3 => Some(Button::Right),
        _ => None,
    }
}

/// How many whole steps a scroll event is worth, carrying the remainder in `carried`.
///
/// The three ways a compositor can describe scrolling all reduce to steps, because a step
/// is what the bar acts on. `value120` is what a modern one sends and counts 120 to a
/// notch, however finely the wheel itself reports; `discrete` is the older whole-notch
/// form; and a touchpad has neither, so its pixels are divided by how far a finger should
/// travel for one step.
///
/// Acting on every event instead is what made a flick of the wrist thirty adjustments: a
/// high-resolution wheel sends eight events to the notch and a touchpad sends a stream of
/// fractions. What does not reach a whole step is carried, so slow scrolling still arrives,
/// and it is dropped when the direction changes so a scroll back does not start part-way.
fn steps_of(axis: &AxisScroll, carried: &mut f64) -> i32 {
    /// What `value120` counts to one notch.
    const WHEEL_NOTCH: f64 = 120.0;
    /// How far a finger travels for one step, in the pixels a touchpad reports.
    const TOUCHPAD_STEP: f64 = 15.0;

    let moved = if axis.value120 != 0 {
        f64::from(axis.value120) / WHEEL_NOTCH
    } else if axis.discrete != 0 {
        f64::from(axis.discrete)
    } else {
        axis.absolute / TOUCHPAD_STEP
    };

    if axis.stop || moved == 0.0 {
        *carried = 0.0;
        return 0;
    }
    if *carried != 0.0 && carried.is_sign_negative() != moved.is_sign_negative() {
        *carried = 0.0;
    }

    *carried += moved;
    let whole = carried.trunc();
    *carried -= whole;
    whole as i32
}

#[cfg(test)]
mod tests;
