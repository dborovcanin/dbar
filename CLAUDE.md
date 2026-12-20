# dbar

A small, event-driven Wayland status bar for Sway, SwayFX, niri and Hyprland. It reads
what it shows from `/proc` and `/sys`, renders with `tiny-skia` on a `wlr-layer-shell`
surface, and can also take data from any i3bar-protocol provider.

`spec.md` is the standing plan: architecture, phases, and what is deliberately out
of scope. Read it before starting anything structural.

## What this project is trying to be

A bar that is cheap enough to forget about and configurable enough to be worth keeping.
Every decision below follows from those two, in that order.

## 1. Performance is a feature, not a tuning pass

Memory and CPU footprint are the reason this exists rather than Waybar. Treat a regression
in either as a bug.

- Idle should cost nothing. The bar is event-driven: it redraws when something changed, and
  sleeps otherwise. Never add a permanent loop, an animation tick, or a poll that runs when
  nothing is on screen to change.
- Prefer being told over asking. Where the kernel or a service can notify - inotify, udev,
  `poll()` on a sysfs file, a D-Bus signal - use that instead of an interval. Polling is for
  things that are genuinely sampled, like cpu utilisation and throughput.
- Collectors share one timer. It wakes at the earliest deadline, reads everything due, and
  redraws once. Adding a source must not add a wake-up.
- No activity, no timer, no wake-up. The separate ephemeral timers - collection, command
  spinners, fold and wording travel, submenu grace, autohide - exist so each can stop
  existing, and so animation can never turn the collector schedule into a frame clock. A
  timer is created by the thing that needs it and dropped on the event that ends it; if you
  cannot say what drops it, do not add it.
- Watch allocation on the per-frame path. Layout and rendering run on every redraw; anything
  that allocates there is paid for repeatedly, forever.
- Measure before and after anything that could matter. `/proc/PID/status` for `RssAnon`,
  `/proc/PID/stat` fields 14 and 15 for CPU. Compare release builds - the debug binary is
  ~19 MB RSS against ~9.5 MB for release, so mixing the two invents regressions that are not
  there.
- Dependencies are weight. Each one needs a reason that could not be met in a hundred lines.
  Current deps and why: `tiny-skia` (rasteriser), `cosmic-text` (shaping and fallback),
  `smithay-client-toolkit`/`wayland-client`/`calloop` (Wayland and the event loop), `serde`
  and `toml` (config), `serde_json` (the i3bar protocol), `smol_str` (field names that are
  inline or shared; cosmic-text links it anyway), `jiff` (local time, which needs a tz
  database), `resvg` (icon themes ship their artwork as SVG, and a tray draws whatever an
  application points at; text and raster images are turned off), `signal-hook` and `libc`
  (realtime signals, child-exit notifications and low-level Unix I/O), `anyhow`, `log`,
  `env_logger`. `resvg` and `tiny-skia` are version-aligned on purpose: a mismatch links two
  rasterisers, two path stacks and two PNG decoders into the binary. Move one only with the
  other. Footprint claims are made against the release profile only (`lto`,
  `codegen-units = 1`, `strip`, `panic = "abort"`).

Known and accepted: a changed frame repaints the whole shm buffer, although compositor damage
is limited to changed groups. Layout runs again, while shaped and rasterised text is reused
from bounded caches. CPU partial repaint needs retained-buffer history and is only worth that
machinery if measurement shows a material cost.

## 2. The architecture is layered, and the layers do not leak

```text
config -> source state -> typed fields -> formatter -> layout -> Frame -> backend
```

Three rules hold the whole design together:

- **Protocol parsing ends at the source boundary.** i3bar blocks become `StatusItem`s, native
  collectors publish `Reading`s, and the compositor and tray keep their own typed state. Layout receives
  those current states through `Inputs`; no protocol object or I/O operation reaches geometry.
- **Nothing below `Frame` knows about config, formats or protocols.** `Frame` is positioned
  geometry and colour, so the renderer can be replaced without touching anything above it.
- **A module is data, formatting and interaction, never a widget.** It picks a source, names a
  format, declares state rules and takes pointer actions. It does not nest, hold children, lay
  itself out, own geometry or draw. Placement is the group's; painting is the renderer's.

The flow is one-way, and each layer is ignorant of the next but one. A collector does not know
padding exists. A formatter does not know Wayland exists. The renderer does not know
`/proc/stat` exists. A cpu module does not know `tiny-skia` exists. Keeping that true is what
lets dbar gain features without becoming a UI framework - it is the first rule to defend when a
feature looks like it needs an exception.

Values stay values. A source publishes typed fields with units; formatting reads them without
consuming them. Never parse a number back out of text that was written to be looked at - that
was the original sin this design removed, and it is the thing most likely to creep back in.
Text matching (`contains`, `strip`) is allowed only for i3bar modules, where rendered text
genuinely is all the protocol carries.

Keep the renderer swappable. A GPU backend must be possible without rewriting layout, which
means `Frame`, icons and separator geometry stay free of `tiny-skia` types.

Animation state and timestamps live in `app/animation.rs`. The event loop owns its one shared
timer, and layout sees only the current fold and wording positions; do not put clocks or timer
ownership into layout.

No async runtime. The event loop is `calloop`; cheap reads happen on the main thread, and
anything that genuinely blocks gets a worker thread feeding a `calloop` channel, the way
Sway, niri, Hyprland, i3bar, PipeWire, MPRIS and the tray already do. Workers are conditional
on the resolved configuration. The single signal listener is also conditional: it exists for
realtime refresh signals or click commands, whose children it wakes the event loop to reap. It
is not part of the tray. Commands from the event loop must use bounded or nonblocking delivery
so a stalled worker cannot stall Wayland dispatch. That bound is semantics, not allocation
tuning: a status value superseded before it could be drawn has no viewer, so a full queue drops
rather than grows. An unbounded channel would bank states that never reach a frame and charge
memory for them.

Thread count is not a vanity metric: single-threaded where that is honest, a worker where the
obstacle is real. A hung filesystem, a stuck wireless driver, a stalled bus or a slow command
must never delay the clock, the pointer or Wayland dispatch. A process that sleeps properly
with ten threads beats one that keeps a smaller count by occasionally freezing its own
surface.

`main.rs` is the composition root: it wires Wayland, sources, workers, watchers, signals,
compositor IPC, tray and timers. Explicit wiring beats an abstraction that hides which parts
exist, so its length is not by itself a problem. The rule is that `main.rs` may know **that**
something exists and must not know **how** it works. If a behaviour change needs an edit there
beyond adding or removing a wire, it has been written in the wrong place.

## 3. Both ways of getting data are first-class

Native collectors are the default and the point. The i3bar backend is permanent, not a
transitional thing: it is how dbar shows what it cannot yet read itself, and how someone with
a working i3status-rs or py3status setup moves over gradually.

Neither may compromise the other. A native module must not be shaped by protocol limitations,
and the i3bar path must keep working as collectors are added.

## 4. Not Waybar

Deliberately absent, and staying absent:

- CSS, or any styling language. Styles are a small cascade of named tables.
- An embedded interpreter - no Lua, no JavaScript, no expression language in the config.
- A widget tree, or arbitrary layout.
- Containers, nested groups, or any hierarchy below a module. `bar -> run -> group -> module`
  is flat on purpose, and that flatness is the asset the feature list is resting on.
- Selector engines, user-defined layout constraints, a plugin ABI, DOM-like shared state, or a
  general animation engine.
- Every module Waybar has. dbar covers what a bar is actually for.

The real risk here is not performance. It is feature-driven erosion of that tree: each new
feature offers expressiveness in exchange for one more level of hierarchy. The answer is a
format key, a state rule, a source field, a pointer action or a command - never a new level.

Stated plainly, without the competitive framing: Waybar is an extensible Wayland status-bar
framework, dbar is a purpose-built Wayland status bar. Waybar keeps the lead in module breadth,
compositor coverage, docs and community. dbar's claim is narrower - native sources,
event-driven, no toolkit, no stylesheet, no helper process - and worth making only while true.

Scripting does belong here, but as a source rather than a language: a module can run a
command and take what it prints, which is how anything dbar has no collector for gets onto
the bar. The command is the user's own program, and dbar's side of it stays a source like
any other - it publishes fields, a format decides the wording, and the same state rules
apply. That is the whole extension mechanism, and it is enough precisely because it does not
need dbar to grow a language.

The renderer's vocabulary is text, vector icons, rectangles, rounded rectangles, separators,
clipping and alpha. Adding a primitive needs a real case, not a hypothetical one.

Compatibility with i3status-rust's *configuration file* is not a goal either. Its block model
was good inspiration; its file is not something dbar parses. Never accept a worse design for
the sake of matching it.

## 5. The config should read like prose

TOML, small, and legible without the documentation open.

- Names say what they mean. `interval = "2s"` carries a unit, because `interval = 2` is two
  of something and which something is exactly the point.
- Sensible defaults everywhere. A module that wants the ordinary thing should say only where
  its content comes from.
- Reject mistakes when the config is read, not at three in the morning. An unknown field name
  in a format, a threshold on a field the source does not publish, a signal this system does
  not have - all of these are startup errors that name the module and say what was expected.
  `deny_unknown_fields` is on for a reason.
- Expressive beats terse. Rich, orthogonal keys are worth more than a short file, but every
  key has to earn its place.

`examples/config.toml` is the compiled-in default and must stay runnable with nothing else
installed. `examples/showcase.toml` documents the full surface. Both are parsed by the test
suite, so a config change that breaks them fails the build.

## Working on this

- `make` (debug), `make prod` (release), `make test`, `make clippy`, `make fmt`.
- Tests must not depend on the machine running them. Collectors parse fixtures; layout uses a
  stub text measurer that makes every character one unit wide.
- Clippy is clean and stays clean. So is `cargo fmt --check`.
- Comments explain why, not what. If a line needs a comment to say what it does, rewrite the
  line.
