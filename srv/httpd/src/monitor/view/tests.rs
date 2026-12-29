use super::*;
use crate::monitor::board::Board;
use crate::monitor::widgets::{
    Attention, Dashboard, Feed, Instruments, Machine, Map, Sessions, Summary,
};
use chaos_ipc::ProcessId;
use chaos_kern::activity::{Activity, ActivityEvent, Station};

fn busy_board() -> (Board, ProcessId) {
    let mut board = Board::default();
    let id = ProcessId::new();
    for activity in [
        Activity::TurnStarted,
        Activity::ModelStarted {
            request: 1,
            model: "model-a".into(),
        },
        Activity::CallStarted {
            call_id: "call-1".into(),
            station: Station::Network,
            label: "<curl>".into(),
            check: None,
        },
    ] {
        board.apply(&ActivityEvent {
            process_id: id,
            at_ms: 1,
            activity,
        });
    }
    (board, id)
}

fn summary() -> Summary {
    Summary {
        connected: true,
        version: "47.0.0",
        uptime: "5s".into(),
        triggers: 1,
        max_triggers: 4,
        sessions: 1,
        working: 1,
        waiting: 0,
        elsewhere: vec!["console 4242 @ silica".into()],
        elsewhere_heading: "also watching",
    }
}

#[test]
fn every_template_parses() {
    for (name, _) in TEMPLATES {
        ENV.get_template(name)
            .unwrap_or_else(|error| panic!("{name}: {error:#}"));
    }
}

#[test]
fn the_dashboard_composes_every_widget_under_its_id() {
    let (board, id) = busy_board();
    let html = Dashboard {
        machines: crate::monitor::widgets::Machines::from(&board.hosts(), None),
        summary: summary(),
        machine: Machine::from(&board, false),
        mcp_servers: crate::monitor::widgets::McpServers::from(&[], &[], None, 0),
        instruments: Instruments::from(&board, 2_000),
        map: Map::from(&board, 2_000),
        attention: Attention::from(&board, 2_000),
        sessions: Sessions::from(&board),
        feed: Feed::from(&board),
    }
    .render()
    .unwrap();
    for anchor in [
        r#"id="dashboard""#,
        r#"id="w-machines""#,
        r#"id="w-summary""#,
        r#"id="w-machine""#,
        r#"id="w-mcp-servers""#,
        r#"id="w-instruments""#,
        r#"id="w-map""#,
        r#"id="w-attention""#,
        r#"id="w-sessions""#,
        r#"id="w-feed""#,
        r#"id="w-feed-list""#,
        &format!(r#"id="s-{id}""#),
    ] {
        assert!(html.contains(anchor), "{anchor} missing:\n{html}");
    }
    assert!(html.contains(r#"data-state="working""#), "{html}");
    assert!(html.contains(r#"data-station="network""#), "{html}");
    assert!(
        html.contains(r#"class="node" data-station="network" data-active="true""#),
        "the call in flight lights its station:\n{html}"
    );
    assert!(
        html.contains(r#"begin="-0.40s""#),
        "a packet picks up where the clock says it is:\n{html}"
    );
    assert!(html.contains("no warnings"), "{html}");
}

#[test]
fn a_minion_card_names_its_parent_and_orbits_the_core() {
    let mut board = Board::default();
    let parent = ProcessId::new();
    let child = ProcessId::new();
    for (process_id, activity) in [
        (parent, Activity::TurnStarted),
        (
            parent,
            Activity::AgentSpawned {
                child,
                nickname: Some("Ada".into()),
                role: Some("reviewer".into()),
            },
        ),
        (child, Activity::TurnStarted),
    ] {
        board.apply(&ActivityEvent {
            process_id,
            at_ms: 1,
            activity,
        });
    }
    let html = Sessions::from(&board).render().unwrap();
    let parent_card = html.find(&format!(r#"id="s-{parent}""#)).unwrap();
    let child_card = html.find(&format!(r#"id="s-{child}""#)).unwrap();
    assert!(parent_card < child_card, "a minion follows its parent");
    assert!(html.contains("reviewer minion of"), "{html}");
    assert!(html[..child_card].contains("Ada · reviewer"), "{html}");
    assert!(html[..child_card].contains("data-run="), "{html}");
    let map = Map::from(&board, 2_000).render().unwrap();
    assert!(map.contains(r#"class="orbit""#), "{map}");
}

#[test]
fn the_resident_names_the_other_processes_it_watches() {
    let html = summary().render().unwrap();
    assert!(html.contains("also watching"), "{html}");
    assert!(html.contains(">console 4242 @ silica<"), "{html}");
}

#[test]
fn labels_are_escaped() {
    let (board, _) = busy_board();
    let html = Sessions::from(&board).render().unwrap();
    assert!(html.contains("&lt;curl&gt;"), "{html}");
    assert!(!html.contains("<curl>"), "{html}");
}

#[test]
fn the_page_links_the_stylesheet_of_this_build() {
    let html = page(false, None, false).unwrap();
    assert!(!html.contains("/monitor/phone"));
    assert!(
        html.contains(&format!("/monitor/app.css?v={}", STYLESHEET.version)),
        "{html}"
    );
    let one = page(true, Some("silica"), true).unwrap();
    let phone = phone_page().unwrap();
    let settings = settings_login(false).unwrap();
    assert!(phone.contains("Pair a phone") && phone.contains("no-referrer"));
    assert!(!phone.contains("datastar.js") && !phone.contains("monitor/events"));
    for page in [&html, &one, &phone, &settings] {
        let (head, body) = page.split_once("</head>").unwrap();
        let script = atlas_monkey::assets::THEME_TOGGLE.url("/monitor");
        assert!(head.contains(&script), "{head}");
        assert!(body.contains(r#"class="atlas-dashboard""#));
        assert!(body.contains("data-mode-toggle"));
        assert!(body.contains("data-mode-reset"));
        assert!(body.contains(r#"href="/monitor/settings""#));
        assert_eq!(body.matches(r#"aria-current="page""#).count(), 1);
    }
    assert!(one.contains("/monitor/phone"));
    assert!(
        one.contains("&#x2f;monitor&#x2f;events?host=silica"),
        "{one}"
    );
    assert!(html.contains(r#"id="dashboard""#), "{html}");
}

#[test]
fn the_stylesheet_carries_tokens_before_widgets() {
    let css = &STYLESHEET.css;
    let tokens = css.find("--accent:").unwrap();
    let map = css.find(".map-svg").unwrap();
    for component in [
        ".tabs",
        ".widget__head",
        ".attention__item",
        ".gauge__value",
        ".feed--scroll",
        ".mode-toggle",
    ] {
        let position = css
            .find(component)
            .unwrap_or_else(|| panic!("missing {component}"));
        assert!(tokens < position && position < map);
    }
    assert_eq!(STYLESHEET.version.len(), 12);
}

#[test]
fn the_selected_machine_is_the_only_current_tab() {
    use crate::monitor::widgets::Machines;
    let hosts = ["silica".into(), "graphite".into()];
    for (active, href) in [(None, "/monitor"), (Some("silica"), "/monitor?host=silica")] {
        let html = Machines::from(&hosts, active).render().unwrap();
        assert_eq!(html.matches("aria-current").count(), 1);
        assert!(
            html.contains(&format!(r#"href="{href}" aria-current="page""#)),
            "{html}"
        );
    }
}

#[test]
fn instruments_distinguish_zero_from_missing_and_retain_rate_limit_pace() {
    use chaos_kern::activity::LimitWindow;
    let (mut board, id) = busy_board();
    for activity in [
        Activity::Context {
            used_tokens: 83,
            window: Some(100),
        },
        Activity::Limits {
            windows: vec![LimitWindow {
                used_percent: 72,
                window_minutes: Some(60),
                resets_at: Some(1_800),
            }],
        },
    ] {
        board.apply(&ActivityEvent {
            process_id: id,
            at_ms: 0,
            activity,
        });
    }
    let html = Instruments::from(&board, 0).render().unwrap();
    assert!(
        html.contains(r#"class="gauge__value" data-tone="bad""#),
        "{html}"
    );
    assert!(html.contains(r#"stroke-dasharray="83 100""#), "{html}");
    assert!(html.contains("<strong>—</strong>"), "{html}");
    assert!(
        html.contains("72% ahead") && html.contains("50% of the window"),
        "{html}"
    );
    board.sessions.get_mut(&id).unwrap().usage.input = 100;
    let html = Instruments::from(&board, 0).render().unwrap();
    assert!(
        html.contains("<strong>0<small>%</small></strong>"),
        "{html}"
    );
}

#[test]
fn another_machine_is_named_and_this_one_is_not() {
    use crate::monitor::board::Origin;
    use chaos_kern::activity::fleet::{OriginKind, local_host};
    let here = Origin {
        kind: OriginKind::Exec,
        pid: 1,
        host: local_host().to_string(),
    };
    let there = Origin {
        host: "silica".into(),
        ..here.clone()
    };
    assert_eq!(crate::monitor::widgets::origin_label(&here), "exec 1");
    assert_eq!(
        crate::monitor::widgets::origin_label(&there),
        "exec 1 @ silica"
    );
}
