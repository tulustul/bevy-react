//! Moves and wheel turns that queue up while React is busy reach it merged,
//! everything else as it was sent. Drives the JS thread directly, with the
//! events already queued when the app first asks for one, so no test depends
//! on how fast the machine is.

use std::time::Duration;

use bevy::picking::pointer::PointerId;
use bevy_react_core::JsEngine;
use bevy_react_core::protocol::outbound::{Outbound, ResponseResult, UiEvent};
use serde_json::{Value, json};

mod common;
use common::Js;

/// Reports every message it is handed.
const REPORTER: &str = r#"
(async () => {
  for (;;) {
    const m = await __bevyHost.op_next_event();
    if (m == null) break;
    __bevyHost.op_emit("seen", m);
  }
})();
"#;

fn ui(event: UiEvent) -> Outbound {
    Outbound::UiEvent { event }
}

/// A left-button drag of node 1 by the mouse, at `x`.
fn drag(x: f32) -> UiEvent {
    UiEvent {
        id: 1,
        kind: "pointerMove".into(),
        x: Some(x / 64.0),
        y: Some(0.5),
        client_x: Some(x),
        client_y: Some(20.0),
        button: Some(0),
        pointer: Some(PointerId::Mouse),
        shift_key: Some(false),
        ctrl_key: Some(false),
        alt_key: Some(false),
        meta_key: Some(false),
        ..Default::default()
    }
}

/// A wheel turn over node 1 with the cursor at `x`.
fn wheel(x: f32, delta_x: f32, delta_y: f32) -> UiEvent {
    UiEvent {
        kind: "wheel".into(),
        delta_x: Some(delta_x),
        delta_y: Some(delta_y),
        delta_mode: Some("pixel".into()),
        button: None,
        pointer: None,
        ..drag(x)
    }
}

fn kind(id: u32, kind: &str) -> Outbound {
    ui(UiEvent {
        id,
        kind: kind.into(),
        ..drag(5.0)
    })
}

fn end() -> Outbound {
    Outbound::Event {
        name: "end".into(),
        value: Value::Null,
    }
}

/// What the app is handed, on each engine, when `queued` waited for it.
/// `test` names the bundle's folder, so it must differ between tests.
fn delivered(test: &str, queued: &[Outbound]) -> Vec<Value> {
    let mut each = JsEngine::COMPILED.iter().map(|&engine| {
        let queued = queued.iter().cloned().chain([end()]).collect();
        let js = Js::spawn_behind(engine, test, REPORTER, queued);
        std::iter::from_fn(|| {
            let seen = js.emitted("seen", Duration::from_secs(10));
            (seen["name"] != "end").then_some(seen)
        })
        .collect::<Vec<_>>()
    });
    let first = each.next().expect("a JS engine is compiled in");
    for other in each {
        assert_eq!(other, first, "the engines disagree");
    }
    first
}

/// What the app is handed when it asks for each message before the next one
/// is sent: nothing is ever waiting, so this is every message as it was sent.
fn one_by_one(test: &str, messages: &[Outbound]) -> Vec<Value> {
    let test = format!("{test}-one-by-one");
    let js = Js::spawn(JsEngine::COMPILED[0], &test, REPORTER);
    messages
        .iter()
        .map(|message| {
            js.send(message.clone());
            js.emitted("seen", Duration::from_secs(10))
        })
        .collect()
}

#[test]
fn waiting_moves_merge_into_the_newest() {
    for kind in ["pointerMove", "pointerHover"] {
        let at = |x| {
            ui(UiEvent {
                kind: kind.into(),
                ..drag(x)
            })
        };
        assert_eq!(
            delivered("waiting-moves", &[at(1.0), at(2.0), at(3.0), at(4.0)]),
            one_by_one("waiting-moves", &[at(4.0)]),
        );
    }
}

#[test]
fn waiting_wheel_turns_add_up() {
    let turns = [(0.5, 1.0), (0.25, 2.0), (0.0, -8.0)].map(|(x, y)| ui(wheel(5.0, x, y)));
    assert_eq!(
        delivered("waiting-wheel", &turns),
        one_by_one("waiting-wheel", &[ui(wheel(5.0, 0.75, -5.0))]),
    );
}

#[test]
fn what_comes_between_moves_keeps_its_place() {
    for between in [
        kind(1, "pointerDown"),
        kind(1, "pointerUp"),
        kind(1, "pointerEnter"),
        kind(1, "pointerLeave"),
        kind(1, "click"),
        kind(1, "scroll"),
        kind(2, "pointerMove"),
        ui(wheel(5.0, 0.0, 1.0)),
        Outbound::ElementEvent {
            id: 1,
            event: "change".into(),
            payload: json!("a"),
        },
        Outbound::Event {
            name: "keyboard.keyDown".into(),
            value: json!("a"),
        },
        Outbound::Response {
            id: 1,
            result: ResponseResult::Ok { value: json!(1) },
        },
        Outbound::AnimationFinished {
            id: 1,
            token: 1,
            finished: true,
        },
    ] {
        assert_eq!(
            delivered(
                "between-moves",
                &[
                    ui(drag(1.0)),
                    ui(drag(2.0)),
                    between.clone(),
                    ui(drag(3.0)),
                    ui(drag(4.0)),
                ]
            ),
            one_by_one("between-moves", &[ui(drag(2.0)), between, ui(drag(4.0))]),
        );
    }
}

/// Only what one gesture reports merges: the same node, pointer, button and
/// modifiers, and for the wheel the same spot and unit.
#[test]
fn different_gestures_stay_apart() {
    let move_then = |change: fn(&mut UiEvent)| {
        let mut other = drag(2.0);
        change(&mut other);
        [ui(drag(1.0)), ui(other)]
    };
    let wheel_then = |change: fn(&mut UiEvent)| {
        let mut other = wheel(5.0, 0.0, 1.0);
        change(&mut other);
        [ui(wheel(5.0, 0.0, 1.0)), ui(other)]
    };
    for pair in [
        move_then(|e| e.id = 2),
        move_then(|e| e.pointer = Some(PointerId::Touch(1))),
        move_then(|e| e.button = Some(2)),
        move_then(|e| e.shift_key = Some(true)),
        move_then(|e| e.ctrl_key = Some(true)),
        move_then(|e| e.alt_key = Some(true)),
        move_then(|e| e.meta_key = Some(true)),
        move_then(|e| e.kind = "pointerHover".into()),
        wheel_then(|e| e.id = 2),
        wheel_then(|e| e.ctrl_key = Some(true)),
        wheel_then(|e| e.delta_mode = Some("line".into())),
        wheel_then(|e| e.x = Some(0.75)),
        wheel_then(|e| e.y = Some(0.75)),
        wheel_then(|e| e.client_x = Some(6.0)),
        wheel_then(|e| e.client_y = Some(21.0)),
    ] {
        assert_eq!(
            delivered("gestures", &pair),
            one_by_one("gestures", &pair),
            "{pair:?}"
        );
    }
}

#[test]
fn a_react_that_keeps_up_gets_every_move() {
    let seen = one_by_one("keeps-up", &[1.0, 2.0, 3.0].map(|x| ui(drag(x))));
    let xs: Vec<_> = seen
        .iter()
        .map(|message| message["event"]["clientX"].as_f64())
        .collect();
    assert_eq!(xs, [Some(1.0), Some(2.0), Some(3.0)]);
}
