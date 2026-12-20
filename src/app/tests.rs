use super::*;
use crate::config::ClickActions;

/// These integration checks make real layer surfaces. Require an explicit opt-in to a
/// disposable compositor so `cargo test -- --ignored` cannot touch the user's desktop.
fn compositor_app(config: &str) -> (App, wayland_client::EventQueue<App>) {
    assert_eq!(
        std::env::var("DBAR_TEST_COMPOSITOR").as_deref(),
        Ok("1"),
        "set DBAR_TEST_COMPOSITOR=1 and point WAYLAND_DISPLAY at a disposable compositor"
    );
    let conn = Connection::connect_to_env().expect("the test compositor");
    let (globals, mut queue) = wayland_client::globals::registry_queue_init::<App>(&conn).unwrap();
    let mut app = App::new(
        &globals,
        &queue.handle(),
        conn,
        Config::parse(config).unwrap(),
        None,
    )
    .unwrap();
    for _ in 0..3 {
        queue.roundtrip(&mut app).unwrap();
    }
    assert_eq!(app.bars.len(), 1, "use one headless output");
    app.choose_pixel_format();
    app.draw_if_needed();
    (app, queue)
}

const RELOAD_BAR: &str = r#"
[bar]
height = 30
font = "sans-serif 14"
[left]
groups = ["g"]
[group.g]
modules = ["m"]
[module.m]
source = "cpu"
format = "Hello World"
"#;

#[test]
#[ignore = "requires DBAR_TEST_COMPOSITOR=1 and an isolated Wayland compositor"]
fn reload_preserves_the_configured_autohide_height() {
    let config = RELOAD_BAR.replace("height = 30", "height = 30\nmargin = 6\nautohide = true");
    let (mut app, mut queue) = compositor_app(&config);
    for height in [HIDDEN_HEIGHT, 36] {
        if height != HIDDEN_HEIGHT {
            app.toggle_pinned();
            queue.roundtrip(&mut app).unwrap();
        }
        assert_eq!(app.bars[0].height, height);
        assert!(app.reconfigure(Config::parse(&config).unwrap()));
        assert_eq!(app.bars[0].height, height);
    }
}

#[test]
#[ignore = "requires DBAR_TEST_COMPOSITOR=1 and an isolated Wayland compositor"]
fn a_font_reload_forces_paint_even_when_the_frame_geometry_matches() {
    let (mut app, mut queue) = compositor_app(RELOAD_BAR);
    let before = app.bars[0].frame.clone();
    let surface = app.bars[0]
        .presented
        .expect("the initial frame was painted");
    // A case-only family change replaces the renderer with identical metrics, making
    // this independent of which fonts are installed. Replacing it must invalidate the
    // painted frame even when geometry cannot distinguish the two renderers.
    let mut config = Config::parse(RELOAD_BAR).unwrap();
    config.bar.font_family.make_ascii_uppercase();
    assert!(app.reconfigure(config));
    let after = app.lay_out(0);
    assert_eq!(after.damage(&before), layout::Damage::Rects(vec![]));
    assert_eq!(
        after.damage_since(&before, app.bars[0].presented, surface),
        layout::Damage::All
    );
    queue.roundtrip(&mut app).unwrap();
    app.bars[0].frame_pending = false;
    app.draw_if_needed();
    assert!(app.bars[0].presented.is_some());
}

#[test]
#[ignore = "requires DBAR_TEST_COMPOSITOR=1 and an isolated Wayland compositor"]
fn a_menu_completion_or_disconnect_releases_autohide_without_accepting_stale_replies() {
    let config = RELOAD_BAR.replace("height = 30", "height = 30\nautohide = true");
    let (mut app, _queue) = compositor_app(&config);
    let output = app.bars[0].output.clone();
    for disconnected in [false, true] {
        app.bars[0].autohide.as_mut().unwrap().enter();
        app.opening = Some((output.clone(), "test".into(), 0.0, 20.0, 42));
        app.pointer_left(0);
        assert_eq!(app.bars[0].autohide.as_ref().unwrap().due(), None);
        app.on_tray(crate::tray::Event::Menu {
            key: "test".into(),
            parent: 0,
            request: 41,
            rows: vec![],
        });
        assert!(
            app.opening.is_some(),
            "a stale reply cannot cancel the new request"
        );
        assert_eq!(app.bars[0].autohide.as_ref().unwrap().due(), None);

        app.on_tray(if disconnected {
            crate::tray::Event::Stopped("test disconnect".into())
        } else {
            crate::tray::Event::Menu {
                key: "test".into(),
                parent: 0,
                request: 42,
                rows: vec![],
            }
        });
        assert!(app.opening.is_none());
        assert!(app.bars[0].autohide.as_ref().unwrap().due().is_some());
        assert!(
            app.take_hide_timer(),
            "the event loop can resume the hiding countdown"
        );
        app.release_hide_timer();
    }
}

#[test]
fn a_battery_uevent_requests_a_worker_read() {
    let battery = Which::Battery;
    let mut native = Registry::new(&std::collections::HashMap::from([(
        battery.clone(),
        std::time::Duration::from_secs(30),
    )]));
    assert!(
        native.next_due().is_none(),
        "battery is not on the UI timer"
    );

    let (sender, asked) = std::sync::mpsc::sync_channel(1);
    let triggers =
        std::collections::HashMap::from([(battery.clone(), crate::collect::Trigger::new(sender))]);
    route_watch_event(&triggers, &mut native, watch::Event::Changed(battery));

    assert_eq!(asked.try_recv(), Ok(()), "the worker was asked");
    assert!(
        native.next_due().is_none(),
        "the pushed placeholder stayed off the UI timer"
    );
}

#[test]
fn a_submenu_flips_across_its_row_at_a_horizontal_screen_edge() {
    let root = menu_constraints(false);
    assert!(root.contains(xdg_positioner::ConstraintAdjustment::SlideX));
    assert!(!root.contains(xdg_positioner::ConstraintAdjustment::FlipX));

    let submenu = menu_constraints(true);
    assert!(submenu.contains(xdg_positioner::ConstraintAdjustment::FlipX));
    assert!(submenu.contains(xdg_positioner::ConstraintAdjustment::SlideX));
    assert!(submenu.contains(xdg_positioner::ConstraintAdjustment::FlipY));
    assert!(submenu.contains(xdg_positioner::ConstraintAdjustment::SlideY));
}

#[test]
fn only_an_enabled_submenu_is_opened_by_hover() {
    let row = |id, enabled, submenu| crate::tray::menu::Row {
        id,
        enabled,
        submenu,
        ..Default::default()
    };
    let rows = vec![row(1, true, false), row(2, false, true), row(3, true, true)];

    assert_eq!(pointed_submenu(&rows, Some(0)), None);
    assert_eq!(pointed_submenu(&rows, Some(1)), None);
    assert_eq!(pointed_submenu(&rows, Some(2)), Some(3));
    assert_eq!(pointed_submenu(&rows, None), None);
}

#[test]
fn an_open_or_in_flight_submenu_is_not_opened_again() {
    assert!(submenu_is_current(Some(7), None, 7));
    assert!(submenu_is_current(None, Some((42, 7)), 7));
    assert!(!submenu_is_current(Some(6), None, 7));
    assert!(!submenu_is_current(None, Some((42, 6)), 7));
}

#[test]
fn an_in_flight_submenu_gets_the_same_leave_grace_as_a_mapped_one() {
    assert!(submenu_leave_needs_grace(0, false, true));
    assert!(submenu_leave_needs_grace(0, true, false));
    assert!(submenu_leave_needs_grace(1, false, false));
    assert!(!submenu_leave_needs_grace(0, false, false));
}

/// A placed module with nothing on it, for saying what one gesture key does without
/// describing a whole bar.
fn placed() -> PlacedModule {
    PlacedModule {
        x: 0.0,
        y: 0.0,
        width: 10.0,
        height: 10.0,
        icon: None,
        text: String::new(),
        text_x: 0.0,
        text_y: 5.0,
        content_right: None,
        text_right: None,
        foreground: crate::color::Color::TRANSPARENT,
        background: crate::color::Color::TRANSPARENT,
        radius: 0.0,
        border: 0.0,
        border_color: crate::color::Color::TRANSPARENT,
        action: None,
        name: Some("weather".to_string()),
        alt: None,
        alt_button: Button::Left,
        refresh: None,
        mute: None,
        paged: None,
        collapsible: false,
        collapse_button: Button::Right,
        on_click: None,
    }
}

/// The wheel turns pages on a module that has them. It used to be answered by
/// whatever the module's buttons did, because a notch has no button to compare.
#[test]
fn a_notch_turns_a_page_and_says_which_way() {
    let module = PlacedModule {
        paged: Some(3),
        refresh: Some(Button::Left),
        ..placed()
    };
    assert_eq!(
        gesture(&module, SCROLL_DOWN),
        Gesture::Page {
            count: 3,
            forward: true
        }
    );
    assert_eq!(
        gesture(&module, SCROLL_UP),
        Gesture::Page {
            count: 3,
            forward: false
        }
    );
    assert_eq!(gesture(&module, Button::Left.number()), Gesture::Refresh);
}

/// A module with nothing to page through leaves the notch alone, and it goes on to
/// whatever the module is showing - a volume that scrolls, or a provider's block.
#[test]
fn a_notch_on_a_module_with_one_reading_is_left_alone() {
    let module = PlacedModule {
        refresh: Some(Button::Left),
        ..placed()
    };
    assert_eq!(gesture(&module, SCROLL_UP), Gesture::Forward);
    assert_eq!(gesture(&module, SCROLL_DOWN), Gesture::Forward);
}

/// A program of the user's own is the one thing the config asked for outright, so it
/// takes its button before anything built in looks at it.
#[test]
fn a_program_of_your_own_comes_before_anything_built_in() {
    let actions = ClickActions {
        left: Some(vec!["cal".to_string()]),
        ..ClickActions::default()
    };
    let module = PlacedModule {
        on_click: Some(std::sync::Arc::new(actions)),
        alt: Some(2),
        ..placed()
    };
    assert_eq!(
        gesture(&module, Button::Left.number()),
        Gesture::Run(Button::Left)
    );
    // The button it was not given still does what the module says.
    assert_eq!(gesture(&module, Button::Right.number()), Gesture::Forward);
}

#[test]
fn the_wordings_and_the_folding_answer_to_their_own_buttons() {
    let module = PlacedModule {
        alt: Some(3),
        collapsible: true,
        ..placed()
    };
    assert_eq!(gesture(&module, Button::Left.number()), Gesture::Alt(3));
    assert_eq!(gesture(&module, Button::Right.number()), Gesture::Collapse);
    assert_eq!(gesture(&module, Button::Middle.number()), Gesture::Forward);
}

/// A module the frame did not name has nothing remembered against it, so every press
/// goes to what it is showing.
#[test]
fn a_module_no_gesture_names_forwards_everything() {
    let module = PlacedModule {
        name: None,
        alt: Some(2),
        collapsible: true,
        ..placed()
    };
    for button in [1, 2, 3, SCROLL_UP, SCROLL_DOWN] {
        assert_eq!(gesture(&module, button), Gesture::Forward);
    }
}

fn wheel(value120: i32) -> AxisScroll {
    AxisScroll {
        value120,
        ..AxisScroll::default()
    }
}

fn finger(pixels: f64) -> AxisScroll {
    AxisScroll {
        absolute: pixels,
        ..AxisScroll::default()
    }
}

/// One notch is one step, however many events the wheel takes to report it. A
/// high-resolution wheel sends eighths of a notch, and eight of those are one step
/// rather than eight.
#[test]
fn a_wheel_notch_is_one_step_however_finely_it_arrives() {
    let mut carried = 0.0;
    assert_eq!(steps_of(&wheel(120), &mut carried), 1);

    let mut carried = 0.0;
    let stepped: i32 = (0..8).map(|_| steps_of(&wheel(15), &mut carried)).sum();
    assert_eq!(stepped, 1, "eight eighths of a notch made {stepped} steps");
}

/// A touchpad reports pixels and no notches at all, which is what used to turn a
/// two-finger drag into an adjustment per frame.
#[test]
fn a_finger_has_to_travel_before_anything_moves() {
    let mut carried = 0.0;
    for _ in 0..4 {
        assert_eq!(steps_of(&finger(3.0), &mut carried), 0, "moved too early");
    }
    assert_eq!(steps_of(&finger(3.0), &mut carried), 1);
}

/// Scrolling the other way starts from nothing, so a nudge back does not land on a
/// step that the previous direction had almost paid for.
#[test]
fn turning_around_drops_what_was_carried() {
    let mut carried = 0.0;
    // Three quarters of a notch up: not a step yet, but carried.
    assert_eq!(steps_of(&wheel(90), &mut carried), 0);
    // A full notch down is a full step down. Had the upward remainder still been
    // there it would have paid for three quarters of this one, and nothing would
    // have moved.
    assert_eq!(steps_of(&wheel(-120), &mut carried), -1);
}

/// A fast scroll is still every step it asked for, rather than one.
#[test]
fn a_flick_is_worth_every_step_in_it() {
    let mut carried = 0.0;
    assert_eq!(steps_of(&wheel(600), &mut carried), 5);
}

/// The end of a kinetic scroll leaves nothing behind to leak into the next one.
#[test]
fn the_end_of_a_scroll_clears_what_was_carried() {
    let mut carried = 0.0;
    assert_eq!(steps_of(&finger(10.0), &mut carried), 0);
    let stop = AxisScroll {
        stop: true,
        ..AxisScroll::default()
    };
    assert_eq!(steps_of(&stop, &mut carried), 0);
    assert_eq!(carried, 0.0);
    assert_eq!(
        steps_of(&finger(10.0), &mut carried),
        0,
        "carried across a stop"
    );
}

#[test]
fn group_button_precedes_every_child_gesture_and_forwarded_action() {
    use crate::layout::{ClickTarget, PlacedGroup};
    use crate::status::Control;
    let actions = [
        None,
        Some(ActionTarget::Control {
            what: Control::Volume,
            step: 5.0,
        }),
        Some(ActionTarget::Control {
            what: Control::Brightness,
            step: 5.0,
        }),
        Some(ActionTarget::Control {
            what: Control::Media,
            step: 0.0,
        }),
        Some(ActionTarget::Tray { key: "tray".into() }),
        Some(ActionTarget::I3Bar {
            name: Some("block".into()),
            instance: None,
        }),
        Some(ActionTarget::Desktop(
            crate::desktop::Command::FocusWorkspace {
                id: 1,
                name: "1".into(),
            },
        )),
    ];
    let modules = [
        PlacedModule {
            on_click: Some(std::sync::Arc::new(ClickActions {
                left: Some(vec!["true".into()]),
                middle: Some(vec!["true".into()]),
                right: Some(vec!["true".into()]),
            })),
            ..placed()
        },
        PlacedModule {
            collapsible: true,
            ..placed()
        },
        PlacedModule {
            alt: Some(3),
            ..placed()
        },
        PlacedModule {
            refresh: Some(Button::Left),
            ..placed()
        },
        PlacedModule {
            mute: Some(Button::Middle),
            ..placed()
        },
        PlacedModule {
            paged: Some(3),
            ..placed()
        },
        placed(),
    ];
    for reserved in [Button::Left, Button::Middle, Button::Right] {
        for module in &modules {
            for action in &actions {
                let mut child = module.clone();
                child.x = 5.0;
                child.y = 2.0;
                child.action = action.clone();
                let mut next = child.clone();
                next.x = 20.0;
                let group = PlacedGroup {
                    collapse: Some(("system".into(), reserved)),
                    content_right: None,
                    text_right: None,
                    content_edge: None,
                    x: 0.0,
                    y: 0.0,
                    width: 40.0,
                    height: 16.0,
                    background: crate::color::Color::TRANSPARENT,
                    opacity: 1.0,
                    border: 0.0,
                    border_color: crate::color::Color::TRANSPARENT,
                    edges: crate::geometry::Edges {
                        left: crate::config::EdgeShape::Round,
                        right: crate::config::EdgeShape::Round,
                        radius: 4.0,
                    },
                    modules: vec![child, next],
                    separators: vec![],
                };
                let frame = Frame {
                    groups: vec![group],
                    ..Frame::default()
                };
                // Both children, horizontal/vertical padding, and the internal gap.
                for x in [0.0, 6.0, 16.0, 21.0, 39.0] {
                    for y in [0.0, 5.0, 15.0] {
                        assert!(matches!(
                            frame.click_at(x, y, reserved.number()),
                            Some(ClickTarget::Group("system"))
                        ));
                    }
                }
                for button in 1..=5 {
                    if button == reserved.number() {
                        continue;
                    }
                    let Some(ClickTarget::Module(hit)) = frame.click_at(6.0, 5.0, button) else {
                        panic!("lost child button {button}")
                    };
                    assert!(std::ptr::eq(hit, &frame.groups[0].modules[0]));
                    assert_eq!(gesture(hit, button), gesture(module, button));
                    assert!(frame.click_at(16.0, 5.0, button).is_none());
                }
                assert!(frame.click_at(40.0, 5.0, reserved.number()).is_none());
            }
        }
    }
}

#[test]
fn a_hiding_bar_keeps_its_margin_inside_its_surface_on_the_edge_side() {
    assert_eq!(inset(Edge::Top, 3, 31), (3, 28));
    assert_eq!(inset(Edge::Bottom, 3, 31), (0, 28));
    assert_eq!(inset(Edge::Top, 0, 28), (0, 28));
    // Before the compositor has answered with the taller size, there is no bar to place.
    assert_eq!(inset(Edge::Top, 3, 1).1, 0);
}

#[test]
fn a_reload_keeps_what_a_module_was_doing_and_forgets_a_module_that_is_gone() {
    let config = crate::config::Config::parse(
        r#"
[bar]
height = 30

[right]
groups = ["kept", "gone"]

[group.kept]
modules = ["cpu"]

[group.gone]
modules = ["weather"]

[module.cpu]
source = "cpu"

[module.weather]
source = "cpu"
"#,
    )
    .expect("the config before");
    let mut alt = std::collections::HashMap::from([
        ("cpu".to_string(), 1),
        ("weather".to_string(), 1),
        ("renamed".to_string(), 2),
    ]);
    let mut pages = std::collections::HashMap::from([("weather".to_string(), 3)]);
    let mut collapsed = std::collections::HashSet::from(["cpu".to_string()]);
    let mut groups = std::collections::HashSet::from(["kept".to_string(), "gone".to_string()]);

    forget_missing(&config, &mut alt, &mut pages, &mut collapsed, &mut groups);
    // Everything the file still names is untouched, including a module in a group that is
    // about to go: the two are kept by different names.
    assert_eq!(alt.get("cpu"), Some(&1));
    assert_eq!(alt.get("weather"), Some(&1));
    assert_eq!(pages.get("weather"), Some(&3));
    assert!(collapsed.contains("cpu"));
    assert!(groups.contains("gone"));
    // A module that was never in the file is gone whether or not a reload happened.
    assert!(!alt.contains_key("renamed"));

    let smaller = crate::config::Config::parse(
        r#"
[bar]
height = 30

[right]
groups = ["kept"]

[group.kept]
modules = ["cpu"]

[module.cpu]
source = "cpu"
"#,
    )
    .expect("the config after");
    forget_missing(&smaller, &mut alt, &mut pages, &mut collapsed, &mut groups);
    assert_eq!(
        alt.get("cpu"),
        Some(&1),
        "a module still there keeps its wording"
    );
    assert!(collapsed.contains("cpu"), "and its fold");
    assert!(
        !alt.contains_key("weather"),
        "a module that is gone takes its wording"
    );
    assert!(pages.is_empty(), "and its page");
    assert_eq!(
        groups.into_iter().collect::<Vec<_>>(),
        vec!["kept".to_string()],
        "a group that is gone takes its fold"
    );
}
