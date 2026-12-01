//! Recorder checks: a scripted world, run frame by frame, recorded into a scene, a playback, the
//! events and the camera track.

use mlua::prelude::*;
use rbx_dom_weak::types::Variant;
use serde_json::{Map, Value as Json, json};

use super::Recorder;
use crate::{
    Engine, Options,
    lua::{self as engine_lua, globals::CallOutcome},
    scheduler,
};

/// Recordings' temporary folders take a number from this as well as the process and the clock: two tests started in one
/// tick of Windows' clock (100 ns) took the same folder and wrote each other's files into it
static TEST_DIRS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

thread_local! {
    /// The camera track (camera.json) of this thread's last recording
    static LAST_CAMERA: std::cell::RefCell<Json> = const { std::cell::RefCell::new(Json::Null) };
    /// This thread's next recording lists the whole world at every walk ([`Recorder::walk_whole`]); and how many walks of its
    /// last recording kept a subtree
    static WHOLE_WALKS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static KEPT_WALKS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// The camera track of this thread's last [`record`]
fn last_camera() -> Json {
    LAST_CAMERA.with(|camera| camera.borrow().clone())
}

/// Runs `source` in a play-mode engine for `frames` frames at 60 a second, recording; returns the
/// output directory's files as read back.
#[inline(never)]
fn record(source: &str, frames: u32) -> (Json, Json, rbx_dom_weak::WeakDom, Json) {
    let (playback, events, scene, summary, _) = record_with(source, frames, false);
    (playback, events, scene, summary)
}

/// [`record`], also returning scene.rbxm's bytes; `walk_always`: the recorder walks the world every
/// frame instead of only after something was parented.
#[inline(never)]
fn record_with(source: &str, frames: u32, walk_always: bool) -> (Json, Json, rbx_dom_weak::WeakDom, Json, Vec<u8>) {
    record_in(source, frames, walk_always, &[])
}

/// [`record_with`] in a place whose Lighting holds `own` (class, name) before the run.
#[inline(never)]
fn record_in(source: &str, frames: u32, walk_always: bool, own: &[(&str, &str)]) -> (Json, Json, rbx_dom_weak::WeakDom, Json, Vec<u8>) {
    record_options(Options { mode: "play".into(), ..Options::default() }, source, frames, walk_always, own)
}

/// [`record_in`] with the engine's options.
#[inline(never)]
fn record_options(options: Options, source: &str, frames: u32, walk_always: bool, own: &[(&str, &str)]) -> (Json, Json, rbx_dom_weak::WeakDom, Json, Vec<u8>) {
    record_prepared(options, source, frames, walk_always, |engine| {
        if own.is_empty() {
            return;
        }
        let lighting = crate::services::find_service(engine, engine.world().game, "Lighting").expect("Lighting");
        let hooks = engine.hooks.borrow();
        let mut state = engine.state.borrow_mut();
        for (class, name) in own {
            let class = engine.reflection.class_id(class).unwrap();
            let id = crate::instance::create_named(&mut state, &engine.reflection, class, name);
            crate::instance::set_parent(&mut state, &engine.reflection, &hooks, id, Some(lighting)).expect("parent");
        }
    })
}

/// [`record_options`] with `prepare` run on the started engine before the harness (a mount, say).
fn record_prepared(options: Options, source: &str, frames: u32, walk_always: bool, prepare: impl FnOnce(&Engine)) -> (Json, Json, rbx_dom_weak::WeakDom, Json, Vec<u8>) {
    let mut prepare = Some(prepare);
    record_prepared_dyn(options, source, frames, walk_always, &mut |engine| {
        if let Some(f) = prepare.take() {
            f(engine);
        }
    })
}

#[inline(never)]
fn record_prepared_dyn(options: Options, source: &str, frames: u32, walk_always: bool, prepare: &mut dyn FnMut(&Engine)) -> (Json, Json, rbx_dom_weak::WeakDom, Json, Vec<u8>) {
    let engine = Engine::new(options).expect("engine");
    let lua = Lua::new();
    engine_lua::start(&lua, &engine).expect("start");
    prepare(&engine);
    let recorder = Recorder::install(&engine, 60.0);
    if walk_always {
        recorder.walk_every_frame();
    }
    if WHOLE_WALKS.with(|whole| whole.replace(false)) {
        recorder.walk_whole();
    }
    let script = {
        let mut state = engine.state.borrow_mut();
        let class = engine.reflection.class_id("ModuleScript").unwrap();
        crate::instance::create_named(&mut state, &engine.reflection, class, "Harness")
    };
    let env = engine_lua::modules::environment(&lua, &engine, script).expect("environment");
    // (a play run's harness Context.Join and Context.Leave: record/run.rs)
    if engine.options.mode == "play" {
        env.set("Context", crate::record::run::players_context(&lua, &engine)).expect("Context");
    }
    let function = lua.load(source).set_name("=Harness").set_environment(env).into_function().expect("compile");
    let call = engine_lua::globals::call(&lua, &engine, function, LuaMultiValue::new()).expect("call");
    if let CallOutcome::Failed(message, _) = call.outcome().unwrap() {
        panic!("harness failed: {message}");
    }
    recorder.sample(&engine, 0);
    for frame in 1..=frames {
        scheduler::step(&lua, &engine, Some(1.0 / 60.0)).expect("frame");
        recorder.sample(&engine, frame);
    }
    // (a harness that fails while the frames are recorded fails the test; one still running after them records its window)
    if let CallOutcome::Failed(message, trace) = call.outcome().unwrap() {
        panic!("harness failed: {message}
{}", trace.unwrap_or_default());
    }
    let unique = TEST_DIRS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let out = std::env::temp_dir().join(format!("rur-record-test-{}-{}-{unique}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    let summary = recorder.write(&engine, &out, Map::new()).expect("write");
    KEPT_WALKS.with(|kept| kept.set(recorder.kept_walks()));
    let read = |name: &str| -> Json { serde_json::from_str(&std::fs::read_to_string(out.join(name)).unwrap()).unwrap() };
    let playback = read("playback.json");
    let events = read("events.json");
    LAST_CAMERA.with(|camera| *camera.borrow_mut() = read("camera.json"));
    let bytes = std::fs::read(out.join("scene.rbxm")).unwrap();
    let scene = rbx_binary::from_reader(bytes.as_slice()).expect("scene.rbxm");
    let _ = std::fs::remove_dir_all(&out);
    drop(lua);
    engine.teardown();
    (playback, events, scene, summary, bytes)
}

fn find<'a>(list: &'a Json, test: impl Fn(&Json) -> bool) -> Vec<&'a Json> {
    find_dyn(list, &test)
}

#[inline(never)]
fn find_dyn<'a>(list: &'a Json, test: &dyn Fn(&Json) -> bool) -> Vec<&'a Json> {
    list.as_array().map(|items| items.iter().filter(|item| test(item)).collect()).unwrap_or_default()
}

#[inline(never)]
fn instance<'a>(dom: &'a rbx_dom_weak::WeakDom, path: &[&str]) -> &'a rbx_dom_weak::Instance {
    let mut current = dom.root();
    for name in path {
        let child = current.children().iter().map(|r| dom.get_by_ref(*r).unwrap()).find(|c| c.name == *name);
        current = child.unwrap_or_else(|| panic!("no {name} in {path:?}"));
    }
    current
}

#[test]
fn a_scripted_world_plays_back() {
    let (playback, events, scene, summary) = record(
        r#"
        local TweenService = game:GetService("TweenService")
        local Folder = Instance.new("Folder")
        Folder.Name = "Effect"
        Folder.Parent = workspace
        -- in the world from the start, then moved by a tween
        local Mover = Instance.new("Part")
        Mover.Name = "Mover"
        Mover.Anchored = true
        Mover.Size = Vector3.new(2, 2, 2)
        Mover.CFrame = CFrame.new(0, 0, 0)
        Mover.Parent = Folder
        local Emitter = Instance.new("ParticleEmitter")
        Emitter.Rate = 0
        Emitter.Parent = Mover
        TweenService:Create(Mover, TweenInfo.new(0.25, Enum.EasingStyle.Linear), {CFrame = CFrame.new(0, 10, 0)}):Play()
        -- two siblings of one name
        for _ = 1, 2 do
            local Twin = Instance.new("Part")
            Twin.Name = "Twin"
            Twin.Parent = Folder
        end
        -- in the world from the start until Debris takes it
        local Shard = Instance.new("Part")
        Shard.Name = "Shard"
        Shard.Parent = Folder
        game:GetService("Debris"):AddItem(Shard, 0.3)
        task.delay(0.1, function()
            Emitter:Emit(12)
            print("emitted")
        end)
        -- appears later, with a ground decal on its face, then leaves
        task.delay(0.2, function()
            local Plate = Instance.new("Part")
            Plate.Name = "Plate"
            Plate.Transparency = 1
            Plate.Size = Vector3.new(8, 0.1, 8)
            local Gui = Instance.new("SurfaceGui")
            Gui.Face = Enum.NormalId.Top
            local Image = Instance.new("ImageLabel")
            Image.Size = UDim2.fromScale(0.5, 0.5)
            Image.Image = "rbxassetid://1"
            Image.Parent = Gui
            Gui.Parent = Plate
            local Corner = Instance.new("UICorner")
            Corner.CornerRadius = UDim.new(1, 0)
            Corner.Parent = Image
            Plate.Parent = Folder
            TweenService:Create(Image, TweenInfo.new(0.1, Enum.EasingStyle.Linear), {ImageTransparency = 1, Size = UDim2.fromScale(1, 1)}):Play()
            task.delay(0.2, function()
                Plate:Destroy()
            end)
        end)
        workspace.CurrentCamera.CFrame = CFrame.new(0, 5, 20)
        "#,
        36,
    );
    // the scene: every instance as it appeared, siblings of one name told apart
    let mover = instance(&scene, &["Effect", "Mover"]);
    assert!(matches!(mover.properties.get(&"CFrame".into()), Some(Variant::CFrame(c)) if c.position.y == 0.0));
    instance(&scene, &["Effect", "Twin"]);
    instance(&scene, &["Effect", "Twin~2"]);
    let plate = instance(&scene, &["Effect", "Plate"]);
    assert_eq!(plate.properties.get(&"Transparency".into()), Some(&Variant::Float32(1.0)), "hidden until it appears");
    let gui = instance(&scene, &["Effect", "Plate", "SurfaceGui"]);
    assert_eq!(gui.properties.get(&"Enabled".into()), Some(&Variant::Bool(false)), "hidden until it appears");
    let corner = instance(&scene, &["Effect", "Plate", "SurfaceGui", "ImageLabel", "UICorner"]);
    assert_eq!(corner.properties.get(&"CornerRadius".into()), Some(&Variant::UDim(rbx_dom_weak::types::UDim::new(1.0, 0))), "the view's value");
    assert!(scene.root().children().iter().all(|r| scene.get_by_ref(*r).unwrap().class != "Camera"), "the camera is not in the scene");

    // motion of the tweened part: keys from 0 to 0.25 s, 10 studs up at the end
    let motion = find(&playback["motion"], |m| m["target"] == "Effect.Mover");
    assert_eq!(motion.len(), 1, "{}", playback["motion"]);
    let keys = motion[0]["keys"].as_array().unwrap();
    let last = keys.last().unwrap();
    assert!((last["at"].as_f64().unwrap() - 0.25).abs() < 0.02 && (last["cframe"][1].as_f64().unwrap() - 10.0).abs() < 1e-3, "{last}");
    // the emit at its frame (a task.delay resumes at the first frame at or after it)
    let emits = find(&playback["actions"], |a| a["emit"].is_number());
    assert_eq!(emits.len(), 1);
    assert_eq!(emits[0]["target"], "Effect.Mover.ParticleEmitter");
    assert_eq!(emits[0]["emit"], 12);
    assert!((emits[0]["at"].as_f64().unwrap() - 0.1).abs() < 0.02);
    // the plate shows at 0.2 s and hides when destroyed, the GUI with it
    let plate_sets = find(&playback["actions"], |a| a["target"] == "Effect.Plate");
    assert!(plate_sets.is_empty(), "a part at Transparency 1 has nothing to show: {plate_sets:?}");
    let gui_sets = find(&playback["actions"], |a| a["target"] == "Effect.Plate.SurfaceGui");
    let enabled: Vec<(f64, bool)> = gui_sets.iter().map(|a| (a["at"].as_f64().unwrap(), a["set"]["Enabled"].as_bool().unwrap())).collect();
    assert_eq!(enabled.len(), 2, "{gui_sets:?}");
    assert!(enabled[0].1 && (enabled[0].0 - 0.2).abs() < 0.02 && !enabled[1].1 && (enabled[1].0 - 0.4).abs() < 0.03, "{enabled:?}");
    // the part Debris removes hides when it goes
    let shard: Vec<(f64, f64)> = find(&playback["actions"], |a| a["target"] == "Effect.Shard").iter().map(|a| (a["at"].as_f64().unwrap(), a["set"]["Transparency"].as_f64().unwrap())).collect();
    assert!(shard.len() == 1 && (shard[0].0 - 0.3).abs() < 0.03 && shard[0].1 == 1.0, "{shard:?}");
    // the image's tweens: UDim2 sizes and transparency keyed while they change
    let tweens = find(&playback["tweens"], |t| t["target"] == "Effect.Plate.SurfaceGui.ImageLabel");
    let size = tweens.iter().find(|t| t["property"] == "Size").expect("a Size tween");
    let size_keys = size["keys"].as_array().unwrap();
    // (the tween's first step lands in the frame the plate appears in, as in Roblox: the file holds it)
    let first = size_keys.first().unwrap()["value"][0].as_f64().unwrap();
    assert!(first > 0.5 && first < 0.7, "{size}");
    assert_eq!(size_keys.last().unwrap()["value"], serde_json::json!([1.0, 0, 1.0, 0]));
    assert!(tweens.iter().any(|t| t["property"] == "ImageTransparency"));
    // events and summary
    let output = find(&events["output"], |o| o["message"] == "emitted");
    assert_eq!(output.len(), 1);
    assert_eq!(summary["frames"], 37);
    assert!(summary["unsupported"].as_array().unwrap().is_empty(), "{summary}");
}

#[test]
fn lighting_additions_play_in_the_lighting() {
    let (playback, _, scene, _) = record(
        r#"
        local Lighting = game:GetService("Lighting")
        task.delay(0.1, function()
            local Flash = Instance.new("ColorCorrectionEffect")
            Flash.Name = "Flash"
            Flash.Brightness = 0.5
            Flash.Parent = Lighting
            Lighting.ExposureCompensation = 2
            task.delay(0.1, function()
                Flash:Destroy()
                Lighting.ExposureCompensation = 0
            end)
        end)
        "#,
        20,
    );
    instance(&scene, &["~Lighting", "Flash"]);
    let parents = find(&playback["actions"], |a| a["target"] == "~Lighting.Flash" && a["parent"].is_string());
    let moves: Vec<&str> = parents.iter().map(|a| a["parent"].as_str().unwrap()).collect();
    assert_eq!(moves, ["Lighting", "~Lighting"]);
    let exposure = find(&playback["actions"], |a| a["target"] == "Lighting" && a["set"]["ExposureCompensation"].is_number());
    let values: Vec<f64> = exposure.iter().map(|a| a["set"]["ExposureCompensation"].as_f64().unwrap()).collect();
    assert_eq!(values, [2.0, 0.0]);
}

/// The engine's Lighting before the run stands in for the place's, which the renderer's stage draws, so
/// every write of the run plays: what the harness writes before frame 0 (its setup) plays from frame 0,
/// a write of the value the engine held plays too, and a tween holds
/// the stage's value (`{"initial": true}`) until the run first changes the property. GlobalShadows and
/// ShadowSoftness play as the other Lighting properties do.
#[test]
fn lighting_writes_before_the_first_frame_play_from_it() {
    let (playback, _, _, summary) = record(
        r#"
        local Lighting = game:GetService("Lighting")
        local Held = Lighting.GlobalShadows
        Lighting.GlobalShadows = Held
        Lighting.Brightness = 0.5
        Lighting.ShadowSoftness = 0.6
        task.delay(0.1, function()
            Lighting.GlobalShadows = not Held
            Lighting.ShadowSoftness = 1
            Lighting.Brightness = 0.5
            game:GetService("TweenService"):Create(Lighting, TweenInfo.new(0.05, Enum.EasingStyle.Linear), {ExposureCompensation = 1}):Play()
        end)
        "#,
        16,
    );
    let sets = |property: &str| -> Vec<(f64, Json)> {
        find(&playback["actions"], |a| a["target"] == "Lighting" && !a["set"][property].is_null()).iter().map(|a| (a["at"].as_f64().unwrap(), a["set"][property].clone())).collect()
    };
    let shadows = sets("GlobalShadows");
    assert_eq!(shadows.len(), 2, "the held value written back, then its opposite: {shadows:?}");
    assert!(shadows[0].1.is_boolean() && shadows[1].1.is_boolean() && shadows[0].1 != shadows[1].1, "{shadows:?}");
    assert!(shadows[0].0 == 0.0 && shadows[1].0 > 0.0, "{shadows:?}");
    let brightness = sets("Brightness");
    assert_eq!(brightness.len(), 1, "a write of the value the run last wrote plays nothing: {brightness:?}");
    assert_eq!((brightness[0].0, brightness[0].1.as_f64().unwrap()), (0.0, 0.5));
    let softness: Vec<(f64, f64)> = sets("ShadowSoftness").iter().map(|(at, value)| (*at, value.as_f64().unwrap())).collect();
    assert_eq!(softness.len(), 2, "{softness:?}");
    assert_eq!(softness[0].0, 0.0);
    assert!((softness[0].1 - 0.6).abs() < 1e-5 && (softness[1].1 - 1.0).abs() < 1e-5, "{softness:?}");
    let tweens = find(&playback["tweens"], |t| t["target"] == "Lighting");
    assert_eq!(tweens.len(), 1, "{tweens:?}");
    let keys = tweens[0]["keys"].as_array().unwrap();
    assert_eq!(tweens[0]["property"], "ExposureCompensation");
    assert_eq!(keys[0]["value"], serde_json::json!({ "initial": true }), "{keys:?}");
    assert!(keys[0]["at"].as_f64().unwrap() > 0.0, "{keys:?}");
    assert_eq!(keys.last().unwrap()["value"].as_f64(), Some(1.0), "{keys:?}");
    assert!(summary["unsupported"].as_array().unwrap().is_empty(), "{summary}");
}

/// A run whose Lighting no place's stands for (a harness alone here) states it in the scene, as a place file holds a Lighting,
/// as the first frame found it: a 0.747 client's values in a place that saves no Lighting (issue 88; reflection.rs
/// `default_supplement`), with what the harness's setup wrote, and no Technology, UniqueId or HistoryId. ror drew such a
/// recording in its own default light, where a ClockTime-6.5 sun stood 42 degrees off the run's (latitude 0 against 41.7333).
/// The playback's sets play on it; a world root named Lighting gives the name up. A place's Lighting (a value, a child, an
/// attribute, or clouds in the Terrain) is ror's stage (`--lighting-from`), and the scene holds none, as before.
#[test]
fn a_run_that_no_place_lights_states_its_lighting() {
    let source = r#"
        local Lighting = game:GetService("Lighting")
        Lighting.ClockTime = 6.5
        local Root = Instance.new("Model")
        Root.Name = "Lighting"
        Root.Parent = workspace
        task.delay(0.04, function()
            Lighting.Brightness = 3
        end)
    "#;
    let (playback, _, scene, _, _) = record_with(source, 6, false);
    let roots: Vec<&rbx_dom_weak::Instance> = scene.root().children().iter().map(|r| scene.get_by_ref(*r).unwrap()).collect();
    let lightings: Vec<&&rbx_dom_weak::Instance> = roots.iter().filter(|root| root.class == "Lighting").collect();
    assert_eq!(lightings.len(), 1, "{:?}", roots.iter().map(|root| (&root.class, &root.name)).collect::<Vec<_>>());
    let lighting = lightings[0];
    assert_eq!(lighting.name, "Lighting");
    assert!(lighting.children().is_empty());
    let value = |name: &str| lighting.properties.get(&rbx_dom_weak::ustr(name)).cloned();
    let grey = Variant::Color3(rbx_dom_weak::types::Color3::new(0.5, 0.5, 0.5));
    let expected = [
        ("GeographicLatitude", Variant::Float32(41.7333)),
        ("TimeOfDay", Variant::String("06:30:00".into())),
        ("Brightness", Variant::Float32(1.0)),
        ("Ambient", grey.clone()),
        ("OutdoorAmbient", grey),
        ("EnvironmentDiffuseScale", Variant::Float32(0.0)),
        ("EnvironmentSpecularScale", Variant::Float32(0.0)),
        ("ShadowSoftness", Variant::Float32(0.5)),
        ("GlobalShadows", Variant::Bool(false)),
        ("ExposureCompensation", Variant::Float32(0.0)),
        ("LightingStyle", Variant::Enum(rbx_dom_weak::types::Enum::from_u32(0))),
        ("PrioritizeLightingQuality", Variant::Bool(true)),
    ];
    for (name, want) in expected {
        assert_eq!(value(name), Some(want), "{name}");
    }
    // (ClockTime is a view of TimeOfDay, which a place file holds: ror reads a ClockTime first, and a stale one put it at midnight)
    let mut names: Vec<&str> = lighting.properties.keys().map(|name| name.as_str()).collect();
    names.sort_unstable();
    for absent in ["Technology", "UniqueId", "HistoryId", "ClockTime", "ShadowColor"] {
        assert_eq!(value(absent), None, "{absent}: {names:?}");
    }
    assert_eq!(instance(&scene, &["Lighting~2"]).class, "Model", "a world root named Lighting gives the name up");
    // a run that writes no time holds the class default's
    let (_, _, quiet, _, _) = record_with("", 1, false);
    let quiet = instance(&quiet, &["Lighting"]);
    assert_eq!(quiet.properties.get(&rbx_dom_weak::ustr("TimeOfDay")), Some(&Variant::String("14:00:00".into())));
    assert_eq!(quiet.properties.get(&rbx_dom_weak::ustr("ClockTime")), None);
    let sets = |property: &str| -> Vec<(f64, Json)> {
        find(&playback["actions"], |a| a["target"] == "Lighting" && !a["set"][property].is_null()).iter().map(|a| (a["at"].as_f64().unwrap(), a["set"][property].clone())).collect()
    };
    assert_eq!(sets("ClockTime"), [(0.0, json!(6.5))], "the setup's write plays at frame 0 as before");
    let brightness = sets("Brightness");
    assert!(brightness.len() == 1 && brightness[0].0 > 0.0 && brightness[0].1 == json!(3.0), "{brightness:?}");

    // a place's Lighting is ror's stage
    let lighting_of = |engine: &Engine| crate::services::find_service(engine, engine.world().game, "Lighting").expect("Lighting");
    // (what a place gives, and how the engine gets it before the run)
    type Placed<'a> = (&'a str, &'a dyn Fn(&Engine));
    let placed: [Placed; 4] = [
        ("a value", &|engine: &Engine| {
            let lighting = lighting_of(engine);
            let name = engine.reflection.name_id("GeographicLatitude").unwrap();
            crate::instance::raw_set_silent(&mut engine.state.borrow_mut(), &engine.reflection, lighting, name, crate::value::Value::Number(27.13));
        }),
        ("a child", &|engine: &Engine| {
            let lighting = lighting_of(engine);
            let hooks = engine.hooks.borrow();
            let mut state = engine.state.borrow_mut();
            let sky = crate::instance::create_named(&mut state, &engine.reflection, engine.reflection.class_id("Sky").unwrap(), "Sky");
            crate::instance::set_parent(&mut state, &engine.reflection, &hooks, sky, Some(lighting)).expect("parent");
        }),
        ("an attribute", &|engine: &Engine| {
            let lighting = lighting_of(engine);
            crate::instance::set_attribute(&mut engine.state.borrow_mut(), &engine.reflection, lighting, crate::value::Str::from("Mood"), crate::value::Value::Number(1.0));
        }),
        ("the Terrain's clouds", &|engine: &Engine| {
            let terrain = crate::world::terrain(engine, engine.world().workspace).expect("Terrain");
            let mut state = engine.state.borrow_mut();
            let clouds = crate::instance::create_named(&mut state, &engine.reflection, engine.reflection.class_id("Clouds").unwrap(), "Clouds");
            state.dom.attach(clouds, terrain);
        }),
    ];
    for (what, prepare) in placed {
        let (playback, _, scene, _, _) = record_prepared(Options { mode: "play".into(), ..Options::default() }, source, 6, false, |engine| prepare(engine));
        assert!(scene.descendants().all(|instance| instance.class != "Lighting"), "{what}: the scene holds no Lighting");
        assert_eq!(instance(&scene, &["Lighting"]).class, "Model", "{what}: the world root keeps its name");
        assert!(find(&playback["actions"], |a| a["target"] == "Lighting" && a["set"]["ClockTime"] == json!(6.5)).len() == 1, "{what}: the setup's write plays");
    }
}

/// The Terrain's Clouds play on `Workspace.Terrain.Clouds` as Lighting's own properties play on
/// `Lighting`: the place's (a Studio-only placeholder, at the engine's defaults) stand in for the clouds
/// the renderer's stage draws, so every write of the run plays, its setup's at frame 0, a write of the
/// value the engine held too, and a tween holds the stage's value until it first changes the property.
/// A Clouds is never recorded as an instance, and one outside the Terrain draws nothing.
#[test]
fn terrain_cloud_writes_play_on_the_stages_clouds() {
    let run = |source: &str, place_clouds: bool| -> (Json, rbx_dom_weak::WeakDom, Json) {
        let engine = Engine::new(Options { mode: "play".into(), ..Options::default() }).expect("engine");
        let lua = Lua::new();
        engine_lua::start(&lua, &engine).expect("start");
        if place_clouds {
            let terrain = crate::world::terrain(&engine, engine.world().workspace).expect("Terrain");
            let mut state = engine.state.borrow_mut();
            let class = engine.reflection.class_id("Clouds").unwrap();
            let id = crate::instance::create_named(&mut state, &engine.reflection, class, "Clouds");
            state.dom.at_mut(id).set_flag(crate::dom::flags::STUDIO_ONLY, true);
            state.dom.attach(id, terrain);
        }
        let recorder = Recorder::install(&engine, 60.0);
        let script = {
            let mut state = engine.state.borrow_mut();
            let class = engine.reflection.class_id("ModuleScript").unwrap();
            crate::instance::create_named(&mut state, &engine.reflection, class, "Harness")
        };
        let env = engine_lua::modules::environment(&lua, &engine, script).expect("environment");
        let function = lua.load(source).set_name("=Harness").set_environment(env).into_function().expect("compile");
        let call = engine_lua::globals::call(&lua, &engine, function, LuaMultiValue::new()).expect("call");
        if let CallOutcome::Failed(message, _) = call.outcome().unwrap() {
            panic!("harness failed: {message}");
        }
        recorder.sample(&engine, 0);
        for frame in 1..=16 {
            scheduler::step(&lua, &engine, Some(1.0 / 60.0)).expect("frame");
            recorder.sample(&engine, frame);
        }
        if let CallOutcome::Failed(message, _) = call.outcome().unwrap() {
            panic!("harness failed: {message}");
        }
        let out = std::env::temp_dir().join(format!("rur-record-test-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let summary = recorder.write(&engine, &out, Map::new()).expect("write");
        let playback: Json = serde_json::from_str(&std::fs::read_to_string(out.join("playback.json")).unwrap()).unwrap();
        let scene = rbx_binary::from_reader(std::fs::read(out.join("scene.rbxm")).unwrap().as_slice()).expect("scene.rbxm");
        let _ = std::fs::remove_dir_all(&out);
        drop(lua);
        engine.teardown();
        (playback, scene, summary)
    };
    let sets = |playback: &Json, property: &str| -> Vec<(f64, Json)> {
        find(&playback["actions"], |a| a["target"] == "Workspace.Terrain.Clouds" && !a["set"][property].is_null()).iter().map(|a| (a["at"].as_f64().unwrap(), a["set"][property].clone())).collect()
    };
    let (playback, scene, summary) = run(
        r#"
        local Clouds = workspace.Terrain:FindFirstChildOfClass("Clouds")
        local Held = Clouds.Enabled
        Clouds.Enabled = Held
        Clouds.Color = Color3.fromRGB(70, 74, 88)
        Clouds.Cover = 0.95
        local Stray = Instance.new("Clouds")
        Stray.Parent = workspace
        Stray.Cover = 0.1
        task.delay(0.1, function()
            Clouds.Cover = 0.95
            game:GetService("TweenService"):Create(Clouds, TweenInfo.new(0.05, Enum.EasingStyle.Linear), {Density = 0.2}):Play()
        end)
        "#,
        true,
    );
    let enabled = sets(&playback, "Enabled");
    assert_eq!(enabled, vec![(0.0, Json::Bool(true))], "the held value written back plays at frame 0");
    let color = sets(&playback, "Color");
    assert_eq!(color.len(), 1, "{color:?}");
    let rgb: Vec<f64> = color[0].1.as_array().unwrap().iter().map(|v| v.as_f64().unwrap()).collect();
    assert!(color[0].0 == 0.0 && (rgb[0] - 70.0 / 255.0).abs() < 1e-4 && (rgb[2] - 88.0 / 255.0).abs() < 1e-4, "{color:?}");
    let cover = sets(&playback, "Cover");
    assert_eq!(cover.len(), 1, "a write of the value the run last wrote plays nothing: {cover:?}");
    assert!(cover[0].0 == 0.0 && (cover[0].1.as_f64().unwrap() - 0.95).abs() < 1e-5, "{cover:?}");
    let tweens = find(&playback["tweens"], |t| t["target"] == "Workspace.Terrain.Clouds");
    assert_eq!(tweens.len(), 1, "{tweens:?}");
    assert_eq!(tweens[0]["property"], "Density");
    let keys = tweens[0]["keys"].as_array().unwrap();
    assert_eq!(keys[0]["value"], serde_json::json!({ "initial": true }), "{keys:?}");
    assert!(keys[0]["at"].as_f64().unwrap() > 0.0, "{keys:?}");
    assert!((keys.last().unwrap()["value"].as_f64().unwrap() - 0.2).abs() < 1e-5, "{keys:?}");
    // (but the local player's DisplayName, set at frame 0)
    assert!(find(&playback["actions"], |a| a["target"] != "Workspace.Terrain.Clouds" && a["target"] != "~Players.Player").is_empty(), "the stray Clouds plays nothing: {}", playback["actions"]);
    assert!(scene.descendants().all(|instance| instance.class != "Clouds"), "no Clouds is recorded as an instance");
    assert!(summary["unsupported"].as_array().unwrap().is_empty(), "{summary}");

    // clouds the run makes in the Terrain are the Terrain's too
    let (playback, scene, _) = run(
        r#"
        local Clouds = Instance.new("Clouds")
        Clouds.Cover = 0.3
        Clouds.Parent = workspace.Terrain
        "#,
        false,
    );
    let cover = sets(&playback, "Cover");
    assert!(cover.len() == 1 && cover[0].0 == 0.0 && (cover[0].1.as_f64().unwrap() - 0.3).abs() < 1e-5, "{cover:?}");
    assert!(scene.descendants().all(|instance| instance.class != "Clouds"), "no Clouds is recorded as an instance");
}

/// A Glass part still draws at Transparency 1 when a Highlight is under it (ror's notes, glass-quirks),
/// so one that appears later and is destroyed leaves the world before and after instead of turning
/// Transparency 1: the house's distortion bubbles (a disabled Highlight under each) otherwise hung on
/// at their last size, hiding the windows, particles and GUIs behind them for the rest of the run.
#[test]
fn glass_parts_leave_the_world_while_they_are_gone() {
    let (playback, _, scene, _) = record(
        r#"
        local Folder = Instance.new("Folder")
        Folder.Name = "Effect"
        Folder.Parent = workspace
        task.delay(0.1, function()
            local Bubble = Instance.new("Part")
            Bubble.Name = "Bubble"
            Bubble.Shape = Enum.PartType.Ball
            Bubble.Material = Enum.Material.Glass
            Bubble.Transparency = 3
            local Highlight = Instance.new("Highlight")
            Highlight.Enabled = false
            Highlight.Parent = Bubble
            Bubble.Parent = Folder
            local Pane = Instance.new("Part")
            Pane.Name = "Pane"
            Pane.Parent = Folder
            task.delay(0.1, function()
                Bubble:Destroy()
                Pane:Destroy()
            end)
        end)
        "#,
        20,
    );
    let bubble = instance(&scene, &["Effect", "Bubble"]);
    assert_eq!(bubble.properties.get(&"Transparency".into()), Some(&Variant::Float32(3.0)), "the file keeps its own transparency");
    let moves: Vec<(f64, String)> = find(&playback["actions"], |a| a["target"] == "Effect.Bubble" && a["parent"].is_string())
        .iter()
        .map(|a| (a["at"].as_f64().unwrap(), a["parent"].as_str().unwrap().to_string()))
        .collect();
    assert_eq!(moves.len(), 3, "out at the start, in when it appears, out when destroyed: {moves:?}");
    assert!(moves[0].0 == 0.0 && moves[0].1.is_empty(), "{moves:?}");
    assert!((moves[1].0 - 0.1).abs() < 0.02 && moves[1].1 == "Effect", "{moves:?}");
    assert!((moves[2].0 - 0.2).abs() < 0.03 && moves[2].1.is_empty(), "{moves:?}");
    let hides = find(&playback["actions"], |a| a["target"] == "Effect.Bubble" && a["set"]["Transparency"].is_number());
    assert!(hides.is_empty(), "Glass is not hidden by Transparency: {hides:?}");
    // a part of another material still hides by Transparency 1
    let pane: Vec<f64> = find(&playback["actions"], |a| a["target"] == "Effect.Pane" && a["set"]["Transparency"].is_number())
        .iter()
        .map(|a| a["set"]["Transparency"].as_f64().unwrap())
        .collect();
    assert_eq!(pane, [0.0, 1.0]);
}

/// A post effect in the camera draws as one in Lighting (measured in Studio), so it plays there:
/// an effect can light its impact with a BloomEffect in workspace.CurrentCamera. The camera's
/// other children stay roots of the scene.
#[test]
fn camera_post_effects_play_in_the_lighting() {
    let (playback, _, scene, _) = record(
        r#"
        local Camera = workspace.CurrentCamera
        local Bloom = Instance.new("BloomEffect")
        Bloom.Name = "ImpactBloom"
        Bloom.Enabled = false
        Bloom.Parent = Camera
        local Part = Instance.new("Part")
        Part.Name = "Near"
        Part.Parent = Camera
        task.delay(0.1, function()
            Bloom.Enabled = true
            task.delay(0.1, function()
                Bloom:Destroy()
            end)
        end)
        "#,
        20,
    );
    instance(&scene, &["~Lighting", "ImpactBloom"]);
    instance(&scene, &["Near"]);
    let parents = find(&playback["actions"], |a| a["target"] == "~Lighting.ImpactBloom" && a["parent"].is_string());
    let moves: Vec<&str> = parents.iter().map(|a| a["parent"].as_str().unwrap()).collect();
    assert_eq!(moves, ["Lighting", "~Lighting"]);
    assert_eq!(find(&playback["actions"], |a| a["target"] == "~Lighting.ImpactBloom" && a["set"]["Enabled"] == true).len(), 1);
}

/// The camera track's keys: (time, position, field of view).
fn camera_keys(track: &Json) -> Vec<(f64, [f64; 3], f64)> {
    track
        .as_array()
        .unwrap()
        .iter()
        .map(|key| {
            let cframe = key["cframe"].as_array().unwrap();
            let at = |i: usize| cframe[i].as_f64().unwrap();
            (key["at"].as_f64().unwrap(), [at(0), at(1), at(2)], key["fov"].as_f64().unwrap())
        })
        .collect()
}

/// The camera track follows the camera a client draws from: Workspace.CurrentCamera after the render step, wherever it is. A
/// script's switch to another camera, a camera with no parent made current (drawn that frame; the simulation step puts the
/// engine's new Camera in its place the next), measured on a rendered 0.747 client.
#[test]
fn the_camera_track_follows_the_current_camera() {
    record(
        r#"
        local Start = workspace.CurrentCamera
        Start.CameraType = Enum.CameraType.Scriptable
        Start.CFrame = CFrame.new(0, 5, 20)
        local Other = Instance.new("Camera")
        Other.CFrame = CFrame.new(100, 5, 0)
        Other.FieldOfView = 40
        Other.Parent = workspace
        task.delay(0.05, function()
            workspace.CurrentCamera = Other
        end)
        task.delay(0.1, function()
            local Loose = Instance.new("Camera")
            Loose.CFrame = CFrame.new(-50, 5, 0)
            workspace.CurrentCamera = Loose
        end)
        "#,
        12,
    );
    let keys = camera_keys(&last_camera());
    let at: Vec<f64> = keys.iter().map(|key| (key.0 * 60.0).round()).collect();
    let positions: Vec<[f64; 3]> = keys.iter().map(|key| key.1).collect();
    let fovs: Vec<f64> = keys.iter().map(|key| key.2).collect();
    assert_eq!(positions, [[0.0, 5.0, 20.0], [100.0, 5.0, 0.0], [-50.0, 5.0, 0.0], [0.0, 20.0, 20.0]], "{keys:?}");
    assert_eq!(fovs, [70.0, 40.0, 70.0, 70.0], "{keys:?}");
    assert_eq!(at, [0.0, 3.0, 6.0, 7.0], "the switch's frame, the loose camera's, the engine's camera the frame after: {keys:?}");
}

/// What a client draws of cameras (a rendered 0.747 client): the children of any Camera in the Workspace (current or not, in a
/// folder too), none of a camera out of it, the CurrentCamera's post effects wherever it is, no other camera's; with no
/// CurrentCamera at the render step, the frame is drawn from a new Camera's view.
#[test]
fn what_a_client_draws_of_cameras_is_recorded() {
    let (_, _, scene, _) = record(
        r#"
        local Rig = Instance.new("Folder")
        Rig.Name = "Rig"
        Rig.Parent = workspace
        local Side = Instance.new("Camera")
        Side.Name = "Side"
        Side.Parent = Rig
        local Held = Instance.new("Part")
        Held.Name = "Held"
        Held.Anchored = true
        Held.Parent = Side
        local SideGrade = Instance.new("ColorCorrectionEffect")
        SideGrade.Name = "SideGrade"
        SideGrade.Parent = Side
        local Loose = Instance.new("Camera")
        Loose.CFrame = CFrame.new(0, 50, 0)
        local Away = Instance.new("Part")
        Away.Name = "Away"
        Away.Parent = Loose
        local Grade = Instance.new("ColorCorrectionEffect")
        Grade.Name = "Grade"
        Grade.Parent = Loose
        local Mode = "loose"
        game:GetService("RunService").RenderStepped:Connect(function()
            workspace.CurrentCamera = if Mode == "loose" then Loose else nil
        end)
        task.delay(0.1, function()
            Mode = "nil"
        end)
        "#,
        12,
    );
    instance(&scene, &["Rig"]);
    instance(&scene, &["Held"]);
    instance(&scene, &["~Lighting", "Grade"]);
    let names: Vec<String> = scene.descendants().map(|instance| instance.name.clone()).collect();
    for absent in ["Away", "SideGrade", "Side", "Loose"] {
        assert!(!names.iter().any(|name| name == absent), "{absent} is not drawn: {names:?}");
    }
    let keys = camera_keys(&last_camera());
    let positions: Vec<[f64; 3]> = keys.iter().map(|key| key.1).collect();
    assert_eq!(positions.last(), Some(&[0.0, 20.0, 20.0]), "no CurrentCamera: a new Camera's view: {keys:?}");
    assert!(positions.contains(&[0.0, 50.0, 0.0]), "the loose camera while it is current: {keys:?}");
}

/// The place's own look parked by the run (as a cutscene parks the map's look) takes ror's
/// stage of its class out of Lighting and back with it; one the run made and parked before a frame
/// showed it does too, and is recorded itself when it comes.
#[test]
fn the_places_own_look_leaves_with_the_run() {
    let (playback, _, scene, _, _) = record_in(
        r#"
        local Lighting = game:GetService("Lighting")
        local Grading = Lighting:FindFirstChild("Grading")
        local Sky = Lighting:FindFirstChild("Sky")
        local Template = Instance.new("BloomEffect")
        Template.Name = "MapBloom"
        Template.Parent = Lighting
        Template.Parent = nil
        task.delay(0.1, function()
            Grading.Parent = nil
            Sky.Parent = nil
            local Own = Instance.new("ColorCorrectionEffect")
            Own.Name = "Cutscene"
            Own.Parent = Lighting
            task.delay(0.1, function()
                Grading.Parent = Lighting
                Template.Parent = Lighting
            end)
        end)
        "#,
        20,
        false,
        &[("ColorCorrectionEffect", "Grading"), ("Sky", "Sky"), ("Atmosphere", "Air")],
    );
    let stage: Vec<(String, String, f64)> = find(&playback["actions"], |a| a["target"] == "Lighting" && a["class"].is_string())
        .iter()
        .map(|a| (a["class"].as_str().unwrap().to_string(), a["parent"].as_str().unwrap().to_string(), a["at"].as_f64().unwrap()))
        .collect();
    let stage: Vec<(&str, &str, bool)> = stage.iter().map(|(class, parent, at)| (class.as_str(), parent.as_str(), *at > 0.15)).collect();
    assert_eq!(stage, [("BloomEffect", "", false), ("ColorCorrectionEffect", "", false), ("Sky", "", false), ("ColorCorrectionEffect", "Lighting", true)]);
    instance(&scene, &["~Lighting", "Cutscene"]);
    instance(&scene, &["~Lighting", "MapBloom"]);
}

/// A part that stays put under a moving part is pinned with a still track, but an attachment or a
/// bone under it is not: ror carries it with its part (pinned bones left a skinned blade
/// and cloth rigs at a walking character's spawn).
#[test]
fn bones_and_attachments_go_with_their_part() {
    let (playback, _, _, _) = record(
        r#"
        local Model = Instance.new("Model")
        Model.Name = "Rig"
        local Root = Instance.new("Part")
        Root.Name = "Root"
        Root.Anchored = true
        Root.Parent = Model
        local Blade = Instance.new("Part")
        Blade.Name = "Blade"
        Blade.Parent = Root
        local Bone = Instance.new("Bone")
        Bone.Name = "Bone"
        Bone.Position = Vector3.new(0, 1, 0)
        Bone.Parent = Blade
        local Tip = Instance.new("Bone")
        Tip.Name = "Tip"
        Tip.Position = Vector3.new(0, 1, 0)
        Tip.Parent = Bone
        local Grip = Instance.new("Attachment")
        Grip.Name = "Grip"
        Grip.Parent = Blade
        Model.Parent = workspace
        task.delay(0.05, function()
            for Step = 1, 5 do
                Root.CFrame = CFrame.new(Step, 0, 0)
                task.wait()
            end
        end)
        "#,
        20,
    );
    let tracked = |target: &str| !find(&playback["motion"], |m| m["target"] == target).is_empty();
    assert!(tracked("Rig.Root"), "the root's motion: {}", playback["motion"]);
    assert!(tracked("Rig.Root.Blade"), "a part under a moving part keeps its still track");
    for target in ["Rig.Root.Blade.Bone", "Rig.Root.Blade.Bone.Tip", "Rig.Root.Blade.Grip"] {
        assert!(!tracked(target), "{target} was pinned where it appeared: {}", playback["motion"]);
    }
}

/// A bone is drawn where its Transform puts it (TransformedWorldCFrame), as an Animator's pose
/// moves skinned meshes: one posed before it appears and one posed every frame after, while the
/// bone under it is carried by its parent bone.
#[test]
fn bones_are_recorded_with_their_transform() {
    let (playback, _, _, _) = record(
        r#"
        local Model = Instance.new("Model")
        Model.Name = "Rig"
        local Root = Instance.new("Part")
        Root.Name = "Root"
        Root.Anchored = true
        Root.CFrame = CFrame.new(10, 0, 0)
        Root.Parent = Model
        local Posed = Instance.new("Bone")
        Posed.Name = "Posed"
        Posed.Position = Vector3.new(0, 1, 0)
        Posed.Transform = CFrame.new(0, 0, 3)
        Posed.Parent = Root
        local Arm = Instance.new("Bone")
        Arm.Name = "Arm"
        Arm.Position = Vector3.new(0, 2, 0)
        Arm.Parent = Root
        local Hand = Instance.new("Bone")
        Hand.Name = "Hand"
        Hand.Position = Vector3.new(0, 1, 0)
        Hand.Parent = Arm
        Model.Parent = workspace
        task.delay(0.05, function()
            for Step = 1, 5 do
                Arm.Transform = CFrame.new(Step, 0, 0)
                task.wait()
            end
        end)
        "#,
        20,
    );
    let keys = |target: &str| find(&playback["motion"], |m| m["target"] == target).first().map(|m| m["keys"].clone()).unwrap_or(Json::Null);
    let position = |key: &Json| [0, 1, 2].map(|i| key["cframe"][i].as_f64().unwrap());
    let posed = keys("Rig.Root.Posed");
    assert!(posed.is_array(), "the pose it appeared in was not recorded: {}", playback["motion"]);
    assert_eq!(position(&posed[0]), [10.0, 1.0, 3.0], "the pose it appeared in: {posed}");
    let arm = keys("Rig.Root.Arm");
    let last = arm.as_array().and_then(|keys| keys.last()).unwrap_or_else(|| panic!("the arm's Transform was not recorded: {}", playback["motion"]));
    assert_eq!(position(last), [15.0, 2.0, 0.0], "{arm}");
    assert!(keys("Rig.Root.Arm.Hand").is_null(), "the hand goes with its parent bone: {}", playback["motion"]);
}

/// A bone whose own track starts late rode its part until then: its track has those frames, not a
/// hold at its first sample while the part walks away.
#[test]
fn a_bone_whose_track_starts_late_rode_its_part_until_then() {
    let (playback, _, _, _) = record(
        r#"
        local Model = Instance.new("Model")
        Model.Name = "Rig"
        local Root = Instance.new("Part")
        Root.Name = "Root"
        Root.Anchored = true
        Root.CFrame = CFrame.new(0, 0, 0)
        Root.Parent = Model
        local Blade = Instance.new("Bone")
        Blade.Name = "Blade"
        Blade.Position = Vector3.new(0, 1, 0)
        Blade.Parent = Root
        Model.Parent = workspace
        task.spawn(function()
            for Step = 1, 18 do
                task.wait()
                Root.CFrame = CFrame.new(Step, 0, 0)
                if Step >= 12 then
                    Blade.Transform = CFrame.new(0, 0, Step - 11)
                end
            end
        end)
        "#,
        24,
    );
    let keys = find(&playback["motion"], |m| m["target"] == "Rig.Root.Blade").first().map(|m| m["keys"].clone()).unwrap_or(Json::Null);
    let keys = keys.as_array().unwrap_or_else(|| panic!("the blade has no track: {}", playback["motion"]));
    // (keys a straight line reproduces are dropped: the playback interpolates)
    let at = |time: f64| {
        let position = |key: &Json| [0, 1, 2].map(|i| key["cframe"][i].as_f64().unwrap());
        let time_of = |key: &Json| key["at"].as_f64().unwrap();
        let after = keys.iter().position(|key| time_of(key) > time).unwrap_or(keys.len());
        if after == 0 {
            return position(&keys[0]);
        }
        if after == keys.len() {
            return position(&keys[keys.len() - 1]);
        }
        let (a, b) = (&keys[after - 1], &keys[after]);
        let alpha = (time - time_of(a)) / (time_of(b) - time_of(a));
        let (pa, pb) = (position(a), position(b));
        [0, 1, 2].map(|i| pa[i] + (pb[i] - pa[i]) * alpha)
    };
    let first = keys[0]["at"].as_f64().unwrap();
    assert!(first <= 1.5 / 60.0, "the track starts where the blade appeared, not where its Transform was first set: {keys:?}");
    let early = at(6.0 / 60.0);
    assert!(early[0] > 3.0 && early[0] < 7.0 && (early[1] - 1.0).abs() < 1e-4 && early[2].abs() < 1e-4, "the blade rode its part before its own track: {early:?} {keys:?}");
    let last = at(1.0);
    assert_eq!(last, [18.0, 1.0, 7.0], "{keys:?}");
}

/// `ree run` prints the same bytes whether its output lines are kept or written to a temporary file
/// as they come (the command line's run: a write trace's ~600k lines are not kept in memory).
#[test]
fn a_spooled_run_prints_what_a_kept_one_prints() {
    let root = std::env::temp_dir().join(format!("ree-spool-test-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    std::fs::create_dir_all(root.join("none")).unwrap();
    let harness = root.join("Lines.luau");
    std::fs::write(
        &harness,
        "return function(Context)\n\
         print('plain', 1.5, nil, Context.Scenario)\n\
         print('quote \\\" backslash \\\\ tab \\t newline \\n unicode \u{e9} \u{2713} \u{1F600} nul \\0 end')\n\
         warn('a warning')\n\
         task.spawn(function() error('raised in a thread') end)\n\
         for Index = 1, 3000 do print('line', Index, string.rep('x', Index % 97)) end\n\
         task.wait(0.05)\n\
         print('after a wait')\n\
         end",
    )
    .unwrap();
    let args: Vec<String> = ["--harness", &harness.to_string_lossy(), "--roots", &root.join("none").to_string_lossy(), "--seconds", "0.1", "--context", r#"{"Scenario":"spool"}"#]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let parsed = super::run::parse(&args, false).expect("arguments");
    let host = crate::launch::Host::default();
    let print = |spool: bool| {
        let (done, emulator) = super::run::execute_with(&parsed, &host, false, spool).expect("run");
        assert_eq!(done.output.is_some(), spool, "spooled: {spool}");
        assert!(done.line.contains("3005 output lines; 1 errors"), "{}", done.line);
        let mut bytes = Vec::new();
        done.print(&mut bytes).expect("printed");
        drop(emulator);
        String::from_utf8(bytes).expect("UTF-8")
    };
    let (kept, spooled) = (print(false), print(true));
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(kept, spooled);
    let summary: Json = serde_json::from_str(&kept).expect("one line of JSON");
    let output = summary["output"].as_array().expect("output");
    assert_eq!((output.len(), summary["errors"].as_u64()), (3005, Some(1)));
    assert!(output.iter().any(|line| line["kind"] == "error" && line["trace"].is_string()), "{kept:.2000}");
    assert!(output[1]["message"].as_str().unwrap().contains("\u{1F600}"), "{}", output[1]);
    assert!(kept.ends_with("}\n") && kept.matches('\n').count() == 1);
}

/// `ree record --timing-check` probes faster and slower clients: a script whose look turns on a threshold of os.clock within
/// a frame hinges under the probe on the far side of it, whichever direction that is (the check before probed only a clock
/// twice as slow, so a threshold a faster client misses, or one only a phone crosses, read "no change"), and the work each
/// frame did is compared too
#[test]
fn a_timing_check_probes_faster_and_slower_clients() {
    let root = std::env::temp_dir().join(format!("ree-record-probes-test-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    std::fs::create_dir_all(root.join("none")).unwrap();
    // (the harnesses apart from the recordings: a harness's folder is mounted, and a recording's scene.rbxm in it with it)
    std::fs::create_dir_all(root.join("harness")).unwrap();
    let host = crate::launch::Host::default();
    let record = |harness: &str, name: &str, timing: bool| {
        let path = root.join("harness").join(format!("{name}.luau"));
        std::fs::write(&path, harness).unwrap();
        let out = root.join(name);
        let mut args: Vec<String> = ["--harness", &path.to_string_lossy(), "--out", &out.to_string_lossy(), "--roots", &root.join("none").to_string_lossy(), "--seconds", "0.1", "--fps", "60"].iter().map(|s| s.to_string()).collect();
        if timing {
            args.push("--timing-check".into());
        }
        let parsed = super::run::parse(&args, true).expect("arguments");
        let (done, emulator) = super::run::execute_with(&parsed, &host, true, false).expect("record");
        drop(emulator);
        (done, out)
    };
    // how long the work reads on os.clock as modelled (the work clock's prices, whatever they are)
    let work = "local Start = os.clock() local X = 0 for I = 1, 20000 do X += I % 7 end local Elapsed = os.clock() - Start";
    // (in a frame: work before the first frame, a harness's build, is not charged)
    let (_, out) = record(&format!("return function(Context) task.wait() {work} print(string.format('%.9f', Elapsed)) end"), "measure", false);
    let events: Json = serde_json::from_str(&std::fs::read_to_string(out.join("events.json")).unwrap()).unwrap();
    let modelled: f64 = events["output"].as_array().unwrap().iter().find_map(|line| line["message"].as_str()?.parse().ok()).expect("the elapsed time printed");
    assert!(modelled > 0.0, "the loop moves os.clock");
    // a threshold at 1.5x the modelled work: only a slower client crosses it; at 0.9x: only a faster one falls short
    let threshold = |name: &str, factor: f64| {
        let harness = format!(
            "return function(Context) local Part = Instance.new('Part') Part.Anchored = true Part.Parent = workspace task.wait() {work} Part.Transparency = if Elapsed > {:.12} then 0.5 else 0 task.wait() end",
            modelled * factor
        );
        record(&harness, name, true).0
    };
    let slower = threshold("slower", 1.5);
    let faster = threshold("faster", 0.9);
    let _ = std::fs::remove_dir_all(&root);
    let probes = |done: &super::run::Done| -> Vec<(f64, bool)> { done.summary["timing"]["probes"].as_array().unwrap().iter().map(|probe| (probe["factor"].as_f64().unwrap(), probe["hinges"] == true)).collect() };
    // Current calibration: inverse fidelity endpoints (1/1.35, 1/0.63), then the slowest phone (4.16/0.63).
    assert_eq!(probes(&slower).iter().map(|probe| probe.0).collect::<Vec<_>>(), vec![0.741, 1.587, 6.603]);
    assert_eq!(probes(&slower).iter().map(|probe| probe.1).collect::<Vec<_>>(), vec![false, true, true], "{}", slower.summary["timing"]);
    assert_eq!(probes(&faster).iter().map(|probe| probe.1).collect::<Vec<_>>(), vec![true, false, false], "{}", faster.summary["timing"]);
    assert!(faster.line.contains("hinges on sub-frame timing under 0.74x (the fastest desktop client)") && faster.line.contains("no change at 1.59x, 6.6x"), "{}", faster.line);
    assert_eq!(slower.summary["timing"]["range"]["factors"], serde_json::json!([0.741, 6.603]));
    assert_eq!(faster.summary["timing"]["first"]["list"], "actions");
}

/// `ree record --timing-check`: a recording whose script budgets its work on os.clock within a frame hinges on sub-frame
/// timing (a probe recording with the in-frame clock moved differs, from the first changed key, in what it draws and in the
/// work its frames do), one that does not reads no change; the verdict is in the summary and timing.json, and the probes'
/// files are gone.
#[test]
fn a_timing_check_says_whether_a_recording_hinges_on_sub_frame_timing() {
    let root = std::env::temp_dir().join(format!("ree-record-timing-test-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    std::fs::create_dir_all(root.join("none")).unwrap();
    // (the harnesses apart from the recordings: a harness's folder is mounted, and a recording's scene.rbxm in it with it)
    std::fs::create_dir_all(root.join("harness")).unwrap();
    let write = |name: &str, body: &str| {
        let path = root.join("harness").join(name);
        std::fs::write(&path, body).unwrap();
        path
    };
    let steady = write(
        "Steady.luau",
        "return function(Context)\n\
         local Part = Instance.new('Part') Part.Anchored = true Part.Parent = workspace\n\
         game:GetService('TweenService'):Create(Part, TweenInfo.new(0.2), {Transparency = 0.5}):Play()\n\
         task.wait(0.25)\n\
         end",
    );
    let budgeted = write(
        "Budgeted.luau",
        "return function(Context)\n\
         local Part = Instance.new('Part') Part.Anchored = true Part.Parent = workspace\n\
         local Steps = 0\n\
         for _ = 1, 10 do\n\
         local Start = os.clock()\n\
         repeat for _ = 1, 200 do local _ = Part.Position end Steps += 1 until os.clock() - Start > 0.0005 or Steps % 50 == 0\n\
         Part.Position = Vector3.new(Steps, 0, 0)\n\
         task.wait()\n\
         end\n\
         end",
    );
    let host = crate::launch::Host::default();
    let check = |harness: &std::path::Path, name: &str| {
        let out = root.join(name);
        let args: Vec<String> = ["--harness", &harness.to_string_lossy(), "--out", &out.to_string_lossy(), "--roots", &root.join("none").to_string_lossy(), "--seconds", "0.3", "--fps", "60", "--timing-check"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let parsed = super::run::parse(&args, true).expect("arguments");
        let (done, emulator) = super::run::execute_with(&parsed, &host, true, false).expect("record");
        drop(emulator);
        let written: Json = serde_json::from_str(&std::fs::read_to_string(out.join("timing.json")).unwrap()).unwrap();
        assert_eq!(written, done.summary["timing"]);
        assert!((0..3).all(|index| !out.join(format!("timing-check-{index}")).exists()), "the probes' files are removed");
        done
    };
    let steady = check(&steady, "steady");
    assert_eq!(steady.summary["timing"]["hinges"], Json::Bool(false), "{}", steady.summary["timing"]);
    assert!(steady.line.contains("sub-frame timing: no change (tested 0.74x to 6.6x the modelled clock"), "{}", steady.line);
    let budgeted = check(&budgeted, "budgeted");
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(budgeted.summary["timing"]["hinges"], Json::Bool(true), "{}", budgeted.summary["timing"]);
    assert_eq!(budgeted.summary["timing"]["first"]["what"], "Part");
    assert!(budgeted.line.contains("hinges on sub-frame timing under"), "{}", budgeted.line);
    // (the steps a frame does under the budget: its work moved too)
    let probes = budgeted.summary["timing"]["probes"].as_array().unwrap();
    assert!(probes.iter().any(|probe| probe["differing"]["frame work"].as_u64().unwrap_or(0) > 0), "{}", budgeted.summary["timing"]);
}

/// `ree record` writes the same files whether its output lines are kept or written to a temporary file
/// as events.json holds them, as they come (the command line's recording).
#[test]
fn a_spooled_recording_writes_what_a_kept_one_writes() {
    let root = std::env::temp_dir().join(format!("ree-record-spool-test-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    std::fs::create_dir_all(root.join("none")).unwrap();
    let harness = root.join("Lines.luau");
    std::fs::write(
        &harness,
        "return function(Context)\n\
         local Part = Instance.new('Part') Part.Anchored = true Part.Parent = workspace\n\
         print('plain', 1.5, nil, Context.Scenario)\n\
         print('quote \\\" backslash \\\\ tab \\t newline \\n unicode \u{e9} \u{2713} \u{1F600} end')\n\
         warn('a warning')\n\
         task.spawn(function() error('raised in a thread') end)\n\
         for Index = 1, 2000 do print('line', Index, string.rep('x', Index % 61)) end\n\
         task.wait(0.05)\n\
         Part.Position = Vector3.new(1, 2, 3)\n\
         game:GetService('TweenService'):Create(Part, TweenInfo.new(0.05), {Transparency = 0.5}):Play()\n\
         game:GetService('RunService').Heartbeat:Connect(function(Step) Part.CFrame = Part.CFrame * CFrame.new(Step, 0, 0) end)\n\
         local Emitter = Instance.new('ParticleEmitter') Emitter.Parent = Part Emitter:Emit(3)\n\
         warn('after a wait')\n\
         end",
    )
    .unwrap();
    let host = crate::launch::Host::default();
    let record = |spool: bool| {
        let out = root.join(if spool { "spooled" } else { "kept" });
        let args: Vec<String> = ["--harness", &harness.to_string_lossy(), "--out", &out.to_string_lossy(), "--roots", &root.join("none").to_string_lossy(), "--seconds", "0.1", "--fps", "30", "--context", r#"{"Scenario":"spool"}"#]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let parsed = super::run::parse(&args, true).expect("arguments");
        let (done, emulator) = super::run::execute_with(&parsed, &host, true, spool).expect("record");
        drop(emulator);
        assert_eq!((done.summary["errors"].as_u64(), done.summary["warnings"].as_u64()), (Some(1), Some(2)), "{}", done.summary);
        ["scene.rbxm", "playback.json", "events.json", "camera.json", "summary.json"].map(|name| {
            let bytes = std::fs::read(out.join(name)).unwrap();
            if name == "summary.json" {
                let mut summary: Json = serde_json::from_slice(&bytes).unwrap();
                summary["out"] = Json::Null;
                return serde_json::to_vec_pretty(&summary).unwrap();
            }
            bytes
        })
    };
    let (kept, spooled) = (record(false), record(true));
    let _ = std::fs::remove_dir_all(&root);
    for (index, name) in ["scene.rbxm", "playback.json", "events.json", "camera.json", "summary.json"].iter().enumerate() {
        assert!(kept[index] == spooled[index], "{name} differs:\n{}\n---\n{}", String::from_utf8_lossy(&kept[index][..kept[index].len().min(800)]), String::from_utf8_lossy(&spooled[index][..spooled[index].len().min(800)]));
    }
    let events: Json = serde_json::from_slice(&kept[2]).unwrap();
    assert_eq!(events["output"].as_array().map(Vec::len), Some(2005), "{events:.400}");
    // (written piece by piece: playback.json is the compact JSON of its own value, events.json its pretty JSON)
    let playback_value: Json = serde_json::from_slice(&spooled[1]).unwrap();
    assert!(serde_json::to_vec(&playback_value).unwrap() == spooled[1], "playback.json is not its value's compact JSON");
    let events_value: Json = serde_json::from_slice(&spooled[2]).unwrap();
    assert!(serde_json::to_vec_pretty(&events_value).unwrap() == spooled[2], "events.json is not its value's pretty JSON");
    let playback: Json = serde_json::from_slice(&kept[1]).unwrap();
    for key in ["actions", "tweens", "motion", "frames"] {
        assert!(playback[key].as_array().is_some_and(|list| !list.is_empty()), "{key}: {playback:.600}");
    }
}

#[test]
fn a_harness_requires_its_own_modules() {
    let root = std::env::temp_dir().join(format!("ree-harness-test-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    let write = |relative: &str, text: &str| {
        let file = root.join(relative);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    };
    write("Beside.luau", "local Parts = require(script.Parts) return function() print(script.Name, Parts.Name, require(script.Parts.Deep).Value, require(script.Data.Kind).Value, script.Data.ClassName) end");
    write("Beside/Parts/init.luau", "return {Name = 'parts'}");
    write("Beside/Parts/Deep.luau", "return {Value = 3}");
    write("Beside/Data/Kind.luau", "return {Value = 'data'}");
    write("Packed/init.luau", "return function() print(script.Name, require(script.Helper)) end");
    write("Packed/Helper.luau", "return 'helper'");
    write("Alone.luau", "return function() print(script.Name, #script:GetChildren()) end");

    let mut lines = Vec::new();
    for harness in ["Beside.luau", "Packed/init.luau", "Alone.luau"] {
        let engine = Engine::new(Options { mode: "play".into(), ..Options::default() }).expect("engine");
        let emulator = crate::Emulator::start(engine, &crate::mount::ProjectSpec::default()).expect("emulator");
        let args = super::run::RecordArgs {
            engine: crate::launch::Args::default(),
            harness: root.join(harness).to_string_lossy().into_owned(),
            harness_text: None,
            out: None,
            seconds: 1.0 / 60.0,
            fps: 60.0,
            context: None,
            model_assets: Default::default(),
            animations: Vec::new(),
            frame_times: None,
            script_timeout: None,
            script_timeouts: None,
            max_wall_seconds: None,
            max_output_bytes: None,
            timing_check: false,
            clock_probe: None,
            latency: None,
            record_server: false,
            record_client: None,
        };
        let ran = super::run::run(&emulator.lua, &emulator.engine, &args, None).expect("run");
        assert_eq!(ran.status, "ok", "{harness}: {:?}", ran.failure);
        lines.extend(emulator.output().iter().map(|line| format!("{}: {}", line.kind, line.message)));
    }
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(lines, ["print: Beside parts 3 data Folder", "print: Packed helper", "print: Alone 0"]);
}

/// Context.ReadSource(Script) reads a script's text as an allowed Source read does, in a harness's Prepare and Run and in a
/// one-phase harness alike, whatever the harness's identity: a module's file, a Script's and a LocalScript's, a JSON module's
/// generated Luau, "" for a script with no text, and a refused JSON module's error at the harness's line; anything but a script is
/// refused. At identity 2 the harness is refused the Source property itself (a client's game script is), at `--identity 4` the
/// property reads what ReadSource reads, error for error. A stand-in made from the text loads as a module of its own, beside the
/// original. A `--context` field named ReadSource does not replace it.
#[test]
fn a_harness_reads_a_scripts_source_through_its_context() {
    let root = std::env::temp_dir().join(format!("ree-read-source-test-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    let write = |relative: &str, text: &str| {
        let file = root.join(relative);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    };
    let reads = r#"
        local function Try(F) local Ok, Result = pcall(F) return if Ok then tostring(Result) else Result end
        local Original = script.Original
        print("module", Context.ReadSource(Original))
        print("property", Try(function() return Original.Source == Context.ReadSource(Original) end))
        Context.StandIn(script.Copy, Context.ReadSource(Original))
        print("copy", require(script.Copy).Name, require(script.Copy) ~= require(Original), require(Original).Name)
        print("json", Context.ReadSource(script.Data))
        print("scripts", Context.ReadSource(script.Starter), Context.ReadSource(script.Viewer))
        print("empty", Context.ReadSource(Instance.new("ModuleScript")) == "")
        local Property, Read = select(2, pcall(function() return script.Bad.Source end)), select(2, pcall(function() return Context.ReadSource(script.Bad) end))
        print("bad", Property == Read, Read)
        print("refused", pcall(function() return Context.ReadSource(workspace) end))
        print("refused", pcall(function() return Context.ReadSource() end))
    "#;
    write("Split.luau", &format!("return {{ Prepare = function(Context) {reads} end, Run = function(Context) print('run', Context.ReadSource(script.Starter), Context.Scenario) end }}"));
    write("Whole.luau", &format!("return function(Context) {reads} print('whole', type(Context.ReadSource), Context.Scenario) end"));
    for harness in ["Split", "Whole"] {
        write(&format!("{harness}/Original.luau"), "return { Name = 'original' }");
        write(&format!("{harness}/Copy.luau"), "return { Name = 'copy' }");
        write(&format!("{harness}/Data.json"), r#"{"b": 2, "a": [1]}"#);
        write(&format!("{harness}/Bad.json"), r#"{"a": NaN}"#);
        write(&format!("{harness}/Starter.server.luau"), "print('server')");
        write(&format!("{harness}/Viewer.client.luau"), "print('client')");
    }
    std::fs::create_dir_all(root.join("none")).unwrap();
    let mut lines = Vec::new();
    for (harness, identity) in [("Split", "2"), ("Whole", "2"), ("Whole", "4")] {
        let file = root.join(format!("{harness}.luau")).to_string_lossy().into_owned();
        let none = root.join("none").to_string_lossy().into_owned();
        let args: Vec<String> = ["--harness", &file, "--roots", &none, "--seconds", "0.02", "--mode", "play", "--identity", identity, "--context", r#"{"ReadSource":"a field of the job's","Scenario":"x"}"#]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let parsed = super::run::parse(&args, false).expect("arguments");
        let (done, emulator) = super::run::execute_with(&parsed, &crate::launch::Host::default(), false, false).expect("run");
        let mut bytes = Vec::new();
        done.print(&mut bytes).expect("printed");
        drop(emulator);
        let summary: Json = serde_json::from_str(&String::from_utf8(bytes).expect("UTF-8")).expect("one line of JSON");
        assert_eq!(summary["status"], "ok", "{harness} at {identity}: {summary}");
        lines.extend(summary["output"].as_array().expect("output").iter().map(|line| format!("{harness} {identity} {}: {}", line["kind"].as_str().unwrap_or_default(), line["message"].as_str().unwrap_or_default())));
    }
    let _ = std::fs::remove_dir_all(&root);
    let mut wanted = Vec::new();
    for (harness, identity) in [("Split", "2"), ("Whole", "2"), ("Whole", "4")] {
        let bad = format!("ReplicatedStorage.RURFixtures.{harness}:11: ReplicatedStorage.RURFixtures.{harness}.Bad: invalid JSON module (File contains malformed JSON: JSONC parse error (Unexpected token on line 1 column 7); Rojo refuses the build)");
        let at_four = identity == "4";
        wanted.extend([
            format!("{harness} {identity} print: module return {{ Name = 'original' }}"),
            if at_four { format!("{harness} {identity} print: property true") } else { format!("{harness} {identity} print: property The current thread cannot read 'Source' (lacking capability PluginOrOpenCloud)") },
            format!("{harness} {identity} print: copy original true original"),
            format!("{harness} {identity} print: json return {{\n\ta = {{1}},\n\tb = 2,\n}}"),
            format!("{harness} {identity} print: scripts print('server') print('client')"),
            format!("{harness} {identity} print: empty true"),
            format!("{harness} {identity} print: bad {at_four} {bad}"),
            format!("{harness} {identity} print: refused false ReplicatedStorage.RURFixtures.{harness}:13: Context.ReadSource: a Script, LocalScript or ModuleScript expected"),
            format!("{harness} {identity} print: refused false ReplicatedStorage.RURFixtures.{harness}:14: Context.ReadSource: a Script, LocalScript or ModuleScript expected"),
        ]);
        wanted.push(if harness == "Split" { format!("{harness} {identity} print: run print('server') x") } else { format!("{harness} {identity} print: whole function x") });
    }
    assert_eq!(lines, wanted);
}

#[test]
fn what_a_client_parents_to_its_camera_is_recorded() {
    let (playback, _, scene, _) = record(
        r#"
        local World = Instance.new("Folder")
        World.Name = "ClientWorld"
        World.Parent = workspace.CurrentCamera
        task.delay(0.05, function()
            local Part = Instance.new("Part")
            Part.Name = "Spark"
            Part.Parent = World
            local Emitter = Instance.new("ParticleEmitter")
            Emitter.Parent = Part
            Emitter:Emit(3)
        end)
        "#,
        10,
    );
    instance(&scene, &["ClientWorld", "Spark", "ParticleEmitter"]);
    assert!(scene.root().children().iter().all(|r| scene.get_by_ref(*r).unwrap().class != "Camera"), "the camera itself is not recorded");
    let emits = find(&playback["actions"], |a| a["emit"].is_number());
    assert_eq!(emits.len(), 1);
    assert_eq!(emits[0]["target"], "ClientWorld.Spark.ParticleEmitter");
}

/// A LocalTransparencyModifier set before a part (or decal) appears is drawn from its first frame: files keep no modifier, so
/// the scene holds the transparency a client draws and shadows it at, 1 - (1 - T)(1 - M) (a 0.747 client: ror P16 SH-2), and
/// the playback changes nothing for it; one appearing later shows at that transparency.
#[test]
fn a_local_transparency_modifier_set_before_a_part_appears_is_in_the_scene() {
    let (playback, _, scene, _) = record(
        r#"
        local Plate = Instance.new("Part")
        Plate.Name = "Plate"
        Plate.Anchored = true
        Plate.Transparency = 0.5
        Plate.LocalTransparencyModifier = 0.5
        local Face = Instance.new("Decal")
        Face.Name = "Face"
        Face.Transparency = 0.2
        Face.LocalTransparencyModifier = 0.5
        Face.Parent = Plate
        Plate.Parent = workspace
        local Plain = Instance.new("Part")
        Plain.Name = "Plain"
        Plain.Anchored = true
        Plain.Transparency = 0.3
        Plain.Parent = workspace
        task.delay(0.05, function()
            local Late = Instance.new("Part")
            Late.Name = "Late"
            Late.Anchored = true
            Late.LocalTransparencyModifier = 0.6
            Late.Parent = workspace
        end)
        "#,
        10,
    );
    let transparency = |path: &[&str]| instance(&scene, path).properties.get(&"Transparency".into()).cloned();
    assert_eq!(transparency(&["Plate"]), Some(Variant::Float32(0.75)), "drawn: 1 - 0.5 x 0.5");
    assert_eq!(transparency(&["Plate", "Face"]), Some(Variant::Float32(0.6)), "drawn: 1 - 0.8 x 0.5");
    assert_eq!(transparency(&["Plain"]), Some(Variant::Float32(0.3)), "no modifier: as written");
    assert_eq!(transparency(&["Late"]), Some(Variant::Float32(1.0)), "hidden until it appears");
    for target in ["Plate", "Plate.Face", "Plain"] {
        assert!(find(&playback["actions"], |a| a["target"] == target).is_empty(), "{target}: {}", playback["actions"]);
    }
    let late: Vec<(f64, f64)> = find(&playback["actions"], |a| a["target"] == "Late").iter().map(|a| (a["at"].as_f64().unwrap(), a["set"]["Transparency"].as_f64().unwrap())).collect();
    assert!(late.len() == 1 && (late[0].0 - 0.05).abs() < 0.02 && (late[0].1 - 0.6).abs() < 1e-6, "{late:?}");
}

/// What a script parents to workspace.Terrain draws as Studio draws it (an effect module can clone its
/// meshes into Terrain): recorded as roots, the Terrain itself not.
#[test]
fn what_a_script_parents_to_terrain_is_recorded() {
    let (playback, _, scene, _) = record(
        r#"
        task.delay(0.05, function()
            local Ring = Instance.new("Part")
            Ring.Name = "Ring"
            Ring.Material = Enum.Material.Neon
            Ring.Parent = workspace.Terrain
            Ring.Transparency = 0.5
            local Emitter = Instance.new("ParticleEmitter")
            Emitter.Parent = Ring
            Emitter:Emit(2)
        end)
        "#,
        10,
    );
    instance(&scene, &["Ring", "ParticleEmitter"]);
    assert!(scene.root().children().iter().all(|r| scene.get_by_ref(*r).unwrap().class != "Terrain"), "the Terrain itself is not recorded");
    let emits = find(&playback["actions"], |a| a["emit"].is_number());
    assert_eq!(emits.len(), 1);
    assert_eq!(emits[0]["target"], "Ring.ParticleEmitter");
}

/// A portal window built as EgoMoose's ViewportWindow builds one (an effect's portal):
/// a SurfaceGui in the PlayerGui adorned to a part in the world, a ViewportFrame whose camera a
/// script moves every frame. It is recorded under the part it draws on, the frame's camera as Roblox
/// files keep it (CameraCFrame, CameraFieldOfView) and its moves in the playback.
#[test]
fn a_player_gui_window_is_recorded_under_its_adornee() {
    let (playback, _, scene, _) = record(
        r#"
        local Portal = Instance.new("Part")
        Portal.Name = "Portal"
        Portal.Parent = workspace
        local Window = Instance.new("SurfaceGui")
        Window.Name = "Window"
        Window.Adornee = Portal
        Window.Parent = game:GetService("Players").LocalPlayer:WaitForChild("PlayerGui")
        local Camera = Instance.new("Camera")
        Camera.Name = "WorldCamera"
        Camera.Parent = Window
        local Frame = Instance.new("ViewportFrame")
        Frame.CurrentCamera = Camera
        Frame.Parent = Window
        local World = Instance.new("WorldModel")
        World.Parent = Frame
        local Inside = Instance.new("Part")
        Inside.Name = "Inside"
        Inside.Parent = World
        game:GetService("RunService").RenderStepped:Connect(function()
            Camera.CFrame = Camera.CFrame + Vector3.new(0, 0, 1)
        end)
        "#,
        8,
    );
    instance(&scene, &["Portal", "Window", "ViewportFrame", "WorldModel", "Inside"]);
    let frame = instance(&scene, &["Portal", "Window", "ViewportFrame"]);
    assert!(matches!(frame.properties.get(&rbx_dom_weak::ustr("CameraFieldOfView")), Some(Variant::Float32(fov)) if *fov == 70.0), "{:?}", frame.properties.get(&rbx_dom_weak::ustr("CameraFieldOfView")));
    let moves = playback["tweens"].as_array().unwrap().iter().chain(playback["actions"].as_array().unwrap()).filter(|entry| entry["target"] == "Portal.Window.ViewportFrame" && (entry["property"] == "CameraCFrame" || entry["set"]["CameraCFrame"].is_array())).count();
    assert!(moves > 0, "the camera's moves are in the playback: {playback}");
    assert_eq!(playback["play"], true, "a recording of play");
}

/// BillboardGuis in the PlayerGui draw on whatever they are adorned to in the world, as Roblox draws
/// them: an invisible HumanoidRootPart (an emote can hang its portrait on one), an attachment, a
/// part in the CurrentCamera, a part that enters the world after the GUI. The Adornee may be written
/// after the GUI is parented, in a frame where nothing else moves (it appears then), cleared (it
/// leaves) or changed (the playback names the new one).
#[test]
fn player_gui_billboards_draw_on_any_adornee_in_the_world() {
    let (playback, _, scene, _) = record(
        r#"
        local PlayerGui = game:GetService("Players").LocalPlayer:WaitForChild("PlayerGui")
        local function Billboard(Name, Adornee)
            local Gui = Instance.new("BillboardGui")
            Gui.Name = Name
            Gui.Size = UDim2.fromOffset(100, 100)
            Gui.Adornee = Adornee
            Instance.new("Frame").Parent = Gui
            Gui.Parent = PlayerGui
            return Gui
        end
        local Character = Instance.new("Model")
        Character.Name = "Character"
        local Root = Instance.new("Part")
        Root.Name = "HumanoidRootPart"
        Root.Transparency = 1
        Root.Parent = Character
        Instance.new("Humanoid").Parent = Character
        local RootAttachment = Instance.new("Attachment")
        RootAttachment.Name = "RootAttachment"
        RootAttachment.Parent = Root
        Character.Parent = workspace
        local Local = Instance.new("Model")
        Local.Name = "Local"
        local Ghost = Instance.new("Part")
        Ghost.Name = "Ghost"
        Ghost.Transparency = 1
        Ghost.Parent = Local
        Local.Parent = workspace.CurrentCamera
        local Spawned = Instance.new("Part")
        Spawned.Name = "Spawned"
        Billboard("OnRoot", Root)
        Billboard("OnAttachment", RootAttachment)
        Billboard("OnCameraPart", Ghost)
        Billboard("Early", Spawned)
        local Late = Billboard("Late", nil)
        local Cleared = Billboard("Cleared", Root)
        local Moved = Billboard("Moved", Root)
        task.delay(0.05, function() Spawned.Parent = workspace end)
        task.delay(0.1, function()
            Late.Adornee = Root
            Cleared.Adornee = nil
        end)
        task.delay(0.15, function() Moved.Adornee = Ghost end)
        "#,
        12,
    );
    for path in [
        &["Character", "HumanoidRootPart", "OnRoot"][..],
        &["Character", "HumanoidRootPart", "RootAttachment", "OnAttachment"],
        &["Local", "Ghost", "OnCameraPart"],
        &["Spawned", "Early"],
        &["Character", "HumanoidRootPart", "Late", "Frame"],
        &["Character", "HumanoidRootPart", "Cleared"],
        &["Character", "HumanoidRootPart", "Moved"],
    ] {
        assert_eq!(instance(&scene, path).class, if path.last() == Some(&"Frame") { "Frame" } else { "BillboardGui" });
    }
    let enabled = |target: &str| -> Vec<(f64, bool)> {
        find(&playback["actions"], |a| a["target"] == target && a["set"]["Enabled"].is_boolean()).iter().map(|a| (a["at"].as_f64().unwrap(), a["set"]["Enabled"].as_bool().unwrap())).collect()
    };
    assert_eq!(enabled("Spawned.Early"), [(0.05, true)], "{playback}");
    assert_eq!(enabled("Character.HumanoidRootPart.Late"), [(0.1, true)], "appears once adorned: {playback}");
    assert_eq!(enabled("Character.HumanoidRootPart.Cleared"), [(0.1, false)], "leaves once its Adornee is cleared: {playback}");
    let moved = find(&playback["actions"], |a| a["target"] == "Character.HumanoidRootPart.Moved" && a["set"]["Adornee"].is_string());
    assert!(moved.len() == 1 && moved[0]["set"]["Adornee"] == "Local.Ghost" && moved[0]["at"] == 0.15, "{playback}");
}

/// A cutscene's fade (a transition): a ScreenGui parented to the PlayerGui, its full-screen
/// Frame tweened black and back, the GUI destroyed after. It is recorded in the scene's PlayerGui with
/// its tween and hidden (Enabled off) once gone; a ScreenGui in a Folder of the PlayerGui is recorded
/// beside it, and a SurfaceGui inside one adorned to a part still draws on that part.
#[test]
fn player_gui_screen_guis_are_recorded_in_the_scenes_player_gui() {
    let (playback, _, scene, _) = record(
        r#"
        local TweenService = game:GetService("TweenService")
        local PlayerGui = game:GetService("Players").LocalPlayer:WaitForChild("PlayerGui")
        local Portal = Instance.new("Part")
        Portal.Name = "Portal"
        Portal.Parent = workspace
        task.delay(0.05, function()
            local Transition = Instance.new("ScreenGui")
            Transition.Name = "Transition"
            Transition.IgnoreGuiInset = true
            Transition.DisplayOrder = 3
            local Loading = Instance.new("Frame")
            Loading.Name = "LOADING"
            Loading.Size = UDim2.fromScale(1, 1)
            Loading.BackgroundColor3 = Color3.new(0, 0, 0)
            Loading.BackgroundTransparency = 1
            Loading.Parent = Transition
            local Window = Instance.new("SurfaceGui")
            Window.Name = "Window"
            Window.Adornee = Portal
            Window.Parent = Transition
            Transition.Parent = PlayerGui
            TweenService:Create(Loading, TweenInfo.new(0.1, Enum.EasingStyle.Linear), { BackgroundTransparency = 0 }):Play()
            task.delay(0.15, Transition.Destroy, Transition)
        end)
        local Folder = Instance.new("Folder")
        Folder.Name = "Screens"
        Folder.Parent = PlayerGui
        local Hud = Instance.new("ScreenGui")
        Hud.Name = "Hud"
        Hud.Parent = Folder
        Instance.new("TextLabel").Parent = Hud
        "#,
        20,
    );
    let player_gui = instance(&scene, &["PlayerGui"]);
    assert_eq!(player_gui.class, "PlayerGui");
    let transition = instance(&scene, &["PlayerGui", "Transition"]);
    assert_eq!(transition.class, "ScreenGui");
    assert!(matches!(transition.properties.get(&rbx_dom_weak::ustr("DisplayOrder")), Some(Variant::Int32(3))));
    assert!(matches!(transition.properties.get(&rbx_dom_weak::ustr("Enabled")), Some(Variant::Bool(false))), "hidden in the file until it appears");
    instance(&scene, &["PlayerGui", "Transition", "LOADING"]);
    instance(&scene, &["PlayerGui", "Hud", "TextLabel"]);
    instance(&scene, &["Portal", "Window"]);
    assert!(scene.root().children().iter().all(|r| scene.get_by_ref(*r).unwrap().name != "Screens"), "the Folder is not recorded");
    let fade = find(&playback["tweens"], |t| t["target"] == "PlayerGui.Transition.LOADING" && t["property"] == "BackgroundTransparency");
    assert_eq!(fade.len(), 1, "{playback}");
    let keys = fade[0]["keys"].as_array().unwrap();
    let last = keys.last().unwrap();
    assert!(last["value"].as_f64() == Some(0.0) && (last["at"].as_f64().unwrap() - 0.15).abs() < 0.03, "{keys:?}");
    let enabled: Vec<(f64, bool)> =
        find(&playback["actions"], |a| a["target"] == "PlayerGui.Transition" && a["set"]["Enabled"].is_boolean()).iter().map(|a| (a["at"].as_f64().unwrap(), a["set"]["Enabled"].as_bool().unwrap())).collect();
    assert!(enabled.len() == 2 && enabled[0].1 && !enabled[1].1 && (enabled[0].0 - 0.05).abs() < 0.03 && (enabled[1].0 - 0.2).abs() < 0.03, "shown, then hidden once destroyed: {enabled:?}");
}

/// A MeshPart bound to an EditableMesh points at a snapshot of it, and a later edit of the mesh is
/// recorded as the part's MeshContent switching to a new snapshot, InitialSize keeping the size the
/// part was made at (ror scales by it).
#[test]
fn an_editable_mesh_edit_reaches_its_part() {
    let (playback, _, scene, _) = record(
        r#"
        local AssetService = game:GetService("AssetService")
        local Mesh = AssetService:CreateEditableMesh()
        local A = Mesh:AddVertex(Vector3.new(0, 0, 0))
        local B = Mesh:AddVertex(Vector3.new(1, 0, 0))
        local C = Mesh:AddVertex(Vector3.new(0, 1, 0))
        Mesh:AddTriangle(A, B, C)
        local Part = AssetService:CreateMeshPartAsync(Content.fromObject(Mesh))
        Part.Name = "Wave"
        Part.Parent = workspace
        task.delay(0.05, function()
            Mesh:SetPosition(B, Vector3.new(2, 0, 0))
        end)
        "#,
        8,
    );
    let wave = instance(&scene, &["Wave"]);
    let first = match wave.properties.get(&rbx_dom_weak::ustr("MeshContent")) {
        Some(Variant::ContentId(id)) => id.as_str().to_string(),
        Some(Variant::Content(content)) => format!("{content:?}"),
        other => panic!("MeshContent {other:?}"),
    };
    assert!(first.contains("file://"), "{first}");
    assert!(matches!(wave.properties.get(&rbx_dom_weak::ustr("InitialSize")), Some(Variant::Vector3(size)) if size.x == 1.0 && size.y == 1.0), "{:?}", wave.properties.get(&rbx_dom_weak::ustr("InitialSize")));
    let swaps = find(&playback["actions"], |a| a["target"] == "Wave" && a["set"]["MeshContent"].is_string());
    assert!(swaps.len() == 1 && swaps[0]["set"]["MeshContent"].as_str().unwrap().starts_with("file://") && !first.contains(swaps[0]["set"]["MeshContent"].as_str().unwrap()), "{swaps:?}");
}

/// ApplyMesh of a smaller mesh onto a part already in the world is recorded with the InitialSize it
/// gives the part, so ror scales the new mesh by Size / its own size (an effect that applies
/// a head-only mesh to a clone of a creature's body: ror kept the body's InitialSize and drew the
/// head squashed to 0.4 x 0.23 x 0.13).
#[test]
fn apply_mesh_records_the_initial_size() {
    let (playback, _, _, _) = record(
        r#"
        local AssetService = game:GetService("AssetService")
        local function make(size)
            local Mesh = AssetService:CreateEditableMesh()
            local A = Mesh:AddVertex(Vector3.zero)
            local B = Mesh:AddVertex(Vector3.new(size, 0, 0))
            local C = Mesh:AddVertex(Vector3.new(0, size, size))
            Mesh:AddTriangle(A, B, C)
            return AssetService:CreateMeshPartAsync(Content.fromObject(Mesh))
        end
        local Body, Head = make(8), make(2)
        Body.Name = "Body"
        Body.Parent = workspace
        task.delay(0.05, function()
            Body:ApplyMesh(Head)
            Body.Size = Head.MeshSize
        end)
        "#,
        8,
    );
    let sets = find(&playback["actions"], |a| a["target"] == "Body" && a["set"]["InitialSize"].is_array());
    assert!(sets.len() == 1 && sets[0]["set"]["InitialSize"] == serde_json::json!([2.0, 2.0, 2.0]), "{sets:?}");
}

/// A MeshPart from a model file is recorded with the file's InitialSize (ror scales its mesh by Size / InitialSize): loaded
/// into the world, cloned, and cloned then moved in, with no set of it in the playback.
#[test]
fn a_file_meshparts_initial_size_is_recorded() {
    use rbx_dom_weak::types::Vector3;
    let dir = std::env::temp_dir().join(format!("ree-initial-size-{}-{}", std::process::id(), TEST_DIRS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    std::fs::create_dir_all(&dir).unwrap();
    let mut model = rbx_dom_weak::WeakDom::new(rbx_dom_weak::InstanceBuilder::new("DataModel"));
    let knife = model.insert(
        model.root_ref(),
        rbx_dom_weak::InstanceBuilder::new("MeshPart")
            .with_name("Knife")
            .with_property("MeshId", rbx_dom_weak::types::ContentId::from("rbxassetid://1"))
            .with_property("InitialSize", Vector3::new(0.355, 3.0, 0.768))
            .with_property("Size", Vector3::new(0.71, 6.0, 1.536)),
    );
    let mut file = Vec::new();
    rbx_binary::to_writer(&mut file, &model, &[knife]).unwrap();
    let path = dir.join("Knife.rbxm");
    std::fs::write(&path, file).unwrap();
    let mounts = [format!("ReplicatedStorage/Knife={}", path.to_string_lossy()), format!("Workspace/Loaded={}", path.to_string_lossy())];
    let (playback, _, scene, _, _) = record_prepared(
        Options { mode: "play".into(), ..Options::default() },
        r#"
        local Knife = game:GetService("ReplicatedStorage").Knife
        local Cloned = Knife:Clone()
        Cloned.Name = "Cloned"
        Cloned.Parent = workspace
        local Moved = Knife:Clone()
        Moved.Name = "Moved"
        task.delay(0.05, function()
            Moved.Parent = workspace
        end)
        "#,
        6,
        false,
        |engine| {
            for mount in &mounts {
                crate::project::mount_at(engine, &crate::project::Mount::parse(mount, false).unwrap()).unwrap();
            }
        },
    );
    let _ = std::fs::remove_dir_all(&dir);
    for name in ["Loaded", "Cloned", "Moved"] {
        let initial = instance(&scene, &[name]).properties.get(&rbx_dom_weak::ustr("InitialSize"));
        assert!(matches!(initial, Some(Variant::Vector3(size)) if *size == Vector3::new(0.355, 3.0, 0.768)), "{name}: {initial:?}");
    }
    assert!(find(&playback["actions"], |a| a["set"]["InitialSize"].is_array()).is_empty(), "{playback}");
}

/// A script that swaps a MeshPart's texture through TextureContent (the Content property ror reads
/// before TextureID) is recorded as a set of TextureContent, so the swap reaches the render.
#[test]
fn a_texture_content_swap_is_recorded() {
    let (playback, _, _, _) = record(
        r#"
        local Part = Instance.new("MeshPart")
        Part.Name = "Skin"
        Part.TextureContent = Content.fromUri("rbxassetid://1")
        Part.Parent = workspace
        task.delay(0.1, function()
            Part.TextureContent = Content.fromUri("rbxassetid://2")
        end)
        "#,
        12,
    );
    let swaps = find(&playback["actions"], |a| a["target"] == "Skin" && a["set"]["TextureContent"].is_string());
    let values: Vec<(f64, &str)> = swaps.iter().map(|a| (a["at"].as_f64().unwrap(), a["set"]["TextureContent"].as_str().unwrap())).collect();
    assert!(values.len() == 1 && (values[0].0 - 0.1).abs() < 0.03 && values[0].1 == "rbxassetid://2", "{values:?}");
}

/// A script that switches a part's MaterialVariant among named variants (water whose ripples are a run
/// of variants shown one at a time) is recorded as a set of MaterialVariant at the frame of each switch,
/// on a MeshPart made from an EditableMesh and on a plain Part alike: switches in consecutive frames stay
/// set actions (a name is not keyed), a write of the name already shown is none, and the empty name
/// (back to the base material) is one. The scene holds the name a part appeared with. Material, the
/// enum, plays beside it as its item's number.
#[test]
fn a_material_variant_switch_is_recorded() {
    let (playback, _, scene, summary) = record(
        r#"
        local AssetService = game:GetService("AssetService")
        local RunService = game:GetService("RunService")
        local Mesh = AssetService:CreateEditableMesh()
        local A = Mesh:AddVertex(Vector3.new(0, 0, 0))
        local B = Mesh:AddVertex(Vector3.new(1, 0, 0))
        local C = Mesh:AddVertex(Vector3.new(0, 0, 1))
        Mesh:AddTriangle(A, B, C)
        local Sea = AssetService:CreateMeshPartAsync(Content.fromObject(Mesh))
        Sea.Name = "Sea"
        Sea.MaterialVariant = "Water01"
        Sea.Parent = workspace
        local Slab = Instance.new("Part")
        Slab.Name = "Slab"
        Slab.MaterialVariant = "Water01"
        Slab.Parent = workspace
        -- the name shown from each frame on
        local Shown = { [2] = "Water02", [3] = "Water02", [4] = "Water03", [5] = "Water01" }
        local Frame = 0
        RunService.PreRender:Connect(function()
            Frame += 1
            local Name = Shown[Frame]
            if Name then
                Sea.MaterialVariant = Name
                Slab.MaterialVariant = Name
            end
            if Frame == 7 then
                Slab.MaterialVariant = ""
                Slab.Material = Enum.Material.Slate
            end
        end)
        "#,
        10,
    );
    let named = |part: &str| match instance(&scene, &[part]).properties.get(&rbx_dom_weak::ustr("MaterialVariant")) {
        Some(Variant::String(name)) => name.clone(),
        other => panic!("{part}'s MaterialVariant {other:?}"),
    };
    assert_eq!((named("Sea"), named("Slab")), ("Water01".to_string(), "Water01".to_string()), "as each appeared");
    let switches = |part: &str| -> Vec<(f64, String)> {
        find(&playback["actions"], |a| a["target"] == part && a["set"]["MaterialVariant"].is_string())
            .iter()
            .map(|a| ((a["at"].as_f64().unwrap() * 60.0).round(), a["set"]["MaterialVariant"].as_str().unwrap().to_string()))
            .collect()
    };
    let run = [(2.0, "Water02".to_string()), (4.0, "Water03".to_string()), (5.0, "Water01".to_string())];
    assert_eq!(switches("Sea"), run, "{}", playback["actions"]);
    assert_eq!(switches("Slab"), [&run[..], &[(7.0, String::new())]].concat(), "{}", playback["actions"]);
    let materials: Vec<(f64, f64)> = find(&playback["actions"], |a| a["set"]["Material"].is_number())
        .iter()
        .map(|a| ((a["at"].as_f64().unwrap() * 60.0).round(), a["set"]["Material"].as_f64().unwrap()))
        .collect();
    assert_eq!(materials, [(7.0, 800.0)], "Slate, on the Slab: {}", playback["actions"]);
    assert!(find(&playback["tweens"], |t| t["property"] == "MaterialVariant").is_empty(), "{}", playback["tweens"]);
    assert!(summary["unsupported"].as_array().unwrap().is_empty(), "{summary}");
}

/// A MeshPart whose texture a script clears mid-run (TextureID = "" or TextureContent = Content.none)
/// draws untextured from that frame: a part in the world gets a set of the empty texture then, and a
/// textured part that enters the world after the clear is in the scene with none. The parts loaded
/// from a model file keep the file's TextureContent too, which the scene once wrote back over the
/// cleared TextureID.
#[test]
fn a_cleared_mesh_part_texture_is_recorded_as_none() {
    let dir = std::env::temp_dir().join(format!("ree-cleared-texture-{}-{}", std::process::id(), TEST_DIRS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    std::fs::create_dir_all(&dir).unwrap();
    let mut model = rbx_dom_weak::WeakDom::new(rbx_dom_weak::InstanceBuilder::new("DataModel"));
    let textured = |name: &str, uri: &str| {
        rbx_dom_weak::InstanceBuilder::new("MeshPart")
            .with_name(name)
            .with_property("TextureContent", rbx_dom_weak::types::Content::from_uri(uri))
    };
    let top = model.insert(model.root_ref(), rbx_dom_weak::InstanceBuilder::new("Folder").with_name("Parts").with_children([textured("ById", "rbxassetid://2"), textured("ByContent", "rbxassetid://3")]));
    let mut file = Vec::new();
    rbx_binary::to_writer(&mut file, &model, &[top]).unwrap();
    std::fs::write(dir.join("Parts.rbxm"), file).unwrap();
    let mount = crate::project::Mount::parse(&format!("ReplicatedStorage/Fixture={}", dir.to_string_lossy()), false).unwrap();
    let (playback, _, scene, _, _) = record_prepared(
        Options { mode: "play".into(), ..Options::default() },
        r#"
        local Parts = game:GetService("ReplicatedStorage").Fixture.Parts
        local Shown = Instance.new("MeshPart")
        Shown.Name = "Shown"
        Shown.TextureID = "rbxassetid://1"
        Shown.Parent = workspace
        task.delay(0.1, function()
            Shown.TextureID = ""
            local ById = Parts.ById:Clone()
            ById.TextureID = ""
            ById.Parent = workspace
            local ByContent = Parts.ByContent:Clone()
            ByContent.TextureContent = Content.none
            ByContent.Parent = workspace
        end)
        "#,
        12,
        false,
        |engine| {
            crate::project::mount_at(engine, &mount).unwrap();
        },
    );
    let _ = std::fs::remove_dir_all(&dir);
    let textures = |name: &str| -> Vec<String> {
        instance(&scene, &[name]).properties.iter().filter_map(|(property, value)| match value {
            Variant::Content(content) => match content.value() {
                rbx_dom_weak::types::ContentType::Uri(uri) => Some(format!("{property}={uri}")),
                _ => None,
            },
            Variant::ContentId(id) => Some(format!("{property}={}", id.as_str())),
            Variant::String(text) if property.as_str() == "TextureID" => Some(format!("{property}={text}")),
            _ => None,
        }).filter(|text| text.contains("rbxassetid://")).collect()
    };
    assert!(textures("Shown").iter().any(|text| text.ends_with("rbxassetid://1")), "{:?}", textures("Shown"));
    assert!(textures("ById").is_empty(), "{:?}", textures("ById"));
    assert!(textures("ByContent").is_empty(), "{:?}", textures("ByContent"));
    let sets: Vec<(f64, &str)> = find(&playback["actions"], |a| a["target"] == "Shown" && a["set"]["TextureContent"].is_string())
        .iter()
        .map(|a| (a["at"].as_f64().unwrap(), a["set"]["TextureContent"].as_str().unwrap()))
        .collect();
    assert!(sets.len() == 1 && (sets[0].0 - 0.1).abs() < 0.03 && sets[0].1.is_empty(), "{sets:?}");
}

/// ParticleEmitter, Beam and Trail keep TextureContent in Studio's dump outside rbx-dom's older
/// database; snapshot() must write TextureContent from the Texture sibling so the default sparkles
/// TextureContent does not shadow a script-assigned Texture (or a cleared empty Texture) in scene.rbxm.
#[test]
fn particle_beam_and_trail_texture_reaches_scene_texture_content() {
    let (_, _, scene, _) = record(
        r#"
        local Host = Instance.new("Part")
        Host.Name = "Host"
        Host.Parent = workspace

        local ByString = Instance.new("ParticleEmitter")
        ByString.Name = "ByString"
        ByString.Texture = "rbxassetid://111"
        ByString.Parent = Host

        local ByContent = Instance.new("ParticleEmitter")
        ByContent.Name = "ByContent"
        ByContent.TextureContent = Content.fromUri("rbxassetid://222")
        ByContent.Parent = Host

        local Cleared = Instance.new("ParticleEmitter")
        Cleared.Name = "Cleared"
        Cleared.Texture = ""
        Cleared.Parent = Host

        local Beam = Instance.new("Beam")
        Beam.Name = "Arc"
        Beam.Texture = "rbxassetid://333"
        Beam.Parent = Host

        local Trail = Instance.new("Trail")
        Trail.Name = "Ribbon"
        Trail.Texture = "rbxassetid://444"
        Trail.Parent = Host
        "#,
        4,
    );
    let content_uri = |name: &str| match instance(&scene, &["Host", name]).properties.get(&rbx_dom_weak::ustr("TextureContent")) {
        Some(Variant::Content(content)) => match content.value() {
            rbx_dom_weak::types::ContentType::Uri(uri) => Some(uri.as_str()),
            rbx_dom_weak::types::ContentType::None => None,
            other => panic!("{name}: unexpected TextureContent {other:?}"),
        },
        other => panic!("{name}: missing TextureContent {other:?}"),
    };
    assert_eq!(content_uri("ByString"), Some("rbxassetid://111"));
    assert_eq!(content_uri("ByContent"), Some("rbxassetid://222"));
    assert_eq!(content_uri("Cleared"), None);
    assert_eq!(content_uri("Arc"), Some("rbxassetid://333"));
    assert_eq!(content_uri("Ribbon"), Some("rbxassetid://444"));
}

/// A texture naming a relative local file the engine read from the project's folder (`checker.png`, `./maps/other.png`)
/// is recorded as that file's absolute `file://` URI, in the scene and in a later set, since ror reads a relative path from
/// where it runs; an asset id stays as it is. Before, `checker.png` went into the scene unchanged and ror refused it.
#[test]
fn a_relative_local_texture_is_recorded_as_the_file_read() {
    let project = std::env::temp_dir().join(format!("ree-local-texture-{}-{}", std::process::id(), TEST_DIRS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    std::fs::create_dir_all(project.join("maps")).unwrap();
    std::fs::write(project.join("checker.png"), b"png").unwrap();
    std::fs::write(project.join("maps/other.png"), b"png").unwrap();
    let options = Options { mode: "play".into(), project: Some(project.clone()), ..Options::default() };
    let (playback, _, scene, _, _) = record_options(
        options,
        r#"
        local Part = Instance.new("MeshPart")
        Part.Name = "Skin"
        Part.TextureID = "checker.png"
        Part.Parent = workspace
        local Asset = Instance.new("MeshPart")
        Asset.Name = "Asset"
        Asset.TextureID = "rbxassetid://5"
        Asset.Parent = workspace
        task.delay(0.1, function()
            Part.TextureID = "./maps/other.png"
        end)
        "#,
        12,
        false,
        &[],
    );
    let file = |relative: &str| format!("file://{}", std::path::absolute(project.join(relative)).unwrap().display());
    let texts = |path: &[&str]| -> Vec<String> {
        instance(&scene, path).properties.values().filter_map(|value| match value {
            Variant::Content(content) => match content.value() {
                rbx_dom_weak::types::ContentType::Uri(uri) => Some(uri.clone()),
                _ => None,
            },
            Variant::ContentId(id) => Some(id.as_str().to_string()),
            _ => None,
        }).filter(|uri| !uri.is_empty()).collect()
    };
    let skin = texts(&["Skin"]);
    assert!(!skin.is_empty() && skin.iter().all(|uri| *uri == file("checker.png")), "{skin:?}");
    assert!(texts(&["Asset"]).iter().all(|uri| uri == "rbxassetid://5"), "{:?}", texts(&["Asset"]));
    let sets: Vec<String> = find(&playback["actions"], |a| a["target"] == "Skin" && a["set"].is_object())
        .iter()
        .flat_map(|a| a["set"].as_object().unwrap().values().filter_map(|v| v.as_str().map(str::to_string)).collect::<Vec<_>>())
        .collect();
    assert!(!sets.is_empty() && sets.iter().all(|uri| *uri == file("maps/other.png")), "{sets:?}");
    let _ = std::fs::remove_dir_all(&project);
}

/// A SurfaceAppearance AssetService builds from images loaded from assets draws those assets: its
/// maps are recorded as their ids, and an image drawn into first stays out of the file.
#[test]
fn a_surface_appearance_built_from_asset_images_is_recorded() {
    let (_, _, scene, _) = record(
        r#"
        local AssetService = game:GetService("AssetService")
        local Color = AssetService:CreateEditableImageAsync(Content.fromUri("rbxassetid://7"))
        local Mask = AssetService:CreateEditableImageAsync(Content.fromUri("rbxassetid://8"))
        local Drawn = AssetService:CreateEditableImageAsync(Content.fromUri("rbxassetid://9"))
        Drawn:DrawRectangle(Vector2.zero, Vector2.one, Color3.new(1, 1, 1), 0, Enum.ImageCombineType.Overwrite)
        local Surface = AssetService:CreateSurfaceAppearanceAsync({
            ColorMap = Content.fromObject(Color),
            EmissiveMask = Content.fromObject(Mask),
            NormalMap = Content.fromObject(Drawn),
        })
        Surface.EmissiveStrength = 4
        local Part = Instance.new("MeshPart")
        Part.Name = "Skin"
        Surface.Parent = Part
        Part.Parent = workspace
        assert(not pcall(function() Surface.ColorMapContent = Content.fromUri("rbxassetid://1") end), "still read-only to scripts")
        "#,
        2,
    );
    let surface = instance(&scene, &["Skin", "SurfaceAppearance"]);
    let uri = |name: &str| match surface.properties.get(&name.into()) {
        Some(Variant::Content(content)) => match content.value() {
            rbx_dom_weak::types::ContentType::Uri(uri) => Some(uri.clone()),
            _ => None,
        },
        _ => None,
    };
    assert_eq!(uri("ColorMapContent").as_deref(), Some("rbxassetid://7"));
    assert_eq!(uri("EmissiveMaskContent").as_deref(), Some("rbxassetid://8"));
    assert!(uri("NormalMapContent").is_some_and(|uri| uri.starts_with("file://")), "a drawn image gives its snapshot");
    assert!(matches!(surface.properties.get(&"EmissiveStrength".into()), Some(Variant::Float32(s)) if (s - 4.0).abs() < 1e-6));
}

/// Pixels a script writes into an image a SurfaceAppearance shows are drawn: the map is a snapshot
/// of them, and each later write plays back as the map changing to a new snapshot.
#[test]
fn written_pixels_reach_the_surface_appearance() {
    let (playback, _, scene, _) = record(
        r#"
        local AssetService = game:GetService("AssetService")
        local Image = AssetService:CreateEditableImage({ Size = Vector2.new(2, 1) })
        local function Fill(R, G, B)
            local Pixels = buffer.create(8)
            for Index = 0, 1 do
                buffer.writeu8(Pixels, Index * 4, R)
                buffer.writeu8(Pixels, Index * 4 + 1, G)
                buffer.writeu8(Pixels, Index * 4 + 2, B)
                buffer.writeu8(Pixels, Index * 4 + 3, 255)
            end
            Image:WritePixelsBuffer(Vector2.zero, Image.Size, Pixels)
        end
        Fill(10, 20, 30)
        local Surface = AssetService:CreateSurfaceAppearanceAsync({ ColorMap = Content.fromObject(Image) })
        local Part = Instance.new("MeshPart")
        Part.Name = "Skin"
        Surface.Parent = Part
        Part.Parent = workspace
        local Read = Image:ReadPixelsBuffer(Vector2.new(1, 0), Vector2.new(1, 1))
        assert(buffer.readu8(Read, 2) == 30, "reads back what was written")
        task.delay(0.1, function()
            Fill(200, 100, 50)
        end)
        "#,
        12,
    );
    let read = |uri: &str| crate::images::decode(&std::fs::read(uri.strip_prefix("file://").unwrap()).unwrap()).unwrap();
    let surface = instance(&scene, &["Skin", "SurfaceAppearance"]);
    let first = match surface.properties.get(&"ColorMapContent".into()) {
        Some(Variant::Content(content)) => match content.value() {
            rbx_dom_weak::types::ContentType::Uri(uri) => uri.clone(),
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    };
    assert_eq!(&read(&first).rgba[..4], &[10, 20, 30, 255]);
    let sets = find(&playback["actions"], |a| a["target"] == "Skin.SurfaceAppearance" && a["set"]["ColorMapContent"].is_string());
    assert_eq!(sets.len(), 1, "{sets:?}");
    assert!((sets[0]["at"].as_f64().unwrap() - 0.1).abs() < 0.03);
    assert_eq!(&read(sets[0]["set"]["ColorMapContent"].as_str().unwrap()).rgba[4..8], &[200, 100, 50, 255]);
}

/// A part's SurfaceAppearance swapped mid-run plays back as the swap: the new one stays out of the
/// world until it is parented in, the old one leaves, and an emissive ramp is recorded.
#[test]
fn a_surface_appearance_swap_is_recorded() {
    let (playback, _, _, _) = record(
        r#"
        local Part = Instance.new("MeshPart")
        Part.Name = "Skin"
        local Old = Instance.new("SurfaceAppearance")
        Old.Name = "Old"
        Old.Parent = Part
        Part.Parent = workspace
        task.delay(0.1, function()
            Old.Parent = nil
            local New = Instance.new("SurfaceAppearance")
            New.Name = "New"
            New.Parent = Part
            for Step = 1, 3 do
                task.wait()
                New.EmissiveStrength = Step * 2
            end
        end)
        "#,
        16,
    );
    let parents = |target: &str| -> Vec<(f64, String)> {
        find(&playback["actions"], |a| a["target"] == target && a["parent"].is_string())
            .iter()
            .map(|a| (a["at"].as_f64().unwrap(), a["parent"].as_str().unwrap().to_string()))
            .collect()
    };
    let old = parents("Skin.Old");
    assert!(old.len() == 1 && (old[0].0 - 0.1).abs() < 0.03 && old[0].1.is_empty(), "the old one leaves: {old:?}");
    let new = parents("Skin.New");
    assert!(new.len() == 2 && new[0] == (0.0, String::new()) && (new[1].0 - 0.1).abs() < 0.03 && new[1].1 == "Skin", "out until parented in: {new:?}");
    let strength = find(&playback["tweens"], |t| t["target"] == "Skin.New" && t["property"] == "EmissiveStrength").len()
        + find(&playback["actions"], |a| a["target"] == "Skin.New" && a["set"]["EmissiveStrength"].is_number()).len();
    assert!(strength > 0, "the emissive ramp is recorded");
}

/// A mesh, a UI component or clothing draws nothing itself but changes how its parent draws, so one parented in
/// mid-run stays out of the world until then, and one a ClearAllChildren takes leaves it: a pooled part used bare,
/// freed (ClearAllChildren) and taken again with a SpecialMesh otherwise drew that mesh from the start of the run,
/// while it was still bare.
#[test]
fn a_mesh_parented_in_mid_run_draws_only_while_it_is_there() {
    let (playback, _, scene, _) = record(
        r#"
        local Pool = Instance.new("Folder")
        Pool.Name = "Pool"
        Pool.Parent = workspace
        local Piece = Instance.new("Part")
        Piece.Name = "Piece"
        Piece.Transparency = 1
        Piece.Parent = Pool
        local Shaped = Instance.new("Part")
        Shaped.Name = "Shaped"
        local Held = Instance.new("BlockMesh")
        Held.Name = "Held"
        Held.Parent = Shaped
        Shaped.Parent = Pool
        task.delay(0.1, function()
            Piece.Transparency = 0
            Shaped:ClearAllChildren()
            task.delay(0.1, function()
                Piece:ClearAllChildren()
                local Mesh = Instance.new("SpecialMesh")
                Mesh.Name = "Mesh"
                Mesh.MeshType = Enum.MeshType.Sphere
                Mesh.Parent = Piece
                local Corner = Instance.new("UICorner")
                Corner.Name = "Corner"
                Corner.Parent = Piece
                task.delay(0.1, function()
                    Piece:ClearAllChildren()
                    Piece.Transparency = 1
                end)
            end)
        end)
        "#,
        30,
    );
    let parents = |target: &str| -> Vec<(f64, String)> {
        find(&playback["actions"], |a| a["target"] == target && a["parent"].is_string())
            .iter()
            .map(|a| (a["at"].as_f64().unwrap(), a["parent"].as_str().unwrap().to_string()))
            .collect()
    };
    assert_eq!(instance(&scene, &["Pool", "Piece", "Mesh"]).class, "SpecialMesh", "the file keeps the mesh under its part");
    for target in ["Pool.Piece.Mesh", "Pool.Piece.Corner"] {
        let moves = parents(target);
        assert_eq!(moves.len(), 3, "{target}: out at the start, in when parented, out when cleared: {moves:?}");
        assert!(moves[0] == (0.0, String::new()), "{target}: {moves:?}");
        assert!((moves[1].0 - 0.2).abs() < 0.03 && moves[1].1 == "Pool.Piece", "{target}: {moves:?}");
        assert!((moves[2].0 - 0.3).abs() < 0.04 && moves[2].1.is_empty(), "{target}: {moves:?}");
    }
    let held = parents("Pool.Shaped.Held");
    assert!(held.len() == 1 && (held[0].0 - 0.1).abs() < 0.03 && held[0].1.is_empty(), "a mesh there from the start leaves when cleared: {held:?}");
}

/// A Humanoid draws nothing itself but makes its model a character: the renderer dresses the limbs of its
/// RigType in the model's BodyColors, Shirt and Pants, and shows its name by its DisplayDistanceType. So a
/// clothed R6 character's Humanoid is recorded beside its clothing with those properties, without what it
/// holds (its Animator); one parented in mid-run stays out of the world until then, as clothing does, and
/// its later writes play back.
#[test]
fn a_clothed_characters_humanoid_is_recorded() {
    let (playback, _, scene, _) = record(
        r#"
        local function Character(Name)
            local Model = Instance.new("Model")
            Model.Name = Name
            for _, Limb in { "Head", "Torso", "Left Arm", "Right Arm", "Left Leg", "Right Leg" } do
                local Part = Instance.new("Part")
                Part.Name = Limb
                Part.Anchored = true
                Part.Parent = Model
            end
            local Humanoid = Instance.new("Humanoid")
            Humanoid.RigType = Enum.HumanoidRigType.R6
            Humanoid.DisplayDistanceType = Enum.HumanoidDisplayDistanceType.None
            Instance.new("Animator").Parent = Humanoid
            Humanoid.Parent = Model
            for _, Class in { "Shirt", "Pants", "BodyColors" } do
                local Appearance = Instance.new(Class)
                Appearance.Name = Class
                Appearance.Parent = Model
            end
            return Model, Humanoid
        end
        Character("Dressed").Parent = workspace
        local Late, LateHumanoid = Character("Late")
        LateHumanoid.Parent = nil
        Late.Parent = workspace
        task.delay(0.1, function() LateHumanoid.Parent = Late end)
        task.delay(0.15, function() LateHumanoid.DisplayDistanceType = Enum.HumanoidDisplayDistanceType.Viewer end)
        "#,
        12,
    );
    let humanoid = instance(&scene, &["Dressed", "Humanoid"]);
    assert_eq!(humanoid.class, "Humanoid");
    assert_eq!(humanoid.properties.get(&"RigType".into()), Some(&Variant::Enum(rbx_dom_weak::types::Enum::from_u32(0))), "R6");
    assert_eq!(humanoid.properties.get(&"DisplayDistanceType".into()), Some(&Variant::Enum(rbx_dom_weak::types::Enum::from_u32(2))), "None");
    assert!(humanoid.children().is_empty(), "its Animator is not recorded");
    for class in ["Shirt", "Pants", "BodyColors"] {
        assert_eq!(instance(&scene, &["Dressed", class]).class, class);
    }
    assert_eq!(instance(&scene, &["Late", "Humanoid"]).class, "Humanoid", "the file keeps it in its model");
    let parents: Vec<(f64, String)> = find(&playback["actions"], |a| a["target"] == "Late.Humanoid" && a["parent"].is_string())
        .iter()
        .map(|a| (a["at"].as_f64().unwrap(), a["parent"].as_str().unwrap().to_string()))
        .collect();
    assert!(parents.len() == 2 && parents[0] == (0.0, String::new()), "out at the start: {parents:?}");
    assert!((parents[1].0 - 0.1).abs() < 0.03 && parents[1].1 == "Late", "in when parented: {parents:?}");
    let shown = find(&playback["actions"], |a| a["target"] == "Late.Humanoid" && a["set"]["DisplayDistanceType"].is_number());
    assert!(shown.len() == 1 && shown[0]["set"]["DisplayDistanceType"].as_f64() == Some(0.0) && (shown[0]["at"].as_f64().unwrap() - 0.15).abs() < 0.03, "{playback}");
    assert!(find(&playback["actions"], |a| a["target"] == "Dressed.Humanoid").is_empty(), "one there from the start plays nothing: {playback}");
}

/// DrawImage and DrawRectangle combine as Roblox's ImageCombineType says: a crossfade of two images
/// (the second drawn over the first after its alpha was cut with a Subtract rectangle) lands between them.
#[test]
fn draw_operations_combine_pixels() {
    let (_, _, _, _) = record(
        r#"
        local AssetService = game:GetService("AssetService")
        local Size = Vector2.new(2, 2)
        local function Filled(R, G, B)
            local Image = AssetService:CreateEditableImage({ Size = Size })
            Image:DrawRectangle(Vector2.zero, Size, Color3.fromRGB(R, G, B), 0, Enum.ImageCombineType.Overwrite)
            return Image
        end
        local A, B, Out = Filled(0, 0, 0), Filled(200, 100, 0), Filled(9, 9, 9)
        local Tmp = AssetService:CreateEditableImage({ Size = Size })
        Out:DrawImage(Vector2.zero, A, Enum.ImageCombineType.Overwrite)
        Tmp:DrawImage(Vector2.zero, B, Enum.ImageCombineType.Overwrite)
        Tmp:DrawRectangle(Vector2.zero, Size, Color3.new(0, 0, 0), 0.75, Enum.ImageCombineType.Subtract)
        Out:DrawImage(Vector2.zero, Tmp, Enum.ImageCombineType.BlendSourceOver)
        local Pixel = Out:ReadPixelsBuffer(Vector2.new(1, 1), Vector2.one)
        local R, G, Alpha = buffer.readu8(Pixel, 0), buffer.readu8(Pixel, 1), buffer.readu8(Pixel, 3)
        assert(math.abs(R - 150) <= 1 and math.abs(G - 75) <= 1 and Alpha == 255, `crossfade 0.75: {R} {G} {Alpha}`)
        "#,
        1,
    );
}

/// A Decal's UVOffset and UVScale play back: a sheet flipbook on a flat part steps UVOffset across its
/// cells (a baked sheet), where a recording without them drew the sheet's first cell throughout.
#[test]
fn a_decals_uv_offset_and_scale_play_back() {
    let (playback, _, scene, _) = record(
        r#"
        local Part = Instance.new("Part")
        Part.Name = "Plate"
        local Decal = Instance.new("Decal")
        Decal.UVScale = Vector2.new(4, 4)
        Decal.Parent = Part
        Part.Parent = workspace
        task.delay(0.1, function()
            Decal.UVOffset = Vector2.new(2, 1)
        end)
        "#,
        16,
    );
    match instance(&scene, &["Plate", "Decal"]).properties.get(&"UVScale".into()) {
        Some(Variant::Vector2(scale)) => assert_eq!((scale.x, scale.y), (4.0, 4.0)),
        other => panic!("UVScale: {other:?}"),
    }
    let sets = find(&playback["actions"], |a| a["target"] == "Plate.Decal" && a["set"]["UVOffset"].is_array());
    assert!(sets.len() == 1 && (sets[0]["at"].as_f64().unwrap() - 0.1).abs() < 0.03, "{sets:?}");
    let offset = &sets[0]["set"]["UVOffset"];
    assert_eq!((offset[0].as_f64(), offset[1].as_f64()), (Some(2.0), Some(1.0)), "{offset}");
}

/// An EditableImage shown through other Content properties that take images (a MeshPart's
/// TextureContent, a Decal's ColorMapContent, an ImageLabel's ImageContent) is drawn as a snapshot of
/// its pixels, each later write plays back as the property changing, and an image assigned before
/// it is drawn into, or from an asset, shows what it holds then.
#[test]
fn an_editable_image_reaches_every_image_content_property() {
    let (playback, _, scene, _) = record(
        r#"
        local AssetService = game:GetService("AssetService")
        local Image = AssetService:CreateEditableImage({ Size = Vector2.new(4, 4) })
        -- an Object, not an Instance: ClassName and IsA as Roblox's Object has them
        assert(Image.ClassName == "EditableImage" and Image:IsA("EditableImage") and Image:IsA("Object") and not Image:IsA("Instance"))
        Image:DrawRectangle(Vector2.zero, Image.Size, Color3.fromRGB(10, 20, 30), 0, Enum.ImageCombineType.Overwrite)
        local Part = Instance.new("MeshPart")
        Part.Name = "Skin"
        Part.TextureContent = Content.fromObject(Image)
        local Decal = Instance.new("Decal")
        Decal.ColorMapContent = Content.fromObject(Image)
        Decal.Parent = Part
        local Asset = AssetService:CreateEditableImageAsync(Content.fromUri("rbxassetid://7"))
        local Gui = Instance.new("SurfaceGui")
        local Label = Instance.new("ImageLabel")
        Label.ImageContent = Content.fromObject(Asset)
        Label.Parent = Gui
        Gui.Parent = Part
        Part.Parent = workspace
        -- (a script reads the image's Content back, as a client does; the recording holds the snapshot)
        assert(Part.TextureContent.Object == Image and Part.TextureID == "", "reads the image back")
        task.delay(0.1, function()
            Image:DrawCircle(Vector2.new(2, 2), 3, Color3.fromRGB(250, 0, 0), 0, Enum.ImageCombineType.Overwrite)
        end)
        task.delay(0.15, function()
            Part.TextureContent = Content.fromUri("rbxassetid://2")
        end)
        task.delay(0.2, function()
            Image:DrawRectangle(Vector2.zero, Image.Size, Color3.fromRGB(0, 0, 250), 0, Enum.ImageCombineType.Overwrite)
        end)
        "#,
        16,
    );
    let read = |uri: &str| crate::images::decode(&std::fs::read(uri.strip_prefix("file://").unwrap()).unwrap()).unwrap();
    let uri = |path: &[&str], name: &str| match instance(&scene, path).properties.get(&name.into()) {
        Some(Variant::Content(content)) => match content.value() {
            rbx_dom_weak::types::ContentType::Uri(uri) => uri.clone(),
            other => panic!("{other:?}"),
        },
        other => panic!("{name}: {other:?}"),
    };
    let first = uri(&["Skin"], "TextureContent");
    assert!(first.starts_with("file://"), "{first}");
    assert_eq!(&read(&first).rgba[..4], &[10, 20, 30, 255]);
    // (ColorMapContent is a view of the Decal's Texture, recorded as TextureContent and Texture)
    assert_eq!(uri(&["Skin", "Decal"], "TextureContent"), first, "one snapshot for both users");
    assert_eq!(uri(&["Skin", "SurfaceGui", "ImageLabel"], "ImageContent"), "rbxassetid://7", "an unwritten asset image draws its asset");
    // the circle's write at 0.1 s: both users take the new snapshot; the part's swap at 0.15 s leaves the image
    let part_sets = find(&playback["actions"], |a| a["target"] == "Skin" && a["set"]["TextureContent"].is_string());
    let decal_sets = find(&playback["actions"], |a| a["target"] == "Skin.Decal" && a["set"]["TextureContent"].is_string());
    let at = |a: &Json| a["at"].as_f64().unwrap();
    assert!(part_sets.len() == 2 && (at(part_sets[0]) - 0.1).abs() < 0.03, "{part_sets:?}");
    assert_eq!(part_sets[1]["set"]["TextureContent"], "rbxassetid://2");
    assert!(decal_sets.len() == 2 && (at(decal_sets[1]) - 0.2).abs() < 0.03, "{decal_sets:?}");
    let circle = read(decal_sets[0]["set"]["TextureContent"].as_str().unwrap());
    assert_eq!(&circle.rgba[(2 * 4 + 2) * 4..(2 * 4 + 2) * 4 + 4], &[250, 0, 0, 255], "the circle's middle");
    assert_eq!(&read(decal_sets[1]["set"]["TextureContent"].as_str().unwrap()).rgba[..4], &[0, 0, 250, 255]);
}

/// DrawCircle and DrawLine draw (anti-aliased unless AntiAliasing is Disabled, as a 0.747 client covers their edges) and
/// DrawImageTransformed places a scaled, turned image by its pivot.
#[test]
fn draw_circle_line_and_transformed_images() {
    let (_, _, _, _) = record(
        r#"
        local AssetService = game:GetService("AssetService")
        local function Pixel(Image, X, Y)
            local P = Image:ReadPixelsBuffer(Vector2.new(X, Y), Vector2.one)
            return buffer.readu8(P, 0), buffer.readu8(P, 1), buffer.readu8(P, 2), buffer.readu8(P, 3)
        end
        local Image = AssetService:CreateEditableImage({ Size = Vector2.new(16, 16) })
        Image:DrawCircle(Vector2.new(8, 8), 4, Color3.new(1, 1, 1), 0, Enum.ImageCombineType.Overwrite)
        local R, _, _, A = Pixel(Image, 8, 8)
        assert(R == 255 and A == 255, `inside: {R} {A}`)
        -- (pixel 11, 10 lies 3.6 from the circle's centre pixel: smoothstep(0.4) covered, as a client covers it)
        local _, _, _, Edge = Pixel(Image, 11, 10)
        assert(Edge > 0 and Edge < 255, `a smoothed edge: {Edge}`)
        local _, _, _, Out = Pixel(Image, 14, 8)
        assert(Out == 0, `outside: {Out}`)
        local Hard = AssetService:CreateEditableImage({ Size = Vector2.new(16, 16) })
        Hard:DrawCircle(Vector2.new(8, 8), 4, Color3.new(1, 1, 1), 0, Enum.ImageCombineType.Overwrite, Enum.AntiAliasing.Disabled)
        -- (all of a pixel whose squared distance is at most the radius squared, none past it)
        local _, _, _, HardIn = Pixel(Hard, 11, 10)
        local _, _, _, HardEdge = Pixel(Hard, 12, 11)
        assert(HardIn == 255 and HardEdge == 0, `a hard edge: {HardIn} {HardEdge}`)
        local Line = AssetService:CreateEditableImage({ Size = Vector2.new(16, 16) })
        Line:DrawLine(Vector2.new(0, 5), Vector2.new(15, 5), Color3.new(0, 1, 0), 0, Enum.ImageCombineType.Overwrite)
        local _, G, _, LineA = Pixel(Line, 7, 5)
        assert(G == 255 and LineA == 255, `on the line: {G} {LineA}`)
        local _, _, _, Off = Pixel(Line, 7, 8)
        assert(Off == 0, `off the line: {Off}`)
        local Source = AssetService:CreateEditableImage({ Size = Vector2.new(2, 2) })
        Source:DrawRectangle(Vector2.zero, Vector2.new(2, 2), Color3.new(1, 0, 0), 0, Enum.ImageCombineType.Overwrite)
        local Target = AssetService:CreateEditableImage({ Size = Vector2.new(16, 16) })
        Target:DrawImageTransformed(Vector2.new(8, 8), Vector2.new(4, 4), 45, Source, { SamplingMode = Enum.ResamplerMode.Pixelated })
        local TR, _, _, TA = Pixel(Target, 8, 8)
        assert(TR == 255 and TA == 255, `the pivot lands at the position: {TR} {TA}`)
        local _, _, _, Corner = Pixel(Target, 4, 4)
        assert(Corner == 0, `a corner a 45 degree turn leaves empty: {Corner}`)
        local _, _, _, Tip = Pixel(Target, 8, 3)
        assert(Tip == 255, `the turned square's tip: {Tip}`)
        "#,
        1,
    );
}

/// A class rbx-dom's database does not know (UIShadow) is written with the properties Studio's dump
/// serializes for it and its name, without the attributes and tags rbx-binary cannot write for it.
#[test]
fn a_class_rbx_dom_does_not_know_is_recorded() {
    let (_, _, scene, _) = record(
        r#"
        local Gui = Instance.new("BillboardGui")
        Gui.Name = "Bubble"
        local Plate = Instance.new("Frame")
        Plate.Name = "Plate"
        Plate.Parent = Gui
        local Shadow = Instance.new("UIShadow")
        Shadow.Name = "Glow"
        Shadow.Transparency = 0.55
        Shadow:SetAttribute("Kind", "glow")
        Shadow:AddTag("Glow")
        Shadow.Parent = Plate
        Gui.Parent = workspace
        "#,
        4,
    );
    let shadow = instance(&scene, &["Bubble", "Plate", "Glow"]);
    assert_eq!(shadow.class, "UIShadow");
    assert!(!shadow.properties.contains_key(&"Name".into()), "the name is the instance's, not a property");
    assert!(matches!(shadow.properties.get(&"Transparency".into()), Some(Variant::Float32(t)) if (t - 0.55).abs() < 1e-6));
    assert!(!shadow.properties.contains_key(&"Tags".into()) && !shadow.properties.contains_key(&"Attributes".into()));
}

/// A line typed out through MaxVisibleGraphemes and a glow fading out are recorded as sets.
#[test]
fn typed_text_and_a_fading_glow_are_recorded() {
    let (playback, _, _, _) = record(
        r#"
        local Gui = Instance.new("BillboardGui")
        Gui.Name = "Bubble"
        local Line = Instance.new("TextLabel")
        Line.Name = "Line"
        Line.Text = "Hello"
        Line.MaxVisibleGraphemes = 0
        Line.Parent = Gui
        local Shadow = Instance.new("UIShadow")
        Shadow.Parent = Line
        Gui.Parent = workspace
        task.delay(0.1, function()
            Line.MaxVisibleGraphemes = 3
            Shadow.Transparency = 1
        end)
        "#,
        12,
    );
    let typed = find(&playback["actions"], |a| a["target"] == "Bubble.Line" && a["set"]["MaxVisibleGraphemes"].as_f64() == Some(3.0));
    assert_eq!(typed.len(), 1, "{}", playback["actions"]);
    let faded = find(&playback["actions"], |a| a["target"] == "Bubble.Line.UIShadow" && a["set"]["Transparency"] == 1.0);
    assert_eq!(faded.len(), 1, "{}", playback["actions"]);
}

/// A button's and a text box's text are followed as a label's is: a button's new text and colour after a press, a box's
/// typed text, each recorded as a set (they were kept only as the scene first held them).
#[test]
fn a_buttons_and_a_text_boxs_new_text_is_recorded() {
    let (playback, _, _, _) = record(
        r#"
        local Gui = Instance.new("BillboardGui")
        Gui.Name = "Sign"
        local Button = Instance.new("TextButton")
        Button.Name = "Fire"
        Button.Text = "Press"
        Button.Parent = Gui
        local Box = Instance.new("TextBox")
        Box.Name = "Name"
        Box.Text = ""
        Box.Parent = Gui
        Gui.Parent = workspace
        task.delay(0.1, function()
            Button.Text = "Pressed!"
            Button.TextColor3 = Color3.new(1, 0, 0)
            Box.Text = "Bea"
        end)
        "#,
        12,
    );
    let pressed = find(&playback["actions"], |a| a["target"] == "Sign.Fire" && a["set"]["Text"] == "Pressed!");
    assert_eq!(pressed.len(), 1, "{}", playback["actions"]);
    let coloured = find(&playback["actions"], |a| a["target"] == "Sign.Fire" && a["set"]["TextColor3"].is_array());
    assert_eq!(coloured.len(), 1, "{}", playback["actions"]);
    let typed = find(&playback["actions"], |a| a["target"] == "Sign.Name" && a["set"]["Text"] == "Bea");
    assert_eq!(typed.len(), 1, "{}", playback["actions"]);
}

/// Clones keep their template's UniqueId; the scene gives a repeated one a replacement made from it
/// (rbx-dom would draw a random one), so recording the same run twice writes the same bytes.
#[test]
fn a_scene_of_clones_is_the_same_bytes_each_time() {
    use rbx_dom_weak::{InstanceBuilder, WeakDom, types::UniqueId};
    let scene = || {
        let engine = Engine::new(Options { mode: "play".into(), ..Options::default() }).expect("engine");
        let lua = Lua::new();
        engine_lua::start(&lua, &engine).expect("start");
        let mut model = WeakDom::new(InstanceBuilder::new("DataModel"));
        let template = InstanceBuilder::new("Part").with_name("Template").with_property("UniqueId", Variant::UniqueId(UniqueId::new(7, 1000, 99)));
        let root = model.root_ref();
        model.insert(root, template);
        let storage = crate::services::get_service(&engine, engine.world().game, "ReplicatedStorage").unwrap();
        crate::project::convert_instances(&engine, &model, model.root().children(), Some(storage));
        let recorder = Recorder::install(&engine, 60.0);
        let script = {
            let mut state = engine.state.borrow_mut();
            let class = engine.reflection.class_id("ModuleScript").unwrap();
            crate::instance::create_named(&mut state, &engine.reflection, class, "Harness")
        };
        let env = engine_lua::modules::environment(&lua, &engine, script).expect("environment");
        let source = r#"for Index = 1, 3 do local Copy = game.ReplicatedStorage.Template:Clone() Copy.Name = "Copy" .. Index Copy.Parent = workspace end"#;
        let function = lua.load(source).set_name("=Harness").set_environment(env).into_function().expect("compile");
        engine_lua::globals::call(&lua, &engine, function, LuaMultiValue::new()).expect("call");
        recorder.sample(&engine, 0);
        let out = std::env::temp_dir().join(format!("ree-scene-bytes-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        recorder.write(&engine, &out, Map::new()).expect("write");
        let bytes = std::fs::read(out.join("scene.rbxm")).unwrap();
        let _ = std::fs::remove_dir_all(&out);
        drop(lua);
        engine.teardown();
        bytes
    };
    let first = scene();
    assert_eq!(first, scene(), "the same scene bytes");
    let dom = rbx_binary::from_reader(first.as_slice()).expect("scene.rbxm");
    // (the copies: the scene's roots but its Players, which holds the local player, its StarterGui, the core GUI switches, and its
    // Lighting, the run's, which no place lights: written without a UniqueId)
    let ids: std::collections::HashSet<String> = dom.root().children().iter().map(|r| dom.get_by_ref(*r).unwrap()).filter(|root| !matches!(root.class.as_str(), "Players" | "StarterGui" | "Lighting")).map(|root| format!("{:?}", root.properties.get(&"UniqueId".into()))).collect();
    assert_eq!(ids.len(), 3, "each copy has its own UniqueId: {ids:?}");
}

/// The recorder walks the world only after something was parented (the dom's structure version): a
/// run that moves, adds, reparents, destroys and brings back instances among frames where nothing is
/// parented records what walking every frame records.
#[test]
fn skipping_the_walk_in_frames_nothing_was_parented_records_the_same() {
    let source = r#"
        local Lighting = game:GetService("Lighting")
        local RunService = game:GetService("RunService")
        local Mover = Instance.new("Part")
        Mover.Name = "Mover"
        Mover.Anchored = true
        Mover.Parent = workspace
        local Elapsed = 0
        RunService.Heartbeat:Connect(function(Step)
            Elapsed += Step
            Mover.CFrame = CFrame.new(Elapsed * 10, 2, 0)
            Mover.Transparency = math.min(Elapsed, 0.9)
        end)
        local Holder = Instance.new("Folder")
        Holder.Name = "Holder"
        local Other = Instance.new("Folder")
        Other.Name = "Other"
        Other.Parent = workspace
        local Kept = Instance.new("Part")
        Kept.Name = "Kept"
        Kept.Anchored = true
        Kept.Parent = Holder
        local Emitter = Instance.new("ParticleEmitter")
        Emitter.Parent = Kept
        task.delay(0.1, function() Holder.Parent = workspace end)
        task.delay(0.15, function()
            local Light = Instance.new("ColorCorrectionEffect")
            Light.Parent = Lighting
        end)
        task.delay(0.2, function() Kept.Parent = Other Emitter:Emit(5) end)
        task.delay(0.25, function() Holder:Destroy() end)
        task.delay(0.3, function() Kept.Parent = nil end)
        task.delay(0.35, function() Kept.Parent = workspace Kept.Color = Color3.new(1, 0, 0) end)
    "#;
    let skipping = record_with(source, 40, false);
    let walking = record_with(source, 40, true);
    assert_eq!(skipping.0, walking.0, "playback");
    assert_eq!(skipping.1, walking.1, "events");
    assert_eq!(skipping.3, walking.3, "summary");
    assert_eq!(skipping.4, walking.4, "scene.rbxm");
    assert!(skipping.0.to_string().contains("Kept"), "{}", skipping.0);
}

/// `--frame-times`: the listed moments up to --seconds, then one every 1 / --fps.
#[test]
fn frame_times_replay_a_take_then_go_on_at_the_frame_rate() {
    let args = |frame_times: Option<Vec<f64>>| super::run::RecordArgs {
        engine: crate::launch::Args::default(),
        harness: String::new(),
        harness_text: None,
        out: None,
        seconds: 0.1,
        fps: 60.0,
        context: None,
        model_assets: Default::default(),
        animations: Vec::new(),
        frame_times,
        script_timeout: None,
        script_timeouts: None,
        max_wall_seconds: None,
        max_output_bytes: None,
        timing_check: false,
        clock_probe: None,
        latency: None,
        record_server: false,
        record_client: None,
    };
    let round = |times: Vec<f64>| times.into_iter().map(|t| (t * 1e4).round() / 1e4).collect::<Vec<_>>();
    assert_eq!(round(args(Some(vec![0.03, 0.05])).frame_schedule()), vec![0.03, 0.05, 0.0667, 0.0833, 0.1]);
    assert_eq!(round(args(Some(vec![0.04, 0.2])).frame_schedule()), vec![0.04, 0.0567, 0.0733, 0.09]);
    assert_eq!(args(None).frame_schedule().len(), 6);
}

#[test]
fn a_part_physics_moves_marks_where_its_motion_turns_physical() {
    let (playback, _, _, _) = record(
        r#"
        local Falling = Instance.new("Part")
        Falling.Name = "Falling"
        Falling.Anchored = true
        Falling.CanCollide = false
        Falling.CFrame = CFrame.new(0, 100, 0)
        Falling.Parent = workspace
        local Moved = Instance.new("Part")
        Moved.Name = "Moved"
        Moved.Anchored = true
        Moved.Parent = workspace
        task.delay(0.1, function()
            Falling.CFrame = CFrame.new(5, 100, 0)
            Moved.CFrame = CFrame.new(0, 10, 0)
        end)
        task.delay(0.25, function()
            Falling.Anchored = false
        end)
        local Steered = Instance.new("Part")
        Steered.Name = "Steered"
        Steered.CanCollide = false
        Steered.CFrame = CFrame.new(20, 100, 0)
        Steered.Parent = workspace
        task.delay(0.3, function()
            Steered.CFrame = CFrame.new(20, 100, 0)
        end)
        "#,
        36,
    );
    let falling = find(&playback["motion"], |m| m["target"] == "Falling");
    assert_eq!(falling.len(), 1, "{}", playback["motion"]);
    let from = falling[0]["physicsFrom"].as_f64().expect("no physicsFrom");
    assert!((0.24..0.32).contains(&from), "physics from {from}");
    let last = falling[0]["keys"].as_array().unwrap().last().unwrap();
    assert!(last["cframe"][1].as_f64().unwrap() < 99.0, "it did not fall: {last}");
    let moved = find(&playback["motion"], |m| m["target"] == "Moved");
    assert!(moved[0].get("physicsFrom").is_none(), "a scripted move marked physical");
    // a falling part a script moves too: its locked particles go with the script's moves
    let steered = find(&playback["motion"], |m| m["target"] == "Steered");
    assert_eq!(steered.len(), 1, "{}", playback["motion"]);
    assert!(steered[0].get("physicsFrom").is_none(), "a steered fall marked physical: {}", steered[0]);
}

/// Each `emit` action carries where its emitter was at the call (`cframe`, `partSize`): an attachment moved to four corners in
/// one frame, emitting after each move, records four bursts at four corners, and a part resized and moved between two emits
/// records each over the part as it was then. The frame's motion holds only the last place. (A client spawns all of a frame's
/// bursts from where the emitter is at the frame's particle step, ror P20; ror reads that from the recording at the action's
/// time.)
#[test]
fn each_emit_leaves_from_where_its_emitter_was_at_the_call() {
    let (playback, _, _, summary) = record(
        r#"
        local Plate = Instance.new("Part")
        Plate.Name = "Plate"
        Plate.Anchored = true
        Plate.Transparency = 1
        Plate.CFrame = CFrame.new(0, 2, 0)
        Plate.Parent = workspace
        local Corner = Instance.new("Attachment")
        Corner.Name = "Corner"
        Corner.Parent = Plate
        local Burst = Instance.new("ParticleEmitter")
        Burst.Name = "Burst"
        Burst.Rate = 0
        Burst.Parent = Corner
        local Field = Instance.new("Part")
        Field.Name = "Field"
        Field.Anchored = true
        Field.Transparency = 1
        Field.Parent = workspace
        local Lift = Instance.new("ParticleEmitter")
        Lift.Name = "Lift"
        Lift.Rate = 0
        Lift.Parent = Field
        task.delay(0.1, function()
            for _, corner in { Vector3.new(-6, 0, -4), Vector3.new(6, 0, -4), Vector3.new(6, 0, 4), Vector3.new(-6, 0, 4) } do
                Corner.WorldPosition = corner
                Burst:Emit(8)
            end
            Field.Size = Vector3.new(12, 0.1, 8)
            Field.CFrame = CFrame.new(0, 0.2, 0)
            Lift:Emit(3)
            Field.Size = Vector3.new(4, 0.1, 4)
            Field.CFrame = CFrame.new(10, 0.2, 0) * CFrame.Angles(0, math.pi / 2, 0)
            Lift:Emit(5)
        end)
        "#,
        12,
    );
    let bursts = find(&playback["actions"], |a| a["target"] == "Plate.Corner.Burst" && a["emit"].is_number());
    assert_eq!(bursts.len(), 4, "{}", playback["actions"]);
    let at = bursts[0]["at"].as_f64().unwrap();
    assert!((at - 0.1).abs() < 0.02, "emitted at {at}");
    let corners: Vec<[f64; 3]> = bursts
        .iter()
        .map(|burst| {
            assert_eq!(burst["at"].as_f64(), Some(at), "the four bursts are one frame's");
            assert_eq!(burst["emit"], 8);
            assert!(burst.get("partSize").is_none(), "an attachment has no size: {burst}");
            let cframe = burst["cframe"].as_array().unwrap_or_else(|| panic!("no cframe: {burst}"));
            assert_eq!(cframe.len(), 12);
            let rotation: Vec<f64> = cframe[3..].iter().map(|v| v.as_f64().unwrap()).collect();
            assert_eq!(rotation, [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]);
            [cframe[0].as_f64().unwrap(), cframe[1].as_f64().unwrap(), cframe[2].as_f64().unwrap()]
        })
        .collect();
    assert_eq!(corners, [[-6.0, 0.0, -4.0], [6.0, 0.0, -4.0], [6.0, 0.0, 4.0], [-6.0, 0.0, 4.0]]);
    // the attachment's own track holds the frame's last place only
    let corner = find(&playback["motion"], |m| m["target"] == "Plate.Corner");
    let last = corner[0]["keys"].as_array().unwrap().last().unwrap()["cframe"].clone();
    assert_eq!((last[0].as_f64(), last[2].as_f64()), (Some(-6.0), Some(4.0)), "{last}");
    // the part's emitter: each burst over the part as it was at its call
    let lifts = find(&playback["actions"], |a| a["target"] == "Field.Lift" && a["emit"].is_number());
    assert_eq!(lifts.len(), 2, "{}", playback["actions"]);
    assert_eq!(lifts[0]["emit"], 3);
    assert_eq!(lifts[0]["partSize"], serde_json::json!([12.0, 0.1, 8.0]));
    assert_eq!(lifts[0]["cframe"], serde_json::json!([0.0, 0.2, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]));
    assert_eq!(lifts[1]["emit"], 5);
    assert_eq!(lifts[1]["partSize"], serde_json::json!([4.0, 0.1, 4.0]));
    let turned = lifts[1]["cframe"].as_array().unwrap();
    assert_eq!((turned[0].as_f64(), turned[5].as_f64(), turned[9].as_f64()), (Some(10.0), Some(1.0), Some(-1.0)), "{}", lifts[1]);
    assert_eq!(summary["emits"], 6);
}

/// An instance reference written after the instance appeared plays as a `set` naming the referenced
/// instance's path (none: null): a beam parented first and given its attachments later, then one of
/// them taken away; a trail given its ends a frame after it appeared; a model given its PrimaryPart.
/// References written before the frame ends are in the file, as before.
#[test]
fn references_written_after_an_instance_appears_play_back() {
    let (playback, _, scene, _) = record(
        r#"
        local Holder = Instance.new("Part")
        Holder.Name = "Holder"
        Holder.Anchored = true
        Holder.Transparency = 1
        Holder.Parent = workspace
        local A = Instance.new("Attachment")
        A.Name = "A"
        A.Position = Vector3.new(-4, 0, 0)
        A.Parent = Holder
        local B = Instance.new("Attachment")
        B.Name = "B"
        B.Position = Vector3.new(4, 0, 0)
        B.Parent = Holder
        -- given its ends in the frame it appears: the file holds them
        local Early = Instance.new("Beam")
        Early.Name = "Early"
        Early.Parent = Holder
        Early.Attachment0 = A
        Early.Attachment1 = B
        local Beam = Instance.new("Beam")
        Beam.Name = "Beam"
        Beam.Parent = Holder
        local Trail = Instance.new("Trail")
        Trail.Name = "Trail"
        Trail.Parent = Holder
        local Model = Instance.new("Model")
        Model.Name = "Rig"
        local Root = Instance.new("Part")
        Root.Name = "Root"
        Root.Anchored = true
        Root.Parent = Model
        Model.Parent = workspace
        -- an attachment that comes into the world later
        local Late = Instance.new("Attachment")
        Late.Name = "Late"
        task.delay(0.05, function()
            Beam.Attachment0 = A
            Beam.Attachment1 = B
            Trail.Attachment0 = A
            Trail.Attachment1 = Late
            Model.PrimaryPart = Root
        end)
        task.delay(0.1, function()
            Late.Parent = Holder
        end)
        task.delay(0.2, function()
            Beam.Attachment1 = nil
            Beam.Attachment1 = B
            Beam.Attachment1 = nil
        end)
        "#,
        20,
    );
    let sets = |target: &str, property: &str| -> Vec<(f64, Json)> {
        find(&playback["actions"], |a| a["target"] == target && a["set"].get(property).is_some()).iter().map(|a| (a["at"].as_f64().unwrap(), a["set"][property].clone())).collect()
    };
    let attachment0 = sets("Holder.Beam", "Attachment0");
    assert_eq!(attachment0.len(), 1, "{}", playback["actions"]);
    assert!((attachment0[0].0 - 0.05).abs() < 0.02 && attachment0[0].1 == "Holder.A", "{attachment0:?}");
    let attachment1 = sets("Holder.Beam", "Attachment1");
    assert_eq!(attachment1.len(), 2, "{attachment1:?}");
    assert_eq!(attachment1[0].1, "Holder.B");
    // taken away, back and away again in one frame: the frame's last
    assert!((attachment1[1].0 - 0.2).abs() < 0.02 && attachment1[1].1.is_null(), "{attachment1:?}");
    assert_eq!(sets("Holder.Trail", "Attachment0")[0].1, "Holder.A");
    // named before it was in the world: its path, which the file has from where it appeared
    assert_eq!(sets("Holder.Trail", "Attachment1")[0].1, "Holder.Late");
    assert_eq!(sets("Rig", "PrimaryPart")[0].1, "Rig.Root");
    assert!(sets("Holder.Early", "Attachment0").is_empty() && sets("Holder.Early", "Attachment1").is_empty(), "{}", playback["actions"]);
    let early = instance(&scene, &["Holder", "Early"]);
    let a = instance(&scene, &["Holder", "A"]).referent();
    assert_eq!(early.properties.get(&rbx_dom_weak::ustr("Attachment0")), Some(&Variant::Ref(a)));
    // the later beam's file has none
    let beam = instance(&scene, &["Holder", "Beam"]);
    assert!(beam.properties.get(&rbx_dom_weak::ustr("Attachment0")).is_none_or(|value| *value == Variant::Ref(rbx_dom_weak::types::Ref::none())));
}

/// Context.TraceWrites reports the Luau line behind a Parent write and a listed property write, whether the
/// write entered or left the Workspace, and nothing for a write the engine made (Debris).
#[test]
fn trace_writes_names_the_line_of_each_write() {
    let root = std::env::temp_dir().join(format!("ree-trace-test-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    std::fs::create_dir_all(&root).unwrap();
    let harness = root.join("Trace.luau");
    std::fs::write(
        &harness,
        "return function(Context)\n\
         local Drain = Context.TraceWrites({'Size'}, 2)\n\
         local Part = Instance.new('Part')\n\
         local Model = Instance.new('Model')\n\
         Part.Parent = Model\n\
         Model.Parent = workspace\n\
         Part.Size = Vector3.new(3, 3, 3)\n\
         Part.Transparency = 0.5\n\
         Model.Parent = nil\n\
         local Out = {}\n\
         for _, W in Drain() do\n\
         table.insert(Out, W.Kind .. ' ' .. W.Instance.Name .. ' ' .. tostring(W.Add) .. ' ' .. tostring(W.Remove) .. ' ' .. (W.Property or '-') .. ' ' .. (W.Stack[1] or 'none'))\n\
         end\n\
         print(table.concat(Out, '|'))\n\
         end",
    )
    .unwrap();
    let engine = Engine::new(Options { mode: "play".into(), ..Options::default() }).expect("engine");
    let emulator = crate::Emulator::start(engine, &crate::mount::ProjectSpec::default()).expect("emulator");
    let args = super::run::RecordArgs {
        engine: crate::launch::Args::default(),
        harness: harness.to_string_lossy().into_owned(),
        harness_text: None,
        out: None,
        seconds: 1.0 / 60.0,
        fps: 60.0,
        context: None,
        model_assets: Default::default(),
        animations: Vec::new(),
        frame_times: None,
        script_timeout: None,
        script_timeouts: None,
        max_wall_seconds: None,
        max_output_bytes: None,
        timing_check: false,
        clock_probe: None,
        latency: None,
        record_server: false,
        record_client: None,
    };
    let ran = super::run::run(&emulator.lua, &emulator.engine, &args, None).expect("run");
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(ran.status, "ok", "{:?}", ran.failure);
    let lines: Vec<String> = emulator.output().iter().map(|line| line.message.clone()).collect();
    // (Part into Model and Model into Workspace and out are Parent writes; only the Size write is listed;
    // each names its line, 5 7 6 9 of the harness, and Add / Remove tell the world's)
    let entries: Vec<&str> = lines.last().expect("output").split('|').collect();
    assert_eq!(entries.len(), 4, "{lines:?}");
    assert!(entries[0].starts_with("parent Part false false - ") && entries[0].ends_with(":5"), "{entries:?}");
    assert!(entries[1].starts_with("parent Model true false - ") && entries[1].ends_with(":6"), "{entries:?}");
    assert!(entries[2].starts_with("property Part nil nil Size ") && entries[2].ends_with(":7"), "{entries:?}");
    assert!(entries[3].starts_with("parent Model false true - ") && entries[3].ends_with(":9"), "{entries:?}");
}
/// Context.TraceWrites({'*'}) reports every property write that changes a value, and SetAttribute, with the line of
/// each: CastShadow, a Motor6D's C0, a Color and an attribute; a write of the value a property already holds and an
/// attribute set to what it was report nothing.
#[test]
fn trace_writes_star_names_every_property_and_attribute_write() {
    let root = std::env::temp_dir().join(format!("ree-trace-star-test-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    std::fs::create_dir_all(&root).unwrap();
    let harness = root.join("TraceStar.luau");
    std::fs::write(
        &harness,
        "return function(Context)\n\
         local Drain = Context.TraceWrites({'*'}, 2)\n\
         local Part = Instance.new('Part')\n\
         local Joint = Instance.new('Motor6D')\n\
         Drain()\n\
         Part.CastShadow = false\n\
         Part.CastShadow = false\n\
         Joint.C0 = CFrame.new(1, 2, 3)\n\
         Part.Color = Color3.new(1, 0, 0)\n\
         Part:SetAttribute('Tier', 2)\n\
         Part:SetAttribute('Tier', 2)\n\
         Part:SetAttribute('Tier', nil)\n\
         local Out = {}\n\
         for _, W in Drain() do\n\
         table.insert(Out, W.Kind .. ' ' .. W.Instance.ClassName .. ' ' .. (W.Property or '-') .. ' ' .. (W.Stack[1] or 'none'))\n\
         end\n\
         print(table.concat(Out, '|'))\n\
         end",
    )
    .unwrap();
    let engine = Engine::new(Options { mode: "play".into(), ..Options::default() }).expect("engine");
    let emulator = crate::Emulator::start(engine, &crate::mount::ProjectSpec::default()).expect("emulator");
    let args = super::run::RecordArgs {
        engine: crate::launch::Args::default(),
        harness: harness.to_string_lossy().into_owned(),
        harness_text: None,
        out: None,
        seconds: 1.0 / 60.0,
        fps: 60.0,
        context: None,
        model_assets: Default::default(),
        animations: Vec::new(),
        frame_times: None,
        script_timeout: None,
        script_timeouts: None,
        max_wall_seconds: None,
        max_output_bytes: None,
        timing_check: false,
        clock_probe: None,
        latency: None,
        record_server: false,
        record_client: None,
    };
    let ran = super::run::run(&emulator.lua, &emulator.engine, &args, None).expect("run");
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(ran.status, "ok", "{:?}", ran.failure);
    let lines: Vec<String> = emulator.output().iter().map(|line| line.message.clone()).collect();
    // (the repeated CastShadow and the repeated attribute change nothing; lines 6, 8, 9, 10 and 12 of the harness)
    let entries: Vec<&str> = lines.last().expect("output").split('|').collect();
    assert_eq!(entries.len(), 5, "{lines:?}");
    assert!(entries[0].starts_with("property Part CastShadow ") && entries[0].ends_with(":6"), "{entries:?}");
    assert!(entries[1].starts_with("property Motor6D C0 ") && entries[1].ends_with(":8"), "{entries:?}");
    assert!(entries[2].starts_with("property Part Color ") && entries[2].ends_with(":9"), "{entries:?}");
    assert!(entries[3].starts_with("attribute Part Tier ") && entries[3].ends_with(":10"), "{entries:?}");
    assert!(entries[4].starts_with("attribute Part Tier ") && entries[4].ends_with(":12"), "{entries:?}");
}
/// Context.ProfilePhase names the phase of the allocation profile from there on: the harness's setup stays under
/// `startup`, what it names `steady` is read apart from the frame loop's `frames` before it.
#[test]
fn profile_phase_splits_the_allocation_profile() {
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let root = std::env::temp_dir().join(format!("ree-phase-test-{}-{stamp}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let harness = root.join("Phase.luau");
    std::fs::write(
        &harness,
        "local Keep = {}\n\
         local function Setup() for I = 1, 2000 do Keep[1] = {I, I, I, I} end end\n\
         local function Frame() for I = 1, 3000 do Keep[1] = {I, I} end end\n\
         local function Steady() for I = 1, 4000 do Keep[1] = {I, I, I, I, I, I} end end\n\
         return function(Context)\n\
         local RunService = game:GetService('RunService')\n\
         Setup()\n\
         RunService.Heartbeat:Wait()\n\
         Frame()\n\
         Context.ProfilePhase('steady')\n\
         RunService.Heartbeat:Wait()\n\
         Steady()\n\
         end",
    )
    .unwrap();
    let profile = root.join("alloc");
    let engine = Engine::new(Options { mode: "play".into(), ..Options::default() }).expect("engine");
    let emulator = crate::Emulator::start(engine, &crate::mount::ProjectSpec::default()).expect("emulator");
    crate::luau_profile::begin_allocations(profile.clone(), 1);
    let guard = crate::luau_profile::ProfileGuard;
    crate::luau_profile::hook_allocations(&emulator.lua);
    let args = super::run::RecordArgs {
        engine: crate::launch::Args::default(),
        harness: harness.to_string_lossy().into_owned(),
        harness_text: None,
        out: None,
        seconds: 1.0,
        fps: 30.0,
        context: None,
        model_assets: Default::default(),
        animations: Vec::new(),
        frame_times: None,
        script_timeout: None,
        script_timeouts: None,
        max_wall_seconds: None,
        max_output_bytes: None,
        timing_check: false,
        clock_probe: None,
        latency: None,
        record_server: false,
        record_client: None,
    };
    let ran = super::run::run(&emulator.lua, &emulator.engine, &args, None).expect("run");
    drop(guard);
    assert_eq!(ran.status, "ok", "{:?}", ran.failure);
    let text = std::fs::read_to_string(&profile).expect("profile");
    let _ = std::fs::remove_dir_all(&root);
    // bytes the harness's functions allocated, by the phase at the head of their stacks
    let bytes = |phase: &str, function: &str| -> u64 {
        text.lines()
            .filter(|line| line.starts_with(&format!("{phase};")) && line.contains(&format!(";{function} ")))
            .filter_map(|line| line.rsplit_once(' ').and_then(|row| row.1.parse::<u64>().ok()))
            .sum()
    };
    assert!(bytes("startup", "Setup") > 100_000, "{text}");
    assert!(bytes("frames", "Frame") > 100_000, "{text}");
    assert!(bytes("steady", "Steady") > 200_000, "{text}");
    assert_eq!(bytes("steady", "Setup") + bytes("steady", "Frame") + bytes("frames", "Steady") + bytes("startup", "Steady"), 0, "{text}");
}

/// Context.Census files live threads, connections, handler runs, pending timers and instances under the line
/// that made them; what was let go (a finished thread, a disconnected handler, a Destroyed folder) is not
/// counted.
#[test]
fn census_names_the_line_behind_what_accumulates() {
    let root = std::env::temp_dir().join(format!("ree-census-test-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    std::fs::create_dir_all(&root).unwrap();
    let harness = root.join("Census.luau");
    std::fs::write(
        &harness,
        "local Kept = {}\n\
         return function(Context)\n\
         local Take = Context.Census(1)\n\
         local RunService = game:GetService('RunService')\n\
         for I = 1, 3 do\n\
         RunService.Heartbeat:Connect(function() end)\n\
         task.spawn(function() while true do task.wait(1) end end)\n\
         task.delay(100, function() end)\n\
         table.insert(Kept, coroutine.create(function() coroutine.yield() end))\n\
         local Folder = Instance.new('Folder') Folder.Name = 'Kept' Folder.Parent = workspace\n\
         task.spawn(function() end)\n\
         local Gone = RunService.Heartbeat:Connect(function() end)\n\
         local Dropped = Instance.new('Folder') Dropped.Parent = workspace\n\
         task.wait(0.5)\n\
         Gone:Disconnect() Dropped:Destroy()\n\
         end\n\
         print(Take())\n\
         end",
    )
    .unwrap();
    let engine = Engine::new(Options { mode: "play".into(), ..Options::default() }).expect("engine");
    let emulator = crate::Emulator::start(engine, &crate::mount::ProjectSpec::default()).expect("emulator");
    let args = super::run::RecordArgs {
        engine: crate::launch::Args::default(),
        harness: harness.to_string_lossy().into_owned(),
        harness_text: None,
        out: None,
        seconds: 2.0,
        fps: 60.0,
        context: None,
        model_assets: Default::default(),
        animations: Vec::new(),
        frame_times: None,
        script_timeout: None,
        script_timeouts: None,
        max_wall_seconds: None,
        max_output_bytes: None,
        timing_check: false,
        clock_probe: None,
        latency: None,
        record_server: false,
        record_client: None,
    };
    let ran = super::run::run(&emulator.lua, &emulator.engine, &args, None).expect("run");
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(ran.status, "ok", "{:?}", ran.failure);
    let lines: Vec<String> = emulator.output().iter().map(|line| line.message.clone()).collect();
    let census: Json = serde_json::from_str(lines.last().expect("output")).expect("census json");
    let rows = |key: &str| census[key].as_array().cloned().unwrap_or_default();
    let line = |row: &Json, column: usize| row[column].as_str().unwrap_or("").rsplit(':').next().unwrap_or("").to_string();
    let count = |row: &Json| row.as_array().and_then(|r| r.last()).and_then(Json::as_u64).unwrap_or(0);
    // threads: [site, fn, at, status, held, count]
    let threads = rows("threads");
    let thread = |site: &str| threads.iter().find(|row| line(row, 0) == site).cloned();
    let looping = thread("7").expect("the loop's thread");
    assert_eq!((looping[2].as_str().map(|at| at.ends_with(":7")), looping[3].as_str(), looping[4].as_str(), count(&looping)), (Some(true), Some("suspended"), Some("timer"), 3), "{threads:?}");
    let delayed = thread("8").expect("the delayed thread");
    assert_eq!((delayed[4].as_str(), count(&delayed)), (Some("delay"), 3), "{threads:?}");
    let kept = thread("9").expect("the script-held coroutine");
    assert_eq!((kept[4].as_str(), count(&kept)), (Some(""), 3), "{threads:?}");
    assert!(thread("11").is_none(), "a finished thread is not counted: {threads:?}");
    // connections: [site, fn, signal, class, count]; the disconnected one is gone
    let connections = rows("connections");
    assert_eq!(connections.len(), 1, "{connections:?}");
    assert_eq!((line(&connections[0], 0), connections[0][2].as_str(), connections[0][3].as_str(), count(&connections[0])), ("6".to_string(), Some("Heartbeat"), Some("RunService"), 3));
    // runs since the call: each connection ran every Heartbeat it was connected for
    let runs = rows("runs");
    let ran_at = |site: &str| runs.iter().filter(|row| line(row, 0) == site).map(count).sum::<u64>();
    assert!(ran_at("6") > 100 && ran_at("12") > 50, "{runs:?}");
    // timers: [kind, at or fn, count, latest due]
    let timers = rows("timers");
    assert!(timers.iter().any(|row| row[0] == "delay" && line(row, 1) == "8" && row[2].as_u64() == Some(3)), "{timers:?}");
    // instances: [class, root, count]
    let instances = rows("instances");
    let folders: u64 = instances.iter().filter(|row| row[0] == "Folder" && row[1].as_str().is_some_and(|r| r.starts_with("Workspace"))).map(count).sum();
    assert_eq!(folders, 3, "{instances:?}");
}

/// Context.Holders names what keeps each orphan tree alive: a module table's field (the Luau way, printed from its
/// seed), another instance's property, and nothing for a tree no one holds (freed, so not listed); a tree whose
/// property holder let go is freed by the next report.
#[test]
fn holders_name_what_keeps_an_orphan_tree_alive() {
    let root = std::env::temp_dir().join(format!("ree-holders-test-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    std::fs::create_dir_all(&root).unwrap();
    let harness = root.join("Holders.luau");
    std::fs::write(
        &harness,
        "local Table = {}\n\
         return function(Context)\n\
         Table.Part = Instance.new('Part') Table.Part.Name = 'Planted'\n\
         local Model = Instance.new('Model') Model.Name = 'Owner' Table.Model = Model\n\
         local Primary = Instance.new('Part') Primary.Name = 'Planted'\n\
         Model.PrimaryPart = Primary\n\
         local Value = Instance.new('ObjectValue') Value.Parent = workspace Value.Value = Instance.new('Part')\n\
         Value.Value.Name = 'Planted'\n\
         for I = 1, 5 do Instance.new('Part').Name = 'Planted' end\n\
         local Report = game:GetService('HttpService'):JSONDecode(Context.Holders({'Part Planted'}, 2))\n\
         print(game:GetService('HttpService'):JSONEncode(Report))\n\
         Value.Value = nil\n\
         local Again = game:GetService('HttpService'):JSONDecode(Context.Holders({'Part Planted'}, 2, true))\n\
         print(game:GetService('HttpService'):JSONEncode(Again))\n\
         end",
    )
    .unwrap();
    let engine = Engine::new(Options { mode: "play".into(), ..Options::default() }).expect("engine");
    let emulator = crate::Emulator::start(engine, &crate::mount::ProjectSpec::default()).expect("emulator");
    let args = super::run::RecordArgs {
        engine: crate::launch::Args::default(),
        harness: harness.to_string_lossy().into_owned(),
        harness_text: None,
        out: None,
        seconds: 1.0,
        fps: 60.0,
        context: None,
        model_assets: Default::default(),
        animations: Vec::new(),
        frame_times: None,
        script_timeout: None,
        script_timeouts: None,
        max_wall_seconds: None,
        max_output_bytes: None,
        timing_check: false,
        clock_probe: None,
        latency: None,
        record_server: false,
        record_client: None,
    };
    let ran = super::run::run(&emulator.lua, &emulator.engine, &args, None).expect("run");
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(ran.status, "ok", "{:?}", ran.failure);
    let lines: Vec<String> = emulator.output().iter().map(|line| line.message.clone()).collect();
    let reports: Vec<Json> = lines.iter().filter_map(|line| serde_json::from_str(line).ok()).filter(|report: &Json| report["type"] == "holders").collect();
    assert_eq!(reports.len(), 2, "{lines:?}");
    let group = &reports[0]["groups"][0];
    // Table.Part (the module's table), Owner's PrimaryPart and the ObjectValue's part; the five dropped parts are gone
    assert_eq!(group["roots"], 3, "{group}");
    assert_eq!(group["explained"]["lua"], 1, "{group}");
    assert_eq!(group["explained"]["property"], 2, "{group}");
    assert!(group["ways"][0]["way"].as_str().is_some_and(|way| way.contains("upvalue") && way.contains("[\"Part\"]")), "{group}");
    let holders: Vec<&str> = group["otherHolders"].as_array().unwrap().iter().filter_map(|holder| holder["example"].as_str()).collect();
    assert!(holders.iter().any(|holder| holder.contains("PrimaryPart")), "{holders:?}");
    assert!(holders.iter().any(|holder| holder.contains("ObjectValue") && holder.contains("Value")), "{holders:?}");
    // The ObjectValue let go: that part is freed before the second report lists anything, and the others stay
    let again = &reports[1]["groups"][0];
    assert_eq!(again["roots"], 2, "{again}");
    assert_eq!(again["explained"]["unexplained"], serde_json::Value::Null, "{again}");
}

/// Context.SetRandomSeed(Seed) restarts math.random and the unseeded Random.new() sequence from that seed, so one
/// service varies its runs by seed; a server mount gives scripts and folders the Studio names of the project's
/// name map ([`crate::project::STUDIO_NAME_MAP`]: names a file system cannot hold), and a client mount keeps the file names.
#[test]
fn a_harness_reseeds_its_run_and_a_server_mount_takes_studio_names() {
    let root = std::env::temp_dir().join(format!("ree-seed-names-test-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    let write = |relative: &str, text: &str| {
        let file = root.join(relative);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    };
    write("place/ServerScriptService/Handlers/A.B.C/init.luau", "return 'handler'");
    write("place/ServerScriptService/Handlers/A.B.C/Events.luau", "return 'events'");
    write("place/ServerScriptService/Handlers/Gaze Stone.luau", "return 'gaze'");
    let entry = |disk: &str, studio: &[&str]| format!("\"{disk}\": {{ \"studioPathParts\": [{}] }}", studio.iter().map(|part| format!("\"{part}\"")).collect::<Vec<_>>().join(", "));
    write(
        crate::project::STUDIO_NAME_MAP,
        &format!(
            "{{ \"version\": 1, \"files\": {{ {}, {}, {}, {} }} }}",
            entry("place/ServerScriptService/Handlers/A.B.C/init.luau", &["place", "ServerScriptService", "Handlers", "A.B.C.", "init.luau"]),
            entry("place/ServerScriptService/Handlers/A.B.C/Events.luau", &["place", "ServerScriptService", "Handlers", "A.B.C.", "Events.luau"]),
            entry("place/ServerScriptService/Handlers/Gaze Stone.luau", &["place", "ServerScriptService", "Handlers", "Gaze: Stone.luau"]),
            entry("other/ServerScriptService/Handlers/Elsewhere.luau", &["other", "ServerScriptService", "Handlers", "Else: where.luau"]),
        ),
    );
    write(
        "Harness.luau",
        "return function(Context)\n\
         local function Draw() return `{math.random(1, 1000000)} {Random.new():NextInteger(1, 1000000)} {Random.new():NextInteger(1, 1000000)}` end\n\
         Context.SetRandomSeed(7)\n\
         local First = Draw()\n\
         Context.SetRandomSeed(7)\n\
         local Again = Draw()\n\
         Context.SetRandomSeed(8)\n\
         local Other = Draw()\n\
         print('seeds', First == Again, First ~= Other, pcall(Context.SetRandomSeed, 0 / 0))\n\
         local Names = {}\n\
         for _, Child in game:GetService('ServerScriptService').Handlers:GetChildren() do table.insert(Names, Child.Name) end\n\
         table.sort(Names)\n\
         print('names', table.concat(Names, ','))\n\
         end",
    );
    let place = root.join("place").to_string_lossy().into_owned();
    let harness = root.join("Harness.luau").to_string_lossy().into_owned();
    let mut printed = Vec::new();
    for run_context in ["server", "client"] {
        let args: Vec<String> = ["--harness", &harness, "--roots", &place, "--seconds", "0.05", "--run-context", run_context].iter().map(|s| s.to_string()).collect();
        let parsed = super::run::parse(&args, false).expect("arguments");
        let (done, emulator) = super::run::execute_with(&parsed, &crate::launch::Host::default(), false, false).expect("run");
        let mut bytes = Vec::new();
        done.print(&mut bytes).expect("printed");
        drop(emulator);
        let summary: Json = serde_json::from_str(&String::from_utf8(bytes).expect("UTF-8")).expect("one line of JSON");
        for line in summary["output"].as_array().expect("output") {
            printed.push(format!("{run_context} {}: {}", line["kind"].as_str().unwrap_or_default(), line["message"].as_str().unwrap_or_default()));
        }
    }
    let _ = std::fs::remove_dir_all(&root);
    assert!(printed.iter().any(|line| line.starts_with("server print: seeds true true false ") && line.contains("Context.SetRandomSeed: a finite number expected")), "{printed:?}");
    for wanted in [
        "server print: names A.B.C.,Gaze: Stone",
        "client print: names A.B.C,Gaze Stone",
    ] {
        assert!(printed.iter().any(|line| line == wanted), "{wanted}: {printed:?}");
    }
    assert!(!printed.iter().any(|line| line.starts_with("server error:") || line.starts_with("client error:")), "{printed:?}");
}

/// Context.FireEvent(Instance, Event, ...) fires an engine event nothing here raises (a walking Humanoid's Running) to the
/// connections made to it, with its arguments; an unknown event or a table argument raises.
#[test]
fn a_harness_fires_an_engine_event_to_its_connections() {
    let root = std::env::temp_dir().join(format!("ree-fire-event-test-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    std::fs::create_dir_all(root.join("place")).unwrap();
    std::fs::write(
        root.join("Harness.luau"),
        "return function(Context)\n\
         local Model = Instance.new('Model')\n\
         local Humanoid = Instance.new('Humanoid')\n\
         Humanoid.Parent = Model\n\
         Model.Parent = workspace\n\
         local Speeds = {}\n\
         Humanoid.Running:Connect(function(Speed) table.insert(Speeds, Speed) end)\n\
         Context.FireEvent(Humanoid, 'Running', 22.5)\n\
         Context.FireEvent(Humanoid, 'Running', 0)\n\
         task.wait()\n\
         local _, Unknown = pcall(Context.FireEvent, Humanoid, 'NoSuchEventAnywhere')\n\
         local _, Table = pcall(Context.FireEvent, Humanoid, 'Running', {})\n\
         print('speeds', table.concat(Speeds, ','), Unknown, Table)\n\
         end",
    )
    .unwrap();
    let place = root.join("place").to_string_lossy().into_owned();
    let harness = root.join("Harness.luau").to_string_lossy().into_owned();
    let args: Vec<String> = ["--harness", &harness, "--roots", &place, "--seconds", "0.1"].iter().map(|s| s.to_string()).collect();
    let parsed = super::run::parse(&args, false).expect("arguments");
    let (done, emulator) = super::run::execute_with(&parsed, &crate::launch::Host::default(), false, false).expect("run");
    let mut bytes = Vec::new();
    done.print(&mut bytes).expect("printed");
    drop(emulator);
    let _ = std::fs::remove_dir_all(&root);
    let summary: Json = serde_json::from_str(&String::from_utf8(bytes).expect("UTF-8")).expect("one line of JSON");
    let printed: Vec<String> = summary["output"].as_array().expect("output").iter().map(|line| line["message"].as_str().unwrap_or_default().to_string()).collect();
    let line = printed.iter().find(|line| line.starts_with("speeds ")).unwrap_or_else(|| panic!("{printed:?}"));
    assert!(line.starts_with("speeds 22.5,0 "), "{line}");
    assert!(line.contains("no event named NoSuchEventAnywhere") && line.contains("arguments are nil, booleans"), "{line}");
}

/// A server run's harness delivers a client's remote message with Context.FireEvent: a buffer argument arrives as a remote
/// carries one, a copy of what was fired (writing the harness's buffer afterwards does not reach the handler's).
#[test]
fn a_harness_fires_a_remote_with_a_buffer() {
    let root = std::env::temp_dir().join(format!("ree-fire-buffer-test-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    std::fs::create_dir_all(root.join("place")).unwrap();
    std::fs::write(
        root.join("Harness.luau"),
        "return function(Context)\n\
         local Remote = Instance.new('RemoteEvent')\n\
         Remote.Parent = game:GetService('ReplicatedStorage')\n\
         local Player = Context.Join()\n\
         local Heard = {}\n\
         Remote.OnServerEvent:Connect(function(From, Data, Tag) table.insert(Heard, `{From == Player} {typeof(Data)} {buffer.tostring(Data)} {Tag}`) end)\n\
         local Data = buffer.fromstring('abc')\n\
         Context.FireEvent(Remote, 'OnServerEvent', Player, Data, 7)\n\
         buffer.writestring(Data, 0, 'xyz')\n\
         task.wait()\n\
         print('heard', table.concat(Heard, ';'))\n\
         end",
    )
    .unwrap();
    let place = root.join("place").to_string_lossy().into_owned();
    let harness = root.join("Harness.luau").to_string_lossy().into_owned();
    let args: Vec<String> = ["--harness", &harness, "--roots", &place, "--seconds", "0.1", "--mode", "play", "--run-context", "server"].iter().map(|s| s.to_string()).collect();
    let parsed = super::run::parse(&args, false).expect("arguments");
    let (done, emulator) = super::run::execute_with(&parsed, &crate::launch::Host::default(), false, false).expect("run");
    let mut bytes = Vec::new();
    done.print(&mut bytes).expect("printed");
    drop(emulator);
    let _ = std::fs::remove_dir_all(&root);
    let summary: Json = serde_json::from_str(&String::from_utf8(bytes).expect("UTF-8")).expect("one line of JSON");
    let printed: Vec<String> = summary["output"].as_array().expect("output").iter().map(|line| line["message"].as_str().unwrap_or_default().to_string()).collect();
    assert!(printed.iter().any(|line| line == "heard true buffer abc 7"), "{printed:?}");
}

/// A Studio-only placeholder (the place's hierarchy snapshot gives it a class and a name and no values) is built when a script
/// first lists its parent, so a run that looks at more of the place built more of them, and recorded them appearing then: a cast
/// that walked every service had its recording carry the place's seven Lighting effects (drawn at their default values) and two of
/// the Workspace's own, 8 actions and 10 scene instances that another version of the same code, which walked nothing, did not. They
/// are the place's own now: one that draws is never drawn, and a folder or model only once something the run made is under it
/// (an effect parented into the place's Visuals folder keeps its path), so the recording is the same whether they were built
/// before the run or during it.
#[test]
fn studio_only_placeholders_are_not_drawn_whenever_they_are_built() {
    let source = r#"
        local Entities = Instance.new("Folder")
        Entities.Name = "Entities"
        Entities.Parent = workspace
        task.delay(0.1, function()
            local Circle = Instance.new("Part")
            Circle.Name = "Circle"
            Circle.Anchored = true
            Circle.Parent = Entities:WaitForChild("Circles")
            Circle.Position = Vector3.new(4, 0, 0)
        end)
    "#;
    let run = |built_at: u32| -> (Json, Vec<u8>) {
        let engine = Engine::new(Options { mode: "play".into(), ..Options::default() }).expect("engine");
        let lua = Lua::new();
        engine_lua::start(&lua, &engine).expect("start");
        let recorder = Recorder::install(&engine, 60.0);
        let script = {
            let mut state = engine.state.borrow_mut();
            let class = engine.reflection.class_id("ModuleScript").unwrap();
            crate::instance::create_named(&mut state, &engine.reflection, class, "Harness")
        };
        let env = engine_lua::modules::environment(&lua, &engine, script).expect("environment");
        let function = lua.load(source).set_name("=Harness").set_environment(env).into_function().expect("compile");
        let call = engine_lua::globals::call(&lua, &engine, function, LuaMultiValue::new()).expect("call");
        assert!(!matches!(call.outcome().unwrap(), CallOutcome::Failed(..)), "the harness runs");
        // the place's own: a folder and a highlight in the Workspace's Entities, a blur in Lighting (what project::materialize builds)
        let build = |engine: &Engine| {
            let lighting = crate::services::find_service(engine, engine.world().game, "Lighting").expect("Lighting");
            let entities = engine.state.borrow().dom.find_child(engine.world().workspace, b"Entities").expect("Entities");
            let mut state = engine.state.borrow_mut();
            for (class, name, parent) in
                [("Folder", "Circles", entities), ("Folder", "Empty", entities), ("Highlight", "Highlight", entities), ("BlurEffect", "Blur", lighting)]
            {
                let class = engine.reflection.class_id(class).unwrap();
                let id = crate::instance::create_named(&mut state, &engine.reflection, class, name);
                state.dom.at_mut(id).set_flag(crate::dom::flags::STUDIO_ONLY, true);
                // (as project::materialize attaches a placeholder: silently)
                state.dom.attach(id, parent);
            }
        };
        if built_at == 0 {
            build(&engine);
        }
        recorder.sample(&engine, 0);
        for frame in 1..=12 {
            if frame == built_at {
                build(&engine);
            }
            scheduler::step(&lua, &engine, Some(1.0 / 60.0)).expect("frame");
            recorder.sample(&engine, frame);
        }
        let unique = TEST_DIRS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let out = std::env::temp_dir().join(format!("rur-record-test-{}-{}-{unique}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        recorder.write(&engine, &out, Map::new()).expect("write");
        let playback: Json = serde_json::from_str(&std::fs::read_to_string(out.join("playback.json")).unwrap()).unwrap();
        let scene = std::fs::read(out.join("scene.rbxm")).unwrap();
        let _ = std::fs::remove_dir_all(&out);
        drop(lua);
        engine.teardown();
        (playback, scene)
    };
    let (before, before_scene) = run(0);
    let (during, during_scene) = run(4);
    assert_eq!(before, during, "the same playback whenever the placeholders were built");
    assert_eq!(before_scene, during_scene, "the same scene whenever the placeholders were built");
    let scene = rbx_binary::from_reader(during_scene.as_slice()).expect("scene.rbxm");
    let names: Vec<String> = scene.descendants().map(|instance| instance.name.clone()).collect();
    for placeholder in ["Empty", "Highlight", "Blur"] {
        assert!(!names.iter().any(|name| name == placeholder), "{placeholder} is not drawn: {names:?}");
    }
    instance(&scene, &["Entities", "Circles", "Circle"]);
    assert!(find(&during["actions"], |a| a["target"].as_str().is_some_and(|t| t.contains("Blur") || t.contains("Highlight"))).is_empty(), "no action for a placeholder");
}

/// A small generator of the same numbers every run (xorshift64*)
struct Numbers(u64);

impl Numbers {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    /// In [0, 1)
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }

    fn below(&mut self, limit: u64) -> u64 {
        self.next() % limit
    }
}

/// Tracks of every kind a recording makes and some it does not: straight and curved motion, noise around a line at
/// every scale against the allowance (far inside, far outside and exactly on it), still keys, repeated and falling
/// times, an end key less than a billionth after its anchor, and numbers that are not finite.
fn reducer_tracks(seed: u64, count: usize) -> Vec<Vec<(f64, [f64; 12])>> {
    let mut numbers = Numbers(seed | 1);
    let mut tracks = Vec::new();
    for track in 0..count {
        let length = 3 + numbers.below(60) as usize;
        let kind = track % 9;
        let scale = [1e-9, 1e-4, 1.0, 400.0, 1e6][numbers.below(5) as usize];
        let step = [1.0 / 60.0, 1.0 / 240.0, 0.5, 1e-10][if kind == 7 { 3 } else { numbers.below(3) as usize }];
        let noise = [0.0, 1e-13, 1e-7, 1.9e-3, 2e-3, 2.1e-3, 0.05][numbers.below(7) as usize];
        let start: [f64; 12] = std::array::from_fn(|_| (numbers.unit() - 0.5) * scale);
        let slope: [f64; 12] = std::array::from_fn(|_| (numbers.unit() - 0.5) * scale);
        let mut at = numbers.unit();
        let mut keys = Vec::with_capacity(length);
        for index in 0..length {
            let t = at;
            let mut cframe: [f64; 12] = std::array::from_fn(|c| match kind {
                // still
                0 => start[c],
                // a curve
                2 => start[c] + slope[c] * t * t,
                // a line that turns now and then
                3 => start[c] + slope[c] * if (index / 7) % 2 == 0 { t } else { -t },
                _ => start[c] + slope[c] * t,
            });
            for (c, value) in cframe.iter_mut().enumerate() {
                match numbers.below(4) {
                    0 => {}
                    // exactly on the allowance of this component, to either side, and a unit in the last place off it
                    1 if noise > 0.0 => {
                        let allowance = super::motion_allowance(c, *value);
                        let edge = *value + if numbers.below(2) == 0 { allowance } else { -allowance };
                        *value = match numbers.below(3) {
                            0 => edge,
                            1 => f64::from_bits(edge.to_bits() + 1),
                            _ => f64::from_bits(edge.to_bits().wrapping_sub(1)),
                        };
                    }
                    _ => *value += (numbers.unit() - 0.5) * 2.0 * noise,
                }
            }
            if kind == 8 && numbers.below(9) == 0 {
                cframe[numbers.below(12) as usize] = [f64::NAN, f64::INFINITY, f64::NEG_INFINITY][numbers.below(3) as usize];
            }
            keys.push((t, cframe));
            at += match (kind, numbers.below(8)) {
                // a repeated time, and one that falls
                (5, 0) => 0.0,
                (6, 0) => -step,
                _ => step,
            };
        }
        tracks.push(keys);
    }
    tracks
}

/// The reducer keeps exactly the keys its test decides (`reduce`, which runs the test for every key between, for every
/// key): over tracks of every kind, the same keys, bit for bit.
#[test]
fn the_motion_reducer_keeps_the_keys_its_test_decides() {
    let tracks = reducer_tracks(0x5eed_0001, 4000);
    let (mut kept_all, mut dropped) = (0usize, 0usize);
    for (number, track) in tracks.iter().enumerate() {
        let json: Vec<Json> = track.iter().map(|(at, cframe)| serde_json::json!({ "at": at, "cframe": cframe.to_vec() })).collect();
        // (a number that is not finite has no JSON: such a track is compared with the test run on the numbers)
        let finite = track.iter().all(|(at, cframe)| at.is_finite() && cframe.iter().all(|value| value.is_finite()));
        let keys: Vec<super::MotionKey> = track.iter().map(|&(at, cframe)| super::MotionKey { at, cframe }).collect();
        let reduced = super::reduce_motion(keys);
        let got: Vec<(u64, [u64; 12])> = reduced.iter().map(|key| (key.at.to_bits(), key.cframe.map(f64::to_bits))).collect();
        let wanted: Vec<(u64, [u64; 12])> = if finite {
            super::reduce(json, "cframe", super::motion_allowance)
                .iter()
                .map(|key| (key["at"].as_f64().unwrap().to_bits(), std::array::from_fn(|c| key["cframe"][c].as_f64().unwrap().to_bits())))
                .collect()
        } else {
            let keys: Vec<super::MotionKey> = track.iter().map(|&(at, cframe)| super::MotionKey { at, cframe }).collect();
            let mut kept = vec![0usize];
            let mut anchor = 0usize;
            for index in 1..keys.len() - 1 {
                if !super::motion_fits(&keys, anchor, index) {
                    kept.push(index);
                    anchor = index;
                }
            }
            kept.push(keys.len() - 1);
            kept.into_iter().map(|index| (keys[index].at.to_bits(), keys[index].cframe.map(f64::to_bits))).collect()
        };
        assert_eq!(got, wanted, "track {number} of {} keys", track.len());
        kept_all += usize::from(got.len() == track.len());
        dropped += usize::from(got.len() == 2);
    }
    assert!(kept_all > 100 && dropped > 100, "tracks that keep every key ({kept_all}) and tracks that keep two ({dropped})");
}

/// A tween's reducer keeps the keys its test decides as well: values of any count, keys without numbers and keys of
/// another count than their anchor's among them.
#[test]
fn the_tween_reducer_keeps_the_keys_its_test_decides() {
    let mut numbers = Numbers(0x5eed_0002);
    for (number, track) in reducer_tracks(0x5eed_0003, 3000).iter().enumerate() {
        let dims = 1 + numbers.below(4) as usize;
        let values: Vec<Option<Vec<f64>>> = track
            .iter()
            .map(|(_, cframe)| match numbers.below(40) {
                0 => None,
                1 => Some(cframe[..dims + 1].to_vec()),
                _ => Some(cframe[..dims].to_vec()),
            })
            .collect();
        if values.iter().flatten().flatten().any(|value| !value.is_finite()) || track.iter().any(|(at, _)| !at.is_finite()) {
            continue;
        }
        let json: Vec<Json> = values.iter().map(|value| value.as_ref().map_or(Json::String("none".into()), |value| serde_json::json!(value))).collect();
        let keyed: Vec<Json> = track.iter().zip(&json).map(|((at, _), value)| serde_json::json!({ "at": at, "value": value })).collect();
        let wanted: Vec<u64> = super::reduce(keyed, "value", super::tween_allowance).iter().map(|key| key["at"].as_f64().unwrap().to_bits()).collect();
        let keys: Vec<super::TweenKey> = track.iter().zip(&json).map(|((at, _), value)| super::TweenKey { at: *at, value }).collect();
        let got: Vec<u64> = super::reduce_tween(keys, &values).iter().map(|key| key.at.to_bits()).collect();
        // (two keys of one time are told apart by their place: the counts agree, and so do the times in order)
        assert_eq!(got, wanted, "track {number} of {} keys", track.len());
    }
}

/// A long track costs its length: 36,000 keys of a part that moves straight (ten minutes at 60 Hz) are reduced to their
/// two ends without the test being run for a single key between, where it was run 647,946,001 times; a track that
/// turns every few keys, and one with noise far inside its allowance, cost their length too.
#[test]
fn a_long_motion_track_is_reduced_in_time_proportional_to_its_length() {
    const KEYS: usize = 36_000;
    let rotation = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
    let track = |position: &dyn Fn(usize) -> [f64; 3]| -> Vec<super::MotionKey> {
        (0..KEYS)
            .map(|frame| {
                let mut cframe = [0.0; 12];
                cframe[..3].copy_from_slice(&position(frame));
                cframe[3..].copy_from_slice(&rotation);
                super::MotionKey { at: frame as f64 / 60.0, cframe }
            })
            .collect()
    };
    let replayed = || super::REPLAYED.with(std::cell::Cell::get);
    let timed = |keys: Vec<super::MotionKey>| {
        let (before, started) = (replayed(), std::time::Instant::now());
        let kept = super::reduce_motion(keys);
        (kept.len(), replayed() - before, started.elapsed())
    };
    // straight: every key fits, which the test answered by going over every key between each time
    let (kept, tests, took) = timed(track(&|frame| [frame as f64 * 0.25, 10.0, -(frame as f64) * 0.125]));
    eprintln!("reduce_motion, {KEYS} keys, straight: kept {kept}, {tests} between-key tests, {took:?}");
    assert_eq!((kept, tests), (2, 0), "a straight track's two ends, and no test of a key between");
    assert!(took < std::time::Duration::from_millis(250), "{took:?}");
    // the reference, on a track short enough for it: the same two keys, and what it costs
    let short: Vec<super::MotionKey> = track(&|frame| [frame as f64 * 0.25, 10.0, -(frame as f64) * 0.125]).into_iter().take(2000).collect();
    let (mut anchor, mut reference_tests) = (0usize, replayed());
    for index in 1..short.len() - 1 {
        if !super::motion_fits(&short, anchor, index) {
            anchor = index;
        }
    }
    reference_tests = replayed() - reference_tests;
    assert_eq!((anchor, reference_tests), (0, 1998 * 1999 / 2), "the test alone: (n - 2)(n - 1) / 2 keys between");
    // still, with noise far inside the allowance
    let (kept, tests, took) = timed(track(&|frame| [5.0 + ((frame * 37) % 11) as f64 * 1e-6, 2.0, 3.0]));
    eprintln!("reduce_motion, {KEYS} keys, still with noise: kept {kept}, {tests} between-key tests, {took:?}");
    assert_eq!((kept, tests), (2, 0));
    // a zigzag: a key kept at each turn
    let (kept, tests, took) = timed(track(&|frame| [if (frame / 50) % 2 == 0 { (frame % 50) as f64 } else { 50.0 - (frame % 50) as f64 }, 0.0, 0.0]));
    eprintln!("reduce_motion, {KEYS} keys, a turn every 50: kept {kept}, {tests} between-key tests, {took:?}");
    assert_eq!((kept, tests), (KEYS / 50 + 1, 0));
    assert!(took < std::time::Duration::from_millis(250), "{took:?}");
}

/// A carrier's history over a span of frames is what the search from its track's end gave for each frame: its last key
/// at or before the frame, else its rest; keys of one frame, gaps, a track that starts after the span and one whose
/// keys are out of order among them. And a long one costs its frames and its keys, not their product.
#[test]
fn a_carriers_history_is_its_last_key_at_each_frame() {
    use glam::{Affine3A, Vec3};
    let place = |x: f32| Affine3A::from_translation(Vec3::new(x, 0.0, 0.0));
    let searched = |motion: &[(u32, Affine3A)], rest: Option<Affine3A>, from: u32, to: u32| -> Option<Vec<(u32, Affine3A)>> {
        let at = |f: u32| motion.iter().rev().find(|(key, _)| *key <= f).map(|(_, cframe)| *cframe).or(rest);
        at(from)?;
        Some((from..to).filter_map(|f| at(f).map(|cframe| (f, cframe))).collect())
    };
    let mut numbers = Numbers(0x5eed_0004);
    for round in 0..3000 {
        let mut frame = numbers.below(6) as u32;
        let mut motion: Vec<(u32, Affine3A)> = (0..numbers.below(12))
            .map(|key| {
                // (now and then two keys of one frame, and now and then a gap)
                frame += [0, 1, 1, 1, 4][numbers.below(5) as usize];
                (frame, place(key as f32 + round as f32 * 0.5))
            })
            .collect();
        if round % 17 == 0 && motion.len() > 2 {
            motion.swap(0, 2);
        }
        let rest = (numbers.below(3) > 0).then(|| place(-1.0));
        let from = numbers.below(10) as u32;
        let to = from + numbers.below(24) as u32;
        assert_eq!(super::carrier_history(&motion, rest, from, to), searched(&motion, rest, from, to), "round {round}: {from}..{to} of {motion:?}");
    }
    // ten minutes at 60 Hz of a carrier with a key a frame
    let motion: Vec<(u32, Affine3A)> = (0..36_000).map(|frame| (frame, place(frame as f32))).collect();
    let started = std::time::Instant::now();
    let history = super::carrier_history(&motion, None, 0, 36_000).unwrap();
    let took = started.elapsed();
    eprintln!("carrier_history, 36000 frames of 36000 keys: {took:?}");
    assert_eq!(history.len(), 36_000);
    assert!(history.iter().all(|(frame, cframe)| cframe.translation.x == *frame as f32));
    assert!(took < std::time::Duration::from_millis(100), "{took:?}");
}

#[test]
fn a_motion_key_is_kept_by_distance_however_far_the_part_is_from_the_origin() {
    let key = |at: f64, x: f64, y: f64, z: f64| {
        let mut cframe = vec![x, y, z];
        cframe.extend([1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]);
        serde_json::json!({ "at": at, "cframe": cframe })
    };
    let far = 400.0;
    let curve: Vec<Json> = (0..120)
        .map(|frame| {
            let at = f64::from(frame) / 60.0;
            key(at, far, far + 1.5 * at * at, -far)
        })
        .collect();
    let kept = super::reduce(curve.clone(), "cframe", super::motion_allowance);
    let times: Vec<f64> = kept.iter().map(|kept| kept["at"].as_f64().unwrap()).collect();
    for original in &curve {
        let at = original["at"].as_f64().unwrap();
        let index = times.partition_point(|time| *time <= at).clamp(1, times.len() - 1);
        let alpha = (at - times[index - 1]) / (times[index] - times[index - 1]);
        let (from, to) = (kept[index - 1]["cframe"][1].as_f64().unwrap(), kept[index]["cframe"][1].as_f64().unwrap());
        let strayed = (from + (to - from) * alpha - original["cframe"][1].as_f64().unwrap()).abs();
        assert!(strayed <= super::MOTION_POSITION_STUDS + 1e-9, "at {at} the line strays {strayed} studs");
    }
    let straight: Vec<Json> = (0..120)
        .map(|frame| {
            let at = f64::from(frame) / 60.0;
            key(at, far + at, far, -far)
        })
        .collect();
    assert_eq!(super::reduce(straight, "cframe", super::motion_allowance).len(), 2, "a straight line needs only its ends");
}

/// A harness that fails while its frames are recorded fails its test: the recording checks the harness after its frames (an
/// error after a task.wait() used to go unnoticed, the harness checked at its first yield).
#[test]
#[should_panic(expected = "checked after the wait")]
fn a_harness_is_checked_after_it_waits() {
    record("task.wait() error('checked after the wait')", 5);
}

/// A failed `scene.rbxm` write reports its error before `playback.json` is written, leaving no partial `playback.json` behind.
#[test]
fn a_failed_scene_write_leaves_no_playback_json() {
    let engine = Engine::new(Options { mode: "play".into(), ..Options::default() }).expect("engine");
    let lua = Lua::new();
    engine_lua::start(&lua, &engine).expect("start");
    let recorder = Recorder::install(&engine, 60.0);
    recorder.sample(&engine, 0);
    scheduler::step(&lua, &engine, Some(1.0 / 60.0)).expect("frame");
    recorder.sample(&engine, 1);
    let unique = TEST_DIRS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let out = std::env::temp_dir().join(format!(
        "rur-scene-fail-{}-{}-{unique}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos(),
    ));
    std::fs::create_dir_all(out.join("scene.rbxm")).expect("blocking dir");
    let err = recorder.write(&engine, &out, Map::new()).expect_err("scene.rbxm write should fail");
    let playback_exists = out.join("playback.json").exists();
    let _ = std::fs::remove_dir_all(&out);
    drop(lua);
    engine.teardown();
    assert!(err.contains("scene.rbxm"), "expected scene.rbxm error, got: {err}");
    assert!(!playback_exists, "playback.json should not be written when scene.rbxm fails");
}

/// `playback.json` is written as compact JSON (exact `serde_json::to_vec` bytes of its parsed value,
/// no pretty-print indentation) so recordings keep identical parsed playback data for old and new
/// `ror` builds while eliminating ~60% whitespace bloat from 12-float motion keys.
#[test]
fn playback_json_is_compact_and_lossless() {
    let engine = Engine::new(Options { mode: "play".into(), ..Options::default() }).expect("engine");
    let lua = Lua::new();
    engine_lua::start(&lua, &engine).expect("start");
    let recorder = Recorder::install(&engine, 60.0);
    let script = r#"
        local p = Instance.new("Part")
        p.Name = "Mover"
        p.Anchored = true
        p.CFrame = CFrame.new(0, 1, 0)
        p.Parent = workspace
        local e = Instance.new("ParticleEmitter")
        e.Name = "Sparks"
        e.Enabled = false
        e.Parent = p
        game:GetService("RunService").Heartbeat:Connect(function()
            local t = os.clock()
            p.CFrame = CFrame.new(math.sin(t * 7), 1 + math.cos(t * 5), t * 3) * CFrame.Angles(t, t * 1.3, t * 0.7)
            p.Transparency = (t * 0.5) % 1
        end)
        task.delay(0.05, function() e:Emit(5) end)
    "#;
    let script_id = {
        let mut state = engine.state.borrow_mut();
        let class = engine.reflection.class_id("ModuleScript").unwrap();
        crate::instance::create_named(&mut state, &engine.reflection, class, "CompactPlayback")
    };
    let env = engine_lua::modules::environment(&lua, &engine, script_id).expect("environment");
    let function = lua.load(script).set_name("=CompactPlayback").set_environment(env).into_function().expect("compile");
    let call = engine_lua::globals::call(&lua, &engine, function, LuaMultiValue::new()).expect("call");
    if let CallOutcome::Failed(message, _) = call.outcome().unwrap() {
        panic!("harness failed: {message}");
    }
    recorder.sample(&engine, 0);
    for frame in 1..=20 {
        scheduler::step(&lua, &engine, Some(1.0 / 60.0)).expect("frame");
        recorder.sample(&engine, frame);
    }
    if let CallOutcome::Failed(message, _) = call.outcome().unwrap() {
        panic!("harness failed: {message}");
    }
    let unique = TEST_DIRS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let out = std::env::temp_dir().join(format!(
        "ree-compact-playback-{}-{}-{unique}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos(),
    ));
    recorder.write(&engine, &out, Map::new()).expect("write");
    let raw = std::fs::read(out.join("playback.json")).expect("read playback.json");
    let _ = std::fs::remove_dir_all(&out);
    drop(lua);
    engine.teardown();

    let parsed: Json = serde_json::from_slice(&raw).expect("valid JSON");
    assert_eq!(parsed["play"], Json::Bool(true));
    assert!(!parsed["actions"].as_array().unwrap().is_empty());
    assert!(!parsed["tweens"].as_array().unwrap().is_empty());
    assert!(!parsed["motion"].as_array().unwrap().is_empty());

    let compact = serde_json::to_vec(&parsed).unwrap();
    let pretty = serde_json::to_vec_pretty(&parsed).unwrap();
    assert_eq!(raw, compact, "playback.json must match compact serde_json::to_vec bytes");
    assert!(raw.len() * 2 < pretty.len(), "compact playback.json ({} B) should be <50% of pretty ({} B)", raw.len(), pretty.len());
}

/// The local player is in the scene as the DataModel holds it (REC-LOCAL-CHARACTER: ror measures name tags from the local
/// character, takes its Humanoid's NameOcclusion and never shows its own name): a Player named as the local player in the
/// scene's Players service `~Players`, its Character the copy of the model it names at the first frame, and a `set` of
/// Character on `~Players.<name>` (the path of the model's copy, or null) at each frame it names another: a second rig, a model
/// that never entered the world (none: the scene holds no copy), nothing, the first again.
#[test]
fn the_local_players_character_is_kept_as_the_data_model_holds_it() {
    let (playback, _, scene, _) = record(
        r#"
        local Me = game:GetService("Players").LocalPlayer
        local function Rig(Name, X)
            local Model = Instance.new("Model")
            Model.Name = Name
            local Head = Instance.new("Part")
            Head.Name = "Head"
            Head.Anchored = true
            Head.CFrame = CFrame.new(X, 5, 0)
            Head.Parent = Model
            Instance.new("Humanoid").Parent = Model
            Model.Parent = workspace
            return Model
        end
        local First = Rig("First", 0)
        local Second = Rig("Second", 10)
        local Elsewhere = Instance.new("Model")
        Elsewhere.Name = "Elsewhere"
        Me.Character = First
        task.delay(0.05, function() Me.Character = Second end)
        task.delay(0.1, function() Me.Character = Elsewhere end)
        task.delay(0.15, function() Me.Character = nil end)
        task.delay(0.2, function() Me.Character = First end)
        "#,
        20,
    );
    let players = instance(&scene, &["~Players"]);
    assert_eq!(players.class, "Players");
    let player = scene.get_by_ref(players.children()[0]).unwrap();
    assert_eq!((player.class.as_str(), players.children().len()), ("Player", 1));
    let first = instance(&scene, &["First"]).referent();
    assert_eq!(player.properties.get(&rbx_dom_weak::ustr("Character")), Some(&Variant::Ref(first)), "the first frame's character");
    let target = format!("~Players.{}", player.name);
    let sets: Vec<(f64, Json)> = find(&playback["actions"], |a| a["target"] == target.as_str() && a["set"].get("Character").is_some()).iter().map(|a| (a["at"].as_f64().unwrap(), a["set"]["Character"].clone())).collect();
    let names: Vec<Json> = sets.iter().map(|(_, named)| named.clone()).collect();
    assert_eq!(names, [Json::from("Second"), Json::Null, Json::from("First")], "{sets:?}");
    assert!(sets.windows(2).all(|pair| pair[0].0 < pair[1].0), "{sets:?}");
    // (a model the world never held names nothing the scene has, as nil does: one set for both)
    assert!((sets[1].0 - 0.1).abs() < 0.02 && (sets[2].0 - 0.2).abs() < 0.02, "{sets:?}");
}

/// A server's recording has no local player, so no Players, Teams or switches either, whoever joins.
#[test]
fn a_recording_without_a_local_player_holds_no_players() {
    let options = Options { mode: "play".into(), run_context: crate::RunContext::Server, local_player: false, ..Options::default() };
    let source = r#"local Part = Instance.new("Part") Part.Parent = workspace local Team = Instance.new("Team") Team.Parent = game:GetService("Teams") Context.Join()"#;
    let (_, _, scene, _, _) = record_options(options, source, 2, false, &[]);
    assert!(scene.root().children().iter().all(|&child| !matches!(scene.get_by_ref(child).unwrap().class.as_str(), "Players" | "Teams" | "StarterGui")));
}

/// A client's recording keeps what Roblox's own GUI shows over its frames (REC-COREGUI, REC-HUMANOID-HEALTH): the core GUI
/// switches as the scene StarterGui `~StarterGui`'s booleans (each CoreGuiType but All, and TopbarEnabled, which SetCore sets
/// only from a boolean: measured in 0.747 clients running their core scripts) with a `set` where one turns; the local player's
/// DisplayName (a `set` at its first frame: files keep none) and its `leaderstats` with the stats its player list shows (an
/// ObjectValue is not one), their Value followed; and a Humanoid's Health as Studio saves it (Health_XML) and followed.
#[test]
fn a_clients_recording_keeps_its_core_gui_state() {
    let (playback, _, scene, summary) = record(
        r#"
        local Players = game:GetService("Players")
        local StarterGui = game:GetService("StarterGui")
        local Me = Players.LocalPlayer
        local Rig = Instance.new("Model")
        Rig.Name = "Rig"
        local Head = Instance.new("Part")
        Head.Name = "Head"
        Head.Anchored = true
        Head.Parent = Rig
        local Humanoid = Instance.new("Humanoid")
        Humanoid.Parent = Rig
        Rig.Parent = workspace
        Me.Character = Rig
        Humanoid.Health = 80
        local Stats = Instance.new("Folder")
        Stats.Name = "leaderstats"
        local Coins = Instance.new("IntValue")
        Coins.Name = "Coins"
        Coins.Value = 5
        Coins.Parent = Stats
        local Kind = Instance.new("ObjectValue")
        Kind.Name = "Kind"
        Kind.Parent = Stats
        Stats.Parent = Me
        StarterGui:SetCoreGuiEnabled(Enum.CoreGuiType.Chat, false)
        task.delay(0.05, function()
            Humanoid.Health = 40
            Coins.Value = 12
            StarterGui:SetCoreGuiEnabled(Enum.CoreGuiType.PlayerList, false)
            StarterGui:SetCore("TopbarEnabled", false)
        end)
        task.delay(0.1, function()
            local Gems = Instance.new("NumberValue")
            Gems.Name = "Gems"
            Gems.Value = 1.5
            Gems.Parent = Stats
            StarterGui:SetCoreGuiEnabled(Enum.CoreGuiType.All, true)
            StarterGui:SetCore("TopbarEnabled", 1)
        end)
        "#,
        12,
    );
    let switches = instance(&scene, &["~StarterGui"]);
    assert_eq!(switches.class, "StarterGui");
    let switch = |name: &str| switches.properties.get(&rbx_dom_weak::ustr(name)).cloned();
    assert_eq!((switch("Chat"), switch("PlayerList"), switch("Health"), switch("TopbarEnabled")), (Some(Variant::Bool(false)), Some(Variant::Bool(true)), Some(Variant::Bool(true)), Some(Variant::Bool(true))));
    assert!(switch("All").is_none() && switch("Backpack") == Some(Variant::Bool(true)), "{:?}", switches.properties);
    let sets = |target: &str| -> Vec<(f64, String, Json)> {
        find(&playback["actions"], |a| a["target"] == target && a.get("set").is_some())
            .iter()
            .flat_map(|a| a["set"].as_object().unwrap().iter().map(|(k, v)| (a["at"].as_f64().unwrap(), k.clone(), v.clone())))
            .collect()
    };
    let turned: Vec<(String, Json)> = sets("~StarterGui").into_iter().map(|(_, name, value)| (name, value)).collect();
    assert_eq!(turned, [("PlayerList".to_string(), json!(false)), ("TopbarEnabled".to_string(), json!(false)), ("PlayerList".to_string(), json!(true)), ("Chat".to_string(), json!(true))], "{turned:?}");
    let player = instance(&scene, &["~Players", "Player"]);
    assert_eq!(player.properties.get(&rbx_dom_weak::ustr("Character")), Some(&Variant::Ref(instance(&scene, &["Rig"]).referent())));
    assert_eq!(sets("~Players.Player"), [(0.0, "DisplayName".to_string(), json!("Player"))]);
    let stats = instance(&scene, &["~Players", "Player", "leaderstats"]);
    let names: Vec<&str> = stats.children().iter().map(|&child| scene.get_by_ref(child).unwrap().name.as_str()).collect();
    assert_eq!(names, ["Coins", "Gems"], "an ObjectValue is no stat the list shows");
    assert_eq!(instance(&scene, &["~Players", "Player", "leaderstats", "Coins"]).properties.get(&rbx_dom_weak::ustr("Value")), Some(&Variant::Int64(5)));
    let coins = sets("~Players.Player.leaderstats.Coins");
    assert!(coins.len() == 1 && coins[0].2 == json!(12.0) && (coins[0].0 - 0.05).abs() < 0.02, "{coins:?}");
    let gems: Vec<(f64, String)> = find(&playback["actions"], |a| a["target"] == "~Players.Player.leaderstats.Gems" && a.get("parent").is_some()).iter().map(|a| (a["at"].as_f64().unwrap(), a["parent"].as_str().unwrap().to_string())).collect();
    assert!(gems.len() == 2 && gems[0] == (0.0, String::new()) && gems[1].1 == "~Players.Player.leaderstats" && (gems[1].0 - 0.1).abs() < 0.02, "{gems:?}");
    let humanoid = instance(&scene, &["Rig", "Humanoid"]);
    assert_eq!(humanoid.properties.get(&rbx_dom_weak::ustr("Health_XML")), Some(&Variant::Float32(80.0)), "the live Health, as Studio saves it");
    let health = sets("Rig.Humanoid");
    assert!(health.len() == 1 && health[0].1 == "Health" && health[0].2 == json!(40.0) && (health[0].0 - 0.05).abs() < 0.02, "{health:?}");
    assert_eq!(summary["instances"], json!(3), "the players and their stats are not counted as instances drawn");
}

/// A client's recording keeps every player its Players service holds, as the local one (REC-OTHER-PLAYERS): the local player
/// first, the others in the service's order, each with its DisplayName, its Character, its Team (the copy of the team in the
/// scene's Teams `~Teams`) and its stats, a player coming later or leaving parented into and out of `~Players`, a `set` of Team
/// where it names another.
#[test]
fn a_clients_recording_keeps_the_other_players_and_their_teams() {
    let (playback, _, scene, _) = record(
        r#"
        local Players = game:GetService("Players")
        local Teams = game:GetService("Teams")
        local Me = Players.LocalPlayer
        local function Team(Name, Colour)
            local Team = Instance.new("Team")
            Team.Name = Name
            Team.TeamColor = BrickColor.new(Colour)
            Team.AutoAssignable = false
            Team.Parent = Teams
            return Team
        end
        local function Rig(Name, X)
            local Model = Instance.new("Model")
            Model.Name = Name
            local Head = Instance.new("Part")
            Head.Name = "Head"
            Head.Anchored = true
            Head.CFrame = CFrame.new(X, 5, 0)
            Head.Parent = Model
            Instance.new("Humanoid").Parent = Model
            Model.Parent = workspace
            return Model
        end
        local Red, Blue = Team("Red", "Bright red"), Team("Blue", "Bright blue")
        Me.Team = Red
        Me.Character = Rig("Mine", 0)
        local Other
        task.delay(0.05, function()
            Other = Context.Join({ identity = { name = "Other", displayName = "Someone" } })
            Other.Character = Rig("Theirs", 10)
            Other.Team = Blue
            local Stats = Instance.new("Folder")
            Stats.Name = "leaderstats"
            local Kills = Instance.new("IntValue")
            Kills.Name = "Kills"
            Kills.Value = 3
            Kills.Parent = Stats
            Stats.Parent = Other
        end)
        task.delay(0.1, function() Other.Team = Red end)
        task.delay(0.15, function() Context.Leave(Other) end)
        "#,
        15,
    );
    let players = instance(&scene, &["~Players"]);
    let order: Vec<&str> = players.children().iter().map(|&child| scene.get_by_ref(child).unwrap().name.as_str()).collect();
    assert_eq!(order, ["Player", "Other"], "the local player first");
    let teams = instance(&scene, &["~Teams"]);
    assert_eq!(teams.class, "Teams");
    let red = instance(&scene, &["~Teams", "Red"]);
    assert_eq!((red.class.as_str(), red.properties.get(&rbx_dom_weak::ustr("TeamColor"))), ("Team", Some(&Variant::BrickColor(rbx_dom_weak::types::BrickColor::BrightRed))));
    let reference = |path: &[&str], name: &str| instance(&scene, path).properties.get(&rbx_dom_weak::ustr(name)).cloned();
    assert_eq!(reference(&["~Players", "Player"], "Team"), Some(Variant::Ref(red.referent())));
    assert_eq!(reference(&["~Players", "Player"], "Character"), Some(Variant::Ref(instance(&scene, &["Mine"]).referent())));
    assert_eq!(reference(&["~Players", "Other"], "Character"), Some(Variant::Ref(instance(&scene, &["Theirs"]).referent())));
    assert_eq!(reference(&["~Players", "Other"], "Team"), Some(Variant::Ref(instance(&scene, &["~Teams", "Blue"]).referent())));
    assert_eq!(reference(&["~Players", "Other"], "Neutral"), Some(Variant::Bool(false)));
    assert_eq!(instance(&scene, &["~Players", "Other", "leaderstats", "Kills"]).properties.get(&rbx_dom_weak::ustr("Value")), Some(&Variant::Int64(3)));
    let actions = find(&playback["actions"], |a| a["target"] == "~Players.Other");
    let at = |a: &&Json| a["at"].as_f64().unwrap();
    let parents: Vec<(f64, &str)> = actions.iter().filter(|a| a.get("parent").is_some()).map(|a| (at(a), a["parent"].as_str().unwrap())).collect();
    assert!(parents.len() == 3 && parents[0] == (0.0, "") && parents[1].1 == "~Players" && parents[2].1.is_empty(), "{parents:?}");
    assert!((parents[1].0 - 0.05).abs() < 0.02 && parents[2].0 > 0.14, "{parents:?}");
    let named = |property: &str| -> Vec<(f64, Json)> { actions.iter().filter_map(|a| a["set"].get(property).map(|value| (at(a), value.clone()))).collect() };
    assert!(matches!(&named("DisplayName")[..], [(t, name)] if (t - 0.05).abs() < 0.02 && name == "Someone"), "{:?}", named("DisplayName"));
    assert!(matches!(&named("Team")[..], [(t, team)] if (t - 0.1).abs() < 0.02 && team == "~Teams.Red"), "{:?}", named("Team"));
}


/// A player's and a team's TeamColor are recorded as the BrickColor's number, and as `set` actions however often they change: a tween's
/// keys have values between them, which no BrickColor has. A stat's IntConstrainedValue is in the file with its value, under the name
/// files keep it by.
#[test]
fn a_recordings_team_colours_are_brick_color_numbers() {
    let (playback, _, scene, _) = record(
        r#"
        local Me = game:GetService("Players").LocalPlayer
        local Team = Instance.new("Team")
        Team.Name = "Reds"
        Team.TeamColor = BrickColor.new("Bright red")
        Team.Parent = game:GetService("Teams")
        local Stats = Instance.new("Folder")
        Stats.Name = "leaderstats"
        local Mana = Instance.new("IntConstrainedValue")
        Mana.Name = "Mana"
        Mana.MaxValue = 10
        Mana.Value = 70
        Mana.Parent = Stats
        Stats.Parent = Me
        task.delay(0.05, function()
            for _, Name in { "Bright blue", "Bright green", "Bright yellow", "Bright red" } do
                Team.TeamColor = BrickColor.new(Name)
                task.wait()
            end
        end)
        "#,
        15,
    );
    let team = instance(&scene, &["~Teams", "Reds"]);
    assert_eq!(team.properties.get(&rbx_dom_weak::ustr("TeamColor")), Some(&Variant::BrickColor(rbx_dom_weak::types::BrickColor::BrightRed)));
    let sets: Vec<Json> = find(&playback["actions"], |a| a["target"] == "~Teams.Reds" && a["set"].get("TeamColor").is_some()).iter().map(|a| a["set"]["TeamColor"].clone()).collect();
    assert_eq!(sets, [json!(23), json!(37), json!(24), json!(21)]);
    assert!(find(&playback["tweens"], |t| t["target"] == "~Teams.Reds").is_empty());
    let mana = instance(&scene, &["~Players", "Player", "leaderstats", "Mana"]);
    assert_eq!(mana.properties.get(&rbx_dom_weak::ustr("value")), Some(&Variant::Int64(10)), "{:?}", mana.properties);
}

/// Which frame a burst or a write made after the render belongs to (REC-EMIT-AFTER-RENDER; measured by ror P20 on roblox-sim's
/// rendered 0.747 client on its exact frame clock, four sessions): a client spawns an Emit's particles at the frame's particle
/// step, after its render-step bindings, so an Emit in a binding leaves in that frame and one after the frame's render (a
/// Heartbeat handler) in the next, from where that frame's bindings put the emitter; a write in Heartbeat is drawn in the next
/// frame too. ree steps a frame's Heartbeat before its render step and samples after the render step, so both carry the next
/// frame's time: a First binding writes the frame's count into Marker, and the playback stamps each with the frame whose count
/// it holds.
#[test]
fn a_burst_or_a_write_after_the_render_belongs_to_the_next_frame() {
    let (playback, _, _, _) = record(
        r#"
        local RunService = game:GetService("RunService")
        local function Block(Name, X)
            local Part = Instance.new("Part")
            Part.Name = Name
            Part.Anchored = true
            Part.Size = Vector3.new(1, 1, 1)
            Part.CFrame = CFrame.new(X, 0, 0)
            Part.Parent = workspace
            return Part
        end
        local Marker = Block("Marker", 0)
        local Late = Block("Late", 10)
        local Bound = Block("Bound", 20)
        local Plate = Block("Plate", 30)
        for _, Holder in { Late, Bound } do
            local Emitter = Instance.new("ParticleEmitter")
            Emitter.Rate = 0
            Emitter.Parent = Holder
        end
        local Frame = 0
        local Due = {}
        RunService:BindToRenderStep("First", Enum.RenderPriority.First.Value, function()
            Frame += 1
            Marker.Size = Vector3.new(Frame, 1, 1)
        end)
        RunService:BindToRenderStep("Last", Enum.RenderPriority.Last.Value + 2, function()
            local Run = Due[Frame]
            Due[Frame] = nil
            if Run then Run() end
        end)
        local Heard
        Heard = RunService.Heartbeat:Connect(function()
            if Frame >= 5 then
                Heard:Disconnect()
                Late.ParticleEmitter:Emit(1)
                Plate.Transparency = 0.5
                Due[Frame + 1] = function() Late.CFrame = CFrame.new(10, 5, 0) end
            end
        end)
        Due[8] = function()
            Bound.ParticleEmitter:Emit(1)
            local Moved
            Moved = RunService.Heartbeat:Connect(function()
                Moved:Disconnect()
                Bound.CFrame = CFrame.new(20, 5, 0)
            end)
        end
        "#,
        14,
    );
    // the recorded time of the frame whose First binding wrote `count`
    let marker = find(&playback["tweens"], |t| t["target"] == "Marker");
    let keys = marker[0]["keys"].as_array().unwrap();
    let frame_at = |count: f64| -> f64 {
        let size = |key: &Json| key["value"][0].as_f64().unwrap();
        // (keys a straight line reproduces are dropped: the frame lies on the segment)
        let pair = keys.windows(2).find(|pair| size(&pair[0]) <= count && count <= size(&pair[1])).unwrap_or_else(|| panic!("{count} in {keys:?}"));
        let (a, b) = (pair[0]["at"].as_f64().unwrap(), pair[1]["at"].as_f64().unwrap());
        a + (b - a) * (count - size(&pair[0])) / (size(&pair[1]) - size(&pair[0]))
    };
    let at = |target: &str, test: &dyn Fn(&Json) -> bool| -> f64 {
        let found = find(&playback["actions"], |a| a["target"] == target && test(a));
        assert_eq!(found.len(), 1, "{target}: {}", playback["actions"]);
        found[0]["at"].as_f64().unwrap()
    };
    let close = |a: f64, b: f64| (a - b).abs() < 1e-4;
    // after frame 5's render: frame 6's
    assert!(close(at("Late.ParticleEmitter", &|a| a["emit"].is_number()), frame_at(6.0)), "{}", playback["actions"]);
    assert!(close(at("Plate", &|a| a["set"]["Transparency"].is_number()), frame_at(6.0)), "{}", playback["actions"]);
    // in frame 8's binding: frame 8's
    assert!(close(at("Bound.ParticleEmitter", &|a| a["emit"].is_number()), frame_at(8.0)), "{}", playback["actions"]);
}

/// `ree run` of `harness` (a server run when `server`) with `extra` arguments: the printed lines
fn harness_lines(name: &str, harness: &str, server: bool, extra: &[&str]) -> Vec<String> {
    harness_lines_with(name, harness, &[], server, extra)
}

/// [`harness_lines`] with files mounted under the harness as its children (`Harness/<file>`: a module, a `.server.luau` Script, a
/// `.client.luau` LocalScript), the scripts a harness at identity 2 cannot make by writing their Source
fn harness_lines_with(name: &str, harness: &str, children: &[(&str, &str)], server: bool, extra: &[&str]) -> Vec<String> {
    let root = std::env::temp_dir().join(format!("ree-{name}-test-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    std::fs::create_dir_all(root.join("place")).unwrap();
    std::fs::write(root.join("Harness.luau"), harness).unwrap();
    if !children.is_empty() {
        std::fs::create_dir_all(root.join("Harness")).unwrap();
    }
    for (file, text) in children {
        std::fs::write(root.join("Harness").join(file), text).unwrap();
    }
    let place = root.join("place").to_string_lossy().into_owned();
    let file = root.join("Harness.luau").to_string_lossy().into_owned();
    let mut args: Vec<String> = ["--harness", &file, "--roots", &place, "--seconds", "1", "--mode", "play"].iter().map(|s| s.to_string()).collect();
    if server {
        args.extend(["--run-context", "server"].map(str::to_owned));
    }
    args.extend(extra.iter().map(|s| s.to_string()));
    let parsed = super::run::parse(&args, false).expect("arguments");
    let (done, emulator) = super::run::execute_with(&parsed, &crate::launch::Host::default(), false, false).expect("run");
    let mut bytes = Vec::new();
    done.print(&mut bytes).expect("printed");
    drop(emulator);
    let _ = std::fs::remove_dir_all(&root);
    let summary: Json = serde_json::from_str(&String::from_utf8(bytes).expect("UTF-8")).expect("one line of JSON");
    summary["output"].as_array().expect("output").iter().filter(|line| line["kind"] == "print").map(|line| line["message"].as_str().unwrap_or_default().to_string()).collect()
}

/// `--identity 4` runs the harness's own code at the command bar's identity (scripts.rs HARNESS; measured, roblox-sim 0.747, a client
/// and a server: tools/parity/probes/identity_four.luau): it writes RunContext (a change fires Source's Changed and signal, then
/// RunContext's; a LocalScript keeps its own), makes a PluginAction but no Player, writes Lighting.LightingStyle, and what it spawns,
/// defers and connects keeps the identity, whoever fires the handler; a script it starts runs at a game script's, a module's function
/// at its caller's, a module's chunk at its requirer's (the harness's copy in the Studio VM at 4, then the game script's own at 2:
/// `chunk=false` is the last load's). Without the option the harness is a game script.
#[test]
fn the_harnesses_identity_is_a_run_option() {
    let harness = r##"return function(Context)
	local RS = game:GetService("ReplicatedStorage")
	local IS_SERVER = game:GetService("RunService"):IsServer()
	local function try(F) local Ok, Problem = pcall(F) return if Ok then "ok" else (string.gsub(tostring(Problem), "^.-:%d+: ", "")) end
	print("new", try(function() Instance.new("PluginAction") end), try(function() Instance.new("Player") end))
	print("style", try(function() game:GetService("Lighting").LightingStyle = Enum.LightingStyle.Soft end))
	local S = Instance.new("Script")
	local Seen = {}
	S.Changed:Connect(function(Name) table.insert(Seen, Name) end)
	-- (a game script is refused Source's signal, as a client refuses it; identity 4 connects it)
	pcall(function() S:GetPropertyChangedSignal("Source"):Connect(function() table.insert(Seen, "source signal") end) end)
	S:GetPropertyChangedSignal("RunContext"):Connect(function() table.insert(Seen, "signal") end)
	print("write", try(function() S.RunContext = Enum.RunContext.Client S.RunContext = "Client" end), tostring(S.RunContext), try(function() S.RunContext = "Nope" end))
	local L = Instance.new("LocalScript")
	print("local", try(function() L.RunContext = Enum.RunContext.Server end), tostring(L.RunContext))
	task.wait()
	print("changed", table.concat(Seen, " "))
	local Log = Instance.new("Folder")
	Log.Name = "Log"
	Log.Parent = RS
	local Bindable = Instance.new("BindableEvent")
	Bindable.Name = "Bindable"
	Bindable.Parent = RS
	local function attempt(Label) local Ok = pcall(function() Instance.new("Script").RunContext = Enum.RunContext.Client end) Log:SetAttribute(Label, Ok)
	end
	attempt("own")
	task.spawn(function() attempt("spawned") end)
	task.defer(function() attempt("deferred") end)
	Bindable.Event:Connect(function(From) attempt("handler_" .. From) end)
	-- (the module and the game's script are files mounted under the harness, moved into place: a game script cannot write Source)
	local Module = script.Module
	Module.Parent = RS
	require(Module)("function")
	local Game = if IS_SERVER then script.GameServer else script.GameClient
	Game.Parent = if IS_SERVER then game:GetService("ServerScriptService") else game:GetService("ReplicatedFirst")
	task.wait(0.2)
	local Names = {}
	for Name, Ok in Log:GetAttributes() do
		table.insert(Names, Name .. "=" .. tostring(Ok))
	end
	table.sort(Names)
	print("threads", table.concat(Names, " "))
	print("source", try(function() local Made = Instance.new("ModuleScript") Made.Source = "return 7" assert(require(Made) == 7) end))
	print("@done")
end
"##;
    let attempt = "local function attempt(Label) local Ok = pcall(function() Instance.new(\"Script\").RunContext = Enum.RunContext.Client end) game:GetService(\"ReplicatedStorage\").Log:SetAttribute(Label, Ok) end\n";
    let module = format!("{attempt}attempt(\"chunk\") return attempt");
    let game = format!("{attempt}attempt(\"script\") require(game:GetService(\"ReplicatedStorage\").Module)(\"script_calls\") game:GetService(\"ReplicatedStorage\").Bindable:Fire(\"script\")");
    let children = [("Module.luau", module.as_str()), ("GameServer.server.luau", game.as_str()), ("GameClient.client.luau", game.as_str())];
    let refused = |member: &str| format!("The current thread cannot write '{member}' (lacking capability PluginOrOpenCloud)");
    for server in [false, true] {
        let lines = harness_lines_with("identity", harness, &children, server, &["--identity", "4"]);
        assert_eq!(
            lines[..7],
            [
                "new ok The current thread cannot create 'Player' (lacking capability WritePlayer)".to_string(),
                "style ok".into(),
                "write ok Enum.RunContext.Client Unable to assign property RunContext. Invalid value \"Nope\" for enum RunContext".into(),
                "local ok Enum.RunContext.Legacy".into(),
                "changed Source source signal RunContext signal".into(),
                "threads chunk=false deferred=true function=true handler_script=true own=true script=false script_calls=false spawned=true".into(),
                "source ok".into(),
            ],
            "server {server}: {lines:?}"
        );
        let lines = harness_lines_with("game-identity", harness, &children, server, &[]);
        assert_eq!(lines[0], "new The current thread cannot create 'PluginAction' (lacking capability Plugin) The current thread cannot create 'Player' (lacking capability WritePlayer)", "{lines:?}");
        assert!(lines[2].starts_with(&format!("write {}", refused("RunContext"))), "{lines:?}");
        assert!(lines[5].starts_with("threads") && !lines[5].contains("=true"), "{lines:?}");
        assert_eq!(lines[6], format!("source {}", refused("Source")), "{lines:?}");
    }
}

/// The attributes of the folder `VmLog` a harness printed at its end, one `Name=value` a line in name order (the vm_split tests)
fn vm_log(name: &str, harness: &str, game: &str, server: bool, extra: &[&str]) -> Vec<String> {
    let text = format!("{GAME_PUT}{game}");
    let children = [("GameServer.server.luau", text.as_str()), ("GameClient.client.luau", text.as_str())];
    harness_lines_with(name, harness, &children, server, extra).into_iter().filter(|line| line != "@done").collect()
}

/// What each vm_split test's game script starts with: its `RS`, `Log` and `put`, as the harness's
const GAME_PUT: &str = "local RS = game:GetService(\"ReplicatedStorage\") local Log = RS.VmLog local function put(Name, ...) local Parts = table.pack(...) for Index = 1, Parts.n do Parts[Index] = (string.gsub(tostring(Parts[Index]), \"^.-:%d+: \", \"\")) end Log:SetAttribute(Name, table.concat(Parts, \" \", 1, Parts.n)) end\n";

/// The Luau the vm_split tests share: a `VmLog` folder, `put(Name, ...)` (values as text, a position taken off an error) and
/// `finish()` (prints the folder's attributes in name order)
const VM_LOG: &str = r##"local RS = game:GetService("ReplicatedStorage")
local IS_SERVER = game:GetService("RunService"):IsServer()
local Log = Instance.new("Folder")
Log.Name = "VmLog"
Log.Parent = RS
local function put(Name, ...)
	local Parts = table.pack(...)
	for Index = 1, Parts.n do
		Parts[Index] = (string.gsub(tostring(Parts[Index]), "^.-:%d+: ", ""))
	end
	Log:SetAttribute(Name, table.concat(Parts, " ", 1, Parts.n))
end
local function finish()
	local Names = {}
	for Name, Value in Log:GetAttributes() do
		table.insert(Names, Name .. "=" .. tostring(Value))
	end
	table.sort(Names)
	for _, Line in Names do
		print(Line)
	end
	print("@done")
end
local function waitFor(Name)
	while not Log:GetAttribute(Name) do
		task.wait()
	end
end
-- (the game's script: the file vm_log mounts under the harness for this side, as a harness at identity 2 may not write Source)
local function startGame()
	local Game = script[if IS_SERVER then "GameServer" else "GameClient"]
	Game.Parent = if IS_SERVER then game:GetService("ServerScriptService") else game:GetService("ReplicatedFirst")
	return Game
end
"##;

/// Issue 77: in a play run `--identity 4` runs the harness in the DataModel's Studio VM, a game script in the game's (measured,
/// roblox-sim 0.747, a client and a server alike, three captures: tools/parity/probes/vm_split.luau): `_G` and `shared` are each
/// VM's, a function crosses as one that raises `Attempt to load a function from a different Lua VM`, and each VM loads its own copy
/// of a module (its chunk at its requirer's identity: 4 for the harness's), a failing one and one that yields too. Without the
/// option the harness is in the game's VM and shares all of it.
#[test]
fn identity_four_runs_the_harness_in_the_studio_vm() {
    let game_script = r##"put("GameSlow", require(RS.Slow).ByHere == true)
put("GlobalCall", pcall(function() return _G.FromHere() end))
put("GlobalRead", _G.HereValue, shared.HereShared)
put("HandedCall", pcall(function() return RS.Probe:Invoke()() end))
local Mine = require(RS.Shared)
put("SameTable", Mine.Marked == true)
Mine.ByGame = true
put("GameFail", pcall(require, RS.Fail))
_G.FromGame = function() return "called" end
_G.GameValue = "set by game"
shared.GameShared = "game shared"
local GameProbe = Instance.new("BindableFunction")
GameProbe.Name = "GameProbe"
GameProbe.OnInvoke = function() return function() return "called" end end
GameProbe.Parent = RS
Log:SetAttribute("Done", true)
"##;
    let harness = format!(
        "return function(Context)\n{VM_LOG}{}",
        r##"
	_G.FromHere = function() return "called" end
	_G.HereValue = "set here"
	shared.HereShared = "shared here"
	local Probe = Instance.new("BindableFunction")
	Probe.Name = "Probe"
	Probe.OnInvoke = function() return function() return "called" end end
	Probe.Parent = RS
	local Module = Instance.new("ModuleScript")
	Module.Name = "Shared"
	Context.StandIn(Module, 'local Log = game:GetService("ReplicatedStorage").VmLog local Loads = (Log:GetAttribute("Loads") or 0) + 1 Log:SetAttribute("Loads", Loads) Log:SetAttribute("ChunkIdentity4_" .. Loads, (pcall(function() Instance.new("Script").RunContext = Enum.RunContext.Client end))) return { Loads = Loads }')
	Module.Parent = RS
	local Fail = Instance.new("ModuleScript")
	Fail.Name = "Fail"
	Context.StandIn(Fail, 'local Log = game:GetService("ReplicatedStorage").VmLog Log:SetAttribute("FailLoads", (Log:GetAttribute("FailLoads") or 0) + 1) error("boom")')
	Fail.Parent = RS
	local Slow = Instance.new("ModuleScript")
	Slow.Name = "Slow"
	Context.StandIn(Slow, 'local Log = game:GetService("ReplicatedStorage").VmLog Log:SetAttribute("SlowLoads", (Log:GetAttribute("SlowLoads") or 0) + 1) task.wait(0.1) return {}')
	Slow.Parent = RS
	require(Module).Marked = true
	put("HereFail", pcall(require, Fail))
	task.spawn(function() require(Slow).ByHere = true end)
	startGame()
	waitFor("Done")
	put("GlobalCallBack", pcall(function() return _G.FromGame() end))
	put("GlobalReadBack", _G.GameValue, shared.GameShared)
	put("HandedCallBack", pcall(function() return RS.GameProbe:Invoke()() end))
	put("SameTableBack", require(RS.Shared).Marked == true, require(RS.Shared).ByGame == true)
	finish()
end
"##
    );
    let foreign = "false Attempt to load a function from a different Lua VM";
    let failed = "false Requested module experienced an error while loading";
    for server in [false, true] {
        let studio = vm_log("vm-modules-studio", &harness, game_script, server, &["--identity", "4"]);
        let expected: Vec<String> = [
            "ChunkIdentity4_1=true".to_string(),
            "ChunkIdentity4_2=false".into(),
            "Done=true".into(),
            "FailLoads=2".into(),
            format!("GameFail={failed}"),
            "GameSlow=false".into(),
            "GlobalCall=false attempt to call a nil value".into(),
            "GlobalCallBack=false attempt to call a nil value".into(),
            "GlobalRead=nil nil".into(),
            "GlobalReadBack=nil nil".into(),
            format!("HandedCall={foreign}"),
            format!("HandedCallBack={foreign}"),
            format!("HereFail={failed}"),
            "Loads=2".into(),
            "SameTable=false".into(),
            "SameTableBack=true false".into(),
            "SlowLoads=2".into(),
        ]
        .into();
        assert_eq!(studio, expected, "server {server}");
        let game = vm_log("vm-modules-game", &harness, game_script, server, &[]);
        let expected: Vec<String> = [
            "ChunkIdentity4_1=false".to_string(),
            "Done=true".into(),
            "FailLoads=1".into(),
            format!("GameFail={failed}"),
            "GameSlow=true".into(),
            "GlobalCall=true called".into(),
            "GlobalCallBack=true called".into(),
            "GlobalRead=set here shared here".into(),
            "GlobalReadBack=set by game game shared".into(),
            "HandedCall=true called".into(),
            "HandedCallBack=true called".into(),
            format!("HereFail={failed}"),
            "Loads=1".into(),
            "SameTable=true".into(),
            "SameTableBack=true true".into(),
            "SlowLoads=1".into(),
        ]
        .into();
        assert_eq!(game, expected, "server {server}");
    }
}

/// What crosses between the Studio VM, the game's and an Actor's (measured as above): a function sent through a BindableEvent
/// reaches a handler or a waiting thread of its own VM as it is and one of another VM as a function that raises, in a table too,
/// from an Actor's script too; an Invoke's arguments and results so too (each crossing a new function: not rawequal, read by
/// `debug.info` as a C function), a foreign function sent back is not the original, and a callback the harness set runs at its
/// identity whoever invokes it
#[test]
fn functions_cross_between_vms_as_functions_that_raise() {
    let game_script = r##"local Event = RS.Event
local Own = function() return "called" end
Event.Event:Connect(function(Tag, F, T)
	put("GameGot" .. Tag, type(F), rawequal(F, Own), pcall(F), pcall(T.f), pcall(T.inner.g))
end)
local F, T, F3 = RS.Probe:Invoke(Own, { f = Own })
put("Handed", type(F), rawequal(F, F3), rawequal(F, T.f), pcall(F), pcall(T.f), pcall(T.inner.g))
put("HandedInfo", debug.info(F, "sl"))
Event:Fire("FromGame", Own, { f = Own, inner = { g = Own } })
Event:Fire("Back", F, { f = F, inner = { g = F } })
Log:SetAttribute("GameReady", true)
"##;
    let harness = format!(
        "return function(Context)\n{VM_LOG}{}",
        r##"
	local Mine = function() return "called" end
	local Event = Instance.new("BindableEvent")
	Event.Name = "Event"
	Event.Parent = RS
	Event.Event:Connect(function(Tag, F, T)
		put("HereGot" .. Tag, type(F), rawequal(F, Mine), pcall(F), pcall(T.f), pcall(T.inner.g))
	end)
	task.spawn(function()
		local Tag, F, T = Event.Event:Wait()
		put("HereWaited" .. Tag, pcall(F), pcall(T.f))
	end)
	local Probe = Instance.new("BindableFunction")
	Probe.Name = "Probe"
	Probe.OnInvoke = function(Arg, T)
		put("InvokeArg", type(Arg), pcall(Arg), pcall(T.f))
		put("InvokeIdentity4", (pcall(function() Instance.new("Script").RunContext = Enum.RunContext.Client end)))
		task.wait()
		return Mine, { f = Mine, inner = { g = Mine } }, Mine
	end
	Probe.Parent = RS
	local Actor = Instance.new("Actor")
	local ActorScript = Instance.new("Script")
	if not IS_SERVER then
		ActorScript.RunContext = Enum.RunContext.Client
	end
	ActorScript.Source = 'local RS = game:GetService("ReplicatedStorage") while not RS.VmLog:GetAttribute("Go") do task.wait() end local function F() return "called" end RS.Event:Fire("FromActor", F, { f = F, inner = { g = F } })'
	ActorScript.Parent = Actor
	Actor.Parent = workspace
	startGame()
	waitFor("GameReady")
	Event:Fire("FromHere", Mine, { f = Mine, inner = { g = Mine } })
	Log:SetAttribute("Go", true)
	task.wait(0.2)
	finish()
end
"##
    );
    // (a call's results but the last argument's are its first: `pcall(F), pcall(T.f)` puts `false false <message>`)
    let foreign = "false Attempt to load a function from a different Lua VM";
    let thrice = format!("false false {foreign}");
    for server in [false, true] {
        let lines = vm_log("vm-crossing", &harness, game_script, server, &["--identity", "4"]);
        let expected: Vec<String> = [
            format!("GameGotBack=function false {thrice}"),
            format!("GameGotFromActor=function false {thrice}"),
            "GameGotFromGame=function true true true true called".into(),
            format!("GameGotFromHere=function false {thrice}"),
            "GameReady=true".into(),
            "Go=true".into(),
            format!("Handed=function false false {thrice}"),
            "HandedInfo=[C] -1".into(),
            format!("HereGotBack=function false {thrice}"),
            format!("HereGotFromActor=function false {thrice}"),
            format!("HereGotFromGame=function false {thrice}"),
            "HereGotFromHere=function true true true true called".into(),
            format!("HereWaitedFromGame=false {foreign}"),
            format!("InvokeArg=function false {foreign}"),
            "InvokeIdentity4=true".into(),
        ]
        .into();
        assert_eq!(lines, expected, "server {server}");
    }
}

/// Each VM draws its own math.random stream of the same generator and its own unseeded Random.new() sequence, both from the run's
/// seed (Context.SetRandomSeed restarts both), and every library table is frozen in each (measured as above: a job's reseed and
/// draws between two of a game script's draws in one frame leave the game's second as it was, and a job seeded as the game was
/// draws what it does; isfrozen, a write and rawset refused)
#[test]
fn each_vm_has_its_own_random_stream_and_frozen_libraries() {
    let game_script = r##"put("GameFirst", math.random(1, 1000000))
put("GameFrozen", table.isfrozen(math), pcall(function() math.random = nil end))
math.randomseed(42)
local C1, C2 = math.random(1, 1000000), math.random(1, 1000000)
math.randomseed(42)
local A1 = math.random(1, 1000000)
local Drawn, HereRandom = RS.Reseed:Invoke()
local A2 = math.random(1, 1000000)
math.randomseed(7)
for _ = 1, 10 do
	math.random()
end
put("Rng", A1 == C1, A2 == C2, Drawn == math.random(1, 1000000))
put("GameRandom", Random.new():NextInteger(1, 1000000) == HereRandom)
Log:SetAttribute("Done", true)
"##;
    let harness = format!(
        "return function(Context)\n{VM_LOG}{}",
        r##"
	local Reseed = Instance.new("BindableFunction")
	Reseed.Name = "Reseed"
	Reseed.OnInvoke = function()
		math.randomseed(7)
		for _ = 1, 10 do
			math.random()
		end
		return math.random(1, 1000000), Random.new():NextInteger(1, 1000000)
	end
	Reseed.Parent = RS
	put("HereFrozen", table.isfrozen(math), table.isfrozen(string), table.isfrozen(task), table.isfrozen(Random), table.isfrozen(Vector3), pcall(function() math.Mark = 1 end), pcall(rawset, table, "Mark", 1))
	Context.SetRandomSeed(5)
	local First = math.random(1, 1000000)
	startGame()
	waitFor("Done")
	put("SameFirst", tostring(Log:GetAttribute("GameFirst")) == tostring(First))
	finish()
end
"##
    );
    let frozen = "true true true true true false false attempt to modify a readonly table";
    for server in [false, true] {
        let lines = vm_log("vm-random-studio", &harness, game_script, server, &["--identity", "4"]);
        let expected: Vec<String> = [
            "Done=true".to_string(),
            "GameFirst=".into(),
            "GameFrozen=true false attempt to modify a readonly table".into(),
            "GameRandom=true".into(),
            format!("HereFrozen={frozen}"),
            "Rng=true true true".into(),
            "SameFirst=true".into(),
        ]
        .into();
        let lines: Vec<String> = lines.into_iter().map(|line| if line.starts_with("GameFirst=") { "GameFirst=".into() } else { line }).collect();
        assert_eq!(lines, expected, "server {server}");
        // (one VM: the harness's draws are the game's stream's)
        let lines = vm_log("vm-random-game", &harness, game_script, server, &[]);
        assert!(lines.contains(&"Rng=true false true".to_string()) && lines.contains(&"SameFirst=false".to_string()) && lines.contains(&format!("HereFrozen={frozen}")), "server {server}: {lines:?}");
    }
}

/// Context.OnRequest's handler set by a harness in the Studio VM runs in its own VM at identity 4 when a game script's request asks
/// it, the request waiting for it (a yield) and failing with the string it returns; the game's code keeps its own `_G`
#[test]
fn a_studio_harness_answers_the_games_requests_in_its_own_context() {
    let harness = r##"return function(Context)
	_G.HarnessMark = "studio"
	Context.OnRequest(function(Request)
		local Identity4 = pcall(function() Instance.new("Script").RunContext = Enum.RunContext.Client end)
		print("handler", Request.Method, Request.Key, Identity4, _G.HarnessMark)
		task.wait(0.2)
		if Request.Key == "bad" then
			return "denied"
		end
		return nil
	end)
	local Game = Instance.new("Script")
	Game.Source = [[
local Store = game:GetService("DataStoreService"):GetDataStore("S")
local Started = os.clock()
print("get", pcall(Store.GetAsync, Store, "k"))
print("waited", os.clock() - Started >= 0.2)
print("bad", pcall(Store.GetAsync, Store, "bad"))
print("mark", _G.HarnessMark)
print("@done")
]]
	Game.Parent = game:GetService("ServerScriptService")
	task.wait(2)
end
"##;
    let lines = harness_lines("vm-requests", harness, true, &["--identity", "4"]);
    assert_eq!(lines, ["handler GetAsync k true studio", "get true nil", "waited true", "handler GetAsync bad true studio", "bad false denied", "mark nil", "@done"], "{lines:?}");
}

/// In a loopback run `--identity 4` puts each side's harness in that side's Studio VM: a game script on either side keeps its own
/// `_G` and its own copy of a module the harness required
#[test]
fn each_loopback_side_has_a_studio_vm_of_its_own() {
    let harness = r##"local function side(Name)
	return function(Context)
		local RS = game:GetService("ReplicatedStorage")
		_G.Mark = Name
		local Module = Instance.new("ModuleScript")
		Module.Name = "Shared" .. Name
		Module.Source = "return {}"
		Module.Parent = RS
		require(Module).Marked = true
		local Game = Instance.new(if Name == "Server" then "Script" else "LocalScript")
		Game.Source = 'print("' .. Name .. '", _G.Mark, require(game:GetService("ReplicatedStorage").Shared' .. Name .. ').Marked)'
		Game.Parent = if Name == "Server" then game:GetService("ServerScriptService") else game:GetService("Players").LocalPlayer:WaitForChild("PlayerGui")
		task.wait(0.5)
		print(Name .. " own", _G.Mark, require(Module).Marked)
	end
end
return { Server = side("Server"), Client = side("Client") }
"##;
    let mut lines = harness_lines("vm-loopback", harness, false, &["--run-context", "loopback", "--identity", "4"]);
    lines.sort();
    assert_eq!(lines, ["Client nil nil", "Client own Client true", "Server nil nil", "Server own Server true"], "{lines:?}");
}

/// Issue 78: `--identity 5` runs the harness as a plugin's code in a play run (measured in a Studio 0.748 playtest, a local plugin in
/// its server and client, two playtests: tools/parity/probes/plugin_services.luau, script_editor.luau, vm_split.luau): it holds a
/// plugin's capabilities (Plugin and PluginOrOpenCloud, not LocalUser), gets CoreGui, StudioService and ScriptEditorService (the
/// DataModel holds the last two for it from the start), edits a module no editor has open and requires the new text, and the modules
/// it requires get the services at their top level, a nested one too. The callback runs as its caller (identity and VM). A game script
/// it starts afterwards gets nil for each service by every route, its own `_G`, and the edited module's new text.
#[test]
fn identity_five_runs_the_harness_as_plugin_code() {
    let harness = r##"return function(Context)
	local RS = game:GetService("ReplicatedStorage")
	local IS_SERVER = game:GetService("RunService"):IsServer()
	local function try(F) local Ok, Problem = pcall(F) return if Ok then "ok" else (string.gsub(tostring(Problem), "^.-:%d+: ", "")) end
	print("held", typeof(game:FindService("StudioService")), typeof(game:FindFirstChild("ScriptEditorService")), typeof(game:FindFirstChildOfClass("CoreGui")))
	local SES = game:GetService("ScriptEditorService")
	print("services", typeof(SES), typeof(game:GetService("CoreGui")), typeof(game:GetService("StudioService")))
	print("caps", try(function() Instance.new("PluginAction") end), try(function() Instance.new("DebuggerWatch") end))
	print("settings", typeof(settings()), typeof(settings():GetService("RenderSettings")))
	local Main = Instance.new("ModuleScript")
	Main.Name = "PluginMain"
	Main.Source = "return 1"
	Main.Parent = RS
	SES:UpdateSourceAsync(Main, function(Old) return "return 7" end)
	print("edited", require(Main), Main.Source, SES:GetEditorSource(Main))
	local Lib = Instance.new("ModuleScript")
	Lib.Name = "Lib"
	Lib.Source = 'local Inner = require(script.Inner) return { top = typeof(game:GetService("ScriptEditorService")), inner = Inner }'
	local Inner = Instance.new("ModuleScript")
	Inner.Name = "Inner"
	Inner.Source = 'return typeof(game:GetService("CoreGui"))'
	Inner.Parent = Lib
	Lib.Parent = RS
	local Got = require(Lib)
	print("modules", Got.top, Got.inner)
	_G.PluginMark = "plugin"
	SES:UpdateSourceAsync(Main, function() print("callback", try(function() Instance.new("PluginAction") end), _G.PluginMark) return nil end)
	local Game = Instance.new(if IS_SERVER then "Script" else "LocalScript")
	Game.Source = [[
print("game", game:GetService("ScriptEditorService"), game:FindService("CoreGui"), game:FindFirstChild("StudioService"), game:FindFirstChildOfClass("ScriptEditorService"), _G.PluginMark)
local Listed = 0
for _, Child in game:GetChildren() do
	if Child.ClassName == "ScriptEditorService" or Child.ClassName == "CoreGui" or Child.ClassName == "StudioService" then
		Listed += 1
	end
end
print("game listed", Listed, pcall(function() return game.StudioService end))
print("game requires", require(game:GetService("ReplicatedStorage").PluginMain))
print("game settings", pcall(settings))
]]
	Game.Parent = if IS_SERVER then game:GetService("ServerScriptService") else game:GetService("ReplicatedFirst")
	task.wait(0.2)
end
"##;
    for server in [false, true] {
        let lines = harness_lines("plugin-identity", harness, server, &["--identity", "5"]);
        assert_eq!(
            lines,
            [
                "held Instance Instance Instance",
                "services Instance Instance Instance",
                "caps ok The current thread cannot create 'DebuggerWatch' (lacking capability LocalUser)",
                "settings Instance Instance",
                "edited 7 return 7 return 7",
                "modules Instance Instance",
                "callback ok plugin",
                "game nil nil nil nil nil",
                "game listed 0 true nil",
                "game requires 7",
                "game settings false The current thread cannot call 'settings' (lacking capability Plugin)",
            ],
            "server {server}"
        );
    }
    // (a game script's identity 2: none of the three)
    let lines = harness_lines("plugin-identity-game", "return function() print(game:GetService('ScriptEditorService'), game:GetService('StudioService'), game:GetService('CoreGui')) end", false, &[]);
    assert_eq!(lines, ["nil nil nil"]);
}

/// Which of the services a game script gets nil for Studio's own code gets, by its identity and side (measured: identity 4 on
/// roblox-sim 0.747, 5 in a Studio 0.748 playtest; services/studio_view.rs SEEN), and which the DataModel holds for it from the start
/// (CoreGui at both; StudioService and ScriptEditorService at 5)
#[test]
fn studio_code_gets_the_services_of_its_identity() {
    let harness = r##"return function(Context)
	local Held = {}
	for _, Name in { "CoreGui", "StudioService", "ScriptEditorService" } do
		table.insert(Held, typeof(game:FindService(Name)))
	end
	local Got = {}
	for _, Name in { "VersionControlService", "SpawnerService", "LuaWebService", "RemoteDebuggerServer", "AccountService" } do
		table.insert(Got, typeof(game:GetService(Name)))
	end
	print(table.concat(Held, " ") .. " | " .. table.concat(Got, " "))
end
"##;
    let answers = |identity: &str, server: bool| harness_lines(&format!("studio-services-{identity}"), harness, server, &["--identity", identity]);
    assert_eq!(answers("4", false), ["Instance nil nil | Instance nil nil nil nil"]);
    assert_eq!(answers("4", true), ["Instance nil nil | Instance Instance nil nil nil"]);
    assert_eq!(answers("5", false), ["Instance Instance Instance | nil nil Instance Instance nil"]);
    assert_eq!(answers("5", true), ["Instance Instance Instance | nil Instance Instance Instance nil"]);
    assert_eq!(answers("2", false), ["nil nil nil | nil nil nil nil nil"]);
}

/// An edit run's code is a plugin's unless the command line gives `--identity 2`, which makes it a game script's (its capabilities
/// and the services a game script gets), with the edit run's clocks and RunService answers; `--identity 4` is the command bar's
/// (LocalUser too), `5` a plugin's as the default
#[test]
fn an_explicit_identity_two_makes_an_edit_runs_code_a_game_scripts() {
    let harness = r##"return function(Context)
	local function try(F) local Ok, Problem = pcall(F) return if Ok then "ok" else (string.gsub(tostring(Problem), "^.-:%d+: ", "")) end
	print(try(function() Instance.new("PluginAction") end), try(function() Instance.new("DebuggerWatch") end), try(settings), typeof(game:GetService("CoreGui")), game:GetService("RunService"):IsRunning())
end
"##;
    let edit = |extra: &[&str]| {
        let mut args = vec!["--mode", "edit", "--run-context", "edit"];
        args.extend_from_slice(extra);
        harness_lines(&format!("edit-identity-{}", extra.join("")), harness, false, &args)
    };
    let plugin = "ok The current thread cannot create 'DebuggerWatch' (lacking capability LocalUser) ok Instance false";
    assert_eq!(edit(&[]), [plugin]);
    assert_eq!(edit(&["--identity", "5"]), [plugin]);
    assert_eq!(edit(&["--identity", "4"]), ["ok ok ok Instance false"]);
    assert_eq!(
        edit(&["--identity", "2"]),
        ["The current thread cannot create 'PluginAction' (lacking capability Plugin) The current thread cannot create 'DebuggerWatch' (lacking capability LocalUser) The current thread cannot call 'settings' (lacking capability Plugin) nil false"]
    );
}

/// printidentity prints the calling thread's identity (measured: roblox-sim 0.747 at 4 and 2, a Studio 0.748 playtest's local plugin
/// at 5, in edit too: tools/parity/probes/print_identity.luau): the harness's threads, what they spawn and the modules they require at
/// its identity, a game script it starts at 2, a plugin's line followed by "Current asset id is -2"; an edit run's code at a plugin's
/// 5, at 2 when the command line gives `--identity 2`; the prefix the last argument's text, "(null)" for one that is neither a string
/// nor a number
#[test]
fn printidentity_prints_the_calling_threads_identity() {
    let harness = r##"return function(Context)
	printidentity()
	printidentity("root")
	task.spawn(function() printidentity("spawn") end)
	printidentity("a", 7)
	printidentity({})
	local Module = Instance.new("ModuleScript")
	Context.StandIn(Module, 'printidentity("chunk") return 1')
	require(Module)
	-- (a game script it starts, where it may write Source: at 4 and 5)
	local Game = Instance.new(if game:GetService("RunService"):IsServer() then "Script" else "LocalScript")
	if game:GetService("RunService"):IsRunning() and pcall(function() Game.Source = 'printidentity("game")' end) then
		Game.Parent = if game:GetService("RunService"):IsServer() then game:GetService("ServerScriptService") else game:GetService("ReplicatedFirst")
		task.wait(0.1)
	end
end
"##;
    let run = |args: &[&str]| harness_lines(&format!("printidentity-{}", args.join("")), harness, false, args);
    let lines = |identity: &str, game: bool| {
        let plugin = identity == "5";
        let mut lines = Vec::new();
        for prefix in ["Current identity is", "root", "spawn", "7", "(null)", "chunk"] {
            lines.push(format!("{prefix} {identity}"));
            if plugin {
                lines.push("Current asset id is -2".to_string());
            }
        }
        if game {
            lines.push("game 2".to_string());
        }
        lines
    };
    assert_eq!(run(&[]), lines("2", false));
    assert_eq!(run(&["--identity", "4"]), lines("4", true));
    assert_eq!(run(&["--identity", "5"]), lines("5", true));
    assert_eq!(run(&["--mode", "edit", "--run-context", "edit"]), lines("5", false));
    assert_eq!(run(&["--mode", "edit", "--run-context", "edit", "--identity", "2"]), lines("2", false));
    assert_eq!(run(&["--mode", "edit", "--run-context", "edit", "--identity", "4"]), lines("4", false));
}

/// In a loopback run `--identity 5` makes each side's harness a plugin's code on that side
#[test]
fn each_loopback_side_runs_plugin_code() {
    let harness = r##"local function side(Name)
	return function(Context)
		local SES = game:GetService("ScriptEditorService")
		local Module = Instance.new("ModuleScript")
		Module.Source = "return 1"
		SES:UpdateSourceAsync(Module, function() return "return '" .. Name .. "'" end)
		print(Name, typeof(SES), require(Module))
	end
end
return { Server = side("Server"), Client = side("Client") }
"##;
    let mut lines = harness_lines("plugin-loopback", harness, false, &["--run-context", "loopback", "--identity", "5"]);
    lines.sort();
    assert_eq!(lines, ["Client Instance Client", "Server Instance Server"], "{lines:?}");
}

#[test]
fn reduce_motion_falls_back_on_subnormal_slopes() {
    let mut c0 = [0.0f64; 12];
    let mut c1 = [0.0f64; 12];
    let mut c2 = [0.0f64; 12];
    c0[3] = 0.0;
    c1[3] = 1e-6;
    c2[3] = -0.000265333600000021;
    let keys = vec![
        super::MotionKey { at: 0.0, cframe: c0 },
        super::MotionKey { at: 1.2749999999999999e308, cframe: c1 },
        super::MotionKey { at: 1.7e308, cframe: c2 },
    ];
    let reduced = super::reduce_motion(keys);
    assert_eq!(reduced.len(), 3, "subnormal cone slope must fall back to exact residual test and keep middle key");
}

/// Styled GUI is recorded as a client draws it: a styled Frame's BackgroundTransparency is its styled value (the file's and each
/// change's), and the pseudo-instances its rules make (`#Panel::UICorner`, `::UIStroke`) are copies of their class under its copy,
/// their values followed and parented out once no rule makes them.
#[test]
fn styled_gui_is_recorded_as_a_client_draws_it() {
    let (playback, _, scene, _) = record(
        r##"
        local PlayerGui = game:GetService("Players").LocalPlayer:WaitForChild("PlayerGui")
        local Gui = Instance.new("ScreenGui")
        Gui.Name = "Hud"
        local Sheet = Instance.new("StyleSheet")
        Sheet.Parent = Gui
        local Rule = Instance.new("StyleRule")
        Rule.Selector = "#Panel"
        Rule:SetProperty("BackgroundTransparency", 0.25)
        Rule.Parent = Sheet
        local Corner = Instance.new("StyleRule")
        Corner.Selector = "#Panel::UICorner"
        Corner:SetProperty("CornerRadius", UDim.new(0, 9))
        Corner.Parent = Sheet
        local Stroke = Instance.new("StyleRule")
        Stroke.Selector = "#Panel::UIStroke"
        Stroke:SetProperty("Thickness", 3)
        Stroke.Parent = Sheet
        local Link = Instance.new("StyleLink")
        Link.StyleSheet = Sheet
        Link.Parent = Gui
        local Panel = Instance.new("Frame")
        Panel.Name = "Panel"
        Panel.Parent = Gui
        Gui.Parent = PlayerGui
        task.delay(0.1, function()
            Rule:SetProperty("BackgroundTransparency", 0.75)
            Stroke:SetProperty("Thickness", 5)
        end)
        task.delay(0.2, function()
            Stroke.Selector = "#Nope::UIStroke"
        end)
        "##,
        20,
    );
    let target = "PlayerGui.Hud.Panel";
    let transparency: Vec<f64> = find(&playback["actions"], |a| a["target"] == target && a["set"]["BackgroundTransparency"].is_number())
        .iter()
        .map(|a| a["set"]["BackgroundTransparency"].as_f64().unwrap())
        .collect();
    assert_eq!(transparency, [0.25, 0.75], "the styled values, not the own 0: {playback}");
    let corner = instance(&scene, &["PlayerGui", "Hud", "Panel", "UICorner"]);
    assert_eq!(corner.class, "UICorner");
    assert!(
        matches!(corner.properties.get(&rbx_dom_weak::ustr("CornerRadius")), Some(Variant::UDim(radius)) if radius.offset == 9),
        "{:?}",
        corner.properties
    );
    let stroke = instance(&scene, &["PlayerGui", "Hud", "Panel", "UIStroke"]);
    assert!(matches!(stroke.properties.get(&rbx_dom_weak::ustr("Thickness")), Some(Variant::Float32(thickness)) if *thickness == 3.0), "{:?}", stroke.properties);
    let thickness = find(&playback["actions"], |a| a["target"] == "PlayerGui.Hud.Panel.UIStroke" && a["set"]["Thickness"].is_number());
    assert!(thickness.iter().any(|a| a["set"]["Thickness"].as_f64() == Some(5.0)), "{playback}");
    let parents: Vec<(f64, String)> = find(&playback["actions"], |a| a["target"] == "PlayerGui.Hud.Panel.UIStroke" && a["parent"].is_string())
        .iter()
        .map(|a| (a["at"].as_f64().unwrap(), a["parent"].as_str().unwrap().to_string()))
        .collect();
    assert!(parents.last().is_some_and(|(at, parent)| parent.is_empty() && (at - 0.2).abs() < 0.04), "parented out once no rule makes it: {parents:?}");
    // (no copy of the Panel's own UICorner: it has none)
    assert_eq!(instance(&scene, &["PlayerGui", "Hud", "Panel"]).children().len(), 2);
}

/// A walk keeps the subtrees of the Workspace whose shape did not change since the last walk, and records what listing everything
/// records: a large static map, and inside and around it parts added and destroyed, a model moved to another folder and back, a
/// subtree taken out and put back, a model built while out of the world and put in, a camera with a part under it, a subtree
/// emptied, a part moved out. Every walk is held to the walk of everything as it goes (record/mod.rs check_walk).
#[test]
fn kept_subtrees_record_what_listing_everything_records() {
    let source = r#"
        local Map = Instance.new("Folder")
        Map.Name = "Map"
        for M = 1, 4 do
            local Model = Instance.new("Model")
            Model.Name = "M" .. M
            for P = 1, 40 do
                local Part = Instance.new("Part")
                Part.Name = "P" .. P
                Part.Anchored = true
                Part.CFrame = CFrame.new(M * 10, P, 0)
                Part.Parent = Model
            end
            Model.Parent = Map
        end
        Map.Parent = workspace
        local Other = Instance.new("Folder")
        Other.Name = "Other"
        Other.Parent = workspace
        local Out, Built
        local Frame = 0
        game:GetService("RunService").Heartbeat:Connect(function()
            Frame += 1
            if Frame == 3 then
                local Part = Instance.new("Part")
                Part.Name = "New"
                Part.Parent = Map.M1
            elseif Frame == 5 then
                Map.M2.P3:Destroy()
            elseif Frame == 7 then
                Map.M3.Parent = Other
            elseif Frame == 9 then
                Out = Map.M4
                Out.Parent = nil
            elseif Frame == 11 then
                Built = Instance.new("Model")
                Built.Name = "Built"
                for P = 1, 40 do
                    local Part = Instance.new("Part")
                    Part.Name = "B" .. P
                    Part.Parent = Built
                end
            elseif Frame == 13 then
                Out.Parent = Map
                Built.Parent = Map.M1
            elseif Frame == 15 then
                local Camera = Instance.new("Camera")
                Camera.Parent = Map.M2
                local Part = Instance.new("Part")
                Part.Name = "Seen"
                Part.Parent = Camera
            elseif Frame == 17 then
                Other.M3.P5.Parent = Map.M1
                Other.M3.Parent = Map
            elseif Frame == 19 then
                Map.M1.Built:ClearAllChildren()
            elseif Frame == 21 then
                Map.M2.P7.Transparency = 0.5
                Map.M2.P8.Parent = Other
            elseif Frame == 23 then
                local Part = Instance.new("Part")
                Part.Name = "Late"
                Part.Parent = Other
            end
        end)
    "#;
    let options = || Options { mode: "play".into(), ..Options::default() };
    WHOLE_WALKS.with(|whole| whole.set(true));
    let (whole_playback, _, _, _, whole_scene) = record_prepared(options(), source, 26, false, |_| {});
    assert_eq!(KEPT_WALKS.with(std::cell::Cell::get), 0);
    let (playback, _, _, _, scene) = record_prepared(options(), source, 26, false, |_| {});
    assert!(KEPT_WALKS.with(std::cell::Cell::get) >= 5, "subtrees were kept: {}", KEPT_WALKS.with(std::cell::Cell::get));
    assert_eq!(playback, whole_playback);
    assert_eq!(scene, whole_scene);
}

/// A FaceControls' values (the face a client poses a dynamic head's mesh with, E18) reach the playback: files keep none (the
/// scene file's FaceControls holds no value), so the values it has when it appears are `set` at that frame (those at 0 are
/// not: ror reads 0), a later write is a `set`, and a value written every frame is keyed as a tween.
#[test]
fn a_recording_keeps_a_faces_values() {
    let (playback, _, scene, _) = record(
        r#"
        local Head = Instance.new("MeshPart")
        Head.Name = "Head"
        Head.Anchored = true
        local Face = Instance.new("FaceControls")
        Face.JawDrop = 0.5
        Face.Parent = Head
        Head.Parent = workspace
        task.delay(0.05, function()
            Face.LeftEyeClosed = 1
        end)
        task.delay(0.1, function()
            local Late = Instance.new("FaceControls")
            Late.Name = "Late"
            Late.Pucker = 0.25
            Late.Parent = Head
        end)
        local Step = 0
        game:GetService("RunService").Heartbeat:Connect(function()
            Step += 1
            Face.MouthLeft = Step / 20
        end)
        "#,
        12,
    );
    let face = instance(&scene, &["Head", "FaceControls"]);
    assert_eq!(face.class, "FaceControls");
    assert!(!face.properties.contains_key(&rbx_dom_weak::ustr("JawDrop")), "{:?}", face.properties);
    let sets = |target: &str| -> Vec<(f64, String, f64)> {
        find(&playback["actions"], |a| a["target"] == target && a.get("set").is_some())
            .iter()
            .flat_map(|a| a["set"].as_object().unwrap().iter().map(|(k, v)| (a["at"].as_f64().unwrap(), k.clone(), v.as_f64().unwrap())))
            .collect()
    };
    let face_sets: Vec<(f64, String, f64)> = sets("Head.FaceControls").into_iter().filter(|(_, name, _)| name != "MouthLeft").collect();
    assert!(
        face_sets.len() == 2
            && face_sets[0] == (0.0, "JawDrop".to_string(), 0.5)
            && face_sets[1].1 == "LeftEyeClosed"
            && face_sets[1].2 == 1.0
            && (face_sets[1].0 - 0.05).abs() < 0.02,
        "{face_sets:?}"
    );
    let late = sets("Head.Late");
    assert!(late.len() == 1 && late[0].1 == "Pucker" && late[0].2 == 0.25 && (late[0].0 - 0.1).abs() < 0.02, "{late:?}");
    let tweens: Vec<&Json> = playback["tweens"].as_array().map(|tweens| tweens.iter().filter(|t| t["target"] == "Head.FaceControls" && t["property"] == "MouthLeft").collect()).unwrap_or_default();
    let mouth_sets = sets("Head.FaceControls").into_iter().filter(|(_, name, _)| name == "MouthLeft").count();
    assert!(!tweens.is_empty() || mouth_sets > 0, "MouthLeft is followed: {}", playback);
}
