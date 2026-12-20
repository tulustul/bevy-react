//! An svg's pixels belong to the frame that lays it out: a new, resized or
//! rescaled `<svg>` or `<image src="*.svg">` is painted by that same update,
//! so it is never blank or stretched for a frame, and an app that only
//! updates on demand needs no second update. The real plugins, schedule and
//! JS runtime on a synthetic bundle; no window or GPU.
#![cfg(all(feature = "svg", any(feature = "v8", feature = "quickjs")))]

use std::time::{Duration, Instant};

use bevy::asset::{AssetEvent, AssetPlugin, LoadState};
use bevy::camera::RenderTargetInfo;
use bevy::prelude::*;
use bevy::ui::widget::ImageNode;
use bevy_react::layer::LayerContentDirt;
use bevy_react::prelude::*;
use bevy_react::svg::SvgDocument;

/// Mounts one svg of each kind, and a file without a `width` or `height`, when
/// told to. All are 20×20 and all red.
const BUNDLE: &str = r##"
const host = __bevyHost;
const style = { width: 20, height: 20 };
const create = (id, kind, props) => ({ op: "create", id, kind, props });
(async () => {
  for (;;) {
    const event = await host.op_next_event();
    if (event == null) return;
    if (!JSON.stringify(event).includes("mountSvgs")) continue;
    host.op_flush(JSON.stringify([
      create(1, "svg", { name: "shapes", viewBox: "0 0 10 10", style }),
      create(2, "rect", { width: 10, height: 10, fill: "#f00" }),
      create(3, "image", { name: "file", src: "red.svg", style }),
      create(4, "image", { name: "natural", src: "red.svg", style: { alignSelf: "flexStart" } }),
      { op: "append", parent: 1, child: 2 },
      { op: "append", parent: 0, child: 1 },
      { op: "append", parent: 0, child: 3 },
      { op: "append", parent: 0, child: 4 },
    ]), false);
  }
})();
"##;

/// 20×20 by itself, the size of a node that gives none.
const RED_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="20" viewBox="0 0 10 10"><rect width="10" height="10" fill="#f00"/></svg>"##;

/// The `name`s of the svgs.
const SVGS: [&str; 3] = ["shapes", "file", "natural"];

#[react_event(name = "mountSvgs")]
struct MountSvgs;

/// Updates `app` until `done` gives a value (the JS thread and the asset
/// server take as many frames as they take).
fn until<T>(app: &mut App, what: &str, mut done: impl FnMut(&mut App) -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        app.update();
        if let Some(value) = done(app) {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn named(app: &mut App, name: &str) -> Option<Entity> {
    app.world_mut()
        .query::<(Entity, &Name)>()
        .iter(app.world())
        .find_map(|(entity, n)| (n.as_str() == name).then_some(entity))
}

/// Gives the camera an 800×600 target at `scale_factor`, which takes a
/// renderer to derive from the window.
fn set_target(app: &mut App, scale_factor: f32) {
    let mut cameras = app.world_mut().query::<&mut Camera>();
    let mut camera = cameras.single_mut(app.world_mut()).unwrap();
    camera.computed.target_info = Some(RenderTargetInfo {
        physical_size: UVec2::new(800, 600),
        scale_factor,
    });
}

/// An app right after the update that applied the svgs' mount, with the file's
/// document loaded beforehand.
fn mounted(test: &str) -> App {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(test);
    std::fs::create_dir_all(&dir).unwrap();
    for (file, content) in [("vendor.js", ""), ("app.js", BUNDLE), ("red.svg", RED_SVG)] {
        std::fs::write(dir.join(file), content).unwrap();
    }

    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        bevy::transform::TransformPlugin,
        bevy::input::InputPlugin,
        bevy::input_focus::InputFocusPlugin,
        bevy::window::WindowPlugin::default(),
        AssetPlugin {
            file_path: dir.to_str().unwrap().into(),
            ..default()
        },
    ));
    app.add_plugins((
        bevy::image::ImagePlugin::default(),
        bevy::image::TextureAtlasPlugin,
        bevy::mesh::MeshPlugin,
        bevy::camera::CameraPlugin,
        bevy::text::TextPlugin,
        bevy::ui::UiPlugin,
        bevy::picking::input::PointerInputPlugin,
        bevy::picking::PickingPlugin,
        bevy::picking::InteractionPlugin,
        bevy::ui_widgets::UiWidgetsPlugins,
    ));
    app.init_asset::<bevy::shader::Shader>();
    app.add_plugins(ReactPlugins.set(ReactUiPlugin::new(dir.join("app.js")).hot_reload(false)));
    app.add_react_event::<MountSvgs>()
        .init_resource::<Modified>()
        .add_systems(Last, collect_modified);
    app.world_mut().spawn(Camera2d);
    set_target(&mut app, 1.0);
    while app.plugins_state() == bevy::app::PluginsState::Adding {}
    app.finish();
    app.cleanup();

    let document: Handle<SvgDocument> = app.world().resource::<AssetServer>().load("red.svg");
    until(&mut app, "the document", |app| {
        match app.world().resource::<AssetServer>().load_state(&document) {
            LoadState::Loaded => Some(()),
            LoadState::Failed(error) => panic!("{error}"),
            _ => None,
        }
    });
    app.world_mut()
        .run_system_cached(|events: ReactEvents| events.send(&MountSvgs))
        .unwrap();
    until(&mut app, "the mount", |app| named(app, "shapes"));
    app
}

fn image_of(app: &mut App, name: &str) -> Handle<Image> {
    let entity = named(app, name).unwrap();
    app.world().get::<ImageNode>(entity).unwrap().image.clone()
}

/// The images the last update reported modified, as the render world sees it.
#[derive(Resource, Default)]
struct Modified(Vec<AssetId<Image>>);

fn collect_modified(mut events: MessageReader<AssetEvent<Image>>, mut modified: ResMut<Modified>) {
    modified.0.clear();
    modified
        .0
        .extend(events.read().filter_map(|event| match event {
            AssetEvent::Modified { id } => Some(*id),
            _ => None,
        }));
}

/// The svgs whose pixels the last update uploaded.
fn uploaded(app: &mut App) -> Vec<&'static str> {
    let images = SVGS.map(|name| (name, image_of(app, name).id()));
    let modified = &app.world().resource::<Modified>().0;
    images
        .into_iter()
        .filter_map(|(name, id)| modified.contains(&id).then_some(name))
        .collect()
}

/// Every svg was painted by the last update, `size` physical pixels wide and
/// high, in time for that update's layer captures and render extraction.
#[track_caller]
fn assert_painted(app: &mut App, size: u32) {
    for name in SVGS {
        let handle = image_of(app, name);
        let image = app.world().resource::<Assets<Image>>().get(&handle);
        let image = image.unwrap();
        assert_eq!(image.size(), UVec2::splat(size), "{name}'s raster");
        let pixels = image.data.as_ref().unwrap();
        assert!(
            pixels.chunks(4).all(|pixel| pixel == [255, 0, 0, 255]),
            "{name} is filled"
        );
    }
    assert_eq!(uploaded(app), SVGS, "uploaded this frame");
    assert!(
        app.world().resource::<LayerContentDirt>().nodes.is_empty(),
        "the layers holding them repaint this frame"
    );
}

#[test]
fn a_new_svg_is_painted_in_its_first_frame() {
    let mut app = mounted("svg_paint_new");
    assert_painted(&mut app, 20);
}

#[test]
fn a_resized_svg_is_painted_in_the_frame_of_its_new_layout() {
    let mut app = mounted("svg_paint_resized");
    app.update();
    for name in SVGS {
        let entity = named(&mut app, name).unwrap();
        let mut node = app.world_mut().get_mut::<Node>(entity).unwrap();
        node.width = Val::Px(30.0);
        node.height = Val::Px(30.0);
    }
    app.update();
    assert_painted(&mut app, 30);
}

#[test]
fn a_scale_factor_change_repaints_svgs_in_the_same_frame() {
    let mut app = mounted("svg_paint_rescaled");
    app.update();
    set_target(&mut app, 2.0);
    app.update();
    assert_painted(&mut app, 40);
}

#[test]
fn an_unchanged_svg_is_not_painted_again() {
    let mut app = mounted("svg_paint_unchanged");
    app.update();
    for _ in 0..3 {
        app.update();
        assert_eq!(uploaded(&mut app), [""; 0]);
    }
}
