//! The same-frame marker: the JS host answers it only once the events sent
//! before it are handled and their commits queued. Drives the JS thread
//! directly.

use std::time::Duration;

use bevy_react_core::JsEngine;

mod common;
use common::Js;

#[test]
fn a_marker_is_answered_after_the_commits_before_it() {
    common::each_engine(a_marker_is_answered_after_the_commits_before_it_on);
}

fn a_marker_is_answered_after_the_commits_before_it_on(engine: JsEngine) {
    // Each event commits twice: in its handler, and from a chain of
    // microtasks, as a resolved request's `then` would.
    let js = Js::spawn(
        engine,
        "frame-sync",
        r#"
        (async () => {
          for (;;) {
            const m = await __bevyHost.op_next_event();
            if (m == null) break;
            if (m.t !== "uiEvent") throw new Error("the marker reached JS");
            __bevyHost.op_flush("[]", false);
            Promise.resolve().then(() => {}).then(() => __bevyHost.op_flush("[]", false));
          }
        })();
        "#,
    );
    for marker in 1..=50 {
        js.click();
        js.click();
        js.sync(marker);
        let reached = js
            .synced
            .recv_timeout(Duration::from_secs(10))
            .expect("the marker was never answered");
        assert_eq!(reached, marker);
        assert_eq!(
            js.ops.try_iter().count(),
            4,
            "a commit came after the marker"
        );
    }
}
