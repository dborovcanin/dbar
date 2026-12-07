//! Declarative TOML configuration and the style cascade.
//!
//! Parsing happens in two steps: serde fills the `raw` structs, then `resolve` turns
//! `$name` color references and style names into concrete values so that nothing downstream
//! has to do lookups while rendering.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use serde::Deserialize;

use crate::collect::Which;
use crate::color::Color;
use crate::format::Format;
// The shapes a config names live with the renderer that draws them, not here: a `Frame`
// carries them, and nothing below one may reach into a config. Re-exported so that a
// config is still read and written in one vocabulary.
pub use crate::geometry::{Direction, EdgeShape, Edges, SeparatorShape};
use crate::icon::Icon;
use crate::status::{Control, FieldSpec, Fields, State};

pub const DEFAULT_CONFIG: &str = include_str!("../examples/config.toml");

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Edge {
    Top,
    Bottom,
}

/// Which layer-shell layer the bar sits on, and so what it is drawn over.
///
/// `top` is above ordinary windows and below fullscreen-style overlays, which is what a bar
/// normally wants. `bottom` puts the bar under floating windows, so one can be dragged over
/// it; `overlay` puts it above everything, including screen lockers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BarLayer {
    Background,
    Bottom,
    Top,
    Overlay,
}

/// Where a module's content comes from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Source {
    /// Something dbar measures itself.
    Native(Which),
    /// A block from an external status provider, matched by name.
    #[default]
    Provider,
    /// The title of the focused window, on this screen or in the session.
    Window(Scope),
    /// One entry per workspace, expanded at layout time.
    Workspaces(WorkspaceView),
    /// The active keyboard layout, with the short forms the module gives its layouts.
    Language(BTreeMap<String, String>),
    /// The binding mode the compositor is in.
    Mode,
    /// One entry per application in the system tray, expanded at layout time.
    Tray(TrayView),
}

/// Which tray items a module shows, and in what order.
///
/// An application decides when its icon matters, and the protocol has a word for one that
/// does not: `Passive`. Some applications sit there permanently passive, which is theirs
/// to decide and the bar's to ignore if the config says so.
///
/// Order is the other half. Items arrive as their applications start, so a bar that has
/// been up for a day is in start-up order and a bar restarted at lunch is in another one.
/// Naming the ones that matter pins those; everything else keeps arriving after them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrayView {
    pub show_passive: bool,
    /// Item ids, first to last. An id the tray does not have costs nothing.
    pub order: Vec<String>,
}

/// Which workspaces a module shows and the bar-owned decoration beside each name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkspaceView {
    pub scope: Scope,
    /// Workspace name to decoration. `default` is used when no exact name is present.
    /// A workspace mapped to nothing wears nothing, which is what `none` writes.
    pub icons: BTreeMap<String, Option<IconSpec>>,
}

impl WorkspaceView {
    pub fn icon(&self, name: &str) -> Option<&Option<IconSpec>> {
        self.icons.get(name).or_else(|| self.icons.get("default"))
    }
}

/// An icon a config asked for: dbar's own vector geometry, or ordinary shaped text.
///
/// One notion everywhere an icon can be written. `$name` is a built-in, drawn as geometry
/// that scales with `icon_size`; anything else is text, shaped with the font beside the
/// wording, which is how an icon font's glyph or an emoji gets onto the bar.
///
/// The text arm is shared rather than owned because a `Style` is cloned per module per
/// frame, and a glyph that allocated on the way would be paid for on every redraw.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IconSpec {
    Native(Icon),
    Text(std::sync::Arc<str>),
}

impl IconSpec {
    /// Read one written icon: `none` for no icon, `$name` for a built-in, anything
    /// else as text.
    ///
    /// Every slot that takes an icon reads it through here, so the three answers mean the
    /// same thing in a style, a state, a collapsed table and a workspace mapping alike.
    /// `none` in particular: it was once absence in a style and the literal word in a
    /// workspace, which is exactly the kind of difference the one notion exists to remove.
    ///
    /// A misspelled `$name` is a startup error, which is the whole reason the sigil is
    /// there: without it there is no telling a typo from a glyph nobody can see.
    pub fn parse(spec: &str) -> Result<Option<IconSpec>> {
        match spec.strip_prefix('$') {
            Some(native) => Icon::parse(native)
                .map(|icon| Some(IconSpec::Native(icon)))
                .ok_or_else(|| anyhow!("unknown native icon \"${native}\"")),
            None if spec == "none" => Ok(None),
            None => Ok(Some(IconSpec::Text(spec.into()))),
        }
    }
}

impl TrayView {
    /// Whether this item is one the config asked to see.
    pub fn shows(&self, status: crate::tray::Status) -> bool {
        self.show_passive || status != crate::tray::Status::Passive
    }

    /// Where an item sits: the position the config gave its id, or after everything named.
    pub fn rank(&self, id: &str) -> usize {
        self.order
            .iter()
            .position(|named| named == id)
            .unwrap_or(usize::MAX)
    }
}

impl Source {
    /// What a format written against this source may name.
    pub fn fields(&self) -> &'static [FieldSpec] {
        match self {
            Source::Native(which) => which.fields(),
            Source::Provider => crate::status::i3bar::FIELDS,
            Source::Window(_) => crate::desktop::WINDOW_FIELDS,
            Source::Workspaces(_) => crate::desktop::WORKSPACE_FIELDS,
            Source::Language(_) => crate::desktop::LANGUAGE_FIELDS,
            Source::Mode => crate::desktop::MODE_FIELDS,
            Source::Tray(_) => crate::tray::FIELDS,
        }
    }

    /// What the module says when the config does not give it a format.
    ///
    /// Each source has one thing it is obviously for, so the common case needs no `format`
    /// line at all.
    fn default_format(&self) -> &'static str {
        match self {
            Source::Native(which) => which.default_format(),
            Source::Provider => "$text",
            Source::Window(_) => "$title",
            Source::Workspaces(_) => "$name",
            Source::Language(_) => " $short ",
            Source::Mode => " $mode ",
            // A tray item is its icon; the application's name beside every one of them
            // would be a row of words where a row of pictures was asked for.
            Source::Tray(_) => "",
        }
    }
}

/// How much of the session a module drawn from the compositor is about.
///
/// A bar exists once per screen, so a workspace list is about that screen and so is the
/// window title above it. Naming the session instead gives every bar the same thing, which
/// is what a single-screen configuration always had.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    /// Only what is on the screen this bar is on.
    #[default]
    Output,
    /// Everything, whichever screen it is on.
    Session,
}

/// The kind a command module says one of its fields will hold.
fn field_kind(name: &str) -> Result<crate::status::Kind> {
    use crate::status::{Kind, Unit};
    match name {
        "number" => Ok(Kind::Num(Unit::None)),
        "percent" => Ok(Kind::Num(Unit::Percent)),
        "text" => Ok(Kind::Text),
        other => bail!("{other:?} is not a field kind; use number, percent or text"),
    }
}

/// The word a field kind is written as in the config, for a message about two of them.
fn kind_word(kind: crate::status::Kind) -> &'static str {
    use crate::status::{Kind, Unit};
    match kind {
        Kind::Num(Unit::Percent) => "percent",
        Kind::Num(_) => "number",
        _ => "text",
    }
}

/// Give every module built on one command the fields all of them declared.
///
/// Two modules naming the same program on the same schedule share one process and one
/// reading, and the declared fields are not part of what tells two commands apart. The
/// process is spawned with one module's schema, so anything only the other module
/// declared was parsed out of the output and dropped: the module validated, ran, and drew
/// nothing. The schemas are unioned here instead, so the shared reading carries every
/// field any of them asked for.
///
/// A name two of them disagree about the kind of is a config error rather than a silent
/// choice between the two, and says which modules to look at.
fn share_command_fields(positions: &mut [Position; 3]) -> Result<()> {
    use crate::collect::{CommandSpec, Which};

    // `mixed` says whether the modules on one command declared the same schema, which is
    // the ordinary case: they then keep the slice the config already leaked for them.
    struct Union {
        fields: Vec<(FieldSpec, String)>,
        first: &'static [FieldSpec],
        mixed: bool,
    }

    let mut shared: HashMap<CommandSpec, Union> = HashMap::new();
    for module in positions
        .iter()
        .flat_map(|p| &p.groups)
        .flat_map(|g| &g.modules)
    {
        let Source::Native(Which::Command(spec)) = &module.source else {
            continue;
        };
        let entry = shared.entry(spec.clone()).or_insert_with(|| Union {
            fields: Vec::new(),
            first: spec.fields,
            mixed: false,
        });
        let same = entry.first.len() == spec.fields.len()
            && std::iter::zip(entry.first, spec.fields)
                .all(|(a, b)| a.name == b.name && a.kind == b.kind);
        entry.mixed |= !same;
        let union = &mut entry.fields;
        for declared in spec.fields {
            match union.iter().find(|(f, _)| f.name == declared.name) {
                Some((seen, first)) if seen.kind != declared.kind => bail!(
                    "modules {first:?} and {:?} run the same command on the same schedule, \
                     so they share one reading, but {first:?} declares field {:?} as {} and \
                     {:?} declares it as {}",
                    module.name,
                    declared.name,
                    kind_word(seen.kind),
                    module.name,
                    kind_word(declared.kind),
                ),
                Some(_) => {}
                None => union.push((*declared, module.name.clone())),
            }
        }
    }

    // Leaked per shared command while the config is read, the same as the schemas it is
    // built from, so the fields stay `'static` for the thread that parses the output - and
    // the same handful of bytes per reload as those, for the same reason.
    let unions: HashMap<CommandSpec, &'static [FieldSpec]> = shared
        .into_iter()
        .filter(|(_, union)| union.mixed)
        .map(|(spec, union)| {
            let fields: Vec<FieldSpec> = union.fields.into_iter().map(|(f, _)| f).collect();
            let leaked: &'static [FieldSpec] = Box::leak(fields.into_boxed_slice());
            (spec, leaked)
        })
        .collect();

    for module in positions
        .iter_mut()
        .flat_map(|p| &mut p.groups)
        .flat_map(|g| &mut g.modules)
    {
        let Source::Native(Which::Command(spec)) = &mut module.source else {
            continue;
        };
        if let Some(fields) = unions.get(spec) {
            spec.fields = fields;
        }
    }
    Ok(())
}

/// Where a separator takes its colour from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SeparatorColor {
    /// The background of the module before the separator - classic Powerline.
    Previous,
    /// The background of the module after it.
    Next,
    /// The foreground of the module before it.
    Foreground,
    /// The group background.
    Background,
    Fixed(Color),
}

// ---------------------------------------------------------------------------
// Raw (as written in TOML)
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    #[serde(default)]
    bar: RawBar,
    #[serde(default)]
    menu: RawMenu,
    #[serde(default, rename = "i3bar")]
    i3bar: RawI3Bar,
    #[serde(default)]
    colors: HashMap<String, String>,
    #[serde(default)]
    left: RawPosition,
    #[serde(default)]
    center: RawPosition,
    #[serde(default)]
    right: RawPosition,
    #[serde(default, rename = "style")]
    styles: HashMap<String, RawStyle>,
    #[serde(default, rename = "group")]
    groups: HashMap<String, RawGroup>,
    #[serde(default, rename = "module")]
    modules: HashMap<String, RawModule>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawBar {
    #[serde(default = "default_height")]
    height: u32,
    #[serde(default = "default_edge")]
    position: Edge,
    /// Where the bar sits in the compositor's stack. Defaults to above ordinary windows.
    #[serde(default = "default_layer")]
    layer: BarLayer,
    /// Space kept clear around the bar: one number for every side, or a table naming them.
    #[serde(default)]
    margin: Option<RawSides<i32>>,
    /// Space inside the bar's own ground, around the runs of groups. Written like `margin`.
    #[serde(default)]
    padding: Option<RawSides<f32>>,
    /// How wide the bar may be: logical pixels, or a share of the screen. Absent is every
    /// pixel between the screen's sides.
    width: Option<RawWidth>,
    #[serde(default = "default_gap")]
    gap: f32,
    #[serde(default = "default_font")]
    font: String,
    /// Families to draw characters `font` has no glyph for. Empty means dbar chooses.
    #[serde(default)]
    fallback: Vec<String>,
    /// Base icon size; defaults to a multiple of the font size.
    icon_size: Option<f32>,
    #[serde(default)]
    background: RawBarBackground,
    /// Reserve space so windows are not covered. Defaults to on, and to off for a bar that
    /// hides; kept optional so that asking for both can be refused rather than ignored.
    exclusive: Option<bool>,
    /// Keep the bar out of sight until the pointer reaches its edge.
    #[serde(default)]
    autohide: bool,
    /// How long after the pointer leaves the bar hides again.
    autohide_delay: Option<String>,
    /// The realtime signal, counted from SIGRTMIN, that pins a hiding bar in view or lets
    /// it hide again.
    autohide_signal: Option<i32>,
    /// The realtime signal, counted from SIGRTMIN, that makes dbar read its config file
    /// again. Absent means the bar watches for nothing and keeps no listener for it.
    reload_signal: Option<i32>,
    /// Which screens to appear on, named the way the compositor names them: "DP-1".
    /// Empty, or a single "*", is every screen there is and every one plugged in later.
    #[serde(default)]
    outputs: Vec<String>,
    /// The icon theme a tray item's named icon is looked for in, before the fallback theme
    /// every application installs into.
    #[serde(default = "default_icon_theme")]
    icon_theme: String,
}

/// How long a command gets to answer before it is stopped.
///
/// Long enough that a script fetching something over a slow network still gets there, and
/// short enough that one which never will does not sit in front of a spinner forever - a
/// module that is waiting animates, and animating is the one thing this bar is not
/// supposed to do at rest.
const DEFAULT_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

fn default_icon_theme() -> String {
    "hicolor".to_string()
}

/// The menu a tray item opens, as written.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawMenu {
    /// What the menu is made of. Defaults to the bar's own background, so a menu looks
    /// like the bar it came out of without being told to.
    background: Option<String>,
    foreground: Option<String>,
    /// The row under the pointer.
    highlight: Option<String>,
    highlight_foreground: Option<String>,
    /// What a row that cannot be chosen is written in.
    disabled: Option<String>,
    separator: Option<String>,
    #[serde(default = "default_menu_padding")]
    padding: f32,
    #[serde(default = "default_menu_radius")]
    radius: f32,
    /// How wide a menu may get before its labels are cut short.
    #[serde(default = "default_menu_width")]
    max_width: f32,
}

impl Default for RawMenu {
    fn default() -> Self {
        RawMenu {
            background: None,
            foreground: None,
            highlight: None,
            highlight_foreground: None,
            disabled: None,
            separator: None,
            padding: default_menu_padding(),
            radius: default_menu_radius(),
            max_width: default_menu_width(),
        }
    }
}

fn default_menu_padding() -> f32 {
    8.0
}

fn default_menu_radius() -> f32 {
    8.0
}

fn default_menu_width() -> f32 {
    360.0
}

/// `on_click` as written: a program per button, each an argv.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawClickActions {
    #[serde(default)]
    left: Vec<String>,
    #[serde(default)]
    middle: Vec<String>,
    #[serde(default)]
    right: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawBarBackground {
    #[serde(default)]
    color: Option<String>,
    #[serde(default)]
    radius: f32,
}

/// A bar width as written: a bare number is pixels, and a string is a share of the screen.
///
/// Pixels are read signed so that a negative width is refused by name rather than by
/// serde saying the value matched neither shape.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawWidth {
    Pixels(i64),
    Share(String),
}

/// Space around or inside a bar as written: a bare number is every side, and a table names
/// the sides it wants, leaving the rest at nothing.
#[derive(Debug, Clone)]
enum RawSides<T> {
    All(T),
    Each(RawEachSide<T>),
}

/// Written by hand rather than untagged, so a misspelt side is reported as one instead of
/// as a value that matched neither shape.
impl<'de, T: Deserialize<'de>> Deserialize<'de> for RawSides<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::value::MapAccessDeserializer;
        use serde::de::{Error, IntoDeserializer, MapAccess, Visitor};
        use std::marker::PhantomData;

        struct Sides<T>(PhantomData<T>);

        impl<'de, T: Deserialize<'de>> Visitor<'de> for Sides<T> {
            type Value = RawSides<T>;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a number for every side, or a table of top, right, bottom, left")
            }

            fn visit_i64<E: Error>(self, v: i64) -> Result<Self::Value, E> {
                T::deserialize(v.into_deserializer()).map(RawSides::All)
            }

            fn visit_u64<E: Error>(self, v: u64) -> Result<Self::Value, E> {
                T::deserialize(v.into_deserializer()).map(RawSides::All)
            }

            fn visit_f64<E: Error>(self, v: f64) -> Result<Self::Value, E> {
                T::deserialize(v.into_deserializer()).map(RawSides::All)
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                RawEachSide::deserialize(MapAccessDeserializer::new(map)).map(RawSides::Each)
            }
        }

        deserializer.deserialize_any(Sides(PhantomData))
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEachSide<T> {
    top: Option<T>,
    right: Option<T>,
    bottom: Option<T>,
    left: Option<T>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawI3Bar {
    #[serde(default = "default_i3bar_command")]
    command: String,
    #[serde(default)]
    args: Vec<String>,
    /// Names for the provider's blocks, in the order it emits them.
    #[serde(default)]
    names: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPosition {
    #[serde(default)]
    groups: Vec<String>,
    separator: Option<RawSeparator>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawStyle {
    background: Option<String>,
    foreground: Option<String>,
    padding: Option<RawSides<f32>>,
    radius: Option<f32>,
    border: Option<f32>,
    border_color: Option<String>,
    min_width: Option<f32>,
    max_width: Option<f32>,
    icon: Option<String>,
    icon_size: Option<f32>,
    /// Space between an icon and the text beside it. Defaults to a share of the icon.
    icon_gap: Option<f32>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCollapsedStyle {
    style: Option<String>,
    #[serde(flatten)]
    overrides: RawStyle,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawGroup {
    #[serde(default)]
    collapsible: bool,
    collapse_button: Option<Button>,
    /// How long the fold takes. Absent means it happens between one frame and the next.
    collapse_animation: Option<String>,
    collapsed: Option<RawCollapsedStyle>,
    #[serde(default)]
    modules: Vec<String>,
    background: Option<String>,
    opacity: Option<f32>,
    #[serde(default)]
    radius: f32,
    #[serde(default)]
    border: f32,
    border_color: Option<String>,
    #[serde(default)]
    padding: f32,
    #[serde(default)]
    spacing: f32,
    separator: Option<RawSeparator>,
    edges: Option<RawEdges>,
    ends: Option<RawEnds>,
}

/// `[group.*.ends]`: the transition drawn where the group meets the bar.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEnds {
    #[serde(default)]
    left: SeparatorShape,
    #[serde(default)]
    right: SeparatorShape,
    /// Falls back to the width of the group's own separators.
    width: Option<f32>,
    overlap: Option<f32>,
    /// Optional orientation for caps, independent of the internal separators.
    direction: Option<Direction>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSeparator {
    #[serde(default)]
    shape: SeparatorShape,
    #[serde(default = "default_separator_width")]
    width: f32,
    #[serde(default)]
    direction: Direction,
    #[serde(default = "default_separator_color")]
    color: String,
    #[serde(default)]
    overlap: f32,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEdges {
    #[serde(default)]
    left: EdgeShape,
    #[serde(default)]
    right: EdgeShape,
    /// Falls back to the group's own `radius`.
    radius: Option<f32>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawModule {
    /// Name of a `[style.*]` table to inherit from.
    style: Option<String>,
    /// Where the content comes from: something dbar measures, an external provider, or
    /// the compositor.
    source: Option<String>,
    /// What the module says, written against the source's fields.
    format: Option<String>,
    /// Further wordings, which a left click moves through and back round. One is written
    /// as a string; several as a list.
    format_alt: Option<RawAlt>,
    /// How long the module takes to travel between two of those wordings: "150ms".
    alt_animation: Option<String>,
    /// How often to read, for a source dbar measures itself: "2s", "500ms", "1m".
    interval: Option<String>,
    /// Which filesystem a `disk` module is about. Defaults to the root.
    path: Option<String>,
    /// Which interface a `network` module watches. Defaults to whichever is up.
    interface: Option<String>,
    /// Which hwmon chip a `temperature` module reads. Defaults to the processor's own.
    chip: Option<String>,
    /// What a `language` module calls each layout, keyed by the name xkb gives it.
    /// A layout named here is what `$short` says; anything else is abbreviated.
    #[serde(default)]
    layouts: BTreeMap<String, String>,
    /// Native or textual icons for `workspaces`, keyed by name, with optional default.
    #[serde(default)]
    icons: BTreeMap<String, String>,
    /// How much of the session a compositor module is about: `output`, which is the screen
    /// this bar is on, or `session`. Defaults to the screen.
    scope: Option<Scope>,
    /// Whether a `tray` module draws the items whose applications say they are passive.
    /// Defaults to showing them, which is what the bar always did.
    show_passive: Option<bool>,
    /// The ids a `tray` module puts first, in the order it puts them. Everything else
    /// follows, in the order the applications registered.
    #[serde(default)]
    order: Vec<String>,
    /// A command module's argv. Executed directly: dbar never inserts a shell.
    #[serde(default)]
    command: Vec<String>,
    /// Further arguments for that command, in the order it reads them. Separate from
    /// `command` because these are the knobs: what the program is stays put while where
    /// it looks, what units it answers in and what key it uses are changed here.
    #[serde(default)]
    params: Vec<String>,
    /// Whether every line the command prints is a reading of its own, which the wheel
    /// scrolls between. Without it the last line is the answer.
    #[serde(default)]
    pages: bool,
    /// How long the command is given to answer before it is stopped: "10s", "1m".
    timeout: Option<String>,
    /// What that command publishes, and what kind each is: `number`, `percent` or `text`.
    #[serde(default)]
    fields: BTreeMap<String, String>,
    /// Read this module's source again on SIGRTMIN+N.
    signal: Option<i32>,
    /// What one scroll notch over this module is worth: "5%". Only for the sources dbar
    /// can change as well as read.
    scroll: Option<String>,
    /// Whether clicks on this module operate what it is showing. Only for a player, whose
    /// buttons are play, pause and skip rather than a step in either direction.
    controls: Option<bool>,
    /// Whether a right click folds this module down to its icon, and back.
    collapsible: Option<bool>,
    /// Which button moves through `format_alt`. Defaults to the left.
    alt_button: Option<Button>,
    /// Which button folds the module down to its icon. Defaults to the right.
    collapse_button: Option<Button>,
    /// How long the fold takes: "150ms". Absent folds between one frame and the next.
    collapse_animation: Option<String>,
    /// What the module wears folded down, when that should differ from what it wears open.
    collapsed: Option<RawCollapsedStyle>,
    /// Which button reads this module's source again. No default: a button is claimed
    /// only where the config asks for one.
    refresh_button: Option<Button>,
    /// Which button mutes and unmutes. Defaults to the middle, and means nothing on a
    /// module that is not showing the volume.
    mute_button: Option<Button>,
    /// What to run when this module is clicked, by button.
    on_click: Option<RawClickActions>,
    /// Conditional restyling, keyed on the block's value or its urgent flag.
    #[serde(default)]
    /// Ordered by name, and tried in that order: the first rule that matches is the one
    /// that applies, so a `HashMap` here would pick a different winner between runs
    /// whenever two rules can be true at once.
    states: BTreeMap<String, RawState>,
    #[serde(flatten)]
    overrides: RawStyle,
}

/// `format_alt` is one wording or a list of them, because a module with a single second
/// wording should not have to be written as a list of one.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawAlt {
    One(String),
    Several(Vec<String>),
}

impl RawAlt {
    fn written(&self) -> &[String] {
        match self {
            RawAlt::One(one) => std::slice::from_ref(one),
            RawAlt::Several(several) => several,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawState {
    /// Name of a `[style.*]` table whose keys are applied over the module's own.
    style: Option<String>,
    /// Matches when the source itself rates what it is reporting this way: "good",
    /// "warning", "critical", "error".
    state: Option<String>,
    /// The field a bound applies to. Without it, `above` and `below` read whichever value
    /// the source nominated as the one it is mainly about.
    field: Option<String>,
    /// Matches when the named field reads exactly this, ignoring case.
    equals: Option<String>,
    /// Matches when every field named here reads exactly what it is paired with, ignoring
    /// case. `field` and `equals` say one thing about one field; this says several, for the
    /// states that are a combination rather than a single reading.
    fields: Option<BTreeMap<String, String>>,
    /// Matches when the block's percentage is under this.
    below: Option<f32>,
    /// Matches when the block's percentage is over this.
    above: Option<f32>,
    /// Matches when the provider marks the block urgent.
    #[serde(default)]
    urgent: bool,
    /// Matches while the pointer is over the module.
    #[serde(default)]
    hover: bool,
    /// Matches the focused workspace.
    #[serde(default)]
    focused: bool,
    /// Matches a workspace shown on some output.
    #[serde(default)]
    visible: bool,
    /// Matches while the module is showing one of its `format_alt` wordings: `true` for
    /// any of them, or a number for one, counted from 1.
    alt: Option<RawShowing>,
    /// Matches when the module's text contains this.
    contains: Option<String>,
    /// Remove the matched text from what is drawn.
    #[serde(default)]
    strip: bool,
    #[serde(flatten)]
    overrides: RawStyle,
}

/// `alt = true` is any further wording and `alt = 2` is one of them, because a rule for a
/// module with a single second wording should not have to count to one.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(untagged)]
enum RawShowing {
    Any(bool),
    Nth(i64),
}

fn default_height() -> u32 {
    34
}
fn default_edge() -> Edge {
    Edge::Top
}
fn default_layer() -> BarLayer {
    BarLayer::Top
}
fn default_gap() -> f32 {
    6.0
}
fn default_font() -> String {
    "sans-serif 10".to_string()
}
fn default_i3bar_command() -> String {
    "i3status-rs".to_string()
}
fn default_separator_width() -> f32 {
    10.0
}
fn default_separator_color() -> String {
    "previous".to_string()
}

impl Default for RawBar {
    fn default() -> Self {
        RawBar {
            height: default_height(),
            position: default_edge(),
            layer: default_layer(),
            margin: None,
            padding: None,
            width: None,
            gap: default_gap(),
            font: default_font(),
            fallback: Vec::new(),
            icon_size: None,
            background: RawBarBackground::default(),
            exclusive: None,
            autohide: false,
            autohide_delay: None,
            autohide_signal: None,
            reload_signal: None,
            outputs: Vec::new(),
            icon_theme: default_icon_theme(),
        }
    }
}

impl Default for RawI3Bar {
    fn default() -> Self {
        RawI3Bar {
            command: default_i3bar_command(),
            args: Vec::new(),
            names: Vec::new(),
        }
    }
}

// ---------------------------------------------------------------------------
// Resolved
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Config {
    pub bar: Bar,
    pub menu: Menu,
    pub i3bar: I3Bar,
    /// Groups per position, in `POSITIONS` order.
    pub positions: [Position; 3],
}

/// One alignment: independent groups, optionally connected by shared separators.
#[derive(Debug, Clone, Default)]
pub struct Position {
    pub groups: Vec<Group>,
    pub separator: Option<Separator>,
}

#[derive(Debug, Clone)]
pub struct Bar {
    pub height: u32,
    pub position: Edge,
    pub layer: BarLayer,
    pub margin: Sides<i32>,
    /// Space between the bar's ground and what is laid out on it.
    pub padding: Sides<f32>,
    /// How wide the bar is asked to be, when it should not stretch between the screen's sides.
    pub width: Option<BarWidth>,
    pub gap: f32,
    pub font_family: String,
    pub font_size: f32,
    /// Families to try for characters the bar's own font cannot draw.
    ///
    /// Empty is not "no fallback": it means the config named none and dbar picks a short
    /// set from what is installed. Naming families here replaces that choice rather than
    /// adding to it, so a config that lists its own says exactly what the bar may load.
    pub font_fallback: Vec<String>,
    /// Icon edge length used unless a style or module overrides it.
    pub icon_size: f32,
    pub background: Color,
    pub radius: f32,
    pub exclusive: bool,
    /// How long the bar waits after the pointer leaves before hiding, for a bar that hides.
    pub autohide: Option<Duration>,
    /// The signal offset that pins a hiding bar in view, or lets it hide again.
    pub autohide_signal: Option<i32>,
    /// The signal offset that makes dbar read its config file again.
    pub reload_signal: Option<i32>,
    /// The screens this bar appears on, empty for all of them.
    pub outputs: Vec<String>,
    /// Which icon theme a tray item's named icon is looked for in.
    pub icon_theme: String,
}

impl Bar {
    /// Whether this bar belongs on a screen the compositor calls `name`.
    ///
    /// An output the compositor has not named yet is taken only by a bar that asked for
    /// every screen: a list of names cannot be checked against a screen that has none.
    pub fn shows_on(&self, name: Option<&str>) -> bool {
        if self.outputs.is_empty() || self.outputs.iter().any(|o| o == "*") {
            return true;
        }
        name.is_some_and(|name| self.outputs.iter().any(|o| o == name))
    }

    /// The margin against the bar's own edge, and the one across the bar from it, which is
    /// the side facing the windows.
    pub fn edge_margins(&self) -> (i32, i32) {
        match self.position {
            Edge::Top => (self.margin.top, self.margin.bottom),
            Edge::Bottom => (self.margin.bottom, self.margin.top),
        }
    }
}

/// Something measured on each of a bar's four sides.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Sides<T> {
    pub top: T,
    pub right: T,
    pub bottom: T,
    pub left: T,
}

impl<T: Copy + Default> Sides<T> {
    pub fn all(each: T) -> Sides<T> {
        Sides {
            top: each,
            right: each,
            bottom: each,
            left: each,
        }
    }

    fn written(raw: Option<&RawSides<T>>) -> Sides<T> {
        match raw {
            None => Sides::default(),
            Some(RawSides::All(each)) => Sides::all(*each),
            Some(RawSides::Each(sides)) => Sides {
                top: sides.top.unwrap_or_default(),
                right: sides.right.unwrap_or_default(),
                bottom: sides.bottom.unwrap_or_default(),
                left: sides.left.unwrap_or_default(),
            },
        }
    }
}

impl Sides<f32> {
    /// Refuses a side that is not a distance, which every padding has to be.
    fn check_distances(&self) -> Result<()> {
        for side in [self.top, self.right, self.bottom, self.left] {
            if !(side.is_finite() && side >= 0.0) {
                bail!("padding is a distance of zero or more, not {side}");
            }
        }
        Ok(())
    }
}

/// How wide a bar is, when it is not every pixel between the screen's sides.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BarWidth {
    /// Logical pixels.
    Pixels(u32),
    /// Percent of the screen's logical width.
    Share(f64),
}

impl BarWidth {
    /// The surface width on a screen `screen` logical pixels wide.
    ///
    /// Capped at what is left once the left and right margins are kept clear, so a width
    /// written for a large monitor still leaves the bar whole on a laptop panel.
    pub fn on(self, screen: u32, margin: Sides<i32>) -> u32 {
        let clear = |side: i32| side.max(0).unsigned_abs();
        let room = screen.saturating_sub(clear(margin.left).saturating_add(clear(margin.right)));
        let wanted = match self {
            BarWidth::Pixels(pixels) => pixels,
            BarWidth::Share(percent) => (f64::from(screen) * percent / 100.0).round() as u32,
        };
        wanted.min(room).max(1)
    }
}

/// How the menu behind a tray icon is painted.
#[derive(Debug, Clone)]
pub struct Menu {
    pub background: Color,
    pub foreground: Color,
    pub highlight: Color,
    pub highlight_foreground: Color,
    pub disabled: Color,
    pub separator: Color,
    pub padding: f32,
    pub radius: f32,
    pub max_width: f32,
}

/// How to start an external i3bar-protocol provider, when a module reads from one.
#[derive(Debug, Clone)]
pub struct I3Bar {
    pub command: String,
    pub args: Vec<String>,
    /// Stable names for the provider's blocks, by position.
    ///
    /// The i3bar protocol has no way for a provider to name its blocks usefully -
    /// i3status-rs numbers them - so groups would otherwise have to select on "0", "1",
    /// and silently follow the wrong block whenever the provider's order changed.
    pub names: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct GroupCollapse {
    pub button: Button,
    pub style: Style,
    /// How long the island takes to reach its other width, if it travels at all.
    ///
    /// Absent is the old behaviour and stays the default: a fold is one redraw, and a bar
    /// nobody is clicking on still wakes for nothing at all.
    pub animation: Option<Duration>,
}

/// What folding a module down to its icon does, for a module the config lets fold.
///
/// Shaped like `GroupCollapse` because it is the same idea one level down: which button
/// does it, how long it takes, and what is worn once it has.
#[derive(Debug, Clone)]
pub struct ModuleCollapse {
    pub button: Button,
    /// What the folded module is drawn in, for one that wrote a `collapsed` table.
    ///
    /// `None` keeps whatever the module would have worn open, which is what folding always
    /// did: a paused player stays paused-coloured while it is a single icon. Writing the
    /// table asks for something definite instead, and then it is that rather than the state
    /// rules - the same trade `[group.*.collapsed]` already makes.
    pub style: Option<Style>,
    /// The icon a fold leaves behind, for a `collapsed` table that named one.
    ///
    /// `None` means the table said nothing about it, and then the fold shows whatever the
    /// module is wearing - which is the matching state's icon when a rule is firing. A
    /// player that swaps its icon on `paused` folds to the icon for what it is doing,
    /// without the collapsed table having to repeat every state that module has.
    pub icon: Option<IconSpec>,
    /// How long the module takes to reach its other width, if it travels at all.
    ///
    /// Absent is a fold in one redraw, which is the default and costs nothing at idle.
    pub animation: Option<Duration>,
}

#[derive(Debug, Clone)]
pub struct Group {
    pub name: String,
    pub collapse: Option<GroupCollapse>,
    pub background: Color,
    /// How much of the finished island reaches the screen, 0.0 to 1.0.
    ///
    /// A group is drawn opaque and then composited once at this alpha, so the modules and
    /// separators inside it meet each other at full opacity however they overlap. Alpha
    /// written into a colour cannot do this: a filled separator paints its ground across
    /// the whole gap and its shape over the top, and two translucent fills composite where
    /// they overlap, which leaves the shape heavier than the modules it runs between.
    pub opacity: f32,
    /// Width of the line drawn just inside the island's outline, zero for none.
    pub border: f32,
    pub border_color: Color,
    pub padding: f32,
    pub spacing: f32,
    pub separator: Separator,
    pub edges: Edges,
    pub ends: Ends,
    /// `modules = ["*"]` takes every block the provider emits, in provider order.
    pub wildcard: bool,
    pub modules: Vec<Module>,
}

#[derive(Debug, Clone, Copy)]
pub struct Separator {
    pub shape: SeparatorShape,
    /// Horizontal space the transition occupies between two modules.
    pub width: f32,
    pub direction: Direction,
    pub color: SeparatorColor,
    /// Bleed drawn past each side, to hide seams between antialiased edges.
    pub overlap: f32,
}

impl Default for Separator {
    fn default() -> Self {
        Separator {
            shape: SeparatorShape::None,
            width: default_separator_width(),
            direction: Direction::Right,
            color: SeparatorColor::Previous,
            overlap: 0.0,
        }
    }
}

/// How a group's outer boundary meets the bar behind it.
///
/// A separator is a transition between two modules; this is the same transition between a
/// module and nothing, which is what turns a run of blocks into a ribbon with a point on
/// the end. Shapes inherit the group's separator direction unless overridden.
#[derive(Debug, Clone, Copy, Default)]
pub struct Ends {
    pub left: SeparatorShape,
    pub right: SeparatorShape,
    pub width: f32,
    pub overlap: f32,
    pub direction: Option<Direction>,
}

impl Ends {
    /// Space the left end needs beside the modules, which is none unless it is drawn.
    pub fn left_width(&self) -> f32 {
        if self.left.is_none() { 0.0 } else { self.width }
    }

    pub fn right_width(&self) -> f32 {
        if self.right.is_none() {
            0.0
        } else {
            self.width
        }
    }
}

/// One of the three pointer buttons a module can be given something to do with.
///
/// Scrolling is not here: a notch is a step in a direction rather than a press, and what
/// it does belongs to `scroll` on the sources dbar can operate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Button {
    Left,
    Middle,
    Right,
}

impl Button {
    /// The i3bar protocol's number for this button, which is what click dispatch speaks.
    pub fn number(self) -> u32 {
        match self {
            Button::Left => 1,
            Button::Middle => 2,
            Button::Right => 3,
        }
    }

    /// What to call it in an error, spelled the way the config would.
    fn name(self) -> &'static str {
        match self {
            Button::Left => "left",
            Button::Middle => "middle",
            Button::Right => "right",
        }
    }
}

/// The programs a module runs when it is clicked.
///
/// dbar covers what a bar is for and no more, so a click that should do something else -
/// a calendar over the clock, a mixer over the volume - runs a program of the user's own.
/// The argv is executed directly, exactly as a `command` source is: no shell, so nothing
/// here has to think about quoting or what a stray space in a path would do.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ClickActions {
    pub left: Option<Vec<String>>,
    pub middle: Option<Vec<String>>,
    pub right: Option<Vec<String>>,
}

impl ClickActions {
    pub fn for_button(&self, button: Button) -> Option<&[String]> {
        match button {
            Button::Left => self.left.as_deref(),
            Button::Middle => self.middle.as_deref(),
            Button::Right => self.right.as_deref(),
        }
    }

    fn buttons(&self) -> impl Iterator<Item = Button> + '_ {
        [Button::Left, Button::Middle, Button::Right]
            .into_iter()
            .filter(|b| self.for_button(*b).is_some())
    }
}

#[derive(Debug, Clone)]
pub struct Module {
    pub name: String,
    pub source: Source,
    /// How often the source behind this module is read. Only native sources are read by
    /// dbar, so this is `None` for everything else.
    pub interval: Option<Duration>,
    /// The offset from SIGRTMIN that reads this module's source again.
    pub signal: Option<i32>,
    /// What a click or a scroll here operates, and by how much where that means anything.
    pub control: Option<(Control, f64)>,
    /// How this module folds down to its icon, for one the config lets fold.
    pub collapse: Option<ModuleCollapse>,
    /// Which button moves through `format_alt`. Meaningless without further wordings.
    pub alt_button: Button,
    /// Which button reads this module's source again, when the config gives one that job.
    pub refresh_button: Option<Button>,
    /// Which button mutes and unmutes, for a module that operates the volume. None where
    /// there is nothing to mute, so nothing is claimed and the press falls through.
    pub mute_button: Option<Button>,
    /// Programs to run when this module is clicked.
    ///
    /// Shared rather than cloned: layout rebuilds every placed module on every redraw, and
    /// an argv copied per module per frame would be paid for on the one path that runs
    /// forever.
    pub on_click: Option<std::sync::Arc<ClickActions>>,
    /// What the module says, already parsed and checked against the source's fields.
    pub format: Format,
    /// The further wordings a left click moves through, in order. Empty when the config
    /// gives none, and a click then does nothing.
    pub format_alt: Vec<Format>,
    /// How long the module takes to get from the width one wording asked for to the width
    /// the next one does. `None` swaps them in a single redraw, which is the default and
    /// the only shape that costs nothing.
    pub alt_animation: Option<Duration>,
    pub style: Style,
    /// Checked in order; the first match replaces the module's style.
    pub states: Vec<StateRule>,
}

/// What a module currently is, for matching state rules against.
#[derive(Clone, Copy, Debug, Default)]
pub struct StateFlags {
    pub urgent: bool,
    pub focused: bool,
    pub visible: bool,
    /// How the source rates what it is reporting.
    pub state: State,
    /// Which wording is drawn: 0 for `format`, and n for the nth of `format_alt`.
    pub showing: usize,
}

/// Which of a module's further wordings a rule waits for.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Showing {
    Any,
    /// Counted the way `StateFlags::showing` counts them, from 1.
    Nth(usize),
}

/// One conditional restyling of a module.
#[derive(Debug, Clone)]
pub struct StateRule {
    pub urgent: bool,
    pub hover: bool,
    pub focused: bool,
    pub visible: bool,
    pub alt: Option<Showing>,
    /// Matches when the source rates itself this way.
    pub state: Option<State>,
    /// The field the bounds read. Without one they read the source's primary value.
    pub field: Option<String>,
    /// What the named field has to say, compared without case.
    pub equals: Option<String>,
    /// Fields that all have to read what they are paired with, compared without case.
    pub fields: BTreeMap<String, String>,
    /// Substring the module's text must contain.
    pub contains: Option<String>,
    /// Whether that substring is removed from the drawn text once matched.
    pub strip: bool,
    pub below: Option<f32>,
    pub above: Option<f32>,
    pub style: Style,
}

impl StateRule {
    /// Every condition the rule states has to hold. A rule stating none never fires.
    /// Whether this rule applies right now.
    ///
    /// `fields` is what the source published and `text` is what the format made of it. Every
    /// condition but `contains` reads the former, because a rule keyed on the wording would
    /// be reading dbar's own output rather than anything that was measured.
    pub fn matches(&self, flags: StateFlags, hovered: bool, fields: &Fields, text: &str) -> bool {
        let value = match &self.field {
            Some(name) => fields.get(name).and_then(|v| v.num()),
            None => fields.primary().and_then(|v| v.num()),
        };
        if self.urgent && !flags.urgent {
            return false;
        }
        if let Some(state) = self.state
            && flags.state != state
        {
            return false;
        }
        if self.hover && !hovered {
            return false;
        }
        if self.focused && !flags.focused {
            return false;
        }
        if self.visible && !flags.visible {
            return false;
        }
        match self.alt {
            Some(Showing::Any) if flags.showing == 0 => return false,
            Some(Showing::Nth(n)) if flags.showing != n => return false,
            _ => {}
        }
        if let Some(needle) = &self.contains
            && !text.contains(needle.as_str())
        {
            return false;
        }
        if let Some(wanted) = &self.equals {
            let said = match &self.field {
                Some(name) => fields.get(name),
                None => fields.primary(),
            };
            match said {
                Some(value) if value.reads_as(wanted) => {}
                _ => return false,
            }
        }
        for (name, wanted) in &self.fields {
            match fields.get(name) {
                Some(value) if value.reads_as(wanted) => {}
                _ => return false,
            }
        }
        if let Some(limit) = self.below {
            match value {
                Some(v) if v < limit as f64 => {}
                _ => return false,
            }
        }
        if let Some(limit) = self.above {
            match value {
                Some(v) if v > limit as f64 => {}
                _ => return false,
            }
        }
        self.urgent
            || self.hover
            || self.focused
            || self.visible
            || self.alt.is_some()
            || self.state.is_some()
            || self.contains.is_some()
            || self.equals.is_some()
            || !self.fields.is_empty()
            || self.below.is_some()
            || self.above.is_some()
    }

    /// How specific the rule is, for ordering. Urgent first, then the tightest bound; a
    /// rule keyed only on hover or a wording carries no bound and so sorts last, leaving a
    /// warning or a critical state visible while the pointer is over it or a click has
    /// changed what it says.
    fn specificity(
        &self,
    ) -> (
        std::cmp::Reverse<usize>,
        f32,
        std::cmp::Reverse<usize>,
        std::cmp::Reverse<bool>,
    ) {
        // How many things the rule insists on, so a rule that names two readings beats one
        // that names either alone: muted headphones are not just headphones, and not just
        // muted. A rule that insists on nothing categorical still comes last, which is the
        // order this has always had.
        let named = usize::from(self.urgent)
            + usize::from(self.focused)
            + usize::from(self.state.is_some())
            + usize::from(self.contains.is_some())
            + usize::from(self.equals.is_some())
            + self.fields.len();
        // Among those, hovering the second wording is more than either alone, and one
        // wording named is more than any of them.
        let viewed = usize::from(self.hover) + usize::from(self.alt.is_some());
        (
            std::cmp::Reverse(named),
            self.below
                .unwrap_or(f32::MAX)
                .min(self.above.map(|a| 100.0 - a).unwrap_or(f32::MAX)),
            std::cmp::Reverse(viewed),
            std::cmp::Reverse(matches!(self.alt, Some(Showing::Nth(_)))),
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Style {
    pub background: Color,
    pub foreground: Color,
    pub padding: Sides<f32>,
    pub radius: f32,
    /// Width of the line drawn just inside the module's edge, in logical pixels. Zero
    /// draws none. It is painted over the background rather than added to the box, so it
    /// never moves the contents and hover can lend it.
    pub border: f32,
    /// Absent means the border takes the foreground, so a style that wants the ordinary
    /// outline says only how wide it is.
    pub border_color: Option<Color>,
    pub min_width: f32,
    /// Widest the module may draw, in logical pixels. Zero leaves it unbounded.
    pub max_width: f32,
    pub icon: Option<IconSpec>,
    /// Icon edge length in logical pixels, independent of the font size.
    pub icon_size: f32,
    /// Space between the icon and the text, in logical pixels. Absent means a share of
    /// the icon size, so a bigger icon keeps its breathing room without being told.
    pub icon_gap: Option<f32>,
}

impl Style {
    /// The space between an icon and the text beside it.
    pub fn gap(&self) -> f32 {
        self.icon_gap.unwrap_or(self.icon_size * ICON_GAP_RATIO)
    }

    /// Horizontal room around content, which is what contributes to module width.
    pub fn horizontal_padding(&self) -> f32 {
        self.padding.left + self.padding.right
    }

    /// Where content begins inside a possibly wider module.
    ///
    /// `min_width` gives any spare room equally to both sides of the content, inside the
    /// padding the config asked for. With no spare room this is exactly the left padding.
    pub fn content_origin(&self, width: f32, content: f32) -> f32 {
        let spare = (width - self.horizontal_padding() - content).max(0.0) / 2.0;
        self.padding.left + spare
    }

    /// Empty room after content, including any share contributed by `min_width`.
    pub fn content_end_inset(&self, width: f32, content: f32) -> f32 {
        let spare = (width - self.horizontal_padding() - content).max(0.0) / 2.0;
        self.padding.right + spare
    }
}

/// Space between an icon and its text, as a share of the icon size, when nothing says
/// otherwise.
const ICON_GAP_RATIO: f32 = 0.25;

/// Icon edge length as a multiple of the font size, when `[bar] icon_size` is absent.
///
/// Ties the two together so that changing `[bar] font` scales the icons with the text.
const ICON_SIZE_RATIO: f32 = 1.6;

/// The starting point of the cascade, carrying the bar-wide icon size.
fn base_style(icon_size: f32) -> Style {
    Style {
        icon_size,
        ..Style::default()
    }
}

impl Default for Style {
    fn default() -> Self {
        Style {
            background: Color::TRANSPARENT,
            foreground: Color::rgba(0xcd, 0xd6, 0xf4, 0xff),
            padding: Sides::all(8.0),
            radius: 0.0,
            border: 0.0,
            border_color: None,
            min_width: 0.0,
            max_width: 0.0,
            icon: None,
            icon_size: 16.0,
            icon_gap: None,
        }
    }
}

impl Style {
    /// Apply the non-empty fields of `over` on top of `self`.
    fn overlay(mut self, over: &RawStyle, colors: &Palette) -> Result<Style> {
        if let Some(c) = &over.background {
            self.background = colors.get(c)?;
        }
        if let Some(c) = &over.foreground {
            self.foreground = colors.get(c)?;
        }
        if let Some(written) = &over.padding {
            match written {
                RawSides::All(v) => self.padding = Sides::all(*v),
                RawSides::Each(sides) => {
                    if let Some(v) = sides.top {
                        self.padding.top = v;
                    }
                    if let Some(v) = sides.right {
                        self.padding.right = v;
                    }
                    if let Some(v) = sides.bottom {
                        self.padding.bottom = v;
                    }
                    if let Some(v) = sides.left {
                        self.padding.left = v;
                    }
                }
            }
        }
        self.padding.check_distances()?;
        if let Some(v) = over.radius {
            self.radius = v;
        }
        if let Some(v) = over.border {
            if !(v.is_finite() && v >= 0.0) {
                bail!("border is a width of zero or more, not {v}");
            }
            self.border = v;
        }
        if let Some(c) = &over.border_color {
            self.border_color = Some(colors.get(c)?);
        }
        if let Some(v) = over.min_width {
            self.min_width = v;
        }
        if let Some(v) = over.max_width {
            self.max_width = v.max(0.0);
        }
        if let Some(name) = &over.icon {
            self.icon = IconSpec::parse(name)?;
        }
        if let Some(v) = over.icon_size {
            self.icon_size = v.max(0.0);
        }
        if let Some(v) = over.icon_gap {
            self.icon_gap = Some(v.max(0.0));
        }
        Ok(self)
    }
}

/// What an icon a fold leaves behind has to satisfy to be worth folding to.
///
/// It is the only thing left to click on to open the thing again, so an icon that cannot
/// be drawn is not a narrow module - it is one that disappears until dbar is restarted.
/// Geometry is checked against the width it will take, worked out the way layout does it;
/// a glyph is measured by the text backend at layout time and can only be checked for
/// being there at all.
fn check_collapsed_icon(icon: &IconSpec, style: &Style, where_: &str) -> Result<()> {
    match icon {
        IconSpec::Text(glyph) => {
            if glyph.is_empty() {
                bail!("{where_}: the icon folded to is empty, so there would be nothing to click");
            }
        }
        IconSpec::Native(native) => {
            if !style.icon_size.is_finite() || style.icon_size <= 0.0 {
                bail!("{where_}: a native icon needs a positive finite icon_size");
            }
            let width = (style.icon_size * native.width() + style.horizontal_padding())
                .max(style.min_width);
            if style.max_width > 0.0 && width > style.max_width {
                bail!(
                    "{where_}: the icon needs {width}px but max_width is {max}px, so there \
                     would be nothing left to expand it with",
                    max = style.max_width
                );
            }
        }
    }
    Ok(())
}

/// Named colors, so a config can say `background = "$surface"`.
struct Palette(HashMap<String, Color>);

impl Palette {
    fn new(raw: &HashMap<String, String>) -> Result<Palette> {
        let mut map = HashMap::new();
        for (name, value) in raw {
            // A named color may not itself be a reference; that keeps resolution non-recursive.
            let color =
                Color::parse(value).with_context(|| format!("in [colors] entry {name:?}"))?;
            map.insert(name.clone(), color);
        }
        Ok(Palette(map))
    }

    fn get(&self, spec: &str) -> Result<Color> {
        match spec.strip_prefix('$') {
            Some(name) => self
                .0
                .get(name)
                .copied()
                .ok_or_else(|| anyhow!("unknown color reference ${name}")),
            None => Color::parse(spec),
        }
    }
}

/// How a command module's `interval` is read.
///
/// Absent means the command streams, which is the arrangement that costs nothing while
/// nothing is happening. A period means run it that often, and `"once"` means run it at
/// startup and never again.
fn parse_run(written: Option<&str>, module: &str) -> Result<crate::collect::command::Run> {
    use crate::collect::command::Run;
    let Some(written) = written else {
        return Ok(Run::Stream);
    };
    if written.trim().eq_ignore_ascii_case("once") {
        return Ok(Run::Once);
    }
    let period = parse_duration(written).with_context(|| {
        format!("in [module.{module}] interval, which takes a period or \"once\"")
    })?;
    Ok(Run::Every(period))
}

/// Turn `on_click` as written into argvs, rejecting a button given nothing to run.
///
/// An empty list is a mistake rather than a way of saying "do nothing": the key was
/// written, so something was meant by it, and finding out at three in the morning that a
/// click does nothing is exactly what startup checking is for.
fn click_actions(raw: &RawClickActions, module: &str) -> Result<ClickActions> {
    let one = |argv: &Vec<String>, button: Button| -> Result<Option<Vec<String>>> {
        if argv.is_empty() {
            return Ok(None);
        }
        if argv[0].trim().is_empty() {
            bail!(
                "[module.{module}] on_click.{} names no program to run",
                button.name()
            );
        }
        Ok(Some(argv.clone()))
    };
    Ok(ClickActions {
        left: one(&raw.left, Button::Left)?,
        middle: one(&raw.middle, Button::Middle)?,
        right: one(&raw.right, Button::Right)?,
    })
}

/// Whether a source can be read again on demand, and what to say when it cannot.
///
/// Everything dbar reads itself can be, including a collector read on a worker thread.
/// Of the sources that publish independently, only a command can be asked, and only one
/// that answers: a streaming command says what it has when it has it, so there is no run
/// to bring forward.
fn can_refresh(source: &Source) -> std::result::Result<(), &'static str> {
    match source {
        Source::Native(Which::Command(spec)) => match spec.run {
            crate::collect::command::Run::Stream => Err(
                "a streaming command speaks when it has something to say; give it an \
                 `interval` for there to be a run to bring forward",
            ),
            _ => Ok(()),
        },
        Source::Native(which) if which.pushed() && !which.blocking() => Err(
            "this source arrives when it changes rather than being read, so there is \
             nothing to ask it for",
        ),
        Source::Native(_) => Ok(()),
        _ => Err(
            "its source is not one dbar reads, so there is no reading to bring forward; a \
             provider and the compositor both speak when they have something to say",
        ),
    }
}

/// What a module has given its buttons to do, each named only where it was asked for.
///
/// A module with no further wordings has not claimed its `alt_button`, so writing one and
/// nothing to use it with is not a collision with anything.
struct Claims {
    alt: Option<Button>,
    collapse: Option<Button>,
    refresh: Option<Button>,
    control: Option<Control>,
    /// Which button mutes, for the control that has one. Meaningless for the others, and
    /// read only where `control` says it is the volume.
    mute: Button,
}

/// Every button this module has given a job, and the key that gave it.
///
/// One list, so the two places that care - a module against itself, and a module against
/// the group it sits in - are asking the same question of the same answer.
fn buttons_claimed(claims: &Claims, on_click: Option<&ClickActions>) -> Vec<(Button, String)> {
    let mut claimed: Vec<(Button, String)> = Vec::new();
    if let Some(button) = claims.alt {
        claimed.push((button, "format_alt".to_string()));
    }
    if let Some(button) = claims.collapse {
        claimed.push((button, "collapsible".to_string()));
    }
    if let Some(button) = claims.refresh {
        claimed.push((button, "refresh_button".to_string()));
    }
    // What `controls` and `scroll` bind, for the sources dbar can operate as well as read.
    // Only the presses are listed: a scroll notch is not a button and collides with
    // nothing here.
    match claims.control {
        Some(Control::Media) => claimed.push((Button::Left, "controls".to_string())),
        Some(Control::Volume) => claimed.push((claims.mute, "mute_button".to_string())),
        Some(Control::Brightness) | None => {}
    }
    if let Some(actions) = on_click {
        for button in actions.buttons() {
            claimed.push((button, format!("on_click.{}", button.name())));
        }
    }
    claimed
}

/// Reject a module where two things want the same button.
///
/// A button does one thing. Silently letting the first claimant win would make the loser
/// a key that is present, spelled correctly and simply ignored, which is the kind of
/// mistake a config file should not be able to express.
fn claim_buttons(module: &str, claimed: &[(Button, String)]) -> Result<()> {
    for (at, (button, by)) in claimed.iter().enumerate() {
        if let Some((_, first)) = claimed[..at].iter().find(|(b, _)| b == button) {
            bail!(
                "[module.{module}] gives the {} button to both {first} and {by}",
                button.name()
            );
        }
    }
    Ok(())
}

/// Reject a group that reserves a button one of its own modules is already using.
///
/// The group wins at the pointer - it has to, since it answers for its whole island - so
/// the module's key would still be there, still spelled correctly, and never again do
/// anything. That is the same mistake `claim_buttons` refuses one level down.
fn claim_group_button(
    group: &str,
    reserved: Button,
    modules: &[(String, Vec<(Button, String)>)],
) -> Result<()> {
    for (module, claimed) in modules {
        if let Some((_, by)) = claimed.iter().find(|(b, _)| *b == reserved) {
            bail!(
                "[group.{group}] reserves the {} button, but module {module:?} gives it to \
                 {by}; a group answers for its whole island, so the module would never see \
                 that press",
                reserved.name()
            );
        }
    }
    Ok(())
}

/// Split a `"Family Name 12"` font string into family and point size.
fn parse_font(s: &str) -> (String, f32) {
    let trimmed = s.trim();
    if let Some((family, size)) = trimmed.rsplit_once(' ')
        && let Ok(size) = size.parse::<f32>()
        && !family.trim().is_empty()
    {
        return (family.trim().to_string(), size);
    }
    (trimmed.to_string(), 10.0)
}

impl Config {
    /// Every module in the config, wherever it sits.
    pub fn modules(&self) -> impl Iterator<Item = &Module> {
        self.positions
            .iter()
            .flat_map(|p| &p.groups)
            .flat_map(|g| &g.modules)
    }

    /// The collectors this config needs, each at the shortest interval any module asked
    /// it for. Two modules showing the same thing are read once.
    pub fn collectors(&self) -> HashMap<Which, Duration> {
        let mut wanted: HashMap<Which, Duration> = HashMap::new();
        for module in self.modules() {
            let Source::Native(which) = &module.source else {
                continue;
            };
            let interval = module.interval.unwrap_or_else(|| which.default_interval());
            wanted
                .entry(which.clone())
                .and_modify(|current| *current = (*current).min(interval))
                .or_insert(interval);
        }
        wanted
    }

    /// What each command module says its program will publish, by the command that runs it.
    ///
    /// A command's declared fields are deliberately not part of what makes two commands the
    /// same command: two modules naming one program share one worker and the union of what
    /// they declare. But the schema is what that worker parses the program's output with,
    /// and it is handed over once, when the worker starts - so it belongs to the things a
    /// reload cannot change.
    ///
    /// The order fields were written in is not meaning, so they are sorted by name here:
    /// moving a line changes the file and not what the command promises.
    pub fn command_schemas(
        &self,
    ) -> HashMap<crate::collect::CommandSpec, Vec<(&'static str, crate::status::Kind)>> {
        let mut schemas = HashMap::new();
        for module in self.modules() {
            let Source::Native(Which::Command(spec)) = &module.source else {
                continue;
            };
            let mut fields: Vec<(&'static str, crate::status::Kind)> =
                spec.fields.iter().map(|f| (f.name, f.kind)).collect();
            fields.sort_unstable_by_key(|(name, _)| *name);
            schemas.insert(spec.clone(), fields);
        }
        schemas
    }

    /// Which sources each realtime signal reads again, by offset from SIGRTMIN.
    ///
    /// One signal may refresh several sources, and several modules may share one signal;
    /// what is refreshed is the source behind them, since that is what does the reading.
    pub fn signals(&self) -> HashMap<i32, Vec<Which>> {
        let mut wanted: HashMap<i32, Vec<Which>> = HashMap::new();
        for module in self.modules() {
            let (Some(offset), Source::Native(which)) = (module.signal, &module.source) else {
                continue;
            };
            let sources = wanted.entry(offset).or_default();
            if !sources.contains(which) {
                sources.push(which.clone());
            }
        }
        wanted
    }

    /// The sources something in this config can ask to be read again.
    ///
    /// A command whose module has neither a signal nor a button for it is never asked, and
    /// then a command that answers once is done when it has answered rather than keeping a
    /// thread parked on a question that cannot come.
    pub fn refreshable(&self) -> std::collections::HashSet<Which> {
        let mut wanted = std::collections::HashSet::new();
        for module in self.modules() {
            let Source::Native(which) = &module.source else {
                continue;
            };
            if module.signal.is_some() || module.refresh_button.is_some() {
                wanted.insert(which.clone());
            }
        }
        wanted
    }

    /// Whether anything on the bar shows the system tray.
    ///
    /// Nothing about the tray is started otherwise - not the thread, not the bus
    /// connection, and above all not the watcher name, which an application registers with
    /// and then waits to be drawn by.
    pub fn needs_tray(&self) -> bool {
        self.modules().any(|m| matches!(m.source, Source::Tray(_)))
    }

    /// Whether anything on the bar shows the keyboard layout.
    ///
    /// The compositor is only asked about input devices when there is something to draw
    /// the answer, so a bar without a language module never asks.
    pub fn needs_language(&self) -> bool {
        self.modules()
            .any(|m| matches!(m.source, Source::Language(_)))
    }

    /// Whether anything on the bar draws the compositor's binding mode.
    pub fn needs_mode(&self) -> bool {
        self.modules().any(|m| m.source == Source::Mode)
    }

    /// Whether anything on the bar draws the focused window.
    pub fn needs_windows(&self) -> bool {
        self.modules()
            .any(|m| matches!(m.source, Source::Window(_)))
    }

    /// Whether anything on the bar draws the workspace list.
    pub fn needs_workspaces(&self) -> bool {
        self.modules()
            .any(|m| matches!(m.source, Source::Workspaces(_)))
    }

    /// Whether anything in this config comes from an external status provider.
    ///
    /// Nothing does on a native configuration, and then there is no child process to run.
    pub fn needs_provider(&self) -> bool {
        self.positions.iter().flat_map(|p| &p.groups).any(|group| {
            group.wildcard || group.modules.iter().any(|m| m.source == Source::Provider)
        })
    }

    /// What a re-read config asks for that only a restart can give, or `None` when the
    /// difference is all wording, colour and geometry.
    ///
    /// Everything named here was decided once, at startup, by something outside the config
    /// layer: a worker thread, a channel in the event loop, a signal the process is
    /// watching, a child program. Changing one of those while the bar runs means starting
    /// and stopping workers at runtime, which dbar deliberately does not do - so a reload
    /// that would need it applies nothing at all and says which key wanted it. All or
    /// nothing, because a config file where half the keys take effect and half wait for a
    /// restart is a file nobody can read with confidence.
    pub fn needs_restart_for(&self, new: &Config) -> Option<String> {
        if self.collectors() != new.collectors() {
            return Some("a module's source or interval".to_string());
        }
        // What a command declares is not part of which command it is, so a schema that
        // changed gets this far: the same program, on the same schedule, promising
        // something else. The worker parsing its output was given the old promise when it
        // started and has no way to be told about the new one.
        if self.command_schemas() != new.command_schemas() {
            return Some("what a command module says it publishes".to_string());
        }
        if self.signals() != new.signals() {
            return Some("a module's signal".to_string());
        }
        if self.refreshable() != new.refreshable() {
            return Some("which sources a click or signal can refresh".to_string());
        }
        if self.bar.autohide_signal != new.bar.autohide_signal
            || self.bar.reload_signal != new.bar.reload_signal
        {
            return Some("[bar] autohide_signal or reload_signal".to_string());
        }
        let clicks = |c: &Config| c.modules().any(|module| module.on_click.is_some());
        if clicks(self) != clicks(new) {
            return Some("whether a click runs a program".to_string());
        }
        if self.needs_provider() != new.needs_provider()
            || (self.needs_provider()
                && (self.i3bar.command != new.i3bar.command
                    || self.i3bar.args != new.i3bar.args
                    || self.i3bar.names != new.i3bar.names))
        {
            return Some("the [i3bar] provider".to_string());
        }
        if self.needs_language() != new.needs_language()
            || self.needs_mode() != new.needs_mode()
            || self.needs_windows() != new.needs_windows()
            || self.needs_workspaces() != new.needs_workspaces()
        {
            return Some("what the bar reads from the compositor".to_string());
        }
        // A tray's artwork is resolved once, at the size and in the theme the bar asked
        // for when its worker started. Both are ordinary presentation keys for a bar
        // without one, and neither is worth a restart then.
        if self.needs_tray() != new.needs_tray()
            || (self.needs_tray()
                && (self.bar.icon_size != new.bar.icon_size
                    || self.bar.icon_theme != new.bar.icon_theme))
        {
            return Some("the tray".to_string());
        }
        None
    }

    pub fn parse(text: &str) -> Result<Config> {
        let raw: RawConfig = toml::from_str(text).context("parsing config")?;
        let palette = Palette::new(&raw.colors)?;

        let (font_family, font_size) = parse_font(&raw.bar.font);
        let autohide = parse_autohide(&raw.bar)?;
        let bar = Bar {
            height: raw.bar.height.max(1),
            position: raw.bar.position,
            layer: raw.bar.layer,
            margin: Sides::written(raw.bar.margin.as_ref()),
            padding: parse_bar_padding(raw.bar.padding.as_ref(), raw.bar.height.max(1))
                .context("in [bar] padding")?,
            width: parse_bar_width(raw.bar.width.as_ref()).context("in [bar] width")?,
            gap: raw.bar.gap,
            font_family,
            font_size,
            font_fallback: raw.bar.fallback.clone(),
            icon_size: raw
                .bar
                .icon_size
                .map(|v| v.max(0.0))
                .unwrap_or(font_size * ICON_SIZE_RATIO),
            background: match &raw.bar.background.color {
                Some(c) => palette.get(c)?,
                None => Color::TRANSPARENT,
            },
            radius: raw.bar.background.radius,
            exclusive: raw.bar.exclusive.unwrap_or(autohide.is_none()),
            autohide,
            autohide_signal: raw.bar.autohide_signal,
            reload_signal: raw.bar.reload_signal,
            outputs: raw.bar.outputs.clone(),
            icon_theme: raw.bar.icon_theme.clone(),
        };

        // Named styles resolve against the built-in defaults, once.
        let base = base_style(bar.icon_size);
        // Cloned into each cascade below: a style carries a shared glyph now, so this is
        // a refcount rather than the copy it used to be.
        let mut styles: HashMap<String, Style> = HashMap::new();
        for (name, raw_style) in &raw.styles {
            let style = base
                .clone()
                .overlay(raw_style, &palette)
                .with_context(|| format!("in [style.{name}]"))?;
            styles.insert(name.clone(), style);
        }

        let mut positions = std::array::from_fn(|_| Position::default());
        for ((slot, raw_pos), name) in positions
            .iter_mut()
            .zip([&raw.left, &raw.center, &raw.right])
            .zip(["left", "center", "right"])
        {
            slot.separator = raw_pos
                .separator
                .as_ref()
                .map(|s| resolve_separator(s, &palette))
                .transpose()
                .with_context(|| format!("in [{name}.separator]"))?
                .filter(|s| !s.shape.is_none());
            if let Some(sep) = slot.separator
                && (!sep.width.is_finite() || sep.width <= 0.0 || !sep.overlap.is_finite())
            {
                bail!(
                    "in [{name}.separator]: width must be finite and positive, and overlap finite"
                );
            }
            for group_name in &raw_pos.groups {
                let raw_group = raw
                    .groups
                    .get(group_name)
                    .ok_or_else(|| anyhow!("group {group_name:?} is used but not defined"))?;
                let group = resolve_group(group_name, raw_group, &raw, &palette, &styles, &base)?;
                check_vertical_padding(&group, &bar)?;
                if slot.separator.is_some()
                    && (group.opacity != 1.0 || group.padding != 0.0 || group.border != 0.0)
                {
                    bail!(
                        "[{name}.separator] joins group {group_name:?}, which must have opacity = 1, padding = 0 and no border"
                    );
                }
                slot.groups.push(group);
            }
        }

        // A menu is not part of the bar's own surface, so it cannot inherit anything by
        // sitting on it: what is not said here is taken from the bar and from the style
        // every module starts out with.
        let colour = |written: &Option<String>, fallback: Color| -> Result<Color> {
            match written {
                Some(name) => palette.get(name),
                None => Ok(fallback),
            }
        };
        let menu_background = colour(&raw.menu.background, bar.background)?;
        let menu = Menu {
            background: menu_background,
            foreground: colour(&raw.menu.foreground, base.foreground)?,
            highlight: colour(&raw.menu.highlight, base.foreground.faded(0.18))?,
            highlight_foreground: colour(&raw.menu.highlight_foreground, base.foreground)?,
            disabled: colour(&raw.menu.disabled, base.foreground.faded(0.45))?,
            separator: colour(&raw.menu.separator, base.foreground.faded(0.25))?,
            padding: raw.menu.padding.max(0.0),
            radius: raw.menu.radius.max(0.0),
            max_width: raw.menu.max_width.max(40.0),
        };

        share_command_fields(&mut positions)?;

        let config = Config {
            bar,
            menu,
            i3bar: I3Bar {
                command: raw.i3bar.command.clone(),
                args: raw.i3bar.args.clone(),
                names: raw.i3bar.names.clone(),
            },
            positions,
        };
        config.check_how_many_programs()?;
        if let Some(offset) = config.bar.autohide_signal
            && config.signals().contains_key(&offset)
        {
            bail!(
                "[bar] autohide_signal {offset} is already a module's signal; give the bar \
                 one of its own"
            );
        }
        if let Some(offset) = config.bar.reload_signal {
            check_signal_offset("reload_signal", offset)?;
            if config.signals().contains_key(&offset) {
                bail!(
                    "[bar] reload_signal {offset} is already a module's signal; give the \
                     reload one of its own"
                );
            }
            if config.bar.autohide_signal == Some(offset) {
                bail!(
                    "[bar] reload_signal {offset} is also autohide_signal; one signal \
                     cannot both show the bar and re-read the config"
                );
            }
        }
        Ok(config)
    }

    /// Refuse a config that could run more programs than dbar can stop.
    ///
    /// The table of what is running is a fixed size, because a signal handler reads it and
    /// a handler may not take a lock. What fills it is a collector rather than a module:
    /// two modules asking for the same command share one, the way they share every other
    /// source, and each collector runs one program at a time. Counting them here, plus the
    /// provider, is what makes the table enough - and a bar that would silently leave a
    /// program behind at shutdown never starts.
    fn check_how_many_programs(&self) -> Result<()> {
        let commands = self
            .collectors()
            .keys()
            .filter(|which| matches!(which, Which::Command(_)))
            .count();
        let wanted = commands + usize::from(self.needs_provider());
        if wanted > crate::proc::AT_ONCE {
            bail!(
                "this config runs {wanted} programs at once, and dbar can keep track of {}; \
                 use fewer command modules",
                crate::proc::AT_ONCE
            );
        }
        Ok(())
    }

    pub fn load(path: Option<&Path>) -> Result<Config> {
        match path {
            Some(p) => {
                let text = std::fs::read_to_string(p)
                    .with_context(|| format!("reading {}", p.display()))?;
                Config::parse(&text).with_context(|| format!("in {}", p.display()))
            }
            None => match default_config_path() {
                Some(p) if p.exists() => {
                    let text = std::fs::read_to_string(&p)
                        .with_context(|| format!("reading {}", p.display()))?;
                    log::info!("using config {}", p.display());
                    Config::parse(&text).with_context(|| format!("in {}", p.display()))
                }
                _ => {
                    log::info!("no config file found, using built-in defaults");
                    Config::parse(DEFAULT_CONFIG)
                }
            },
        }
    }
}

/// Refuse a signal this machine does not have, naming the key that asked for it.
fn check_signal_offset(key: &str, offset: i32) -> Result<()> {
    let highest = signal_range();
    if offset < 0 || offset > highest {
        bail!(
            "[bar] asks for {key} {offset}, but only 0 to {highest} exist on this system; \
             they are counted from SIGRTMIN"
        );
    }
    Ok(())
}

/// How many realtime signals this system has above SIGRTMIN.
///
/// The range is decided by the C library rather than fixed, because the first few are
/// reserved for the threading implementation.
pub fn signal_range() -> i32 {
    (libc::SIGRTMAX() - libc::SIGRTMIN()).max(0)
}

/// The names a config uses for how a source rates itself.
fn parse_state(name: &str) -> Result<State> {
    Ok(match name {
        "idle" => State::Idle,
        "info" => State::Info,
        "good" => State::Good,
        "warning" => State::Warning,
        "critical" => State::Critical,
        "error" => State::Error,
        other => {
            bail!("unknown state {other:?}; expected idle, info, good, warning, critical or error")
        }
    })
}

/// Which wording a rule waits for, refused when the module has no such wording: a rule
/// that can never fire is a typo, the way one on a field the source does not publish is.
fn showing(written: RawShowing, alts: Option<&RawAlt>) -> Result<Showing> {
    let count = match alts {
        None => 0,
        Some(RawAlt::One(_)) => 1,
        Some(RawAlt::Several(all)) => all.len(),
    };
    if count == 0 {
        bail!("the module has no format_alt for a rule to wait for");
    }
    match written {
        RawShowing::Any(true) => Ok(Showing::Any),
        RawShowing::Any(false) => {
            bail!("`alt = false` would match `format`, which is what no rule matching means")
        }
        RawShowing::Nth(n) if (1..=count as i64).contains(&n) => Ok(Showing::Nth(n as usize)),
        RawShowing::Nth(n) => {
            bail!("{n} is not one of this module's wordings; format_alt counts from 1 to {count}")
        }
    }
}

/// Parse a duration written the way a person would: "500ms", "2s", "1m", "1h".
///
/// A bare number is refused. `interval = 2` reads as two of something, and which something
/// is exactly the thing worth being explicit about.
/// What a module can be made to change, if anything.
///
/// dbar changes these itself rather than running a helper: it already knows where the
/// brightness lives and holds the connection the volume travels over, so shelling out to
/// a program that does the same thing would be a slower way to be less sure it worked.
pub fn control_of(source: &Source) -> Option<Control> {
    match source {
        Source::Native(Which::Backlight) => Some(Control::Brightness),
        Source::Native(Which::Audio) => Some(Control::Volume),
        _ => None,
    }
}

/// A step written as a percentage: "5%", or "5" for the same thing.
///
/// It is a share of the whole range rather than of the current value, because a scroll
/// that moves less the darker it gets never reaches either end.
fn parse_percent(written: &str) -> Result<f64> {
    let text = written.trim().strip_suffix('%').unwrap_or(written.trim());
    let step: f64 = text
        .parse()
        .with_context(|| format!("{written:?} is not a percentage like \"5%\""))?;
    if !(step.is_finite() && step > 0.0 && step <= 100.0) {
        bail!("a scroll step is between 0 and 100 percent, not {written:?}");
    }
    Ok(step)
}

/// A bar width: a bare number of pixels, or a share of the screen written with its `%`.
///
/// Unlike a scroll step, the `%` is required: a bare number already means pixels here, so
/// a quoted one without it could be meant either way.
fn parse_bar_width(written: Option<&RawWidth>) -> Result<Option<BarWidth>> {
    let Some(written) = written else {
        return Ok(None);
    };
    let width = match written {
        RawWidth::Pixels(pixels) => match u32::try_from(*pixels) {
            Ok(pixels) if pixels > 0 => BarWidth::Pixels(pixels),
            _ => bail!("a bar is at least one pixel wide, not {pixels}"),
        },
        RawWidth::Share(text) => {
            let percent = text
                .trim()
                .strip_suffix('%')
                .and_then(|number| number.trim().parse::<f64>().ok())
                .ok_or_else(|| {
                    anyhow!(
                        "{text:?} is not a width: write pixels as a number, like 1200, \
                         or a share of the screen, like \"60%\""
                    )
                })?;
            if !(percent.is_finite() && percent > 0.0 && percent <= 100.0) {
                bail!("a bar takes between 0 and 100 percent of the screen, not {text:?}");
            }
            BarWidth::Share(percent)
        }
    };
    Ok(Some(width))
}

/// A bar's padding, refused when it is not a distance or leaves no bar between top and
/// bottom to draw a group in. Too much from the sides is only known once a screen is, and
/// then the runs are given nothing rather than the bar being refused.
fn parse_bar_padding(written: Option<&RawSides<f32>>, height: u32) -> Result<Sides<f32>> {
    let padding = Sides::written(written);
    padding.check_distances()?;
    let vertical = padding.top + padding.bottom;
    if vertical >= height as f32 {
        bail!("{vertical} of padding above and below leaves nothing of a bar {height} high");
    }
    Ok(padding)
}

/// Refuses module padding above and below that would move the content off the module.
///
/// A module's height is the bar's, less the bar's and the group's padding. Its own top and
/// bottom move the content off that height's middle by half their difference, so equal
/// padding never moves it. A difference as large as the height would draw the icon and
/// text off the surface, where the config would look accepted and the module be blank.
fn check_vertical_padding(group: &Group, bar: &Bar) -> Result<()> {
    let room = bar.height as f32 - bar.padding.top - bar.padding.bottom - group.padding * 2.0;
    let fits = |style: &Style, where_: &dyn Fn() -> String| -> Result<()> {
        let (top, bottom) = (style.padding.top, style.padding.bottom);
        let difference = (top - bottom).abs();
        if difference > 0.0 && difference >= room {
            bail!(
                "{}: padding of {top} above and {bottom} below moves the content off a \
                 module {room} high in group {:?}",
                where_(),
                group.name
            );
        }
        Ok(())
    };
    if let Some(collapse) = &group.collapse {
        fits(&collapse.style, &|| {
            format!("[group.{}.collapsed]", group.name)
        })?;
    }
    for module in &group.modules {
        let name = &module.name;
        fits(&module.style, &|| format!("[module.{name}]"))?;
        for rule in &module.states {
            fits(&rule.style, &|| format!("a state of [module.{name}]"))?;
        }
        if let Some(style) = module.collapse.as_ref().and_then(|c| c.style.as_ref()) {
            fits(style, &|| format!("[module.{name}.collapsed]"))?;
        }
    }
    Ok(())
}

/// Whether a rule may compare this kind of field against a word.
///
/// Text obviously, and a flag - which is drawn as one of two words and reads as either.
/// Keeping the two together here is what lets a source publish a flag where it once
/// published the word, without every config that matched on the word going quiet.
fn compares_to_a_word(kind: crate::status::Kind) -> bool {
    matches!(kind, crate::status::Kind::Text | crate::status::Kind::Flag)
}

/// How long a bar waits before it hides when the pointer has left it.
const DEFAULT_AUTOHIDE_DELAY: Duration = Duration::from_millis(500);

/// How long a hiding bar waits after the pointer leaves, or `None` for a bar that stays.
///
/// The keys that only mean something to a hiding bar are refused without `autohide`, and
/// so is anything that would leave a hidden bar out of reach or still holding its space.
fn parse_autohide(raw: &RawBar) -> Result<Option<Duration>> {
    if !raw.autohide {
        if raw.autohide_delay.is_some() {
            bail!("[bar] sets autohide_delay, but autohide is not on");
        }
        if raw.autohide_signal.is_some() {
            bail!("[bar] sets autohide_signal, but autohide is not on");
        }
        return Ok(None);
    }
    if raw.exclusive == Some(true) {
        bail!(
            "[bar] asks for autohide and exclusive = true together, but a hidden bar cannot \
             hold space for itself without every window moving each time it appears"
        );
    }
    let covered = match raw.layer {
        BarLayer::Bottom => Some("bottom"),
        BarLayer::Background => Some("background"),
        BarLayer::Top | BarLayer::Overlay => None,
    };
    if let Some(layer) = covered {
        bail!(
            "[bar] asks for autohide on the {layer:?} layer, where windows cover the edge \
             that brings the bar back; use layer = \"top\" or \"overlay\""
        );
    }
    if let Some(offset) = raw.autohide_signal {
        check_signal_offset("autohide_signal", offset)?;
    }
    match &raw.autohide_delay {
        Some(written) => parse_duration(written)
            .map(Some)
            .context("in [bar] autohide_delay"),
        None => Ok(Some(DEFAULT_AUTOHIDE_DELAY)),
    }
}

fn parse_duration(written: &str) -> Result<Duration> {
    let text = written.trim();
    let split = text
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .ok_or_else(|| anyhow!("{text:?} needs a unit: try {text:?}s, or ms, m or h"))?;
    let (number, unit) = text.split_at(split);
    let value: f64 = number
        .parse()
        .map_err(|_| anyhow!("{number:?} in {text:?} is not a number"))?;
    if !value.is_finite() || value <= 0.0 {
        bail!("{text:?} must be a positive length of time");
    }
    let seconds = match unit.trim() {
        "ms" => value / 1000.0,
        "s" => value,
        "m" => value * 60.0,
        "h" => value * 3600.0,
        other => bail!("unknown unit {other:?} in {text:?}; use ms, s, m or h"),
    };
    // Both ends are refused rather than rounded to something that looks like an answer.
    // A length too small to be one leaves its collector due the moment it has been read,
    // which is a bar reading a source as fast as the machine can - what an interval
    // exists to prevent. A length too large is not a schedule anybody wrote on purpose,
    // and `Duration` cannot hold it: converting it panics, which took `--check-config`
    // down with it.
    if seconds < SHORTEST_INTERVAL.as_secs_f64() {
        bail!(
            "{text:?} is shorter than {SHORTEST_INTERVAL:?}, which is as often as a source \
             can be read"
        );
    }
    if seconds > LONGEST_INTERVAL.as_secs_f64() {
        bail!("{text:?} is longer than a year, which is longer than dbar can schedule");
    }
    Duration::try_from_secs_f64(seconds)
        .map_err(|_| anyhow!("{text:?} is longer than a length of time dbar can schedule"))
}

/// The longest a fold may be given to travel.
///
/// A fold is the one thing on the bar that redraws at screen rate, so this is a ceiling on
/// how long a click can hold it there rather than a length anyone should reach for: a
/// hundred milliseconds or two is a gesture, and seconds are for watching the travel
/// closely enough to see what it is doing. Past this it stops reading as a fold at all.
const LONGEST_ANIMATION: Duration = Duration::from_millis(10_000);

/// The shortest interval a source may be given.
///
/// A millisecond is already far more often than anything a bar shows can change, and it
/// is a length a person can write on purpose. Below it lies the range where a rounding
/// error is the whole value.
const SHORTEST_INTERVAL: Duration = Duration::from_millis(1);

/// The longest interval a source may be given.
///
/// Fitting in a `Duration` is not the same as being a schedule. A deadline is `Instant`
/// plus the wait, and a wait that fails is doubled up to thirty-two times over - both of
/// which panic on overflow, so a length that only just fits is a bar that stops the first
/// time its collector is due. A year is already far longer than anything a bar is waiting
/// for, and a year doubled thirty-two times is still nowhere near the end of the range.
const LONGEST_INTERVAL: Duration = Duration::from_secs(365 * 24 * 60 * 60);

/// Every source a module can be built on, under the name a config writes for it.
///
/// The parameterised ones stand here as what they are without their parameter - a disk
/// with no path, a command with no argv - because this exists to answer what a source
/// publishes, and that does not depend on where it is pointed.
pub fn sources() -> Vec<(&'static str, Source)> {
    use crate::collect::{CommandSpec, Which, command::Run};

    vec![
        ("cpu", Source::Native(Which::Cpu)),
        ("memory", Source::Native(Which::Memory)),
        ("battery", Source::Native(Which::Battery)),
        ("backlight", Source::Native(Which::Backlight)),
        ("load", Source::Native(Which::Load)),
        ("temperature", Source::Native(Which::Temperature(None))),
        ("disk", Source::Native(Which::Disk("/".to_string()))),
        ("network", Source::Native(Which::Network(None))),
        ("time", Source::Native(Which::Time)),
        ("audio", Source::Native(Which::Audio)),
        ("media", Source::Native(Which::Media)),
        (
            "command",
            Source::Native(Which::Command(CommandSpec {
                argv: Vec::new(),
                run: Run::Stream,
                pages: false,
                fields: crate::collect::command::PLAIN,
                timeout: DEFAULT_COMMAND_TIMEOUT,
            })),
        ),
        ("provider", Source::Provider),
        ("window", Source::Window(Scope::Output)),
        ("workspaces", Source::Workspaces(WorkspaceView::default())),
        ("language", Source::Language(Default::default())),
        ("mode", Source::Mode),
        ("tray", Source::Tray(TrayView::default())),
    ]
}

/// Work out where a module's content comes from.
///
/// Two sources are pointed at something - a filesystem, an interface - and take that from
/// the module's own keys rather than from the source name, so the name stays a plain word
/// and the parameter reads as what it is.
fn resolve_source(module_name: &str, raw: Option<&RawModule>) -> Result<Source> {
    let name = raw.and_then(|m| m.source.as_deref()).unwrap_or("provider");
    let source = match name {
        "provider" => Source::Provider,
        "window" => Source::Window(raw.and_then(|m| m.scope).unwrap_or_default()),
        "workspaces" => {
            let mut icons = BTreeMap::new();
            if let Some(written) = raw.map(|m| &m.icons) {
                for (workspace, name) in written {
                    let icon = IconSpec::parse(name).with_context(|| {
                        format!("module {module_name:?}, workspace {workspace:?}")
                    })?;
                    icons.insert(workspace.clone(), icon);
                }
            }
            Source::Workspaces(WorkspaceView {
                scope: raw.and_then(|m| m.scope).unwrap_or_default(),
                icons,
            })
        }
        "language" => Source::Language(raw.map(|m| m.layouts.clone()).unwrap_or_default()),
        "mode" => Source::Mode,
        // Named for Sway until they followed niri as well. An old name is refused like any
        // other mistake, but the message says what the source is called now.
        old @ ("sway:window" | "sway:workspaces" | "sway:language" | "sway:mode") => bail!(
            "module {module_name:?} has source {old:?}, which is now called {:?}: it follows \
             niri as well as Sway",
            &old["sway:".len()..]
        ),
        "tray" => Source::Tray(TrayView {
            show_passive: raw.and_then(|m| m.show_passive).unwrap_or(true),
            order: raw.map(|m| m.order.clone()).unwrap_or_default(),
        }),
        "command" => {
            let mut argv = raw.map(|m| m.command.clone()).unwrap_or_default();
            if argv.is_empty() {
                bail!(
                    "module {module_name:?} reads from a command but names none; \
                     add `command = [\"program\", \"argument\"]`"
                );
            }
            // The knobs are handed over as further arguments, in the order they were
            // written: what they mean is the program's business, and dbar looking at
            // them would be dbar deciding what a script is allowed to be about.
            if let Some(params) = raw.map(|m| &m.params) {
                argv.extend(params.iter().cloned());
            }
            let declared = raw.map(|m| &m.fields).filter(|f| !f.is_empty());
            let fields = match declared {
                None => crate::collect::command::PLAIN,
                Some(declared) => {
                    let mut specs = Vec::with_capacity(declared.len());
                    for (name, kind) in declared {
                        specs.push(FieldSpec {
                            // A field's name outlives the config it came from, because the
                            // thread parsing the command's output holds it for as long as
                            // it runs and a reading holds it after that.
                            //
                            // A reload re-reads the file and leaks these again: a handful
                            // of bytes per command module that never come back. It is left
                            // that way because a reload is a person pressing a key, and
                            // owning these instead means `Arc` where every source has a
                            // `&'static str` - the registry, the readings, the formats. If
                            // dbar ever reloads on its own, that arithmetic changes and
                            // this is the first thing to fix.
                            name: Box::leak(name.clone().into_boxed_str()),
                            kind: field_kind(kind)
                                .with_context(|| format!("in [module.{module_name}.fields]"))?,
                        });
                    }
                    Box::leak(specs.into_boxed_slice())
                }
            };
            let run = parse_run(raw.and_then(|m| m.interval.as_deref()), module_name)?;
            let pages = raw.is_some_and(|m| m.pages);
            // A streaming command says one thing at a time, as it happens; there is no
            // run whose lines could be pages of one another.
            if pages && run == crate::collect::command::Run::Stream {
                bail!(
                    "module {module_name:?} asks for pages, but a streaming command sends \
                     a reading per line as it prints them; give it an `interval` for a run \
                     whose lines are pages of one answer"
                );
            }
            // A command that streams is not waited on: it is expected to sit there, and
            // a deadline on it would mean killing a working program for doing its job.
            let timeout = match raw.and_then(|m| m.timeout.as_deref()) {
                Some(written) => parse_duration(written)
                    .with_context(|| format!("in module {module_name:?}, `timeout`"))?,
                None => DEFAULT_COMMAND_TIMEOUT,
            };
            if raw.is_some_and(|m| m.timeout.is_some())
                && run == crate::collect::command::Run::Stream
            {
                bail!(
                    "module {module_name:?} sets `timeout`, but a streaming command is \
                     meant to keep running; a timeout only applies to a command that is run \
                     for an answer, which is what an `interval` asks for"
                );
            }
            Source::Native(Which::Command(crate::collect::CommandSpec {
                argv,
                run,
                pages,
                fields,
                timeout,
            }))
        }
        "audio" => Source::Native(Which::Audio),
        "media" => Source::Native(Which::Media),
        "cpu" => Source::Native(Which::Cpu),
        "memory" => Source::Native(Which::Memory),
        "battery" => Source::Native(Which::Battery),
        "backlight" => Source::Native(Which::Backlight),
        "load" => Source::Native(Which::Load),
        "time" => Source::Native(Which::Time),
        "temperature" => Source::Native(Which::Temperature(raw.and_then(|m| m.chip.clone()))),
        // A disk module has to be pointed at something, and the root filesystem is what
        // one is usually about.
        "disk" => Source::Native(Which::Disk(
            raw.and_then(|m| m.path.clone())
                .unwrap_or_else(|| "/".to_string()),
        )),
        "network" => Source::Native(Which::Network(raw.and_then(|m| m.interface.clone()))),
        other => bail!(
            "module {module_name:?} has unknown source {other:?}; expected one of {}",
            sources()
                .iter()
                .map(|(name, _)| *name)
                .collect::<Vec<_>>()
                .join(", ")
        ),
    };

    // A key that belongs to a source this module is not built on would silently do
    // nothing, and silently doing nothing is how a config comes to be wrong for months.
    let misplaced = [
        ("path", raw.is_some_and(|m| m.path.is_some()), "disk"),
        (
            "interface",
            raw.is_some_and(|m| m.interface.is_some()),
            "network",
        ),
        ("chip", raw.is_some_and(|m| m.chip.is_some()), "temperature"),
        (
            "command",
            raw.is_some_and(|m| !m.command.is_empty()),
            "command",
        ),
        (
            "fields",
            raw.is_some_and(|m| !m.fields.is_empty()),
            "command",
        ),
        (
            "params",
            raw.is_some_and(|m| !m.params.is_empty()),
            "command",
        ),
        ("pages", raw.is_some_and(|m| m.pages), "command"),
        (
            "timeout",
            raw.is_some_and(|m| m.timeout.is_some()),
            "command",
        ),
        (
            "layouts",
            raw.is_some_and(|m| !m.layouts.is_empty()),
            "language",
        ),
        (
            "icons",
            raw.is_some_and(|m| !m.icons.is_empty()),
            "workspaces",
        ),
        (
            "show_passive",
            raw.is_some_and(|m| m.show_passive.is_some()),
            "tray",
        ),
        ("order", raw.is_some_and(|m| !m.order.is_empty()), "tray"),
    ];
    for (key, given, belongs_to) in misplaced {
        if given && name != belongs_to {
            bail!("module {module_name:?} sets `{key}`, which only a {belongs_to} module reads");
        }
    }
    // `scope` is the one key two sources share, since both are about what is on a screen.
    if raw.is_some_and(|m| m.scope.is_some()) && !matches!(name, "window" | "workspaces") {
        bail!(
            "module {module_name:?} sets `scope`, which only a window or workspaces module reads"
        );
    }
    Ok(source)
}

/// Parse a module's format and check it against what its source can publish.
///
/// Checking here means a typo in a field name is a message when dbar starts, rather than a
/// module that silently says nothing.
fn resolve_format(source: &Source, written: Option<&str>) -> Result<Format> {
    let format = Format::parse(written.unwrap_or_else(|| source.default_format()))?;
    format.check(source.fields())?;
    Ok(format)
}

fn resolve_group(
    name: &str,
    raw_group: &RawGroup,
    raw: &RawConfig,
    palette: &Palette,
    styles: &HashMap<String, Style>,
    base: &Style,
) -> Result<Group> {
    let collapsed_style = raw_group
        .collapsed
        .as_ref()
        .map(|collapsed| {
            let start = match &collapsed.style {
                Some(style) => styles
                    .get(style)
                    .cloned()
                    .ok_or_else(|| anyhow!("unknown style {style:?}"))?,
                None => base.clone(),
            };
            start.overlay(&collapsed.overrides, palette)
        })
        .transpose()
        .with_context(|| format!("in [group.{name}.collapsed]"))?;
    let collapse = if raw_group.collapsible {
        let button = raw_group.collapse_button.ok_or_else(|| {
            anyhow!("[group.{name}]: collapsible requires an explicit collapse_button")
        })?;
        let style = collapsed_style.unwrap_or_else(|| base.clone());
        let Some(icon) = &style.icon else {
            bail!("[group.{name}.collapsed]: collapsible requires an icon");
        };
        check_collapsed_icon(icon, &style, &format!("[group.{name}.collapsed]"))?;
        let animation = raw_group
            .collapse_animation
            .as_deref()
            .map(parse_duration)
            .transpose()
            .with_context(|| format!("in [group.{name}]: collapse_animation"))?;
        // A fold is the one thing on the bar that redraws at screen rate, and it is
        // affordable because it is over in a fraction of a second. A long one is not a
        // slower animation, it is the permanent tick the bar exists without.
        if let Some(animation) = animation
            && animation > LONGEST_ANIMATION
        {
            bail!(
                "[group.{name}]: collapse_animation is {animation:?}, longer than \
                 {LONGEST_ANIMATION:?} - a fold redraws at screen rate for the whole of it"
            );
        }
        Some(GroupCollapse {
            button,
            style,
            animation,
        })
    } else {
        if raw_group.collapse_animation.is_some() {
            bail!("[group.{name}]: collapse_animation without collapsible");
        }
        None
    };
    let wildcard = raw_group.modules.iter().any(|m| m == "*");
    let mut modules = Vec::new();
    // What each module in this group has given its buttons to do, kept until the group's
    // own reservation can be checked against all of them.
    let mut claimed_here: Vec<(String, Vec<(Button, String)>)> = Vec::new();
    for module_name in raw_group.modules.iter().filter(|m| *m != "*") {
        let raw_module = raw.modules.get(module_name);
        let source = resolve_source(module_name, raw_module)?;

        let style = match raw.modules.get(module_name) {
            Some(raw_module) => {
                let start = match &raw_module.style {
                    Some(style_name) => styles.get(style_name).cloned().ok_or_else(|| {
                        anyhow!("module {module_name:?} references unknown style {style_name:?}")
                    })?,
                    None => base.clone(),
                };
                start
                    .overlay(&raw_module.overrides, palette)
                    .with_context(|| format!("in [module.{module_name}]"))?
            }
            // A module listed in a group but never configured still renders with defaults.
            None => base.clone(),
        };

        // A state applies the named style's own keys over the module's, rather than
        // replacing it wholesale, so per-module settings such as the icon survive.
        // Carried in pairs until the rules are handed over: they are sorted below, and a
        // name kept in a vector of its own would stay where it was and be read against
        // somebody else's rule by anything that names one in a message.
        let mut states: Vec<(String, StateRule)> = Vec::new();
        if let Some(raw_module) = raw.modules.get(module_name) {
            for (state_name, raw_state) in &raw_module.states {
                let mut state_style = style.clone();
                if let Some(style_name) = &raw_state.style {
                    let named = raw.styles.get(style_name).ok_or_else(|| {
                        anyhow!(
                            "state {state_name:?} of module {module_name:?} references \
                             unknown style {style_name:?}"
                        )
                    })?;
                    state_style = state_style.overlay(named, palette).with_context(|| {
                        format!("in [module.{module_name}.states.{state_name}]")
                    })?;
                }
                let state_style = state_style
                    .overlay(&raw_state.overrides, palette)
                    .with_context(|| format!("in [module.{module_name}.states.{state_name}]"))?;
                let rule_state = match &raw_state.state {
                    Some(name) => Some(parse_state(name).with_context(|| {
                        format!("in [module.{module_name}.states.{state_name}]")
                    })?),
                    None => None,
                };
                // A field a rule reads has to be one this source publishes, and has to hold
                // the kind of thing the rule asks of it, or the rule could never fire.
                if let Some(field) = &raw_state.field {
                    let known = source.fields().iter().find(|f| f.name == field);
                    let Some(kind) = known.map(|f| f.kind) else {
                        bail!(
                            "[module.{module_name}.states.{state_name}] keys on ${field}, \
                             which this module's source does not publish"
                        );
                    };
                    let wants_number = raw_state.above.is_some() || raw_state.below.is_some();
                    let wants_text = raw_state.equals.is_some();
                    if wants_number && !matches!(kind, crate::status::Kind::Num(_)) {
                        bail!(
                            "[module.{module_name}.states.{state_name}] compares ${field} \
                             against a number, but it is {}",
                            kind.describe()
                        );
                    }
                    if wants_text && !compares_to_a_word(kind) {
                        bail!(
                            "[module.{module_name}.states.{state_name}] compares ${field} \
                             against a word, but it is {}",
                            kind.describe()
                        );
                    }
                    if !wants_number && !wants_text {
                        bail!(
                            "[module.{module_name}.states.{state_name}] names ${field} but \
                             says nothing about it; add `above`, `below` or `equals`"
                        );
                    }
                }
                // Every field a combined rule names has to exist and hold a word, for the
                // same reason: a rule keyed on something the source never publishes, or on
                // a number compared against a word, could not fire and is a typo.
                for field in raw_state.fields.iter().flatten().map(|(name, _)| name) {
                    let known = source.fields().iter().find(|f| f.name == field);
                    let Some(kind) = known.map(|f| f.kind) else {
                        bail!(
                            "[module.{module_name}.states.{state_name}] keys on ${field}, \
                             which this module's source does not publish"
                        );
                    };
                    if !compares_to_a_word(kind) {
                        bail!(
                            "[module.{module_name}.states.{state_name}] compares ${field} \
                             against a word, but it is {}",
                            kind.describe()
                        );
                    }
                }
                // Matching on text is what a rule has to do when text is all there is. A
                // native source publishes values, so a rule that reads its wording would
                // be reading the format's output rather than what was measured.
                if (raw_state.contains.is_some() || raw_state.strip)
                    && !matches!(source, Source::Provider)
                {
                    bail!(
                        "[module.{module_name}.states.{state_name}] matches on text, which \
                         only makes sense for a module fed by an external provider; key on \
                         a value or on `state` instead"
                    );
                }

                let alt = match raw_state.alt {
                    None => None,
                    Some(written) => Some(
                        showing(written, raw_module.format_alt.as_ref()).with_context(|| {
                            format!("in [module.{module_name}.states.{state_name}] alt")
                        })?,
                    ),
                };

                states.push((
                    state_name.clone(),
                    StateRule {
                        urgent: raw_state.urgent,
                        hover: raw_state.hover,
                        focused: raw_state.focused,
                        visible: raw_state.visible,
                        alt,
                        state: rule_state,
                        field: raw_state.field.clone(),
                        equals: raw_state.equals.clone(),
                        fields: raw_state.fields.clone().unwrap_or_default(),
                        contains: raw_state.contains.clone(),
                        strip: raw_state.strip,
                        below: raw_state.below,
                        above: raw_state.above,
                        style: state_style,
                    },
                ));
            }
        }
        // Tightest bound first, so "below 15" wins over "below 30".
        states.sort_by(|(_, a), (_, b)| {
            a.specificity()
                .partial_cmp(&b.specificity())
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        let interval = match &source {
            // A command module's interval says how its program is run rather than when
            // dbar reads it - the reading arrives from the command's own thread - and it
            // was taken apart along with the source, above.
            Source::Native(Which::Command(_)) => None,
            _ => match raw_module.and_then(|m| m.interval.as_deref()) {
                Some(written) => Some(
                    parse_duration(written)
                        .with_context(|| format!("in [module.{module_name}] interval"))?,
                ),
                // Only dbar's own collectors are on a schedule dbar controls.
                None => match &source {
                    Source::Native(which) => Some(which.default_interval()),
                    _ => None,
                },
            },
        };
        if interval.is_some() && !matches!(source, Source::Native(_)) {
            bail!(
                "module {module_name:?} sets an interval, but its source is not one dbar \
                 reads; how often it updates is the provider's own business"
            );
        }

        let signal = raw_module.and_then(|m| m.signal);
        if let Some(offset) = signal {
            if let Err(why) = can_refresh(&source) {
                bail!("module {module_name:?} sets a signal, but {why}");
            }
            let highest = signal_range();
            if offset < 0 || offset > highest {
                bail!(
                    "module {module_name:?} asks for signal {offset}, but only 0 to {highest} \
                     exist on this system; they are counted from SIGRTMIN"
                );
            }
        }

        let scroll = match raw_module.and_then(|m| m.scroll.as_deref()) {
            Some(written) => Some(
                parse_percent(written)
                    .with_context(|| format!("in [module.{module_name}] scroll"))?,
            ),
            None => None,
        };
        let collapsible = raw_module.and_then(|m| m.collapsible).unwrap_or(false);
        let collapse_button = raw_module
            .and_then(|m| m.collapse_button)
            .unwrap_or(Button::Right);
        // What the module wears folded, for one that asked to wear something else. Built
        // on the module's own style rather than on the bar's, so a `collapsed` table says
        // only what differs - which for most of them is the icon and nothing besides.
        let collapsed_style = raw_module
            .and_then(|m| m.collapsed.as_ref())
            .map(|collapsed| {
                let start = match &collapsed.style {
                    Some(named) => styles
                        .get(named)
                        .cloned()
                        .ok_or_else(|| anyhow!("unknown style {named:?}"))?,
                    None => style.clone(),
                };
                start.overlay(&collapsed.overrides, palette)
            })
            .transpose()
            .with_context(|| format!("in [module.{module_name}.collapsed]"))?;
        let collapse_animation = raw_module
            .and_then(|m| m.collapse_animation.as_deref())
            .map(parse_duration)
            .transpose()
            .with_context(|| format!("in [module.{module_name}]: collapse_animation"))?;
        // Whether the `collapsed` table named an icon of its own, which is not the same
        // question as what its resolved style ended up holding: the table starts from the
        // module's style, so it inherits an icon it never mentioned. The resolved style
        // already parsed that written icon; keep only its intent here rather than parsing
        // the same value a second time.
        let wrote_collapsed_icon = raw_module
            .and_then(|m| m.collapsed.as_ref())
            .and_then(|c| c.overrides.icon.as_deref())
            .is_some();
        let collapse = if collapsible {
            let worn = collapsed_style.as_ref().unwrap_or(&style);
            let collapsed_icon = match (wrote_collapsed_icon, &worn.icon) {
                // Folding to nothing is the one thing a fold may not do: the icon it
                // leaves is the only way back, so asking for none is asking for a module
                // that disappears on a click and stays gone.
                (true, None) => bail!(
                    "[module.{module_name}.collapsed]: icon is \"none\", so folding would \
                     leave nothing to see or click"
                ),
                (true, Some(icon)) => {
                    check_collapsed_icon(icon, worn, &format!("module {module_name:?}"))?;
                    Some(icon.clone())
                }
                // Nothing named, so the fold wears the module's own icon - which means
                // every appearance it can wear has to have one. The module's is reachable
                // whenever no rule is firing, and each state's whenever its own is. A
                // collapsed table can still change their geometry, so validate all of
                // those icons against the collapsed style they will actually wear.
                (false, _) => {
                    let Some(icon) = &style.icon else {
                        bail!(
                            "module {module_name:?} is collapsible but has no icon, and no \
                             [module.{module_name}.collapsed] icon to fold to; folded down \
                             it would leave nothing to see or click"
                        );
                    };
                    check_collapsed_icon(icon, worn, &format!("module {module_name:?}"))?;
                    for (name, rule) in &states {
                        let Some(icon) = &rule.style.icon else {
                            bail!(
                                "[module.{module_name}.states.{name}]: no icon, and module \
                                 {module_name:?} folds to whichever icon it is wearing; \
                                 give the state one, or give \
                                 [module.{module_name}.collapsed] an icon to fold to"
                            );
                        };
                        check_collapsed_icon(
                            icon,
                            collapsed_style.as_ref().unwrap_or(&rule.style),
                            &format!("[module.{module_name}.states.{name}]"),
                        )?;
                    }
                    None
                }
            };
            if let Some(animation) = collapse_animation
                && animation > LONGEST_ANIMATION
            {
                bail!(
                    "[module.{module_name}]: collapse_animation is {animation:?}, longer \
                     than {LONGEST_ANIMATION:?} - the module redraws at screen rate for \
                     the whole of it"
                );
            }
            Some(ModuleCollapse {
                button: collapse_button,
                style: collapsed_style,
                icon: collapsed_icon,
                animation: collapse_animation,
            })
        } else {
            if collapse_animation.is_some() {
                bail!("[module.{module_name}]: collapse_animation without collapsible");
            }
            if collapsed_style.is_some() {
                bail!("[module.{module_name}.collapsed]: a collapsed style without collapsible");
            }
            None
        };

        let controls = raw_module.and_then(|m| m.controls).unwrap_or(false);
        let control = match (scroll, controls) {
            (Some(_), true) => bail!(
                "module {module_name:?} sets both scroll and controls; a player is operated \
                 by its buttons, and a step means nothing to it"
            ),
            (Some(step), false) => match control_of(&source) {
                Some(what) => Some((what, step)),
                None if matches!(source, Source::Native(Which::Command(_))) => bail!(
                    "module {module_name:?} asks to be scrolled, but a command is read \
                     rather than set; `pages = true` is what puts its readings on the wheel"
                ),
                None => bail!(
                    "module {module_name:?} asks to be scrolled, but dbar can only change \
                     what it can also set: a backlight or the volume"
                ),
            },
            (None, true) => match source {
                Source::Native(Which::Media) => Some((Control::Media, 0.0)),
                _ => bail!(
                    "module {module_name:?} asks for controls, which only a media module \
                     has; a backlight or the volume takes scroll instead"
                ),
            },
            (None, false) => None,
        };

        let format = resolve_format(&source, raw_module.and_then(|m| m.format.as_deref()))
            .with_context(|| format!("in [module.{module_name}] format"))?;

        let mut format_alt = Vec::new();
        for (index, written) in raw_module
            .and_then(|m| m.format_alt.as_ref())
            .map(RawAlt::written)
            .unwrap_or_default()
            .iter()
            .enumerate()
        {
            format_alt.push(resolve_format(&source, Some(written)).with_context(|| {
                match index {
                    0 => format!("in [module.{module_name}] format_alt"),
                    // Named by position, since a list of wordings has no other name to
                    // give the one that will not parse.
                    _ => format!(
                        "in [module.{module_name}] format_alt, wording {}",
                        index + 1
                    ),
                }
            })?);
        }

        let alt_animation = raw_module
            .and_then(|m| m.alt_animation.as_deref())
            .map(parse_duration)
            .transpose()
            .with_context(|| format!("in [module.{module_name}]: alt_animation"))?;
        if let Some(animation) = alt_animation {
            if format_alt.is_empty() {
                bail!("[module.{module_name}]: alt_animation without format_alt");
            }
            // The same ceiling a fold answers to, for the same reason: a module changing
            // its mind redraws at screen rate for the whole of the travel, which is only
            // affordable because it is over in a fraction of a second.
            if animation > LONGEST_ANIMATION {
                bail!(
                    "[module.{module_name}]: alt_animation is {animation:?}, longer than \
                     {LONGEST_ANIMATION:?} - the module redraws at screen rate for the \
                     whole of it"
                );
            }
        }

        let alt_button = raw_module
            .and_then(|m| m.alt_button)
            .unwrap_or(Button::Left);
        // Muting is the volume's alone. A key naming a button on a module with nothing to
        // mute is a button that would be present, spelled correctly and ignored.
        if raw_module.and_then(|m| m.mute_button).is_some()
            && !matches!(control, Some((Control::Volume, _)))
        {
            bail!(
                "module {module_name:?} sets `mute_button`, but nothing about it can be \
                 muted; a module operates the volume once it names a `scroll` step"
            );
        }
        let mute_button = raw_module
            .and_then(|m| m.mute_button)
            .unwrap_or(Button::Middle);
        // No default: a button is claimed only where the config asked for it, so a module
        // that never mentions refreshing leaves all three for whatever else wants them.
        let refresh_button = raw_module.and_then(|m| m.refresh_button);
        if refresh_button.is_some()
            && let Err(why) = can_refresh(&source)
        {
            bail!("module {module_name:?} gives a button to refreshing it, but {why}");
        }
        let on_click = raw_module
            .and_then(|m| m.on_click.as_ref())
            .map(|raw| click_actions(raw, module_name))
            .transpose()?;
        let claims = Claims {
            alt: (!format_alt.is_empty()).then_some(alt_button),
            collapse: collapsible.then_some(collapse_button),
            refresh: refresh_button,
            control: control.map(|(what, _)| what),
            mute: mute_button,
        };
        let claimed = buttons_claimed(&claims, on_click.as_ref());
        claim_buttons(module_name, &claimed)?;
        claimed_here.push((module_name.clone(), claimed));

        modules.push(Module {
            name: module_name.clone(),
            source,
            interval,
            signal,
            control,
            collapse,
            alt_button,
            refresh_button,
            // Carried only where there is something to mute, so a press on anything else
            // falls through to whatever the module was already forwarding it to.
            mute_button: matches!(control, Some((Control::Volume, _))).then_some(mute_button),
            on_click: on_click.map(std::sync::Arc::new),
            format,
            format_alt,
            alt_animation,
            style,
            // The names have done their job in the checks above; the runtime rule set
            // is the rules alone, in the order they were sorted into.
            states: states.into_iter().map(|(_, rule)| rule).collect(),
        });
    }

    if let Some(collapse) = &collapse {
        claim_group_button(name, collapse.button, &claimed_here)?;
    }

    // Wildcard groups need a style for blocks that have no `[module.*]` table.
    let fallback = styles
        .get("default")
        .cloned()
        .unwrap_or_else(|| base.clone());

    let separator = raw_group
        .separator
        .as_ref()
        .map(|s| resolve_separator(s, palette))
        .transpose()
        .with_context(|| format!("in [group.{name}.separator]"))?
        .unwrap_or_default();

    let ends = match &raw_group.ends {
        Some(raw) => Ends {
            left: raw.left,
            right: raw.right,
            width: raw.width.unwrap_or(separator.width).max(0.0),
            overlap: raw.overlap.unwrap_or(separator.overlap).max(0.0),
            direction: raw.direction,
        },
        None => Ends::default(),
    };

    let edges = match &raw_group.edges {
        Some(raw) => Edges {
            left: raw.left,
            right: raw.right,
            radius: raw.radius.unwrap_or(raw_group.radius),
        },
        // Without an [edges] table both corners simply use the group radius.
        None => Edges {
            left: EdgeShape::Round,
            right: EdgeShape::Round,
            radius: raw_group.radius,
        },
    };

    let opacity = raw_group.opacity.unwrap_or(1.0);
    if !(0.0..=1.0).contains(&opacity) {
        bail!("in [group.{name}]: opacity is {opacity}, but it has to be between 0.0 and 1.0");
    }
    let border = raw_group.border;
    if !(border.is_finite() && border >= 0.0) {
        bail!("in [group.{name}]: border is a width of zero or more, not {border}");
    }
    // A module's border defaults to its ink. A group has none, and guessing one would draw
    // a line in a colour nothing in the config named.
    let border_color = match (&raw_group.border_color, border > 0.0) {
        (Some(c), _) => palette
            .get(c)
            .with_context(|| format!("in [group.{name}]"))?,
        (None, false) => Color::TRANSPARENT,
        (None, true) => bail!("in [group.{name}]: border = {border} needs a border_color"),
    };
    // The border follows the island's outline, and an end cap is drawn as a shape of its
    // own beside the modules: a line along the outline would cut straight across it.
    if border > 0.0 && (!ends.left.is_none() || !ends.right.is_none()) {
        bail!("in [group.{name}]: a border cannot follow a group with [group.{name}.ends]");
    }

    Ok(Group {
        name: name.to_string(),
        collapse,
        background: match &raw_group.background {
            Some(c) => palette
                .get(c)
                .with_context(|| format!("in [group.{name}]"))?,
            None => Color::TRANSPARENT,
        },
        opacity,
        border,
        border_color,
        padding: raw_group.padding,
        spacing: raw_group.spacing,
        separator,
        edges,
        ends,
        wildcard,
        modules: if wildcard && modules.is_empty() {
            vec![Module {
                name: "*".to_string(),
                source: Source::Provider,
                interval: None,
                signal: None,
                control: None,
                collapse: None,
                alt_button: Button::Left,
                refresh_button: None,
                mute_button: None,
                on_click: None,
                format: resolve_format(&Source::Provider, None)?,
                format_alt: Vec::new(),
                alt_animation: None,
                style: fallback,
                states: Vec::new(),
            }]
        } else {
            modules
        },
    })
}

fn resolve_separator(raw: &RawSeparator, palette: &Palette) -> Result<Separator> {
    Ok(Separator {
        shape: raw.shape,
        width: raw.width.max(0.0),
        direction: raw.direction,
        color: parse_separator_color(&raw.color, palette)?,
        overlap: raw.overlap.max(0.0),
    })
}

/// `previous`, `next`, `foreground` and `background` name a source; anything else is
/// taken as a literal colour or a `$name` reference.
fn parse_separator_color(spec: &str, palette: &Palette) -> Result<SeparatorColor> {
    Ok(match spec {
        "previous" => SeparatorColor::Previous,
        "next" => SeparatorColor::Next,
        "foreground" => SeparatorColor::Foreground,
        "background" => SeparatorColor::Background,
        other => SeparatorColor::Fixed(palette.get(other)?),
    })
}

pub fn default_config_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("dbar").join("config.toml"))
}

#[cfg(test)]
mod tests;
