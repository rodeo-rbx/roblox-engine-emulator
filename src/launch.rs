//! What a command line asks of an engine: the engine options every command takes, read from
//! arguments ([`parse`], or [`Args::accept`] inside a host's own parser), and the [`Options`],
//! project roots and mounts they come to ([`prepare`]).
//!
//!   [--roots "<dir>;<dir>"] [--project <dir>] [--place <place name>]
//!   [--mount Service/Name=<dir|file>]... [--instance Service/Name=<ClassName>]...
//!   [--rojo <file.project.json> [--rojo-at Service/Name]]
//!   [--place-file <file.rbxl|.rbxlx|.rbx>]
//!   [--snapshot <place.rbxl|.rbxlx|Service.rbxm|.rbxmx|.rbx>]... [--snapshot-dir <dir>] [--no-snapshots] [--viewport WxH]
//!   [--scale S] [--camera WxH] [--rotation-clipping enabled|disabled] [--mode edit|play] [--physics on|off] [--physics-solver legacy|nextgen] [--unemulated report|error]
//!   [--run-context client|server|loopback] [--client-profile <preset|file.json|{json}>]... [--player Name]
//!   [--device desktop|touch|gamepad|phone] [--place-id N] [--streaming R] [--offline] [--native] [--verbose]
//!   [--repo <dir>]
//!
//! The project's Rojo roots are `--roots`; without them there is no project (a run of the
//! harness and its mounts alone), and `--project` only names the project's folder.
//! `--mount` / `--instance` (in order, after the roots) place a directory, file or instance at an
//! instance path (r-interface's cli/rojo.mjs translates Rojo project files into them); with
//! mounts and no `--roots` there is no implicit project. `--rojo <file.project.json>` mounts a Rojo
//! project file's tree where the roots would mount ([`crate::rojo`]; a tree that is not a DataModel at
//! ReplicatedStorage/<project name>, or at `--rojo-at Service/Name`), before the `--mount`s; it takes the
//! place of `--roots` (the two are refused together), and its folder is the place's root for what is
//! looked up by a root ([`crate::mount::ProjectSpec::place_roots`]). Content naming a relative local path
//! (`output/x.mesh`) is read from the project's folder: `--project`, else the folder holding the `--rojo`
//! file, else the folder holding the first root, else the current directory ([`Options::project`]).
//! Everything about the emulated client and player is the client profile ([`client_profile`]): `--client-profile`
//! layers over R_ENGINE_CLIENT_PROFILE's, and `--player`, `--device`, `--viewport`, `--camera`, `--place-id` and `--streaming`
//! write fields of it. Environment: R_INTERFACE_CAMERA / R_INTERFACE_PLACE_ID / R_INTERFACE_PLAYER / R_INTERFACE_PLAYER_ID / R_INTERFACE_PLAYER_DISPLAY /
//! R_ENGINE_DEVICE write fields of the profile below the command line's; R_INTERFACE_ROTATION_CLIPPING / R_INTERFACE_VERBOSE stand in for the
//! flags, and R_ENGINE_LOCALIZED_PLACES / R_ENGINE_MATCH_PLACES add places to the work clock's place prices
//! ([`crate::cost::PlacePrices::with`]).

use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    rc::Rc,
};

use super::{Engine, Options, RunContext, project};

/// R_INTERFACE_STATE_DIR / R_INTERFACE_CACHE_DIR when relative, made absolute (from the current directory): a service
/// runs in its state dir, where a relative one would name another directory.
fn relative_state_variables() -> Vec<(&'static str, PathBuf)> {
    ["R_INTERFACE_STATE_DIR", "R_INTERFACE_CACHE_DIR"]
        .into_iter()
        .filter_map(|name| {
            let value = std::env::var_os(name).filter(|value| !value.is_empty() && Path::new(value).is_relative())?;
            Some((name, std::path::absolute(value).ok()?))
        })
        .collect()
}

/// Environment variables naming a file or folder the client chose: the recorded clock, the engine dump and the profile
/// outputs. A service runs in its state dir, where a relative value would name another file than the client meant.
const CLIENT_PATH_VARIABLES: [&str; 6] =
    ["R_INTERFACE_ENGINE_DUMP", "R_INTERFACE_CLOCK", "R_INTERFACE_BOUNDARY_PROFILE", "R_INTERFACE_LUAU_PROFILE", "R_INTERFACE_LUAU_ALLOC_PROFILE", "R_ENGINE_PROFILE_OUT"];

/// The per-user cache roots and temporary folders. The OS, Rust's temp-folder lookup and child processes read them, so
/// the service must see the client's folders, and two clients in different folders must not share a service key.
const USER_FOLDER_VARIABLES: [&str; 8] = ["LOCALAPPDATA", "HOME", "XDG_CACHE_HOME", "APPDATA", "USERPROFILE", "TMP", "TEMP", "TMPDIR"];

/// The absolute form of a path the client passes to a service or worker, or `None` when it cannot be made absolute.
///
/// The cache lookup ignores a relative per-user folder, but a service or worker runs in the state dir, where the same
/// relative spelling would name another folder than the client meant. So these values are resolved against the client's
/// current folder before they are forwarded. That cannot turn an ignored folder into the cache: the state dir is pinned
/// by then (see `resolve_standalone_state`), and a later lookup returns the pinned folder.
pub(crate) fn resolve_path_variable(value: OsString) -> Option<OsString> {
    std::path::absolute(value).ok().map(PathBuf::into_os_string)
}

/// `list` (a PATH-style list) with each relative directory made absolute, or `None` when one cannot be.
///
/// A worker runs in the state dir, so a relative PATH entry would lead somewhere else there. What an empty entry means
/// differs by platform and variable, so `empty_is_current` selects the search rule:
/// - Unix searches the current folder for an empty entry, so it becomes the client's folder (as an absolute path).
/// - Windows has no such rule: `Command` skips an empty entry and never searches the current folder, and a project
///   file must not stand in for the worker. The entry stays empty; made absolute it would become a searched folder.
fn absolute_path_list(list: &OsStr, empty_is_current: bool) -> Option<OsString> {
    let mut directories = Vec::new();
    for directory in std::env::split_paths(list) {
        let is_empty = directory.as_os_str().is_empty();
        if is_empty && !empty_is_current {
            directories.push(directory);
            continue;
        }
        let directory = if is_empty { PathBuf::from(".") } else { directory };
        directories.push(std::path::absolute(directory).ok()?);
    }
    std::env::join_paths(directories).ok()
}

/// The relative state directories, and, for a standalone binary, all environment paths and worker paths.
/// The service key and environment use the same values before its working directory changes.
pub(crate) fn path_variables() -> Vec<(&'static str, OsString)> {
    let mut variables: Vec<(&'static str, OsString)> = Vec::new();
    for (name, path) in relative_state_variables() {
        variables.push((name, path.into_os_string()));
    }
    // the default client profile's files, from the client's folder (its presets and inline JSON as they are)
    if let Some(spec) = std::env::var(crate::client_profile::ENV).ok().filter(|spec| !spec.trim().is_empty()) {
        variables.push((crate::client_profile::ENV, crate::client_profile::absolute_spec(&spec).into()));
    }
    if crate::is_standalone_binary() {
        for name in CLIENT_PATH_VARIABLES.into_iter().chain(USER_FOLDER_VARIABLES) {
            let Some(value) = std::env::var_os(name).filter(|value| !value.is_empty()) else { continue };
            if let Some(value) = resolve_path_variable(value) {
                variables.push((name, value));
            }
        }
        // These are lists, so each directory is resolved, not the list as one path. Node ignores an empty NODE_PATH
        // entry on every platform, while PATH searches it as the current folder on Unix only.
        for (name, empty_is_current) in [("PATH", !cfg!(windows)), ("NODE_PATH", false)] {
            if let Some(list) = std::env::var_os(name).and_then(|list| absolute_path_list(&list, empty_is_current)) {
                variables.push((name, list));
            }
        }
        // Windows: the client resolves the worker once and forwards an absolute path or the lookup failure, so a copied
        // service never searches beside its own executable. Unix: a bare name stays bare, for native search against this PATH.
        #[cfg(feature = "bundles")]
        variables.extend(crate::project::model_assets::worker_variables());
    }
    variables
}

/// A variable name as the platform compares it: Windows environment names are case-insensitive, so two spellings must
/// collapse to one entry. Unix names stay as they are.
fn environment_name(name: OsString) -> OsString {
    if cfg!(windows) { name.to_ascii_uppercase() } else { name }
}

/// `R_ENGINE_UNEMULATED`, a run's `--unemulated` where the flag is not passed: unset or empty is report. Any other value than
/// the two is refused, so that a misspelt `error` does not run as report.
fn unemulated_variable(value: Option<&str>) -> Result<crate::UnemulatedMode, String> {
    match value.filter(|value| !value.trim().is_empty()) {
        None => Ok(crate::UnemulatedMode::Report),
        Some(value) => crate::UnemulatedMode::parse(value).ok_or_else(|| format!("R_ENGINE_UNEMULATED must be report or error, not {value:?}")),
    }
}

/// The full environment a standalone worker receives, which is also what its service is started with and what the
/// service key hashes. Using one value for all three keeps a direct run and a served run in agreement for any variable,
/// including ones only a custom worker reads, and a different environment selects a different service.
///
/// Only the variables r-engine knows to hold paths are resolved against the client's folder (the ones in `path_variables`).
/// Every other value is passed unchanged: r-engine cannot tell a path from any other text, so a relative path in an unknown
/// variable is read from the worker's working folder, the state dir, both directly and through a service.
pub(crate) fn worker_environment() -> Vec<(OsString, OsString)> {
    let mut variables: rustc_hash::FxHashMap<OsString, OsString> = std::env::vars_os().map(|(name, value)| (environment_name(name), value)).collect();
    for (name, value) in path_variables() {
        variables.insert(environment_name(name.into()), value);
    }
    // A flag-only service has its state from `--state-dir`, not from the environment: name it for the worker so the
    // service and a client that sets the same variable agree.
    let state = crate::state_dir(&crate::default_repo());
    variables.insert("R_INTERFACE_STATE_DIR".into(), state.into_os_string());
    let mut list: Vec<(OsString, OsString)> = variables.into_iter().collect();
    crate::sort::by(&mut list, |(a, _), (b, _)| a.cmp(b));
    list
}

/// The engine options of a command line.
#[derive(Default, Debug, Clone)]
pub struct Args {
    pub offline: bool,
    pub roots: Vec<String>,
    pub project: Option<String>,
    pub place: Option<String>,
    pub viewport: Option<(f64, f64)>,
    pub scale: Option<f64>,
    pub mode: Option<String>,
    pub physics: Option<bool>,
    pub physics_solver: Option<crate::PhysicsSolver>,
    /// `--unemulated report|error` ([`crate::Options::unemulated`])
    pub unemulated: Option<crate::UnemulatedMode>,
    pub run_context: Option<String>,
    pub studio: Option<bool>,
    /// `--http-enabled true|false` ([`Options::http_enabled`])
    pub http_enabled: Option<bool>,
    /// `--identity <2|4|5>`: the script identity the harness's own code runs at, and in a play run at 4 or 5 its VM, the Studio VM
    /// ([`Options::identity`])
    pub identity: Option<u8>,
    pub load_module: bool,
    pub load_string: bool,
    pub native: bool,
    pub player: Option<String>,
    pub device: Option<String>,
    pub place_id: Option<f64>,
    pub streaming: Option<f64>,
    pub camera: Option<(f64, f64)>,
    pub rotation_clipping: Option<String>,
    pub snapshots: Vec<String>,
    pub snapshot_dir: Option<String>,
    pub no_snapshots: bool,
    pub verbose: bool,
    pub repo: Option<String>,
    pub mounts: Vec<project::Mount>,
    /// `--rojo <file.project.json>`: a Rojo project file whose tree is mounted (read by [`prepare`])
    pub rojo: Option<String>,
    /// `--rojo-at Service/Name`: where a `--rojo` tree that is not a DataModel mounts
    pub rojo_at: Option<String>,
    /// `--place-file <file.rbxl|.rbxlx|.rbx>`: a place file loaded as the run's place ([`crate::project::load_place`])
    pub place_file: Option<String>,
    /// `--client-profile <preset|file.json|{json}>`, repeatable: the client profile's layers, later over earlier
    /// ([`client_profile`])
    pub client_profiles: Vec<String>,
}

fn size(key: &str, text: &str) -> Result<(f64, f64), String> {
    let (w, h) = text.split_once(['x', 'X']).ok_or_else(|| format!("{key} needs WxH"))?;
    let number = |text: &str| text.parse::<f64>().map_err(|_| format!("{key}: not a number"));
    Ok((number(w)?, number(h)?))
}

impl Args {
    /// Takes `key` (with the argument after it, `value`) when it is an engine option: the number of
    /// arguments it used (1 for a flag, 2 for an option with a value), None for other keys.
    pub fn accept(&mut self, key: &str, value: Option<&String>) -> Result<Option<usize>, String> {
        let need = || value.cloned().ok_or_else(|| format!("{key} needs a value"));
        let number = |text: String| text.parse::<f64>().map_err(|_| format!("{key}: not a number"));
        match key {
            "--offline" => self.offline = true,
            "--verbose" => self.verbose = true,
            "--no-snapshots" => self.no_snapshots = true,
            "--load-module" => self.load_module = true,
            "--load-string" => self.load_string = true,
            "--native" => self.native = true,
            "--roots" => self.roots = need()?.split(';').filter(|r| !r.is_empty()).map(str::to_string).collect(),
            "--project" => self.project = Some(need()?),
            "--place" => self.place = Some(need()?),
            "--viewport" => self.viewport = Some(size(key, &need()?)?),
            "--camera" => self.camera = Some(size(key, &need()?)?),
            "--scale" => self.scale = Some(number(need()?)?),
            "--mode" => self.mode = Some(need()?),
            "--physics" => self.physics = Some(match need()?.as_str() {
                "on" => true,
                "off" => false,
                _ => return Err("--physics must be on or off".into()),
            }),
            "--physics-solver" => self.physics_solver = Some(crate::PhysicsSolver::parse(&need()?).ok_or("--physics-solver must be legacy or nextgen")?),
            "--unemulated" => self.unemulated = Some(crate::UnemulatedMode::parse(&need()?).ok_or("--unemulated must be report or error")?),
            "--run-context" => self.run_context = Some(need()?),
            "--studio" => {
                self.studio = Some(match need()?.as_str() {
                    "true" => true,
                    "false" => false,
                    _ => return Err("--studio must be true or false".into()),
                })
            }
            "--http-enabled" => {
                self.http_enabled = Some(match need()?.as_str() {
                    "true" => true,
                    "false" => false,
                    _ => return Err("--http-enabled must be true or false".into()),
                })
            }
            "--identity" => {
                self.identity = Some(match need()?.as_str() {
                    "2" => 2,
                    "4" => 4,
                    "5" => 5,
                    _ => return Err("--identity must be 2 (a game script's, the default), 4 (the command bar's) or 5 (a plugin's)".into()),
                })
            }
            "--player" => self.player = Some(need()?),
            "--device" => self.device = Some(need()?),
            "--place-id" => self.place_id = Some(number(need()?)?),
            "--streaming" => self.streaming = Some(number(need()?)?),
            "--rotation-clipping" => self.rotation_clipping = Some(need()?),
            "--snapshot" => self.snapshots.push(need()?),
            "--snapshot-dir" => self.snapshot_dir = Some(need()?),
            "--repo" => self.repo = Some(need()?),
            "--mount" => self.mounts.push(project::Mount::parse(&need()?, false)?),
            "--instance" => self.mounts.push(project::Mount::parse(&need()?, true)?),
            "--rojo" => self.rojo = Some(need()?),
            "--rojo-at" => self.rojo_at = Some(need()?),
            "--place-file" => self.place_file = Some(need()?),
            "--client-profile" => self.client_profiles.push(need()?),
            _ => return Ok(None),
        }
        Ok(Some(if matches!(key, "--offline" | "--verbose" | "--no-snapshots" | "--load-module" | "--load-string" | "--native") { 1 } else { 2 }))
    }
}

/// `args` with every `--key=value` as `--key` `value` (the first `=` splits; values may hold more), so
/// both spellings parse alike: callers join values that start with "-" (a negative number) to their key.
pub fn split_equals(args: &[String]) -> Vec<String> {
    args.iter()
        .flat_map(|arg| match arg.strip_prefix("--").and_then(|rest| rest.split_once('=')) {
            Some((key, value)) if !key.is_empty() => vec![format!("--{key}"), value.to_string()],
            _ => vec![arg.clone()],
        })
        .collect()
}

/// The engine options of `args`; other arguments are skipped one at a time.
pub fn parse(args: &[String]) -> Result<Args, String> {
    let mut result = Args::default();
    let mut index = 0;
    while index < args.len() {
        index += result.accept(&args[index], args.get(index + 1))?.unwrap_or(1);
    }
    Ok(result)
}

/// An absolute path as Node's path.resolve gives it (hosts pass resolved paths).
pub fn absolute(path: &str) -> String {
    let path = PathBuf::from(path);
    std::path::absolute(&path).unwrap_or(path).to_string_lossy().into_owned()
}

/// What a run needs from its arguments: the engine options, project roots, snapshot directory and
/// mounts.
pub struct Prepared {
    pub options: Options,
    pub roots: Vec<String>,
    pub snapshot_dir: Option<String>,
    /// --mount / --instance, relative paths resolved
    pub mounts: Vec<project::Mount>,
    /// `--rojo`'s project tree, mounted where the roots would mount ([`crate::mount::ProjectSpec::rojo`])
    pub rojo: Option<crate::rojo::Tree>,
    /// `--place-file`, absolute ([`crate::mount::ProjectSpec::place`])
    pub place_file: Option<String>,
}

impl Prepared {
    /// The folders the run's place is looked up by ([`crate::mount::place_roots`])
    pub fn place_roots(&self) -> Vec<String> {
        crate::mount::place_roots(&self.roots, self.rojo.as_ref())
    }
}

/// main.luau's option handling: engine options, roots and snapshots of `args`. `default_repo` is
/// the host's checkout when `--repo` is not given ([`Options::repo`]).
pub fn prepare(args: &Args, default_repo: &Path) -> Result<Prepared, String> {
    let repo = args.repo.as_ref().map(PathBuf::from).unwrap_or_else(|| default_repo.to_path_buf());
    // runs need state, so report a missing standalone cache before preparing the engine
    crate::try_state_dir(&repo)?;
    if args.rojo.is_none() && args.rojo_at.is_some() {
        return Err("--rojo-at places a Rojo project: it needs --rojo <file.project.json>".into());
    }
    if args.rojo.is_some() && !args.roots.is_empty() {
        return Err("--rojo and --roots both name the project's sources: pass one (a Rojo project file maps every folder it mounts)".into());
    }
    if args.place_file.is_some() && (args.rojo.is_some() || !args.roots.is_empty()) {
        return Err("--place-file is the whole place: pass it without --rojo or --roots (build a project into a place file first: rojo build <project> -o <file.rbxl>)".into());
    }
    let place_file = args.place_file.as_deref().map(absolute);
    if let Some(file) = &place_file
        && !Path::new(file).is_file()
    {
        return Err(format!("--place-file {file}: no such file"));
    }
    // The Rojo project file's tree, read here (a run prepared ahead notes the files read from here on: record/prepare.rs)
    let rojo = args.rojo.as_deref().map(|file| crate::rojo::Tree::read(Path::new(file), args.rojo_at.as_deref())).transpose()?;
    // Studio snapshots: the ones named (--snapshot-dir / --snapshot)
    let snapshot_dir = args.snapshot_dir.as_ref().map(|d| absolute(d));
    // Options::project: the project named, else the first root's folder, else here
    let project_dir = args.project.as_deref().map(|dir| PathBuf::from(absolute(dir)));
    // Without --roots there is no project: the run has its harness and mounts alone
    let roots: Vec<String> = args.roots.iter().map(|r| absolute(r)).collect();
    let project_dir = project_dir
        .or_else(|| rojo.as_ref().map(|tree| PathBuf::from(tree.folder())))
        .or_else(|| place_file.as_deref().and_then(|file| Path::new(file).parent()).map(Path::to_path_buf))
        .or_else(|| roots.first().and_then(|root| Path::new(root).parent()).map(Path::to_path_buf))
        .or_else(|| std::env::current_dir().ok());
    // (a Rojo project's folder stands for the place's root where a place is looked up)
    let place_roots = crate::mount::place_roots(&roots, rojo.as_ref());

    let rotation_clipping = args
        .rotation_clipping
        .clone()
        .or_else(|| crate::env_track::var(crate::env_track::Key::R_INTERFACE_ROTATION_CLIPPING))
        .unwrap_or_else(|| "enabled".into());
    if rotation_clipping != "enabled" && rotation_clipping != "disabled" {
        return Err("rotation-clipping must be enabled or disabled".into());
    }
    let mode = args.mode.clone().unwrap_or_else(|| "edit".into());
    let run_context = args.run_context.as_deref().map(RunContext::parse).transpose()?.unwrap_or_default();
    let place_prices = crate::cost::PlacePrices::default().with(crate::env_track::var(crate::env_track::Key::R_ENGINE_LOCALIZED_PLACES).as_deref(), crate::env_track::var(crate::env_track::Key::R_ENGINE_MATCH_PLACES).as_deref())?;
    // A Studio Play-mode server: no local player, and no edit-mode server (Studio's edit DataModel is
    // both sides at once)
    if run_context == RunContext::Edit && mode != "edit" {
        return Err("--run-context edit needs --mode edit".into());
    }
    // A server and its client (src/loopback): a play session's two sides
    if run_context == RunContext::Loopback && mode == "edit" {
        return Err("--run-context loopback needs --mode play".into());
    }
    if run_context == RunContext::Server {
        if mode == "edit" {
            return Err("--run-context server needs --mode play".into());
        }
        if args.player.is_some() {
            return Err("--player names the local player; a server has none (a harness adds its players)".into());
        }
    }
    let (profile, names_player, roster) = client_profiles(args, &place_roots)?;
    // (a roster is the real clients of a server's play session: a loopback run's)
    if roster.is_some() && run_context != RunContext::Loopback {
        return Err("a --client-profile roster (a JSON array of client profiles) lists a loopback run's clients: pass --run-context loopback".into());
    }
    // (Roblox's default player scripts come from a server to its client: player_scripts.rs)
    if profile.player_scripts == Some(true) && run_context != RunContext::Loopback {
        return Err("client profile playerScripts: Roblox's default player scripts come from a server to its client: pass --run-context loopback".into());
    }
    let local_player = match run_context {
        RunContext::Server => false,
        // Studio's edit DataModel has no player (Players is empty and LocalPlayer nil for a plugin or the command bar
        // outside Team Create; not measured: a headless session has no edit DataModel); a command line that names one
        // (`--player`, or a `--client-profile` with identity.name) gives the run one all the same
        RunContext::Edit => names_player,
        RunContext::Client | RunContext::Loopback => true,
    };
    let defaults = Options::default();
    let options = Options {
        offline: args.offline,
        clips_descendants_supports_rotation: rotation_clipping == "enabled",
        pixel_scale: args.scale.unwrap_or(1.5),
        mode,
        run_context,
        studio: args.studio.unwrap_or(true),
        http_enabled: args.http_enabled,
        physics: args.physics.unwrap_or(defaults.physics),
        physics_solver: args.physics_solver.or(defaults.physics_solver),
        unemulated: match args.unemulated {
            Some(mode) => mode,
            None => unemulated_variable(crate::env_track::var(crate::env_track::Key::R_ENGINE_UNEMULATED).as_deref())?,
        },
        identity: args.identity.unwrap_or(2),
        explicit_identity: args.identity.is_some(),
        load_module: args.load_module,
        load_string: args.load_string,
        native: args.native,
        verbose: args.verbose || crate::env_track::var(crate::env_track::Key::R_INTERFACE_VERBOSE).as_deref() == Some("1"),
        local_player,
        profile,
        roster: roster.unwrap_or_default(),
        clock_tape: defaults.clock_tape.clone(),
        // main.luau: PlaceName = --place (the CLI passes roots, so --place only names the place then)
        place_name: if args.roots.is_empty() { "Place".into() } else { args.place.clone().unwrap_or_else(|| "Place".into()) },
        repo: repo.clone(),
        project: project_dir,
        place_prices,
        clock_probe: None,
    };
    let mounts = args
        .mounts
        .iter()
        .map(|mount| match &mount.target {
            project::MountTarget::Path(path) => project::Mount { target: project::MountTarget::Path(absolute(path)), ..mount.clone() },
            _ => mount.clone(),
        })
        .collect();
    Ok(Prepared { options, roots, snapshot_dir, mounts, rojo, place_file })
}

/// The flags that write a field of the client profile, and the field: `--player` and the rest are shorthands for it.
pub const PROFILE_FLAGS: [(&str, &str); 6] = [
    ("--player", "identity.name"),
    ("--device", "device.kind"),
    ("--viewport", "device.viewport"),
    ("--camera", "device.camera"),
    ("--place-id", "game.placeId"),
    ("--streaming", "game.streamingTargetRadius"),
];

/// The environment variables that write a field of the client profile, and the field (below every command-line layer).
pub const PROFILE_VARIABLES: [(&str, &str); 6] = [
    ("R_INTERFACE_PLAYER", "identity.name"),
    ("R_INTERFACE_PLAYER_ID", "identity.userId"),
    ("R_INTERFACE_PLAYER_DISPLAY", "identity.displayName"),
    ("R_INTERFACE_PLACE_ID", "game.placeId"),
    ("R_INTERFACE_CAMERA", "device.camera"),
    ("R_ENGINE_DEVICE", "device.kind"),
];

/// `value` at the dotted `path` of a new JSON object
fn at_path(path: &str, value: serde_json::Value) -> serde_json::Value {
    path.rsplit('.').fold(value, |inner, key| serde_json::json!({ key: inner }))
}

/// The run's client profile ([`crate::client_profile`]) from `args` and the environment, and whether the command line
/// names the player (`--player`, or identity.name in a `--client-profile`). Its layers, each over the ones before it:
///
/// 1. `R_ENGINE_CLIENT_PROFILE`'s layers;
/// 2. the environment's shorthands ([`PROFILE_VARIABLES`]: R_INTERFACE_PLAYER, R_INTERFACE_PLAYER_ID, R_INTERFACE_PLAYER_DISPLAY, R_INTERFACE_PLACE_ID,
///    R_INTERFACE_CAMERA, R_ENGINE_DEVICE);
/// 3. the command line's `--client-profile` layers, in their order;
/// 4. the command line's flags ([`PROFILE_FLAGS`]: --player, --device, --viewport, --camera, --place-id, --streaming).
///
/// The command line wins over the environment. A flag that sets a field a `--client-profile` file or inline JSON sets to
/// another value is refused, naming both: one command line saying two things of one field is a mistake. A preset is a
/// default the flags go over (`--client-profile phone --viewport 1170x2532` is a phone of that screen). Fields still unset then take the
/// project's: the place id (r-interface.json `placeIds`, a declared place id) and the streaming radius (r-interface.json
/// `streamingTargetRadius`).
pub fn client_profile(args: &Args, place_roots: &[String]) -> Result<(crate::client_profile::ClientProfile, bool), String> {
    client_profiles(args, place_roots).map(|(profile, names_player, _)| (profile, names_player))
}

/// [`client_profile`], and a loopback run's other real clients when a `--client-profile` layer is a roster (a JSON array of
/// profiles, [`crate::client_profile::roster`]): the profile is then the roster's first client's, and the list the rest of it
/// (empty for a roster of one). One roster at most, on the command line.
pub fn client_profiles(args: &Args, place_roots: &[String]) -> Result<(crate::client_profile::ClientProfile, bool, Option<Vec<crate::client_profile::ClientProfile>>), String> {
    use crate::client_profile::{DeviceKind, ENV, Layers, get, merge_patch};
    use serde_json::{Value as Json, json};
    let variable = |name: &str| crate::env_track::var_named(name).filter(|value| !value.is_empty());
    let mut layers = Layers::default();
    if let Some(spec) = variable(ENV) {
        layers.add_spec(&spec).map_err(|error| format!("{ENV}: {error}"))?;
    }
    // (the profile's sources are its profile layers, the environment's and the command line's, and the device a shorthand names, which
    // a recording's reader needs to know, as Roblox's own GUI is another on a touch screen: not the other shorthands)
    let mut sources = layers.sources().to_vec();
    let device_kind = |device: &str| {
        DeviceKind::parse(device).map(DeviceKind::name).ok_or_else(|| format!("--device must be desktop, touch, gamepad or phone, not {device}"))
    };
    // (as before: a number or size these variables cannot be read as is left out)
    let mut shorthands = Json::Object(Default::default());
    let mut named = Vec::new();
    for (name, path) in PROFILE_VARIABLES {
        let Some(value) = variable(name) else { continue };
        let value = match name {
            "R_INTERFACE_PLAYER" | "R_INTERFACE_PLAYER_DISPLAY" => json!(value),
            "R_INTERFACE_PLAYER_ID" | "R_INTERFACE_PLACE_ID" => match value.trim().parse::<f64>() {
                Ok(number) => json!(number),
                Err(_) => continue,
            },
            "R_INTERFACE_CAMERA" => match size(name, &value) {
                Ok((w, h)) => json!([w, h]),
                Err(_) => continue,
            },
            _ => json!(device_kind(&value)?),
        };
        merge_patch(&mut shorthands, &at_path(path, value));
        named.push(name);
    }
    if !named.is_empty() {
        layers.add(shorthands, &named.join(", "))?;
    }
    sources.extend(named.contains(&"R_ENGINE_DEVICE").then(|| "R_ENGINE_DEVICE".to_string()));
    // (the command line's layers on their own too, for the player it names, and its files and inline JSON, which a flag may
    // not disagree with: a preset is a default the flags go over)
    let mut command_line = Layers::default();
    let mut given = Layers::default();
    let mut roster: Option<(Vec<Json>, String)> = None;
    for spec in &args.client_profiles {
        for (value, source) in crate::client_profile::read_spec(spec)? {
            // (a roster, the run's real clients: its entries go over the profile the other layers make)
            if let Json::Array(entries) = value {
                if roster.is_some() {
                    return Err(format!("client profile {source}: a second roster (a run has one list of its clients)"));
                }
                roster = Some((entries, source));
                continue;
            }
            if crate::client_profile::preset(&source).is_none() {
                given.add(value.clone(), &source)?;
            }
            command_line.add(value.clone(), &source)?;
            layers.add(value, &source)?;
        }
    }
    sources.extend(command_line.sources().iter().cloned());
    let profiled = given.json();
    let mut flags = Json::Object(Default::default());
    let mut set = Vec::new();
    for (flag, path) in PROFILE_FLAGS {
        // (the field's value, and the flag's own spelling of it for a refusal)
        let value = match flag {
            "--player" => args.player.as_ref().map(|name| (json!(name), name.clone())),
            "--device" => args.device.as_deref().map(device_kind).transpose()?.map(|kind| (json!(kind), kind.to_string())),
            "--viewport" => args.viewport.map(|(w, h)| (json!([w, h]), format!("{w}x{h}"))),
            "--camera" => args.camera.map(|(w, h)| (json!([w, h]), format!("{w}x{h}"))),
            "--place-id" => args.place_id.map(|id| (json!(id), id.to_string())),
            _ => args.streaming.map(|radius| (json!(radius), radius.to_string())),
        };
        let Some((value, spelled)) = value else { continue };
        if let Some(given) = get(&profiled, path) {
            let same = match (given.as_f64(), value.as_f64()) {
                (Some(a), Some(b)) => a == b,
                _ => crate::client_profile::ClientProfile::from_json(&at_path(path, given.clone())).ok() == crate::client_profile::ClientProfile::from_json(&at_path(path, value.clone())).ok(),
            };
            if !same {
                return Err(format!("{flag} {spelled} and --client-profile (which sets {path} to {given}) both set {path}: pass one"));
            }
        }
        merge_patch(&mut flags, &at_path(path, value));
        set.push(flag);
    }
    if !set.is_empty() {
        layers.add(flags, &set.join(", "))?;
    }
    sources.extend(set.contains(&"--device").then(|| "--device".to_string()));
    let mut profile = layers.profile()?;
    profile.sources = sources;
    if profile.game.place_id.is_none() {
        profile.game.place_id = project::project_setting(place_roots, "placeIds").and_then(|v| v.as_f64()).or_else(|| project::declared_place_id(place_roots));
    }
    if profile.game.streaming_target_radius.is_none() {
        profile.game.streaming_target_radius = project::project_setting(place_roots, "streamingTargetRadius").and_then(|v| v.as_f64());
    }
    let names_player = args.player.is_some() || get(&command_line.json(), "identity.name").is_some();
    let Some((entries, source)) = roster else { return Ok((profile, names_player, None)) };
    let mut clients = crate::client_profile::roster(&profile.to_json(), &entries, &source, &profile.sources)?;
    let primary = clients.remove(0);
    Ok((primary, names_player, Some(clients)))
}

/// What a program running engine commands brings to the engines they start: its name (the prefix
/// of the status lines on stderr), its checkout (the default [`Options::repo`]) and how an engine
/// is made (with its layers and bundle source). [`Host::default`] is `r-engine`'s own: no layers.
#[derive(Clone)]
pub struct Host {
    pub name: &'static str,
    pub repo: PathBuf,
    pub new_engine: Rc<dyn Fn(Options) -> Result<Rc<Engine>, String>>,
}

impl Default for Host {
    fn default() -> Self {
        Self { name: "r-engine", repo: crate::default_repo(), new_engine: Rc::new(Engine::new) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An empty entry is the client's folder on Unix and stays empty on Windows, wherever it sits in the list.
    #[test]
    fn path_lists_resolve_relative_and_empty_entries() {
        let current = std::env::current_dir().unwrap();
        for entries in [["", "helpers", "tools"], ["helpers", "", "tools"], ["helpers", "tools", ""]] {
            let list = std::env::join_paths(entries).unwrap();
            let resolved = absolute_path_list(&list, !cfg!(windows)).unwrap();
            let actual: Vec<_> = std::env::split_paths(&resolved).collect();
            let expected: Vec<_> = entries
                .iter()
                .map(|entry| if cfg!(windows) && entry.is_empty() { PathBuf::new() } else { current.join(entry) })
                .collect();
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn node_path_lists_keep_empty_entries_ignored_on_every_platform() {
        let list = std::env::join_paths(["", "modules", ""]).unwrap();
        let resolved = absolute_path_list(&list, false).unwrap();
        assert_eq!(std::env::split_paths(&resolved).collect::<Vec<_>>(), [PathBuf::new(), std::path::absolute("modules").unwrap(), PathBuf::new()]);
    }

    #[test]
    fn engine_options_are_taken_and_other_arguments_skipped() {
        let argv: Vec<String> = ["--story", "x.luau", "--verbose", "--viewport", "800x600", "--mount", "ReplicatedStorage/Lib=lib", "--mode", "play", "--physics", "on", "--headless"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let args = parse(&argv).unwrap();
        assert!(args.verbose);
        assert_eq!(args.viewport, Some((800.0, 600.0)));
        assert_eq!(args.mode.as_deref(), Some("play"));
        assert_eq!(args.mounts.len(), 1);
        assert!(parse(&["--scale".to_string()]).unwrap_err().contains("needs a value"));
        let prepared = prepare(&args, Path::new("C:/somewhere")).unwrap();
        assert!(prepared.options.physics);
        assert_eq!(parse(&split_equals(&["--physics=off".into()])).unwrap().physics, Some(false));
        assert!(parse(&["--physics".into(), "invalid".into()]).unwrap_err().contains("--physics must be on or off"));
        assert_eq!(parse(&["--physics-solver".into(), "nextgen".into()]).unwrap().physics_solver, Some(crate::PhysicsSolver::NextGeneration));
        assert_eq!(parse(&split_equals(&["--physics-solver=legacy".into()])).unwrap().physics_solver, Some(crate::PhysicsSolver::Legacy));
        assert!(parse(&["--physics-solver".into(), "primal".into()]).unwrap_err().contains("--physics-solver must be legacy or nextgen"));
        assert_eq!(parse(&["--unemulated".into(), "error".into()]).unwrap().unemulated, Some(crate::UnemulatedMode::Error));
        assert_eq!(parse(&split_equals(&["--unemulated=report".into()])).unwrap().unemulated, Some(crate::UnemulatedMode::Report));
        assert!(parse(&["--unemulated".into(), "throw".into()]).unwrap_err().contains("--unemulated must be report or error"));
        assert_eq!(unemulated_variable(None), Ok(crate::UnemulatedMode::Report));
        assert_eq!(unemulated_variable(Some("")), Ok(crate::UnemulatedMode::Report));
        assert_eq!(unemulated_variable(Some("error")), Ok(crate::UnemulatedMode::Error));
        assert!(unemulated_variable(Some("eror")).unwrap_err().contains("R_ENGINE_UNEMULATED must be report or error"));
        assert_eq!(prepared.options.profile.device.viewport(), (800.0, 600.0));
        assert!(prepared.roots.is_empty(), "mounts without roots: no implicit project");
        assert!(matches!(&prepared.mounts[0].target, project::MountTarget::Path(path) if Path::new(path).is_absolute()));
    }

    #[test]
    fn a_server_run_context_has_no_local_player_and_plays() {
        let args = |words: &[&str]| parse(&words.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap();
        let client = prepare(&args(&["--mount", "ReplicatedStorage/Lib=lib", "--mode", "play"]), Path::new("C:/somewhere")).unwrap();
        assert_eq!((client.options.run_context, client.options.local_player), (RunContext::Client, true));
        let server = prepare(&args(&["--mount", "ReplicatedStorage/Lib=lib", "--mode", "play", "--run-context", "server"]), Path::new("C:/somewhere")).unwrap();
        assert!(server.options.server() && !server.options.local_player && server.options.studio);
        let live = prepare(&args(&["--mode", "play", "--run-context", "server", "--studio", "false"]), Path::new("C:/somewhere")).unwrap();
        assert!(live.options.server() && !live.options.studio);
        assert!(parse(&["--studio".to_string(), "no".to_string()]).unwrap_err().contains("true or false"));
        assert!(parse(&["--http-enabled".to_string(), "yes".to_string()]).unwrap_err().contains("--http-enabled must be true or false"));
        // (the harness's own code at the command bar's identity 4 or a plugin's 5; 2 is the default, and nothing else is measured)
        assert_eq!(live.options.identity, 2);
        assert_eq!(prepare(&args(&["--mode", "play", "--identity", "4"]), Path::new("C:/somewhere")).unwrap().options.identity, 4);
        assert_eq!(prepare(&args(&["--mode", "play", "--identity", "5"]), Path::new("C:/somewhere")).unwrap().options.identity, 5);
        // (an edit run's code is a plugin's unless the command line gives 2: omitted and given are told apart)
        let edit = |words: &[&str]| prepare(&args(words), Path::new("C:/somewhere")).unwrap().options;
        assert!(edit(&["--mode", "edit"]).edit_plugin() && !edit(&["--mode", "edit"]).explicit_identity);
        assert!(!edit(&["--mode", "edit", "--identity", "2"]).edit_plugin() && edit(&["--mode", "edit", "--identity", "2"]).explicit_identity);
        assert!(edit(&["--mode", "edit", "--identity", "4"]).edit_plugin() && edit(&["--mode", "edit", "--identity", "5"]).edit_plugin());
        assert!(!edit(&["--mode", "play", "--identity", "5"]).edit_plugin() && !crate::Options::default().explicit_identity);
        assert!(parse(&["--identity".to_string(), "8".to_string()]).unwrap_err().contains("2 (a game script's, the default), 4 (the command bar's) or 5"));
        let refused = |words: &[&str]| prepare(&args(words), Path::new("C:/somewhere")).err().unwrap_or_default();
        assert!(refused(&["--run-context", "server"]).contains("needs --mode play"));
        assert!(refused(&["--run-context", "server", "--mode", "play", "--player", "Someone"]).contains("a server has none"));
        assert!(refused(&["--run-context", "both", "--mode", "play"]).contains("client, server, edit or loopback"));
        assert!(refused(&["--run-context", "loopback"]).contains("needs --mode play"));
        let pair = prepare(&args(&["--mode", "play", "--run-context", "loopback", "--player", "Someone"]), Path::new("C:/somewhere")).unwrap();
        assert!(pair.options.run_context == RunContext::Loopback && !pair.options.server());
        assert!(pair.options.local_player && pair.options.profile.identity.name() == "Someone");
        let edit = prepare(&args(&["--mount", "ReplicatedStorage/Lib=lib", "--run-context", "edit"]), Path::new("C:/somewhere")).unwrap();
        assert!(edit.options.run_context == RunContext::Edit && !edit.options.server() && !edit.options.local_player);
        let edit_player = prepare(&args(&["--run-context", "edit", "--player", "Someone"]), Path::new("C:/somewhere")).unwrap();
        assert!(edit_player.options.local_player && edit_player.options.profile.identity.name() == "Someone");
        assert!(refused(&["--run-context", "edit", "--mode", "play"]).contains("needs --mode edit"));
    }

    #[test]
    fn content_paths_are_read_from_the_project() {
        let args = |words: &[String]| parse(words).unwrap();
        let base = std::env::temp_dir().join("r-engine-launch-project");
        let (game, repo) = (base.join("game"), base.join("tools").join("r-engine"));
        let text = |path: &Path| path.to_string_lossy().into_owned();
        let project = |words: &[String]| prepare(&args(words), &repo).unwrap().options.project;
        let named = [String::from("--project"), text(&game), "--mount".into(), "ReplicatedStorage/Lib=lib".into()];
        assert_eq!(project(&named), Some(std::path::absolute(&game).unwrap()), "the project named");
        assert_eq!(project(&[]), std::env::current_dir().ok(), "no roots and no mounts: here");
        let roots = format!("{};{}", text(&game.join("shared")), text(&base.join("other").join("src")));
        assert_eq!(project(&["--roots".into(), roots]), Some(std::path::absolute(&game).unwrap()), "the first root's folder");
        assert_eq!(project(&["--mount".into(), "ReplicatedStorage/Lib=lib".into()]), std::env::current_dir().ok(), "mounts alone: here");
    }

    /// `--rojo <file>`: the project file's tree, read into the mounts the roots' place takes, ahead of the command line's
    /// own; no roots (nor an implicit project); the project's folder is the run's (unless `--project` names one) and the
    /// place's root (r-interface.json's place id for it). Refused: with `--roots`, `--rojo-at` alone, a file that isn't there.
    #[test]
    fn a_rojo_project_file_is_the_runs_project() {
        let base = std::env::temp_dir().join(format!("r-engine-launch-rojo-{}", std::process::id()));
        let game = base.join("game");
        std::fs::create_dir_all(game.join("src").join("shared")).unwrap();
        std::fs::write(game.join("default.project.json"), r#"{"name":"g","tree":{"$className":"DataModel","ReplicatedStorage":{"Shared":{"$path":"src/shared"},"Gone":{"$path":"gone"}}}}"#).unwrap();
        std::fs::write(base.join("r-interface.json"), r#"{"placeIds":{"game":42}}"#).unwrap();
        let words = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let file = game.join("default.project.json").to_string_lossy().into_owned();
        let prepare_words = |list: &[&str]| prepare(&parse(&split_equals(&words(list))).unwrap(), Path::new("C:/somewhere"));
        for spelled in [&["--rojo", &file, "--mount", "Workspace/X=x"][..], &[&format!("--rojo={file}"), "--mount", "Workspace/X=x"]] {
            let prepared = prepare_words(spelled).unwrap();
            assert!(prepared.roots.is_empty(), "no roots and no implicit project");
            let tree = prepared.rojo.as_ref().unwrap();
            assert_eq!(tree.mounts.len(), 1);
            assert_eq!(tree.mounts[0].segments, ["ReplicatedStorage", "Shared"]);
            assert!(matches!(&tree.mounts[0].target, project::MountTarget::Path(path) if Path::new(path) == game.join("src").join("shared")));
            assert_eq!(tree.missing, ["default.project.json maps ReplicatedStorage.Gone to gone, which doesn't exist"]);
            assert_eq!(prepared.mounts.len(), 1, "the command line's mounts, after the tree");
            assert_eq!(prepared.options.project.as_deref(), Some(game.as_path()), "the project file's folder");
            assert_eq!(prepared.place_roots(), [tree.folder()]);
            if std::env::var_os("R_INTERFACE_PLACE_ID").is_none() {
                assert_eq!(prepared.options.profile.game.place_id(), 42.0, "the place's root is the project file's folder");
            }
        }
        let named = prepare_words(&["--rojo", &file, "--project", &base.to_string_lossy()]).unwrap();
        assert_eq!(named.options.project.as_deref(), Some(std::path::absolute(&base).unwrap().as_path()), "--project names another folder");
        let refused = |list: &[&str]| prepare_words(list).err().unwrap_or_default();
        assert!(refused(&["--rojo", &file, "--roots", &game.to_string_lossy()]).contains("--rojo and --roots"));
        assert!(refused(&["--rojo-at", "ServerStorage/Game"]).contains("needs --rojo"));
        assert!(refused(&["--rojo", &game.join("none.project.json").to_string_lossy()]).contains("no such file"));
        // (an empty --roots is no roots: the two go together)
        assert!(prepare_words(&["--rojo", &file, "--roots", ""]).is_ok());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn key_equals_value_is_two_arguments() {
        let argv: Vec<String> = ["--place-id=-5", "--mount=ReplicatedStorage/Lib=lib", "--verbose", "x=y", "--=z"].iter().map(|s| s.to_string()).collect();
        assert_eq!(split_equals(&argv), ["--place-id", "-5", "--mount", "ReplicatedStorage/Lib=lib", "--verbose", "x=y", "--=z"]);
        let args = parse(&split_equals(&argv)).unwrap();
        assert_eq!(args.place_id, Some(-5.0));
        assert_eq!(args.mounts[0].segments, ["ReplicatedStorage", "Lib"]);
    }

    /// R_ENGINE_CLIENT_PROFILE reaches a service and its key with its files absolute from the client's folder (a service runs in
    /// its state dir), its presets and inline JSON as they are; two clients whose relative file names name other files get
    /// other services
    #[test]
    fn the_default_client_profile_reaches_a_service_with_its_files_absolute() {
        if std::env::var_os("R_ENGINE_LAUNCH_PROFILE_CHILD").is_none() {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child.args(["--exact", "launch::tests::the_default_client_profile_reaches_a_service_with_its_files_absolute", "--nocapture"]);
            child.env("R_ENGINE_LAUNCH_PROFILE_CHILD", "1").env(crate::client_profile::ENV, "phone;mine.json");
            let output = child.output().unwrap();
            assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
            return;
        }
        let expected = format!("phone;{}", absolute("mine.json"));
        let forwarded = path_variables().into_iter().find(|(name, _)| *name == crate::client_profile::ENV).map(|(_, value)| value.to_string_lossy().into_owned());
        assert_eq!(forwarded.as_deref(), Some(expected.as_str()));
        let environment = worker_environment();
        let keyed = environment.iter().find(|(name, _)| environment_name(name.clone()) == environment_name(crate::client_profile::ENV.into()));
        assert_eq!(keyed.map(|(_, value)| value.to_string_lossy().into_owned()), Some(expected));
    }

    /// The command line's layers go over the environment's, its flags over its layers, and a flag that disagrees with a
    /// --client-profile layer is refused; the project fills only what stays unset
    #[test]
    fn profile_layers_and_flags_come_in_one_order() {
        let args = |words: &[&str]| parse(&words.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap();
        let profile = |words: &[&str]| client_profile(&args(words), &[]).map(|(profile, names)| (profile.to_json(), names));
        let (json, names) = profile(&["--client-profile", "phone", "--client-profile", r#"{"device":{"viewport":[100,50]},"identity":{"userId":4}}"#, "--camera", "10x20"]).unwrap();
        // (the environment's shorthands may sit below: this test checks what the command line sets)
        assert_eq!(json["device"]["kind"], "phone");
        assert_eq!(json["device"]["viewport"], serde_json::json!([100.0, 50.0]));
        assert_eq!(json["device"]["camera"], serde_json::json!([10.0, 20.0]));
        assert_eq!(json["identity"]["userId"], 4);
        assert!(!names || std::env::var_os("R_INTERFACE_PLAYER").is_some());
        assert!(profile(&["--client-profile", r#"{"identity":{"name":"A"}}"#]).unwrap().1, "a profile with a name names the player");
        assert_eq!(
            profile(&["--client-profile", r#"{"game":{"placeId":5}}"#, "--place-id", "6"]).unwrap_err(),
            "--place-id 6 and --client-profile (which sets game.placeId to 5) both set game.placeId: pass one"
        );
        assert_eq!(
            profile(&["--client-profile", r#"{"device":{"viewport":"100x50"}}"#, "--viewport", "200x50"]).unwrap_err(),
            "--viewport 200x50 and --client-profile (which sets device.viewport to \"100x50\") both set device.viewport: pass one"
        );
        assert!(profile(&["--client-profile", r#"{"device":{"viewport":"100x50"}}"#, "--viewport", "100x50"]).is_ok(), "the same size in two spellings agrees");
        assert_eq!(profile(&["--device", "tablet"]).unwrap_err(), "--device must be desktop, touch, gamepad or phone, not tablet");
    }

    /// A library host never calls `init_binary`, so even an empty repo is not standalone and its cache is relative
    #[test]
    fn an_empty_host_repo_keeps_checkout_defaults() {
        // Either override wins over the host default checked below, so a caller that sets one would fail this test.
        // Rerun it in a child without them rather than removing them here, which would change the other tests' environment.
        let overrides = ["R_INTERFACE_STATE_DIR", "R_INTERFACE_CACHE_DIR"];
        if overrides.iter().any(|name| std::env::var_os(name).is_some()) {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child.args(["--exact", "launch::tests::an_empty_host_repo_keeps_checkout_defaults", "--nocapture"]);
            for name in overrides {
                child.env_remove(name);
            }
            let output = child.output().unwrap();
            assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
            return;
        }
        let prepared = prepare(&Args::default(), Path::new("")).unwrap();
        assert!(!crate::is_standalone(&prepared.options.repo));
        assert_eq!(crate::state_dir(&prepared.options.repo), PathBuf::from(".cache"));
    }
}
