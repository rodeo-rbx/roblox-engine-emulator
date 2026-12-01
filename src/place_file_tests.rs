//! `--place-file <file.rbxl>` (project::load_place, launch.rs, mount.rs): runs of a place file through `record::run`, as
//! `r-engine run --place-file` makes them, read from their output.

use std::path::{Path, PathBuf};

use rbx_dom_weak::{
    InstanceBuilder, WeakDom,
    types::{Ref, Variant},
};

use crate::{launch::Host, record::run};

/// A scratch folder of its own for a test
fn scratch(name: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let dir = std::env::temp_dir().join(format!("r-engine-place-file-{name}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// `r-engine run` of `words`: its summary and its output lines as `[side ]kind: message`, or the run's error
fn run_words(words: &[&str]) -> Result<(serde_json::Value, Vec<String>), String> {
    let words: Vec<String> = words.iter().map(|word| word.to_string()).collect();
    let args = run::parse(&words, false)?;
    let summary = run::run_only(&args, &Host::default())?;
    let lines = summary["output"]
        .as_array()
        .unwrap()
        .iter()
        .map(|line| {
            let side = line["side"].as_str().map(|side| format!("{side} ")).unwrap_or_default();
            format!("{side}{}: {}", line["kind"].as_str().unwrap_or("?"), line["message"].as_str().unwrap_or(""))
        })
        .collect();
    Ok((summary, lines))
}

fn script(class: &str, name: &str, source: &str) -> InstanceBuilder {
    InstanceBuilder::new(class).with_name(name).with_property("Source", source)
}

fn set(dom: &mut WeakDom, instance: Ref, name: &str, value: Variant) {
    dom.get_by_ref_mut(instance).unwrap().properties.insert(name.into(), value);
}

fn write_place(file: &Path, dom: &WeakDom) {
    let mut bytes = Vec::new();
    rbx_binary::to_writer(&mut bytes, dom, dom.root().children()).unwrap();
    std::fs::write(file, bytes).unwrap();
}

/// The place a server opens: the services' values (Players.CharacterAutoLoads, Lighting's ClockTime, the Workspace's Gravity),
/// the Workspace's own Camera and Terrain as the file's (one of each, the file's Camera its CurrentCamera), a reference across
/// services (an ObjectValue in ReplicatedStorage to a part in the Workspace), and a loopback run with no harness booting both
/// sides from the place's own scripts: the server Script in ServerScriptService, the client the LocalScript in
/// StarterPlayerScripts (copied into its PlayerScripts), each requiring the module in ReplicatedStorage
#[test]
fn a_place_file_is_the_runs_place_and_boots_its_own_scripts() {
    let root = scratch("boot");
    let mut dom = WeakDom::new(InstanceBuilder::new("DataModel"));
    let game = dom.root_ref();
    let workspace = dom.insert(game, InstanceBuilder::new("Workspace").with_name("Workspace").with_property("Gravity", 50.0f32));
    let camera = dom.insert(workspace, InstanceBuilder::new("Camera").with_name("Camera").with_property("FieldOfView", 40.0f32));
    dom.insert(workspace, InstanceBuilder::new("Terrain").with_name("Terrain"));
    let floor = dom.insert(workspace, InstanceBuilder::new("Part").with_name("Floor").with_property("Anchored", true));
    set(&mut dom, workspace, "CurrentCamera", Variant::Ref(camera));
    dom.insert(game, InstanceBuilder::new("Lighting").with_name("Lighting").with_property("ClockTime", 6.0f32));
    dom.insert(game, InstanceBuilder::new("Players").with_name("Players").with_property("CharacterAutoLoads", false));
    let storage = dom.insert(game, InstanceBuilder::new("ReplicatedStorage").with_name("ReplicatedStorage"));
    dom.insert(storage, script("ModuleScript", "Answer", "return 7"));
    let value = dom.insert(storage, InstanceBuilder::new("ObjectValue").with_name("Floor"));
    set(&mut dom, value, "Value", Variant::Ref(floor));
    let server = dom.insert(game, InstanceBuilder::new("ServerScriptService").with_name("ServerScriptService"));
    dom.insert(
        server,
        script(
            "Script",
            "Main",
            "local function count(class) local n = 0 for _, child in workspace:GetChildren() do if child.ClassName == class then n += 1 end end return n end\n\
             print('server', require(game.ReplicatedStorage.Answer), game.Players.CharacterAutoLoads, game.Lighting.ClockTime, workspace.Gravity)\n\
             print('workspace', count('Camera'), count('Terrain'), workspace.CurrentCamera == workspace.Camera, workspace.Camera.FieldOfView)\n\
             print('reference', game.ReplicatedStorage.Floor.Value == workspace.Floor)",
        ),
    );
    let starter = dom.insert(game, InstanceBuilder::new("StarterPlayer").with_name("StarterPlayer"));
    let scripts = dom.insert(starter, InstanceBuilder::new("StarterPlayerScripts").with_name("StarterPlayerScripts"));
    dom.insert(scripts, script("LocalScript", "Main", "print('client', require(game.ReplicatedStorage.Answer), script.Parent.ClassName, #game.StarterPlayer:GetChildren())"));
    let file = root.join("place.rbxl");
    write_place(&file, &dom);
    let (summary, lines) = run_words(&["--place-file", &file.to_string_lossy(), "--seconds", "0.5", "--run-context", "loopback"]).unwrap();
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(summary["status"], "ok", "{lines:?}");
    for wanted in [
        "server print: server 7 false 6 50",
        "server print: workspace 1 1 true 40",
        "server print: reference true",
        "client print: client 7 PlayerScripts 2",
    ] {
        assert_eq!(lines.iter().filter(|line| *line == wanted).count(), 1, "{wanted}: {lines:?}");
    }
}

/// A model file is no place (its top-level instances are no services): `--place-file` refuses it and names `--mount`; with
/// `--rojo` or `--roots`, or a file that isn't there, it is refused before the run
#[test]
fn a_place_file_is_a_place_alone() {
    let root = scratch("refused");
    let mut dom = WeakDom::new(InstanceBuilder::new("DataModel"));
    dom.insert(dom.root_ref(), InstanceBuilder::new("Part").with_name("X"));
    let model = root.join("model.rbxm");
    write_place(&model, &dom);
    let model = model.to_string_lossy().into_owned();
    let refused = |words: &[&str]| match run_words(words) {
        Err(error) => error,
        Ok((summary, lines)) => format!("{} {} {lines:?}", summary["status"], summary["failure"]),
    };
    let error = refused(&["--place-file", &model, "--seconds", "0.1", "--run-context", "loopback"]);
    assert!(error.contains("no service") && error.contains("--mount"), "{error}");
    let error = refused(&["--place-file", &model, "--rojo", &model, "--seconds", "0.1", "--run-context", "loopback"]);
    assert!(error.contains("without --rojo or --roots"), "{error}");
    let error = refused(&["--place-file", &root.join("none.rbxl").to_string_lossy(), "--seconds", "0.1", "--run-context", "loopback"]);
    assert!(error.contains("no such file"), "{error}");
    let _ = std::fs::remove_dir_all(&root);
}
