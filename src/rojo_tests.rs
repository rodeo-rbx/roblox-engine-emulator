//! `--rojo <file.project.json>` (src/rojo.rs, launch.rs, mount.rs): runs of a Rojo project file's tree through
//! `record::run`, as `r-engine run --rojo` makes them, read from their output.

use std::path::{Path, PathBuf};

use crate::{launch::Host, record::run};

/// A scratch folder of its own for a test
fn scratch(name: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let dir = std::env::temp_dir().join(format!("r-engine-rojo-run-{name}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write(root: &Path, files: &[(&str, &str)]) {
    for (path, text) in files {
        let file = root.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }
}

/// `r-engine run` of `words`: its summary and its output lines as `[side ]kind: message`
fn run_words(words: &[&str]) -> (serde_json::Value, Vec<String>) {
    let words: Vec<String> = words.iter().map(|word| word.to_string()).collect();
    let args = run::parse(&words, false).unwrap();
    let summary = run::run_only(&args, &Host::default()).unwrap();
    let lines = summary["output"]
        .as_array()
        .unwrap()
        .iter()
        .map(|line| {
            let side = line["side"].as_str().map(|side| format!("{side} ")).unwrap_or_default();
            format!("{side}{}: {}", line["kind"].as_str().unwrap_or("?"), line["message"].as_str().unwrap_or(""))
        })
        .collect();
    (summary, lines)
}

/// A game's place described by one project file whose tree is the DataModel (the shape roblox-ts and Rojo games use): its
/// `$path`s mount where Rojo puts them, as the files would below a `--roots` folder (a folder's init script makes it a
/// ModuleScript, `.server` / `.client` files make Scripts and LocalScripts, a `.model.json` one instance named by its node, a
/// folder under a node with no `$path` of its own, StarterPlayerScripts its class); `$className` nodes become instances, a
/// nested project file's tree mounts at its node; a require crosses the mapped tree; an optional `$path` that is missing is
/// left out quietly and a required one is reported; a service's `$properties` are its own (rojo_properties_tests.rs has the rest)
#[test]
fn a_rojo_project_mounts_its_tree_where_rojo_puts_it() {
    let root = scratch("tree");
    let game = root.join("game");
    write(
        &game,
        &[
            (
                "default.project.json",
                r#"{
	"name": "Sample",
	"tree": {
		"$className": "DataModel",
		"ReplicatedStorage": {
			"$className": "ReplicatedStorage",
			"Shared": { "$path": "src/shared" },
			"Lib": { "Deep": { "$path": "lib/deep" } },
			"Inner": { "$path": "inner/inner.project.json" },
			"Remotes": { "$className": "Folder", "Ping": { "$className": "RemoteEvent" } },
			"Maybe": { "$path": { "optional": "not-there" } },
			"Prop": { "$path": "models/Prop.model.json" }
		},
		"ServerScriptService": { "$className": "ServerScriptService", "Server": { "$path": "src/server" } },
		"ServerStorage": { "Gone": { "$path": "gone" } },
		"StarterPlayer": {
			"$className": "StarterPlayer",
			"StarterPlayerScripts": { "$className": "StarterPlayerScripts", "Client": { "$path": "src/client" } }
		},
		"Workspace": { "$className": "Workspace", "$properties": { "Gravity": 100 } }
	}
}"#,
            ),
            ("src/shared/init.luau", "return { Greeting = require(script.Parent.Lib.Deep.Words).Hello .. ' from shared' }"),
            ("lib/deep/Words.luau", "return { Hello = 'hello' }"),
            ("inner/inner.project.json", r#"{ "name": "Inner", "tree": { "$path": "src" } }"#),
            ("inner/src/Value.luau", "return 42"),
            ("models/Prop.model.json", r#"{ "className": "Part", "properties": { "Anchored": true }, "children": [{ "name": "Tag", "className": "StringValue" }] }"#),
            ("src/server/Main.server.luau", "print('server main')"),
            ("src/client/Main.client.luau", "print('client main')"),
        ],
    );
    write(
        &root,
        &[(
            "Harness.luau",
            "return function(Context)\n\
             local Storage = game:GetService('ReplicatedStorage')\n\
             print('shared', Storage.Shared.ClassName, require(Storage.Shared).Greeting)\n\
             print('inner', Storage.Inner.ClassName, require(Storage.Inner.Value))\n\
             print('remotes', Storage.Remotes.ClassName, Storage.Remotes.Ping.ClassName)\n\
             print('prop', Storage.Prop.ClassName, Storage.Prop.Anchored, Storage.Prop.Tag.ClassName)\n\
             print('maybe', Storage:FindFirstChild('Maybe'), game:GetService('ServerStorage'):FindFirstChild('Gone'))\n\
             local Server = game:GetService('ServerScriptService').Server\n\
             print('server', Server.ClassName, Server.Main.ClassName)\n\
             local Scripts = game:GetService('StarterPlayer').StarterPlayerScripts\n\
             print('client', Scripts.ClassName, Scripts.Client.ClassName, Scripts.Client.Main.ClassName)\n\
             print('gravity', workspace.Gravity)\n\
             local Names = {}\n\
             for _, Child in Storage:GetChildren() do table.insert(Names, Child.Name) end\n\
             print('order', table.concat(Names, ','))\n\
             end",
        )],
    );
    let harness = root.join("Harness.luau").to_string_lossy().into_owned();
    let project = game.join("default.project.json").to_string_lossy().into_owned();
    let (summary, lines) = run_words(&["--harness", &harness, "--rojo", &project, "--seconds", "0.1"]);
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(summary["status"], "ok", "{lines:?}");
    for wanted in [
        "print: shared ModuleScript hello from shared",
        "print: inner Folder 42",
        "print: remotes Folder RemoteEvent",
        "print: prop Part true StringValue",
        "print: maybe nil nil",
        "print: server Folder Script",
        "print: client StarterPlayerScripts Folder LocalScript",
        // (by name, as Rojo orders a project node's children; the harness's own folder after them)
        "print: order Inner,Lib,Prop,Remotes,Shared,RInterfaceFixtures",
    ] {
        assert!(lines.iter().any(|line| line == wanted), "{wanted}: {lines:?}");
    }
    assert!(lines.iter().any(|line| line == "print: gravity 100"), "{lines:?}");
    let warnings: Vec<&String> = lines.iter().filter(|line| line.starts_with("warn:")).collect();
    assert_eq!(warnings, ["warn: default.project.json maps ServerStorage.Gone to gone, which doesn't exist; not mounted"], "{lines:?}");
}

/// StarterPlayer's script folders a project mounts are locked by class, as a place's are (measured in a 0.747 client and
/// server on a place holding both): every Parent write refuses ("Cannot change Parent of type StarterPlayerScripts", the
/// parent they have too) and Destroy refuses naming the full name; what they hold moves freely
#[test]
fn a_projects_starter_player_scripts_are_locked_by_class() {
    let root = scratch("starter-locks");
    let game = root.join("game");
    write(
        &game,
        &[
            (
                "default.project.json",
                r#"{
	"name": "Sample",
	"tree": {
		"$className": "DataModel",
		"StarterPlayer": {
			"$className": "StarterPlayer",
			"StarterPlayerScripts": { "$className": "StarterPlayerScripts", "Client": { "$path": "src/client" } },
			"StarterCharacterScripts": { "$className": "StarterCharacterScripts" }
		}
	}
}"#,
            ),
            ("src/client/Main.client.luau", "print('client main')"),
        ],
    );
    write(
        &root,
        &[(
            "Harness.luau",
            "return function(Context)\n\
             local function Try(F) local Ok, Err = pcall(F) return if Ok then 'ok' else (string.gsub(tostring(Err), '^[^:]*:%d+: ', '')) end\n\
             local Starter = game:GetService('StarterPlayer')\n\
             for _, Class in { 'StarterPlayerScripts', 'StarterCharacterScripts' } do\n\
             local Folder = Starter:FindFirstChildOfClass(Class)\n\
             print(Class, Try(function() Folder.Parent = Starter end), '|', Try(function() Folder.Parent = nil end), '|', Try(function() Folder:Destroy() end), '|', Folder.Parent == Starter)\n\
             end\n\
             local Client = Starter.StarterPlayerScripts.Client\n\
             print('child', Try(function() Client.Parent = workspace end), Client.Parent == workspace)\n\
             end",
        )],
    );
    let harness = root.join("Harness.luau").to_string_lossy().into_owned();
    let project = game.join("default.project.json").to_string_lossy().into_owned();
    let (summary, lines) = run_words(&["--harness", &harness, "--rojo", &project, "--seconds", "0.1"]);
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(summary["status"], "ok", "{lines:?}");
    for wanted in [
        "print: StarterPlayerScripts Cannot change Parent of type StarterPlayerScripts | Cannot change Parent of type StarterPlayerScripts | The Parent property of StarterPlayer.StarterPlayerScripts is locked | true",
        "print: StarterCharacterScripts Cannot change Parent of type StarterCharacterScripts | Cannot change Parent of type StarterCharacterScripts | The Parent property of StarterPlayer.StarterCharacterScripts is locked | true",
        "print: child ok true",
    ] {
        assert!(lines.iter().any(|line| line == wanted), "{wanted}: {lines:?}");
    }
}

/// A root project whose tree is a `$path` to the code's DataModel project with the world's project beside it (a code project
/// and a world synced on its own) mounts both, as `rojo build` of it does: the code project's services from its own folder,
/// the world's Workspace from its folder
#[test]
fn a_root_project_combines_a_datamodel_project_and_a_workspace_project() {
    let root = scratch("root-path");
    write(
        &root,
        &[
            ("game.project.json", r#"{"name": "Game", "tree": {"$path": "default.project.json", "Workspace": {"$path": "world/workspace.project.json"}}}"#),
            (
                "default.project.json",
                r#"{"name": "Code", "tree": {"$className": "DataModel",
                    "ReplicatedStorage": {"Shared": {"$path": "src/shared"}},
                    "ServerScriptService": {"Server": {"$path": "src/server"}}}}"#,
            ),
            ("src/shared/Answer.luau", "return 7"),
            ("src/server/Main.server.luau", "print('server main')"),
            ("world/workspace.project.json", r#"{"name": "World", "tree": {"$className": "Workspace", "Map": {"$path": "map"}}}"#),
            ("world/map/Floor.model.json", r#"{"className": "Part", "properties": {"Anchored": true}}"#),
            (
                "Harness.luau",
                "return function(Context)\n\
                 print('shared', require(game:GetService('ReplicatedStorage').Shared.Answer))\n\
                 print('server', game:GetService('ServerScriptService').Server.Main.ClassName)\n\
                 print('map', workspace.Map.ClassName, workspace.Map.Floor.ClassName, workspace.Map.Floor.Anchored)\n\
                 end",
            ),
        ],
    );
    let harness = root.join("Harness.luau").to_string_lossy().into_owned();
    let project = root.join("game.project.json").to_string_lossy().into_owned();
    let (summary, lines) = run_words(&["--harness", &harness, "--rojo", &project, "--seconds", "0.05"]);
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(summary["status"], "ok", "{lines:?}");
    for wanted in ["print: shared 7", "print: server Script", "print: map Folder Part true"] {
        assert!(lines.iter().any(|line| line == wanted), "{wanted}: {lines:?}");
    }
    assert!(!lines.iter().any(|line| line.starts_with("warn:") || line.starts_with("error:")), "{lines:?}");
}

/// A tree's StarterPlayerScripts, StarterCharacterScripts and Terrain that name no class take their own, as Rojo builds them (`rojo build`
/// 7.6.1 of this tree, the nodes with a `$path` and those without), and stand for those a session starts with
#[test]
fn a_rojo_tree_names_the_places_own_instances_without_a_class() {
    let root = scratch("own");
    write(
        &root,
        &[
            (
                "place.project.json",
                r#"{"name": "Own", "tree": {"$className": "DataModel",
                    "StarterPlayer": {"StarterPlayerScripts": {"Client": {"$path": "src"}}, "StarterCharacterScripts": {"$path": "src"}},
                    "Workspace": {"Terrain": {"Marker": {"$path": "src"}}}}}"#,
            ),
            ("src/Value.luau", "return 7"),
            (
                "harness.luau",
                "return function()
                 for _, Parent in { game.StarterPlayer, workspace } do
                     for _, Child in Parent:GetChildren() do
                         print(Parent, Child.ClassName, Child.Name, #Child:GetChildren())
                     end
                 end
                 print(workspace.Terrain:FindFirstChild('Marker') ~= nil)
                 end",
            ),
        ],
    );
    let (project, harness) = (root.join("place.project.json").to_string_lossy().into_owned(), root.join("harness.luau").to_string_lossy().into_owned());
    let (_, lines) = run_words(&["--rojo", &project, "--harness", &harness, "--seconds", "0.2", "--mode", "play"]);
    let _ = std::fs::remove_dir_all(&root);
    for wanted in [
        "print: StarterPlayer StarterPlayerScripts StarterPlayerScripts 1",
        "print: StarterPlayer StarterCharacterScripts StarterCharacterScripts 1",
        "print: Workspace Terrain Terrain 1",
        "print: true",
    ] {
        assert_eq!(lines.iter().filter(|line| line.ends_with(wanted)).count(), 1, "{wanted}: {lines:?}");
    }
    assert_eq!(lines.iter().filter(|line| line.contains("print: StarterPlayer ")).count(), 2, "{lines:?}");
    assert_eq!(lines.iter().filter(|line| line.contains("Terrain")).count(), 1, "{lines:?}");
}

/// A loopback run with no harness boots the place a Rojo project describes as a play session does: the server runs the
/// Script mapped into ServerScriptService, the client the LocalScript mapped into StarterPlayerScripts (copied into its
/// PlayerScripts), each requiring a module mapped into ReplicatedStorage
#[test]
fn a_rojo_place_boots_its_server_and_client_scripts() {
    let root = scratch("boot");
    write(
        &root,
        &[
            (
                "place.project.json",
                r#"{"name": "Boot", "tree": {"$className": "DataModel",
                    "ReplicatedStorage": {"Common": {"$path": "src/common"}},
                    "ServerScriptService": {"Server": {"$path": "src/server"}},
                    "StarterPlayer": {"StarterPlayerScripts": {"Client": {"$path": "src/client"}}}}}"#,
            ),
            ("src/common/Answer.luau", "return 7"),
            ("src/server/Main.server.luau", "print('server main', game:GetService('RunService'):IsServer(), require(game:GetService('ReplicatedStorage').Common.Answer))"),
            ("src/client/Main.client.luau", "print('client main', game:GetService('RunService'):IsClient(), require(game:GetService('ReplicatedStorage').Common.Answer), script.Parent.Parent.ClassName)"),
        ],
    );
    let project = root.join("place.project.json").to_string_lossy().into_owned();
    let (summary, lines) = run_words(&["--rojo", &project, "--seconds", "0.5", "--run-context", "loopback"]);
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(summary["status"], "ok", "{lines:?}");
    for wanted in ["server print: server main true 7", "client print: client main true 7 PlayerScripts"] {
        assert_eq!(lines.iter().filter(|line| *line == wanted).count(), 1, "{wanted}: {lines:?}");
    }
}

/// A Rojo project file's folder stands for the place's root, as a `--roots` folder holding the place's project file
/// does: a server run gives the mounted scripts the Studio names of the project's name map
/// ([`crate::project::STUDIO_NAME_MAP`]), a client run keeps the file names
#[test]
fn a_rojo_project_folder_is_the_place_root_for_studio_names() {
    let root = scratch("names");
    write(
        &root,
        &[
            ("place/default.project.json", r#"{"name": "Place", "tree": {"$className": "DataModel", "ServerScriptService": {"$path": "ServerScriptService"}}}"#),
            ("place/ServerScriptService/Handlers/Gaze Stone.luau", "return 'gaze'"),
            (
                crate::project::STUDIO_NAME_MAP,
                r#"{ "version": 1, "files": { "place/ServerScriptService/Handlers/Gaze Stone.luau": { "studioPathParts": ["place", "ServerScriptService", "Handlers", "Gaze: Stone.luau"] } } }"#,
            ),
            (
                "Harness.luau",
                "return function(Context)\n\
                 local Names = {}\n\
                 for _, Child in game:GetService('ServerScriptService').Handlers:GetChildren() do table.insert(Names, Child.Name) end\n\
                 print('names', table.concat(Names, ','))\n\
                 end",
            ),
        ],
    );
    let harness = root.join("Harness.luau").to_string_lossy().into_owned();
    let project = root.join("place/default.project.json").to_string_lossy().into_owned();
    let mut printed = Vec::new();
    for run_context in ["server", "client"] {
        let (_, lines) = run_words(&["--harness", &harness, "--rojo", &project, "--seconds", "0.05", "--run-context", run_context]);
        printed.extend(lines.into_iter().map(|line| format!("{run_context} {line}")));
    }
    let _ = std::fs::remove_dir_all(&root);
    for wanted in ["server print: names Gaze: Stone", "client print: names Gaze Stone"] {
        assert!(printed.iter().any(|line| line == wanted), "{wanted}: {printed:?}");
    }
}

/// tests/data/rojo-properties: Rojo projects whose nodes give `$properties` and `$attributes` (every value form, services,
/// `$className` and `$path` nodes, meta files, model files, nested projects, emitLegacyScripts), each with the values of the place
/// `rojo build` 7.6.1 made of it (expected.txt: the fixture's dump.luau run on that place in Lune 0.10.5, as spec.json says,
/// but for TagsI's tag held twice, which a client reads once, and RayE's direction (0, 0, 1): Rojo 7.6.1's rbx_binary 2.0.0 wrote
/// a Ray's direction.x where its z goes, so its place held (0, 0, 0); rbx_binary 3 and Rojo 7.7 write the value the project
/// gives, and the game's places never go through `rojo build` (they are published from Studio), so the value Roblox holds is
/// the project's)
fn properties_data() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/rojo-properties")
}

fn copy_tree(from: &Path, to: &Path) {
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            std::fs::create_dir_all(&target).unwrap();
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

/// The model file `x.rbxm` the paths fixtures `$path` to, as Rojo built it for the probe (a Part, Anchored, Transparency 0.75,
/// attribute m = 1): fixtures keep no built files
fn write_part_model(file: &Path) {
    use rbx_dom_weak::{
        InstanceBuilder, WeakDom,
        types::{Attributes, Variant},
    };
    let mut attributes = Attributes::new();
    attributes.insert("m".into(), Variant::Float64(1.0));
    let part = InstanceBuilder::new("Part").with_name("X").with_property("Anchored", true).with_property("Transparency", 0.75f32).with_property("Attributes", attributes);
    let mut dom = WeakDom::new(InstanceBuilder::new("DataModel"));
    let top = dom.insert(dom.root_ref(), part);
    let mut bytes = Vec::new();
    rbx_binary::to_writer(&mut bytes, &dom, &[top]).unwrap();
    std::fs::write(file, bytes).unwrap();
}

/// The model file `r.rbxm` the refs fixture `$path`s to, as Rojo built it for the probe: a Folder holding a Part whose `Rojo_Id`
/// is rbxm1 and an ObjectValue whose `Rojo_Target_Value` is node1
fn write_ref_model(file: &Path) {
    use rbx_dom_weak::{
        InstanceBuilder, WeakDom,
        types::{Attributes, Variant},
    };
    let attributes = |name: &str, value: &str| {
        let mut list = Attributes::new();
        list.insert(name.into(), Variant::String(value.into()));
        list
    };
    let folder = InstanceBuilder::new("Folder")
        .with_name("M")
        .with_child(InstanceBuilder::new("Part").with_name("P").with_property("Attributes", attributes("Rojo_Id", "rbxm1")))
        .with_child(InstanceBuilder::new("ObjectValue").with_name("V").with_property("Attributes", attributes("Rojo_Target_Value", "node1")));
    let mut dom = WeakDom::new(InstanceBuilder::new("DataModel"));
    let top = dom.insert(dom.root_ref(), folder);
    let mut bytes = Vec::new();
    rbx_binary::to_writer(&mut bytes, &dom, &[top]).unwrap();
    std::fs::write(file, bytes).unwrap();
}

/// A fixture case copied to a scratch folder, with the model file it names
fn properties_case(case: &str) -> PathBuf {
    let root = scratch(&format!("properties-{case}"));
    copy_tree(&properties_data().join(case), &root);
    match case {
        "paths" => write_part_model(&root.join("x.rbxm")),
        "nested" => write_part_model(&root.join("nest/x.rbxm")),
        "refs" => write_ref_model(&root.join("r.rbxm")),
        _ => {}
    }
    root
}

/// Each fixture's project mounted by `r-engine run --rojo` has the values `rojo build` 7.6.1 wrote into its place, property by
/// property (the --rojo mounts, and a folder's own default.project.json that a `$path` names: "nested"), and says what Rojo warns
/// of (a `Name` given); an empty Tags or Attributes given over a meta or model file's empties them ("emptyValues"); a node
/// whose optional `$path` is missing is its `$className`'s instance, or a service's, with its values and children ("optional");
/// a node named as something its parent's `$path` made is another instance, after it ("sameName", "paths" F15, "nested");
/// `Rojo_Target_<Property>` attributes set Ref properties to the instances whose `$id`, meta or model `id` or `Rojo_Id` they
/// name ("refs")
#[test]
fn a_rojo_projects_properties_and_attributes_are_what_rojo_build_writes() {
    let data = properties_data();
    let dump = std::fs::read_to_string(data.join("dump.luau")).unwrap().replace("\r\n", "\n");
    let dump = dump.trim_end().strip_suffix("return dump").expect("dump.luau returns dump");
    let cases: [(&str, &[&str]); 14] = [
        ("implicit", &[]),
        ("explicit", &[]),
        ("attributes", &[]),
        ("errors", &["NameExplicit", "NameProp"]),
        ("paths", &["F14"]),
        ("nested", &["F14"]),
        ("emitFalse", &[]),
        ("emitTrue", &[]),
        ("modelRoot", &[]),
        ("modelClass", &[]),
        ("emptyValues", &[]),
        ("optional", &[]),
        ("sameName", &[]),
        ("refs", &["Attribute Rojo_Target_Value is of type Float64 when it was expected to be a String"]),
    ];
    for (case, named) in cases {
        let root = properties_case(case);
        let spec = std::fs::read_to_string(root.join("spec.json")).unwrap();
        let harness = format!(
            "{dump}\nreturn function(Context)\n\tlocal spec = game:GetService(\"HttpService\"):JSONDecode([==[{spec}]==])\n\tlocal root = if spec.root then game:GetService(spec.root) else game\n\tfor _, line in dump(root, spec) do\n\t\tprint(\"@@\" .. line)\n\tend\nend\n"
        );
        std::fs::write(root.join("Dump.luau"), harness).unwrap();
        let harness = root.join("Dump.luau").to_string_lossy().into_owned();
        let project = root.join("default.project.json").to_string_lossy().into_owned();
        let (summary, lines) = run_words(&["--harness", &harness, "--rojo", &project, "--mode", "edit", "--seconds", "0.05"]);
        let expected = std::fs::read_to_string(root.join("expected.txt")).unwrap().replace("\r\n", "\n");
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(summary["status"], "ok", "{case}: {lines:?}");
        // (compared where Rojo's place says something: r-engine's own instances (a Camera, the run's player) and the properties Lune
        // reads none of (a part's Position, which its CFrame holds; ContentId properties) are left out)
        let key = |line: &str| -> String { if line.contains(" = ") { line.split(" = ").next().unwrap_or(line).to_string() } else { line.split(' ').next().unwrap_or(line).to_string() } };
        let expected: Vec<&str> = expected.lines().collect();
        let keys: std::collections::HashSet<String> = expected.iter().map(|line| key(line)).collect();
        let dumped: Vec<&str> = lines.iter().filter_map(|line| line.strip_prefix("print: @@")).filter(|line| keys.contains(&key(line))).collect();
        assert_eq!(dumped, expected, "{case}");
        // (Rojo warns of a Name it ignores and of a Ref attribute that is no string, and of nothing else these projects give)
        let warnings: Vec<&String> = lines.iter().filter(|line| line.starts_with("warn:")).collect();
        assert_eq!(warnings.len(), named.len(), "{case}: {warnings:?}");
        for (warning, name) in warnings.iter().zip(named) {
            let wanted = if name.contains(' ') { format!("warn: {name}") } else { format!("warn: Property 'Name' cannot be set manually, ignoring. Attempted to set in '{name}' at ") };
            assert!(warning.starts_with(&wanted), "{case}: {warning}");
        }
    }
}

/// What a script can't read (a client refuses it too) is on the instances as Rojo wrote it: services' values and a Model's,
/// those the engine models as properties and the one it keeps for the recorder (Lighting's Technology)
#[test]
fn a_rojo_projects_values_no_script_reads_are_on_the_instances() {
    let root = properties_case("implicit");
    let tree = crate::rojo::Tree::read(&root.join("default.project.json"), None).unwrap();
    let engine = crate::Engine::new(crate::Options::default()).unwrap();
    let lua = mlua::Lua::new();
    crate::lua::start(&lua, &engine).unwrap();
    for mount in &tree.mounts {
        crate::project::mount_at(&engine, mount).unwrap();
    }
    let _ = std::fs::remove_dir_all(&root);
    let game = engine.world().game;
    let state = engine.state.borrow();
    let reflection = &engine.reflection;
    let value = |path: &[&str], property: &str| -> String {
        let id = path.iter().fold(game, |parent, name| state.dom.find_child(parent, name.as_bytes()).unwrap_or_else(|| panic!("{path:?}")));
        let kept = state.dom.at(id).cold().unmodeled.as_ref().and_then(|unmodeled| unmodeled.iter().find(|(name, _)| *name == property).map(|(_, value)| value));
        if let Some(kept) = kept {
            return match kept {
                rbx_dom_weak::types::Variant::Enum(item) => format!("enum {}", item.to_u32()),
                other => format!("{other:?}"),
            };
        }
        match reflection.name_id(property).and_then(|name| state.dom.raw_get(id, name)) {
            Some(crate::value::Value::EnumItem(item)) => reflection.enum_item_info(*item).name.to_string(),
            Some(crate::value::Value::Bool(value)) => value.to_string(),
            other => format!("{other:?}"),
        }
    };
    // (Enum.Technology.Future is 4)
    assert_eq!(value(&["Lighting"], "Technology"), "enum 4");
    assert_eq!(value(&["Workspace"], "SignalBehavior"), "Deferred");
    assert_eq!(value(&["ServerScriptService"], "LoadStringEnabled"), "true");
    assert_eq!(value(&["ReplicatedStorage", "ModelI"], "LevelOfDetail"), "Disabled");
    assert_eq!(value(&["Players"], "CharacterAutoLoads"), "false");
}

/// The values Rojo refuses (tests/data/rojo-properties/refused.json, each refused alone by `rojo build` 7.6.1) are reported in
/// Rojo's words: one it resolves as it builds (an unknown property, a wrong type, an attribute it can't tell the type of, one
/// rbx_binary won't write) names the project file and Rojo's reason, and the node's other values are not applied; one no value
/// form reads ("Failed to deserialize JSON") refuses the project: a `--rojo` file, and a folder's own default.project.json, whose
/// folder then mounts as it is
#[test]
fn a_rojo_projects_values_rojo_refuses_are_reported_in_its_words() {
    let data = properties_data();
    let refused: Vec<serde_json::Value> = serde_json::from_str(&std::fs::read_to_string(data.join("refused.json")).unwrap()).unwrap();
    let root = scratch("properties-refused");
    // (the files a $path names: emitFalse's)
    copy_tree(&data.join("emitFalse"), &root);
    let place = |entries: &[&serde_json::Value]| -> serde_json::Value {
        let mut tree = serde_json::json!({ "$className": "DataModel" });
        for entry in entries {
            let name = entry["name"].as_str().unwrap();
            match entry["at"].as_str() {
                None => tree[name] = entry["node"].clone(),
                Some(at) => {
                    if tree.get(at).is_none() {
                        tree[at] = serde_json::json!({});
                    }
                    tree[at][name] = entry["node"].clone();
                }
            }
        }
        serde_json::json!({ "name": "Probe", "tree": tree })
    };
    let (resolved, read): (Vec<&serde_json::Value>, Vec<&serde_json::Value>) = refused.iter().partition(|entry| entry["kind"] != "project");
    let project = root.join("default.project.json");
    std::fs::write(&project, place(&resolved).to_string()).unwrap();
    std::fs::write(root.join("Harness.luau"), "return function() end").unwrap();
    let harness = root.join("Harness.luau").to_string_lossy().into_owned();
    let (summary, lines) = run_words(&["--harness", &harness, "--rojo", &project.to_string_lossy(), "--mode", "edit", "--seconds", "0.05"]);
    assert_eq!(summary["status"], "ok", "{lines:?}");
    let file = crate::rojo::resolve(Path::new(""), &project.to_string_lossy()).display().to_string();
    for entry in &resolved {
        let name = entry["name"].as_str().unwrap();
        let reason = entry["reason"].as_str().unwrap();
        let wanted = match entry["kind"].as_str().unwrap() {
            "property" => format!("warn: Unresolvable property in project at path {file} ({reason}; Rojo refuses the build); the $properties and $attributes of {name} not applied"),
            "attribute" => format!("warn: Unresolvable attribute in project at path {file} ({reason}; Rojo refuses the build); the $properties and $attributes of {name} not applied"),
            _ => format!("warn: {file}: {reason} (Rojo refuses the build); the $properties and $attributes of {name} not applied"),
        };
        assert!(lines.contains(&wanted), "{wanted}\n{lines:#?}");
    }
    assert_eq!(lines.iter().filter(|line| line.starts_with("warn:")).count(), resolved.len(), "{lines:#?}");
    for entry in read {
        std::fs::write(&project, place(&[entry]).to_string()).unwrap();
        let refused = crate::rojo::Tree::read(&project, None).unwrap_err();
        assert!(refused.contains("default.project.json: not a valid Rojo project (Failed to deserialize JSON: "), "{refused}");
    }
    std::fs::create_dir_all(root.join("pkg/src")).unwrap();
    std::fs::write(root.join("pkg/default.project.json"), r#"{"name": "Pkg", "tree": {"$path": "src", "$properties": 5}}"#).unwrap();
    std::fs::write(root.join("pkg/src/m.luau"), "return 1").unwrap();
    std::fs::write(&project, r#"{"name": "Probe", "tree": {"$className": "DataModel", "ReplicatedStorage": {"Pkg": {"$path": "pkg"}}}}"#).unwrap();
    std::fs::write(root.join("Harness.luau"), "return function() print('pkg', game:GetService('ReplicatedStorage').Pkg.src.m.ClassName) end").unwrap();
    let (_, lines) = run_words(&["--harness", &harness, "--rojo", &project.to_string_lossy(), "--mode", "edit", "--seconds", "0.05"]);
    let _ = std::fs::remove_dir_all(&root);
    assert!(lines.iter().any(|line| line == "print: pkg ModuleScript"), "{lines:?}");
    let refusal = "default.project.json: not a valid Rojo project (Failed to deserialize JSON: tree's $properties is not an object; Rojo refuses the build); the directory mounts as it is";
    assert!(lines.iter().any(|line| line.starts_with("warn: ") && line.ends_with(refusal)), "{lines:?}");
}

/// A folder's own default.project.json (project.rs mount_project_node, the nested mount) takes a node whose optional `$path` is
/// missing as `rojo build` 7.6.1 does: one with a `$className` is that instance with its values and children, one without is left
/// out with its children
#[test]
fn a_folders_own_project_keeps_a_node_whose_optional_path_is_missing() {
    let root = scratch("optional-nested");
    write(
        &root,
        &[
            ("place/default.project.json", r#"{"name": "Place", "tree": {"$className": "DataModel", "ReplicatedStorage": {"Kit": {"$path": "kit"}}}}"#),
            (
                "place/kit/default.project.json",
                r#"{"name": "Kit", "tree": {"$className": "Folder",
                    "Config": {"$className": "Configuration", "$path": {"optional": "missing"}, "$attributes": {"o": 1}, "Kid": {"$className": "BoolValue"}},
                    "Gone": {"$path": {"optional": "missing"}, "Kid": {"$className": "BoolValue"}}}}"#,
            ),
            (
                "Harness.luau",
                "return function(Context)\n\
                 local Kit = game:GetService('ReplicatedStorage').Kit\n\
                 print('config', Kit.Config.ClassName, Kit.Config:GetAttribute('o'), Kit.Config.Kid.ClassName, Kit:FindFirstChild('Gone'))\n\
                 end",
            ),
        ],
    );
    let harness = root.join("Harness.luau").to_string_lossy().into_owned();
    let project = root.join("place/default.project.json").to_string_lossy().into_owned();
    let (_, lines) = run_words(&["--harness", &harness, "--rojo", &project, "--mode", "edit", "--seconds", "0.05"]);
    let _ = std::fs::remove_dir_all(&root);
    assert!(lines.iter().any(|line| line == "print: config Configuration 1 BoolValue nil"), "{lines:?}");
    assert!(!lines.iter().any(|line| line.starts_with("warn:")), "{lines:?}");
}

/// A `Rojo_Target_<Property>` attribute naming a property that is no Ref is reported in rbx_binary's words, as `rojo build` 7.6.1
/// refuses the build ("Property type mismatch: ... but it was of type Ref on instance ..."), and sets nothing; a harness's
/// Context.Mount of a project folder resolves the Ref attributes of what it mounted too
#[test]
fn a_rojo_target_on_a_property_that_is_no_ref_is_reported_in_rojos_words() {
    let root = scratch("ref-refused");
    write(
        &root,
        &[
            (
                "place/default.project.json",
                r#"{"name": "M", "tree": {"$className": "DataModel", "ReplicatedStorage": {"T": {"$className": "Part", "$id": "t"}, "S": {"$className": "StringValue", "$attributes": {"Rojo_Target_Value": "t"}}}}}"#,
            ),
            ("kit/default.project.json", r#"{"name": "Kit", "tree": {"$className": "Folder", "P": {"$className": "Part", "$id": "p"}, "V": {"$className": "ObjectValue", "$attributes": {"Rojo_Target_Value": "p"}}}}"#),
            ("Harness.luau", "return function(Context)\n local Kit = Context.Mount('ReplicatedStorage/Kit', Context.KitPath)\n print('kit', Kit.V.Value == Kit.P, game:GetService('ReplicatedStorage').S.Value)\n end"),
        ],
    );
    let harness = root.join("Harness.luau").to_string_lossy().into_owned();
    let project = root.join("place/default.project.json").to_string_lossy().into_owned();
    let context = serde_json::json!({ "KitPath": root.join("kit").to_string_lossy() }).to_string();
    let (_, lines) = run_words(&["--harness", &harness, "--rojo", &project, "--mode", "edit", "--seconds", "0.05", "--context", &context]);
    let _ = std::fs::remove_dir_all(&root);
    let warnings: Vec<&String> = lines.iter().filter(|line| line.starts_with("warn:")).collect();
    assert_eq!(
        warnings,
        ["warn: Property type mismatch: Expected StringValue.Value to be of type String, ContentId, Tags, Attributes, MaterialColors, or BinaryString, but it was of type Ref on instance ReplicatedStorage.S (Rojo refuses the build); Rojo_Target_Value not applied"],
        "{lines:?}"
    );
    assert!(lines.iter().any(|line| line == "print: kit true "), "{lines:?}");
}

/// A property rbx-dom's database migrates to one it never writes (Decal.ColorMap, to ColorMapContent) is left out of the place,
/// as `rojo build` 7.6.1's rbx_binary 2.0.0 leaves it out (rbx_binary 3 panics writing it): a project node's and a
/// `.model.json`'s instance is made with its other values and no warning, as before the move to rbx_binary 3.
#[test]
fn a_rojo_property_rbx_binary_cannot_write_is_left_out() {
    let root = scratch("unwritable");
    write(
        &root,
        &[
            (
                "place/default.project.json",
                r#"{"name": "M", "tree": {"$className": "DataModel", "ReplicatedStorage": {
                    "Node": {"$className": "Decal", "$properties": {"ColorMap": "rbxassetid://1", "Transparency": 0.5}},
                    "Kept": {"$className": "Decal", "$properties": {"Transparency": 0.25}},
                    "Model": {"$path": "Model.model.json"}}}}"#,
            ),
            ("place/Model.model.json", r#"{"className": "Decal", "properties": {"ColorMap": "rbxassetid://2"}}"#),
            ("Harness.luau", "return function(Context)\n local R = game:GetService('ReplicatedStorage')\n print('decals', R.Node.Transparency, R.Kept.Transparency, R:FindFirstChild('Model'))\n end"),
        ],
    );
    let harness = root.join("Harness.luau").to_string_lossy().into_owned();
    let project = root.join("place/default.project.json").to_string_lossy().into_owned();
    let (_, lines) = run_words(&["--harness", &harness, "--rojo", &project, "--mode", "edit", "--seconds", "0.05"]);
    let _ = std::fs::remove_dir_all(&root);
    let lines: Vec<String> = lines.iter().map(|line| line.replace(&*root.to_string_lossy(), "<root>")).collect();
    assert_eq!(lines, ["print: decals 0.5 0.25 Model"], "{lines:#?}");
}

/// A place that listens through the camera (`SoundService.DefaultListenerLocation` Camera) gives a playing client an
/// AudioListener under its camera, wired to SoundService's AudioDeviceOutput, as Studio 0.748's client makes them
/// (services/listener.rs); a place left at Default gives it none. A game script may not read the property.
#[test]
fn a_place_listening_through_the_camera_gives_its_client_a_listener() {
    for (location, wanted) in [("Camera", "client print: listener Wire SoundService.AudioDeviceOutput"), ("Default", "client print: no listener")] {
        let root = scratch("listener");
        let project = format!(
            r#"{{"name": "Listen", "tree": {{"$className": "DataModel",
                "SoundService": {{"$properties": {{"DefaultListenerLocation": "{location}"}}}},
                "StarterPlayer": {{"StarterPlayerScripts": {{"Client": {{"$path": "src/client"}}}}}}}}}}"#
        );
        write(
            &root,
            &[
                ("place.project.json", &project),
                (
                    "src/client/Main.client.luau",
                    "local Listener = workspace.CurrentCamera:FindFirstChild('AudioListener')\n\
                     if Listener then print('listener', Listener.Wire.Name, Listener.Wire.TargetInstance:GetFullName()) else print('no listener') end\n\
                     print('read', pcall(function() return game:GetService('SoundService').DefaultListenerLocation end))",
                ),
            ],
        );
        let file = root.join("place.project.json").to_string_lossy().into_owned();
        let (summary, lines) = run_words(&["--rojo", &file, "--seconds", "0.3", "--run-context", "loopback"]);
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(summary["status"], "ok", "{lines:?}");
        assert_eq!(lines.iter().filter(|line| *line == wanted).count(), 1, "{location}: {lines:?}");
        assert!(
            lines.iter().any(|line| line == "client print: read false The current thread cannot read 'DefaultListenerLocation' (lacking capability PluginOrOpenCloud)"),
            "{location}: {lines:?}"
        );
    }
}
