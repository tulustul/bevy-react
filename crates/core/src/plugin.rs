//! The public Bevy plugin: wires the JS thread, channels, UI root, and hot
//! reload into a consumer's `App`.

use std::path::PathBuf;

use crate::animations::{
    AnimationCommand, AnimationSet, AnimationSettled, ReactUiAnimationsPlugin,
};
use bevy::asset::embedded_asset;
use bevy::prelude::*;
#[cfg(feature = "custom_cursor")]
use bevy::window::CustomCursorImage;

use crate::bridge::{JsBridge, OpReceiver, OutboundResource, OutboundSender};
use crate::elements::editable::{
    apply_pending_selections, on_text_edit_change, sync_editable_a11y,
};
use crate::event::ReactEventRegistry;
use crate::host::{self, HostConfig, HostSenders};
use crate::message::{ReactAppExt, ReactMessage, ReactRegistry};
use crate::protocol::{op::Op, outbound::Outbound};
use crate::reconcile::{
    OpApplyStats, apply_interaction_styles, apply_js_ops, collect_hover_events,
    collect_pointer_events, collect_scroll_events, collect_ui_events,
};
use crate::request::{RawRequest, ReactRequestRegistry, RequestReceiver, dispatch_react_requests};

/// Whether the React UI currently owns the mouse pointer. Refreshed every frame
/// (complete once [`PointerCaptureSet`] has run); world-input systems (a 3D
/// camera controller, picking, …) should consult it and ignore the mouse when
/// it reports captured, so a UI drag or click doesn't also drive the scene.
///
/// It answers for the window's own pointers (the mouse, touches): the pointer
/// of a `<surface>` hovering or dragging that surface's UI is not the
/// window's. Unrelated to bevy_picking's `PointerCaptureMap`, which this
/// crate never writes.
///
/// Order such a system after the set to read the current frame's state:
/// ```no_run
/// # use bevy::prelude::*;
/// # use bevy_react_core::PointerCaptureSet;
/// # fn orbit_camera() {}
/// # let mut app = App::new();
/// app.add_systems(Update, orbit_camera.after(PointerCaptureSet));
/// ```
#[derive(Resource, Default, Debug, Clone, Copy)]
pub struct PointerCapture {
    /// A bevy-react element is being dragged (an `onPointer*` press is in
    /// progress). Stays true for the whole gesture — even after the cursor leaves
    /// the element's bounds — until the button is released.
    pub dragging: bool,
    /// The pointer is over an interactive UI element (its
    /// [`ReactInteraction`](crate::ReactInteraction) is `Hovered` or
    /// `Pressed`), or a scrollbar.
    pub over_ui: bool,
    /// The UI consumed this frame's wheel input: a scroll container actually
    /// moved, an `onWheel` listener claimed the delta, or an overlay (devtools
    /// pick mode) owns the pointer. Unlike `over_ui`, merely hovering
    /// interactive UI does not set this — a world wheel-consumer (a zoom
    /// camera) can gate on it alone to keep zooming over pass-through elements.
    pub wheel_captured: bool,
}

impl PointerCapture {
    /// The UI owns the current pointer input; world systems should ignore the
    /// mouse. True while dragging a UI element, while over interactive UI, or
    /// when the UI consumed this frame's wheel. Coarse by design — consumers
    /// wanting finer behavior (e.g. a camera that zooms over pass-through UI)
    /// read the individual fields instead.
    pub fn is_captured(&self) -> bool {
        self.dragging || self.over_ui || self.wheel_captured
    }
}

/// System set in which [`PointerCapture`] is refreshed each frame. Order your
/// world-input systems `.after(PointerCaptureSet)` so they see this frame's state.
#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PointerCaptureSet;

/// System set (in `Update`) in which the reconciler's ops for this frame are
/// applied: entities spawned/despawned, the hierarchy synced, `Name`s and the
/// [`ReactNodes`](crate::ReactNodes) index updated. Order app systems that
/// read React-created entities `.after(ReactApplySet)` so they see this
/// frame's mounts (`Added<ReactNode>`) rather than lagging a frame.
#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ReactApplySet;

/// Adds a React-driven `bevy_ui` layer to a Bevy `App`.
///
/// Point it at a built JS bundle (see the `bevy-react` npm package). The plugin
/// spawns the dedicated JS thread, applies the reconciler's ops to the ECS,
/// reports interactions back to React, and — unless disabled — hot reloads the
/// app when the bundle changes on disk. In dev builds it also enables the
/// devtools inspector (toggled with `F12`; see [`Self::devtools`]).
///
/// Requires Bevy's `AssetPlugin` (satisfied by `DefaultPlugins`): `build`
/// registers the [`SvgDocument`](crate::svg::SvgDocument) asset + loader, so a
/// headless/minimal app must add `AssetPlugin` (plus its task-pool
/// prerequisites, e.g. via `MinimalPlugins`) before this plugin.
pub struct ReactUiPlugin {
    bundle: PathBuf,
    hot_reload: bool,
    default_font: Option<PathBuf>,
    named_fonts: Vec<(String, PathBuf)>,
    #[cfg(feature = "custom_cursor")]
    custom_cursors: Vec<(String, PathBuf, (u16, u16))>,
    #[cfg(feature = "devtools")]
    devtools: crate::devtools::DevtoolsConfig,
    precompile_filters: PrecompileFilters,
    #[cfg(not(target_arch = "wasm32"))]
    engine: Option<crate::js_thread::JsEngine>,
    #[cfg(not(target_arch = "wasm32"))]
    same_frame_commits: Option<std::time::Duration>,
}

/// One partition's selection for [`PrecompileFilters`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum FilterSelection {
    /// Every filter in the partition. The default.
    #[default]
    All,
    /// Only these wire names. A name that is unknown, or belongs to another
    /// partition, warns once at startup (`precompileFilters`) and is skipped.
    Names(Vec<String>),
    /// None of them — they compile lazily on first use, and the composite
    /// gate withholds the layer while they do.
    Off,
}

/// Which shaders [`ReactUiPlugin::precompile_filters`] compiles ahead of first
/// use, per partition of the filter registry. Every field defaults to
/// [`FilterSelection::All`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PrecompileFilters {
    /// Everything the crate ships — the built-in filters AND the built-in
    /// morphs (`crossfade`, `linearWipe`, `pixelize`). "Built-in" is a fact of
    /// who registered the entry, not of its name: an app shadowing a built-in
    /// name with its own type moves it to `filters`/`morphs`.
    pub builtins: FilterSelection,
    /// The app's own regular filters (`add_react_filter`).
    pub filters: FilterSelection,
    /// The app's own morph filters (`add_react_morph_filter`).
    pub morphs: FilterSelection,
}

impl ReactUiPlugin {
    /// Create the plugin for the given built app bundle (`app.js`). The build
    /// emits a `vendor.js` beside it (react + the bevy-react runtime, loaded once);
    /// both must exist. Hot reload (React Fast Refresh — edits preserve component
    /// state) is enabled by default.
    ///
    /// The plugin does **not** spawn a camera — `bevy_ui` needs one to render, so
    /// your app must provide it (a `Camera2d`, or any camera that renders UI).
    pub fn new(bundle: impl Into<PathBuf>) -> Self {
        Self {
            bundle: bundle.into(),
            hot_reload: true,
            default_font: None,
            named_fonts: Vec::new(),
            #[cfg(feature = "custom_cursor")]
            custom_cursors: Vec::new(),
            #[cfg(feature = "devtools")]
            devtools: Default::default(),
            precompile_filters: Default::default(),
            #[cfg(not(target_arch = "wasm32"))]
            engine: None,
            #[cfg(not(target_arch = "wasm32"))]
            same_frame_commits: None,
        }
    }

    /// The bundle [`Default`] loads: what the `init` template's `ui/`
    /// package builds, relative to the working directory.
    pub const DEFAULT_BUNDLE: &'static str = "ui/dist/app.js";

    /// Configure the devtools inspector, on by default in dev builds (release
    /// builds never run it, even when compiled in). Every
    /// [`DevtoolsConfig`](crate::DevtoolsConfig) field has a default, so
    /// override only what you need:
    ///
    /// ```no_run
    /// # use bevy::prelude::*;
    /// # use bevy_react_core::{DevtoolsConfig, ReactUiPlugin};
    /// # let mut app = App::new();
    /// app.add_plugins(ReactUiPlugin::new("ui/dist/app.js").devtools(DevtoolsConfig {
    ///     toggle_key: KeyCode::F1,
    ///     settings_path: Some(".config/devtools.json".into()),
    ///     ..default()
    /// }));
    /// // or disable devtools entirely
    /// app.add_plugins(ReactUiPlugin::new("ui/dist/app.js").devtools(DevtoolsConfig {
    ///     enabled: false,
    ///     ..default()
    /// }));
    /// ```
    #[cfg(feature = "devtools")]
    pub fn devtools(mut self, config: crate::devtools::DevtoolsConfig) -> Self {
        self.devtools = config;
        self
    }

    /// Choose which filter and morph shaders are compiled ahead of their first
    /// use. Default: all of them.
    ///
    /// A `filter` chain or a `morphFilter` runs as GPU pipelines specialized
    /// per shader and camera target format, compiled on first use — and while
    /// one compiles, the layer's composite is withheld: the subtree draws
    /// nothing for a few frames (a dark blink on the first use of each
    /// morph). With this on, the render world queues every selected shader
    /// (plus the composite, mip-blit and backdrop-blit pipelines every layer
    /// needs) for each camera format the first frame it sees it — effectively
    /// at startup — on the pipeline cache's background workers; no frame
    /// stalls, and each pipeline is tiny. `Names` narrows a partition for an
    /// app with a large filter library; `Off` keeps the lazy path (a morph
    /// declared on an idle node is still warmed before its key changes).
    ///
    /// Partitions: `builtins` is everything the crate ships, both families;
    /// `filters` and `morphs` are the app's own `add_react_filter` /
    /// `add_react_morph_filter` registrations. Multi-pass shaders are found
    /// by resolving the filter with its identity (or empty) params, so a
    /// custom multi-pass filter whose params have no defaults warms its
    /// primary shader only.
    ///
    /// ```no_run
    /// # use bevy::prelude::*;
    /// # use bevy_react_core::{FilterSelection, PrecompileFilters, ReactUiPlugin};
    /// # let mut app = App::new();
    /// // Only two of the app's morphs, everything else as usual.
    /// app.add_plugins(ReactUiPlugin::new("ui/dist/app.js").precompile_filters(
    ///     PrecompileFilters {
    ///         morphs: FilterSelection::Names(vec!["doorway".into(), "bookFlip".into()]),
    ///         ..default()
    ///     },
    /// ));
    /// // or compile everything lazily
    /// app.add_plugins(ReactUiPlugin::new("ui/dist/app.js").precompile_filters(
    ///     PrecompileFilters {
    ///         builtins: FilterSelection::Off,
    ///         filters: FilterSelection::Off,
    ///         morphs: FilterSelection::Off,
    ///     },
    /// ));
    /// ```
    pub fn precompile_filters(mut self, config: PrecompileFilters) -> Self {
        self.precompile_filters = config;
        self
    }

    /// Choose the JS engine the bundle runs on, among those compiled in (the
    /// `v8` and `quickjs` cargo features; a variant the build lacks does not
    /// exist). Only needed when several are: the default is V8 when it is
    /// compiled in, else the one that is. Native only — on the web the
    /// browser's engine runs the bundle.
    ///
    /// ```no_run
    /// # use bevy::prelude::*;
    /// # use bevy_react_core::{JsEngine, ReactUiPlugin};
    /// # let mut app = App::new();
    /// # #[cfg(feature = "quickjs")]
    /// app.add_plugins(ReactUiPlugin::new("ui/dist/app.js").engine(JsEngine::QuickJs));
    /// ```
    #[cfg(not(target_arch = "wasm32"))]
    pub fn engine(mut self, engine: crate::js_thread::JsEngine) -> Self {
        self.engine = Some(engine);
        self
    }

    /// Show React's answer to input in the frame the input arrived, instead of
    /// the next one: each `Update` waits up to `limit` for React to handle the
    /// events Bevy has sent it. Off by default.
    ///
    /// React still runs on its own thread. A render that takes longer than
    /// `limit` lands in a later frame, as it would without this. Commits React
    /// makes by itself (timers, `fetch`) are never waited for. Not on the web,
    /// where blocking the page's thread would block React too.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn same_frame_commits(mut self, limit: std::time::Duration) -> Self {
        self.same_frame_commits = Some(limit);
        self
    }

    /// Enable/disable watching the bundle and hot reloading on change.
    pub fn hot_reload(mut self, yes: bool) -> Self {
        self.hot_reload = yes;
        self
    }

    /// Set the app-wide default font, loaded via the `AssetServer` (path relative
    /// to your `AssetPlugin.file_path`, e.g. `"fonts/Roboto.ttf"`). Every `<text>`
    /// run uses it unless its style names another family via [`Self::font`].
    pub fn default_font(mut self, path: impl Into<PathBuf>) -> Self {
        self.default_font = Some(path.into());
        self
    }

    /// Register a named font family. React selects it per element with
    /// `style={{ fontFamily: name }}`; the path is loaded via the `AssetServer`
    /// (relative to your `AssetPlugin.file_path`).
    pub fn font(mut self, name: impl Into<String>, path: impl Into<PathBuf>) -> Self {
        self.named_fonts.push((name.into(), path.into()));
        self
    }

    /// Register a named custom **image** cursor. React selects it per element with
    /// `style={{ cursor: name }}` (any name that isn't a built-in cursor keyword);
    /// the image at `path` is loaded via the `AssetServer` (relative to your
    /// `AssetPlugin.file_path`), and `hotspot` is the click-point pixel (top-left
    /// origin) within it. The cursor analogue of [`Self::font`].
    ///
    /// Needs the `custom_cursor` cargo feature (default; it pulls in
    /// `bevy_winit`). Without it, built-in cursor keywords still work and a
    /// custom name warns like any unknown cursor.
    #[cfg(feature = "custom_cursor")]
    #[cfg_attr(docsrs, doc(cfg(feature = "custom_cursor")))]
    pub fn cursor(
        mut self,
        name: impl Into<String>,
        path: impl Into<PathBuf>,
        hotspot: (u16, u16),
    ) -> Self {
        self.custom_cursors
            .push((name.into(), path.into(), hotspot));
        self
    }
}

/// The asset path the filter-pass prelude (`layer/filter_prelude.wesl`) is
/// registered under. A WESL module's import path is its asset path, so this
/// is what makes `import bevy_react::filter::{...};` resolve — embedded at
/// its file location the module would be `bevy_react_core::layer::filter_prelude`.
pub(crate) const FILTER_PRELUDE_PATH: &str = "embedded://bevy_react/filter.wesl";

/// Register the layer/filter shader assets: the importable filter-pass
/// prelude (`import bevy_react::filter::{...};`, see
/// `layer/filter_prelude.wesl`) plus the embedded pass shaders.
///
/// Split out of [`Plugin::build`]'s render-gated block so asset-capable tests
/// (see `filters/test_util.rs`) can register the shaders without the render
/// sub-app; callers must have `AssetPlugin` and the `Shader` asset set up.
///
/// Each shader lives next to its loading code — the built-in pass shaders
/// beside `filters/builtin`'s `ReactFilter::shader` impls, the prelude and
/// composite beside `layer/render.rs`'s pipelines — and the embedded paths
/// mirror that layout (`embedded_asset!` roots them at THIS file's directory).
pub(crate) fn register_layer_shader_assets(app: &mut App) {
    let prelude = bevy::shader::Shader::from_wesl(
        include_str!("layer/filter_prelude.wesl"),
        FILTER_PRELUDE_PATH,
    );
    // Held for the app's lifetime (as `load_shader_library!` does): the
    // shaders importing a library module compose only while it is loaded.
    std::mem::forget(
        app.world_mut()
            .resource_mut::<Assets<bevy::shader::Shader>>()
            .add(prelude),
    );
    embedded_asset!(app, "layer/composite.wesl");
    embedded_asset!(app, "layer/render/mip_blit.wesl");
    embedded_asset!(app, "layer/render/backdrop_blit.wesl");
    embedded_asset!(app, "filters/builtin/color_matrix.wesl");
    embedded_asset!(app, "filters/builtin/blur.wesl");
    embedded_asset!(app, "filters/builtin/bloom.wesl");
    embedded_asset!(app, "filters/builtin/chromatic_aberration.wesl");
    embedded_asset!(app, "filters/builtin/gradient_map.wesl");
    embedded_asset!(app, "filters/builtin/outline.wesl");
    embedded_asset!(app, "filters/builtin/pinch.wesl");
    embedded_asset!(app, "filters/builtin/shadow.wesl");
    embedded_asset!(app, "filters/builtin/crossfade.wesl");
    embedded_asset!(app, "filters/builtin/linear_wipe.wesl");
    embedded_asset!(app, "filters/builtin/pixelize.wesl");
}

/// Schedule the render-target camera gate — the system that flips a
/// [`PortalCamera`](crate::PortalCamera)'s `Camera::is_active` — from THIS
/// frame's visibility: after bevy_ui layout + clipping (a `display: none` or
/// scrolled-away view is empty/clipped) and after visibility propagation
/// (hidden subtrees), before extraction reads `Camera::is_active` — a view
/// that becomes visible renders the same frame, and a hidden one skips its
/// whole camera pass.
///
/// Bevy prepares a view's per-frame data only for cameras that are
/// `is_active` when the preparing system runs: `CheckVisibility` fills
/// `VisibleEntities`, and `bevy_light`'s `UpdateDirectionalLightCascades`
/// clears every shadow-casting light's `Cascades` map and rebuilds it keyed
/// by **every** active camera with a `Projection` (2D cameras included).
/// `bevy_pbr::render::light::prepare_lights` later `unwrap`s the entry per
/// extracted 3D view, so a camera activated AFTER the build reaches
/// extraction with no entry — a panic. So the activity flip runs BEFORE
/// `CheckVisibility` and `UpdateDirectionalLightCascades` (which order after
/// `CameraUpdateSystems` only; the explicit `before` edges are required).
/// Only `InheritedVisibility` (propagation) and layout feed the gate, so
/// nothing later is needed. (A feature spawning or despawning cameras —
/// `bevy_react_surface` — orders against the same two sets itself.)
pub(crate) fn add_camera_gate_systems(app: &mut App) {
    app.add_systems(
        PostUpdate,
        crate::render_target::drive_target_cameras
            .after(bevy::ui::UiSystems::PostLayout)
            .after(bevy::camera::visibility::VisibilitySystems::VisibilityPropagate)
            .before(bevy::camera::visibility::VisibilitySystems::CheckVisibility)
            .before(bevy::light::SimulationLightSystems::UpdateDirectionalLightCascades),
    );
}

/// The plugin for [`ReactUiPlugin::DEFAULT_BUNDLE`] (`ui/dist/app.js`) with
/// every default — what `ReactPlugins` adds unless `.set(..)` overrides it.
impl Default for ReactUiPlugin {
    fn default() -> Self {
        Self::new(Self::DEFAULT_BUNDLE)
    }
}

/// Register the bindings `ReactUiPlugin` always provides — the built-in
/// messages, requests, events, and filters — as payload types (the plugin
/// attaches their observers and systems itself). The TypeScript exporter
/// seeds its view the same way, since it runs on a bare `App` with no plugin.
pub(crate) fn register_builtin_bindings(app: &mut App) {
    app.add_react_message::<crate::gamepad::GamepadRumble>()
        .add_react_message::<crate::gamepad::GamepadStopRumble>()
        .add_react_request::<crate::window::WindowSizeGet>()
        .add_react_request::<crate::gamepad::GamepadGetAll>()
        .add_react_event::<crate::keyboard::KeyDown>()
        .add_react_event::<crate::keyboard::KeyUp>()
        .add_react_event::<crate::window::Resize>()
        .add_react_event::<crate::gamepad::GamepadConnected>()
        .add_react_event::<crate::gamepad::GamepadDisconnected>()
        .add_react_event::<crate::gamepad::GamepadInputEvent>();
    crate::filters::register_builtin_filters(app);
}

impl Plugin for ReactUiPlugin {
    /// Every plugin has built: snapshot the feature registry for the
    /// decoding host (see [`crate::ext::ExtRegistrySlot`]).
    fn finish(&self, app: &mut App) {
        let registry = app.world().resource::<crate::ext::ExtRegistry>().clone();
        registry.styles().validate();
        app.world()
            .resource::<crate::ext::ExtRegistrySlot>()
            .fill(registry);
    }

    fn build(&self, app: &mut App) {
        // A real app under a shuffled schedule (see `crate::schedule_shuffle`).
        #[cfg(feature = "schedule_shuffle")]
        crate::schedule_shuffle::shuffle_schedules(app);
        // Render-side wiring, gated on a render pipeline being present (the
        // canonical `DefaultPlugins`-first setup), since `embedded_asset!` and the
        // render sub-app need the asset + render infrastructure — a headless `App`
        // with neither (e.g. wiring-only tests) simply skips it.
        if app.is_plugin_added::<bevy::render::RenderPlugin>() {
            // Layer compositing (see `crate::layer::render`): the capture
            // pass + composite quad over stock `bevy_ui_render`, public
            // seams only. Steal window: after Queue, before the stock sort;
            // prepare after the stock prepares' PrepareBindGroups slot is
            // irrelevant (disjoint items).
            register_layer_shader_assets(app);
            if let Some(render_app) = app.get_sub_app_mut(bevy::render::RenderApp) {
                use crate::layer::render as lr;
                use bevy::core_pipeline::schedule::{Core2d, Core2dSystems, Core3d, Core3dSystems};
                use bevy::render::render_phase::{AddRenderCommand, sort_phase_system};
                use bevy::render::render_resource::SpecializedRenderPipelines;
                use bevy::render::{
                    ExtractSchedule, GpuResourceAppExt, Render, RenderStartup, RenderSystems,
                };
                use bevy::ui_render::{
                    RenderUiSystems, TransparentUi, extract_ui_camera_view, ui_pass,
                };

                render_app
                    .init_resource::<lr::ExtractedUiLayers>()
                    .init_resource::<lr::LayerTextureStore>()
                    .init_gpu_resource::<SpecializedRenderPipelines<lr::LayerCompositePipeline>>()
                    .init_gpu_resource::<lr::LayerCompositeMeta>()
                    .init_gpu_resource::<lr::transform3d::CompositeUniformsMeta>()
                    .init_gpu_resource::<SpecializedRenderPipelines<lr::LayerFilterPipeline>>()
                    .init_gpu_resource::<lr::LayerFilterMeta>()
                    .init_gpu_resource::<SpecializedRenderPipelines<lr::mips::LayerBlitPipeline>>()
                    .init_gpu_resource::<lr::mips::LayerMipMeta>()
                    .init_gpu_resource::<SpecializedRenderPipelines<lr::backdrop::BackdropBlitPipeline>>()
                    .init_gpu_resource::<lr::backdrop::BackdropMeta>()
                    .init_gpu_resource::<lr::morph::MorphMeta>()
                    .add_render_command::<TransparentUi, lr::DrawLayerComposite>()
                    .add_systems(
                        RenderStartup,
                        (
                            lr::init_layer_composite_pipeline,
                            lr::init_layer_filter_pipeline,
                            lr::mips::init_layer_blit_pipeline,
                            lr::backdrop::init_backdrop_blit_pipeline,
                        ),
                    )
                    .init_resource::<lr::clip::SwappedClips>()
                    .init_resource::<lr::park::ParkedUiNodes>()
                    // `precompile_filters`: the shader list crosses in extract,
                    // the pipelines are queued per newly seen camera format
                    // before any prepare that would specialize them lazily.
                    .init_resource::<lr::warm::WarmShaders>()
                    .add_systems(ExtractSchedule, lr::warm::extract_warm_shaders)
                    .add_systems(
                        Render,
                        lr::warm::warm_layer_pipelines.in_set(RenderSystems::PrepareResources),
                    )
                    .configure_sets(
                        ExtractSchedule,
                        (
                            RenderUiSystems::ExtractBoxShadows,
                            RenderUiSystems::ExtractBackgrounds,
                            RenderUiSystems::ExtractImages,
                            RenderUiSystems::ExtractTextureSlice,
                            RenderUiSystems::ExtractBorders,
                            RenderUiSystems::ExtractViewportNodes,
                            RenderUiSystems::ExtractTextBackgrounds,
                            RenderUiSystems::ExtractTextShadows,
                            RenderUiSystems::ExtractText,
                            RenderUiSystems::ExtractCursor,
                            RenderUiSystems::ExtractDebug,
                            RenderUiSystems::ExtractGradient,
                            RenderUiSystems::ExtractInlineImages,
                        )
                            .in_set(lr::ExtractUiItems),
                    )
                    .add_systems(
                        ExtractSchedule,
                        (
                            lr::extract_ui_layers.after(extract_ui_camera_view),
                            // The extract-window clip swap: members'
                            // CalculatedClip carries INTERIOR clips for
                            // exactly the span of the stock UI extraction
                            // sets (the main world is exclusively borrowed
                            // here, so nothing main-world can observe it).
                            // Bracket every RenderUiSystems set (camera views
                            // + the `ExtractUiItems` umbrella).
                            lr::clip::swap_interior_clips_in
                                .before(RenderUiSystems::ExtractCameraViews)
                                .before(lr::ExtractUiItems),
                            lr::clip::swap_interior_clips_out
                                .after(RenderUiSystems::ExtractCameraViews)
                                .after(lr::ExtractUiItems),
                        ),
                    )
                    .add_systems(
                        Render,
                        (
                            // Parking: a strict edge before the whole Queue
                            // set, so it holds for every stock `queue_*`
                            // system (an app's `UiMaterial` queues included).
                            lr::park::park_cached_layer_members.before(RenderSystems::Queue),
                            lr::redistribute_ui_layers
                                .in_set(RenderSystems::PhaseSort)
                                .before(sort_phase_system::<TransparentUi>),
                            lr::prepare_layer_textures.in_set(RenderSystems::PrepareResources),
                            // Morph staging: the blend pass over the frozen
                            // snapshot + live capture. Before the filter
                            // staging — a regular chain on a morphing layer
                            // sources the blend and its validity prediction
                            // reads the morph slot's `GateState::output_valid`.
                            lr::morph::prepare_layer_morphs
                                .in_set(RenderSystems::PrepareBindGroups)
                                .after(lr::prepare_layer_textures)
                                .before(lr::prepare_layer_filters)
                                .before(lr::prepare_layer_composites),
                            // Filter staging: allocates/specializes everything
                            // a filter pass needs; `ui_layer_capture_pass`
                            // replays the staged runs after each layer's
                            // capture.
                            lr::prepare_layer_filters
                                .in_set(RenderSystems::PrepareBindGroups)
                                .after(lr::prepare_layer_textures)
                                .before(lr::prepare_layer_composites),
                            // Backdrop staging: snapshot blit + a second
                            // filter run per backdrop layer; the composite
                            // gate reads its `output_valid`.
                            lr::backdrop::prepare_layer_backdrops
                                .in_set(RenderSystems::PrepareBindGroups)
                                .after(lr::prepare_layer_textures)
                                .before(lr::prepare_layer_composites),
                            // Mip staging: after filters (`output_valid` /
                            // `output_index` decided — mips build on the
                            // filter output), before composites (its
                            // bind-group choice reads `mips_valid`).
                            lr::mips::prepare_layer_mips
                                .in_set(RenderSystems::PrepareBindGroups)
                                .after(lr::prepare_layer_filters)
                                .before(lr::prepare_layer_composites),
                            lr::prepare_layer_composites.in_set(RenderSystems::PrepareBindGroups),
                        ),
                    )
                    .add_systems(
                        Core2d,
                        lr::ui_layer_capture_pass
                            .after(Core2dSystems::PostProcess)
                            .before(ui_pass),
                    )
                    .add_systems(
                        Core3d,
                        lr::ui_layer_capture_pass
                            .after(Core3dSystems::PostProcess)
                            .before(ui_pass),
                    );
            }
        }

        // Channels: op batches, app messages, requests, and animation commands flow
        // JS -> Bevy (crossbeam, same on every target). The Bevy -> JS direction (a
        // single `Outbound` stream plus, on native, reload signals) is owned by the
        // target's host, which returns its sender below.
        // TODO(review): all of these are UNBOUNDED — there's no backpressure. A system that
        // `events.send`s every frame while the JS side consumes slowly (or not at all) grows
        // the outbound queue without bound. Consider bounded channels with an explicit
        // drop/coalesce policy before this is "production".
        let (ops_tx, ops_rx) = crossbeam_channel::unbounded::<Vec<Op>>();
        // Side channel of per-batch send stamps + devtools-origin flags (see
        // `host::FlushInfo`).
        let (flush_tx, flush_rx) = crossbeam_channel::unbounded();
        let (emit_tx, emit_rx) = crossbeam_channel::unbounded::<ReactMessage>();
        let (request_tx, request_rx) = crossbeam_channel::unbounded::<RawRequest>();
        let (anim_tx, anim_rx) = crossbeam_channel::unbounded::<AnimationCommand>();
        let (synced_tx, synced_rx) = crossbeam_channel::unbounded::<u64>();

        // Spawn/install the target's JS host: native runs an embedded JS engine on
        // a dedicated thread (fed from disk, with hot reload); web runs React in the
        // browser's own engine. The host owns the Bevy->JS transport and returns the
        // sender every outbound producer writes to. It starts before `setup` builds
        // the root, so the first ops simply queue until then.
        // The feature registry (`crate::ext`): in-crate features register
        // here; feature plugins register in their own `build` in any order.
        // The handoff slot is filled with the final registry at startup
        // (`finish`, and `setup` as the headless fallback).
        app.init_resource::<crate::ext::ExtRegistry>();
        app.init_resource::<crate::ext::VirtualPointers>();
        // The core's style properties and writers, and its elements, register
        // through the same calls a feature crate uses.
        crate::style::add_core_styles(app);
        app.add_react_elements(crate::elements::CORE_ELEMENTS);
        let ext_slot = crate::ext::ExtRegistrySlot::default();
        app.insert_resource(ext_slot.clone());
        let outbound_tx = host::spawn(
            app,
            HostConfig {
                ext: ext_slot,
                bundle: self.bundle.clone(),
                hot_reload: self.hot_reload,
                #[cfg(not(target_arch = "wasm32"))]
                engine: self.engine,
            },
            HostSenders {
                ops: ops_tx,
                flush: flush_tx,
                emit: emit_tx,
                request: request_tx,
                anim: anim_tx,
                synced: synced_tx,
            },
        );
        app.insert_resource(crate::reconcile::FlushInfos(flush_rx));

        app.insert_resource(BridgeChannels {
            ops_rx: Some(ops_rx),
            outbound_tx: outbound_tx.clone(),
        })
        // A standalone outbound handle for the request dispatcher and the
        // `ReactEvents` param, available before `setup` builds `JsBridge`.
        .insert_resource(OutboundResource(outbound_tx))
        .insert_resource(EmitReceiver(emit_rx))
        .insert_resource(RequestReceiver(request_rx))
        .insert_resource(ReactUiConfig {
            default_font: self.default_font.clone(),
            named_fonts: self.named_fonts.clone(),
            #[cfg(feature = "custom_cursor")]
            custom_cursors: self.custom_cursors.clone(),
            precompile_filters: self.precompile_filters.clone(),
        })
        .init_resource::<crate::filters::WarmShaderList>()
        .add_systems(Startup, crate::filters::build_warm_shader_list)
        .init_resource::<ReactRegistry>()
        .init_resource::<ReactRequestRegistry>()
        .init_resource::<ReactEventRegistry>()
        .init_resource::<PointerCapture>()
        .init_resource::<crate::reconcile::ActiveDrag>()
        .init_resource::<crate::touch_scroll::TouchScrollState>()
        .init_resource::<OpApplyStats>()
        // Unconditional so wasm compiles; it just stays `None` there.
        .init_resource::<crate::reconcile::FrameStamp>()
        .init_resource::<crate::ui_map::AtlasLayoutCache>()
        .init_resource::<crate::scrollbar::ScrollbarTracks>()
        .init_resource::<Fonts>()
        .init_resource::<crate::cursor::CustomCursors>()
        // SVG documents (`<image src="x.svg">`): parsed once per file into a
        // resolution-independent asset, rasterized per node at laid-out size.
        .init_asset::<crate::svg::SvgDocument>()
        .register_asset_loader(crate::svg::SvgAssetLoader)
        // The offscreen render-target ("portal") registry, created before the
        // first portal can mount.
        .init_resource::<crate::render_target::RenderTargets>()
        .add_systems(Startup, crate::layer::pick3d::init_transform3d_pointer)
        .add_systems(Startup, setup)
        .add_systems(
            PreUpdate,
            (dispatch_react_messages, dispatch_react_requests),
        )
        // Scope hits around the transformed-layer remap (stale layout rects
        // for the mouse, layer-membership for the virtual pointer). Clipping
        // needs no pass of ours: bevy_ui's backend tests each node's
        // inherited `CalculatedClip` itself.
        .add_systems(
            PreUpdate,
            crate::layer::pick3d::suppress_transformed_layer_hits
                .after(bevy::picking::PickingSystems::Backend)
                .before(bevy::picking::PickingSystems::Hover),
        )
        // Refine hits on JSX `<svg>` nodes into hits on the topmost painted
        // shape under the cursor (svg::pick module docs). Last of the two
        // hit rewriters — after the transform3d suppression: suppression must
        // settle first so a refinement only ever amplifies a SURVIVING svg-node
        // hit (refining a hit that suppression then strips would leave a
        // shape hit with no live node under it).
        // The `PickRefineSet` slot is the contract's name for this position.
        .configure_sets(
            PreUpdate,
            crate::ext::PickRefineSet
                .after(bevy::picking::PickingSystems::Backend)
                .after(crate::layer::pick3d::suppress_transformed_layer_hits)
                .before(bevy::picking::PickingSystems::Hover),
        )
        // A hit on a React text run names its `<text>` block, whose
        // `focusPolicy` then decides what the hover map sees beneath it.
        .add_systems(
            PreUpdate,
            (
                crate::reconcile::fold_span_hits.in_set(crate::ext::PickRefineSet),
                // Hover and press of every pointer, off this frame's hover
                // map: current for all of `Update` without any ordering.
                crate::reconcile::sync_interactions.after(bevy::picking::PickingSystems::Hover),
            ),
        )
        .add_systems(
            Update,
            (
                apply_js_ops.in_set(ReactApplySet),
                // After the drag collector: a click belongs to the drag its
                // release just ended, and `pointerUp` goes out before `click`.
                collect_ui_events.after(collect_pointer_events),
                // Forward window-global keystrokes to React as built-in named
                // events (`onKeyDown`/`onKeyUp`). Node-independent: reads Bevy's
                // `KeyboardInput` messages directly, no reconciler state needed.
                crate::keyboard::collect_keyboard_events,
                // Emit `pointerEnter`/`pointerLeave` from `ReactInteraction`
                // transitions (same signal as hover styling), and `pointerHover`
                // from the hover map, for nodes with those handlers.
                collect_hover_events,
                collect_pointer_events.in_set(PointerCaptureSet),
                // Wheel-scroll any `overflow: scroll` node under the cursor, and
                // deliver raw wheel deltas to any `onWheel` node. Both in the same
                // set, after `collect_pointer_events`, so their
                // `PointerCapture::wheel_captured` claim survives (that system
                // *resets* it) and world systems (ordered
                // `.after(PointerCaptureSet)`) see it. (A sub-tuple: the outer
                // tuple is at Bevy's arity limit.)
                (
                    crate::scroll::apply_scroll
                        .in_set(PointerCaptureSet)
                        .after(collect_pointer_events),
                    // Touch-drag scrolling; after `collect_pointer_events` both
                    // for the capture-claim ordering and as a data edge: it
                    // reads the just-assigned `ActiveDrag` so the one touch
                    // bound to a handler-node drag is claimed as *contested*
                    // (arbitrated at the slop by pan axis; a steal is read
                    // back by `collect_pointer_events` next frame).
                    crate::touch_scroll::apply_touch_scroll
                        .in_set(PointerCaptureSet)
                        .after(collect_pointer_events),
                    crate::scroll::collect_wheel_events
                        .in_set(PointerCaptureSet)
                        .after(collect_pointer_events),
                    // Hovering a scrollbar part claims the hover channel (the
                    // widget is no React element, so a press on it would
                    // otherwise start a world grab); a thumb drag claims the
                    // pointer outright and snaps any eased scroll state. In the
                    // set, after `collect_pointer_events` so its `dragging`
                    // claim survives.
                    crate::scrollbar::bridge_scrollbar_capture
                        .in_set(PointerCaptureSet)
                        .after(collect_pointer_events),
                ),
                // Ease `ScrollPosition` toward the target the controlled write
                // (`apply_js_ops`) and the wheel (`PointerCaptureSet`) set this frame.
                // Runs after both so it eases toward the freshest target.
                crate::transition::drive_scroll_transition
                    .after(apply_js_ops)
                    .after(PointerCaptureSet),
                // Report scroll-offset changes (wheel, controlled write, or an eased
                // frame) to JS for any node with an `onScroll` handler. After the ease
                // so it sees the moved offset; after the op drain so a controlled write
                // is already seeded into the dedup map (no echo).
                collect_scroll_events
                    .after(crate::transition::drive_scroll_transition)
                    .after(PointerCaptureSet)
                    .after(apply_js_ops),
                // After the op drain so this frame's `StyleVariants` writes are
                // visible; the ordering forces a command sync point first.
                apply_interaction_styles.after(apply_js_ops),
                // Ease `transform`/`opacity`/`backgroundColor` toward the target the
                // style appliers just wrote. After `apply_interaction_styles` (and
                // thus the op drain) so the eased value lands last and a coincident
                // re-render's snap never wins.
                crate::transition::drive_transitions.after(apply_interaction_styles),
                // The cursor driver reads last frame's `ComputedNode` after
                // the op drain (freshly-stamped `NodeCursor`s visible); this
                // sub-tuple keeps the outer tuple under Bevy's arity limit.
                (
                    // Repaint svg surfaces — svg-mode `<image>`
                    // documents and JSX `<svg>` shape trees: reads last
                    // frame's `ComputedNode` after the op drain (fresh
                    // `SvgSurface`s AND the flushed queued `SvgShape`/child
                    // writes visible — the JSX dirt derivation needs them
                    // same-frame), rasters at laid-out size. Also after the
                    // animation appliers: their shape-attr stage writes driven
                    // `SvgShape` seeds, and the raster must read them the same
                    // frame or a driven animation paints one frame late
                    // (pinned by `driven_shape_attr_repaints_same_frame`).
                    // Also after `drive_transitions`: the shape
                    // transition channel writes eased `SvgShape` attrs and the
                    // raster must paint them the SAME frame (pinned by
                    // `eased_shape_attr_repaints_same_frame`).
                    crate::svg::update_svg_surfaces.in_set(crate::ext::ElementRasterSet),
                    crate::cursor::drive_cursor_icon.after(apply_js_ops),
                    // Spawn/teardown the Bevy scrollbar widget over each
                    // `overflow: scroll` container that declared a `scrollbar`
                    // style, then place its track over the container's edge. Both
                    // after the op drain (fresh `ScrollbarConfig`s visible); place
                    // after sync so the tracks exist. Bevy's `ScrollbarPlugin`
                    // (in `DefaultPlugins`) drives the thumb in `PostUpdate`.
                    crate::scrollbar::sync_scrollbars.after(apply_js_ops),
                    crate::scrollbar::position_scrollbars
                        .after(apply_js_ops)
                        .after(crate::scrollbar::sync_scrollbars),
                    // Paint each bar in its hover/pressed/base state (reads Bevy's
                    // `Hovered` + `ScrollbarDragState`). After sync so the entities exist.
                    crate::scrollbar::style_scrollbar_states
                        .after(crate::scrollbar::sync_scrollbars),
                ),
                // Bind `<portal>` nodes to their render-target textures after the
                // op drain (so a freshly-spawned portal binds the same frame), then
                // drive `Auto` resolution (here, before `camera_system` reads the
                // target size). Camera activity is decided in `PostUpdate` below.
                crate::render_target::bind_target_views.after(apply_js_ops),
                crate::render_target::drive_render_targets
                    .after(crate::render_target::bind_target_views),
            ),
        );

        // Send this frame's input to React before applying its commits, so an
        // answer that is ready by then lands in this frame. The other way
        // round, every answer waits for the next one.
        app.configure_sets(
            Update,
            (
                #[cfg(not(target_arch = "wasm32"))]
                crate::frame_sync::ReactSyncSet,
                ReactApplySet,
            )
                .chain()
                .after(PointerCaptureSet)
                .after(collect_ui_events)
                .after(collect_hover_events)
                .after(crate::keyboard::collect_keyboard_events),
        );
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(limit) = self.same_frame_commits {
            app.insert_resource(crate::frame_sync::FrameSync {
                acks: synced_rx,
                limit,
                last: 0,
            })
            .init_resource::<crate::frame_sync::ReactSyncStats>()
            .add_systems(
                Update,
                crate::frame_sync::wait_for_react.in_set(crate::frame_sync::ReactSyncSet),
            );
        }
        #[cfg(target_arch = "wasm32")]
        drop(synced_rx);

        // The built-in bindings: the built-in messages', requests', and
        // events' payload types, and the `filter` registry's built-ins (blur,
        // the color-matrix ops, …) — `AssetServer`-free, shaders load lazily
        // inside each entry's resolve.
        register_builtin_bindings(app);

        // The built-in `"resize"` event + `bevy.window.size()` request (see
        // `crate::window`). A separate `add_systems` call — the Update tuple
        // above is at Bevy's arity cap. `.after(apply_js_ops)` so the initial
        // size goes out the same frame the first batch applies.
        app.add_systems(
            Update,
            crate::window::send_resize_events.after(apply_js_ops),
        );

        // The built-in gamepad events (see `crate::gamepad`). A separate
        // `add_systems` call — the Update tuple above is at the arity cap.
        // `.after(apply_js_ops)` so the late-join announce goes out the same
        // frame the first batch applies. The `add_message` calls are idempotent
        // (`InputPlugin` registers both in real apps) and keep the collector's
        // and observers' params valid in headless `MinimalPlugins` apps.
        app.init_resource::<crate::gamepad::GamepadRegistry>();
        app.add_message::<bevy::input::gamepad::GamepadEvent>();
        app.add_message::<bevy::input::gamepad::GamepadConnectionEvent>();
        app.add_message::<bevy::input::gamepad::GamepadRumbleRequest>();
        app.add_systems(
            Update,
            crate::gamepad::collect_gamepad_events.after(apply_js_ops),
        );

        // `backgroundImage` runtime systems (see `crate::background_image`).
        // A separate `add_systems` call — the Update tuple above is at the
        // arity cap. Ordered after the op drain AND the interaction restyle
        // (both stamp `RBackgroundTexture` / insert `ImageNode`s; the explicit
        // edges also force the command syncs), so a freshly-styled node binds
        // and gets its DPI-corrected tile scale the same frame.
        app.add_systems(
            Update,
            (
                crate::background_image::bind_background_textures
                    .after(apply_js_ops)
                    .after(apply_interaction_styles),
                crate::background_image::sync_background_tile_scale
                    .after(apply_js_ops)
                    .after(apply_interaction_styles),
            ),
        );

        // `imageRendering` (see `crate::image_rendering`): binds each explicit
        // mode to the asset that renders it (variant repoint). After every
        // `ImageNode` handle writer — the op drain, the interaction restyle,
        // and the background-texture rebind — so a freshly-styled node binds
        // the same frame.
        app.insert_resource(crate::image_rendering::ImageVariants::from_app(app));
        app.add_systems(
            Update,
            crate::image_rendering::bind_image_rendering
                .after(apply_js_ops)
                .after(apply_interaction_styles)
                .after(crate::background_image::bind_background_textures),
        );

        // Layer promotion (see `crate::layer`). Main-world state registers
        // unconditionally so headless wiring tests build; the render half is
        // gated above with the rest of the render-only setup. A separate
        // `add_systems` call — the Update tuple above is at the arity cap.
        // Ordering: after the op drain (fresh props/dirty marks; the explicit
        // constraint also forces a command sync so markers are visible), and
        // before every later alpha writer this frame — the interaction
        // restyle, transitions (ordered after it), and the animation appliers
        // — so they all see the final promotion state (no cross-stage
        // ping-pong).
        app.init_resource::<crate::layer::LayerMembership>();
        app.init_resource::<crate::layer::LayersRegistry>();
        app.init_resource::<crate::layer::LayerContentDirt>();
        app.init_resource::<crate::layer::LayerRepaintState>();
        app.init_resource::<crate::layer::clip::LayerClips>();
        app.add_systems(
            Update,
            crate::layer::evaluate_layer_promotions
                .after(apply_js_ops)
                .before(apply_interaction_styles)
                .before(AnimationSet::Apply),
        );
        // Remap the window cursor into 3D-transformed layers (inverse
        // homography → virtual pointer) before input processing, like the
        // surface driver. Reads last frame's matrices — the composite quad
        // the user sees is last frame's too, so picking matches the visual.
        crate::layer::pick3d::add_pointer_driver(app);
        // Which element a press focuses (replacing what bevy's pointer focus
        // recorded for it).
        crate::reconcile::add_press_rule(app);
        // `InputFocus` → `FocusState` (the `focusStyle` overlay) and the
        // `focus`/`blur` events. After the op drain (a same-commit
        // `autofocus` and a freshly stamped `FocusState` are visible), before
        // the restyle, so the style lands in the frame the focus moved. After
        // the keyboard collector, like the DOM: the `keyDown` that takes the
        // focus away (Escape) reaches React before the `blur` it causes, so a
        // field can tell a cancel from a commit.
        app.add_systems(
            Update,
            crate::reconcile::sync_focus
                .after(apply_js_ops)
                .after(crate::keyboard::collect_keyboard_events)
                .before(apply_interaction_styles),
        );
        // Enter and Space click a focused `<button>`.
        app.add_observer(crate::reconcile::click_focused_button);
        // `InteractionSyncSet`: a feature fills the pointer state the core
        // cannot derive — an `EventLocalPos` (an SVG shape's user-space
        // cursor), or a `ReactInteraction` for an entity no picking backend
        // reports — before the restyle and the hover/drag collectors read it.
        app.configure_sets(
            Update,
            crate::ext::InteractionSyncSet
                .before(apply_interaction_styles)
                .before(collect_hover_events)
                .before(crate::reconcile::collect_pointer_events),
        );

        // `ElementRasterSet`: an element-owned texture repaints from this
        // frame's final state — after the op drain (fresh surfaces and the
        // flushed queued writes visible), the animation appliers (driven
        // seeds), and the transition drive (eased values), so nothing paints
        // a frame late (pinned by `driven_shape_attr_repaints_same_frame` /
        // `eased_shape_attr_repaints_same_frame`).
        app.configure_sets(
            Update,
            crate::ext::ElementRasterSet
                .after(apply_js_ops)
                .after(AnimationSet::Apply)
                .after(crate::transition::drive_transitions),
        );
        // `ElementOverrideSet`: an element system that overrides what this
        // frame's op drain and drivers wrote — the `<anchor>` re-seeds its
        // `Node` position and adopts the node into its layer here, so its
        // write deterministically wins (without the edges the winner would be
        // nondeterministic — a ping-pong).
        app.configure_sets(
            Update,
            crate::ext::ElementOverrideSet
                .after(apply_js_ops)
                .after(AnimationSet::Apply)
                .after(crate::transition::drive_transitions),
        );
        // Resolve each promoted root's wire `filter`, `backdropFilter`, and
        // `morphFilter` chains into packed render passes — the three
        // instances of `crate::filters::resolve_chains`. After the
        // interaction restyle — the last input writer this frame (and,
        // transitively, after the promotion evaluator, so
        // `Added<PromotedLayer>` is visible) — and before the
        // transition/animation appliers so filter-param writes land on an
        // already-resolved chain (the morph channel additionally reads its
        // resolved chain for retarget gating). Its own `add_systems` call —
        // the Update tuple above is at the arity cap.
        app.add_systems(
            Update,
            (
                crate::filters::resolve_chains::<
                    crate::filters::FilterInput,
                    crate::filters::ResolvedFilterChain,
                >,
                crate::filters::resolve_chains::<
                    crate::filters::BackdropInput,
                    crate::filters::ResolvedBackdropChain,
                >,
                crate::filters::resolve_chains::<
                    crate::filters::MorphInput,
                    crate::filters::ResolvedMorphChain,
                >,
            )
                .after(apply_interaction_styles)
                .before(crate::transition::drive_transitions)
                .before(AnimationSet::Apply),
        );
        // After bevy_ui layout so capture rects/membership are this frame's
        // geometry (extraction reads them the same frame, post-PostUpdate).
        app.add_systems(
            PostUpdate,
            (
                // `transition: { layout }`: measure this frame's pristine
                // rects, ease, and compose the FLIP delta into the animating
                // subtrees' `UiGlobalTransform`s — after layout wrote them,
                // before anything reads them (PostLayout clipping, the layer
                // geometry sync below, extraction, next frame's picking).
                crate::transition::layout::drive_layout_transitions
                    .after(bevy::ui::UiSystems::Layout)
                    .before(bevy::ui::UiSystems::PostLayout)
                    .before(crate::layer::sync_layer_geometry),
                crate::layer::sync_layer_geometry.after(bevy::ui::UiSystems::Layout),
                // Membership + geometry hashes are this frame's, and bevy_ui's
                // text systems (PostLayout) have re-shaped — turn the frame's
                // dirt into per-layer repaint decisions for extraction.
                crate::layer::resolve_layer_repaints
                    .after(crate::layer::sync_layer_geometry)
                    .after(bevy::ui::UiSystems::PostLayout),
                // Async `<image>` texture arrivals have no other write site the
                // layer cache could tap: once this frame's asset events are
                // in (`AssetChanged` reads them), before the resolver drains.
                crate::layer::watch_layer_image_assets
                    .after(bevy::asset::AssetEventSystems)
                    .before(crate::layer::resolve_layer_repaints),
                // Derives each transformed layer's composite matrix from this
                // frame's layout; pushes composite-only dirt the resolver
                // drains, so it slots between geometry sync and the resolver.
                crate::layer::transform3d::sync_transform3d_matrices
                    .after(crate::layer::sync_layer_geometry)
                    .before(crate::layer::resolve_layer_repaints),
                // Interior/quad clip maps: needs this frame's membership
                // (sync_layer_geometry) and bevy_ui's final CalculatedClip
                // (PostLayout — its clipping system writes through commands,
                // and the edge puts a sync point in between). Deliberately
                // NOT feeding resolve_layer_repaints — clip changes never
                // dirty a capture (scrolling must stay a cache hit).
                crate::layer::clip::sync_layer_clips
                    .after(crate::layer::sync_layer_geometry)
                    .after(bevy::ui::UiSystems::PostLayout),
                // Retained UI extraction: a node whose strip count changed
                // (it joined/left a layer under a clipping ancestor) is
                // flagged so bevy re-extracts it inside this frame's swap
                // window.
                crate::layer::clip::mark_reclipped_members
                    .after(crate::layer::clip::sync_layer_clips),
                // Re-clamps deferred controlled-scroll requests (a pin to the
                // bottom in the same commit that grew the content) against
                // fresh geometry.
                crate::scroll::settle_controlled_scroll.after(bevy::ui::UiSystems::Layout),
            ),
        );
        add_camera_gate_systems(app);
        // Re-stamp the svg intrinsic measure after `bevy_ui`'s
        // `update_image_content_size_system` (`UiSystems::Content`), which
        // clears the `ContentSize` of any non-`Auto` `ImageNode` that changed
        // this frame — every svg-mode prop rebuild re-inserts the `ImageNode`,
        // so without this the measure vanishes on each delta. Before `Layout`
        // so the re-stamp feeds the same frame's layout pass.
        // `MeasureStampSet` is the contract's name for this slot.
        app.configure_sets(
            PostUpdate,
            crate::ext::MeasureStampSet
                .after(bevy::ui::widget::update_image_content_size_system)
                .before(bevy::ui::UiSystems::Layout),
        );
        app.add_systems(
            PostUpdate,
            crate::svg::stamp_svg_measures.in_set(crate::ext::MeasureStampSet),
        );
        // `em` on a fontless element is the root size. `PostUpdate` so a
        // `RemSize` written by any `Update` system lands this frame; before
        // layout, which re-converts a node whose `EmSize` changed.
        app.add_systems(
            PostUpdate,
            crate::em_size::sync_em_size_to_rem.before(bevy::ui::UiSystems::Layout),
        );
        // Around bevy's own inline image box sizing: an `em`/`rem` side
        // resolves to px first (the viewport a `vw` font needs is
        // propagated by then), and an inline image with both sides given
        // holds its box while the texture loads. Bevy names no set for the
        // gap between its box sizing and the text re-shape detection, hence
        // the two functions.
        app.add_systems(
            PostUpdate,
            (
                crate::elements::inline_image::resolve_font_relative_sizes
                    .after(bevy::ui::UiSystems::Propagate)
                    .before(bevy::ui::widget::update_inline_image_boxes),
                crate::elements::inline_image::reserve_inline_image_boxes
                    .after(bevy::ui::widget::update_inline_image_boxes)
                    .before(bevy::text::detect_text_needs_rerender),
            ),
        );
        // `positionType: "fixed"` → bevy's `FixedNode`. After every `Update`
        // writer of `Node.display` and of the request marker; the edge puts a
        // sync point before layout, which re-roots the node the same frame.
        app.add_systems(
            PostUpdate,
            crate::fixed::sync_fixed_nodes.before(bevy::ui::UiSystems::Layout),
        );
        // The built-in requests and rumble messages (their payload types are
        // registered by `register_builtin_bindings`). `bevy.gamepad.getAll()`
        // is the pull companion to `gamepadConnected` for late-mounted
        // components.
        app.add_observer(crate::window::handle_window_size_request);
        app.add_observer(crate::gamepad::on_rumble);
        app.add_observer(crate::gamepad::on_stop_rumble);
        app.add_observer(crate::gamepad::handle_gamepad_get_all);

        // Frame-start stamp for the devtools frame-wait / pre-apply split
        // (native only — no usable `Instant::now` on wasm). `First`: before
        // any work the pre-apply leg should attribute.
        #[cfg(not(target_arch = "wasm32"))]
        app.add_systems(bevy::app::First, crate::reconcile::mark_frame_start);

        // `editableText` edits arrive as Bevy's `TextEditChange` trigger; an observer
        // turns real changes into its `change` event and selection moves into
        // `select`.
        app.add_observer(on_text_edit_change);
        // A `<button>`'s accessible label, from the text mounted under it.
        app.add_systems(Update, crate::elements::label_buttons.after(ReactApplySet));

        // Controlled-selection writes and the a11y value sync run after Bevy's
        // text-edit pass (`EditableTextSystems`) so they see this frame's applied
        // edits and resolve byte offsets against the current text.
        app.add_systems(
            PostUpdate,
            (apply_pending_selections, sync_editable_a11y).after(bevy::text::EditableTextSystems),
        );

        // The animations engine, its `Apply` set ordered after `apply_js_ops`
        // so per-frame animation writes win over this frame's static style.
        app.add_plugins(ReactUiAnimationsPlugin::new(anim_rx))
            .configure_sets(Update, AnimationSet::Apply.after(apply_js_ops))
            // Completion callbacks: settlements the engine reports (once per
            // token-tagged driver, not per frame) go out to JS.
            .add_systems(Update, forward_animation_settled.after(AnimationSet::Tick));

        // The devtools inspector rides along by default (see `Self::devtools`).
        // Registration is the only gate needed here: the plugin itself registers
        // nothing in `--release` builds.
        #[cfg(feature = "devtools")]
        if self.devtools.enabled {
            app.add_plugins(crate::devtools::DevtoolsPlugin::new(self.devtools.clone()));
        }
    }
}

/// Forward the animation engine's [`AnimationSettled`] messages to JS as
/// [`Outbound::AnimationFinished`], resolving each to its completion callback.
fn forward_animation_settled(
    mut settled: MessageReader<AnimationSettled>,
    outbound: Res<OutboundResource>,
) {
    for s in settled.read() {
        let _ = outbound.0.send(Outbound::AnimationFinished {
            id: s.id,
            token: s.token,
            finished: s.finished,
        });
    }
}

/// Marker for the UI root entity (reconciler node id 0 / `ROOT_ID`).
/// `pub(crate)`: devtools' reserve-space mode insets this root's margins to
/// push the app UI aside while the panel is docked.
#[derive(Component)]
pub(crate) struct UiRoot;

/// Plugin configuration read by the startup systems (`setup` and
/// `filters::build_warm_shader_list`).
#[derive(Resource)]
pub(crate) struct ReactUiConfig {
    default_font: Option<PathBuf>,
    named_fonts: Vec<(String, PathBuf)>,
    #[cfg(feature = "custom_cursor")]
    custom_cursors: Vec<(String, PathBuf, (u16, u16))>,
    pub(crate) precompile_filters: PrecompileFilters,
}

/// Fonts loaded from the plugin config, resolved to handles at startup. The
/// default backs every `<text>` run; named entries are selected per element via
/// the `fontFamily` style prop. Empty (unconfigured) → Bevy's built-in font.
#[derive(Resource, Default)]
pub struct Fonts {
    pub default: Option<Handle<Font>>,
    pub named: std::collections::HashMap<String, Handle<Font>>,
}

/// Carries the Bevy-side channel ends from `build` into `setup`.
#[derive(Resource)]
struct BridgeChannels {
    ops_rx: Option<OpReceiver>,
    outbound_tx: OutboundSender,
}

/// Receives app messages emitted by the React app (`emit(name, value)`).
#[derive(Resource)]
struct EmitReceiver(crossbeam_channel::Receiver<ReactMessage>);

/// The single consumption point for React-emitted messages. Drains the channel
/// each frame and routes every message to its registered typed payload via
/// [`ReactRegistry`], triggering it for observers. Runs in `PreUpdate` so the
/// triggers land before consumer `Update` systems run the same frame.
fn dispatch_react_messages(
    rx: Res<EmitReceiver>,
    registry: Res<ReactRegistry>,
    mut commands: Commands,
) {
    while let Ok(msg) = rx.0.try_recv() {
        registry.dispatch(msg, &mut commands);
    }
}

fn setup(
    mut commands: Commands,
    mut channels: ResMut<BridgeChannels>,
    config: Res<ReactUiConfig>,
    assets: Res<AssetServer>,
    ext_registry: Res<crate::ext::ExtRegistry>,
    ext_slot: Res<crate::ext::ExtRegistrySlot>,
) {
    // Hand the final feature registry to the decoding host (a no-op when
    // `finish` already did — `App::update`-driven harnesses never `finish`).
    ext_registry.styles().validate();
    ext_slot.fill(ext_registry.clone());
    // Load configured fonts into the `Fonts` resource before the first
    // `apply_js_ops` (Update) creates any text.
    commands.insert_resource(Fonts {
        default: config.default_font.as_ref().map(|p| assets.load(p.clone())),
        named: config
            .named_fonts
            .iter()
            .map(|(name, path)| (name.clone(), assets.load(path.clone())))
            .collect(),
    });
    // Likewise load configured custom image cursors into the registry `drive_cursor_icon`
    // resolves a `cursor` name against.
    #[cfg(feature = "custom_cursor")]
    commands.insert_resource(crate::cursor::CustomCursors(
        config
            .custom_cursors
            .iter()
            .map(|(name, path, hotspot)| {
                (
                    name.clone(),
                    CustomCursorImage {
                        handle: assets.load(path.clone()),
                        hotspot: *hotspot,
                        ..default()
                    },
                )
            })
            .collect(),
    ));

    // The root container: a full-window flex column the reconciler appends
    // top-level children into (it is reconciler node id 0). Children stack from
    // the top, horizontally centered.
    let root = commands
        .spawn((
            Node {
                // Viewport units, not `100%`: bevy_ui lays a root out as an
                // item of an implicit grid whose auto row grows to the root's
                // content, so a `100%` root with taller content would outgrow the
                // window (and nothing inside would ever scroll).
                width: Val::Vw(100.0),
                height: Val::Vh(100.0),
                flex_direction: FlexDirection::Column,
                justify_content: JustifyContent::FlexStart,
                align_items: AlignItems::Center,
                row_gap: Val::Px(16.0),
                ..default()
            },
            // Layout scaffolding only: without an explicit `Pickable` the UI
            // picking backend treats the full-window root as a blocking hit,
            // which would make hover queries (`HoverMap`) report "over UI"
            // everywhere. Element nodes opt in per-`FocusPolicy` instead.
            bevy::picking::Pickable {
                should_block_lower: false,
                ..default()
            },
            // Bevy's Tab navigation (the app's opt-in) walks the focusables
            // under tab groups: the window tree is the first.
            bevy::input_focus::tab_navigation::TabGroup::new(0),
            UiRoot,
        ))
        .id();

    let ops_rx = channels.ops_rx.take().expect("setup runs once");
    let mut bridge = JsBridge::new(ops_rx, channels.outbound_tx.clone(), root);
    bridge.ext = std::sync::Arc::new(ext_registry.clone());
    commands.insert_resource(bridge);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The guide's opt-out for bevy's legacy focus pass (`docs/guide/events/
    /// mouse.md`): the core needs nothing `ui_focus_system` writes. Fails to
    /// compile once Bevy removes the set — drop the guide's line with it.
    #[test]
    fn the_legacy_focus_pass_can_be_switched_off() {
        let mut app = App::new();
        app.configure_sets(PreUpdate, bevy::ui::UiSystems::Focus.run_if(|| false));
    }

    /// `is_captured` must cover every capture channel: a UI drag, hovering
    /// interactive UI, and a UI-consumed wheel each count as "the UI owns the
    /// pointer" for consumers that don't need finer grain.
    #[test]
    fn is_captured_covers_all_channels() {
        assert!(!PointerCapture::default().is_captured());
        assert!(
            PointerCapture {
                dragging: true,
                ..default()
            }
            .is_captured()
        );
        assert!(
            PointerCapture {
                over_ui: true,
                ..default()
            }
            .is_captured()
        );
        assert!(
            PointerCapture {
                wheel_captured: true,
                ..default()
            }
            .is_captured()
        );
    }

    /// The real plugin in a headless app, with `contradict` run on it before
    /// its schedules are built. Returns what building `Update` gave.
    fn build_update(
        contradict: impl FnOnce(&mut App),
    ) -> Result<
        Option<bevy::ecs::schedule::ScheduleBuildMetadata>,
        bevy::ecs::schedule::ScheduleBuildError,
    > {
        let dir =
            std::env::temp_dir().join(format!("bevy-react-plugin-order-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("vendor.js"), "").unwrap();
        std::fs::write(dir.join("app.js"), "").unwrap();

        let mut app = App::new();
        app.add_plugins((
            bevy::app::TaskPoolPlugin::default(),
            bevy::time::TimePlugin,
            bevy::transform::TransformPlugin,
            bevy::input::InputPlugin,
            bevy::input_focus::InputFocusPlugin,
            bevy::window::WindowPlugin::default(),
            bevy::asset::AssetPlugin::default(),
        ));
        app.add_plugins((
            (
                bevy::image::ImagePlugin::default(),
                bevy::image::TextureAtlasPlugin,
            ),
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
        app.add_plugins(ReactUiPlugin::new(dir.join("app.js")).hot_reload(false));
        contradict(&mut app);
        while app.plugins_state() == bevy::app::PluginsState::Adding {}
        app.finish();
        app.cleanup();
        app.world_mut()
            .schedule_scope(Update, |world, schedule| schedule.initialize(world))
    }

    /// Input goes to React before its commits are applied: `ReactApplySet`
    /// runs after every collector that sends input. Each ordering is checked
    /// by requiring the opposite and expecting a dependency cycle, so the
    /// check needs no timing. The control shows the schedule builds without
    /// the contradiction.
    #[test]
    fn input_is_sent_before_commits_are_applied() {
        use crate::reconcile::{collect_hover_events, collect_ui_events};
        use bevy::ecs::schedule::ScheduleBuildError;

        // Bevy keeps the cycle error's type private, so tell a cycle from the
        // other ways a schedule can fail by its message.
        fn is_cycle(
            result: Result<Option<bevy::ecs::schedule::ScheduleBuildMetadata>, ScheduleBuildError>,
        ) -> bool {
            matches!(
                &result,
                Err(ScheduleBuildError::DependencySort(_) | ScheduleBuildError::FlatDependencySort(_))
                    if format!("{:?}", result.as_ref().err()).contains("Cycle(")
            )
        }

        build_update(|_| {}).expect("the control: the schedule builds as it is");

        let contradictions: [(&str, fn(&mut App)); 4] = [
            ("PointerCaptureSet", |app| {
                app.configure_sets(Update, ReactApplySet.before(PointerCaptureSet));
            }),
            ("collect_ui_events", |app| {
                app.configure_sets(Update, ReactApplySet.before(collect_ui_events));
            }),
            ("collect_hover_events", |app| {
                app.configure_sets(Update, ReactApplySet.before(collect_hover_events));
            }),
            ("collect_keyboard_events", |app| {
                app.configure_sets(
                    Update,
                    ReactApplySet.before(crate::keyboard::collect_keyboard_events),
                );
            }),
        ];
        let unordered: Vec<_> = contradictions
            .into_iter()
            .filter(|(_, contradict)| !is_cycle(build_update(contradict)))
            .map(|(name, _)| name)
            .collect();
        assert!(
            unordered.is_empty(),
            "not ordered before ReactApplySet: {unordered:?}"
        );
    }
}
