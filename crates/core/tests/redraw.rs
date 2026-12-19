//! The JS host wakes the event loop after queueing work, so an app that only
//! updates on demand picks it up. Drives the JS thread directly.

use std::time::Duration;

use bevy_react_core::JsEngine;

mod common;
use common::Js;

#[test]
fn work_from_js_wakes_the_event_loop() {
    common::each_engine(work_from_js_wakes_the_event_loop_on);
}

fn work_from_js_wakes_the_event_loop_on(engine: JsEngine) {
    let js = Js::spawn(
        engine,
        "redraw",
        r#"
        (async () => {
          for (;;) {
            const m = await __bevyHost.op_next_event();
            if (m == null) break;
            __bevyHost.op_flush("[]", false);
          }
        })();
        "#,
    );
    let (wake_tx, wakes) = crossbeam_channel::unbounded();
    js.waker.install(move || {
        let _ = wake_tx.send(());
    });

    js.click();
    wakes
        .recv_timeout(Duration::from_secs(10))
        .expect("the commit didn't wake the event loop");
    // Woken after the send: the update the wake causes finds the batch.
    assert!(js.ops.try_recv().is_ok(), "woken before the batch was sent");
}
