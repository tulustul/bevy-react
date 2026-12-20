//! Redraw on demand: keeps the UI live in an app that only updates when
//! something happens (`WinitSettings::desktop_app()`, any
//! `UpdateMode::Reactive`).
//!
//! React runs outside Bevy's schedule, so a commit, message, request or
//! animation command can arrive while the event loop sleeps. The host calls
//! [`RedrawWaker::wake`] after each one it queues. Motion Bevy drives by itself
//! (animated values, style transitions) sends nothing from React;
//! [`request_redraw_while_animating`] keeps frames coming until it settles.

use std::sync::{Arc, OnceLock};

use bevy::prelude::*;
use bevy::window::RequestRedraw;

use crate::animations::SharedValues;
use crate::transition::TransitionState;

/// Wakes the app's event loop when React has queued work for Bevy.
///
/// With the `winit` cargo feature and Bevy's `WinitPlugin` this is set up for
/// you. An app with its own runner installs a callback before
/// [`App::run`]:
///
/// ```no_run
/// # use bevy::prelude::*;
/// # use bevy_react_core::RedrawWaker;
/// # fn wake_my_event_loop() {}
/// # let app = App::new();
/// app.world().resource::<RedrawWaker>().install(wake_my_event_loop);
/// ```
///
/// Until a callback is installed, waking does nothing: a runner that updates
/// continuously needs none.
#[derive(Resource, Clone, Default)]
pub struct RedrawWaker(Arc<OnceLock<Box<dyn Fn() + Send + Sync>>>);

impl RedrawWaker {
    /// Set the callback. It is called from the JS thread, possibly several
    /// times per frame, so it must be cheap and must not block. Returns `false`
    /// (and keeps the first) if one is already installed.
    pub fn install(&self, wake: impl Fn() + Send + Sync + 'static) -> bool {
        self.0.set(Box::new(wake)).is_ok()
    }

    /// Ask the event loop for another update. Call it after queueing the work,
    /// so the update it causes finds it.
    pub fn wake(&self) {
        if let Some(wake) = self.0.get() {
            wake();
        }
    }
}

/// Point `waker` at winit's event loop, unless the app installed its own.
#[cfg(feature = "winit")]
pub(crate) fn install_winit_waker(world: &World) {
    let Some(proxy) = world.get_resource::<bevy::winit::EventLoopProxyWrapper>() else {
        return;
    };
    let proxy = (**proxy).clone();
    world.resource::<RedrawWaker>().install(move || {
        // Fails only once the event loop is gone, when there is no one to wake.
        let _ = proxy.send_event(bevy::winit::WinitUserEvent::WakeUp);
    });
}

/// Request the next frame while an animated value or a style transition is
/// still moving.
pub(crate) fn request_redraw_while_animating(
    values: Res<SharedValues>,
    transitions: Query<&TransitionState>,
    mut redraw: MessageWriter<RequestRedraw>,
) {
    if values.has_active() || transitions.iter().any(|state| state.needs_frames()) {
        redraw.write(RequestRedraw);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn waking_before_install_does_nothing() {
        RedrawWaker::default().wake();
    }

    #[test]
    fn clones_share_the_first_installed_callback() {
        let waker = RedrawWaker::default();
        let host = waker.clone();
        let count = Arc::new(AtomicUsize::new(0));
        let counter = count.clone();
        assert!(waker.install(move || {
            counter.fetch_add(1, Ordering::Relaxed);
        }));
        assert!(!waker.install(|| panic!("the second callback must not be used")));
        host.wake();
        assert_eq!(count.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn redraws_are_requested_only_while_a_value_is_animating() {
        let mut app = App::new();
        app.init_resource::<SharedValues>()
            .add_message::<RequestRedraw>()
            .add_systems(Update, request_redraw_while_animating);
        let requested = |app: &mut App| {
            app.update();
            app.world_mut()
                .resource_mut::<Messages<RequestRedraw>>()
                .drain()
                .count()
                > 0
        };
        assert!(!requested(&mut app));
        let driver = serde_json::from_value(
            serde_json::json!({ "type": "timing", "to": 1.0, "duration": 0.1 }),
        )
        .expect("a timing driver");
        let mut values = app.world_mut().resource_mut::<SharedValues>();
        values.declare(1, 0.0);
        values.animate(1, &driver, None);
        assert!(requested(&mut app));
        app.world_mut().resource_mut::<SharedValues>().tick(10.0);
        assert!(!requested(&mut app));
    }
}
