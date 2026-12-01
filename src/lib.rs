//! An emulated Roblox engine that runs a game's own Luau outside Roblox: instances with
//! reflection-backed properties and defaults, Roblox's datatypes, deferred signals, a virtual-time
//! scheduler with RunService's frame phases, services, `require` over a Rojo project, the 3D world
//! scripts see (CFrame views, spatial queries, emits and sound plays) and a recorder that writes
//! what a script does to the Workspace as a scene and a playback r-object draws. One [`Engine`] per
//! mounted project, with the game's Luau running in an embedded, patched Luau VM (mlua).
//!
//! State that never runs Luau code lives in [`State`] behind one `RefCell`; operations that run
//! scripts (resuming threads, immediate signal handlers, requires) borrow it only between script
//! calls. Luau-side caches (instance userdata, method functions) live in [`lua::LuaRefs`].
//!
//! A host adds what it needs on top through [`Layer`]s (behaviours, hooks and frame phases
//! installed at Engine.Start) and [`Extension`]s (per-engine state of its own): r-interface
//! adds GUI layout, text measurement, input and the scene export this way. `docs/engine.md` is the
//! contract; docs/api.md the API in brief.

pub mod alloc;
pub mod animation;
pub mod boot_pack;
pub mod boundary;
pub mod census;
pub mod client_profile;
pub mod content_id;
pub mod cost;
pub mod derived;
pub mod dom;
pub mod emulator;
pub mod env_track;
pub mod files;
pub mod gui;
pub mod hostcall;
pub mod images;
pub mod instance;
pub mod launch;
pub mod lua;
#[cfg(feature = "cli")]
pub mod lune_run;
pub mod luau_profile;
pub mod loopback;
pub mod meshes;
mod meshes_collision;
pub mod lune_json;
pub mod microprofile;
pub mod mount;
pub mod output;
pub mod path2d;
pub mod player_scripts;
pub mod profile;
pub mod profiler;
pub mod project;
pub mod record;
pub mod reflection;
pub mod rojo;
pub mod scheduler;
pub mod scripts;
#[cfg(feature = "cli")]
pub mod serve;
pub mod services;
pub mod signal;
pub mod sound_length;
pub mod styles;
pub(crate) mod sort;
pub mod text_measure;
pub mod timing;
pub mod trace;
pub mod value;
pub mod watchdog;
pub mod world;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod dom_migration_tests;
#[cfg(test)]
mod path2d_tests;
#[cfg(test)]
mod scheduler_tests;
#[cfg(test)]
mod advance_tests;
#[cfg(test)]
mod server_tests;
#[cfg(test)]
mod write_price_tests;
#[cfg(test)]
mod engine_function_tests;
#[cfg(test)]
mod client_rules_tests;
#[cfg(test)]
mod service_rules_tests;
#[cfg(test)]
mod engine_thread_tests;
#[cfg(test)]
mod client_profile_script_tests;
#[cfg(test)]
mod request_tests;
#[cfg(test)]
mod loopback_tests;
#[cfg(test)]
mod player_scripts_tests;
#[cfg(test)]
mod loopback_session_tests;
#[cfg(test)]
mod teams_tests;
#[cfg(test)]
mod loading_tests;
#[cfg(test)]
mod script_env_tests;
#[cfg(test)]
mod script_start_tests;
#[cfg(test)]
mod rojo_tests;
#[cfg(test)]
mod place_file_tests;
#[cfg(test)]
mod unemulated_tests;
#[cfg(test)]
mod luau_profile_tests;
#[cfg(test)]
mod profiler_tests;
#[cfg(test)]
mod profiler_prices_tests;
#[cfg(test)]
mod profiler_vm_tests;

use std::{
    any::Any,
    cell::{Cell, OnceCell, RefCell},
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
};

use rustc_hash::FxHashMap;

pub use dom::{Dom, InstanceId};
pub use emulator::Emulator;
pub use lune_roblox;
pub use mlua;
pub use reflection::{ClassId, K, KClass, NameId, Reflection};
pub use value::{Str, Value};

/// The engine's data, compiled in: Studio's ReflectionService dump (`data/reflection.json`,
/// tools/dump-reflection.luau writes it), what a game script's ReflectionService adds to it for a Security filter
/// (`data/reflection-security.json`, tools/reflection-security.mjs writes it) and the Enum.Font faces (`data/font-enums.json`).
pub mod data {
    pub const REFLECTION: &[u8] = include_bytes!("../data/reflection.json");
    pub const REFLECTION_SECURITY: &[u8] = include_bytes!("../data/reflection-security.json");
    pub const FONT_ENUMS: &[u8] = include_bytes!("../data/font-enums.json");
}

/// Engine.Start options (runtime/engine/init.luau DefaultOptions).
#[derive(Clone, Debug)]
pub struct Options {
    /// The rendered area's pixels per point (a host's export and layout read it; scripts never do)
    pub pixel_scale: f64,
    pub clips_descendants_supports_rotation: bool,
    /// "edit" (UI Labs previews) or a running game
    pub mode: String,
    /// Simulate rigid-body contacts during play. A host may override the R_ENGINE_PHYSICS default.
    pub physics: bool,
    /// Force a physics solver whatever the place's `Workspace.NextGenerationPhysicsSolver` says (`--physics-solver`,
    /// default from `R_ENGINE_PHYSICS_SOLVER=legacy|nextgen`); `None` follows the place
    pub physics_solver: Option<PhysicsSolver>,
    /// What a script's use of a member the engine does not emulate does (`--unemulated`, default from
    /// `R_ENGINE_UNEMULATED=report|error`)
    pub unemulated: UnemulatedMode,
    /// Whose side scripts run on: a playing client (the default, with its local player) or a Studio
    /// Play-mode server (`--run-context server`: no local player, the server-only services)
    pub run_context: RunContext,
    /// RunService:IsStudio(): true for a Studio session (the default), false for a live game's
    /// server or client (`--studio false`), whose scripts then take their live branches
    pub studio: bool,
    /// HttpService.HttpEnabled, the place's Allow HTTP Requests setting (`--http-enabled`), over every place setting (a
    /// snapshot's, a project file's or place content's). None keeps the place's, else off.
    pub http_enabled: Option<bool>,
    /// The script identity the harness's own code runs at (`--identity`): 2, a game script's (the default), 4, the command bar's,
    /// or 5, a plugin's, whose capabilities the harness's threads then hold (services/reflection_data.rs IDENTITY_4_CAPS and
    /// PLUGIN_CAPS, scripts.rs HARNESS) with the services Studio keeps for that code (services/studio_view.rs). In a play run 4 and
    /// 5 also put the harness in the DataModel's Studio VM (lua/vms.rs): its own `_G`, `shared` and module copies, the modules it
    /// requires loading at its identity; a script it starts runs as the game's code does.
    pub identity: u8,
    /// Whether the run was given its identity (`--identity` on the command line): in an edit run an explicit 2 is a game script's
    /// (its capabilities, the services a game script gets), where an edit run's code is otherwise a plugin's
    /// ([`Options::edit_plugin`]). False for a host that sets [`Options::identity`] alone: an edit run keeps a plugin's code.
    pub explicit_identity: bool,
    /// `debug.loadmodule` works (`--load-module`), as where Roblox's FFlagEnableLoadModule is on (a Studio whose
    /// ClientAppSettings.json sets it); off, as in a live client and a plain Studio, it raises "debug.loadmodule is not enabled."
    pub load_module: bool,
    /// ServerScriptService.LoadStringEnabled is on, whatever the place holds (`--load-string`): a server's scripts have `loadstring`
    pub load_string: bool,
    /// Native script execution (`--native`): scripts compile to native code with safe environments and the VM's work counters
    /// off (for fast test runs that do not need the work clock's per-instruction pricing)
    pub native: bool,
    pub place_name: String,
    /// The run has a local player (a client's; an edit run's when its command line names one; never a server's). Who it
    /// is, like everything else about the client, is the profile's
    pub local_player: bool,
    /// Everything about the emulated client and its player ([`client_profile`]): the one source of the player's identity,
    /// the device and screen, settings, locale and country, policy, ownership, groups and friends, the game's ids and the
    /// stores' starting contents. Its unset fields keep the engine's own answers.
    pub profile: client_profile::ClientProfile,
    /// A loopback run's other real clients, in roster order (`--client-profile` given a roster: a JSON array of profiles,
    /// [`client_profile::roster`]; `profile` is its first): each is a client of its own linked to the server. Empty in every
    /// other run, and on each side's own options (src/loopback).
    pub roster: Vec<client_profile::ClientProfile>,
    /// The work the clock took in at each reading, kept in order or given back from a run that kept it ([`ClockTapeStart`],
    /// [`scheduler::ClockTape`]): a host's exact replay of a run's clocks. Off by default.
    pub clock_tape: ClockTapeStart,
    pub verbose: bool,
    pub offline: bool,
    /// The host's checkout: its state dir ([`state_dir`]) holds the caches (manifest bundles, Studio
    /// snapshots), and the default project sits beside it (launch.rs). Hosts set their own. After
    /// [`init_binary`], a standalone binary uses this only for explicitly named input data.
    pub repo: PathBuf,
    /// The project's folder, which content naming a relative local path is read from
    /// ([`Options::local_file`]): launch.rs gives `--project`, else the folder holding the first root,
    /// else the current directory. None: the current directory.
    pub project: Option<PathBuf>,
    /// The places whose clients pay more than r-engine's default prices (a Text write's localization lookup, a match place's
    /// geometry writes): cost.rs's list, plus `R_ENGINE_LOCALIZED_PLACES` / `R_ENGINE_MATCH_PLACES` on a command line (launch.rs)
    pub place_prices: cost::PlacePrices,
    /// A sub-frame timing check's probe (`r-engine record --timing-check`, record/run.rs): the in-frame clock runs on this many
    /// times the modelled work (a faster client below 1, a slower one above) and is never frozen (a frozen run's wall clock
    /// stays pinned), so a recording that changes with it hinges on when within a frame a script reads os.clock. None: the
    /// clock as modelled
    pub clock_probe: Option<f64>,
}

/// How an engine's [`scheduler::ClockTape`] starts: off, keeping every reading's work (`Record`), or giving back a run's from
/// before its first frame (`Replay`: its mount's and the frames a host stepped while it opened, for each side of a loopback
/// run; a session's other clients take the client's).
#[derive(Clone, Debug, Default, PartialEq)]
pub enum ClockTapeStart {
    #[default]
    Off,
    Record,
    Replay { client: Vec<f64>, server: Vec<f64> },
}

impl Default for Options {
    fn default() -> Self {
        Self {
            pixel_scale: 1.0,
            clips_descendants_supports_rotation: true,
            mode: "edit".into(),
            physics: crate::env_track::var_os(crate::env_track::Key::R_ENGINE_PHYSICS).is_some_and(|value| value == "1"),
            physics_solver: crate::env_track::var(crate::env_track::Key::R_ENGINE_PHYSICS_SOLVER).and_then(|value| PhysicsSolver::parse(&value)),
            unemulated: crate::env_track::var(crate::env_track::Key::R_ENGINE_UNEMULATED).and_then(|value| UnemulatedMode::parse(&value)).unwrap_or_default(),
            run_context: RunContext::Client,
            studio: true,
            http_enabled: None,
            identity: 2,
            explicit_identity: false,
            load_module: false,
            load_string: false,
            native: false,
            place_name: "Place".into(),
            local_player: true,
            profile: client_profile::ClientProfile::default(),
            roster: Vec::new(),
            clock_tape: ClockTapeStart::Off,
            verbose: false,
            offline: false,
            repo: default_repo(),
            project: None,
            place_prices: cost::PlacePrices::default(),
            clock_probe: None,
        }
    }
}

impl Options {
    pub fn edit_mode(&self) -> bool {
        self.mode == "edit"
    }

    /// Whether an edit run's code is a plugin's (its capabilities and the services a plugin gets): unless the command line gave
    /// `--identity 2` ([`Options::explicit_identity`]), which makes it a game script's. False in a play run.
    pub fn edit_plugin(&self) -> bool {
        self.edit_mode() && !(self.explicit_identity && self.identity == 2)
    }

    pub fn server(&self) -> bool {
        self.run_context == RunContext::Server
    }

    /// The file content `uri` names on disk, by r-object's rules (its r-object-assets uri.rs): `file://<path>`
    /// (`file:///C:/x` too, `%xx` decoded), or text that is no asset id or URI and is a path
    /// (`output/x.mesh`, `C:/x.mesh`, `./x.png`) or a file the project holds. A relative path is the
    /// project's ([`Options::project`]): a game's asset id modules can hold an asset's repo-relative file
    /// until it is uploaded. None for an asset id or any other URI.
    pub fn local_file(&self, uri: &str) -> Option<PathBuf> {
        let text = uri.trim();
        let file_uri = text.get(..7).is_some_and(|head| head.eq_ignore_ascii_case("file://"));
        let path = if file_uri {
            let decoded = percent_decode(&text[7..]);
            let bytes = decoded.as_bytes();
            let path = if bytes.len() > 2 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':' { &decoded[1..] } else { &decoded[..] };
            if path.is_empty() {
                return None;
            }
            PathBuf::from(path)
        } else {
            if text.is_empty() || text.contains("://") || text.bytes().all(|b| b.is_ascii_digit()) || text.to_ascii_lowercase().contains("roblox.com/") {
                return None;
            }
            PathBuf::from(text)
        };
        let path = if path.is_absolute() { path } else { self.project.clone().or_else(|| std::env::current_dir().ok()).unwrap_or_default().join(path) };
        // (one spelling: `C:\x\output\y.mesh`, not `C:\x\output/y.mesh`, in what a failure says)
        let path = std::path::absolute(&path).unwrap_or(path);
        (file_uri || looks_like_path(text) || files::is_file(&path)).then_some(path)
    }
}

/// A drive or UNC path, one starting `./` or `../`, or any holding a separator (r-object-assets'
/// looks_like_path; URIs are told apart before)
fn looks_like_path(text: &str) -> bool {
    let bytes = text.as_bytes();
    let drive = bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && (bytes[2] == b'\\' || bytes[2] == b'/');
    drive || text.starts_with("\\\\") || text.starts_with("./") || text.starts_with(".\\") || text.starts_with("../") || text.starts_with("..\\") || text.contains(['/', '\\'])
}

/// `%xx` escapes decoded (a file URI's), other bytes as they are
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let hex = |byte: u8| (byte as char).to_digit(16);
        if bytes[index] == b'%' && index + 2 < bytes.len()
            && let (Some(high), Some(low)) = (hex(bytes[index + 1]), hex(bytes[index + 2])) {
            out.push((high * 16 + low) as u8);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A script error as a playing client's LogService.MessageOut gets it: the message, then the stack between `Stack Begin`
/// and `Stack End`, a line per frame of the script's own code (`Script '<chunk>', Line <n> - function <name>`, or no
/// function for an anonymous one), each indented four spaces. Measured in a playing client (Studio 0.744,
/// tools/parity/probes/logservice_text.luau): `task.spawn(error, "x")` has no frame between the two. `trace` is the
/// Luau traceback the scheduler took (`<chunk>:<line>[ function <name>]` a line); the engine's own Luau (`r-interface.*`) is
/// Roblox's C++ and has no frame. (r-engine compiles scripts with inlining, so a function inlined into its caller has no frame
/// of its own; Studio's playing client keeps one per call.)
fn client_error_text(message: &str, trace: &str) -> String {
    let mut text = format!("{message}\n    Stack Begin");
    for frame in stack_frames(trace) {
        text.push_str("\n    ");
        text.push_str(&frame);
    }
    text.push_str("\n    Stack End");
    text
}

/// One line for LogService: GetLogHistory's entry at once, and MessageOut's later in the frame ([`scheduler::deliver_log`]),
/// unless MessageOut's handlers are running: a line they log reaches no handler (measured on a client, a server and in Studio's
/// edit session), and in the edit session no history either (0.748: tools/parity/probes/logservice_edit.luau `nested`; a
/// client's history of such a line is not measured, so a play run keeps it, as before).
pub(crate) fn log_line(state: &mut State, kind: &'static str, text: Rc<str>, context: Option<Value>) {
    let delivering = state.sched.delivering_log;
    if matches!(kind, "print" | "info" | "warn" | "error") && !(delivering && state.sched.edit_mode) {
        // (in a run with a host, Context.HostCall's, the run's own Unix clock, the one os.time and DateTime.now read, at the frame's
        // time: a host's speed is then nowhere in what scripts read, and a run is the same for the same replies; else the machine's)
        let timestamp = if crate::hostcall::configured() {
            state.sched.epoch_millis / 1000.0 + state.sched.now
        } else {
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs_f64()
        };
        if state.log_history.len() == LOG_HISTORY_CAP {
            state.log_history.pop_front();
        }
        state.log_history.push_back(LogEntry { kind, text: text.clone(), timestamp });
    }
    if !delivering {
        state.sched.log_queue.push(LogLine { kind, text, context });
    }
}

/// The frames of a Luau traceback (`<chunk>:<line>[ function <name>]` a line) as Roblox's stack text names them, the script's
/// own code only: `Script '<chunk>', Line <n>`, with ` - function <name>` for a named function ([`client_error_text`]).
pub(crate) fn stack_frames(trace: &str) -> Vec<String> {
    let mut frames = Vec::new();
    for line in trace.lines() {
        let (place, function) = match line.split_once(" function ") {
            Some((place, function)) => (place, Some(function)),
            None => (line, None),
        };
        let Some((chunk, number)) = place.rsplit_once(':') else { continue };
        if chunk.starts_with("r-interface.") || chunk.starts_with('[') || number.parse::<u32>().is_err() {
            continue;
        }
        frames.push(match function {
            Some(function) => format!("Script '{chunk}', Line {number} - function {function}"),
            None => format!("Script '{chunk}', Line {number}"),
        });
    }
    frames
}

/// The frames of a Luau traceback formatted for `ScriptContext.Error`'s second argument (`<chunk>, line <n>[ - function <name>]\n`,
/// empty string when there are no script frames: measured in Studio 0.747, tools/parity/probes/logservice_text.luau).
pub(crate) fn script_error_trace(trace: &str) -> String {
    let mut out = String::new();
    for line in trace.lines() {
        let (place, function) = match line.split_once(" function ") {
            Some((place, function)) => (place, Some(function)),
            None => (line, None),
        };
        let Some((chunk, number)) = place.rsplit_once(':') else { continue };
        if chunk.starts_with("r-interface.") || chunk.starts_with('[') || number.parse::<u32>().is_err() {
            continue;
        }
        match function {
            Some(function) => {
                out.push_str(&format!("{chunk}, line {number} - function {function}\n"));
            }
            None => {
                out.push_str(&format!("{chunk}, line {number}\n"));
            }
        }
    }
    out
}

/// An output line LogService.MessageOut has yet to get ([`scheduler::deliver_log`]): its kind (print, info, warn, error), its
/// text (the history's entry's own: one allocation a line, held by both until the delivery), and the converted context a
/// LogService method gave (MessageOut's third argument; a line without one gets an empty table).
pub struct LogLine {
    pub kind: &'static str,
    pub text: Rc<str>,
    pub context: Option<Value>,
}

/// A bounded session history, independent of deferred MessageOut delivery and output spooling.
pub const LOG_HISTORY_CAP: usize = 10_000;

pub struct LogEntry {
    pub kind: &'static str,
    pub text: Rc<str>,
    pub timestamp: f64,
}

/// The rigid-body solver a play run uses ([`Options::physics_solver`]). Roblox selects it with the place's
/// `Workspace.NextGenerationPhysicsSolver`; `Default` means the legacy solver until Roblox makes the new one the default.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhysicsSolver {
    Legacy,
    NextGeneration,
}

impl PhysicsSolver {
    /// `legacy` or `nextgen`
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim() {
            "legacy" => Some(Self::Legacy),
            "nextgen" => Some(Self::NextGeneration),
            _ => None,
        }
    }
}

/// What a script's use of a member the engine does not emulate does ([`Options::unemulated`]). Either way the use is recorded
/// ([`Engine::missing`]): the `missing` Output line (a member's first use; in [`UnemulatedMode::Error`], every use) and the
/// summary's `unemulated` list.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UnemulatedMode {
    /// The member answers its stand-in value, or does nothing, and the script runs on
    #[default]
    Report,
    /// The call raises in the script instead
    Error,
}

impl UnemulatedMode {
    /// `report` or `error`
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim() {
            "report" => Some(Self::Report),
            "error" => Some(Self::Error),
            _ => None,
        }
    }
}

/// The side a run's scripts are on ([`Options::run_context`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RunContext {
    #[default]
    Client,
    Server,
    /// Studio's edit DataModel, which is both sides at once (`--mode edit --run-context edit`): RunService:IsClient and
    /// IsServer are both true, as Roblox's RunService documentation tabulates edit mode (not measured: a headless session
    /// has no edit DataModel), so code that refuses to run off the server runs, as it does for a plugin or the command bar.
    /// Everything else is the client's edit mode
    Edit,
    /// A server and its client in one run (`--run-context loopback`, src/loopback): only a command line and a run's key
    /// name it; each of the pair's engines runs as `Server` or `Client`, so every rule of a side keeps its meaning
    Loopback,
}

impl RunContext {
    pub fn parse(text: &str) -> Result<RunContext, String> {
        match text {
            "client" => Ok(RunContext::Client),
            "server" => Ok(RunContext::Server),
            "edit" => Ok(RunContext::Edit),
            "loopback" => Ok(RunContext::Loopback),
            other => Err(format!("--run-context must be client, server, edit or loopback, not {other}")),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            RunContext::Client => "client",
            RunContext::Server => "server",
            RunContext::Edit => "edit",
            RunContext::Loopback => "loopback",
        }
    }
}

/// Runs before `r-engine serve` exits on its own (its process exit skips the program's own ending: a
/// `--features dhat-heap` build writes its heap profile here)
pub static BEFORE_EXIT: std::sync::OnceLock<fn()> = std::sync::OnceLock::new();

/// The checkout a host runs from: a service's starter's, else the nearest `Cargo.lock` above the
/// executable (trying the unresolved launch path before the resolved executable path), else `.`.
/// This is the lookup library hosts (r-interface and others) were written against. r-engine's own binary does
/// not use it: [`init_binary`] / [`init_binary_exe`] sets its defaults first.
pub fn default_repo() -> PathBuf {
    if let Some(repo) = STARTER_REPO.get() {
        return repo.clone();
    }
    DEFAULT_REPO
        .get_or_init(|| {
            let checkout = std::env::current_exe().ok().and_then(|exe| {
                unresolved_exe(&exe).and_then(|unresolved| checkout_of(&unresolved)).or_else(|| checkout_of(&exe))
            });
            checkout.unwrap_or_else(|| PathBuf::from("."))
        })
        .clone()
}

/// Whether r-engine's binary started outside its own checkout. [`init_binary`] decides this once, for every job
/// of the process. A release binary never switches to host mode for a job: `--repo` only names inputs, so
/// letting it pick the mode would move caches into that folder and give one service different keys per job.
/// A library host never calls [`init_binary`] and always stays in host mode. `repo` is unused; it keeps the
/// signature hosts were written against.
pub fn is_standalone(_repo: &Path) -> bool {
    is_standalone_binary()
}

/// [`is_standalone`] for code with no repo to ask about, such as `r-engine serve` and its client.
pub(crate) fn is_standalone_binary() -> bool {
    STANDALONE_STATE.get().is_some()
}

/// The executable path(s) [`init_binary`] / [`init_binary_exe`] checked when it chose standalone mode,
/// or `None` when not running as a standalone binary.
pub(crate) fn standalone_sources() -> Option<&'static [PathBuf]> {
    STANDALONE_STATE.get().map(|standalone| standalone.sources.as_slice())
}

/// Removes a Windows `\\?\` verbatim prefix (except `\\?\UNC\...`) so paths display and compare cleanly.
pub(crate) fn strip_verbatim(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    match text.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC") => PathBuf::from(rest),
        _ => path,
    }
}

/// Collapses `.` and lexical `Normal + ..` pairs without resolving symlinks or junctions. Any remaining
/// `..` (for example at the start of a relative path) is kept so checkout detection rejects it.
fn normalize_lexical(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else if !matches!(out.components().next_back(), Some(Component::RootDir | Component::Prefix(_))) {
                    out.push(component);
                }
            }
            other => out.push(other),
        }
    }
    out
}

fn clean_path(path: &Path) -> PathBuf {
    if path.as_os_str().is_empty() {
        return PathBuf::new();
    }
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    normalize_lexical(&strip_verbatim(abs))
}

/// The unresolved launch path of `current_exe`, when `argv[0]` (or a `PATH` lookup of a bare `argv[0]`)
/// points to the same underlying executable without resolving intermediate junctions or symlinks.
pub(crate) fn unresolved_exe(current_exe: &Path) -> Option<PathBuf> {
    let arg0 = std::env::args_os().next();
    let path_env = std::env::var_os("PATH");
    unresolved_exe_from(arg0.as_deref(), current_exe, path_env.as_deref())
}

fn unresolved_exe_from(arg0: Option<&std::ffi::OsStr>, current_exe: &Path, path_env: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    let arg0 = Path::new(arg0?);
    if arg0.as_os_str().is_empty() {
        return None;
    }
    let real = std::fs::canonicalize(current_exe).ok()?;
    let matches_current = |candidate: &Path| -> Option<PathBuf> {
        let abs = std::path::absolute(candidate).ok()?;
        let normalized = normalize_lexical(&strip_verbatim(abs));
        if normalized.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
            return None;
        }
        let mut candidates = vec![normalized.clone()];
        #[cfg(windows)]
        {
            let lower = normalized.to_string_lossy().to_ascii_lowercase();
            if !lower.ends_with(".exe") {
                let mut with_exe = normalized.into_os_string();
                with_exe.push(".exe");
                candidates.push(PathBuf::from(with_exe));
            }
        }
        candidates.into_iter().find(|path| std::fs::canonicalize(path).ok().as_ref() == Some(&real))
    };
    let is_bare_name = arg0.components().count() == 1 && !arg0.is_absolute();
    if !is_bare_name {
        return matches_current(arg0);
    }
    let paths = path_env?;
    for dir in std::env::split_paths(paths) {
        let dir = if dir.as_os_str().is_empty() {
            if cfg!(windows) {
                continue;
            }
            PathBuf::from(".")
        } else {
            dir
        };
        if let Some(found) = matches_current(&dir.join(arg0)) {
            return Some(found);
        }
    }
    None
}

/// Candidate executable paths for checkout detection: unresolved launch path first, then `exe`, then
/// `canonicalize(exe)` (deduplicated and lexically normalized).
fn exe_candidates_from(arg0: Option<&std::ffi::OsStr>, exe: &Path, path_env: Option<&std::ffi::OsStr>) -> Vec<PathBuf> {
    let mut sources = Vec::new();
    let mut push_unique = |path: PathBuf| {
        if !path.as_os_str().is_empty() && !sources.iter().any(|existing| existing == &path) {
            sources.push(path);
        }
    };
    if let Some(unresolved) = unresolved_exe_from(arg0, exe, path_env) {
        push_unique(unresolved);
    }
    if !exe.as_os_str().is_empty() {
        push_unique(clean_path(exe));
        if let Ok(real) = std::fs::canonicalize(exe) {
            push_unique(normalize_lexical(&strip_verbatim(real)));
        }
    }
    sources
}

/// Candidate executable paths for checkout detection, unresolved launch path first, then `exe`.
pub(crate) fn exe_candidates(exe: &Path) -> Vec<PathBuf> {
    let arg0 = std::env::args_os().next();
    let path_env = std::env::var_os("PATH");
    exe_candidates_from(arg0.as_deref(), exe, path_env.as_deref())
}

/// Candidate executable paths for a given `--source` / binary path: the normalized path itself first,
/// then its canonical target when it differs (for example `~/.local/bin/r-engine` symlinked to
/// `<checkout>/target/release/r-engine`).
fn source_candidates(source: &Path) -> Vec<PathBuf> {
    if source.as_os_str().is_empty() {
        return Vec::new();
    }
    let mut sources = vec![clean_path(source)];
    if let Ok(real) = std::fs::canonicalize(source) {
        let real = normalize_lexical(&strip_verbatim(real));
        if !sources.iter().any(|existing| existing == &real) {
            sources.push(real);
        }
    }
    sources
}

/// The executable path handed to `r-engine serve --source`: the candidate that matched a checkout (so a
/// junctioned `target` keeps its checkout path and a symlink outside the checkout such as
/// `~/.local/bin/r-engine -> <checkout>/target/release/r-engine` hands over the checkout path), or else the
/// first candidate (unresolved launch path if any, else `exe`).
pub(crate) fn service_source(exe: &Path) -> PathBuf {
    let arg0 = std::env::args_os().next();
    let path_env = std::env::var_os("PATH");
    service_source_from(arg0.as_deref(), exe, path_env.as_deref())
}

fn service_source_from(arg0: Option<&std::ffi::OsStr>, exe: &Path, path_env: Option<&std::ffi::OsStr>) -> PathBuf {
    let candidates = exe_candidates_from(arg0, exe, path_env);
    candidates
        .iter()
        .find(|candidate| r_engine_checkout_of(candidate).is_some())
        .or_else(|| candidates.first())
        .cloned()
        .unwrap_or_else(|| clean_path(exe))
}

/// For r-engine's own binary, not for hosts: picks the binary's defaults before anything reads them, so
/// call it first thing in `main`. A host that never calls it keeps [`default_repo`] and `<repo>/.cache`.
///
/// `source` is the executable, or the starter of a service (`serve --source`). If an r-engine checkout holds
/// it (or its canonical target: a `Cargo.lock` beside a `Cargo.toml` that names this package), that
/// checkout is the default repo. Otherwise r-engine is standalone: the default repo is the empty path and
/// the cache is `state` (`serve --state-dir`) or else the per-user folder. Selecting the mode does not
/// resolve that folder: metadata and other stateless commands need no cache. `--repo` never changes
/// this mode.
///
/// The first call wins: later calls do not change the defaults.
pub fn init_binary(source: &Path, state: Option<PathBuf>) -> Result<(), String> {
    let sources = source_candidates(source);
    init_binary_sources(&sources, state)
}

/// Like [`init_binary`], trying the unresolved launch path (for builds reached through a symlinked or
/// junctioned `target` folder) before `exe`.
pub fn init_binary_exe(exe: &Path, state: Option<PathBuf>) -> Result<(), String> {
    let sources = exe_candidates(exe);
    init_binary_sources(&sources, state)
}

fn init_binary_sources(sources: &[PathBuf], state: Option<PathBuf>) -> Result<(), String> {
    let repo = sources.iter().find_map(|source| r_engine_checkout_of(source)).unwrap_or_default();
    if repo.as_os_str().is_empty() {
        // a service changes its working directory, so a relative `--state-dir` is made absolute here
        let state = match state {
            Some(dir) => Some(std::path::absolute(dir).map_err(|error| error.to_string())?),
            None => None,
        };
        // an explicit directory fills the lock now; without one it stays empty until the first command that needs state
        let pinned_state = match state {
            Some(dir) => std::sync::OnceLock::from(dir),
            None => std::sync::OnceLock::new(),
        };
        let _ = STANDALONE_STATE.set(Standalone { state: pinned_state, sources: sources.to_vec() });
    }
    set_default_repo(repo);
    Ok(())
}

/// The checkout a host's executable belongs to: the nearest ancestor holding a `Cargo.lock`, whatever package it is. r-interface
/// and other hosts call this, so it keeps the lookup they were written against.
pub fn checkout_of(exe: &Path) -> Option<PathBuf> {
    checkout_matching(exe, |dir| dir.join("Cargo.lock").is_file())
}

/// r-engine's own checkout, which also needs r-engine's manifest beside the lockfile: an installed r-engine can sit under any Cargo
/// project, and its defaults and the copies it runs as a service must not take that project for a checkout.
pub(crate) fn r_engine_checkout_of(exe: &Path) -> Option<PathBuf> {
    checkout_matching(exe, is_r_engine_checkout)
}

/// The nearest ancestor of `exe` (not `exe` itself) that `is_checkout` accepts, without a verbatim prefix.
/// Collapses lexical `.` / `Normal + ..` segments first and refuses any remaining `..` so a path like
/// `/w/A/../r-engine-1.2/r-engine` never visits `/w/A` as an ancestor.
fn checkout_matching(exe: &Path, is_checkout: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    let normalized = normalize_lexical(&strip_verbatim(exe.to_path_buf()));
    if normalized.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        return None;
    }
    let dir = normalized.ancestors().skip(1).find(|dir| is_checkout(dir))?;
    Some(strip_verbatim(dir.to_path_buf()))
}

/// Whether `dir` is r-engine's own checkout: a `Cargo.lock` beside a `Cargo.toml` whose package is this crate. A lockfile
/// alone is not enough, since an installed binary can sit under any Cargo project.
fn is_r_engine_checkout(dir: &Path) -> bool {
    if !dir.join("Cargo.lock").is_file() {
        return false;
    }
    let Ok(manifest) = std::fs::read_to_string(dir.join("Cargo.toml")) else { return false };
    package_name(&manifest) == Some(env!("CARGO_PKG_NAME"))
}

/// The `name` in a manifest's `[package]` table. That one key is all that is needed, so the manifest is read line by
/// line instead of through a TOML parser.
fn package_name(manifest: &str) -> Option<&str> {
    let mut in_package = false;
    for line in manifest.lines() {
        let line = line.split('#').next().unwrap_or_default().trim();
        if line.starts_with('[') {
            in_package = line == "[package]";
            continue;
        }
        if !in_package {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else { continue };
        if key.trim() == "name" {
            return unquote(value.trim());
        }
    }
    None
}

/// The text inside a TOML basic (`"..."`) or literal (`'...'`) string.
fn unquote(value: &str) -> Option<&str> {
    let basic = value.strip_prefix('"').and_then(|rest| rest.strip_suffix('"'));
    basic.or_else(|| value.strip_prefix('\'').and_then(|rest| rest.strip_suffix('\'')))
}

/// Sets [`default_repo`] for the rest of this process, even after something read it (a service: its
/// starter's checkout). Only the first call counts.
pub fn set_default_repo(repo: PathBuf) {
    let _ = STARTER_REPO.set(repo);
}

/// What [`set_default_repo`] set, which [`default_repo`] returns before it looks for a checkout.
static STARTER_REPO: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
/// The checkout [`default_repo`] found above the executable, looked up once.
static DEFAULT_REPO: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
struct Standalone {
    state: std::sync::OnceLock<PathBuf>,
    sources: Vec<PathBuf>,
}

/// Set only by [`init_binary`] / [`init_binary_exe`], and only for a standalone r-engine. The inner lock holds
/// `serve --state-dir`, or the first successful cache lookup when a command needs state. Every later job
/// shares it, even after the service changes its environment and working directory. `--help` needs no cache at all.
static STANDALONE_STATE: std::sync::OnceLock<Standalone> = std::sync::OnceLock::new();

/// The state dir: R_INTERFACE_STATE_DIR, else R_INTERFACE_CACHE_DIR, else `<repo>/.cache` for a host's checkout,
/// or, for every job of a standalone r-engine ([`init_binary`]), the per-user `r-engine` cache. Caches
/// live here, so a checkout can be used without writing into it. (The variables keep the names they
/// have in r-interface, which shares this engine's caches.)
pub fn state_dir(repo: &Path) -> PathBuf {
    // Every command that reaches this has already called `try_state_dir` and reported its error, so this cannot fail
    try_state_dir(repo).expect("the state dir was resolved when the command started")
}

/// [`state_dir`] with an ordinary error when a standalone process has no per-user cache folder.
/// Hosts always have `<repo>/.cache` as their fallback.
pub(crate) fn try_state_dir(repo: &Path) -> Result<PathBuf, String> {
    match STANDALONE_STATE.get() {
        // `repo` only names inputs here, so it never provides the cache
        Some(standalone) => resolve_standalone_state(&standalone.state, std::env::consts::OS, |name| std::env::var_os(name)),
        // a host, or a binary in its checkout
        None => Ok(state_override(|name| std::env::var_os(name)).unwrap_or_else(|| repo.join(".cache"))),
    }
}

/// The standalone state dir held in `state`, looked up from the environment `var` reads on the first call and kept after.
///
/// A service normalizes its environment (relative paths become absolute) and moves into its state dir. Looking the
/// folder up again after that could pick another one, for example a relative `XDG_CACHE_HOME` that was ignored before,
/// so the first successful answer is pinned. A failed lookup pins nothing: a stateless command still needs no cache.
fn resolve_standalone_state(state: &std::sync::OnceLock<PathBuf>, os: &str, var: impl Fn(&str) -> Option<std::ffi::OsString>) -> Result<PathBuf, String> {
    if let Some(pinned) = state.get() {
        return Ok(pinned.clone());
    }
    let looked_up = standalone_state_dir(os, var)?;
    // absolute now, because the service changes its working directory later
    let absolute = std::path::absolute(looked_up).map_err(|error| error.to_string())?;
    Ok(state.get_or_init(|| absolute).clone())
}

/// Resolves a standalone process's state folder now, so that a missing cache is reported before the command has written
/// anything (profilers, child passes and harness files all write ahead of the first `state_dir` call). A host has
/// nothing to resolve: its `<repo>/.cache` fallback always exists.
pub(crate) fn require_standalone_state(repo: &Path) -> Result<(), String> {
    if is_standalone_binary() {
        try_state_dir(repo)?;
    }
    Ok(())
}

/// Where an output that no flag named goes: `relative` under state for a standalone binary (which must not write into
/// whatever folder it was started in), else `relative` from the current folder as hosts always had it. Call it only
/// after [`require_standalone_state`] succeeded.
pub(crate) fn default_output_path(relative: impl AsRef<Path>) -> PathBuf {
    if is_standalone_binary() { state_dir(&default_repo()).join(relative) } else { relative.as_ref().to_path_buf() }
}

/// A path the environment `var` reads gives for `name`. An unset or empty variable counts as not set.
fn env_path(var: &impl Fn(&str) -> Option<std::ffi::OsString>, name: &str) -> Option<PathBuf> {
    var(name).filter(|value| !value.is_empty()).map(PathBuf::from)
}

/// The environment variables that name the state dir, the first one set winning.
const STATE_VARIABLES: [&str; 2] = ["R_INTERFACE_STATE_DIR", "R_INTERFACE_CACHE_DIR"];

/// The cache folder the user chose: R_INTERFACE_STATE_DIR, else R_INTERFACE_CACHE_DIR.
fn state_override(var: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
    STATE_VARIABLES.iter().find_map(|name| env_path(&var, name))
}

/// The standalone cache for `os` and the environment `var` reads, so tests can try every platform
/// without touching the real per-user folders. A job's input repo never chooses its cache.
fn standalone_state_dir(os: &str, var: impl Fn(&str) -> Option<std::ffi::OsString>) -> Result<PathBuf, String> {
    if let Some(dir) = state_override(&var) {
        return Ok(dir);
    }
    per_user_cache_dir(os, |name| env_path(&var, name))
        .map(|dir| dir.join("r-engine"))
        .ok_or_else(|| "cannot find a per-user cache folder; set R_INTERFACE_STATE_DIR to a writable folder".into())
}

/// The folder the platform keeps a user's caches in: `%LOCALAPPDATA%` on Windows, `~/Library/Caches` on
/// macOS, else `$XDG_CACHE_HOME` or `~/.cache`. None when the environment does not give an absolute one.
fn per_user_cache_dir(os: &str, value: impl Fn(&str) -> Option<PathBuf>) -> Option<PathBuf> {
    let home = || value("HOME");
    let cache = match os {
        "windows" => value("LOCALAPPDATA"),
        "macos" => home().map(|home| home.join("Library/Caches")),
        // the XDG specification says to ignore a relative XDG_CACHE_HOME
        _ => value("XDG_CACHE_HOME").filter(|dir| dir.is_absolute()).or_else(|| home().map(|home| home.join(".cache"))),
    };
    cache.filter(|dir| dir.is_absolute())
}

/// `relative` in the state dir, else the checkout's own `.cache` copy when only that one exists
/// (read-only data: Studio snapshots).
pub fn shared_state_path(repo: &Path, relative: &str) -> PathBuf {
    let own = state_dir(repo).join(relative);
    files::note(&own);
    // a standalone run has no checkout `.cache` to fall back to
    if is_standalone(repo) {
        return own;
    }
    files::note(&repo.join(".cache").join(relative));
    if own.exists() {
        return own;
    }
    let fallback = repo.join(".cache").join(relative);
    if fallback.exists() { fallback } else { own }
}

/// An error a script sees as a string. `level` 1 prefixes the position of the script line that
/// called the engine (Luau `error(msg, 2)` from an engine function); 0 adds no position.
#[derive(Clone, Debug, PartialEq)]
pub struct ScriptError {
    pub message: String,
    pub level: u8,
}

impl ScriptError {
    pub fn at_caller(message: impl Into<String>) -> Self {
        Self { message: message.into(), level: 1 }
    }

    pub fn plain(message: impl Into<String>) -> Self {
        Self { message: message.into(), level: 0 }
    }
}

pub type ScriptResult<T> = Result<T, ScriptError>;

/// Well-known instances of the DataModel.
#[derive(Clone, Copy, Debug)]
pub struct World {
    pub game: InstanceId,
    pub workspace: InstanceId,
    pub camera: InstanceId,
    pub local_player: Option<InstanceId>,
}

/// Engine state that never runs Luau code.
pub struct State {
    pub dom: Dom,
    pub signals: signal::Signals,
    pub sched: scheduler::Scheduler,
    pub output: output::Output,
    pub log_history: std::collections::VecDeque<LogEntry>,
    pub project: project::ProjectState,
    /// Engine-wide instance signals by (instance, event) are in the dom; these are services'
    pub collection: services::CollectionState,
    /// What a session holds from the start and is not made yet (services/starting.rs)
    pub starting: services::starting::Starting,
    /// Roblox's top bar on a playing client that has one (services/mod.rs TopBar)
    pub topbar: services::TopBar,
    /// A client's core GUI switches (services/mod.rs CoreGuiSwitches)
    pub core_gui: services::CoreGuiSwitches,
    /// ContextActionService's bindings (services/context_actions.rs)
    pub context_actions: services::context_actions::Actions,
    /// Rigid assemblies: the joint index and pending joint work (world::joints)
    pub joints: world::joints::Joints,
    /// Free fall: the unanchored parts in the Workspace and their velocities (world::gravity)
    pub gravity: world::gravity::Gravity,
    pub(crate) ownership: world::ownership::Ownership,
    pub(crate) physics: Option<Box<world::physics::Physics>>,
    pub(crate) mesh_collision: Option<Box<meshes_collision::Meshes>>,
    /// What cameras hold beyond their properties: SetRoll's rolls (world::camera)
    pub cameras: world::camera::Cameras,
    /// The Humanoids' state machines and walks (world::humanoid)
    pub humanoids: world::humanoid::Humanoids,
    /// Sounds' loads and playback (world/sound.rs)
    pub sounds: world::sound::Sounds,
    /// The Terrain's voxels (world::terrain)
    pub terrain: world::terrain::Voxels,
    /// The spatial queries' indexes: each world's parts in a grid of its own (world::broadphase)
    pub spatial: world::broadphase::Spatial,
    /// Each LocalizationTable's entries as its contents last held them, and what each Translator reads (services/localization.rs)
    pub localization: services::localization::Localization,
    /// A loopback run's server: what changed this frame in the replicated containers, with its remote messages in their
    /// places (loopback/replicate.rs; None in every other engine)
    pub loopback_log: Option<Vec<loopback::replicate::Change>>,
    /// A physics move is being stored (instance::raw_set_unsignalled): its property hooks see it as one
    pub quiet_write: bool,
    /// The style pass is telling the property hooks of a styled value it changed (styles/resolve.rs): no script wrote the property,
    /// whose own value is as it was (a layer redraws it; loopback's server and the recorder tell it from a write)
    pub styled_write: bool,
    /// With [`State::styled_write`]: the class of the pseudo-instance (styles::pseudo) whose value the pass changed, the property
    /// hooks given the instance it belongs to and the pseudo-instance's property (`Parent` where the pseudo-instance was made or went)
    pub styled_pseudo: Option<ClassId>,
    /// Number of instances that have ever created an AncestryChanged signal (instance::event_signal)
    pub ancestry_signals: u32,
    /// The scripts a running game starts and stops (scripts.rs)
    pub scripts: scripts::Scripts,
    /// What the engine keeps of styles beside the style instances' own values: their lists' order (styles/mod.rs)
    pub(crate) styles: styles::Styles,
}

/// Inline open-addressed dispatch table for built-in property hooks that watch fixed `NameId`s (power of two).
const NAMED_PROPERTY_SLOTS: usize = 128;
const NAMED_PROPERTY_MASK: usize = NAMED_PROPERTY_SLOTS - 1;
const EMPTY_PROPERTY_NAME: u32 = u32::MAX;

type PropertyHook = Box<dyn Fn(&mut State, InstanceId, NameId)>;
type AttributeHook = Box<dyn Fn(&mut State, InstanceId, &str)>;
type ChildAddedHook = Box<dyn Fn(&mut State, &Hooks, InstanceId, Option<InstanceId>, InstanceId)>;
type ParentHook = Box<dyn Fn(&mut State, InstanceId, Option<InstanceId>, Option<InstanceId>)>;
type InstanceHook = Box<dyn Fn(&mut State, InstanceId)>;
type WorldEventHook = Box<dyn Fn(&mut State, &world::WorldEvent)>;

/// Rust-side hooks (the Luau runtime's InstanceModule.Hooks that engine subsystems install).
pub struct Hooks {
    /// Built-in hooks watching fixed property names (registered via [`Self::add_property_hook_for`]),
    /// dispatched in registration order before [`Self::property_changed`].
    property_named: Vec<PropertyHook>,
    property_keys: [u32; NAMED_PROPERTY_SLOTS],
    property_masks: [u32; NAMED_PROPERTY_SLOTS],
    property_used: u8,
    /// Bit(s) in `property_masks` belonging to hooks that only run while `state.styles.any_live() && !state.styled_write`.
    styles_live_bit: u32,
    /// Bit(s) in `property_masks` belonging to hooks that are no-ops while `state.gravity.stepping`.
    gravity_stepping_bit: u32,
    /// Bit(s) in `property_masks` belonging to hooks that are no-ops while `state.cameras.stepping || state.cameras.tweens.is_empty()`.
    camera_tween_bit: u32,
    /// Bit(s) in `property_masks` belonging to hooks that are no-ops while `state.physics.is_none()`.
    physics_present_bit: u32,
    /// Bit(s) in `property_masks` belonging to hooks that are no-ops on `cframe_name` while `state.quiet_write`.
    quiet_cframe_bit: u32,
    cframe_name: NameId,
    /// A property of an instance changed (layout invalidation; after signals are queued)
    pub property_changed: Vec<PropertyHook>,
    /// A write (instance::raw_set) stored the value the property already held: no Changed fires and
    /// `property_changed` does not run (the recorder keeps a run's writes to Lighting, whose values
    /// before the run stand in for a place's it does not have)
    pub property_unchanged: Vec<PropertyHook>,
    /// A script's SetAttribute changed an attribute (set, changed or removed): (instance, attribute name)
    pub attribute_changed: Vec<AttributeHook>,
    /// Fired after an instance is attached to `new_parent` and `DescendantAdded` is queued, right before `ChildAdded`
    /// (used by Players so team assignment and `PlayerAdded` precede `ChildAdded`, matching Roblox): (instance, old parent, new parent)
    pub before_child_added: Vec<ChildAddedHook>,
    /// An instance's parent changed: (instance, old parent, new parent)
    pub hierarchy_changed: Vec<ParentHook>,
    /// An unreachable instance is about to be freed (lua::raw::collect): its id becomes stale
    /// and its slot index is reused, so caches keyed by id or slot index drop it here
    pub instance_freed: Vec<InstanceHook>,
    /// Derived property views (engine::derived)
    pub derived: derived::DerivedViews,
    /// What the 3D world did that no property records (ParticleEmitter:Emit / Clear, Trail:Clear,
    /// Sound plays and stops), reported by engine::world after the call (engine::record observes it)
    pub world_events: Vec<WorldEventHook>,
}

impl Default for Hooks {
    fn default() -> Self {
        Hooks {
            property_named: Vec::new(),
            property_keys: [EMPTY_PROPERTY_NAME; NAMED_PROPERTY_SLOTS],
            property_masks: [0; NAMED_PROPERTY_SLOTS],
            property_used: 0,
            styles_live_bit: 0,
            gravity_stepping_bit: 0,
            camera_tween_bit: 0,
            physics_present_bit: 0,
            quiet_cframe_bit: 0,
            cframe_name: EMPTY_PROPERTY_NAME,
            property_changed: Vec::new(),
            property_unchanged: Vec::new(),
            attribute_changed: Vec::new(),
            before_child_added: Vec::new(),
            hierarchy_changed: Vec::new(),
            instance_freed: Vec::new(),
            derived: Default::default(),
            world_events: Vec::new(),
        }
    }
}

impl Hooks {
    /// Registers a `property_changed` hook that only reacts to `names`. When no unkeyed hook has been
    /// pushed yet and table capacity allows, stores it in the inline `NameId -> mask` dispatch table so
    /// writes to unrelated properties make zero indirect calls; otherwise falls back to `property_changed`
    /// to preserve exact registration order.
    #[allow(clippy::type_complexity)]
    pub(crate) fn add_property_hook_for(&mut self, names: &[NameId], hook: Box<dyn Fn(&mut State, InstanceId, NameId)>) {
        if !self.property_changed.is_empty() || self.property_named.len() >= 32 || names.contains(&EMPTY_PROPERTY_NAME) {
            self.property_changed.push(hook);
            return;
        }
        // Check worst-case load factor before mutating the table (keep <= 75% full for O(1) probes).
        if usize::from(self.property_used) + names.len() > (NAMED_PROPERTY_SLOTS * 3) / 4 {
            self.property_changed.push(hook);
            return;
        }
        let bit = 1u32 << self.property_named.len();
        self.property_named.push(hook);
        for &name in names {
            let mut slot = (name.wrapping_mul(0x9e37_79b1) >> 25) as usize;
            loop {
                let held = self.property_keys[slot];
                if held == name {
                    self.property_masks[slot] |= bit;
                    break;
                }
                if held == EMPTY_PROPERTY_NAME {
                    self.property_keys[slot] = name;
                    self.property_masks[slot] = bit;
                    self.property_used += 1;
                    break;
                }
                slot = (slot + 1) & NAMED_PROPERTY_MASK;
            }
        }
    }

    #[inline]
    fn property_mask_for(&self, name: NameId) -> u32 {
        let mut slot = (name.wrapping_mul(0x9e37_79b1) >> 25) as usize;
        loop {
            let held = self.property_keys[slot];
            if held == name {
                return self.property_masks[slot];
            }
            if held == EMPTY_PROPERTY_NAME {
                return 0;
            }
            slot = (slot + 1) & NAMED_PROPERTY_MASK;
        }
    }

    /// Registers a keyed property hook that is skipped inline unless `state.styles.any_live() && !state.styled_write`.
    #[allow(clippy::type_complexity)]
    pub(crate) fn add_styles_live_property_hook(&mut self, names: &[NameId], hook: Box<dyn Fn(&mut State, InstanceId, NameId)>) {
        let before = self.property_named.len();
        self.add_property_hook_for(names, hook);
        if self.property_named.len() > before {
            self.styles_live_bit |= 1u32 << before;
        }
    }

    /// Registers a keyed property hook that is skipped inline while `state.gravity.stepping`.
    #[allow(clippy::type_complexity)]
    pub(crate) fn add_gravity_stepping_property_hook(&mut self, names: &[NameId], hook: Box<dyn Fn(&mut State, InstanceId, NameId)>) {
        let before = self.property_named.len();
        self.add_property_hook_for(names, hook);
        if self.property_named.len() > before {
            self.gravity_stepping_bit |= 1u32 << before;
        }
    }

    /// Registers a keyed property hook that is skipped inline while `state.cameras.stepping || state.cameras.tweens.is_empty()`.
    #[allow(clippy::type_complexity)]
    pub(crate) fn add_camera_tween_property_hook(&mut self, names: &[NameId], hook: Box<dyn Fn(&mut State, InstanceId, NameId)>) {
        let before = self.property_named.len();
        self.add_property_hook_for(names, hook);
        if self.property_named.len() > before {
            self.camera_tween_bit |= 1u32 << before;
        }
    }

    #[inline]
    pub(crate) fn named_property_hook_count(&self) -> usize {
        self.property_named.len()
    }

    /// Marks keyed property hooks registered at `from..` as no-ops while `state.physics.is_none()`.
    pub(crate) fn mark_physics_present_hooks_from(&mut self, from: usize) {
        for index in from..self.property_named.len() {
            self.physics_present_bit |= 1u32 << index;
        }
    }

    /// Marks keyed property hooks registered at `from..` as no-ops on `cframe_name` while `state.quiet_write`.
    pub(crate) fn mark_quiet_cframe_hooks_from(&mut self, from: usize, cframe_name: NameId) {
        self.cframe_name = cframe_name;
        for index in from..self.property_named.len() {
            self.quiet_cframe_bit |= 1u32 << index;
        }
    }

    #[inline]
    pub(crate) fn styled_write_mask(&self, name: NameId) -> u32 {
        self.property_mask_for(name) & !self.styles_live_bit
    }

    #[inline]
    pub(crate) fn has_unkeyed_property_hooks(&self) -> bool {
        !self.property_changed.is_empty()
    }

    #[inline]
    fn active_property_mask(&self, state: &State, name: NameId) -> u32 {
        let mut mask = self.property_mask_for(name);
        if mask != 0 {
            if !state.styles.any_live() || state.styled_write {
                mask &= !self.styles_live_bit;
            }
            if state.gravity.is_stepping() {
                mask &= !self.gravity_stepping_bit;
            }
            if !state.cameras.has_active_tweens() {
                mask &= !self.camera_tween_bit;
            }
            if state.physics.is_none() {
                mask &= !self.physics_present_bit;
            }
            if state.quiet_write && name == self.cframe_name {
                mask &= !self.quiet_cframe_bit;
            }
        }
        mask
    }

    #[inline]
    pub(crate) fn has_active_property_hooks(&self, state: &State, name: NameId) -> bool {
        !self.property_changed.is_empty() || self.active_property_mask(state, name) != 0
    }

    #[inline]
    pub(crate) fn run_property_changed(&self, state: &mut State, id: InstanceId, name: NameId) {
        let mut mask = self.active_property_mask(state, name);
        while mask != 0 {
            let index = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            (self.property_named[index])(state, id, name);
        }
        for hook in &self.property_changed {
            hook(state, id, name);
        }
    }
}

/// What a host adds to every engine it starts (r-interface: GUI layout, TextService's text
/// measurement, input). [`lua::start`] installs each layer once the core's behaviours, derived
/// views and world are in and before the DataModel is built, so a layer registers behaviours
/// ([`Engine::behaviors`]), property / hierarchy hooks ([`Engine::hooks`]) and frame phases
/// (`state.sched.add_hook`) exactly as the core does, and may keep its state in an
/// [`Extension`]. A frame hook added with `add_hook` makes every frame of a `Context.Advance` wait
/// step, so one that can say when it has nothing to do is added with `add_idle_hook` instead.
pub trait Layer {
    fn install(&self, engine: &Rc<Engine>);
}

/// Per-engine state a layer keeps ([`Engine::extension_or_insert_with`]), one value per type.
pub trait Extension: Any {
    /// [`Engine::teardown`]: drop whatever refers back to the engine (closures, Lua values, its
    /// `Rc`), as the engine's own parts are dropped there
    fn teardown(&self) {}
}

/// How many extension types one engine holds.
const EXTENSIONS: usize = 8;

pub struct Engine {
    pub reflection: Arc<Reflection>,
    pub options: Options,
    pub state: RefCell<State>,
    pub lua: RefCell<lua::LuaRefs>,
    pub behaviors: RefCell<services::Behaviors>,
    pub hooks: RefCell<Hooks>,
    /// ModuleScript records (require caching / cycles)
    pub modules: RefCell<lua::modules::ModuleRecords>,
    /// The host's layers, installed by Engine.Start in this order
    layers: Vec<Rc<dyn Layer>>,
    /// The GUI's layout, its LayerCollectors' order and who measures its text (gui/mod.rs)
    pub gui: gui::Gui,
    /// The host's per-engine state, by type (set once, dropped by [`Engine::teardown`]'s turn)
    extensions: [OnceCell<Box<dyn Extension>>; EXTENSIONS],
    /// Where manifest bundles come from (project::model_assets); the asset worker unless set
    #[cfg(feature = "bundles")]
    bundles: RefCell<Option<Box<dyn project::model_assets::BundleSource>>>,
    member_cache: RefCell<FxHashMap<(ClassId, NameId), instance::Member>>,
    world: Cell<Option<World>>,
    /// A loopback run's side: its endpoint (src/loopback)
    pub(crate) loopback: RefCell<Option<Rc<loopback::Endpoint>>>,
    /// A loopback run's client: the server it is linked to, stepped with it ([`loopback::step_pair`])
    pub(crate) peer: RefCell<Option<Box<loopback::Link>>>,
    /// PhysicsService's collision-group registry (replicated in loopback runs)
    pub(crate) physics: OnceCell<Rc<services::physics::Groups>>,
    /// The client profile as the run has it now: [`Options::profile`], with what a harness changed since
    /// (Context.SetClientProfile, which changes only what is read at call time)
    profile: RefCell<Rc<client_profile::ClientProfile>>,
    /// The players a harness let in with a client profile of their own (Context.Join), by UserId: their answers
    /// ([`Engine::profile_of`])
    joined_profiles: RefCell<Vec<(f64, Rc<client_profile::ClientProfile>)>>,
    /// The DataModel's services made for Studio's own code (`--identity 4` or `5`) that a game script does not see, and whether there
    /// are any (services/studio_view.rs)
    pub(crate) studio_services: RefCell<Vec<InstanceId>>,
    pub(crate) studio_made: Cell<bool>,
    /// Whether this DataModel has created any VM other than the game's (Studio or Actor; lua/vms.rs split)
    pub(crate) split_vms: Cell<bool>,
    /// Whether this DataModel has a Studio VM (lua/vms.rs)
    pub(crate) has_studio_vm: Cell<bool>,
    /// Whether this DataModel has any Actor VM (lua/vms.rs)
    pub(crate) has_actor_vm: Cell<bool>,
    /// Whether any parallel work waits in `modules.parallel.pending` (lua/actors.rs)
    pub(crate) has_parallel_pending: Cell<bool>,
    /// Roblox's default player scripts this run's server put in (player_scripts.rs): the default Animate's code comes from them
    pub(crate) player_animate: RefCell<Option<Arc<player_scripts::Defaults>>>,
    /// This run's server put Roblox's default RbxCharacterSounds in (player_scripts.rs): its clients' character sounds are r-engine's
    /// own (world/character_sounds.rs), which count it as Roblox's and not the place's
    pub(crate) default_sounds: Cell<bool>,
    /// Raw pointer to the game VM's shared script-environment metatable (lua/modules.rs env_meta), so VM checks
    /// on game threads skip looking up `r-engine.vm` even when Actor VMs exist
    pub(crate) game_env_meta: Cell<*const std::ffi::c_void>,
}

impl Engine {
    /// Creates the engine state (no DataModel yet: see `lua::start`), with no layers.
    pub fn new(options: Options) -> Result<Rc<Engine>, String> {
        Self::with_layers(options, Vec::new())
    }

    /// Creates the engine state with the host's `layers` (installed by `lua::start`).
    pub fn with_layers(options: Options, layers: Vec<Rc<dyn Layer>>) -> Result<Rc<Engine>, String> {
        // an engine made without `launch::prepare` still reports a missing standalone cache
        try_state_dir(&options.repo)?;
        let reflection = Reflection::shared()?;
        let mut output = output::Output::default();
        output.verbose = options.verbose;
        let sched = scheduler::Scheduler::new(&options);
        let profile = RefCell::new(Rc::new(options.profile.clone()));
        Ok(Rc::new(Engine {
            profile,
            joined_profiles: RefCell::new(Vec::new()),
            reflection,
            state: RefCell::new(State {
                dom: Dom::new(),
                signals: Default::default(),
                sched,
                output,
                log_history: Default::default(),
                project: Default::default(),
                collection: Default::default(),
                starting: Default::default(),
                topbar: Default::default(),
                core_gui: Default::default(),
                context_actions: Default::default(),
                joints: Default::default(),
                gravity: Default::default(),
                ownership: Default::default(),
                physics: None,
                mesh_collision: None,
                cameras: Default::default(),
                humanoids: Default::default(),
                sounds: Default::default(),
                terrain: Default::default(),
                spatial: Default::default(),
                localization: Default::default(),
                loopback_log: None,
                quiet_write: false,
                styled_write: false,
                styled_pseudo: None,
                ancestry_signals: 0,
                scripts: Default::default(),
                styles: Default::default(),
            }),
            options,
            lua: RefCell::new(lua::LuaRefs::default()),
            behaviors: RefCell::new(services::Behaviors::default()),
            hooks: RefCell::new(Hooks::default()),
            modules: RefCell::new(Default::default()),
            layers,
            gui: gui::Gui::default(),
            extensions: Default::default(),
            #[cfg(feature = "bundles")]
            bundles: RefCell::new(None),
            member_cache: RefCell::new(FxHashMap::default()),
            world: Cell::new(None),
            loopback: RefCell::new(None),
            peer: RefCell::new(None),
            physics: OnceCell::new(),
            studio_services: RefCell::new(Vec::new()),
            studio_made: Cell::new(false),
            split_vms: Cell::new(false),
            has_studio_vm: Cell::new(false),
            has_actor_vm: Cell::new(false),
            has_parallel_pending: Cell::new(false),
            player_animate: RefCell::new(None),
            default_sounds: Cell::new(false),
            game_env_meta: Cell::new(std::ptr::null()),
        }))
    }

    pub fn world(&self) -> World {
        self.world.get().expect("engine not started")
    }

    /// The GUI layout's state (gui::layout): None before Engine.Start installs it, or with `R_ENGINE_GUI_LAYOUT=0`
    #[inline]
    pub fn layout(&self) -> &RefCell<Option<gui::layout::Layout>> {
        &self.gui.layout
    }

    /// The client profile as the run has it now (the start's, [`Options::profile`], unless a harness changed what is read
    /// at call time: [`Engine::set_profile`])
    pub fn profile(&self) -> Rc<client_profile::ClientProfile> {
        self.profile.borrow().clone()
    }

    /// Replaces the profile the run's later answers read. Only what is read at call time changes (policy, ownership,
    /// social, the country): the player, the device and the game were set up from the start's profile.
    pub fn set_profile(&self, profile: client_profile::ClientProfile) {
        *self.profile.borrow_mut() = Rc::new(profile);
    }

    /// The client profile a player's answers come from, by its UserId: the one a harness let it in with (Context.Join), else
    /// the run's when the id is its player's; None: the engine's own answers
    pub fn profile_of(&self, user_id: f64) -> Option<Rc<client_profile::ClientProfile>> {
        if let Some((_, profile)) = self.joined_profiles.borrow().iter().find(|(id, _)| *id == user_id) {
            return Some(profile.clone());
        }
        let profile = self.profile();
        (profile.identity.user_id() == user_id).then_some(profile)
    }

    /// A player let in with a client profile of its own (Context.Join): what its answers read from now on ([`Engine::profile_of`])
    pub(crate) fn add_joined_profile(&self, profile: Rc<client_profile::ClientProfile>) {
        let user_id = profile.identity.user_id();
        let mut joined = self.joined_profiles.borrow_mut();
        joined.retain(|(id, _)| *id != user_id);
        joined.push((user_id, profile));
    }

    /// The host's layers, in installation order.
    pub fn layers(&self) -> &[Rc<dyn Layer>] {
        &self.layers
    }

    /// The extension of type `T`, if a layer made one.
    pub fn extension<T: Extension>(&self) -> Option<&T> {
        self.extensions.iter().filter_map(OnceCell::get).find_map(|extension| (extension.as_ref() as &dyn Any).downcast_ref::<T>())
    }

    /// The extension of type `T`, made with `make` on first use.
    pub fn extension_or_insert_with<T: Extension>(&self, make: impl FnOnce() -> T) -> &T {
        if let Some(found) = self.extension::<T>() {
            return found;
        }
        let slot = self.extensions.iter().find(|slot| slot.get().is_none()).expect("an engine holds at most 8 extension types");
        let stored = slot.get_or_init(|| Box::new(make()));
        (stored.as_ref() as &dyn Any).downcast_ref::<T>().expect("the extension just stored")
    }

    /// Where `r-interface.json` `modelAssets` / `--assets` bundles load from in this engine (default: the
    /// asset worker, project::model_assets::AssetWorker). Set before the project mounts.
    #[cfg(feature = "bundles")]
    pub fn set_bundle_source(&self, source: Box<dyn project::model_assets::BundleSource>) {
        *self.bundles.borrow_mut() = Some(source);
    }

    #[cfg(feature = "bundles")]
    pub(crate) fn take_bundle_source(&self) -> Option<Box<dyn project::model_assets::BundleSource>> {
        self.bundles.borrow_mut().take()
    }

    /// Breaks the references the engine's parts hold back to it (Rust hooks and behaviours whose
    /// closures capture the engine, the Instance API, the layers' extensions), once its Luau VM is
    /// gone, so that dropping the last handle frees it. A process that runs many VMs (a render
    /// service, an app's story switches) would keep every one otherwise. The engine is not usable
    /// afterwards. Each part is moved out before it is dropped, so a Drop that reaches back into the
    /// engine finds it unborrowed.
    pub fn teardown(&self) {
        // (a loopback client's server goes with it: its VM, then its engine)
        let peer = self.peer.borrow_mut().take();
        drop(peer);
        let endpoint = self.loopback.borrow_mut().take();
        drop(endpoint);
        drop(std::mem::take(&mut *self.lua.borrow_mut()));
        drop(std::mem::take(&mut *self.hooks.borrow_mut()));
        drop(std::mem::take(&mut *self.behaviors.borrow_mut()));
        drop(std::mem::take(&mut *self.modules.borrow_mut()));
        for extension in self.extensions.iter().filter_map(OnceCell::get) {
            extension.teardown();
        }
        self.gui.teardown();
        drop(std::mem::take(&mut *self.member_cache.borrow_mut()));
        let signals = std::mem::take(&mut self.state.borrow_mut().signals);
        drop(signals);
        let collection = std::mem::take(&mut self.state.borrow_mut().collection);
        drop(collection);
        let sched = std::mem::replace(&mut self.state.borrow_mut().sched, scheduler::Scheduler::new(&self.options));
        drop(sched);
        let dom = std::mem::replace(&mut self.state.borrow_mut().dom, Dom::new());
        drop(dom);
        self.split_vms.set(false);
        self.has_studio_vm.set(false);
        self.has_actor_vm.set(false);
        self.has_parallel_pending.set(false);
        self.game_env_meta.set(std::ptr::null());
    }

    pub(crate) fn set_world(&self, world: World) {
        self.world.set(Some(world));
        self.state.borrow().sched.touched.borrow_mut().workspace = Some(world.workspace);
        services::players::set_world(&mut self.state.borrow_mut(), world.workspace, world.local_player);
        scripts::set_world(&mut self.state.borrow_mut(), world.game, world.workspace, world.local_player);
    }

    /// Output.Add with the virtual clock.
    pub fn output(&self, kind: &'static str, message: impl Into<String>, trace: Option<String>) {
        self.output_with_context(kind, message, trace, None);
    }

    /// Output.Add with the virtual clock, and the line for LogService.MessageOut, with `context` (a LogService method's converted
    /// context table) as its third argument. Kinds: print, info (MessageInfo: LogService:Info), warn, error. Engine-logged error
    /// lines never fire `ScriptContext.Error` — only uncaught script errors do (measured in Roblox Studio 0.749.0.7491426 on a
    /// playing client and server: failed Sound loads, `RBXScriptSignal:Connect(nil)`, caught `LogService:Error`, `Logger:Error`,
    /// `task.defer` re-entrancy overflow and event re-entrancy overflow all log `MessageError` with zero `ScriptContext.Error`
    /// events, while an uncaught `LogService:Error` fires `ScriptContext.Error` once via [`Self::uncaught_log_error`]; Studio's
    /// edit session the same, `tools/parity/probes/logservice_edit.luau`).
    pub fn output_with_context(&self, kind: &'static str, message: impl Into<String>, trace: Option<String>, context: Option<Value>) {
        self.output_full(kind, message.into(), trace, context, None, false);
    }

    /// An uncaught script error from the scheduler: logs to output and MessageOut, and when `fire_script_context` is true
    /// (string/number errors, not plain table/nil throws) fires `ScriptContext.Error` with the originating script.
    pub fn output_error_with_script(&self, message: String, trace: Option<String>, script: Option<InstanceId>, fire_script_context: bool) {
        self.output_full("error", message, trace, None, script, fire_script_context);
    }

    /// An uncaught error raised before any frame ran on its thread: a legacy spawn's or delay's value that is no function
    /// ("attempt to call a number value"). A client's line is the message, a line break and the four spaces its empty stack
    /// leaves, with no Stack Begin and Stack End; ScriptContext.Error gets the message and an empty trace (measured in a 0.747
    /// playing client and a server: tools/parity/probes/legacy_spawn_args.luau). An edit run logs the message alone, with no
    /// stack lines after it (not measured in Studio's edit session: what its other errors suggest).
    pub fn output_error_frameless(&self, message: String, script: Option<InstanceId>) {
        let text = format!("{message}\n    ");
        self.output_text("error", message, Some(text), Some(String::new()), None, script, true);
    }

    fn output_full(
        &self,
        kind: &'static str,
        message: String,
        trace: Option<String>,
        context: Option<Value>,
        script: Option<InstanceId>,
        fire_script_context: bool,
    ) {
        self.output_text(kind, message, None, trace, context, script, fire_script_context);
    }

    #[allow(clippy::too_many_arguments)]
    fn output_text(
        &self,
        kind: &'static str,
        message: String,
        text: Option<String>,
        trace: Option<String>,
        context: Option<Value>,
        script: Option<InstanceId>,
        fire_script_context: bool,
    ) {
        let mut state = self.state.borrow_mut();
        let now = state.sched.now;
        // (an error's stack, and an engine warning's that carries the script's: a LogService method's argument warning)
        let stack = match (&text, &trace) {
            (None, Some(trace)) if kind == "error" || kind == "warn" => Some(trace.as_str()),
            _ => None,
        };
        // LogService.MessageOut gets each line later in the frame (scheduler::deliver_log), and the history at once. On a playing
        // client and on a server an error's stack is in its text (client_error_text; measured in a server's game script too:
        // tools/parity/probes/logservice.luau and logservice_text.luau run with run.mjs --server). Studio's edit session logs the
        // message alone and the stack after it as MessageInfo lines of their own, "Stack Begin", a line per frame (stack_frames)
        // and "Stack End", to MessageOut and to the history, for a plugin's code (identity 5) and Studio's MCP code (10) alike
        // (measured in 0.748: tools/parity/probes/logservice_edit.luau): an edit run does the same, given `--identity 2` too, as
        // the lines are the session's (an edit session runs no game script to measure).
        if self.options.edit_mode() {
            log_line(&mut state, kind, Rc::from(message.as_str()), context);
            if let Some(trace) = stack {
                log_line(&mut state, "info", Rc::from("Stack Begin"), None);
                for frame in stack_frames(trace) {
                    log_line(&mut state, "info", Rc::from(frame), None);
                }
                log_line(&mut state, "info", Rc::from("Stack End"), None);
            }
        } else {
            let text = match (text, stack) {
                (Some(text), _) => Rc::from(text),
                (None, Some(trace)) => Rc::from(client_error_text(&message, trace)),
                (None, None) => Rc::from(message.as_str()),
            };
            log_line(&mut state, kind, text, context);
        }
        if fire_script_context {
            self.fire_script_error(&mut state, &message, trace.as_deref(), script);
        }
        state.output.add(kind, message, trace, now);
        if state.output.cap_exceeded && let Some(timeout) = state.sched.timeout.as_ref() {
            timeout.stop_for_output_cap();
        }
    }

    /// A LogService error table no script caught (LogService:Error, or :Log with MessageError): its method logged the message
    /// when it was called, so the thread's end logs no error line of its own but the stack, each line apart as MessageInfo:
    /// "Stack Begin", a `Script '<chunk>', Line <n>` line per frame, "Stack End". Measured in a playing client (Studio 0.744):
    /// so for a spawned thread, a deferred one, an event handler and a caught table thrown again; ScriptContext.Error gets the
    /// error's text as for any error. Studio's edit session the same (0.748, a spawned thread: logservice_edit.luau).
    pub fn uncaught_log_error(&self, message: &str, trace: Option<String>, script: Option<InstanceId>) {
        self.output("info", "Stack Begin", None);
        for frame in trace.as_deref().map(stack_frames).unwrap_or_default() {
            self.output("info", frame, None);
        }
        self.output("info", "Stack End", None);
        self.fire_script_error(&mut self.state.borrow_mut(), message, trace.as_deref(), script);
    }

    /// ScriptContext.Error (message, stackTrace, script) for a script error, on playing clients, servers and in Studio's edit
    /// session alike (measured in Studio 0.747, tools/parity/probes/logservice.luau & logservice_text.luau; an edit session
    /// in 0.748, logservice_edit.luau). Only when the service was made and the event has a handler or a waiter (the trace is
    /// formatted only then: a run that never listens pays nothing for it).
    fn fire_script_error(&self, state: &mut State, message: &str, trace: Option<&str>, script: Option<InstanceId>) {
        let Some(world) = self.world.get() else { return };
        let reflection = &self.reflection;
        let Some(class) = reflection.k(KClass::ScriptContext) else { return };
        let found = state.dom.at(world.game).children.iter().copied().find(|&child| state.dom.at(child).class == class);
        if let (Some(context), Some(event)) = (found, reflection.name_id("Error")) {
            if !instance::has_event_handlers(state, context, event) {
                return;
            }
            let formatted_trace = trace.map(script_error_trace).unwrap_or_default();
            let script_value = script
                .filter(|&id| state.dom.get(id).is_some())
                .map_or(Value::Nil, Value::Instance);
            instance::fire_event(state, context, event, vec![Value::String(Str::from(message)), Value::String(Str::from(formatted_trace)), script_value]);
        }
    }

    pub fn warn(&self, message: impl Into<String>) {
        self.output("warn", message, None);
    }

    /// A script used `class`.`member`, which the engine does not emulate: counted, and its first use written as an Output line
    /// of kind `missing` with where the script used it, read from `lua`'s running stack ([`output::Output::missing`]). `lua`:
    /// the VM of the callback the script called into.
    ///
    /// The report names the class that declares the member, whichever `class` of it the caller passes ([`Self::declaring_label`]).
    ///
    /// This is the one check of [`Options::unemulated`]. In [`UnemulatedMode::Error`] it answers the error the call raises in
    /// place of a stand-in (`<where>: <Class.Member> is not emulated`, the `missing` line's own text), so a caller returns it before it
    /// yields or answers. In report mode it is always `Ok`.
    pub fn missing(&self, lua: &mlua::Lua, class: &str, member: &str) -> ScriptResult<()> {
        let class = self.declaring_label(class, member);
        if self.options.unemulated != UnemulatedMode::Error {
            self.record_missing(class, member, false, || crate::lua::script_position(lua));
            return Ok(());
        }
        let at = crate::lua::script_position(lua);
        self.record_missing(class, member, true, || at.clone());
        let at = at.map(|at| format!("{at}: ")).unwrap_or_default();
        Err(ScriptError::plain(format!("{at}{class}.{member} is not emulated")))
    }

    /// A use the engine makes itself (a frame step, a join's character load): there is no script call to raise into, so in
    /// either mode it is only recorded, without a script's position.
    pub fn missing_unprompted(&self, class: &str, member: &str) {
        self.record_missing(self.declaring_label(class, member), member, false, || None);
    }

    /// [`Self::missing_unprompted`] for a caller that already holds the state (a hook the physics world runs).
    pub(crate) fn missing_unprompted_in(&self, state: &mut State, class: &str, member: &str) {
        self.record_missing_in(state, self.declaring_label(class, member), member, false, || None);
    }

    /// The class a report names `member` of `class` by: the one that declares it, so a member has one name and one count
    /// whichever subclass a script used it on (a Part's and a WedgePart's GetTouchingParts are `BasePart.GetTouchingParts`).
    /// `member` may say more after its name (`MoveTo (the walk)`). `class` itself where it is no class or has no such member
    /// (`Global.DebuggerManager`).
    fn declaring_label<'a>(&'a self, class: &'a str, member: &str) -> &'a str {
        let name = member.split_once(' ').map_or(member, |(name, _)| name);
        match (self.reflection.class_id(class), self.reflection.name_id(name)) {
            (Some(id), Some(name)) => &self.reflection.class(self.reflection.declaring_class(id, name)).name,
            _ => class,
        }
    }

    fn record_missing(&self, class: &str, member: &str, raises: bool, at: impl FnOnce() -> Option<String>) {
        self.record_missing_in(&mut self.state.borrow_mut(), class, member, raises, at);
    }

    fn record_missing_in(&self, state: &mut State, class: &str, member: &str, raises: bool, at: impl FnOnce() -> Option<String>) {
        let now = state.sched.now;
        let each = self.options.unemulated == UnemulatedMode::Error;
        state.output.missing(class, member, now, raises, each, at);
        // (as a printed line past the run's output cap does: a loop of caught uses ends there instead of running on unwritten)
        if state.output.cap_exceeded && let Some(timeout) = state.sched.timeout.as_ref() {
            timeout.stop_for_output_cap();
        }
    }

    pub fn class_id(&self, name: &str) -> Option<ClassId> {
        self.reflection.class_id(name)
    }
}

#[cfg(test)]
mod hooks_tests {
    use super::*;

    #[test]
    fn named_property_hooks_preserve_registration_order() {
        let engine = Engine::new(Options::default()).unwrap();
        let mut state = engine.state.borrow_mut();
        let mut hooks = Hooks::default();
        let log: Rc<RefCell<Vec<u8>>> = Rc::new(RefCell::new(Vec::new()));
        let push = |tag: u8| {
            let log = log.clone();
            Box::new(move |_: &mut State, _: InstanceId, _: NameId| log.borrow_mut().push(tag))
                as Box<dyn Fn(&mut State, InstanceId, NameId)>
        };
        let (p1, p2, p3, p4) = (1 as NameId, 2 as NameId, 3 as NameId, 4 as NameId);
        let id = InstanceId { index: 0, generation: 0 };

        hooks.add_property_hook_for(&[p1, p2], push(1));
        hooks.add_property_hook_for(&[p2, p3], push(2));
        hooks.add_property_hook_for(&[p1, p3], push(3));

        hooks.run_property_changed(&mut state, id, p1);
        assert_eq!(*log.borrow(), vec![1, 3]);
        log.borrow_mut().clear();

        hooks.run_property_changed(&mut state, id, p2);
        assert_eq!(*log.borrow(), vec![1, 2]);
        log.borrow_mut().clear();

        hooks.run_property_changed(&mut state, id, p3);
        assert_eq!(*log.borrow(), vec![2, 3]);
        log.borrow_mut().clear();

        hooks.run_property_changed(&mut state, id, p4);
        assert!(log.borrow().is_empty());

        // An unkeyed hook pushed later (for example by a host Layer) runs after all earlier named hooks,
        // and any named hook registered after it falls back to `property_changed` to preserve exact order.
        hooks.property_changed.push(push(4));
        hooks.add_property_hook_for(&[p1], push(5));

        hooks.run_property_changed(&mut state, id, p1);
        assert_eq!(*log.borrow(), vec![1, 3, 4, 5]);
        log.borrow_mut().clear();

        hooks.run_property_changed(&mut state, id, p4);
        assert_eq!(*log.borrow(), vec![4, 5]);
    }
}
