#[test]
fn invalid_font_sizes_are_rejected_before_shaping() {
    for size in ["0", "-1", "NaN", "inf", "1e99"] {
        let err = Config::parse(&format!(
            r#"[bar]
font = "DejaVu Sans {size}""#
        ))
        .unwrap_err();
        assert!(err.to_string().contains("[bar] font"), "{err}");
    }
}

/// A config with one module, so a button test says only what it is about.
fn one_module(body: &str) -> String {
    format!(
        r#"
[bar]
height = 30

[right]
groups = ["g"]

[group.g]
modules = ["m"]

[module.m]
{body}
"#
    )
}

/// How a command module's program is run, given what its `interval` says.
fn run_of(interval: &str) -> crate::collect::command::Run {
    let body = match interval.is_empty() {
        true => "source = \"command\"\ncommand = [\"true\"]".to_string(),
        false => {
            format!("source = \"command\"\ncommand = [\"true\"]\ninterval = \"{interval}\"")
        }
    };
    let cfg = Config::parse(&one_module(&body)).expect("a command module");
    match &cfg.modules().next().unwrap().source {
        Source::Native(Which::Command(spec)) => spec.run,
        other => panic!("source is {other:?}"),
    }
}

#[test]
fn a_command_with_no_interval_streams() {
    use crate::collect::command::Run;
    // The cheapest arrangement, and so the one you get by saying nothing: no process
    // is started to find out that nothing changed.
    assert_eq!(run_of(""), Run::Stream);
}

#[test]
fn an_interval_runs_the_command_again_that_often() {
    use crate::collect::command::Run;
    assert_eq!(run_of("30s"), Run::Every(Duration::from_secs(30)));
    assert_eq!(run_of("2m"), Run::Every(Duration::from_secs(120)));
}

#[test]
fn once_runs_it_at_startup_and_then_only_when_asked() {
    use crate::collect::command::Run;
    assert_eq!(run_of("once"), Run::Once);
    assert_eq!(run_of("ONCE"), Run::Once, "case is not the point");
}

#[test]
fn an_interval_that_would_never_stop_running_is_refused() {
    // A command run every no-time forks as fast as the machine can. Durations are
    // already required to be positive, which covers it.
    let e = Config::parse(&one_module(
        "source = \"command\"\ncommand = [\"true\"]\ninterval = \"0s\"",
    ))
    .expect_err("a zero interval never stops running");
    assert!(format!("{e:#}").contains("positive"), "{e:#}");
}

#[test]
fn an_interval_that_is_neither_a_period_nor_once_says_so() {
    let e = Config::parse(&one_module(
        "source = \"command\"\ncommand = [\"true\"]\ninterval = \"sometimes\"",
    ))
    .expect_err("that is not a schedule");
    let message = format!("{e:#}");
    assert!(message.contains("once"), "{message}");
}

#[test]
fn the_same_program_on_two_schedules_is_two_programs() {
    // Identity is the argv and how it is run: two modules that want the same script
    // at different rates want two of it, and sharing one would give one of them the
    // other's schedule.
    use crate::collect::command::Run;
    let a = crate::collect::CommandSpec {
        argv: vec!["s".to_string()],
        run: Run::Every(Duration::from_secs(1)),
        pages: false,
        fields: crate::collect::command::PLAIN.into(),
        timeout: DEFAULT_COMMAND_TIMEOUT,
    };
    let b = crate::collect::CommandSpec {
        run: Run::Every(Duration::from_secs(60)),
        ..a.clone()
    };
    let same = a.clone();
    assert_ne!(a, b);
    assert_eq!(a, same);

    // And so is the deadline: one module willing to wait a minute for a script and
    // another that is not are asking for different things from the same program.
    let patient = crate::collect::CommandSpec {
        timeout: Duration::from_secs(60),
        ..a.clone()
    };
    assert_ne!(a, patient);
}

/// The list `--fields` answers from and the list a module may name have to be the
/// same list. They are written out separately - one is a table, the other a match -
/// so this is what stops them drifting apart, which would be help that lies.
#[test]
fn every_source_a_module_can_name_is_one_the_help_lists() {
    for (name, listed) in sources() {
        let body = match name {
            "command" => format!("source = \"{name}\"\ncommand = [\"true\"]"),
            _ => format!("source = \"{name}\""),
        };
        let cfg = Config::parse(&one_module(&body))
            .unwrap_or_else(|e| panic!("a module reading from {name:?}: {e:#}"));
        let resolved = &cfg.modules().next().expect("one module").source;
        let listed: Vec<&str> = listed.fields().iter().map(|f| f.name.as_str()).collect();
        let real: Vec<&str> = resolved.fields().iter().map(|f| f.name.as_str()).collect();
        assert_eq!(listed, real, "{name} publishes something else than it says");
    }
}

/// Two modules on one command share a process, so they have to share a schema too:
/// what only one of them declared would otherwise be parsed out of the output and
/// thrown away, leaving a module that validated and then drew nothing.
#[test]
fn modules_sharing_a_command_share_every_field_they_declared() {
    let text = r#"
[bar]
height = 30

[right]
groups = ["g"]

[group.g]
modules = ["temp", "wind"]

[module.temp]
source = "command"
command = ["weather"]
interval = "10m"
fields = { temp = "number" }
format = "$temp"

[module.wind]
source = "command"
command = ["weather"]
interval = "10m"
fields = { wind = "number" }
format = "$wind"
"#;
    let cfg = Config::parse(text).expect("two modules on one command");
    for module in cfg.modules() {
        let Source::Native(Which::Command(spec)) = &module.source else {
            panic!("{} is not a command module", module.name);
        };
        let names: Vec<&str> = spec.fields.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["temp", "wind"], "in module {:?}", module.name);
    }

    // And one command, not two: the schemas differing is not what tells two of them
    // apart.
    let collectors = cfg.collectors();
    assert_eq!(collectors.len(), 1);
    let Which::Command(command) = collectors.keys().next().unwrap() else {
        unreachable!()
    };
    let schema = Arc::downgrade(&command.fields);
    drop(collectors);
    assert!(schema.upgrade().is_some());
    drop(cfg);
    assert!(
        schema.upgrade().is_none(),
        "discarded config kept its schema"
    );
}

/// Sharing a reading means agreeing about what is in it. Two modules that do not are
/// told so by name, rather than one of them silently deciding.
#[test]
fn modules_sharing_a_command_may_not_disagree_about_a_field() {
    let text = r#"
[bar]
height = 30

[right]
groups = ["g"]

[group.g]
modules = ["a", "b"]

[module.a]
source = "command"
command = ["weather"]
interval = "10m"
fields = { load = "number" }
format = "$load"

[module.b]
source = "command"
command = ["weather"]
interval = "10m"
fields = { load = "text" }
format = "$load"
"#;
    let e = Config::parse(text).expect_err("two kinds for one field");
    let message = format!("{e:#}");
    assert!(
        message.contains("\"a\"") && message.contains("\"b\""),
        "{message}"
    );
    assert!(message.contains("load"), "{message}");
}

/// A bar that draws nothing the compositor knows must not connect to it: two sockets,
/// two threads and a tree read on every window title are the cost of asking.
#[test]
fn a_config_says_which_halves_of_the_compositor_it_needs() {
    let native = Config::parse(
        "[bar]\nheight = 30\n\n[right]\ngroups = [\"g\"]\n\n\
             [group.g]\nmodules = [\"cpu\"]\n\n[module.cpu]\nsource = \"cpu\"\n",
    )
    .expect("a native config");
    assert!(!native.needs_windows());
    assert!(!native.needs_workspaces());
    assert!(!native.needs_language());
    assert!(!native.needs_mode());

    let desktop = Config::parse(
        "[bar]\nheight = 30\n\n[right]\ngroups = [\"g\"]\n\n\
             [group.g]\nmodules = [\"ws\"]\n\n[module.ws]\nsource = \"workspaces\"\n",
    )
    .expect("a workspace config");
    // A workspace list is not a window title: the tree is what costs, and nothing here
    // reads it.
    assert!(desktop.needs_workspaces());
    assert!(!desktop.needs_windows());
}

/// The argv a command module ends up with, given what it wrote.
fn argv_of(body: &str) -> Vec<String> {
    let cfg = Config::parse(&one_module(body)).expect("a command module");
    match &cfg.modules().next().unwrap().source {
        Source::Native(Which::Command(spec)) => spec.argv.clone(),
        other => panic!("source is {other:?}"),
    }
}

/// The knobs are arguments, in the order they were written: what they mean is the
/// script's business, which is what keeps one script good for two cities.
#[test]
fn params_are_handed_to_the_command_as_further_arguments() {
    let argv = argv_of(
        "source = \"command\"\ncommand = [\"weather\", \"--quiet\"]\n\
             params = [\"metric\", \"45.25,19.83\"]",
    );
    assert_eq!(argv, ["weather", "--quiet", "metric", "45.25,19.83"]);
}

/// Two modules running the same script with different knobs want two of it, since
/// what is run is what tells one command from another.
#[test]
fn changing_a_param_asks_for_a_different_command() {
    let here = argv_of("source = \"command\"\ncommand = [\"w\"]\nparams = [\"here\"]");
    let there = argv_of("source = \"command\"\ncommand = [\"w\"]\nparams = [\"there\"]");
    assert_ne!(here, there);
}

/// One command asked about three places says three things, and the module scrolls
/// between them.
#[test]
fn a_command_can_publish_a_page_per_line() {
    let cfg = Config::parse(&one_module(
        "source = \"command\"\ncommand = [\"weather\"]\ninterval = \"once\"\npages = true",
    ))
    .expect("a command with pages");
    match &cfg.modules().next().unwrap().source {
        Source::Native(Which::Command(spec)) => assert!(spec.pages),
        other => panic!("source is {other:?}"),
    }
}

/// Paging is what a run's lines mean, so two modules that read them differently are
/// two commands rather than one they would have to agree about.
#[test]
fn a_command_is_given_a_deadline_whether_it_asks_for_one_or_not() {
    let cfg = Config::parse(&one_module(
        "source = \"command\"\ncommand = [\"w\"]\ninterval = \"1s\"",
    ))
    .expect("a command module");
    let spec = match &cfg.modules().next().unwrap().source {
        Source::Native(Which::Command(spec)) => spec.clone(),
        other => panic!("expected a command, got {other:?}"),
    };
    assert_eq!(spec.timeout, DEFAULT_COMMAND_TIMEOUT);

    let cfg = Config::parse(&one_module(
        "source = \"command\"\ncommand = [\"w\"]\ninterval = \"1s\"\ntimeout = \"2s\"",
    ))
    .expect("a command module with a deadline");
    let spec = match &cfg.modules().next().unwrap().source {
        Source::Native(Which::Command(spec)) => spec.clone(),
        other => panic!("expected a command, got {other:?}"),
    };
    assert_eq!(spec.timeout, Duration::from_secs(2));
}

/// The table of running programs is a fixed size, because a signal handler reads it and
/// a handler may not take a lock. A config that could overrun it is refused when it is
/// read: the alternative is a program silently left behind when the bar stops.
///
/// What counts is the collector, not the module. Two modules that name the same command
/// share one collector and so one program, the way two modules reading the processor
/// share one reading.
#[test]
fn a_config_that_runs_more_programs_than_can_be_stopped_is_refused() {
    // `how_many` modules, each running its own program unless `share` is set, in which
    // case they all name the same one.
    let modules = |how_many: usize, share: bool| {
        let names: Vec<String> = (0..how_many).map(|n| format!("run{n}")).collect();
        let mut text = format!("[left]\ngroups = [\"g\"]\n[group.g]\nmodules = {names:?}\n");
        for (n, name) in names.iter().enumerate() {
            let argv = match share {
                true => "\"true\"".to_string(),
                false => format!("\"true\", \"{n}\""),
            };
            text += &format!(
                "[module.{name}]\nsource = \"command\"\ncommand = [{argv}]\nformat = \"$text\"\n"
            );
        }
        text
    };
    let all = crate::proc::AT_ONCE;
    Config::parse(&modules(all, false)).expect("as many programs as dbar can keep track of");
    // Sharing one command is one program, however many modules show it.
    Config::parse(&modules(all + 20, true)).expect("many modules, one program");

    let e = Config::parse(&modules(all + 1, false))
        .expect_err("one more program than dbar can keep track of");
    let message = format!("{e:#}");
    assert!(message.contains(&format!("{all}")), "{message}");
    assert!(message.contains("command modules"), "{message}");
}

/// A streaming command is meant to sit there, so a deadline on one would mean killing
/// a working program for doing its job.""
#[test]
fn a_streaming_command_cannot_be_given_a_deadline() {
    let e = Config::parse(&one_module(
        "source = \"command\"\ncommand = [\"tail\"]\ntimeout = \"2s\"",
    ))
    .expect_err("a streaming command has nothing to time out");
    let message = format!("{e:#}");
    assert!(message.contains("timeout"), "{message}");
    assert!(message.contains("interval"), "{message}");
}

#[test]
fn a_deadline_on_a_module_that_runs_nothing_is_rejected() {
    let e = Config::parse(&one_module("source = \"cpu\"\ntimeout = \"2s\""))
        .expect_err("only a command has a run to time out");
    let message = format!("{e:#}");
    assert!(message.contains("timeout"), "{message}");
    assert!(message.contains("command"), "{message}");
}

#[test]
fn paging_tells_one_command_from_another() {
    use crate::collect::command::Run;
    let plain = crate::collect::CommandSpec {
        argv: vec!["w".to_string()],
        run: Run::Once,
        pages: false,
        fields: crate::collect::command::PLAIN.into(),
        timeout: DEFAULT_COMMAND_TIMEOUT,
    };
    let paged = crate::collect::CommandSpec {
        pages: true,
        ..plain.clone()
    };
    assert_ne!(plain, paged);
}

#[test]
fn a_streaming_command_has_no_lines_to_page_between() {
    let e = Config::parse(&one_module(
        "source = \"command\"\ncommand = [\"tail\"]\npages = true",
    ))
    .expect_err("a streaming command sends a reading per line as it goes");
    let message = format!("{e:#}");
    assert!(message.contains("interval"), "{message}");
}

#[test]
fn pages_belong_to_a_command_and_nothing_else() {
    let e = Config::parse(&one_module("source = \"cpu\"\npages = true"))
        .expect_err("a cpu module publishes one reading");
    let message = format!("{e:#}");
    assert!(message.contains("pages"), "{message}");
}

/// `scroll` is for what dbar can set as well as read. A command module is scrolled
/// too, but through its pages, so the error says which key that is.
#[test]
fn scrolling_a_command_points_at_pages() {
    let e = Config::parse(&one_module(
        "source = \"command\"\ncommand = [\"w\"]\nscroll = \"5%\"",
    ))
    .expect_err("a command is not something dbar can set");
    let message = format!("{e:#}");
    assert!(message.contains("pages = true"), "{message}");
}

#[test]
fn params_belong_to_a_command_and_nothing_else() {
    let e = Config::parse(&one_module("source = \"cpu\"\nparams = [\"metric\"]"))
        .expect_err("a cpu module runs nothing to pass them to");
    let message = format!("{e:#}");
    assert!(message.contains("params"), "{message}");
    assert!(message.contains("command"), "{message}");
}

/// A reading that costs a request to somebody else's server is worth asking for
/// rather than taking on a schedule, and this is what asks.
#[test]
fn a_button_can_ask_a_source_to_be_read_again() {
    let cfg = Config::parse(&one_module(
        "source = \"command\"\ncommand = [\"weather\"]\ninterval = \"once\"\n\
             refresh_button = \"left\"",
    ))
    .expect("a command that answers when asked");
    let module = cfg.modules().next().expect("the one module");
    assert_eq!(module.refresh_button, Some(Button::Left));
    assert_eq!(cfg.refreshable().len(), 1, "something can ask for it");
}

/// A command nothing can ask keeps no way of being asked, so one that answers once is
/// done when it has answered rather than parking a thread on a question that cannot
/// come.
#[test]
fn a_command_nobody_can_ask_is_not_askable() {
    let cfg = Config::parse(&one_module(
        "source = \"command\"\ncommand = [\"uname\"]\ninterval = \"once\"",
    ))
    .expect("a command module");
    assert!(cfg.refreshable().is_empty());
}

#[test]
fn a_streaming_command_has_no_run_to_bring_forward() {
    let e = Config::parse(&one_module(
        "source = \"command\"\ncommand = [\"tail\"]\nrefresh_button = \"left\"",
    ))
    .expect_err("a streaming command speaks for itself");
    let message = format!("{e:#}");
    assert!(message.contains("interval"), "{message}");
}

/// The volume arrives when it moves. Asking for it would be asking a collector that
/// exists only to say it cannot answer, so the config says so instead.
#[test]
fn a_source_that_arrives_on_its_own_cannot_be_asked() {
    for key in ["refresh_button = \"left\"", "signal = 3"] {
        let e = Config::parse(&one_module(&format!("source = \"audio\"\n{key}")))
            .expect_err("the volume is not read");
        let message = format!("{e:#}");
        assert!(message.contains("arrives when it changes"), "{message}");
    }
}

/// Battery and temperature readings arrive through worker channels, but they are still
/// collectors dbar owns and can be brought forward through the worker's trigger.
#[test]
fn a_worker_collector_can_be_asked_for_a_fresh_reading() {
    for (source, settings) in [("battery", ""), ("temperature", "\nchip = \"nvme\"")] {
        let cfg = Config::parse(&one_module(&format!(
            "source = {source:?}{settings}\nrefresh_button = \"left\""
        )))
        .unwrap_or_else(|e| panic!("{source} can be refreshed: {e:#}"));
        assert_eq!(cfg.refreshable().len(), 1);
    }
}

#[test]
fn refreshing_cannot_take_a_button_something_else_has() {
    let e = Config::parse(&one_module(
        "source = \"command\"\ncommand = [\"weather\"]\ninterval = \"once\"\n\
             format_alt = \"$text!\"\nrefresh_button = \"left\"",
    ))
    .expect_err("the left button was already turning the page");
    let message = format!("{e:#}");
    assert!(message.contains("format_alt"), "{message}");
    assert!(message.contains("refresh_button"), "{message}");
}

#[test]
fn a_click_can_run_a_program_of_your_own() {
    let cfg = Config::parse(&one_module(
        "source = \"time\"\non_click = { left = [\"cal\", \"-3\"] }",
    ))
    .expect("a clock with something to run");
    let module = cfg.modules().next().expect("the one module");
    let actions = module.on_click.as_ref().expect("on_click was written");
    assert_eq!(
        actions.for_button(Button::Left),
        Some(["cal".to_string(), "-3".to_string()].as_slice())
    );
    assert_eq!(actions.for_button(Button::Right), None);
}

#[test]
fn a_button_given_nothing_to_run_is_a_mistake_worth_stopping_for() {
    let e = Config::parse(&one_module(
        "source = \"time\"\non_click = { left = [\"\"] }",
    ))
    .expect_err("an empty program name runs nothing");
    let message = format!("{e:#}");
    assert!(message.contains("on_click.left"), "{message}");
    assert!(message.contains("[module.m]"), "{message}");
}

#[test]
fn further_wordings_answer_to_the_left_button_unless_told_otherwise() {
    let cfg = Config::parse(&one_module(
        "source = \"cpu\"\nformat_alt = \"$utilization\"",
    ))
    .expect("a module with a second wording");
    assert_eq!(cfg.modules().next().unwrap().alt_button, Button::Left);

    let moved = Config::parse(&one_module(
        "source = \"cpu\"\nformat_alt = \"$utilization\"\nalt_button = \"middle\"",
    ))
    .expect("the button is the config's to choose");
    assert_eq!(moved.modules().next().unwrap().alt_button, Button::Middle);
}

#[test]
fn two_things_wanting_one_button_is_a_startup_error() {
    // The left button cannot both run a program and move through wordings; picking a
    // winner silently would leave the loser spelled correctly and doing nothing.
    let e = Config::parse(&one_module(
        "source = \"cpu\"\nformat_alt = \"$utilization\"\non_click = { left = [\"true\"] }",
    ))
    .expect_err("the left button was given away twice");
    let message = format!("{e:#}");
    assert!(message.contains("left"), "{message}");
    assert!(message.contains("format_alt"), "{message}");
    assert!(message.contains("on_click.left"), "{message}");

    // Moving one of them off it settles the matter.
    Config::parse(&one_module(
            "source = \"cpu\"\nformat_alt = \"$utilization\"\nalt_button = \"middle\"\non_click = { left = [\"true\"] }",
        ))
        .expect("nothing is claimed twice now");
}

#[test]
fn folding_answers_to_the_right_button_unless_told_otherwise() {
    let cfg = Config::parse(&one_module(
        "source = \"cpu\"\ncollapsible = true\nicon = \"$cpu\"",
    ))
    .expect("a module that folds");
    assert_eq!(
        cfg.modules()
            .next()
            .unwrap()
            .collapse
            .as_ref()
            .unwrap()
            .button,
        Button::Right
    );

    // Moved off the right, which then leaves the right free for something else.
    let moved = Config::parse(&one_module(
            "source = \"cpu\"\ncollapsible = true\nicon = \"$cpu\"\ncollapse_button = \"middle\"\non_click = { right = [\"true\"] }",
        ))
        .expect("nothing is claimed twice");
    let module = moved.modules().next().unwrap();
    assert_eq!(module.collapse.as_ref().unwrap().button, Button::Middle);
    assert!(module.on_click.is_some());
}

#[test]
fn muting_answers_to_the_middle_button_unless_told_otherwise() {
    let cfg =
        Config::parse(&one_module("source = \"audio\"\nscroll = \"5%\"")).expect("a volume module");
    assert_eq!(
        cfg.modules().next().unwrap().mute_button,
        Some(Button::Middle)
    );

    // Moved onto the left, with the wordings moved off it so nothing is claimed twice.
    let moved = Config::parse(&one_module(
            "source = \"audio\"\nscroll = \"5%\"\nmute_button = \"left\"\nformat_alt = [\" $volume \"]\nalt_button = \"right\"",
        ))
        .expect("nothing is claimed twice");
    assert_eq!(
        moved.modules().next().unwrap().mute_button,
        Some(Button::Left)
    );

    // A module with nothing to mute carries no button for it, so the press falls
    // through to whatever the module was forwarding to.
    let cpu = Config::parse(&one_module("source = \"cpu\"")).expect("a cpu module");
    assert_eq!(cpu.modules().next().unwrap().mute_button, None);
}

#[test]
fn muting_is_refused_where_there_is_nothing_to_mute() {
    let e = Config::parse(&one_module("source = \"cpu\"\nmute_button = \"left\""))
        .expect_err("a cpu module cannot be muted");
    assert!(format!("{e:#}").contains("mute_button"), "{e:#}");
}

#[test]
fn the_button_that_mutes_is_claimed_like_any_other() {
    // The volume's own button is taken, so a program cannot be given the same one.
    let e = Config::parse(&one_module(
        "source = \"audio\"\nscroll = \"5%\"\non_click = { middle = [\"true\"] }",
    ))
    .expect_err("muting is already on the middle");
    assert!(format!("{e:#}").contains("mute_button"), "{e:#}");

    // Moving the mute frees the button it left behind.
    Config::parse(&one_module(
            "source = \"audio\"\nscroll = \"5%\"\nmute_button = \"right\"\non_click = { middle = [\"true\"] }",
        ))
        .expect("the middle is free once muting has moved off it");
}

#[test]
fn a_button_a_native_control_already_uses_is_claimed_too() {
    // `controls` on a player is the left button, and a right click folds any module
    // down, so neither is free to be given away a second time.
    let e = Config::parse(&one_module(
        "source = \"media\"\ncontrols = true\non_click = { left = [\"true\"] }",
    ))
    .expect_err("play and pause are already on the left");
    assert!(format!("{e:#}").contains("controls"), "{e:#}");

    let e = Config::parse(&one_module(
        "source = \"cpu\"\ncollapsible = true\non_click = { right = [\"true\"] }",
    ))
    .expect_err("folding is already on the right");
    assert!(format!("{e:#}").contains("collapsible"), "{e:#}");
}

use super::*;

#[test]
fn the_built_in_default_config_parses() {
    Config::parse(DEFAULT_CONFIG).expect("the compiled-in default must parse");
}

#[test]
fn a_format_naming_an_unknown_field_is_rejected() {
    let config = r##"
[left]
groups = ["g"]

[group.g]
modules = ["cpu"]

[module.cpu]
format = "$nope"
"##;
    let e = Config::parse(config).expect_err("an unknown field must be reported");
    let message = format!("{e:#}");
    assert!(message.contains("[module.cpu]"), "{message}");
    assert!(message.contains("$nope"), "{message}");
}

#[test]
fn a_format_is_checked_against_the_source_it_reads() {
    let config = r##"
[left]
groups = ["g"]

[group.g]
modules = ["win"]

[module.win]
source = "window"
format = "$text"
"##;
    // `$text` is the provider's field; the window module publishes `$title`.
    let e = Config::parse(config).expect_err("the wrong source's field must be reported");
    assert!(format!("{e:#}").contains("title"), "{e:#}");
}

#[test]
fn a_layout_mapping_belongs_to_the_module_that_reads_it() {
    let config = |source: &str| {
        format!(
            r##"
[left]
groups = ["g"]

[group.g]
modules = ["lang"]

[module.lang]
source = "{source}"

[module.lang.layouts]
"English (US)" = "EN"
"##
        )
    };

    let parsed = Config::parse(&config("language")).expect("parses");
    assert!(parsed.needs_language());
    let Source::Language(layouts) = &parsed.modules().next().expect("one module").source else {
        panic!("the module should read the compositor's keyboard layout");
    };
    assert_eq!(layouts["English (US)"], "EN");

    // On anything else the table would quietly do nothing, which is how a config comes
    // to be wrong for months.
    let e = Config::parse(&config("cpu")).expect_err("a misplaced mapping must be reported");
    assert!(format!("{e:#}").contains("layouts"), "{e:#}");
}

#[test]
fn a_workspace_icon_must_name_a_native_icon() {
    let config = r##"
[left]
groups = ["g"]

[group.g]
modules = ["ws"]

[module.ws]
source = "workspaces"
icons = { "1" = "$not-an-icon" }
"##;
    let error = format!(
        "{:#}",
        Config::parse(config).expect_err("an unknown workspace icon must be rejected")
    );
    assert!(error.contains("workspace \"1\""), "{error}");
    assert!(
        error.contains("unknown native icon \"$not-an-icon\""),
        "{error}"
    );
}

#[test]
fn a_bar_without_a_language_module_never_asks_for_one() {
    let config = r##"
[left]
groups = ["g"]

[group.g]
modules = ["win"]

[module.win]
source = "window"
"##;
    assert!(!Config::parse(config).expect("parses").needs_language());
}

#[test]
fn durations_need_a_unit() {
    assert_eq!(parse_duration("2s").unwrap(), Duration::from_secs(2));
    assert_eq!(parse_duration("500ms").unwrap(), Duration::from_millis(500));
    assert_eq!(parse_duration("1m").unwrap(), Duration::from_secs(60));
    assert_eq!(parse_duration(" 1h ").unwrap(), Duration::from_secs(3600));
    assert_eq!(parse_duration("0.5s").unwrap(), Duration::from_millis(500));

    // "2" reads as two of something, and which something is the point.
    assert!(parse_duration("2").is_err());
    assert!(parse_duration("2w").is_err());
    assert!(parse_duration("0s").is_err());
    assert!(parse_duration("-1s").is_err());
    assert!(parse_duration("s").is_err());
}

/// A flag is compared against the words it is drawn with, so a source that publishes
/// one where it used to publish text does not silence every config that matched on the
/// word. The audio module's `muted` is exactly that: it was `"yes"` and `"no"` as text
/// before it was the flag it always was.
#[test]
fn a_state_rule_matches_a_flag_by_the_word_it_is_drawn_with() {
    use crate::status::Value;

    let config = |compare: &str| {
        format!(
            r##"
[left]
groups = ["g"]
[group.g]
modules = ["vol"]
[module.vol]
source = "audio"
format = "$volume"
[module.vol.states.quiet]
{compare}
foreground = "#ff0000"
"##
        )
    };
    // Both ways of writing the rule are accepted against a field that is a flag.
    for compare in [
        "field = \"muted\"\nequals = \"yes\"",
        "fields = { muted = \"yes\" }",
        "field = \"muted\"\nequals = \"true\"",
    ] {
        Config::parse(&config(compare))
            .unwrap_or_else(|e| panic!("{compare:?} should be a rule about a flag: {e:#}"));
    }
    // And a number is still not a word.
    assert!(Config::parse(&config("field = \"volume\"\nequals = \"yes\"")).is_err());

    // What the matching itself does, which is what a config written against the old
    // text depends on.
    let yes = Value::Flag(true);
    let no = Value::Flag(false);
    assert!(yes.reads_as("yes") && yes.reads_as("YES") && yes.reads_as("true"));
    assert!(no.reads_as("no") && no.reads_as("false"));
    assert!(!yes.reads_as("no") && !no.reads_as("yes"));
    // Text goes on reading as itself.
    assert!(Value::Text("headphones".into()).reads_as("HeadPhones"));
}

/// A length is refused at both ends rather than rounded into something that looks
/// like an answer. Too small used to arrive as zero, which leaves a collector due the
/// moment it has been read - a bar reading a source as fast as the machine can, which
/// is what an interval exists to prevent. Too large used to panic in the conversion,
/// so a config nobody could run took `--check-config` down rather than being reported.
#[test]
fn a_length_of_time_has_two_ends() {
    assert_eq!(parse_duration("1ms").unwrap(), Duration::from_millis(1));

    for shorter in ["0.0000000001s", "0.0001ms", "0.00000001m"] {
        let e = parse_duration(shorter).expect_err("shorter than dbar can schedule");
        assert!(format!("{e:#}").contains("shorter"), "{e:#}");
    }
    // Scientific notation is refused a step earlier - "e300s" is not a unit - so the
    // cases here are the ones that reach the conversion as a number.
    //
    // The last two fit in a `Duration` and are still not schedules: a deadline is an
    // `Instant` plus the wait, and a wait that keeps failing is doubled, and both of
    // those panic on overflow rather than saturating. A bar that started would stop
    // the first time that collector came due.
    for longer in [
        "999999999999999999999999999s",
        "99999999999999999999h",
        "9223372036854775808s",
        "1000000000000000000s",
    ] {
        let e = parse_duration(longer).expect_err("longer than dbar can schedule");
        assert!(format!("{e:#}").contains("longer"), "{e:#}");
    }

    // A year is allowed, and survives everything scheduling does to it.
    let year = parse_duration("8760h").expect("a year is a length of time");
    let latest = crate::collect::backoff(year, u32::MAX);
    assert!(
        std::time::Instant::now().checked_add(latest).is_some(),
        "the longest allowed interval does not survive being backed off"
    );
}

#[test]
fn a_collector_is_read_once_however_many_modules_show_it() {
    let config = r##"
[left]
groups = ["g"]

[group.g]
modules = ["a", "b"]

[module.a]
source = "cpu"
interval = "5s"

[module.b]
source = "cpu"
interval = "1s"
"##;
    let collectors = Config::parse(config).expect("parses").collectors();
    assert_eq!(collectors.len(), 1);
    // The shortest interval anyone asked for wins, so nobody waits longer than they said.
    assert_eq!(collectors[&Which::Cpu], Duration::from_secs(1));
}

#[test]
fn a_native_config_needs_no_provider() {
    let native = r##"
[left]
groups = ["g"]

[group.g]
modules = ["clock"]

[module.clock]
source = "time"
"##;
    assert!(!Config::parse(native).expect("parses").needs_provider());
    // The built-in default reads everything itself, so it starts nothing.
    assert!(
        !Config::parse(DEFAULT_CONFIG)
            .expect("parses")
            .needs_provider()
    );

    let external = r##"
[left]
groups = ["g"]

[group.g]
modules = ["net"]
"##;
    assert!(Config::parse(external).expect("parses").needs_provider());
}

#[test]
fn an_interval_on_a_source_dbar_does_not_read_is_rejected() {
    let config = r##"
[left]
groups = ["g"]

[group.g]
modules = ["cpu"]

[module.cpu]
interval = "1s"
"##;
    let e = Config::parse(config).expect_err("an interval on a provider module is a mistake");
    assert!(format!("{e:#}").contains("interval"), "{e:#}");
}

#[test]
fn an_unknown_source_says_what_the_sources_are() {
    let config = r##"
[left]
groups = ["g"]

[group.g]
modules = ["x"]

[module.x]
source = "nonesuch"
"##;
    let e = Config::parse(config).expect_err("an unknown source is a mistake");
    let message = format!("{e:#}");
    assert!(message.contains("nonesuch"), "{message}");
    assert!(message.contains("cpu"), "{message}");
}

#[test]
fn matching_on_text_is_only_for_provider_modules() {
    let native = r##"
[left]
groups = ["g"]

[group.g]
modules = ["cpu"]

[module.cpu]
source = "cpu"

[module.cpu.states.busy]
contains = "busy"
"##;
    let e = Config::parse(native).expect_err("a native source publishes values, not wording");
    assert!(format!("{e:#}").contains("text"), "{e:#}");

    // The same rule is exactly right for a module fed rendered text.
    let provider = native.replace("source = \"cpu\"\n", "");
    assert!(Config::parse(&provider).is_ok());
}

#[test]
fn a_threshold_field_has_to_be_a_number_the_source_publishes() {
    let template = r##"
[left]
groups = ["g"]

[group.g]
modules = ["mem"]

[module.mem]
source = "memory"

[module.mem.states.rule]
field = "FIELD"
above = 10
"##;
    assert!(Config::parse(&template.replace("FIELD", "swap_percent")).is_ok());

    let unknown = Config::parse(&template.replace("FIELD", "nonesuch"))
        .expect_err("a field the source does not publish is a mistake");
    assert!(format!("{unknown:#}").contains("nonesuch"), "{unknown:#}");

    let wrong_kind = r##"
[left]
groups = ["g"]

[group.g]
modules = ["clock"]

[module.clock]
source = "time"

[module.clock.states.rule]
field = "now"
above = 10
"##;
    let e = Config::parse(wrong_kind).expect_err("a bound on a time could never fire");
    assert!(format!("{e:#}").contains("number"), "{e:#}");
}

#[test]
fn a_rule_comparing_a_word_needs_a_field_that_holds_one() {
    let template = r##"
[left]
groups = ["g"]

[group.g]
modules = ["bat"]

[module.bat]
source = "battery"

[module.bat.states.rule]
field = "FIELD"
COMPARE
"##;
    let ok = template
        .replace("FIELD", "status")
        .replace("COMPARE", "equals = \"charging\"");
    assert!(Config::parse(&ok).is_ok());

    // A word against a number, and a number against a word, are both mistakes.
    let wrong_kind = template
        .replace("FIELD", "percent")
        .replace("COMPARE", "equals = \"charging\"");
    let e = Config::parse(&wrong_kind).expect_err("percent holds no word");
    assert!(format!("{e:#}").contains("word"), "{e:#}");

    let wrong_bound = template
        .replace("FIELD", "status")
        .replace("COMPARE", "above = 10");
    let e = Config::parse(&wrong_bound).expect_err("status holds no number");
    assert!(format!("{e:#}").contains("number"), "{e:#}");

    // Naming a field and then saying nothing about it can never fire.
    let silent = template.replace("FIELD", "status").replace("COMPARE", "");
    let e = Config::parse(&silent).expect_err("a rule with no comparison is a mistake");
    assert!(format!("{e:#}").contains("equals"), "{e:#}");
}

#[test]
fn state_names_are_the_ones_a_source_can_report() {
    assert_eq!(parse_state("critical").unwrap(), State::Critical);
    assert_eq!(parse_state("error").unwrap(), State::Error);
    let e = parse_state("urgent").expect_err("urgent is a flag, not a rating");
    assert!(format!("{e:#}").contains("warning"), "{e:#}");
}

#[test]
fn a_second_wording_is_checked_like_the_first() {
    let config = r##"
[left]
groups = ["g"]

[group.g]
modules = ["cpu"]

[module.cpu]
source = "cpu"
format_alt = "$nonesuch"
"##;
    let e = Config::parse(config).expect_err("format_alt is checked too");
    let message = format!("{e:#}");
    assert!(message.contains("format_alt"), "{message}");
    assert!(message.contains("nonesuch"), "{message}");
}

#[test]
fn a_module_may_have_one_further_wording_or_several() {
    let config = Config::parse(
        r#"
[right]
groups = ["g"]

[group.g]
modules = ["one", "several"]

[module.one]
source = "cpu"
format_alt = " $utilization "

[module.several]
source = "network"
format_alt = [" $down ", " $signal ", " $dbm "]
"#,
    )
    .expect("both spellings are allowed");
    let wordings = |name: &str| {
        config
            .modules()
            .find(|m| m.name == name)
            .expect("the module is there")
            .format_alt
            .len()
    };
    assert_eq!(wordings("one"), 1);
    assert_eq!(wordings("several"), 3);
}

#[test]
fn a_wording_that_names_a_field_the_source_lacks_says_which_one() {
    let broken = Config::parse(
        r#"
[right]
groups = ["g"]

[group.g]
modules = ["net"]

[module.net]
source = "network"
format_alt = [" $down ", " $nonsense "]
"#,
    )
    .expect_err("the second wording names nothing");
    let message = format!("{:#}", broken);
    assert!(message.contains("wording 2"), "{message}");
    assert!(message.contains("nonsense"), "{message}");
}

#[test]
fn folding_needs_something_left_to_click_on() {
    let broken = Config::parse(
        r#"
[right]
groups = ["g"]

[group.g]
modules = ["cpu"]

[module.cpu]
source = "cpu"
collapsible = true
"#,
    )
    .expect_err("a module with no icon has nothing to fold down to");
    let message = format!("{broken:#}");
    assert!(message.contains("icon"), "{message}");

    Config::parse(
        r#"
[right]
groups = ["g"]

[group.g]
modules = ["cpu"]

[module.cpu]
source = "cpu"
icon = "$cpu"
collapsible = true
"#,
    )
    .expect("with an icon it is fine");
}

#[test]
fn only_what_dbar_can_set_may_be_scrolled() {
    let broken = r#"
[right]
groups = ["g"]

[group.g]
modules = ["cpu"]

[module.cpu]
source = "cpu"
scroll = "5%"
"#;
    let message = Config::parse(broken)
        .expect_err("cpu cannot be scrolled")
        .to_string();
    assert!(message.contains("cpu"), "{message}");

    let fine = r#"
[right]
groups = ["g"]

[group.g]
modules = ["light"]

[module.light]
source = "backlight"
scroll = "5%"
"#;
    let config = Config::parse(fine).expect("a backlight can be scrolled");
    let module = config
        .modules()
        .find(|m| m.name == "light")
        .expect("the module is there");
    assert_eq!(module.control, Some((Control::Brightness, 5.0)));
}

/// A bar with nothing to say about screens goes on all of them, including one plugged
/// in later, which is what a session with one monitor has always had.
#[test]
fn a_bar_that_names_no_screens_goes_on_every_one() {
    let bar = Config::parse("[bar]\nheight = 20\n").expect("parses").bar;
    assert!(bar.shows_on(Some("DP-1")));
    assert!(bar.shows_on(None));
}

#[test]
fn a_bar_that_names_screens_goes_only_on_those() {
    let bar = Config::parse("[bar]\noutputs = [\"DP-1\", \"DP-2\"]\n")
        .expect("parses")
        .bar;
    assert!(bar.shows_on(Some("DP-1")));
    assert!(!bar.shows_on(Some("HDMI-A-1")));
    // A screen the compositor has not named yet cannot be one of two written down.
    assert!(!bar.shows_on(None));

    let all = Config::parse("[bar]\noutputs = [\"*\"]\n")
        .expect("parses")
        .bar;
    assert!(all.shows_on(Some("HDMI-A-1")));
    assert!(all.shows_on(None));
}

#[test]
fn a_bar_width_is_pixels_or_a_share_of_the_screen() {
    use crate::config::BarWidth;
    let width = |written: &str| {
        Config::parse(&format!("[bar]\nwidth = {written}\n"))
            .expect("parses")
            .bar
            .width
            .expect("a width was written")
    };
    assert_eq!(width("1200"), BarWidth::Pixels(1200));
    assert_eq!(width("\"60%\""), BarWidth::Share(60.0));
    assert!(Config::parse("[bar]\n").unwrap().bar.width.is_none());

    // Pixels are a limit, so a panel narrower than the monitor they were written for still
    // gets the whole bar between its margins.
    let eight = Sides::all(8);
    assert_eq!(BarWidth::Pixels(1200).on(1920, eight), 1200);
    assert_eq!(BarWidth::Pixels(1200).on(1024, eight), 1008);
    assert_eq!(BarWidth::Share(60.0).on(1920, eight), 1152);
    assert_eq!(BarWidth::Share(100.0).on(1920, eight), 1904);
    let one_side = Sides {
        left: 16,
        ..Sides::all(0)
    };
    assert_eq!(BarWidth::Pixels(1200).on(1024, one_side), 1008);
}

#[test]
fn a_margin_or_padding_is_one_number_or_a_table_of_sides() {
    let bar = |written: &str| {
        Config::parse(&format!("[bar]\n{written}\n"))
            .expect(written)
            .bar
    };
    assert_eq!(bar("").margin, Sides::all(0));
    assert_eq!(bar("").padding, Sides::all(0.0));
    assert_eq!(bar("margin = 6").margin, Sides::all(6));
    assert_eq!(
        bar("margin = { top = 4, left = 10, right = 12 }").margin,
        Sides {
            top: 4,
            right: 12,
            bottom: 0,
            left: 10
        }
    );
    assert_eq!(bar("padding = 3").padding, Sides::all(3.0));
    assert_eq!(
        bar("padding = { left = 8, right = 8.5 }").padding,
        Sides {
            top: 0.0,
            right: 8.5,
            bottom: 0.0,
            left: 8.0
        }
    );

    // The margin across the bar from its edge is the one facing the windows, whichever edge
    // the bar is on.
    let sides = "margin = { top = 1, bottom = 2 }";
    assert_eq!(bar(sides).edge_margins(), (1, 2));
    assert_eq!(
        bar(&format!("position = \"bottom\"\n{sides}")).edge_margins(),
        (2, 1)
    );
}

#[test]
fn space_around_a_bar_that_cannot_be_drawn_is_rejected() {
    for written in [
        "padding = -1",
        "padding = { left = -4 }",
        "height = 20\npadding = 10",
        "height = 20\npadding = { top = 15, bottom = 5 }",
        "margin = { top = 1, middle = 2 }",
        "margin = \"6\"",
    ] {
        Config::parse(&format!("[bar]\n{written}\n")).expect_err(written);
    }
}

#[test]
fn module_padding_names_its_sides_over_what_it_inherits() {
    let cfg = Config::parse(&one_module(
        "source = \"cpu\"\npadding = { right = 9 }\n[module.m.states.hot]\nabove = 90\npadding = { top = 2 }",
    ))
    .expect("padding by side");
    let module = cfg.modules().next().unwrap();
    let open = Sides {
        top: 8.0,
        right: 9.0,
        bottom: 8.0,
        left: 8.0,
    };
    assert_eq!(module.style.padding, open);
    // A state starts from the module's padding, not from the defaults.
    assert_eq!(module.states[0].style.padding, Sides { top: 2.0, ..open });
}

#[test]
fn module_padding_that_cannot_be_drawn_is_rejected_by_name() {
    // `one_module` gives a 30 high bar with no bar or group padding.
    for (extra, message) in [
        ("padding = -1", "zero or more"),
        ("padding = { left = -4 }", "zero or more"),
        ("padding = nan", "zero or more"),
        ("padding = { rigth = 8 }", "unknown field `rigth`"),
        ("padding = \"8\"", "a number for every side"),
        (
            "padding = { top = 38, bottom = 8 }",
            "[module.m]: padding of 38 above and 8 below",
        ),
        (
            "[module.m.states.hot]\nabove = 90\npadding = { top = 0, bottom = 30 }",
            "a state of [module.m]",
        ),
        (
            "collapsible = true\nicon = \"$cpu\"\ncollapsed = { padding = { top = 40 } }",
            "[module.m.collapsed]",
        ),
    ] {
        let body = format!("source = \"cpu\"\n{extra}");
        let error = format!("{:#}", Config::parse(&one_module(&body)).unwrap_err());
        assert!(error.contains(message), "{extra:?} gave {error}");
    }

    // Equal padding never moves the content, however much of it there is.
    Config::parse(&one_module("source = \"cpu\"\npadding = 40")).expect("centred padding");

    // The room is what the bar and the group leave, not the bar's whole height.
    let squeezed = "[bar]\nheight = 30\npadding = { top = 4, bottom = 4 }\n\
        [right]\ngroups = [\"g\"]\n\
        [group.g]\nmodules = [\"m\"]\npadding = 3\n\
        [module.m]\nsource = \"cpu\"\npadding = { top = 16, bottom = 0 }\n";
    let error = format!("{:#}", Config::parse(squeezed).unwrap_err());
    assert!(error.contains("a module 16 high"), "{error}");
    Config::parse(&squeezed.replace("top = 16", "top = 15")).expect("15 of 16 fits");
}

#[test]
fn a_border_that_cannot_be_drawn_is_rejected_by_name() {
    for (extra, message) in [
        (
            "border = -1",
            "[module.m]: border is a width of zero or more, not -1",
        ),
        ("border = nan", "zero or more"),
        ("border = 1\nborder_color = \"$nope\"", "[module.m]"),
        ("border = \"2px\"", "invalid type"),
    ] {
        let body = format!("source = \"cpu\"\n{extra}");
        let error = format!("{:#}", Config::parse(&one_module(&body)).unwrap_err());
        assert!(error.contains(message), "{extra:?} gave {error}");
    }
    Config::parse(&one_module("source = \"cpu\"\nborder = 0")).expect("no border at all");
}

#[test]
fn a_group_border_that_cannot_be_drawn_is_rejected_by_name() {
    let config = |group: &str| {
        format!(
            "[right]\ngroups = [\"g\"]\n[group.g]\nmodules = [\"m\"]\n{group}\n\
             [module.m]\nsource = \"cpu\"\n"
        )
    };
    for (group, message) in [
        (
            "border = -1",
            "[group.g]: border is a width of zero or more",
        ),
        ("border = nan", "zero or more"),
        ("border = 2", "[group.g]: border = 2 needs a border_color"),
        ("border = 1\nborder_color = \"$nope\"", "[group.g]"),
        (
            "border = 1\nborder_color = \"#ffffff\"\nends = { left = \"chevron\" }",
            "[group.g]: a border cannot follow a group with [group.g.ends]",
        ),
    ] {
        let error = format!("{:#}", Config::parse(&config(group)).unwrap_err());
        assert!(error.contains(message), "{group:?} gave {error}");
    }
    let cfg = Config::parse(&config("border = 2\nborder_color = \"#ff0000\"")).unwrap();
    let group = &cfg.positions[2].groups[0];
    assert_eq!(
        (group.border, group.border_color),
        (2.0, Color::rgba(0xff, 0, 0, 0xff))
    );
    // A colour with no width is a border waiting for a state that never comes, not an error.
    Config::parse(&config("border_color = \"#ff0000\"")).expect("no border at all");
}

#[test]
fn a_bar_width_that_cannot_be_drawn_is_rejected() {
    for written in ["0", "-40", "\"0%\"", "\"150%\"", "\"1200px\"", "\"60\""] {
        let e = Config::parse(&format!("[bar]\nwidth = {written}\n")).expect_err(written);
        let message = format!("{e:#}");
        assert!(message.contains("width"), "{written}: {message}");
    }
}

/// `scope` is about what is on a screen, so it means nothing on a module that is not
/// drawn from the compositor - and a key that quietly does nothing is how a config
/// comes to be wrong for months.
#[test]
fn scope_on_a_module_that_is_not_about_a_screen_is_rejected() {
    let config = r##"
[left]
groups = ["g"]

[group.g]
modules = ["cpu"]

[module.cpu]
source = "cpu"
scope = "session"
"##;
    let e = Config::parse(config).expect_err("scope means nothing to a cpu module");
    let message = format!("{e:#}");
    assert!(message.contains("scope"), "{message}");
    assert!(message.contains("window or workspaces"), "{message}");
}

#[test]
fn a_compositor_module_is_about_its_own_screen_unless_it_says_otherwise() {
    let config = r##"
[left]
groups = ["g"]

[group.g]
modules = ["ws", "win"]

[module.ws]
source = "workspaces"

[module.win]
source = "window"
scope = "session"
"##;
    let cfg = Config::parse(config).expect("parses");
    let source = |name: &str| {
        cfg.modules()
            .find(|m| m.name == name)
            .expect("the module is there")
            .source
            .clone()
    };
    assert_eq!(source("ws"), Source::Workspaces(WorkspaceView::default()));
    assert_eq!(source("win"), Source::Window(Scope::Session));
}

/// The compositor sources were named for Sway until they followed niri as well. A config
/// still using an old name is refused, and told the name to use instead.
#[test]
fn a_compositor_source_under_its_old_name_says_what_it_is_called_now() {
    for (old, new) in [
        ("sway:window", "window"),
        ("sway:workspaces", "workspaces"),
        ("sway:language", "language"),
        ("sway:mode", "mode"),
    ] {
        let config = format!(
            "[left]\ngroups = [\"g\"]\n\n[group.g]\nmodules = [\"m\"]\n\n[module.m]\nsource = \"{old}\"\n"
        );
        let e = Config::parse(&config).expect_err("an old source name is refused");
        let message = format!("{e:#}");
        assert!(
            message.contains(&format!("now called \"{new}\"")),
            "{message}"
        );
    }
}

#[test]
fn a_scroll_step_is_a_percentage_or_an_error_saying_so() {
    for written in ["0%", "101%", "some"] {
        assert!(parse_percent(written).is_err(), "{written} was accepted");
    }
    assert_eq!(parse_percent("5%").ok(), Some(5.0));
    assert_eq!(parse_percent(" 2.5 ").ok(), Some(2.5));
}

#[test]
fn a_signal_names_the_sources_it_reads_again() {
    let config = r##"
[left]
groups = ["g"]

[group.g]
modules = ["light", "light2", "cpu"]

[module.light]
source = "backlight"
signal = 8

[module.light2]
source = "backlight"
signal = 8

[module.cpu]
source = "cpu"
signal = 9
"##;
    let signals = Config::parse(config).expect("parses").signals();
    // Two modules on one source and one signal is still one source to read.
    assert_eq!(signals[&8], vec![Which::Backlight]);
    assert_eq!(signals[&9], vec![Which::Cpu]);
}

#[test]
fn a_signal_outside_the_realtime_range_is_rejected() {
    let template = r##"
[left]
groups = ["g"]

[group.g]
modules = ["light"]

[module.light]
source = "backlight"
signal = N
"##;
    assert!(Config::parse(&template.replace("N", "0")).is_ok());
    assert!(Config::parse(&template.replace("N", "-1")).is_err());
    let too_high = (signal_range() + 1).to_string();
    let e = Config::parse(&template.replace("N", &too_high))
        .expect_err("a signal this system does not have is a mistake");
    assert!(format!("{e:#}").contains("SIGRTMIN"), "{e:#}");
}

#[test]
fn a_signal_on_a_source_dbar_does_not_read_is_rejected() {
    let config = r##"
[left]
groups = ["g"]

[group.g]
modules = ["cpu"]

[module.cpu]
signal = 8
"##;
    let e = Config::parse(config).expect_err("a provider handles its own signals");
    assert!(format!("{e:#}").contains("signal"), "{e:#}");
}

#[test]
fn the_bar_sits_above_ordinary_windows_unless_told_otherwise() {
    assert_eq!(Config::parse("").unwrap().bar.layer, BarLayer::Top);
    let config = Config::parse("[bar]\nlayer = \"bottom\"\n").unwrap();
    assert_eq!(config.bar.layer, BarLayer::Bottom);
    let e = Config::parse("[bar]\nlayer = \"above\"\n").expect_err("not a layer");
    assert!(format!("{e:#}").contains("layer"), "{e:#}");
}

#[test]
fn an_island_is_all_there_unless_it_asks_not_to_be() {
    let group = |line: &str| {
        format!(
            "[right]\ngroups = [\"system\"]\n\
                 [group.system]\nmodules = [\"cpu\"]\n{line}\n\
                 [module.cpu]\nsource = \"cpu\"\n"
        )
    };
    let opacity = |toml: &str| {
        Config::parse(toml).map(|c| {
            c.positions
                .iter()
                .flat_map(|p| &p.groups)
                .next()
                .expect("the group was placed")
                .opacity
        })
    };

    assert_eq!(opacity(&group("")).expect("a group needs no opacity"), 1.0);
    assert_eq!(opacity(&group("opacity = 0.5")).expect("half is fine"), 0.5);

    // Named, and pointing at the group, so the mistake is findable at startup rather
    // than at three in the morning.
    for bad in ["opacity = 1.8", "opacity = -0.2"] {
        let e = opacity(&group(bad)).expect_err("outside 0.0 to 1.0");
        let message = format!("{e:#}");
        assert!(message.contains("opacity"), "{message}");
        assert!(message.contains("group.system"), "{message}");
    }
}

/// A state that is a combination of readings has to beat the rules that name either
/// half, or muted headphones would show whichever of the two got sorted first.
#[test]
fn a_rule_naming_two_readings_beats_one_naming_either() {
    let config = r##"
[right]
groups = ["g"]

[group.g]
modules = ["volume"]

[module.volume]
source = "audio"
icon = "$volume"

[module.volume.states.zz_both]
fields = { muted = "yes", port = "headphones" }
icon = "$headphones-muted"

[module.volume.states.muted]
field = "muted"
equals = "yes"
icon = "$volume-muted"

[module.volume.states.port]
field = "port"
equals = "headphones"
icon = "$headphones"
"##;
    let cfg = Config::parse(config).expect("parses");
    let module = cfg
        .positions
        .iter()
        .flat_map(|p| &p.groups)
        .next()
        .unwrap()
        .modules[0]
        .clone();

    let says = |muted: &str, port: &str| {
        let mut fields = crate::status::Fields::default();
        fields.set("muted", crate::status::Value::Text(muted.to_string()));
        fields.set("port", crate::status::Value::Text(port.to_string()));
        module
            .states
            .iter()
            .find(|rule| rule.matches(StateFlags::default(), false, &fields, ""))
            .and_then(|rule| rule.style.icon.clone())
    };

    assert_eq!(
        says("yes", "headphones"),
        Icon::parse("headphones-muted").map(IconSpec::Native)
    );
    assert_eq!(
        says("yes", "speaker"),
        Icon::parse("volume-muted").map(IconSpec::Native)
    );
    assert_eq!(
        says("no", "headphones"),
        Icon::parse("headphones").map(IconSpec::Native)
    );
    assert_eq!(
        says("no", "speaker"),
        None,
        "nothing unusual is being reported"
    );
}

/// A combined rule is checked against the source the same way a single one is.
#[test]
fn a_combined_rule_cannot_name_a_field_the_source_does_not_publish() {
    let config = r##"
[right]
groups = ["g"]

[group.g]
modules = ["volume"]

[module.volume]
source = "audio"

[module.volume.states.odd]
fields = { muted = "yes", jack = "in" }
"##;
    let e = Config::parse(config).expect_err("jack is not an audio field");
    let message = format!("{e:#}");
    assert!(message.contains("$jack"), "{message}");
}

#[test]
fn every_shipped_example_parses() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/examples");
    for entry in std::fs::read_dir(dir).expect("examples/ is readable") {
        let path = entry.expect("a readable directory entry").path();
        if path.extension().is_none_or(|e| e != "toml") {
            continue;
        }
        let text = std::fs::read_to_string(&path).expect("a readable example");
        if let Err(e) = Config::parse(&text) {
            panic!("{} does not parse: {e:#}", path.display());
        }
    }
}
#[test]
fn group_joins_are_opt_in_and_validate_their_groups() {
    let config = |separator: &str, group: &str| {
        format!(
            r#"
[right]
groups = ["g"]
{separator}
[group.g]
modules = ["cpu"]
{group}
[module.cpu]
source = "cpu"
"#
        )
    };
    for separator in ["", "[right.separator]\nshape = 'none'"] {
        let cfg = Config::parse(&config(separator, "opacity = 0.5\npadding = 3")).unwrap();
        assert!(cfg.positions[2].separator.is_none());
        assert_eq!(cfg.positions[2].groups[0].opacity, 0.5);
    }
    let joined = "[right.separator]\nshape = 'slant'\nwidth = 6";
    let cfg = Config::parse(&config(joined, "")).unwrap();
    assert_eq!(cfg.positions[2].separator.unwrap().width, 6.0);
    assert!(cfg.positions[..2].iter().all(|p| p.separator.is_none()));
    for group in [
        "opacity = 0.5",
        "padding = 3",
        "border = 1\nborder_color = '#ffffff'",
    ] {
        let error = Config::parse(&config(joined, group))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("right.separator") && error.contains("group \"g\""),
            "{error}"
        );
    }
    for bad in [
        "width = 0",
        "width = -1",
        "width = inf",
        "overlap = inf",
        "color = '$missing'",
        "shape = 'unknown'",
    ] {
        let separator = format!(
            "[right.separator]\n{}\n{bad}",
            if bad.starts_with("shape") {
                ""
            } else {
                "shape = 'slant'"
            }
        );
        assert!(Config::parse(&config(&separator, "")).is_err(), "{bad}");
    }
}

/// A group answers for its whole island, so a button it reserves never reaches the
/// modules inside it. dbar refuses to let a module hand one button two jobs; a group
/// taking a button a module is already using is the same mistake one level up, and the
/// module's key would be there, spelled correctly, and dead.
#[test]
fn a_group_may_not_reserve_a_button_one_of_its_modules_uses() {
    let config = |group: &str, module: &str| {
        format!(
            "[left]\ngroups = ['g']\n[group.g]\nmodules = ['m']\ncollapsible = true\n\
                 collapse_button = '{group}'\ncollapsed = {{ icon = '$cpu' }}\n\
                 [module.m]\nsource = 'cpu'\n{module}\n"
        )
    };

    for (button, module, by) in [
        (
            "right",
            "collapsible = true
icon = '$cpu'",
            "collapsible",
        ),
        ("left", "format_alt = '$utilization'", "format_alt"),
        ("middle", "refresh_button = 'middle'", "refresh_button"),
        ("left", "on_click = { left = ['true'] }", "on_click.left"),
    ] {
        let e = Config::parse(&config(button, module))
            .expect_err("the group and the module both want that button");
        let message = format!("{e:#}");
        assert!(message.contains(by), "{message}");
        assert!(message.contains("\"m\""), "{message}");
        assert!(message.contains(button), "{message}");
    }

    // A module operating the volume claims the button that mutes it.
    let volume = "[left]\ngroups = ['g']\n[group.g]\nmodules = ['m']\ncollapsible = true\n\
             collapse_button = 'middle'\ncollapsed = { icon = '$cpu' }\n\
             [module.m]\nsource = 'audio'\nscroll = '5%'\n";
    let e = Config::parse(volume).expect_err("middle mutes");
    assert!(format!("{e:#}").contains("mute_button"), "{e:#}");

    // And a module that leaves the reserved button alone is fine, however much else
    // it does with the other two.
    Config::parse(&config(
        "right",
        "format_alt = '$utilization'\nrefresh_button = 'middle'",
    ))
    .expect("nothing here wants the right button");
}

#[test]
fn a_fold_is_instant_unless_the_config_gives_it_a_time() {
    let prefix = "[left]\ngroups = ['system']\n[group.system]\nmodules = []\n";
    let parse = |extra: &str| Config::parse(&format!("{prefix}{extra}"));
    let shut = "collapsible = true\ncollapse_button = 'right'\ncollapsed = { icon = '$cpu' }";
    let collapse = |cfg: &Config| cfg.positions[0].groups[0].collapse.clone().unwrap();

    // The default is the behaviour that costs nothing: a fold is one redraw.
    assert!(collapse(&parse(shut).unwrap()).animation.is_none());
    assert_eq!(
        collapse(&parse(&format!("{shut}\ncollapse_animation = '150ms'")).unwrap()).animation,
        Some(Duration::from_millis(150))
    );
    for (extra, message) in [
        (format!("{shut}\ncollapse_animation = '150'"), "unit"),
        (
            "collapse_animation = '150ms'".to_string(),
            "without collapsible",
        ),
        // A fold redraws at screen rate for the whole of its span, so a long one is
        // not a slower animation - it is the permanent tick the bar exists without.
        (format!("{shut}\ncollapse_animation = '15s'"), "longer than"),
        (format!("{shut}\ncollapse_animation = '1h'"), "longer than"),
    ] {
        let error = format!("{:#}", parse(&extra).unwrap_err());
        assert!(
            error.contains(message),
            "{error:?} should mention {message}"
        );
    }
}

/// A wording swaps in one redraw unless the config gives it a span to travel over,
/// and a span belongs to a module that has somewhere to travel to.
#[test]
fn a_wording_swap_is_instant_unless_the_config_gives_it_a_time() {
    let prefix = "[left]\ngroups = ['g']\n[group.g]\nmodules = ['m']\n[module.m]\n\
                      source = 'cpu'\n";
    let parse = |extra: &str| Config::parse(&format!("{prefix}{extra}"));
    let module = |cfg: &Config| cfg.positions[0].groups[0].modules[0].clone();
    let alt = "format_alt = '$utilization'";

    assert!(module(&parse(alt).unwrap()).alt_animation.is_none());
    assert_eq!(
        module(&parse(&format!("{alt}\nalt_animation = '120ms'")).unwrap()).alt_animation,
        Some(Duration::from_millis(120))
    );
    for (extra, message) in [
        (format!("{alt}\nalt_animation = '120'"), "unit"),
        // Nowhere to travel to, so the key is one that would be spelled correctly and
        // do nothing at all.
        ("alt_animation = '120ms'".to_string(), "without format_alt"),
        // The same ceiling a fold answers to: past it this is not a slower travel, it
        // is the permanent tick the bar exists without.
        (format!("{alt}\nalt_animation = '15s'"), "longer than"),
    ] {
        let error = format!("{:#}", parse(&extra).unwrap_err());
        assert!(
            error.contains(message),
            "{error:?} should mention {message}"
        );
    }
}

#[test]
fn group_collapse_defaults_requirements_and_style_cascade() {
    let prefix = "[left]\ngroups = ['system']\n[group.system]\nmodules = []\n";
    let parse = |extra: &str| Config::parse(&format!("{prefix}{extra}"));
    let cfg = parse("").unwrap();
    assert_eq!(cfg.positions[0].groups[0].name, "system");
    assert!(cfg.positions[0].groups[0].collapse.is_none());
    for (extra, message) in [
        ("collapsible = true", "collapse_button"),
        ("collapsible = true\ncollapse_button = 'right'", "icon"),
        ("collapsible = true\ncollapse_button = 'wheel'", "wheel"),
        (
            "collapsible = true\ncollapse_button = 'right'\ncollapsed = { icon = '$bogus' }",
            "unknown native icon",
        ),
        (
            "collapsible = true\ncollapse_button = 'right'\ncollapsed = { icon = 'none' }",
            "icon",
        ),
        (
            "collapsible = true\ncollapse_button = 'right'\ncollapsed = { icon = '$cpu', icon_size = 0 }",
            "icon_size",
        ),
        (
            "collapsible = true\ncollapse_button = 'right'\ncollapsed = { icon = '$cpu', icon_size = -1 }",
            "icon_size",
        ),
        (
            "collapsible = true\ncollapse_button = 'right'\ncollapsed = { icon = '$cpu', icon_size = inf }",
            "icon_size",
        ),
        (
            "collapsible = true\ncollapse_button = 'right'\ncollapsed = { style = 'missing' }",
            "unknown style",
        ),
        ("collapsed = { typo = 1 }", "unknown field"),
    ] {
        let error = format!("{:#}", parse(extra).unwrap_err());
        assert!(error.contains(message), "{error}");
    }
    for button in ["left", "middle", "right"] {
        let cfg = parse(&format!(
            "collapsible = true\ncollapse_button = '{button}'\ncollapsed = {{ icon = '$cpu' }}"
        ))
        .unwrap();
        let collapse = cfg.positions[0].groups[0].collapse.as_ref().unwrap();
        assert_eq!(collapse.button.name(), button);
        assert_eq!(collapse.style.padding, Style::default().padding);
        assert_eq!(collapse.style.icon_size, cfg.bar.icon_size);
    }
    let cfg = parse("collapsible = true\ncollapse_button = 'middle'\ncollapsed = { style = 'tile', icon = '$cpu', padding = 7 }\n[style.tile]\nbackground = '#123456'\nicon = '$memory'\nicon_size = 12\npadding = 3").unwrap();
    let style = cfg.positions[0].groups[0]
        .collapse
        .as_ref()
        .unwrap()
        .style
        .clone();
    assert_eq!(style.icon, Icon::parse("cpu").map(IconSpec::Native));
    assert_eq!(style.icon_size, 12.0);
    assert_eq!(style.padding, Sides::all(7.0));
    assert_eq!(style.background, Color::parse("#123456").unwrap());
    assert!(
        parse("collapsible = false\ncollapse_button = 'right'\ncollapsed = { icon = '$cpu' }")
            .unwrap()
            .positions[0]
            .groups[0]
            .collapse
            .is_none()
    );
    // Group reservation must not relax conflicting bindings inside the child.
    let error = Config::parse("[left]\ngroups = ['g']\n[group.g]\nmodules = ['m']\ncollapsible = true\ncollapse_button = 'left'\ncollapsed = { icon = '$cpu' }\n[module.m]\nformat_alt = 'alt'\non_click = { left = ['true'] }").unwrap_err();
    assert!(format!("{error:#}").contains("on_click.left"));
}

/// The module half of a fold answers to the same rules the group half does: the keys mean
/// nothing without `collapsible`, the icon has to be there to click on, and an animation
/// long enough to be felt as a hang is refused when the config is read.
#[test]
fn module_collapse_requires_an_icon_and_rejects_keys_that_mean_nothing() {
    for (extra, message) in [
        (
            "source = \"cpu\"\ncollapsible = true",
            "collapsible but has no icon",
        ),
        (
            "source = \"cpu\"\ncollapse_animation = \"150ms\"",
            "collapse_animation without collapsible",
        ),
        (
            "source = \"cpu\"\ncollapsed = { icon = \"$cpu\" }",
            "without collapsible",
        ),
        (
            "source = \"cpu\"\ncollapsible = true\nicon = \"$cpu\"\ncollapse_animation = \"30s\"",
            "longer than",
        ),
        (
            "source = \"cpu\"\ncollapsible = true\ncollapsed = { icon = \"$bogus\" }",
            "unknown native icon",
        ),
        (
            "source = \"cpu\"\ncollapsible = true\ncollapsed = { style = \"missing\" }",
            "unknown style",
        ),
        (
            "source = \"cpu\"\ncollapsible = true\nicon = \"$cpu\"\nicon_size = 0",
            "positive finite icon_size",
        ),
        (
            "source = \"cpu\"\ncollapsible = true\ncollapsed = { icon = \"\" }",
            "nothing to click",
        ),
    ] {
        let error = format!("{:#}", Config::parse(&one_module(extra)).unwrap_err());
        assert!(error.contains(message), "{extra:?} gave {error}");
    }

    // A collapsed table starts from the module's own style, so it says only what differs.
    let cfg = Config::parse(&one_module(
        "source = \"cpu\"\ncollapsible = true\nicon = \"$cpu\"\npadding = 7\ncollapse_animation = \"150ms\"\ncollapsed = { icon = \"$memory\" }",
    ))
    .expect("a module that folds into its own style");
    let collapse = cfg.modules().next().unwrap().collapse.as_ref().unwrap();
    assert_eq!(
        collapse.animation,
        Some(std::time::Duration::from_millis(150))
    );
    let worn = collapse.style.as_ref().expect("a collapsed style");
    assert_eq!(worn.icon, Icon::parse("memory").map(IconSpec::Native));
    assert_eq!(worn.padding, Sides::all(7.0));

    // Without the table there is nothing to wear but what it already had.
    let plain = Config::parse(&one_module(
        "source = \"cpu\"\ncollapsible = true\nicon = \"$cpu\"",
    ))
    .expect("a module that folds");
    assert!(
        plain
            .modules()
            .next()
            .unwrap()
            .collapse
            .as_ref()
            .unwrap()
            .style
            .is_none()
    );
}

/// A glyph in the icon slot is enough to fold to, which a native icon's size rules are
/// not asked about: there is no `icon_size` for text, and requiring one would refuse a
/// module whose icon comes from the font.
#[test]
fn a_module_can_fold_to_a_written_icon_without_an_icon_size() {
    let cfg = Config::parse(&one_module(
        "source = \"cpu\"\ncollapsible = true\nicon = \"\u{f0e7}\"\nicon_size = 0",
    ))
    .expect("a glyph needs no icon_size");
    let collapse = cfg.modules().next().unwrap().collapse.as_ref().unwrap();
    assert_eq!(collapse.button, Button::Right);
}

/// Both spellings of the media icon reach the same drawing, and it is geometry rather
/// than a glyph - the `$` is what says so.
#[test]
fn the_media_icon_answers_to_both_its_names() {
    for name in ["media", "music"] {
        let cfg = Config::parse(&one_module(&format!(
            "source = \"media\"\nicon = \"${name}\""
        )))
        .expect("a module with the media icon");
        assert_eq!(
            cfg.modules().next().unwrap().style.icon,
            Some(IconSpec::Native(Icon::Media)),
            "${name}"
        );
    }
    // Without the sigil it is the word, not the drawing.
    let text = Config::parse(&one_module("source = \"media\"\nicon = \"media\"")).unwrap();
    assert!(matches!(
        text.modules().next().unwrap().style.icon,
        Some(IconSpec::Text(_))
    ));
}

/// `none` means no icon in every slot that takes one.
///
/// It used to mean absence in a style and the literal word in a workspace mapping, which
/// is the one difference the shared notion exists to remove.
#[test]
fn none_means_no_icon_wherever_an_icon_is_written() {
    let styled = Config::parse(&one_module("source = \"cpu\"\nicon = \"none\"")).unwrap();
    assert_eq!(styled.modules().next().unwrap().style.icon, None);

    let workspaces = Config::parse(
        "[left]\ngroups = ['g']\n[group.g]\nmodules = ['w']\n\
         [module.w]\nsource = 'workspaces'\n\
         icons = { '1' = 'none', '2' = '$arch', '3' = 'x' }",
    )
    .unwrap();
    let crate::config::Source::Workspaces(view) = &workspaces.modules().next().unwrap().source
    else {
        panic!("a workspaces module");
    };
    assert_eq!(view.icon("1"), Some(&None), "none is not a glyph");
    assert_eq!(
        view.icon("2"),
        Some(&Icon::parse("arch").map(IconSpec::Native))
    );
    assert!(matches!(view.icon("3"), Some(Some(IconSpec::Text(_)))));
}

/// A fold must have an icon to leave behind in every appearance it can wear.
///
/// It falls through to whatever the module is wearing, so the module's own icon and every
/// state's have to be there - the module's because it is what shows when no rule fires.
/// Naming one in the `collapsed` table answers for all of them at once.
#[test]
fn a_fold_needs_an_icon_in_every_appearance_it_can_wear() {
    let module =
        |body: &str| format!("source = \"cpu\"\ncollapsible = true\nicon_size = 10\n{body}");
    for (case, body, message) in [
        ("nothing anywhere", "", "collapsible but has no icon"),
        (
            "a state that drops it",
            "icon = \"$cpu\"\n[module.m.states.hot]\nabove = 90\nicon = \"none\"",
            "states.hot",
        ),
        (
            "folding to none on purpose",
            "icon = \"$cpu\"\ncollapsed = { icon = \"none\" }",
            "nothing to see or click",
        ),
    ] {
        let error = format!(
            "{:#}",
            Config::parse(&one_module(&module(body))).expect_err(case)
        );
        assert!(error.contains(message), "{case}: {error}");
    }

    // A collapsed icon answers for every state, so a state without one is fine then.
    Config::parse(&one_module(&module(
        "icon = \"$cpu\"\ncollapsed = { icon = \"$media\" }\n[module.m.states.hot]\nabove = 90\nicon = \"none\"",
    )))
    .expect("a named collapsed icon covers every state");

    // And the ordinary case: the module's icon, inherited by a state that only recolours.
    let cfg = Config::parse(&one_module(&module(
        "icon = \"$cpu\"\n[module.m.states.hot]\nabove = 90\nforeground = \"#ff0000\"",
    )))
    .expect("a state that keeps the icon");
    let collapse = cfg.modules().next().unwrap().collapse.as_ref().unwrap();
    assert!(
        collapse.icon.is_none(),
        "nothing was named, so the fold follows what is worn"
    );

    // A collapsed table can change the geometry without naming an icon. The fold still
    // follows the module or state's icon, but it draws that icon with this one shared
    // collapsed style; accepting zero-sized native geometry here would leave no way back.
    for (case, body) in [
        (
            "the base icon in collapsed geometry",
            "icon = \"$cpu\"\npadding = 0\ncollapsed = { icon_size = 0 }",
        ),
        (
            "a state icon in collapsed geometry",
            "icon = \"x\"\ncollapsed = { icon_size = 0 }\n\
             [module.m.states.hot]\nabove = 90\nicon = \"$media\"\nicon_size = 12",
        ),
    ] {
        let error = format!(
            "{:#}",
            Config::parse(&one_module(&module(body))).expect_err(case)
        );
        assert!(
            error.contains("positive finite icon_size"),
            "{case}: {error}"
        );
    }
}

/// No shipped example writes a native icon as bare text.
///
/// Checked by what the config parses to rather than by how it is spelled, so it sees every
/// slot an icon can occupy - a style's, a state's, a collapsed table's and the entries of a
/// workspace `icons = { ... }` map, which no amount of scanning the line would reach.
///
/// A bare `arch` is valid text and dbar will happily shape the word. It is also what every
/// one of these files used to mean by the icon, so it is exactly the shape a stale example
/// takes, and worth failing the build over.
#[test]
fn no_shipped_example_writes_a_native_icon_as_text() {
    let suspect = |icon: &Option<IconSpec>| -> Option<String> {
        let IconSpec::Text(written) = icon.as_ref()? else {
            return None;
        };
        crate::icon::WRITTEN_ICONS
            .iter()
            .any(|(name, _)| *name == written.as_ref())
            .then(|| written.to_string())
    };

    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/examples");
    for entry in std::fs::read_dir(dir).expect("examples/ is readable") {
        let path = entry.expect("a readable directory entry").path();
        if path.extension().is_none_or(|extension| extension != "toml") {
            continue;
        }
        let name = path.display().to_string();
        let text = std::fs::read_to_string(&path).expect("a readable example");
        let cfg = Config::parse(&text).unwrap_or_else(|e| panic!("{name}: {e:#}"));

        let found = |where_: &str, written: Option<String>| {
            if let Some(written) = written {
                panic!("{name}: {where_} writes native icon {written:?} without `$`");
            }
        };
        for position in &cfg.positions {
            for group in &position.groups {
                if let Some(collapse) = &group.collapse {
                    found(
                        &format!("[group.{}.collapsed]", group.name),
                        suspect(&collapse.style.icon),
                    );
                }
                for module in &group.modules {
                    let at = format!("[module.{}]", module.name);
                    found(&at, suspect(&module.style.icon));
                    for rule in &module.states {
                        found(&format!("{at} state"), suspect(&rule.style.icon));
                    }
                    if let Some(collapse) = &module.collapse {
                        found(&format!("{at}.collapsed"), suspect(&collapse.icon));
                        if let Some(style) = &collapse.style {
                            found(&format!("{at}.collapsed"), suspect(&style.icon));
                        }
                    }
                    if let Source::Workspaces(view) = &module.source {
                        for (workspace, icon) in &view.icons {
                            found(&format!("{at} workspace {workspace:?}"), suspect(icon));
                        }
                    }
                }
            }
        }
    }
}

/// A state table rejects a key it does not know, the way every other table does.
///
/// `[module.*.states.*]` was the one raw table without `deny_unknown_fields`, so a
/// misspelled threshold parsed, never fired, and left a rule that looked configured.
#[test]
fn a_state_refuses_a_key_it_does_not_know() {
    let error = format!(
        "{:#}",
        Config::parse(&one_module(
            "source = \"cpu\"\n[module.m.states.hot]\nabvoe = 90",
        ))
        .expect_err("a misspelled threshold")
    );
    assert!(error.contains("unknown field"), "{error}");
    assert!(error.contains("abvoe"), "{error}");

    // The spelling it was reaching for still works.
    Config::parse(&one_module(
        "source = \"cpu\"\n[module.m.states.hot]\nabove = 90",
    ))
    .expect("the key it meant");
}

/// A fold's diagnostics name the state they are about.
///
/// Names and rules were kept in vectors of their own and the rules were then sorted by
/// specificity, so a message naming a state read whichever name happened to sit at the
/// same index - which for two rules in the wrong order is the other one.
#[test]
fn a_state_error_names_the_state_it_is_about() {
    // `tight` carries the narrower bound, so sorting moves it in front of `broad`, and
    // the one without an icon is the one that has to be named.
    let error = format!(
        "{:#}",
        Config::parse(&one_module(
            "source = \"cpu\"\nicon = \"$cpu\"\ncollapsible = true\n\
             [module.m.states.tight]\nabove = 90\n\
             [module.m.states.broad]\nabove = 10\nicon = \"none\"",
        ))
        .expect_err("a state with no icon to fold to")
    );
    assert!(
        error.contains("states.broad"),
        "the wrong state was named: {error}"
    );
}

#[test]
fn a_hiding_bar_holds_no_space_and_waits_half_a_second_by_default() {
    let bar = Config::parse("").unwrap().bar;
    assert_eq!(bar.autohide, None);
    assert!(bar.exclusive);

    let bar = Config::parse("[bar]\nautohide = true\n").unwrap().bar;
    assert_eq!(bar.autohide, Some(std::time::Duration::from_millis(500)));
    assert!(!bar.exclusive);
    assert_eq!(bar.autohide_signal, None);

    let bar = Config::parse(
        "[bar]\nautohide = true\nautohide_delay = \"2s\"\nautohide_signal = 3\nexclusive = false\n",
    )
    .unwrap()
    .bar;
    assert_eq!(bar.autohide, Some(std::time::Duration::from_secs(2)));
    assert_eq!(bar.autohide_signal, Some(3));
}

#[test]
fn autohide_refuses_what_would_leave_the_bar_in_the_way_or_out_of_reach() {
    for (config, expected) in [
        ("[bar]\nautohide = true\nexclusive = true\n", "exclusive"),
        ("[bar]\nautohide = true\nlayer = \"bottom\"\n", "layer"),
        ("[bar]\nautohide = true\nlayer = \"background\"\n", "layer"),
        ("[bar]\nautohide_delay = \"1s\"\n", "autohide is not on"),
        ("[bar]\nautohide_signal = 3\n", "autohide is not on"),
        ("[bar]\nautohide = true\nautohide_signal = -1\n", "SIGRTMIN"),
        (
            "[bar]\nautohide = true\nautohide_delay = \"soon\"\n",
            "autohide_delay",
        ),
    ] {
        let e = Config::parse(config).expect_err(config);
        assert!(format!("{e:#}").contains(expected), "{config}: {e:#}");
    }
}

#[test]
fn a_bar_reads_its_config_again_only_when_a_signal_is_named_for_it() {
    // No key, no offset for main to watch, and so no listener thread at all.
    assert_eq!(Config::parse("").unwrap().bar.reload_signal, None);
    assert_eq!(
        Config::parse("[bar]\nreload_signal = 6\n")
            .unwrap()
            .bar
            .reload_signal,
        Some(6)
    );
}

#[test]
fn the_reload_signal_refuses_what_this_machine_does_not_have_or_already_means() {
    let e = Config::parse("[bar]\nreload_signal = -1\n").expect_err("no such signal");
    assert!(format!("{e:#}").contains("SIGRTMIN"), "{e:#}");

    let config = one_module("source = \"backlight\"\nsignal = 3\n")
        .replace("height = 30", "height = 30\nreload_signal = 3");
    let e = Config::parse(&config).expect_err("one signal meaning two things");
    assert!(format!("{e:#}").contains("reload_signal 3"), "{e:#}");

    let config = one_module("source = \"backlight\"\nsignal = 3\n").replace(
        "height = 30",
        "height = 30\nautohide = true\nautohide_signal = 4\nreload_signal = 4",
    );
    let e = Config::parse(&config).expect_err("the bar's two signals are the same");
    assert!(format!("{e:#}").contains("reload_signal 4"), "{e:#}");

    let config = one_module("source = \"backlight\"\nsignal = 3\n").replace(
        "height = 30",
        "height = 30\nautohide = true\nautohide_signal = 4\nreload_signal = 5",
    );
    assert!(Config::parse(&config).is_ok());
}

#[test]
fn a_reload_takes_wording_and_colour_and_refuses_what_a_worker_was_started_for() {
    let base = one_module("source = \"cpu\"\n");
    let old = Config::parse(&base).unwrap();

    // Presentation is the whole point of a reload: same source, different bar.
    let restyled = one_module("source = \"cpu\"\nformat = \"cpu $utilization.n(d: 1)\"\n")
        .replace("height = 30", "height = 44");
    let new = Config::parse(&restyled).unwrap();
    assert_eq!(old.needs_restart_for(&new), None);

    // A module put next to the one that is already there, for the sources that are not
    // read on a schedule and so would not show up as a collector changing.
    let beside = |body: &str| {
        base.replace("modules = [\"m\"]", "modules = [\"m\", \"x\"]")
            .replace("[module.m]", &format!("[module.x]\n{body}\n\n[module.m]"))
    };

    // Each of these was decided once, by something outside the config layer.
    for (config, expected) in [
        (base.replace("\"cpu\"", "\"memory\""), "source or interval"),
        (
            base.replace("source = \"cpu\"", "source = \"cpu\"\ninterval = \"9s\""),
            "source or interval",
        ),
        (
            base.replace("source = \"cpu\"", "source = \"cpu\"\nsignal = 2"),
            "signal",
        ),
        (
            base.replace("height = 30", "height = 30\nreload_signal = 7"),
            "reload_signal",
        ),
        (
            base.replace(
                "source = \"cpu\"",
                "source = \"cpu\"\non_click = { left = [\"true\"] }",
            ),
            "click runs a program",
        ),
        (beside("source = \"tray\""), "tray"),
        (beside("source = \"workspaces\""), "compositor"),
    ] {
        let new = Config::parse(&config).expect(&config);
        let what = old.needs_restart_for(&new).expect(&config);
        assert!(what.contains(expected), "{config}: said {what}");
    }
}

/// The benchmark runs its own copy of the example bar, and the table in the README only
/// means what it says while the two are the same bar. Everything below `[bar]` has to
/// match, once the one path the bench spells out is relative again.
#[test]
fn the_benchmark_runs_the_example_bar_it_says_it_runs() {
    let example = include_str!("../../examples/gruvbox-islands.toml");
    let bench = include_str!("../../bench/dbar/config.toml.in").replace("@DBAR_ROOT@/", "");
    let below = |text: &str| {
        let at = text.find("\n[bar]").expect("a [bar] table");
        text[at..].to_string()
    };
    assert_eq!(
        below(&bench),
        below(example),
        "bench/dbar/config.toml.in and examples/gruvbox-islands.toml have drifted apart"
    );
    Config::parse(&bench).expect("the bench config is a config");
}

/// A command's worker is handed the schema once, when it starts, and parses every line
/// the program prints with that. What the config declares is therefore not wording: a
/// reload that changed it would leave the worker dropping the fields the new formats ask
/// for and reading the ones they do not.
#[test]
fn a_command_that_promises_something_else_needs_a_restart() {
    let declaring = |fields: &str, format: &str| {
        one_module(&format!(
            "source = \"command\"\ncommand = [\"weather\"]\ninterval = \"10m\"\n\
             fields = {fields}\nformat = \"{format}\"\n"
        ))
    };
    let old = Config::parse(&declaring("{ temp = \"number\" }", "$temp")).expect("the first");

    // The same program, on the same schedule, promising something else: a field renamed,
    // a field that changed kind, and a field added.
    for (fields, format) in [
        ("{ warmth = \"number\" }", "$warmth"),
        ("{ temp = \"text\" }", "$temp"),
        ("{ temp = \"number\", wind = \"number\" }", "$temp"),
    ] {
        let new = Config::parse(&declaring(fields, format)).expect(fields);
        let what = old
            .needs_restart_for(&new)
            .unwrap_or_else(|| panic!("{fields} should need a restart"));
        assert!(what.contains("publishes"), "{fields}: said {what}");
    }

    // New wording over the same promise is exactly what a reload is for, and the order the
    // fields were written in is not part of the promise.
    for (fields, format) in [
        ("{ temp = \"number\" }", "it is $temp.n(d: 1) out"),
        ("{ wind = \"number\", temp = \"number\" }", "$temp"),
    ] {
        let new = Config::parse(&declaring(fields, format)).expect(fields);
        let old = match fields.contains("wind") {
            true => Config::parse(&declaring(
                "{ temp = \"number\", wind = \"number\" }",
                "$temp",
            ))
            .expect("both fields"),
            false => Config::parse(&declaring("{ temp = \"number\" }", "$temp")).expect("one"),
        };
        assert_eq!(old.needs_restart_for(&new), None, "{fields}");
    }
}

#[test]
fn icon_size_is_presentation_until_a_tray_has_been_drawn_at_it() {
    // A tray item's artwork is resolved once, at the size and in the theme the worker was
    // started with, so those two stop being ordinary style keys when a tray exists.
    let plain = one_module("source = \"cpu\"\n");
    let old = Config::parse(&plain).unwrap();
    let new = Config::parse(&plain.replace("height = 30", "height = 30\nicon_size = 22")).unwrap();
    assert_eq!(old.needs_restart_for(&new), None);

    let tray = one_module("source = \"tray\"\n");
    let old = Config::parse(&tray).unwrap();
    let new = Config::parse(&tray.replace("height = 30", "height = 30\nicon_size = 22")).unwrap();
    assert_eq!(old.needs_restart_for(&new).as_deref(), Some("the tray"));
}

#[test]
fn the_autohide_signal_cannot_also_refresh_a_module() {
    let config = one_module("source = \"backlight\"\nsignal = 3\n").replace(
        "height = 30",
        "height = 30\nautohide = true\nautohide_signal = 3",
    );
    let e = Config::parse(&config).expect_err("one signal meaning two things");
    assert!(format!("{e:#}").contains("autohide_signal 3"), "{e:#}");

    let config = one_module("source = \"backlight\"\nsignal = 4\n").replace(
        "height = 30",
        "height = 30\nautohide = true\nautohide_signal = 3",
    );
    assert!(Config::parse(&config).is_ok());
}

#[test]
fn a_rule_waiting_for_a_wording_has_to_name_one_the_module_has() {
    for (extra, message) in [
        ("[module.m.states.s]\nalt = true", "has no format_alt"),
        (
            "format_alt = 'b'\n[module.m.states.s]\nalt = false",
            "`alt = false`",
        ),
        (
            "format_alt = 'b'\n[module.m.states.s]\nalt = 0",
            "counts from 1 to 1",
        ),
        (
            "format_alt = ['b', 'c']\n[module.m.states.s]\nalt = 3",
            "counts from 1 to 2",
        ),
    ] {
        let body = format!("source = \"cpu\"\n{extra}");
        let error = format!("{:#}", Config::parse(&one_module(&body)).unwrap_err());
        assert!(
            error.contains("[module.m.states.s] alt"),
            "{extra:?} gave {error}"
        );
        assert!(error.contains(message), "{extra:?} gave {error}");
    }
    Config::parse(&one_module(
        "source = \"cpu\"\nformat_alt = ['b', 'c']\n[module.m.states.s]\nalt = 2",
    ))
    .expect("the second further wording");
}
