//! `r-engine record` / `r-engine run`: runs a harness script against the mounted project frame by frame;
//! `record` also records the 3D world (record/mod.rs) into an output directory:
//!
//!   r-engine record --harness <file.luau> --out <dir> [--seconds 3] [--fps 60]
//!       [--context <json|file>] [--assets-at <Service.Path>] [--assets <prefix>,...]
//!       [--animations <dir>[;<dir>...]] (pre-fetched KeyframeSequences, `<id>.rbxm`, `.rbxmx` or `.rbx`)
//!       [--timing-check] (record again with the in-frame clock moved: does the recording hinge on sub-frame timing?)
//!       [the engine options (launch.rs): --roots / --place (default game) / --project / --mode
//!        (default play) / --mount / --snapshot-dir / --player / --offline / --verbose ...]
//!   r-engine run --harness <file.luau> [the same options but --out]
//!
//! The harness is a ModuleScript (mounted as `ReplicatedStorage.RInterfaceFixtures.<name>`) returning
//! `function(Context)`, or a table with `Run = function(Context)`. It builds what the run needs
//! (requiring the game's modules through services, making the instances a server would replicate,
//! connecting RunService) and may yield. `Context` holds `Seconds`, `Fps`, the `--context` object's
//! fields, `StandIn(Module, Source)`, which gives a ModuleScript another source before anything
//! requires it (a stand-in for a module the run cannot have), `Mount(Path, File)`, which mounts a
//! model file or directory as `--mount Path=File` does, and `Checkpoint()`, which marks where the
//! run's setup ends: a service prepares the next run with the same arguments up to it
//! (record/prepare.rs); to the run itself it does nothing.
//!
//! A harness may also split its setup: `{ Prepare = function(Context), Run = function(Context) }`.
//! Prepare gets a Context without the command's `--context` fields, Seconds and Fps (StandIn, Mount
//! and Checkpoint only): what it does is the same for every run of the harness and project. Its end
//! is the checkpoint; then the same Context gets those fields and Run goes on with it. A service
//! prepares such a run up to there for every job of the harness whose other arguments are the same.
//!
//! Frame 0 is sampled once the harness has started; then the virtual clock runs `--fps` frames a
//! second (a Heartbeat and a render step each, in play mode one Heartbeat per frame) for
//! `--seconds`, and the world is sampled after each. `record` writes `scene.rbxm`, `playback.json`,
//! `events.json`, `camera.json` and `summary.json` (also printed) with a `<host>: record ...` line
//! on stderr; `run` prints the status and every output line as JSON.

use std::{
    path::{Path, PathBuf},
    rc::Rc,
};

use mlua::prelude::*;
use serde_json::{Map, Value as Json, json};

use super::Recorder;
use crate::{
    Emulator, Engine, K, NameId, instance as core,
    launch::{self, Host},
    lua::{
        self as engine_lua,
        globals::{CallOutcome, call_then},
        instance_value, modules,
    },
    mount, project, scheduler, services,
    value::{Str, Value},
};

#[derive(Debug, Clone)]
pub struct RecordArgs {
    pub engine: launch::Args,
    pub harness: String,
    /// The harness's text when it came with the run instead of in the file [`Self::harness`] names (a `--batch` job's
    /// `harness`): the path then only names it, as the file would, and no file is read
    pub harness_text: Option<std::sync::Arc<[u8]>>,
    /// The output directory (`record`; `run` writes nothing)
    pub out: Option<PathBuf>,
    pub seconds: f64,
    pub fps: f64,
    pub context: Option<Json>,
    pub model_assets: project::ModelAssetsOverride,
    /// Directories of pre-fetched animations (`--animations`; animation/source.rs)
    pub animations: Vec<PathBuf>,
    /// `--frame-times <file.json>`: the moments of the frames after frame 0 (a JSON array of
    /// seconds, increasing), e.g. a Studio take's, stepped as they are; past its last, `--fps`
    pub frame_times: Option<Vec<f64>>,
    /// `--script-timeout <seconds>`: Roblox's script execution timeout, in seconds of the work clock a resumption may run
    /// without yielding (None: `R_ENGINE_SCRIPT_TIMEOUT`, else Studio's 10; 0 turns it off; watchdog.rs)
    pub script_timeout: Option<f64>,
    /// `--max-script-timeouts <n>`: script timeouts after which the run exits with 126 (None: `R_ENGINE_MAX_SCRIPT_TIMEOUTS`, else
    /// 3; 0 never)
    pub script_timeouts: Option<u32>,
    /// `--max-wall-seconds <seconds>`: per-run wall-clock cap (used by `--batch` so a hung job fails alone with exit 124)
    pub max_wall_seconds: Option<f64>,
    /// `--max-output-bytes <bytes>`: per-run output byte cap (used by `--batch` to bound per-job memory/stdout to 256 MiB)
    pub max_output_bytes: Option<usize>,
    /// `--timing-check` (or `R_ENGINE_TIMING_CHECK=1`): record again with the in-frame clock moved and say whether the recording
    /// changed ([`check_timing`])
    pub timing_check: bool,
    /// This run is one of its probes: the in-frame clock's multiple of the modelled work (Options::clock_probe)
    pub clock_probe: Option<f64>,
    /// `--latency <frames>` (`--run-context loopback`): frames each way between the server and its client (loopback.rs;
    /// 1, the measured minimum, by default)
    pub latency: Option<u32>,
    /// `--record-side server` (`record --run-context loopback`): record the server's world instead of the client's
    pub record_server: bool,
    /// `--record-side client:<userId>` (`record --run-context loopback`): record the world of the client whose player is that
    /// user (a roster's: `--client-profile`)
    pub record_client: Option<f64>,
    /// `--receive-buffer` (`--run-context loopback`): each side shows a body the other side owns some frames late, as Studio's
    /// interpolation buffer does ([`crate::world::ownership`])
    pub receive_buffer: bool,
}

impl RecordArgs {
    /// The frames after frame 0 up to `--seconds`: `--frame-times`' and then one every 1 / `--fps`,
    /// else one every 1 / `--fps` from the start.
    pub fn frame_schedule(&self) -> FrameSchedule {
        let given = self.frame_times.as_deref().unwrap_or(&[]);
        let limit = self.seconds + 1e-9;
        let listed: Vec<f64> = given.iter().copied().take_while(|&t| t <= limit).collect();
        let after = listed.last().copied().unwrap_or(0.0);
        let len = if given.is_empty() {
            (self.seconds * self.fps).round().max(1.0) as u32 as usize
        } else {
            // (the frames every 1 / fps after the listed ones that are within --seconds: the closed form's count, moved to
            // where the rounded moments cross the limit)
            let within = |step: usize| after + step as f64 / self.fps <= limit;
            let mut steps = (((limit - after) * self.fps).floor().max(0.0) as usize).min(usize::MAX - listed.len());
            while steps > 0 && !within(steps) {
                steps -= 1;
            }
            while steps < usize::MAX - listed.len() && within(steps + 1) {
                steps += 1;
            }
            listed.len() + steps
        };
        FrameSchedule { listed, after, fps: self.fps, len }
    }
}

/// The moments of a run's frames after frame 0 ([`RecordArgs::frame_schedule`]), each worked out when asked for: a run
/// of 30 days at 60 fps has 155,520,000 frames.
#[derive(Debug)]
pub struct FrameSchedule {
    /// `--frame-times`' moments up to `--seconds`
    listed: Vec<f64>,
    /// The moment the frames every 1 / fps count from: the last listed one, else 0
    after: f64,
    fps: f64,
    len: usize,
}

impl FrameSchedule {
    /// How many frames the run steps after frame 0
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether the run steps no frame after frame 0
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The moment of frame `index + 1`, in seconds from frame 0
    pub fn at(&self, index: usize) -> f64 {
        match self.listed.get(index) {
            Some(&at) => at,
            None => self.after + (index - self.listed.len() + 1) as f64 / self.fps,
        }
    }

    /// The moments of the frames from frame `index + 1` to the last
    pub fn moments_from(&self, index: usize) -> impl Iterator<Item = f64> + '_ {
        (index..self.len).map(|index| self.at(index))
    }
}

/// `--frame-times`' file: a JSON array of increasing positive seconds (a leading 0 is frame 0's).
fn read_frame_times(path: &str) -> Result<Vec<f64>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("--frame-times {path}: {e}"))?;
    let json: Json = serde_json::from_str(&text).map_err(|e| format!("--frame-times {path}: {e}"))?;
    let mut times: Vec<f64> = json.as_array().ok_or("--frame-times: a JSON array of seconds")?.iter().map(|t| t.as_f64().ok_or("--frame-times: a JSON array of seconds")).collect::<Result<_, _>>()?;
    if times.first() == Some(&0.0) {
        times.remove(0);
    }
    if times.first().is_some_and(|&t| t <= 0.0) || times.windows(2).any(|pair| pair[1] <= pair[0]) {
        return Err("--frame-times: the seconds must be positive and increasing".into());
    }
    Ok(times)
}

struct CliOptions {
    watchdog: bool,
    cpu_pass: bool,
    print: bool,
    leak_emulator: bool,
}

/// Shared entry point for [`cli`] and [`cli_in_process`].
fn run_cli(args: &[String], host: &Host, record: bool, options: CliOptions) -> i32 {
    let started = std::time::Instant::now();
    let command = if record { "record" } else { "run" };
    let args = launch::split_equals(args);
    // Profilers and their child passes write before launch::prepare resolves state, so a standalone run resolves it first.
    if let Err(error) = crate::require_standalone_state(&host.repo) {
        eprintln!("{} {command}: {error}", host.name);
        return 1;
    }
    if options.watchdog
        && let Err(error) = guard_process(command, &args, started)
    {
        eprintln!("{} {command}: {error}", host.name);
        return 1;
    }
    // the profiling suite (`--profile <kinds>`, profiler.rs); `--profile` alone (the phases) and `--profile boundary` alone keep
    // their own forms
    let suite = match crate::profiler::Config::from_args(&args, || default_profile_dir(&args, record)) {
        Ok(suite) => suite,
        Err(error) => {
            eprintln!("{} {command}: {error}", host.name);
            return 2;
        }
    };
    // (the CPU figures, host time a frame and cycles of a run a kind slows are not the run's: a pass of their own, first)
    let mut cpu_pass_skipped = None;
    let suite = suite.map(|mut config| {
        // (a run with a host, Context.HostCall's, talks to it once: a pass that ran it again would talk to it twice)
        if options.cpu_pass && config.kinds.has(crate::profiler::Kinds::CPU) && config.kinds.slows_the_run() && crate::hostcall::configured() {
            let why = "skipped: the run talks to its host (R_ENGINE_HOST_CALL), and a pass would run it again; the CPU figures are this run's, which the other kinds slow";
            eprintln!("{} {command}: the cpu pass: {why}", host.name);
            cpu_pass_skipped = Some(why);
        } else if options.cpu_pass && config.kinds.has(crate::profiler::Kinds::CPU) && config.kinds.slows_the_run() {
            let folder = config.out.join("cpu-pass");
            match crate::profiler::cpu_pass(&args, command, &folder) {
                Ok(()) => config.cpu_pass = Some(folder),
                Err(error) => eprintln!("{} {command}: the cpu pass: {error}", host.name),
            }
        }
        config
    });
    if suite.is_none() {
        if crate::profiler::phases_requested(&args) {
            crate::timing::begin(std::time::Instant::now());
        }
        if let Some(config) = crate::boundary::parse(&args) {
            crate::boundary::begin(config);
        }
    }
    let session = suite.map(crate::profiler::Session::begin);
    if let (Some(session), Some(why)) = (&session, cpu_pass_skipped) {
        session.note_cpu_pass_skipped(why);
    }
    let luau_profile = crate::luau_profile::begin();
    let mut profiled_run = crate::profiler::Run { command: command.into(), ..Default::default() };
    // (its wall-clock cap counts from the command's start: watchdog.rs, a VM's deadline)
    let _job = JobStart::begin(started);
    let result = parse(&args, record).and_then(|args| {
        profiled_run.harness = Some(args.harness.clone());
        profiled_run.seconds = args.seconds;
        profiled_run.fps = args.fps;
        let (done, emulator) = execute_with(&args, host, record, options.print)?;
        if options.leak_emulator {
            release(emulator);
        } else {
            #[cfg(feature = "bundles")]
            project::model_assets::stop(&emulator.engine);
            crate::animation::source::stop(&emulator.engine);
            drop(emulator);
        }
        Ok(done)
    });
    drop(luau_profile);
    if let Some(session) = session {
        if let Ok(done) = &result {
            profiled_run.status = done.summary["status"].as_str().unwrap_or("?").to_string();
            profiled_run.frames = done.summary["frames"].as_u64().unwrap_or(0);
            profiled_run.script_timeouts = done.summary["script_timeouts"].as_u64().unwrap_or(0);
            profiled_run.host_backstop_timeouts = done.summary["host_backstop_timeouts"].as_u64().unwrap_or(0);
            if let Some(frames) = done.summary["frames"].as_u64().filter(|_| profiled_run.fps > 0.0) {
                profiled_run.seconds = profiled_run.seconds.min(frames.saturating_sub(1) as f64 / profiled_run.fps).max(0.0);
            }
        } else {
            profiled_run.status = "failed".into();
        }
        match session.finish(profiled_run) {
            Ok(summary) => {
                if options.print {
                    eprint!("{summary}");
                }
            }
            Err(error) => {
                eprintln!("{} {command}: profile: {error}", host.name);
                if !options.print {
                    return 1;
                }
            }
        }
    } else if let Some(report) = crate::boundary::finish()
        && options.print
    {
        eprintln!("{report}");
    }
    match result {
        Ok(done) => {
            if options.print {
                eprintln!("{}", done.line);
            }
            if let Some(profile) = crate::timing::finish()
                && options.print
            {
                eprintln!("{profile}");
            }
            let code = done.code;
            if options.print {
                match done.print(&mut std::io::stdout().lock()) {
                    Ok(()) => code,
                    Err(error) => {
                        eprintln!("{} {command}: stdout: {error}", host.name);
                        1
                    }
                }
            } else {
                code
            }
        }
        Err(error) => {
            if let Some(profile) = crate::timing::finish()
                && options.print
            {
                eprintln!("{profile}");
            }
            eprintln!("{} {command}: {error}", host.name);
            1
        }
    }
}

/// `r-engine record ...` (`record`) or `r-engine run ...`: the exit code (0 when the run finished; a
/// harness error is in the printed status). The process is expected to exit after it: the VM and
/// the engine are left to the operating system ([`release`]).
pub fn cli(args: &[String], host: &Host, record: bool) -> i32 {
    run_cli(args, host, record, CliOptions { watchdog: true, cpu_pass: true, print: true, leak_emulator: true })
}

/// The stack of a thread that runs an engine: a service worker's, a batch worker's and a one-shot command's
pub const RUN_STACK: usize = 64 << 20;

/// Runs `command` on a thread with [`RUN_STACK`] and gives what it returned (101 when it panicked, a panicked
/// process's exit code). On a process's first thread, with its 1 MiB, a one-shot run ended with a stack overflow where
/// the same job through the service ran: measured 2026-10-30, GetDescendants, Clone, parenting and Destroy of a
/// 3,000-deep instance tree, each alone of a 20,000-deep one (the engine's recursion follows the tree). Where no thread
/// can be started it runs on the caller's.
///
/// A command that runs no engine needs none of this and stays on the thread it has: the `r-engine` binary starts this
/// thread only for the commands that run one, and a `--service` client only when it runs the command itself.
pub fn on_run_stack<F: FnOnce() -> i32 + Send>(command: F) -> i32 {
    let command = std::sync::Mutex::new(Some(command));
    let run = || command.lock().ok().and_then(|mut command| command.take()).map_or(101, |command| command());
    std::thread::scope(|scope| match std::thread::Builder::new().name("main".into()).stack_size(RUN_STACK).spawn_scoped(scope, run) {
        Ok(thread) => thread.join().unwrap_or(101),
        Err(_) => run(),
    })
}

#[cfg(test)]
mod run_stack_tests {
    /// A call that keeps 1 KiB on its stack until the calls below it returned
    #[inline(never)]
    fn depth(left: u32) -> u32 {
        let mut pad = [0u8; 1024];
        pad[left as usize % 1024] = 1;
        let below = if left == 0 { 0 } else { depth(left - 1) };
        below + u32::from(std::hint::black_box(&pad)[left as usize % 1024])
    }

    /// The command runs on a thread of its own, named as a process's first, with the run stack: 16,000 nested calls of
    /// 1 KiB and more each (16 MiB, which neither a first thread's 1 MiB nor a test thread's 2 MiB holds) return. Its
    /// value comes back, and a panic in it is a panicked process's exit code.
    #[test]
    fn a_command_runs_on_the_run_stack_and_gives_its_value() {
        let caller = std::thread::current().id();
        let ran_on = std::sync::Mutex::new(None);
        let code = super::on_run_stack(|| {
            *ran_on.lock().unwrap() = Some((std::thread::current().id(), std::thread::current().name().map(str::to_string)));
            depth(16_000) as i32
        });
        assert_eq!(code, 16_001);
        let (thread, name) = ran_on.into_inner().unwrap().unwrap();
        assert_ne!(thread, caller);
        assert_eq!(name.as_deref(), Some("main"));
        assert_eq!(super::on_run_stack(|| panic!("a command that panics")), 101);
    }
}

/// Like [`cli`], for callers that stay alive after the run (integration tests): skips process-wide
/// watchdogs, child `cpu_pass` spawns, and stdout/stderr summaries, and drops the emulator instead
/// of leaking it.
pub fn cli_in_process(args: &[String], host: &Host, record: bool) -> i32 {
    run_cli(args, host, record, CliOptions { watchdog: false, cpu_pass: false, print: false, leak_emulator: false })
}

/// `r-engine run --batch <jobs.json>`: runs multiple independent `run` jobs concurrently in one process
/// while sharing compiled module bytecode, parsed JSON caches, reflection, and directory listings.
///
/// `--batch -` reads the jobs from standard input, and a job's `harness` is its harness's text, given with the job
/// instead of in the file its `--harness` names (which then only names it: [`RecordArgs::harness_text`]): a caller
/// that makes its harnesses up, as tools/parity/run.mjs does, writes no file for a run.
pub fn batch_cli(args: &[String], host: &Host) -> i32 {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    #[derive(serde::Deserialize)]
    struct BatchSpec {
        workers: Option<usize>,
        jobs: Vec<BatchJob>,
    }
    #[derive(serde::Deserialize)]
    struct BatchJob {
        id: String,
        args: Vec<String>,
        #[serde(default)]
        dependencies: bool,
        #[serde(default)]
        harness: Option<String>,
    }

    let args = launch::split_equals(args);
    #[cfg(feature = "cli")]
    if args.iter().any(|arg| arg == "--batch-stream") {
        return super::batch_stream::cli(&args, host);
    }
    if let Err(error) = crate::require_standalone_state(&host.repo) {
        eprintln!("{} run --batch: {error}", host.name);
        return 1;
    }
    if !args.iter().any(|arg| arg == "--no-parent-watch") {
        crate::watchdog::watch_parent("run --batch");
    }
    let Some(spec_path) = args.iter().position(|arg| arg == "--batch").and_then(|index| args.get(index + 1)) else {
        eprintln!("{} run --batch: --batch <jobs.json> is required", host.name);
        return 2;
    };
    let (spec_path, text) = if spec_path == "-" {
        let mut text = String::new();
        ("standard input", std::io::Read::read_to_string(&mut std::io::stdin().lock(), &mut text).map(|_| text))
    } else {
        (spec_path.as_str(), std::fs::read_to_string(spec_path))
    };
    let text = match text {
        Ok(text) => text,
        Err(error) => {
            eprintln!("{} run --batch: {spec_path}: {error}", host.name);
            return 2;
        }
    };
    let spec: BatchSpec = match serde_json::from_str(&text) {
        Ok(spec) => spec,
        Err(error) => {
            eprintln!("{} run --batch: {spec_path}: {error}", host.name);
            return 2;
        }
    };

    // (a host's jobs each have a wall-clock cap, R_ENGINE_MAX_WALL_SECONDS's when no flag gives one: what is wrong with it is the batch's
    // configuration, which fails the whole batch, exit 2, before any job runs, an empty one too, whatever flags its jobs give)
    if crate::hostcall::configured()
        && crate::env_track::var_os(crate::env_track::Key::R_ENGINE_MAX_WALL_SECONDS).is_some()
        && let Err(error) = crate::watchdog::checked_cap_seconds(None, 0.0)
    {
        eprintln!("{} run --batch: {error}", host.name);
        return 2;
    }

    modules::reuse_compiled_modules();
    modules::set_batch_frozen(true);
    modules::store::set_suppress_per_run_flush(true);
    struct BatchStoreFlushGuard;
    impl Drop for BatchStoreFlushGuard {
        fn drop(&mut self) {
            modules::store::set_suppress_per_run_flush(false);
            modules::set_batch_frozen(false);
            modules::flush_module_store();
        }
    }
    let _store_flush = BatchStoreFlushGuard;
    let total = spec.jobs.len();
    if total == 0 {
        println!("{{\"results\":[]}}");
        return 0;
    }
    // (with a host, Context.HostCall's, the jobs run one at a time in their order: the host's conversation is then the same in
    // every run, job by job, where jobs on several workers would ask it in an order of their own)
    let workers = if crate::hostcall::configured() {
        1
    } else {
        spec.workers.unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |count| count.get())).clamp(1, total)
    };

    // (every job's wall clock starts at the hour the batch did, unless R_INTERFACE_EPOCH or a frozen clock sets one: a job that starts
    // later, after a host's wait say, reads the same hour. Pinned on the batch's own worker threads: scheduler.rs pin_hour)
    let batch_hour = crate::scheduler::wall_hour_millis();
    let ids: Vec<String> = spec.jobs.iter().map(|job| job.id.clone()).collect();
    let queue = Arc::new(Mutex::new(spec.jobs.into_iter().enumerate().collect::<VecDeque<_>>()));
    let results: Arc<Mutex<Vec<Option<Json>>>> = Arc::new(Mutex::new(vec![None; total]));
    let mut handles = Vec::with_capacity(workers);
    let host_name = host.name;
    let host_repo = host.repo.clone();
    for worker_index in 0..workers {
        let queue = queue.clone();
        let results = results.clone();
        let host_repo = host_repo.clone();
        let handle = std::thread::Builder::new()
            .name(format!("r-engine-batch-{worker_index}"))
            .stack_size(64 << 20)
            .spawn(move || {
                let host = Host { name: host_name, repo: host_repo, ..Host::default() };
                let _hour = crate::scheduler::pin_hour(batch_hour);
                loop {
                    let next = queue.lock().ok().and_then(|mut q| q.pop_front());
                    let Some((index, mut job)) = next else { break };
                    let started = std::time::Instant::now();
                    // (a panic in a job is that job's failure: the batch's other results are printed all the same, and this worker
                    // takes no more jobs, its thread's state being the panicked job's)
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| batch_job(&job.args, job.harness.take(), job.dependencies, &host, started)));
                    let panicked = outcome.is_err();
                    let outcome = outcome.unwrap_or_else(|panic| {
                        let message = panic.downcast_ref::<&str>().map(|text| text.to_string()).or_else(|| panic.downcast_ref::<String>().cloned()).unwrap_or_else(|| "a panic".into());
                        Err(format!("the job panicked (a bug): {message}"))
                    });
                    let wall = started.elapsed().as_secs_f64();
                    let entry = match outcome {
                        Ok((done, deps)) => {
                            eprintln!("{}", done.line);
                            let mut obj = json!({
                                "id": job.id,
                                "code": done.code,
                                "wallSeconds": wall,
                                "summary": done.summary,
                            });
                            if let Some(deps) = deps {
                                obj["dependencies"] = json!(deps);
                            }
                            obj
                        }
                        Err(error) => {
                            eprintln!("{} run ({}): {error}", host.name, job.id);
                            json!({
                                "id": job.id,
                                "code": 1,
                                "wallSeconds": wall,
                                "error": error,
                            })
                        }
                    };
                    if let Ok(mut out) = results.lock() {
                        out[index] = Some(entry);
                    }
                    if panicked {
                        break;
                    }
                }
            });
        match handle {
            Ok(handle) => handles.push(handle),
            Err(error) => {
                eprintln!("{} run --batch: failed to start worker {worker_index}: {error}", host.name);
                return 1;
            }
        }
    }
    for handle in handles {
        if handle.join().is_err() {
            eprintln!("{} run --batch: a batch worker panicked", host.name);
        }
    }
    // (a job no worker ran, the workers having stopped at a panic, says so: every job has its result)
    let final_results: Vec<Json> = results
        .lock()
        .map(|mut slots| {
            slots.drain(..).zip(&ids).map(|(slot, id)| slot.unwrap_or_else(|| json!({ "id": id, "code": 1, "error": "not run: a worker stopped at an earlier job's panic" }))).collect()
        })
        .unwrap_or_default();
    let payload = serde_json::to_string(&json!({ "results": final_results })).unwrap_or_default();
    println!("{payload}");
    0
}

/// One `--batch` or `--batch-stream` job (record/batch_stream.rs): `args` run as `r-engine run` runs them, with the harness's text when
/// it came with the job, the wall-clock cap counted from `started` (its setup in it), and the files it read when `dependencies`
pub(crate) fn batch_job(args: &[String], harness_text: Option<String>, dependencies: bool, host: &Host, started: std::time::Instant) -> Result<(Done, Option<Vec<String>>), String> {
    let job_args = launch::split_equals(args);
    parse(&job_args, false).and_then(|mut parsed| {
        // (its wall-clock cap counts from here: its setup is in it)
        let _job = JobStart::begin(started);
        if let Some(text) = harness_text {
            if parsed.harness.is_empty() {
                return Err("a job's harness text needs --harness <name.luau> to name it".into());
            }
            parsed.harness_text = Some(std::sync::Arc::from(text.into_bytes()));
        }
        // Bound each batch job's in-memory output to 256 MiB (matching one-shot `maxBuffer`) unless explicitly set.
        if parsed.max_output_bytes.is_none() {
            parsed.max_output_bytes = Some(256 * 1024 * 1024);
        }
        // (a job with a host has the wall-clock cap a run has, `--max-wall-seconds`, else R_ENGINE_MAX_WALL_SECONDS, else the
        // default, 0 none: a batch has no process cap, and a call waiting for a silent host ends there)
        if crate::hostcall::configured() && parsed.max_wall_seconds.is_none() {
            parsed.max_wall_seconds = Some(crate::watchdog::checked_cap_seconds(None, parsed.seconds)?);
        }
        let (done, emulator) = execute_with(&parsed, host, false, false)?;
        let output_capped = emulator.engine.state.borrow().output.cap_exceeded
            || emulator.engine.peer_server().is_some_and(|(_, s)| s.state.borrow().output.cap_exceeded);
        let deps = if dependencies {
            let mut list: Vec<String> = modules::read_files(&emulator.engine).into_iter().collect();
            crate::sort::ord(&mut list);
            Some(list)
        } else {
            None
        };
        #[cfg(feature = "bundles")]
        project::model_assets::stop(&emulator.engine);
        crate::animation::source::stop(&emulator.engine);
        drop(emulator);
        if output_capped {
            return Err("job output exceeded per-job output cap".into());
        }
        Ok((done, deps))
    })
}

/// A profile's directory when `--profile-out` names none: `<out>/profile` for a recording, else `r-engine-profile` in state
/// for a standalone run or in the current folder for a host.
fn default_profile_dir(args: &[String], record: bool) -> PathBuf {
    let value = |key: &str| args.iter().position(|a| a == key).and_then(|i| args.get(i + 1)).cloned();
    // A standalone recording takes its output folder the way `parse` does. A host keeps the order and aliases it always
    // had here, which `parse` does not share.
    let output_flags: &[&str] = if crate::is_standalone_binary() { &["--dir", "--out", "--dump-scene"] } else { &["--out", "--dir"] };
    let recording_out = output_flags.iter().find_map(|flag| value(flag)).filter(|_| record);
    match recording_out {
        Some(out) => PathBuf::from(out).join("profile"),
        None => crate::default_output_path("r-engine-profile"),
    }
}

/// The process's own guards for a run of `args` (watchdog.rs), counted from `started`: the wall-clock cap
/// (`--max-wall-seconds <n>`, else `R_ENGINE_MAX_WALL_SECONDS`, else 10 minutes plus 20 s per `--seconds`; 0 turns it off; exit
/// 124) and the exit when the parent process is gone (exit 125; `--no-parent-watch` or `R_ENGINE_PARENT_WATCH=0` keep running).
/// Once per process: a `--service` client that runs the command itself after all has them already.
pub fn guard_process(command: &str, args: &[String], started: std::time::Instant) -> Result<(), String> {
    static GUARDED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let value = |key: &str| args.iter().position(|a| a == key).and_then(|i| args.get(i + 1));
    let number = |key: &str| -> Result<Option<f64>, String> {
        value(key).map(|text| text.parse::<f64>().ok().filter(|n| n.is_finite() && *n >= 0.0).ok_or_else(|| format!("{key}: not a number of seconds"))).transpose()
    };
    let cap = number("--max-wall-seconds")?;
    let seconds = number("--seconds")?.unwrap_or(3.0);
    // (the flag, else R_ENGINE_MAX_WALL_SECONDS, else the default, checked once: what is no cap fails the command before it runs)
    let cap = crate::watchdog::checked_cap_seconds(cap, seconds)?;
    if GUARDED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return Ok(());
    }
    crate::watchdog::cap_run(command, cap, seconds, started);
    if !args.iter().any(|arg| arg == "--no-parent-watch") {
        crate::watchdog::watch_parent(command);
    }
    Ok(())
}

/// The options of `r-engine record` (`record`: `--out` is required) or `r-engine run`.
pub fn parse(args: &[String], record: bool) -> Result<RecordArgs, String> {
    let mut engine = launch::parse(args)?;
    if engine.mode.is_none() {
        engine.mode = Some("play".into());
    }
    if engine.place.is_none() && engine.roots.is_empty() {
        engine.place = Some("game".into());
    }
    let value = |key: &str| args.iter().position(|a| a == key).and_then(|i| args.get(i + 1)).cloned();
    let loopback = engine.run_context.as_deref() == Some("loopback");
    // (a loopback run without a harness boots both sides from the place's own scripts: an empty path)
    let harness = match value("--harness") {
        Some(harness) => harness,
        None if loopback => String::new(),
        None => return Err("--harness <file.luau> is required".into()),
    };
    let latency = value("--latency")
        .map(|text| text.parse::<u32>().ok().filter(|frames| *frames >= 1).ok_or("--latency: a whole number of frames, 1 or more"))
        .transpose()?;
    if latency.is_some() && !loopback {
        return Err("--latency is a loopback run's (--run-context loopback)".into());
    }
    let receive_buffer = args.iter().any(|a| a == "--receive-buffer");
    if receive_buffer && !loopback {
        return Err("--receive-buffer is a loopback run's (--run-context loopback)".into());
    }
    let (record_server, record_client) = match value("--record-side").as_deref() {
        None | Some("client") => (false, None),
        Some(side) if !(loopback && record) && (side == "server" || side.starts_with("client:")) => return Err("--record-side is a loopback recording's (record --run-context loopback)".into()),
        Some("server") => (true, None),
        // (a client by its player's user id: a whole number, as a profile's identity.userId is)
        Some(side) if side.starts_with("client:") => {
            let id = side["client:".len()..].trim();
            let user = id.parse::<i64>().ok().filter(|user| user.unsigned_abs() <= 9007199254740992).ok_or_else(|| format!("--record-side client:<userId> takes a whole number of a user id, not {id}"))?;
            (false, Some(user as f64))
        }
        Some(other) => return Err(format!("--record-side must be client, client:<userId> or server, not {other}")),
    };
    let out = value("--dir").or_else(|| value("--out")).or_else(|| value("--dump-scene")).map(PathBuf::from);
    if record && out.is_none() {
        return Err("--out <dir> is required".into());
    }
    let number = |key: &str, default: f64| -> Result<f64, String> {
        match value(key) {
            Some(text) => text.parse::<f64>().map_err(|_| format!("{key}: not a number")).and_then(|n| if n > 0.0 && n.is_finite() { Ok(n) } else { Err(format!("{key} must be positive")) }),
            None => Ok(default),
        }
    };
    let seconds = number("--seconds", 3.0)?;
    let fps = number("--fps", 60.0)?;
    let context = match value("--context") {
        Some(spec) => {
            let text = if spec.trim_start().starts_with('{') { spec } else { std::fs::read_to_string(&spec).map_err(|e| format!("--context {spec}: {e}"))? };
            let decoded = crate::lune_json::decode(&text).map_err(|e| format!("--context: {e}"))?;
            if !decoded.is_object() {
                return Err("--context must be a JSON object".into());
            }
            Some(decoded)
        }
        None => None,
    };
    // (the scene: which bundles the last run like it imported, decoded ahead the next time; a loopback run's and a plain one's of
    // one harness are scenes apart)
    let scene = json!([if harness.is_empty() { String::new() } else { std::path::absolute(&harness).unwrap_or_else(|_| PathBuf::from(&harness)).to_string_lossy().into_owned() }, engine.place, engine.roots, context, engine.run_context]).to_string();
    let model_assets = project::ModelAssetsOverride {
        mount: value("--assets-at"),
        prefixes: value("--assets").map(|list| list.split(',').map(|p| p.trim().trim_matches('/').to_string()).filter(|p| !p.is_empty()).collect()),
        scene: Some(scene),
    };
    let animations = args
        .iter()
        .enumerate()
        .filter(|(_, arg)| *arg == "--animations")
        .filter_map(|(index, _)| args.get(index + 1))
        .flat_map(|list| list.split(';').filter(|dir| !dir.is_empty()).map(|dir| PathBuf::from(launch::absolute(dir))).collect::<Vec<_>>())
        .collect();
    let frame_times = value("--frame-times").map(|path| read_frame_times(&path)).transpose()?;
    let script_timeout = value("--script-timeout")
        .map(|text| text.parse::<f64>().ok().filter(|n| n.is_finite() && *n >= 0.0).ok_or("--script-timeout: not a number of seconds"))
        .transpose()?;
    let script_timeouts = value("--max-script-timeouts").map(|text| text.parse::<u32>().map_err(|_| "--max-script-timeouts: not a count")).transpose()?;
    let max_wall_seconds = value("--max-wall-seconds")
        .map(|text| text.parse::<f64>().ok().filter(|n| n.is_finite() && *n >= 0.0).ok_or("--max-wall-seconds: not a number of seconds"))
        .transpose()?;
    // (one too long for a deadline is refused here, where a batch job would otherwise reach the watchdog with it)
    let max_wall_seconds = max_wall_seconds.map(|cap| crate::watchdog::checked_cap(cap, "--max-wall-seconds")).transpose()?;
    let max_output_bytes = value("--max-output-bytes")
        .map(|text| text.parse::<usize>().ok().filter(|&n| n > 0).ok_or("--max-output-bytes: not a positive byte count"))
        .transpose()?;
    let timing_check = record && (args.iter().any(|arg| arg == "--timing-check") || crate::env_track::var(crate::env_track::Key::R_ENGINE_TIMING_CHECK).as_deref() == Some("1"));
    Ok(RecordArgs { engine, harness, harness_text: None, out, seconds, fps, context, model_assets, animations, frame_times, script_timeout, script_timeouts, max_wall_seconds, max_output_bytes, timing_check, clock_probe: None, latency, record_server, record_client, receive_buffer })
}

/// The exit code of a run whose status is `error` (its harness or a frame failed), with its summary printed and
/// written as any run's: a caller that checks the exit code first sees the failure (docs/cli.md "Exit codes")
pub const EXIT_RUN_ERROR: i32 = 1;

/// What a command produced: the summary (printed on stdout) and its status line (stderr).
pub struct Done {
    pub summary: Json,
    pub line: String,
    /// The harness called Context.Checkpoint where a run may be prepared up to (record/prepare.rs)
    pub checkpoint: bool,
    /// The harness has Prepare: its checkpoint comes before it sees `--context`, `--seconds`, `--fps`
    pub split: bool,
    /// Its checkpoint came between frames (Context.FrameCheckpoint): a prepared run is for its `--fps`
    pub framed: bool,
    /// The command's exit code: 0, [`EXIT_RUN_ERROR`] when the run's status is `error`, or
    /// [`crate::watchdog::EXIT_SCRIPT_TIMEOUTS`] / [`crate::watchdog::EXIT_ORPHANED`] when stopped
    pub code: i32,
    /// Why a run prepared up to its checkpoint would fail the same way (it read a mesh, an image... first)
    pub unpreparable: Option<String>,
    /// A run's output lines when they went to a temporary file as they came (the command line's
    /// `r-engine run`): the summary's `output` is empty and [`Done::print`] writes them into it
    pub output: Option<std::fs::File>,
}

impl Done {
    /// Writes the summary as one line of JSON, as `println!` of `serde_json::to_string` does, with
    /// the lines of a spooled `output` in its array: the same bytes as the summary holding them.
    pub fn print(self, out: &mut impl std::io::Write) -> std::io::Result<()> {
        use std::io::Write;
        let text = serde_json::to_string(&self.summary).unwrap_or_default();
        let mut out = std::io::BufWriter::with_capacity(1 << 16, out);
        // (keys and strings are escaped: `"output":[]` is the key and its empty array)
        match (self.output, text.find("\"output\":[]")) {
            (Some(mut lines), Some(at)) => {
                let inside = at + "\"output\":[".len();
                out.write_all(text[..inside].as_bytes())?;
                std::io::copy(&mut lines, &mut out)?;
                out.write_all(text[inside..].as_bytes())?;
            }
            _ => out.write_all(text.as_bytes())?,
        }
        out.write_all(b"\n")?;
        out.flush()
    }
}

/// Runs `record` (or `run`) with the engine of `args` (the host's) and its project mounted.
/// Returns what it produced and the emulator, which the caller drops ([`Emulator`]'s teardown)
/// or, about to exit, [`release`]s.
///
/// Module chunks stay interpreted ([`modules::interpret_modules`]), and the module files the
/// last run of the same harness and project read are read and compiled to bytecode on other
/// threads while the engine starts and mounts ([`modules::Prefetch`]; the list is kept in the
/// state dir, `record/<key>.txt`, after each run).
pub fn execute(args: &RecordArgs, host: &Host, record: bool) -> Result<(Done, Emulator), String> {
    execute_with(args, host, record, false)
}

/// [`execute`]; with `spool`, the output lines go to a temporary file as they come instead of being
/// kept: a run's as it prints them ([`Done::output`]), a recording's as events.json holds them
/// ([`Recorder::write`]).
pub(crate) fn execute_with(args: &RecordArgs, host: &Host, record: bool, spool: bool) -> Result<(Done, Emulator), String> {
    let (emulator, history) = start(args, host, false)?;
    if spool {
        let mut state = emulator.engine.state.borrow_mut();
        if record {
            state.output.spool_as(super::event_line, b",\n");
        } else {
            state.output.spool();
        }
    }
    let mut done = if record { record_in(&emulator, args, host)? } else { run_in(&emulator, args, host)? };
    // (the script timeouts the run had, and those host time fired alone: a profile's two passes are compared by them)
    if let Some(timeout) = emulator.engine.state.borrow().sched.timeout.as_ref().filter(|timeout| timeout.timeouts() > 0) {
        done.summary["script_timeouts"] = json!(timeout.timeouts());
        done.summary["host_backstop_timeouts"] = json!(timeout.host_timeouts());
    }
    finished(&emulator, &history);
    // (a profile reads the VM while it still runs)
    crate::profiler::collect(&emulator.lua);
    // (a recording with a host, Context.HostCall's, talks to it once: the check's probes would record it again, each talking to
    // the host as the recording did, so they are skipped, said in the summary's `timing` and the status line)
    let done = if record && args.timing_check && args.clock_probe.is_none() && crate::hostcall::configured() {
        // (skipped: record_done said so)
        done
    } else if record && args.timing_check && args.clock_probe.is_none() {
        check_timing(args, host, done)
    } else {
        done
    };
    Ok((done, emulator))
}

/// What a run ends with: the profile's bundle counts, and the history saved.
pub(crate) fn finished(emulator: &Emulator, history: &History) {
    if crate::timing::enabled() {
        let state = emulator.engine.state.borrow();
        let imported: usize = state.project.imports.iter().map(|import| import.len()).sum();
        crate::timing::tally("bundles: instances imported", imported as u64);
        crate::timing::tally("bundles: instances made", state.project.lazy_made as u64);
    }
    history.save(&emulator.engine);
}

/// The engine of `args` with its project mounted, and the history of the harness's last run. With
/// `listings`, the mount keeps the directory listings it made (record/prepare.rs checks them again).
pub(crate) fn start(args: &RecordArgs, host: &Host, listings: bool) -> Result<(Emulator, History), String> {
    let prepared = crate::timing::time("prepare", || launch::prepare(&args.engine, &host.repo))?;
    // (a loopback run's two sides require the same modules, and a native run may reload modules through debug.loadmodule:
    // each file is compiled once, its bytecode reused)
    if prepared.options.run_context == crate::RunContext::Loopback || prepared.options.native {
        modules::share_compiled_modules();
    }
    let history = History::new(host, args, &prepared.place_roots());
    // (a process that keeps compiled modules compiles the ones it lacks into them)
    let prefetch = if modules::is_batch_frozen() {
        None
    } else {
        match &history.modules {
            Some(files) if modules::reusing_compiled_modules() => {
                modules::precompile(files.clone());
                None
            }
            Some(files) => Some(modules::Prefetch::start_in(&prepared.options.repo, files.clone())),
            None => None,
        }
    };
    let mut options = prepared.options.clone();
    options.clock_probe = args.clock_probe;
    let spec = mount::ProjectSpec {
        roots: prepared.roots.clone(),
        snapshots: args.engine.snapshots.clone(),
        snapshot_dir: prepared.snapshot_dir.clone(),
        mounts: prepared.mounts.clone(),
        model_assets: args.model_assets.clone(),
        rojo: prepared.rojo.clone(),
        place: prepared.place_file.clone(),
    };
    if options.run_context == crate::RunContext::Loopback {
        return start_loopback(args, host, &options, &spec, prefetch, listings).map(|emulator| (emulator, history));
    }
    modules::warm_engine_luau(&options.repo, options.server(), false);
    let place_roots = spec.place_roots();
    let prescan = crate::project::Prescan::start_early(&spec.roots, &place_roots);
    let engine = crate::timing::time("engine (reflection)", || (host.new_engine)(options))?;
    if let Some(prefetch) = prefetch {
        modules::use_prefetch(&engine, prefetch);
    }
    if !engine.options.native {
        modules::interpret_modules(&engine);
    }
    // AnimationTracks play their keyframes: the directories given, the download cache, the asset worker
    crate::animation::enable(&engine, crate::animation::Loading { directories: args.animations.clone(), download: true });
    if listings {
        engine.state.borrow_mut().project.listings = Some(Vec::new());
    }
    let emulator = Emulator::start_with_prescan(engine, &spec, prescan)?;
    crate::luau_profile::install(&emulator.lua);
    // Roblox's script execution timeout (watchdog.rs): a script that never yields errors instead of spinning for good
    let limit = crate::watchdog::script_timeout_seconds(args.script_timeout);
    // (the thread's CPU time past HOST_BACKSTOP times the limit fires it too, and wall time past the run's cap)
    let wall_cap = args.max_wall_seconds.filter(|&cap| cap > 0.0).unwrap_or(f64::INFINITY);
    let timeout = crate::watchdog::ScriptTimeout::install_with(&emulator.lua, &emulator.engine, limit, crate::watchdog::stop_after(args.script_timeouts), crate::watchdog::HOST_BACKSTOP, wall_cap);
    {
        let mut state = emulator.engine.state.borrow_mut();
        state.sched.timeout = timeout;
        if let Some(cap) = args.max_output_bytes {
            state.output.set_byte_cap(cap);
        }
    }
    wall_cap_from(&emulator.engine, Some(job_started().unwrap_or_else(std::time::Instant::now)));
    wall_cap_looked_at(&emulator.engine);
    Ok((emulator, history))
}

/// A loopback run's pair (src/loopback): the server's engine with the project mounted, as a server run mounts it, then the
/// client's engine started (Engine.Start only: its DataModel comes from the server at the join; its engine Luau interpreted,
/// which is not charged, so no output changes, and nothing compiled to native code), each with the script timeout; the
/// client's Emulator, which holds the server.
fn start_loopback(args: &RecordArgs, host: &Host, options: &crate::Options, spec: &mount::ProjectSpec, prefetch: Option<std::sync::Arc<modules::Prefetch>>, listings: bool) -> Result<Emulator, String> {
    use crate::loopback::{self, Side};
    let limit = crate::watchdog::script_timeout_seconds(args.script_timeout);
    let prefetch = std::cell::RefCell::new(prefetch);
    let loopback_spec = loopback::Spec { latency: args.latency.unwrap_or(1), record_server: args.record_server, receive_buffer: args.receive_buffer };
    let client = loopback::start(&*host.new_engine, options, spec, loopback_spec, &|engine, side| {
        if side == Side::Server {
            if let Some(prefetch) = prefetch.borrow_mut().take() {
                modules::use_prefetch(engine, prefetch);
            }
            if listings {
                engine.state.borrow_mut().project.listings = Some(Vec::new());
            }
        }
        crate::animation::enable(engine, crate::animation::Loading { directories: args.animations.clone(), download: true });
    })?;
    crate::luau_profile::install(&client.lua);
    let (server_lua, server) = client.engine.peer_server().ok_or("not a loopback client")?;
    // (`--record-side client:<userId>`: a client of the run's, by its player; the first's is the client's own recording)
    if let Some(user) = args.record_client {
        let first = client.engine.options.profile.identity.user_id();
        let others = client.engine.other_clients();
        if user != first && !others.iter().any(|(_, engine)| engine.options.profile.identity.user_id() == user) {
            let ids: Vec<String> = std::iter::once(first).chain(others.iter().map(|(_, engine)| engine.options.profile.identity.user_id())).map(|id| format!("{id}")).collect();
            return Err(format!("--record-side client:{user}: no client of the run is user {user} (its clients: {})", ids.join(", ")));
        }
        if user != first
            && let Some(link) = client.engine.peer.borrow().as_ref()
        {
            link.record.set(Some(user));
        }
    }
    // (the thread's CPU time past HOST_BACKSTOP times the limit fires it too, and wall time past the run's cap)
    let wall_cap = args.max_wall_seconds.filter(|&cap| cap > 0.0).unwrap_or(f64::INFINITY);
    let others = client.engine.other_clients();
    for (lua, engine) in [(&server_lua, &server), (&*client.lua, &client.engine)].into_iter().chain(others.iter().map(|(lua, engine)| (lua, engine))) {
        let timeout = crate::watchdog::ScriptTimeout::install_with(lua, engine, limit, crate::watchdog::stop_after(args.script_timeouts), crate::watchdog::HOST_BACKSTOP, wall_cap);
        let mut state = engine.state.borrow_mut();
        state.sched.timeout = timeout;
        if let Some(cap) = args.max_output_bytes {
            state.output.set_byte_cap(cap);
        }
    }
    // (the client's watch and, through its link, the server's)
    wall_cap_from(&client.engine, Some(job_started().unwrap_or_else(std::time::Instant::now)));
    wall_cap_looked_at(&client.engine);
    Ok(client)
}

/// Ends an emulator in a process that exits next: the bundle worker is stopped and the rest is
/// left to the operating system, which frees it at once (a recording's teardown took ~0.3 s).
pub fn release(emulator: Emulator) {
    #[cfg(feature = "bundles")]
    project::model_assets::stop(&emulator.engine);
    crate::animation::source::stop(&emulator.engine);
    std::mem::forget(emulator);
}

/// One recording: the project, the harness, the frames, the files. Returns the summary.
pub fn record(args: &RecordArgs, host: &Host) -> Result<Json, String> {
    let (done, emulator) = execute(args, host, true)?;
    eprintln!("{}", done.line);
    drop(emulator);
    Ok(done.summary)
}

fn record_in(emulator: &Emulator, args: &RecordArgs, host: &Host) -> Result<Done, String> {
    let recorder = Recorder::install(&crate::loopback::recorded(&emulator.engine), args.fps);
    recorder.set_frame_times(args);
    // (a timing check compares the work each frame did between the recording and its probes)
    if args.timing_check || args.clock_probe.is_some() {
        recorder.track_work();
    }
    let ran = run(&emulator.lua, &emulator.engine, args, Some(&recorder))?;
    record_done(emulator, args, host, &recorder, ran, emulator.project.started)
}

/// A recording's files and summary once its frames ran; its status line counts from `started`.
pub(crate) fn record_done(emulator: &Emulator, args: &RecordArgs, host: &Host, recorder: &Recorder, ran: Ran, started: std::time::Instant) -> Result<Done, String> {
    let out = args.out.clone().ok_or("--out <dir> is required")?;
    let engine = &emulator.engine;
    let mut extra = Map::new();
    extra.insert("status".into(), json!(ran.status));
    if let Some(failure) = &ran.failure {
        extra.insert("failure".into(), json!(failure));
    }
    extra.insert("harness".into(), json!(ran.harness.to_string_lossy()));
    extra.insert("mode".into(), json!(engine.options.mode));
    // (the client profile the run started with, where a profile layer gave one: client_profile.rs)
    if !engine.options.profile.sources.is_empty() {
        extra.insert("clientProfile".into(), engine.options.profile.summary());
    }
    if ran.done {
        extra.insert("done".into(), json!(true));
    }
    if engine.options.server() {
        extra.insert("runContext".into(), json!("server"));
    }
    if let Some(loopback) = crate::loopback::summary(engine) {
        extra.insert("runContext".into(), json!("loopback"));
        extra.insert("loopback".into(), loopback);
    }
    extra.insert("out".into(), json!(std::path::absolute(&out).unwrap_or(out.clone()).to_string_lossy()));
    // (a service's job whose client has gone: nobody reads its files)
    if ran.code == crate::watchdog::EXIT_ORPHANED {
        extra.insert("frames".into(), json!(ran.frames + 1));
        let line = format!("{}: record {}; {} frames; not written: {}", host.name, ran.status, ran.frames + 1, crate::watchdog::CALLER_GONE);
        return Ok(Done { summary: Json::Object(extra), line, checkpoint: ran.checkpoint, split: ran.split, framed: ran.framed, code: ran.code, unpreparable: ran.unchecked.clone(), output: None });
    }
    let unemulated = unemulated(engine);
    let used = unemulated_count(&unemulated);
    if let Some(list) = unemulated {
        extra.insert("unemulated".into(), list);
    }
    // (a recording with a host, Context.HostCall's, has no timing check: its probes would record it again, talking to the host
    // each time. Said in the summary, written with it, and in timing.json, whose failed write fails the recording)
    let skipped_timing = (args.timing_check && args.clock_probe.is_none() && crate::hostcall::configured()).then(|| json!({ "hinges": Json::Null, "skipped": TIMING_SKIPPED }));
    if let Some(verdict) = &skipped_timing {
        extra.insert("timing".into(), verdict.clone());
    }
    let summary = crate::timing::time("write", || recorder.write(engine, &out, extra))?;
    if let Some(verdict) = &skipped_timing {
        let file = out.join("timing.json");
        std::fs::write(&file, serde_json::to_string_pretty(verdict).unwrap_or_default()).map_err(|error| format!("{}: {error}", file.display()))?;
    }
    let mut line = format!(
        "{}: record {}; {} frames; {} instances; {} errors{used}; {:.2}s -> {}",
        host.name,
        ran.status,
        ran.frames + 1,
        summary["instances"],
        summary["errors"],
        started.elapsed().as_secs_f64(),
        out.display()
    );
    if skipped_timing.is_some() {
        line.push_str(&format!("; timing check {TIMING_SKIPPED}"));
    }
    Ok(Done { summary, line, checkpoint: ran.checkpoint, split: ran.split, framed: ran.framed, code: ran.code, unpreparable: ran.unchecked.clone(), output: None })
}

/// `r-engine run`: the harness run without a recording. Returns the status and the output.
pub fn run_only(args: &RecordArgs, host: &Host) -> Result<Json, String> {
    let (done, emulator) = execute(args, host, false)?;
    eprintln!("{}", done.line);
    drop(emulator);
    Ok(done.summary)
}

fn run_in(emulator: &Emulator, args: &RecordArgs, host: &Host) -> Result<Done, String> {
    let ran = run(&emulator.lua, &emulator.engine, args, None)?;
    run_done(emulator, args, host, ran, emulator.project.started)
}

/// A run's summary once its frames ran; its status line counts from `started`.
pub(crate) fn run_done(emulator: &Emulator, args: &RecordArgs, host: &Host, ran: Ran, started: std::time::Instant) -> Result<Done, String> {
    let engine = &emulator.engine;
    let spooled = engine.state.borrow_mut().output.take_spool();
    let state = engine.state.borrow();
    let output: Vec<Json> = state.output.entries.iter().map(crate::output::Entry::json).collect();
    let mut errors = output.iter().filter(|line| line["kind"] == "error").count();
    let mut lines = output.len();
    if let Some(spool) = &spooled {
        // (none are kept beside a spool: `output` is empty)
        errors += spool.errors();
        lines += spool.lines();
    }
    let unemulated = unemulated(engine);
    let used = unemulated_count(&unemulated);
    let line = format!("{}: run {}; {} frames; {lines} output lines; {errors} errors{used}; {:.2}s", host.name, ran.status, ran.frames + 1, started.elapsed().as_secs_f64());
    let mut summary = json!({
        "status": ran.status,
        "harness": ran.harness.to_string_lossy(),
        "mode": engine.options.mode,
        "frames": ran.frames + 1,
        "fps": args.fps,
        "duration": args.seconds,
        "errors": errors,
        "output": output,
    });
    if let Some(scene) = &state.physics {
        summary["physicsClock"] = scene.clock_summary(&state, engine.world().workspace);
    }
    if let Some(timing) = state.physics.as_ref().and_then(|scene| scene.timing_summary()) {
        if let Some((_, server)) = engine.peer_server()
            && let Some(server_timing) = server.state.borrow().physics.as_ref().and_then(|scene| scene.timing_summary())
        {
            summary["physicsTimingBySide"] = json!({ "server": server_timing, "client": &timing });
        }
        summary["physicsTiming"] = timing;
    }
    if let Some(failure) = ran.failure {
        summary["failure"] = json!(failure);
    }
    // (the client profile the run started with, where a profile layer gave one: client_profile.rs)
    if !engine.options.profile.sources.is_empty() {
        summary["clientProfile"] = engine.options.profile.summary();
    }
    if let Some(list) = unemulated {
        summary["unemulated"] = list;
    }
    if ran.done {
        summary["done"] = json!(true);
    }
    if engine.options.server() {
        summary["runContext"] = json!("server");
    }
    if let Some(loopback) = crate::loopback::summary(engine) {
        summary["runContext"] = json!("loopback");
        summary["loopback"] = loopback;
    }
    let output = spooled.map(|spool| spool.finish()).transpose()?;
    Ok(Done { summary, line, checkpoint: ran.checkpoint, split: ran.split, framed: ran.framed, code: ran.code, unpreparable: ran.unchecked.clone(), output })
}

/// A summary's `unemulated` list (crate::output::unemulated): the members the run's scripts used that the engine does not
/// emulate, a loopback client's beside its server's (and a session's other clients'). None (the key left out) when they used none.
fn unemulated(engine: &Rc<crate::Engine>) -> Option<Json> {
    let mut sides = vec![engine.state.borrow().output.unemulated()];
    if let Some((_, server)) = engine.peer_server() {
        sides.push(server.state.borrow().output.unemulated());
    }
    for (_, other) in engine.other_clients() {
        sides.push(other.state.borrow().output.unemulated());
    }
    crate::output::unemulated(&sides)
}

/// The status line's count of [`unemulated`] members (`; 2 unemulated`), empty when there are none.
fn unemulated_count(list: &Option<Json>) -> String {
    match list.as_ref().and_then(Json::as_array) {
        Some(list) => format!("; {} unemulated", list.len()),
        None => String::new(),
    }
}

/// `r-engine serve --warm [engine options, --assets-at, --assets]`: what a first recording of the project
/// reads, made ready in the service that runs it, recording nothing: every harness's last module
/// list (`record/*.txt`) read and compiled into the kept modules, the plans of the bundles the last
/// recordings of this mount imported read into the kept store, and a mount of the project (the
/// scan, the Studio hierarchy, the catalog, Engine.Start) that is dropped. The summary: how many
/// modules and bundles are ready (`modules`, `bundles`), how many of them it read now (`modulesRead`,
/// `bundlesRead`; the rest the service kept already) and how long it took.
pub fn warm(args: &[String], host: &Host) -> Result<Json, String> {
    let started = std::time::Instant::now();
    let args = launch::split_equals(args);
    let mut engine_args = launch::parse(&args)?;
    if engine_args.mode.is_none() {
        engine_args.mode = Some("play".into());
    }
    if engine_args.place.is_none() && engine_args.roots.is_empty() {
        engine_args.place = Some("game".into());
    }
    let value = |key: &str| args.iter().position(|a| a == key).and_then(|i| args.get(i + 1)).cloned();
    let model_assets = project::ModelAssetsOverride {
        mount: value("--assets-at"),
        prefixes: value("--assets").map(|list| list.split(',').map(|p| p.trim().trim_matches('/').to_string()).filter(|p| !p.is_empty()).collect()),
        scene: None,
    };
    let prepared = launch::prepare(&engine_args, &host.repo)?;
    let files = project_module_lists(&crate::state_dir(&host.repo).join("record"), &prepared.place_roots());
    let files: Vec<String> = files.into_iter().filter(|file| crate::files::is_file(std::path::Path::new(file))).collect();
    let modules_read = modules::precompile_now(&files);
    let engine = (host.new_engine)(prepared.options.clone())?;
    #[cfg(feature = "bundles")]
    let (bundles, bundles_read) = project::model_assets::warm(&host.repo, &prepared.place_roots(), &model_assets, &engine.reflection);
    #[cfg(not(feature = "bundles"))]
    let (bundles, bundles_read) = (0, 0);
    let spec = mount::ProjectSpec { roots: prepared.roots.clone(), snapshots: engine_args.snapshots.clone(), snapshot_dir: prepared.snapshot_dir.clone(), mounts: prepared.mounts.clone(), model_assets, rojo: prepared.rojo.clone(), place: prepared.place_file.clone() };
    let emulator = Emulator::start(engine, &spec)?;
    #[cfg(feature = "bundles")]
    project::model_assets::stop(&emulator.engine);
    drop(emulator);
    Ok(json!({ "warm": true, "modules": files.len(), "modulesRead": modules_read, "bundles": bundles, "bundlesRead": bundles_read, "seconds": started.elapsed().as_secs_f64() }))
}

/// The files in the [`History`] lists of `roots`' project, for a warm-up; lists of removed checkouts are deleted
fn project_module_lists(directory: &std::path::Path, roots: &[String]) -> Vec<String> {
    use std::io::BufRead;
    // (compared as the lists write them, with forward slashes; Windows paths ignore case)
    let key = |path: &str| {
        let path = path.replace('\\', "/");
        let path = path.trim_end_matches('/');
        if cfg!(windows) { path.to_ascii_lowercase() } else { path.to_string() }
    };
    let mut prefixes: Vec<String> = roots.iter().map(|root| format!("{}/", key(root))).collect();
    prefixes.extend(roots.iter().filter_map(|root| std::path::Path::new(root).parent()).map(|project| format!("{}/external/", key(&project.to_string_lossy()))));
    let ours = |line: &str| {
        let line = key(line);
        prefixes.iter().any(|prefix| line.starts_with(prefix.as_str()))
    };
    let mut files = rustc_hash::FxHashSet::default();
    let Ok(entries) = std::fs::read_dir(directory) else { return Vec::new() };
    for entry in entries.flatten().filter(|entry| entry.path().extension().is_some_and(|extension| extension == "txt")) {
        let Ok(file) = std::fs::File::open(entry.path()) else { continue };
        let mut lines = std::io::BufReader::new(file).lines().map_while(Result::ok).filter(|line| !line.is_empty());
        let Some(first) = lines.next() else { continue };
        if ours(&first) {
            files.extend(std::iter::once(first).chain(lines).filter(|line| ours(line)));
        } else if std::path::Path::new(&first).parent().is_some_and(|folder| !folder.is_dir()) {
            drop(lines);
            let _ = std::fs::remove_file(entry.path());
        }
    }
    let mut list: Vec<String> = files.into_iter().collect();
    crate::sort::ord(&mut list);
    list
}

/// What the last run of a harness against a project read, kept in the state dir
/// (`record/<key>.txt`, one module file a line): the next run reads and compiles those files
/// ahead. A guess only (a file read differently is read as usual).
pub(crate) struct History {
    path: PathBuf,
    modules: Option<Vec<String>>,
}

impl History {
    fn new(host: &Host, args: &RecordArgs, roots: &[String]) -> History {
        use std::hash::{Hash, Hasher};
        let mut hasher = rustc_hash::FxHasher::default();
        std::path::absolute(&args.harness).unwrap_or_else(|_| PathBuf::from(&args.harness)).hash(&mut hasher);
        roots.hash(&mut hasher);
        let path = crate::state_dir(&host.repo).join("record").join(format!("{:016x}.txt", hasher.finish()));
        let modules = std::fs::read_to_string(&path).ok().map(|text| text.lines().filter(|line| !line.is_empty()).map(str::to_string).collect());
        History { path, modules }
    }

    fn save(&self, engine: &Engine) {
        #[cfg(feature = "bundles")]
        {
            project::model_assets::remember(engine);
            // (a loopback run's bundles are its server's: their imports and tags)
            if let Some((_, server)) = engine.peer_server() {
                project::model_assets::remember(&server);
            }
        }
        let mut files = modules::required_files(engine);
        // (and the sources the run read without requiring them, a harness's Context.ReadSource or a Source read: the next
        // run reads them ahead too, instead of opening each on the script's thread)
        files.extend(sources_read(engine));
        // (a loopback run's server requires most of what both sides do)
        if let Some((_, server)) = engine.peer_server() {
            files.extend(modules::required_files(&server));
            files.extend(sources_read(&server));
        }
        crate::sort::ord(&mut files);
        files.dedup();
        if self.modules.as_ref() == Some(&files) || files.is_empty() {
            return;
        }
        if let Some(directory) = self.path.parent() {
            let _ = std::fs::create_dir_all(directory);
        }
        let _ = crate::files::write_atomic(&self.path, files.join("\n").as_bytes());
    }
}

/// The Luau sources `engine` read ([`modules::read_files`]: required, or read as text), which a run's prefetch can read ahead
fn sources_read(engine: &Engine) -> impl Iterator<Item = String> {
    modules::read_files(engine).into_iter().filter(|path| path.ends_with(".luau") || path.ends_with(".lua"))
}

/// How a harness run went.
pub struct Ran {
    pub status: String,
    pub failure: Option<String>,
    /// Frames stepped after frame 0
    pub frames: u32,
    pub harness: PathBuf,
    /// The harness called Context.Checkpoint on its own thread before it first yielded
    pub checkpoint: bool,
    /// The harness has Prepare (its Context got the command's fields after its checkpoint)
    pub split: bool,
    /// Its checkpoint came between frames (Context.FrameCheckpoint): a run prepared up to it is for `--fps`
    pub framed: bool,
    /// The command's exit code ([`Done::code`])
    pub code: i32,
    /// A script printed `@done`: the frames ended there, before `--seconds`
    pub done: bool,
    /// What it read before its checkpoint that a prepared run cannot check ([`Done::unpreparable`])
    pub unchecked: Option<String>,
}

/// What a harness with Prepare sees only after its checkpoint: the `--context` fields, Seconds and
/// Fps. A prepared run's job puts its own in before the run goes on (record/prepare.rs).
#[derive(Clone, Default)]
pub(crate) struct Late {
    context: Option<Json>,
    seconds: f64,
    fps: f64,
}

impl Late {
    pub fn of(args: &RecordArgs) -> Late {
        Late { context: args.context.clone(), seconds: args.seconds, fps: args.fps }
    }
}

/// What Context.Checkpoint and the run share: whether this run parks there (record/prepare.rs), the
/// harness's thread, whether its first resumption is still running, and what happened.
#[derive(Default)]
pub(crate) struct Checkpoint {
    park: std::cell::Cell<bool>,
    armed: std::cell::Cell<bool>,
    harness: std::cell::RefCell<Option<LuaThread>>,
    reached: std::cell::Cell<bool>,
    parked: std::cell::Cell<bool>,
    /// The harness has Prepare
    split: std::cell::Cell<bool>,
    /// The command's fields, Seconds and Fps, as the harness's Context gets them
    late: std::cell::RefCell<Late>,
    /// The harness waits at Context.FrameCheckpoint for the run to resume it before the next frame
    between: std::cell::Cell<bool>,
    /// Its checkpoint was Context.FrameCheckpoint after frames
    framed: std::cell::Cell<bool>,
    /// What the run read before its checkpoint that a prepared run cannot check (crate::files::unchecked)
    unchecked: std::cell::RefCell<Option<String>>,
}

/// A harness started: its call, its path, and its checkpoint (parked there or not).
pub(crate) struct Begun {
    harness_call: crate::lua::globals::Call,
    harness: PathBuf,
    checkpoint: Rc<Checkpoint>,
    starting: crate::timing::Timer,
    /// Parked between frames: where the frames prepared ahead stopped
    framed: Option<Steps>,
}

impl Begun {
    /// Whether the harness waits at its checkpoint ([`finish_run`] goes on from there).
    pub fn parked(&self) -> bool {
        self.checkpoint.parked.get()
    }

    /// Whether the harness has Prepare: what ran up to its checkpoint saw nothing of [`Late`].
    pub fn split(&self) -> bool {
        self.checkpoint.split.get()
    }

    /// Whether it parked between frames (its frames ran at `--fps`), and how many it stepped
    pub fn framed(&self) -> Option<u32> {
        self.framed.as_ref().map(|steps| steps.stepped)
    }

    /// What the harness's Context gets after the checkpoint (a prepared run's job's own).
    pub fn set_late(&self, late: Late) {
        *self.checkpoint.late.borrow_mut() = late;
    }
}

/// The harness, frame 0, then the frames (each sampled by `recorder`).
pub fn run(lua: &Lua, engine: &Rc<Engine>, args: &RecordArgs, recorder: Option<&Recorder>) -> Result<Ran, String> {
    // (a cap its setup used up ends the run here, before any entry of its harness, either side's, or a place's script runs)
    if let Some(cap) = cap_spent_in_setup(engine, args) {
        let failure = format!("reached its wall-clock cap ({cap} s) in its setup: none of its harness ran");
        engine.output("error", failure.clone(), None);
        if let Some(recorder) = recorder {
            recorder.sample(&crate::loopback::recorded(engine), 0);
        }
        let harness = if args.harness.is_empty() { PathBuf::new() } else { std::path::absolute(&args.harness).unwrap_or_default() };
        return Ok(Ran { status: "error".into(), failure: Some(failure), frames: 0, harness, checkpoint: false, split: false, framed: false, code: crate::watchdog::EXIT_CAP, done: false, unchecked: None });
    }
    if engine.peer.borrow().is_some() {
        return run_loopback(lua, engine, args, recorder);
    }
    let begun = begin_run(lua, engine, args, false)?;
    finish_run(lua, engine, args, recorder, begun)
}

/// A loopback run (src/loopback): the server's harness starts (its `Server`) and runs to its first yield, the player joins,
/// then the client's harness starts (its `Client`) and the frames run, the pair stepped together. When the server's
/// harness held the join (Context.HoldJoin), the server steps alone until it calls Context.Join, and the player joins at
/// that frame's end. The run fails when either side's harness does. A session of several clients (a roster) joins them
/// together and starts each client's `Client` in roster order, the first's last (its frames run the session); it fails when
/// any client's harness does.
fn run_loopback(lua: &Lua, engine: &Rc<Engine>, args: &RecordArgs, recorder: Option<&Recorder>) -> Result<Ran, String> {
    use crate::loopback::{self, Side};
    let (server_lua, server) = engine.peer_server().ok_or("not a loopback client")?;
    let endpoint = engine.loopback().ok_or("not a loopback client")?;
    let bridge = endpoint.bridge.clone();
    // (a run with no harness on either side is a play session's pair: it gets Roblox's default player scripts unless its profile
    // says not: player_scripts.rs)
    let session = args.harness.is_empty();
    let server_begun = begin_side(&server_lua, &server, args, Side::Server, session)?;
    let mut held = Steps::default();
    let schedule = args.frame_schedule();
    if bridge.hold_join.get() && !bridge.join_asked.get() {
        // the server alone, until its harness lets the player in
        scheduler::flush_deferred(&server_lua, &server).map_err(|error| error.to_string())?;
        while held.next < schedule.len() && !bridge.join_asked.get() && !engine.state.borrow().output.done {
            if wall_cap_exceeded(engine, args, held.started).is_some() || engine.state.borrow().output.cap_exceeded {
                break;
            }
            let at = schedule.at(held.next);
            let delta = at - held.previous;
            held.previous = at;
            held.next += 1;
            scheduler::step_one(&server_lua, &server, Some(delta)).map_err(|error| error.to_string())?;
            loopback::replicate::flush(&server, &bridge);
            held.stepped = held.next as u32;
        }
    }
    let ahead = held.next > 0;
    if !ahead || bridge.join_asked.get() {
        crate::timing::time("loopback: join", || loopback::join(lua, engine))?;
    }
    // (a session's other clients: each one's harness started as the first's is, its deferred flush after it; a harness that
    // failed before its first yield fails the run)
    let others = engine.other_clients();
    let others_begun = begin_others(&others, args, bridge.joined.get(), session)?;
    // (a join held to the run's end: the client never joined, and nothing of it runs)
    let mut client_begun = if bridge.joined.get() { begin_side(lua, engine, args, Side::Client, session)? } else { idle_begun(lua, engine)? };
    if ahead {
        client_begun.framed = Some(held);
    }
    let mut ran = finish_run(lua, engine, args, recorder, client_begun)?;
    // (a loopback run is not prepared ahead by a service: v1 runs its jobs cold, so its checkpoint is not reported)
    ran.checkpoint = false;
    let failed = |ran: &mut Ran, side: &Rc<Engine>, call: &crate::lua::globals::Call| -> Result<(), String> {
        if let Some(message) = entry_failure(side, call)? {
            if ran.status == "ok" || ran.status == "yielded" {
                ran.status = "error".into();
            }
            // (the run failed as a failed run does, unless a guard already gave its own code)
            if ran.code == 0 {
                ran.code = EXIT_RUN_ERROR;
            }
            ran.failure.get_or_insert(message);
        }
        Ok(())
    };
    for ((_, other), begun) in others.iter().zip(&others_begun) {
        failed(&mut ran, other, &begun.harness_call)?;
    }
    failed(&mut ran, &server, &server_begun.harness_call)?;
    // (a recorded client that never joined: its recording holds no frame of the session)
    if let Some(user) = args.record_client.filter(|_| !bridge.joined.get()) {
        engine.output("warn", format!("--record-side client:{user}: user {user} never joined (the server held the join to the run's end): the recording holds no frame of the session"), None);
    }
    Ok(ran)
}

/// A host's own loopback client (r-interface's stories, which mount on the client themselves) after [`loopback::link`]: the server's
/// part of the loopback `harness` (`{ Server = ... }`; none: the place's own server scripts) starts on the pair's server
/// as `r-engine run` starts it, then the player joins, at once or, when that harness held the join (Context.HoldJoin), once it
/// calls Context.Join (the server steps alone meanwhile, `frame` seconds a step, `max_frames` at most). An error the
/// harness raises before its first yield is returned; later ones are output lines, as in a run.
///
/// [`loopback::link`]: crate::loopback::link
pub fn begin_server(client_lua: &Lua, client: &Rc<Engine>, harness: Option<&std::path::Path>, frame: f64, max_frames: u32) -> Result<(), String> {
    begin_server_entry(client_lua, client, harness, frame, max_frames)?;
    // (the host's client starts none of the place's scripts: when its profile asks for Roblox's default player scripts, the copies
    // it was sent start now, before the host's story, as a harness's client starts them: player_scripts.rs)
    let joined = client.loopback().is_some_and(|endpoint| endpoint.bridge.joined.get());
    if joined && crate::player_scripts::wanted(client, false) {
        crate::player_scripts::start_on_client(client_lua, client).map_err(|error| error.to_string())?;
    }
    Ok(())
}

/// The harness entries of a host's loopback session of several clients ([`begin_session`]), which the host keeps to the run's
/// last frame: an entry that fails after a yield (a late assertion on another client's screen) fails the run too
pub struct SessionCalls {
    /// The clients' entries, in roster order (the first's first)
    clients: Vec<(Rc<Engine>, crate::lua::globals::Call)>,
    server: (Rc<Engine>, crate::lua::globals::Call),
}

impl SessionCalls {
    /// The entries that failed by now, as at a loopback run's end: each one's error line written on its side's output (the
    /// clients' in roster order, then the server's), and the first one's message; None when none has
    pub fn finish(self) -> Result<Option<String>, String> {
        let mut failure = None;
        for (side, call) in self.clients.iter().chain(std::iter::once(&self.server)) {
            if let Some(message) = entry_failure(side, call)? {
                failure.get_or_insert(message);
            }
        }
        Ok(failure)
    }
}

/// A host's own loopback session of several clients (r-interface's stories, which mount on the first client themselves) after
/// [`loopback::link`] and [`loopback::start_others`]: the server's part of `harness` and the join as [`begin_server`] starts them,
/// then each client's part (`{ Client = ... }`; none: the place's own client scripts, loopback.rs `boot`) as a loopback run starts
/// them: the other clients' in roster order, then the first's, each followed by its deferred flush. A join the server's harness
/// still holds after `max_frames` fails it, as an error a harness entry raises before its first yield on the server does. The
/// entries' calls, for the host to check after its last frame ([`SessionCalls::finish`]).
///
/// [`loopback::link`]: crate::loopback::link
/// [`loopback::start_others`]: crate::loopback::start_others
pub fn begin_session(client_lua: &Lua, client: &Rc<Engine>, harness: Option<&std::path::Path>, frame: f64, max_frames: u32) -> Result<SessionCalls, String> {
    use crate::loopback::Side;
    let (args, server, server_begun) = begin_server_entry(client_lua, client, harness, frame, max_frames)?;
    let bridge = client.loopback().ok_or("not a loopback client")?.bridge.clone();
    if !bridge.joined.get() {
        return Err(format!("the server's harness held the join (Context.HoldJoin) for {max_frames} frames without calling Context.Join: the players never joined"));
    }
    let others = client.other_clients();
    let others_begun = begin_others(&others, &args, true, false)?;
    let first = begin_side(client_lua, client, &args, Side::Client, false)?;
    scheduler::flush_deferred(client_lua, client).map_err(|error| error.to_string())?;
    let clients = std::iter::once((client.clone(), first.harness_call)).chain(others.into_iter().zip(others_begun).map(|((_, engine), begun)| (engine, begun.harness_call))).collect();
    Ok(SessionCalls { clients, server: (server, server_begun.harness_call) })
}

/// A loopback session's other clients' harness entries ([`begin_side`]: their part of the harness, or the place's client scripts;
/// none when the join was held to the run's end), started as the first client's is, in roster order, each followed by its
/// deferred flush
fn begin_others(others: &[(Lua, Rc<Engine>)], args: &RecordArgs, joined: bool, session: bool) -> Result<Vec<Begun>, String> {
    let mut begun = Vec::with_capacity(others.len());
    for (other_lua, other) in others {
        let entry = if joined { begin_side(other_lua, other, args, crate::loopback::Side::Client, session)? } else { idle_begun(other_lua, other)? };
        scheduler::flush_deferred(other_lua, other).map_err(|error| error.to_string())?;
        begun.push(entry);
    }
    Ok(begun)
}

/// A loopback side's harness entry that failed by now (before or after a yield): its error line on `side`'s output, and its message
fn entry_failure(side: &Rc<Engine>, call: &crate::lua::globals::Call) -> Result<Option<String>, String> {
    match call.outcome().map_err(|error| error.to_string())? {
        CallOutcome::Failed(message, trace) => {
            side.output("error", message.clone(), trace);
            Ok(Some(message))
        }
        _ => Ok(None),
    }
}

/// [`begin_server`]: the arguments it ran the server's entry with, the server, and that entry
fn begin_server_entry(client_lua: &Lua, client: &Rc<Engine>, harness: Option<&std::path::Path>, frame: f64, max_frames: u32) -> Result<(RecordArgs, Rc<Engine>, Begun), String> {
    use crate::loopback::{self, Side};
    let (server_lua, server) = client.peer_server().ok_or("not a loopback client")?;
    let bridge = client.loopback().ok_or("not a loopback client")?.bridge.clone();
    let mut words: Vec<String> = vec!["--run-context".into(), "loopback".into(), "--roots".into(), String::new()];
    if let Some(harness) = harness {
        words.extend(["--harness".into(), harness.to_string_lossy().into_owned()]);
    }
    let args = parse(&words, false)?;
    let begun = begin_side(&server_lua, &server, &args, Side::Server, false)?;
    if let CallOutcome::Failed(message, _) = begun.harness_call.outcome().map_err(|error| error.to_string())? {
        return Err(message);
    }
    if bridge.hold_join.get() && !bridge.join_asked.get() {
        scheduler::flush_deferred(&server_lua, &server).map_err(|error| error.to_string())?;
        let mut stepped = 0;
        while stepped < max_frames && !bridge.join_asked.get() {
            scheduler::step_one(&server_lua, &server, Some(frame)).map_err(|error| error.to_string())?;
            loopback::replicate::flush(&server, &bridge);
            stepped += 1;
        }
    }
    if !bridge.hold_join.get() || bridge.join_asked.get() {
        crate::timing::time("loopback: join", || loopback::join(client_lua, client))?;
    }
    Ok((args, server, begun))
}

/// A loopback run's side's harness started: its part of a `{ Server, Client }` harness, or the place's own scripts with no
/// harness (loopback.rs `boot`). `session`: the run is a play session's pair (r-engine's own run with no harness), which gets Roblox's
/// default player scripts unless its profile says not; any other gets them when its profile asks (player_scripts.rs).
fn begin_side(lua: &Lua, engine: &Rc<Engine>, args: &RecordArgs, side: crate::loopback::Side, session: bool) -> Result<Begun, String> {
    use crate::loopback::Side;
    let boots = args.harness.is_empty();
    // (a harness's client starts the copies it was sent before its harness, as a client's own scripts start before a job runs
    // on it; a client that boots the place's own scripts starts them with the rest)
    if side == Side::Client && !boots && crate::player_scripts::wanted(engine, session) {
        crate::player_scripts::start_on_client(lua, engine).map_err(|error| error.to_string())?;
    }
    let defaults = side == Side::Server && crate::player_scripts::wanted(engine, session);
    if defaults {
        crate::player_scripts::prepare(engine);
    }
    let begun = if boots {
        crate::loopback::boot(lua, engine, side)?;
        idle_begun(lua, engine)?
    } else {
        begin_run_as(lua, engine, args, false, Some(side))?
    };
    // (a server puts them into StarterPlayerScripts after its scripts' first resumption and the deferred work it left)
    if defaults && crate::player_scripts::insert(engine) {
        scheduler::flush_deferred(lua, engine).map_err(|error| error.to_string())?;
    }
    Ok(begun)
}

/// A side with no harness of its own: a call that has finished
fn idle_begun(lua: &Lua, engine: &Rc<Engine>) -> Result<Begun, String> {
    let function = crate::lua::lua_fn(lua, |_, ()| Ok(())).map_err(|error| error.to_string())?;
    let call = crate::lua::globals::call(lua, engine, function, LuaMultiValue::new()).map_err(|error| error.to_string())?;
    Ok(Begun { harness_call: call, harness: PathBuf::new(), checkpoint: Rc::new(Checkpoint::default()), starting: crate::timing::start("harness start"), framed: None })
}

/// The harness mounted and started, up to its first yield, or, when `park`, up to its checkpoint
/// (Context.Checkpoint) when it calls it before that: then nothing after the call has run, not even
/// the deferred flush that follows a harness's first resumption.
pub(crate) fn begin_run(lua: &Lua, engine: &Rc<Engine>, args: &RecordArgs, park: bool) -> Result<Begun, String> {
    begin_run_as(lua, engine, args, park, None)
}

/// [`begin_run`] of a loopback run's `side` (its part of the harness), or of a plain run (None)
fn begin_run_as(lua: &Lua, engine: &Rc<Engine>, args: &RecordArgs, park: bool, side: Option<crate::loopback::Side>) -> Result<Begun, String> {
    let lua_error = |error: LuaError| error.to_string();
    let starting = crate::timing::start("harness start");
    let harness = std::path::absolute(&args.harness).map_err(|e| format!("{}: {e}", args.harness))?;
    let module = mount_harness(engine, &harness, args.harness_text.as_deref())?;
    // (the harness's own modules: their records are its own, lua/modules.rs private_realm)
    modules::mark_harness_tree(engine, module);
    let checkpoint = Rc::new(Checkpoint::default());
    checkpoint.park.set(park);
    *checkpoint.late.borrow_mut() = Late::of(args);
    let shared = engine.lua.borrow().shared.clone().ok_or("no shared globals")?;
    // (one line, as it was: error positions name its line 1; Arm notes the harness's thread. The
    // Context is made once the harness says which it gets: with Prepare, one without the command's
    // fields until Prepare has returned and the checkpoint passed, when Fill gives it them)
    let runner: LuaFunction = lua
        .load(
            "local Require, Module, MakeContext, Fill, Arm, Side, Adopt, Vm = ... \
             Arm() \
             local Harness = Require(Module, nil, Vm) \
             if Side ~= nil then \
             assert(type(Harness) == 'table' and (Harness.Server ~= nil or Harness.Client ~= nil), 'a loopback harness returns { Server = function(Context) or { Prepare, Run }, Client = function(Context) or { Prepare, Run } } (either may be left out)') \
             Harness = Harness[Side] \
             if Harness == nil then return end \
             end \
             if type(Harness) == 'table' and Harness.Prepare ~= nil then \
             local Prepare, Run = Harness.Prepare, Harness.Run \
             assert(type(Prepare) == 'function' and type(Run) == 'function', 'a record harness with Prepare returns { Prepare = function(Context), Run = function(Context) }') \
             local Context = MakeContext(true) \
             local Checkpoint = Context.Checkpoint \
             Adopt(Prepare) \
             Prepare(Context) \
             Checkpoint() \
             Fill(Context) \
             Adopt(Run) \
             return Run(Context) \
             end \
             if type(Harness) == 'table' then Harness = Harness.Run end \
             assert(type(Harness) == 'function', 'a record harness returns function(Context) or { Run = function(Context) }') \
             Adopt(Harness) \
             return Harness(MakeContext(false))",
        )
        .set_name("=r-interface.record")
        .set_environment(shared)
        .into_function()
        .map_err(lua_error)?;
    let make_context = {
        let (engine, checkpoint) = (engine.clone(), checkpoint.clone());
        crate::lua::lua_fn(lua, move |lua, split: bool| {
            checkpoint.split.set(split);
            context_table(lua, &engine, &checkpoint, split)
        })
        .map_err(lua_error)?
    };
    let fill = {
        let checkpoint = checkpoint.clone();
        crate::lua::lua_fn(lua, move |lua, context: LuaTable| fill_context(lua, &context, &checkpoint.late.borrow())).map_err(lua_error)?
    };
    let require: LuaFunction = engine.prelude().exports.get("Require").map_err(lua_error)?;
    let module_value = instance_value(lua, engine, module).map_err(lua_error)?;
    // (the VM the harness runs in and the context its thread carries, from before its module is required: at `--identity 4` in
    // play the Studio VM and identity 4 from the chunk's first line, as the command bar runs its code; lua/vms.rs)
    let owner = crate::lua::vms::harness_owner(engine);
    // (Studio's own code finds what a playtest's DataModel holds for it from the start: services/studio_view.rs)
    crate::services::studio_view::make_start(engine);
    // (in the game's VM, the harness's own realm: its module and those of its tree are its alone, lua/modules.rs private_realm)
    let vm = match crate::lua::vms::harness_vm(engine) {
        crate::lua::vms::Vm::Game => crate::lua::modules::private_realm_value(),
        vm => crate::lua::vms::to_lua(vm),
    };
    // (the harness's thread is the harness's from its first line: its globals an environment of the mounted harness module in its
    // realm, before anything of the harness's export is looked up, so what a metatable of it runs while the runner selects the entry
    // (an __index for a side, Prepare or Run) runs as the harness's, its scheduled requires included. Adopt then gives each entry's
    // call that entry's own environment)
    let harness_vm = crate::lua::vms::harness_vm(engine);
    let arm = {
        let (checkpoint, engine) = (checkpoint.clone(), engine.clone());
        crate::lua::lua_fn(lua, move |lua, ()| {
            let thread = lua.current_thread();
            let globals = modules::environment_with(lua, &engine, module, harness_vm, harness_vm == crate::lua::vms::Vm::Game)?;
            crate::scripts::set_thread(lua, &thread, Some(&globals), owner);
            *checkpoint.harness.borrow_mut() = Some(thread);
            Ok(())
        })
        .map_err(lua_error)?
    };
    checkpoint.armed.set(true);
    let parked = checkpoint.clone();
    let side_value = match side {
        Some(crate::loopback::Side::Server) => LuaValue::String(lua.create_string("Server").map_err(lua_error)?),
        Some(crate::loopback::Side::Client) => LuaValue::String(lua.create_string("Client").map_err(lua_error)?),
        None => LuaValue::Nil,
    };
    // (the harness's thread reads the environment of the entry it runs as its globals, as a client's job reads its own: scripts.rs.
    // The entry the run selected, whatever the harness's shape (a function, { Prepare, Run }, a loopback side's either), just before
    // it runs, so the thread and those it makes are the harness's own: their scheduled requires (lua/builtins.rs push_requiring_env)
    // are its. At `--identity 4` it carries the harness's owner tag, so it and what it
    // makes hold identity 4's capabilities: scripts.rs HARNESS, in a play run in the Studio VM: lua/vms.rs)
    let adopt = crate::lua::lua_fn(lua, move |lua, entry: LuaFunction| {
        let globals = entry.environment();
        if globals.is_some() || owner != 0 {
            crate::scripts::set_thread(lua, &lua.current_thread(), globals.as_ref(), owner);
        }
        Ok(())
    })
    .map_err(lua_error)?;
    let arguments = LuaMultiValue::from_iter([
        LuaValue::Function(require),
        module_value,
        LuaValue::Function(make_context),
        LuaValue::Function(fill),
        LuaValue::Function(arm),
        side_value,
        LuaValue::Function(adopt),
        vm,
    ]);
    let harness_call = call_then(lua, engine, runner, arguments, || !parked.parked.get()).map_err(lua_error)?;
    if !checkpoint.parked.get() {
        checkpoint.armed.set(false);
    }
    Ok(Begun { harness_call, harness, checkpoint, starting, framed: None })
}

/// The rest of a run [`begin_run`] started: the harness goes on from its checkpoint when it was
/// parked there (then the deferred flush its first resumption ends with), then frame 0 and the frames.
pub(crate) fn finish_run(lua: &Lua, engine: &Rc<Engine>, args: &RecordArgs, recorder: Option<&Recorder>, begun: Begun) -> Result<Ran, String> {
    let lua_error = |error: LuaError| error.to_string();
    let Begun { harness_call, harness, checkpoint, starting, framed } = begun;
    // (a prepared run's start is timed from here: what it ran ahead is not this command's)
    let starting = if checkpoint.parked.get() { crate::timing::start("harness start") } else { starting };
    let ahead = framed.is_some();
    let mut steps = Steps::default();
    if let Some(framed) = framed {
        // (parked between frames: frame 0 and the frames up to the checkpoint ran ahead; the harness
        // goes on before the next frame, as in a run from the start. Reset the wall-clock cap so a
        // prepared run that sat parked before this job arrived gets the job's full cap.)
        let was_parked = checkpoint.parked.replace(false);
        steps = framed;
        if was_parked {
            steps.started = std::time::Instant::now();
            wall_cap_from(engine, Some(steps.started));
        }
    } else if checkpoint.parked.get() {
        checkpoint.parked.set(false);
        wall_cap_from(engine, Some(steps.started));
        let thread = checkpoint.harness.borrow().clone().ok_or("no harness thread")?;
        scheduler::resume(lua, engine, &thread, LuaMultiValue::new());
        checkpoint.armed.set(false);
        scheduler::flush_deferred(lua, engine).map_err(lua_error)?;
    }
    if !ahead {
        if let CallOutcome::Failed(message, trace) = harness_call.outcome().map_err(lua_error)? {
            engine.output("error", message.clone(), trace);
            steps.fail(message);
        }
        scheduler::flush_deferred(lua, engine).map_err(lua_error)?;
        if let Some(recorder) = recorder {
            let sampled = crate::loopback::recorded(engine);
            crate::timing::time("recorder: first walk", || crate::luau_profile::engine_step("recorder", || recorder.sample(&sampled, 0)));
        }
    }
    starting.stop();
    crate::luau_profile::mark_frames();
    step_frames(lua, engine, args, recorder, &checkpoint, &mut steps, false)?;
    if steps.code == 0 {
        if let Some(cap) = wall_cap_exceeded(engine, args, steps.started) {
            let message = format!("after frame {}: reached wall-clock cap ({cap:.1} s)", steps.stepped);
            engine.output("error", message.clone(), None);
            steps.fail(message);
            steps.code = crate::watchdog::EXIT_CAP;
        } else if let Some(message) = timeouts_stop(engine, steps.stepped) {
            engine.output("error", message.clone(), None);
            steps.fail(message);
            steps.code = crate::watchdog::EXIT_SCRIPT_TIMEOUTS;
        }
    }
    if steps.status == "ok" {
        match harness_call.outcome().map_err(lua_error)? {
            CallOutcome::Pending => steps.status = "yielded".into(),
            CallOutcome::Failed(message, trace) => {
                engine.output("error", message.clone(), trace);
                steps.fail(message);
            }
            _ => {}
        }
    }
    let done = engine.state.borrow().output.done;
    let Steps { status, failure, stepped, code, .. } = steps;
    // (a failed run exits as a failed command does; a guard that stopped it keeps its own code)
    let code = if code == 0 && status == "error" { EXIT_RUN_ERROR } else { code };
    Ok(Ran { status, failure, frames: stepped, harness, checkpoint: checkpoint.reached.get(), split: checkpoint.split.get(), framed: checkpoint.framed.get(), code, done, unchecked: checkpoint.unchecked.borrow().clone() })
}

/// Where a run's frames are: the frames stepped, the next one's index in the schedule and the moment
/// of the last, and how it is going.
#[derive(Clone)]
pub(crate) struct Steps {
    stepped: u32,
    next: usize,
    previous: f64,
    started: std::time::Instant,
    status: String,
    failure: Option<String>,
    code: i32,
}

impl Default for Steps {
    fn default() -> Steps {
        Steps { stepped: 0, next: 0, previous: 0.0, started: std::time::Instant::now(), status: "ok".into(), failure: None, code: 0 }
    }
}

impl Steps {
    fn fail(&mut self, message: String) {
        self.status = "error".into();
        self.failure.get_or_insert(message);
    }
}

/// The harness parked between frames at Context.FrameCheckpoint goes on: before the next frame, in a
/// run from the start and in a prepared run's job alike.
fn resume_between(lua: &Lua, engine: &Rc<Engine>, checkpoint: &Checkpoint) -> Result<(), String> {
    checkpoint.between.set(false);
    let thread = checkpoint.harness.borrow().clone().ok_or("no harness thread")?;
    scheduler::resume(lua, engine, &thread, LuaMultiValue::new());
    scheduler::flush_deferred(lua, engine).map_err(|error| error.to_string())
}

/// The frames of `args`' schedule from `steps.next`, each sampled by `recorder`, until the schedule
/// ends, a script prints `@done`, a frame fails or script timeouts stop the run; with `stop_between`
/// (a run prepared ahead) also where the harness parks between frames: then true.
fn step_frames(lua: &Lua, engine: &Rc<Engine>, args: &RecordArgs, recorder: Option<&Recorder>, checkpoint: &Checkpoint, steps: &mut Steps, stop_between: bool) -> Result<bool, String> {
    let schedule = args.frame_schedule();
    let mut ended = true;
    // (whether the last frame stepped wrote no property and moved no instance: what the engine's steps catch up on each frame, a
    // part's place in its index or a held assembly, is then where the next frame would leave it)
    let versions = |engine: &Rc<Engine>| {
        let state = engine.state.borrow();
        (state.dom.write_version, state.dom.structure_version)
    };
    let mut quiet = false;
    while steps.next < schedule.len() {
        if checkpoint.between.get() {
            if stop_between {
                return Ok(true);
            }
            resume_between(lua, engine, checkpoint)?;
            // (the harness ran between frames: what it wrote is for the next frame to take in)
            quiet = false;
        }
        // a script printed `@done` (crate::output::DONE): the run ends with the frame it was printed in
        if engine.state.borrow().output.done {
            ended = false;
            break;
        }
        // Context.Advance: the frames of its wait that would do nothing are skipped (scheduler.rs skip_idle), but a recording samples each
        if recorder.is_none() && quiet {
            let deltas = schedule.moments_from(steps.next).scan(steps.previous, |previous, at| Some(at - std::mem::replace(previous, at)));
            let skipped = scheduler::skip_idle(lua, engine, deltas) as usize;
            if skipped > 0 {
                steps.next += skipped;
                steps.previous = schedule.at(steps.next - 1);
                steps.stepped = steps.next as u32;
                continue;
            }
        }
        let at = schedule.at(steps.next);
        let frame = steps.next as u32 + 1;
        let delta = at - steps.previous;
        steps.previous = at;
        steps.next += 1;
        // a per-run wall-clock cap (used by `--batch` so one hung job fails alone without hanging the batch)
        if let Some(cap) = wall_cap_exceeded(engine, args, steps.started) {
            let message = format!("after frame {}: reached wall-clock cap ({cap:.1} s)", steps.stepped);
            engine.output("error", message.clone(), None);
            steps.fail(message);
            steps.code = crate::watchdog::EXIT_CAP;
            return Ok(false);
        }
        // per-run output byte cap (used by `--batch` so a runaway printing job stops early)
        if engine.state.borrow().output.cap_exceeded
            || engine.peer_server().is_some_and(|(_, s)| s.state.borrow().output.cap_exceeded)
            || engine.peer.borrow().as_ref().is_some_and(|link| link.others.iter().any(|other| other.engine.state.borrow().output.cap_exceeded))
        {
            steps.fail("output exceeded per-job output cap".into());
            steps.code = crate::watchdog::EXIT_CAP;
            return Ok(false);
        }
        // script timeouts that stop the run (watchdog.rs)
        if let Some(message) = timeouts_stop(engine, steps.stepped) {
            engine.output("error", message.clone(), None);
            steps.fail(message);
            steps.code = crate::watchdog::EXIT_SCRIPT_TIMEOUTS;
            return Ok(false);
        }
        // a service's job whose client has gone: nobody waits for the rest of it
        if crate::watchdog::caller_gone() {
            let message = format!("after frame {}: {}", steps.stepped, crate::watchdog::CALLER_GONE);
            engine.output("error", message.clone(), None);
            steps.fail(message);
            steps.code = crate::watchdog::EXIT_ORPHANED;
            return Ok(false);
        }
        let before = versions(engine);
        if let Err(error) = crate::timing::time("frames: step", || scheduler::step(lua, engine, Some(delta))) {
            let message = format!("frame {frame}: {}", scheduler::error_message(&error));
            engine.output("error", message.clone(), None);
            steps.fail(message);
            return Ok(false);
        }
        quiet = versions(engine) == before;
        if let Some(recorder) = recorder {
            let sampled = crate::loopback::recorded(engine);
            // (a session's client its harness let go: its recording ends at its last frame)
            if !quit_session(engine, &sampled) {
                crate::timing::time("frames: sample", || crate::luau_profile::engine_step("recorder", || recorder.sample(&sampled, frame)));
            }
        }
        steps.stepped = frame;
    }
    if ended && checkpoint.between.get() {
        if stop_between {
            return Ok(true);
        }
        resume_between(lua, engine, checkpoint)?;
    }
    Ok(false)
}

/// Whether `sampled`, the client a session of several clients records, has left it (Context.Leave): it steps no more
fn quit_session(engine: &Rc<Engine>, sampled: &Rc<Engine>) -> bool {
    let session = engine.peer.borrow().as_ref().is_some_and(|link| !link.others.is_empty());
    session && sampled.loopback().is_some_and(|endpoint| endpoint.side == crate::loopback::Side::Client && endpoint.bridge.left.get())
}

/// A run being prepared ahead (record/prepare.rs) whose harness yielded before any checkpoint: frame 0
/// and its frames until it parks between frames at Context.FrameCheckpoint (Err: it did not, or the
/// run failed first). A recording does not park between frames.
pub(crate) fn advance_to_frame_checkpoint(lua: &Lua, engine: &Rc<Engine>, args: &RecordArgs, begun: &mut Begun) -> Result<(), String> {
    let lua_error = |error: LuaError| error.to_string();
    match begun.harness_call.outcome().map_err(lua_error)? {
        CallOutcome::Pending => {}
        _ => return Err("the harness ended before a checkpoint".into()),
    }
    scheduler::flush_deferred(lua, engine).map_err(lua_error)?;
    let mut steps = Steps::default();
    let parked = step_frames(lua, engine, args, None, &begun.checkpoint, &mut steps, true)?;
    if !parked || steps.status != "ok" {
        return Err("the harness has no checkpoint before its run ends".into());
    }
    if !matches!(begun.harness_call.outcome().map_err(lua_error)?, CallOutcome::Pending) {
        return Err("the harness ended at its frame checkpoint".into());
    }
    begun.checkpoint.parked.set(true);
    begun.framed = Some(steps);
    Ok(())
}

/// The run's wall-clock cap (`--max-wall-seconds`) counts from `started` in its VMs' watches (a loopback run's server's
/// too), or, with None, not at all while the run is parked for a job to come (record/prepare.rs): a parked run that
/// kept the deadline of its start would be stopped by its own idle time.
pub(crate) fn wall_cap_from(engine: &Rc<Engine>, started: Option<std::time::Instant>) {
    let set = |timeout: Option<crate::watchdog::ScriptTimeout>| {
        if let Some(timeout) = timeout {
            match started {
                Some(started) => timeout.run_started(started),
                None => timeout.run_parked(),
            }
        }
    };
    set(engine.state.borrow().sched.timeout.clone());
    if let Some((_, server)) = engine.peer_server() {
        set(server.state.borrow().sched.timeout.clone());
    }
    for (_, other) in engine.other_clients() {
        set(other.state.borrow().sched.timeout.clone());
    }
}

thread_local! {
    /// When the runs this thread starts count their wall-clock cap from ([`JobStart`])
    static JOB_STARTED: std::cell::Cell<Option<std::time::Instant>> = const { std::cell::Cell::new(None) };
}

/// While it lives, the runs this thread starts count their wall-clock cap (watchdog.rs, a VM's deadline) from `started`: a `--batch`
/// job's, when its worker took it, a command's, its start (setup included); without one, from when the engine has started
struct JobStart(Option<std::time::Instant>);

impl JobStart {
    fn begin(started: std::time::Instant) -> JobStart {
        JobStart(JOB_STARTED.with(|cell| cell.replace(Some(started))))
    }
}

impl Drop for JobStart {
    fn drop(&mut self) {
        JOB_STARTED.with(|cell| cell.set(self.0));
    }
}

/// The start [`JobStart`] gives this thread's runs
fn job_started() -> Option<std::time::Instant> {
    JOB_STARTED.with(std::cell::Cell::get)
}

/// The run's setup is done: a wall-clock cap that came during it stops the run now (its watches stop: every script safepoint
/// raises, and the run ends with the cap's code, watchdog.rs), not a setup later
fn wall_cap_looked_at(engine: &Rc<Engine>) {
    let look = |timeout: Option<crate::watchdog::ScriptTimeout>| {
        if let Some(timeout) = timeout {
            let _ = timeout.wall_exceeded();
        }
    };
    look(engine.state.borrow().sched.timeout.clone());
    if let Some((_, server)) = engine.peer_server() {
        look(server.state.borrow().sched.timeout.clone());
    }
    for (_, other) in engine.other_clients() {
        look(other.state.borrow().sched.timeout.clone());
    }
}

/// The run's cap when its setup took all of it (its watches, either side's and every client's, past their deadline: [`wall_cap_looked_at`])
fn cap_spent_in_setup(engine: &Rc<Engine>, args: &RecordArgs) -> Option<f64> {
    let cap = args.max_wall_seconds.filter(|&seconds| seconds > 0.0)?;
    let spent = |timeout: Option<crate::watchdog::ScriptTimeout>| timeout.is_some_and(|timeout| timeout.wall_exceeded());
    let spent = spent(engine.state.borrow().sched.timeout.clone())
        || engine.peer_server().is_some_and(|(_, server)| spent(server.state.borrow().sched.timeout.clone()))
        || engine.other_clients().iter().any(|(_, other)| spent(other.state.borrow().sched.timeout.clone()));
    spent.then_some(cap)
}

/// Whether this run (or either side of a loopback run) hit its per-run wall-clock cap (`--max-wall-seconds`).
fn wall_cap_exceeded(engine: &Rc<Engine>, args: &RecordArgs, started: std::time::Instant) -> Option<f64> {
    let cap = args.max_wall_seconds.filter(|&seconds| seconds > 0.0)?;
    let exceeded = started.elapsed().as_secs_f64() >= cap
        || engine.state.borrow().sched.timeout.as_ref().is_some_and(|t| t.wall_exceeded())
        || engine.peer_server().is_some_and(|(_, s)| s.state.borrow().sched.timeout.as_ref().is_some_and(|t| t.wall_exceeded()))
        || engine.peer.borrow().as_ref().is_some_and(|link| link.others.iter().any(|other| other.engine.state.borrow().sched.timeout.as_ref().is_some_and(|t| t.wall_exceeded())));
    exceeded.then_some(cap)
}

/// The failure of a run its script timeouts stop after frame `stepped` (watchdog.rs `ScriptTimeout::stopped`)
fn timeouts_stop(engine: &Rc<Engine>, stepped: u32) -> Option<String> {
    // (a loopback run stops at the third timeout of either side's VM)
    if let Some((_, server)) = engine.peer_server()
        && let Some(why) = server
            .state
            .borrow()
            .sched
            .timeout
            .clone()
            .filter(|t| !t.wall_exceeded() && !t.output_capped())
            .and_then(|timeout| timeout.stopped())
    {
        return Some(format!("after frame {stepped}: the server: {why}"));
    }
    // (a session's other clients: the third timeout of any of their VMs, named by its player's user id)
    if let Some(link) = engine.peer.borrow().as_ref() {
        for other in &link.others {
            let stopped = other.engine.state.borrow().sched.timeout.clone().filter(|t| !t.wall_exceeded() && !t.output_capped()).and_then(|timeout| timeout.stopped());
            if let Some(why) = stopped {
                return Some(format!("after frame {stepped}: client {}: {why}", other.engine.options.profile.identity.user_id()));
            }
        }
    }
    let timeout = engine.state.borrow().sched.timeout.clone()?;
    if timeout.wall_exceeded() || timeout.output_capped() {
        return None;
    }
    timeout.stopped().map(|why| format!("after frame {stepped}: {why}"))
}

/// The harness's module name and the directory holding its own modules: `Foo.luau` is `Foo` with
/// the `Foo/` directory beside it (when there is one), `Foo/init.luau` is `Foo` with `Foo/`.
pub fn harness_layout(path: &std::path::Path) -> (String, Option<PathBuf>) {
    let (stem, parent) = harness_stem(path);
    if stem.eq_ignore_ascii_case("init") {
        return (harness_name(path), Some(parent));
    }
    let beside = parent.join(&stem);
    crate::files::note(&beside);
    let children = beside.is_dir().then_some(beside);
    (stem, children)
}

/// A harness path's file name without `.luau` or `.lua`, and its directory
fn harness_stem(path: &std::path::Path) -> (String, PathBuf) {
    let stem = path.file_name().map(|n| n.to_string_lossy().trim_end_matches(".luau").trim_end_matches(".lua").to_string()).unwrap_or_else(|| "Harness".into());
    (stem, path.parent().map(std::path::Path::to_path_buf).unwrap_or_default())
}

/// The harness's module name alone ([`harness_layout`]'s, with nothing looked for on disk)
fn harness_name(path: &std::path::Path) -> String {
    let (stem, parent) = harness_stem(path);
    if stem.eq_ignore_ascii_case("init") { parent.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "Harness".into()) } else { stem }
}

/// The harness as a ModuleScript under `ReplicatedStorage.RInterfaceFixtures` (requires reach the
/// project through services, as a fixture's do), with its own modules as children
/// ([`harness_layout`]), so it can require them through `script`.
///
/// With `text` (a `--batch` job's `harness`) the module holds that text and `path` only names it, as the file of that
/// text would: no file is read or looked for beside it, and the module is no file's (it has no source path, so its
/// bytecode is kept by its text alone and the run's history lists no file for it).
fn mount_harness(engine: &Rc<Engine>, path: &std::path::Path, text: Option<&[u8]>) -> Result<crate::InstanceId, String> {
    let (source, name, children) = match text {
        Some(text) => (text.to_vec(), harness_name(path), None),
        None => {
            crate::files::note(path);
            // (a loopback run's two sides load the one compile of it)
            let source = if engine.loopback().is_some() { modules::read_kept(&path.to_string_lossy()) } else { std::fs::read(path) };
            let source = source.map_err(|e| format!("{}: {e}", path.display()))?;
            let (name, children) = harness_layout(path);
            (source, name, children)
        }
    };
    let game = engine.world().game;
    let storage = services::get_service(engine, game, "ReplicatedStorage").map_err(|_| "ReplicatedStorage")?;
    let module = {
        let reflection = &engine.reflection;
        let hooks = engine.hooks.borrow();
        let mut state = engine.state.borrow_mut();
        let folder = match state.dom.find_child(storage, b"RInterfaceFixtures") {
            Some(folder) => folder,
            None => {
                let folder = core::create_named(&mut state, reflection, reflection.class_id("Folder").expect("Folder"), "RInterfaceFixtures");
                core::set_parent(&mut state, reflection, &hooks, folder, Some(storage)).map_err(|e| e.message)?;
                folder
            }
        };
        let module = core::create(&mut state, reflection, reflection.class_id("ModuleScript").expect("ModuleScript"));
        core::raw_set_silent(&mut state, reflection, module, K::Name as NameId, Value::String(Str::from(name)));
        state.dom.at_mut(module).set_source(Some(Rc::from(source.as_slice())));
        core::set_parent(&mut state, reflection, &hooks, module, Some(folder)).map_err(|e| e.message)?;
        if text.is_none() {
            state.dom.at_mut(module).set_source_path(Some(Rc::from(path.to_string_lossy().as_ref())));
        }
        module
    };
    if let Some(directory) = children {
        project::mount_children(engine, &directory.to_string_lossy(), module);
    }
    Ok(module)
}

/// How `--context` values become Lua values.
fn context_options() -> LuaSerializeOptions {
    LuaSerializeOptions::new().set_array_metatable(false).serialize_none_to_null(false).serialize_unit_to_null(false)
}

/// The harness's `Context`: the command's fields, Seconds, Fps (all but in a harness's Prepare,
/// `split`: [`fill_context`] adds them after it), StandIn, ReadSource, Checkpoint and Mount.
fn context_table(lua: &Lua, engine: &Rc<Engine>, checkpoint: &Rc<Checkpoint>, split: bool) -> LuaResult<LuaTable> {
    let context = if split {
        lua.create_table()?
    } else {
        let late = checkpoint.late.borrow();
        let context = match &late.context {
            Some(fields) => match lua.to_value_with(fields, context_options())? {
                LuaValue::Table(table) => table,
                _ => lua.create_table()?,
            },
            None => lua.create_table()?,
        };
        context.set("Seconds", late.seconds)?;
        context.set("Fps", late.fps)?;
        context
    };
    let e = engine.clone();
    context.set(
        "StandIn",
        crate::lua::lua_fn(lua, move |_, (module, source): (LuaValue, LuaString)| {
            let Some(module) = engine_lua::instance_id(&module) else { return Err(LuaError::runtime("StandIn: a ModuleScript expected")) };
            if !e.reflection.is_a(e.state.borrow().dom.at(module).class, "ModuleScript") {
                return Err(LuaError::runtime("StandIn: a ModuleScript expected"));
            }
            engine_lua::modules::replace_source(&e, module, &source.as_bytes()).map_err(LuaError::runtime)
        })?,
    )?;
    // Context.ReadSource(Script): a Script's, LocalScript's or ModuleScript's source text, the bytes and errors of a read of its
    // Source by code allowed to make one (lua/modules.rs read_source), whatever the harness's identity: a client refuses a game
    // script's (identity 2's) Source, and this is how a harness passes what it reads to code it calls. The Rust answers the text
    // or what went wrong; the engine Luau around it raises that at the harness's line, as the property's read does.
    let (e, container) = (engine.clone(), engine.reflection.class_id("LuaSourceContainer"));
    let read = crate::lua::lua_fn(lua, move |lua, script: LuaValue| {
        let script = engine_lua::instance_id(&script).filter(|&id| container.is_some_and(|container| e.reflection.class(e.state.borrow().dom.at(id).class).is_a(container)));
        let Some(script) = script else { return Ok((LuaValue::Nil, Some("Context.ReadSource: a Script, LocalScript or ModuleScript expected".to_string()))) };
        match modules::read_source(&e, script) {
            Ok(text) => Ok((LuaValue::String(lua.create_string(text.as_deref().unwrap_or_default())?), None)),
            Err(problem) => Ok((LuaValue::Nil, Some(problem))),
        }
    })?;
    let chunk = modules::load_tiny_engine_luau(
        lua,
        engine,
        "local Read = ... return function(Script) local Text, Problem = Read(Script) if Problem then error(Problem, 2) end return Text end",
        "=r-engine.readsource",
        None,
    )?;
    context.set("ReadSource", crate::cost::engine_luau(lua, chunk)?.call::<LuaFunction>(read)?)?;
    // Context.Checkpoint(): what the harness did so far is the same for every run with these
    // arguments, so a service may run it ahead of the job and go on from here (record/prepare.rs).
    // Anywhere but on the harness's own thread before it first yields it does nothing.
    let check = {
        let checkpoint = checkpoint.clone();
        crate::lua::lua_fn(lua, move |lua, ()| {
            let own = checkpoint.harness.borrow().as_ref().is_some_and(|thread| thread.state() == lua.state());
            if !checkpoint.armed.get() || !own {
                return Ok(false);
            }
            // (the first call only)
            if checkpoint.reached.replace(true) {
                return Ok(false);
            }
            *checkpoint.unchecked.borrow_mut() = crate::files::unchecked();
            checkpoint.parked.set(checkpoint.park.get());
            Ok(checkpoint.park.get())
        })?
    };
    // (parked or not, the call is the same Lua calls: a yield where the harness parks, a function that
    // returns where it does not; a yield the harness cannot make there, inside a metamethod say, leaves
    // the run unparked)
    let raw_yield: LuaFunction = lua.globals().get::<LuaTable>("coroutine")?.get("yield")?;
    let pass = crate::lua::lua_fn(lua, |_, ()| Ok(()))?;
    let missed = {
        let checkpoint = checkpoint.clone();
        crate::lua::lua_fn(lua, move |_, ()| {
            checkpoint.parked.set(false);
            Ok(())
        })?
    };
    let chunk = modules::load_tiny_engine_luau(
        lua,
        engine,
        "local Check, Yield, Pass, Missed = ... return function() if not pcall(if Check() then Yield else Pass) then Missed() end end",
        "=r-engine.checkpoint",
        None,
    )?;
    let function: LuaFunction = crate::cost::engine_luau(lua, chunk)?.call((check, raw_yield.clone(), pass, missed))?;
    context.set("Checkpoint", function.clone())?;
    // Context.FrameCheckpoint(): Checkpoint for a setup that runs frames (a server's boot): on the
    // harness's own thread after it first yielded, the harness waits here and the run resumes it before
    // the next frame, in every run alike; a service may run it ahead up to there for the jobs with the
    // same `--fps` (record/prepare.rs). Before the first yield it is Checkpoint; elsewhere, and after
    // the first checkpoint, it does nothing.
    let between = {
        let checkpoint = checkpoint.clone();
        crate::lua::lua_fn(lua, move |lua, ()| {
            let own = checkpoint.harness.borrow().as_ref().is_some_and(|thread| thread.state() == lua.state());
            if !own || checkpoint.armed.get() || checkpoint.reached.replace(true) {
                return Ok(false);
            }
            *checkpoint.unchecked.borrow_mut() = crate::files::unchecked();
            checkpoint.between.set(true);
            checkpoint.framed.set(true);
            Ok(true)
        })?
    };
    let unparked = {
        let checkpoint = checkpoint.clone();
        crate::lua::lua_fn(lua, move |_, ()| {
            checkpoint.between.set(false);
            Ok(())
        })?
    };
    let framed = modules::load_tiny_engine_luau(
        lua,
        engine,
        "local Armed, Before, Between, Yield, Unparked = ... \
         return function() if Armed() then return Before() end if Between() and not pcall(Yield) then Unparked() end end",
        "=r-engine.framecheckpoint",
        None,
    )?;
    let armed = {
        let checkpoint = checkpoint.clone();
        crate::lua::lua_fn(lua, move |lua, ()| Ok(checkpoint.armed.get() && checkpoint.harness.borrow().as_ref().is_some_and(|thread| thread.state() == lua.state())))?
    };
    let function: LuaFunction = crate::cost::engine_luau(lua, framed)?.call((armed, function, between, raw_yield, unparked))?;
    context.set("FrameCheckpoint", function)?;
    // Context.TraceWrites(Properties?, Depth?, Root?): the Luau call site of every hierarchy change and of
    // writes to the listed properties, read through the returned Drain() (trace.rs)
    let e = engine.clone();
    context.set(
        "TraceWrites",
        crate::lua::lua_fn(lua, move |lua, (properties, depth, root): (Option<Vec<String>>, Option<usize>, Option<LuaValue>)| {
            let root = root.as_ref().and_then(engine_lua::instance_id);
            crate::trace::install(lua, &e, properties.unwrap_or_default(), depth.unwrap_or(3), root)
        })?,
    )?;
    // Context.Census(Depth?): live threads, connections, handler runs, pending resumptions and instances by
    // where they came from, read through the returned Take(Collect?) (census.rs)
    let e = engine.clone();
    context.set(
        "Census",
        crate::lua::lua_fn(lua, move |lua, depth: Option<usize>| crate::census::install(lua, &e, depth.unwrap_or(2)))?,
    )?;
    // Context.ProfilePhase(Name): names the phase of the Luau profiles (R_INTERFACE_LUAU_PROFILE, R_INTERFACE_LUAU_ALLOC_PROFILE)
    // from here on, the first segment of each stack: `startup` before the first reply, `frames` after it
    context.set(
        "ProfilePhase",
        crate::lua::lua_fn(lua, |_, name: String| {
            crate::luau_profile::set_phase(&name);
            Ok(())
        })?,
    )?;
    // Context.SetRandomSeed(Seed): the run's random seed from here on, as R_ENGINE_RANDOM_SEED sets it for the
    // whole run: math.random is reseeded with it and the next unseeded Random.new() starts its sequence
    // from it. A harness varies its runs by seed this way without a service per seed (the variable keys
    // a service); its Run calls it before the code that draws (a Prepare's draws are every run's).
    let e = engine.clone();
    context.set(
        "SetRandomSeed",
        crate::lua::lua_fn(lua, move |_, seed: f64| {
            if !seed.is_finite() {
                return Err(LuaError::runtime("Context.SetRandomSeed: a finite number expected"));
            }
            {
                let mut state = e.state.borrow_mut();
                state.sched.random_seed = seed;
                state.sched.unseeded_random = None;
                state.sched.studio_unseeded_random = None;
            }
            crate::lua::globals::randomseed(&e)
        })?,
    )?;
    // Context.Advance(Seconds): task.wait(Seconds) on the harness's own thread, inside a pcall too. Any other thread's call raises.
    // The run skips the frames of the wait that would do nothing, the clocks moved as if they had run (scheduler.rs skip_idle).
    let own = checkpoint.clone();
    let advance = crate::lua::globals::advance(lua, engine, move |lua| own.harness.borrow().as_ref().is_some_and(|thread| thread.state() == lua.state()))?;
    context.set("Advance", advance)?;
    // Context.WorkSeconds(): the script work charged so far, in seconds of Studio's time (the work clock's
    // charges, cost.rs), counted whether or not a frozen clock shows them: a run's own measure of how much
    // a frame did that is the same however fast the host is
    let e = engine.clone();
    context.set("WorkSeconds", crate::lua::lua_fn(lua, move |_, ()| Ok(e.state.borrow().sched.work_total()))?)?;
    // Context.ClientProfile(): the run's client profile as it is now (client_profile.rs), its set fields as tables in the
    // profile's JSON format, a new copy each call. Context.SetClientProfile(Patch): Patch (a table, or JSON text) merged over
    // it as a JSON Merge Patch for what this side's engine reads at call time from then on: policy, ownership, social and
    // localization.countryRegion, and on a server data: the keys it names are written to their stores (server.luau R.DataChanged).
    // What the run set up from the profile when it started (the player, the device, the game) is refused, naming the field. In a
    // table, an empty table is an empty object (or an empty list where the format has a list) and Context.Null removes a field,
    // as JSON's null does.
    let e = engine.clone();
    context.set(
        "ClientProfile",
        crate::lua::lua_fn(lua, move |lua, ()| {
            let options = LuaSerializeOptions::new().set_array_metatable(false).serialize_none_to_null(false).serialize_unit_to_null(false);
            lua.to_value_with(&e.profile().to_json(), options)
        })?,
    )?;
    // (the change in Rust, which answers what went wrong; the engine Luau around it raises that as a plain error)
    let e = engine.clone();
    let set_profile = crate::lua::lua_fn(lua, move |lua, patch: LuaValue| {
        let patch: Result<Json, String> = match &patch {
            LuaValue::String(text) => serde_json::from_slice(&text.as_bytes()).map_err(|error| error.to_string()),
            LuaValue::Table(_) => lua.from_value::<Json>(patch).map(crate::client_profile::empty_lists).map_err(|error| error.to_string()),
            _ => Err("a table or JSON text expected".into()),
        };
        let current = e.profile();
        let patch = patch.and_then(|patch| crate::client_profile::live_patch(&patch, &current.to_json(), e.options.server()));
        let data = patch.as_ref().ok().and_then(|patch| patch.get("data").cloned());
        match patch.and_then(|patch| current.patched(&patch)) {
            Ok(profile) => {
                crate::lua::stubs::set_profile(lua, &e, profile)?;
                if let Some(data) = data {
                    crate::lua::stubs::data_changed(lua, &data)?;
                }
                Ok(None)
            }
            Err(problem) => Ok(Some(format!("Context.SetClientProfile: {problem}"))),
        }
    })?;
    let chunk = modules::load_tiny_engine_luau(
        lua,
        engine,
        "local Set = ... return function(Patch) local Problem = Set(Patch) if Problem then error(Problem, 0) end end",
        "=r-engine.setclientprofile",
        None,
    )?;
    context.set("SetClientProfile", crate::cost::engine_luau(lua, chunk)?.call::<LuaFunction>(set_profile)?)?;
    context.set("Null", LuaValue::NULL)?;
    // Context.FireEvent(Instance, Event, ...): fires an engine event the emulator does not raise itself, to the
    // connections made to it (Humanoid.Running while a harness walks a character, which nothing simulates here;
    // TeleportService.TeleportInitFailed of a teleport that failed after it was taken); nil, booleans, numbers, strings,
    // enum items, instances and buffers, as a remote carries them (a buffer arrives as a copy, as a remote's does)
    let e = engine.clone();
    context.set(
        "FireEvent",
        crate::lua::lua_fn(lua, move |lua, (target, event, rest): (LuaValue, String, LuaMultiValue)| {
            let id = engine_lua::instance_id(&target).ok_or_else(|| LuaError::runtime("Context.FireEvent: an Instance first"))?;
            let name = e.reflection.name_id(&event).ok_or_else(|| LuaError::runtime(format!("Context.FireEvent: no event named {event}")))?;
            let mut arguments = Vec::with_capacity(rest.len());
            for value in rest {
                arguments.push(match value {
                    LuaValue::Nil => Value::Nil,
                    LuaValue::Boolean(flag) => Value::Bool(flag),
                    LuaValue::Integer(number) => Value::Number(number as f64),
                    LuaValue::Number(number) => Value::Number(number),
                    LuaValue::String(text) => Value::String(Str::new(&*text.as_bytes())),
                    LuaValue::Buffer(buffer) => Value::Lua(Box::new(LuaValue::Buffer(lua.create_buffer(buffer.to_vec())?))),
                    other => match engine_lua::convert::from_lua(&other) {
                        value @ (Value::Instance(_) | Value::EnumItem(_)) => value,
                        _ => return Err(LuaError::runtime("Context.FireEvent: arguments are nil, booleans, numbers, strings, enum items, buffers or instances")),
                    },
                });
            }
            core::fire_event(&mut e.state.borrow_mut(), id, name, arguments);
            Ok(())
        })?,
    )?;
    // Context.Replace(Target, Method, Handler?): Target's method runs Handler, or with none the engine's own method, for every
    // caller and every way of reaching it on Target, each call recorded in the returned spy's Calls (lua/raw.rs replace). The Rust
    // answers the spy or what is wrong with the arguments, and the engine Luau around it raises that at the harness's line.
    let e = engine.clone();
    let replace = crate::lua::lua_fn(lua, move |lua, (target, method, handler): (LuaValue, LuaValue, LuaValue)| match replace_method(lua, &e, &target, &method, handler)? {
        Ok(spy) => Ok((LuaValue::Table(spy), None)),
        Err(problem) => Ok((LuaValue::Nil, Some(format!("Context.Replace: {problem}")))),
    })?;
    let chunk = modules::load_tiny_engine_luau(
        lua,
        engine,
        "local Replace = ... return function(Target, Method, Handler) local Spy, Problem = Replace(Target, Method, Handler) if Problem then error(Problem, 2) end return Spy end",
        "=r-engine.replace",
        None,
    )?;
    context.set("Replace", crate::cost::engine_luau(lua, chunk)?.call::<LuaFunction>(replace)?)?;
    // Context.SetJoinData(Player, JoinData): a server run's (`--run-context server`) fake player arrives
    // with the join data a teleport would have given it, which Player:GetJoinData returns (lua/server.luau),
    // so a game that reads its TeleportData there joins the player as live servers do
    if let Ok(LuaValue::Function(set_join_data)) = lua.named_registry_value::<LuaValue>(crate::lua::stubs::SET_JOIN_DATA) {
        context.set("SetJoinData", set_join_data)?;
    }
    // Context.OnRequest(Handler?): a server run's harness answers the requests its scripts make of Roblox's services (data stores,
    // memory stores, MessagingService, TeleportService). Handler(Request) is called as each is made, on the thread that makes it; the
    // time it takes (it may yield) is the request's, and a string it returns is the error the request fails with (lua/server.luau)
    if let Some(on_request) = crate::lua::stubs::on_request(lua) {
        context.set("OnRequest", on_request)?;
    }
    // Context.Secret(Name, Value, Domain): the Secret HttpService:GetSecret would return for that secret, the domain a host,
    // `*.` and a host, or `*` for any. A server's GetSecret(Name) returns a new one from then on. Context.RevealSecret(Secret):
    // what a request sends for one (lua/secret.rs)
    context.set("Secret", crate::lua::secret::make_function(lua)?)?;
    context.set("RevealSecret", crate::lua::secret::reveal_function(lua, engine)?)?;
    // Context.HostCall(Request): the request (a string, any bytes) sent to the program that started r-engine, its reply's bytes the
    // string returned, when the launcher set R_ENGINE_HOST_CALL and R_ENGINE_HOST_TOKEN (hostcall.rs). The run's thread waits for it: no
    // thread resumes, no frame steps and the virtual clock stands, and the wait is no script work (the watchdog is given it back).
    // A failure raises at the harness's call, the Rust answering what went wrong, as ReadSource does; one the run's wall-clock cap
    // ended stops the run as the cap does. The name is r-engine's: a `--context` field of it never reaches the harness (without a host
    // Context.HostCall is nil, in Prepare and Run alike).
    context.set("HostCall", LuaValue::Nil)?;
    if crate::hostcall::configured() {
        let e = engine.clone();
        let call = crate::lua::lua_fn(lua, move |lua, request: LuaValue| {
            let LuaValue::String(request) = request else {
                let kind = if matches!(request, LuaValue::Integer(_) | LuaValue::Number(_)) { "number" } else { request.type_name() };
                return Ok((LuaValue::Nil, Some(format!("Context.HostCall: a string expected, got {kind}"))));
            };
            // (a run prepared ahead cannot know what the host answers: one that called it before its checkpoint is not kept)
            crate::files::note_unchecked("Context.HostCall was called");
            let timeout = e.state.borrow().sched.timeout.clone();
            // (the watchdog is given back the time the call was blocked, less the CPU time it took: watchdog.rs refund)
            let cpu = crate::watchdog::thread_cpu_seconds();
            let called = crate::timing::time("harness: Context.HostCall", || crate::hostcall::call(&request.as_bytes(), timeout.as_ref().and_then(|timeout| timeout.wall_deadline())));
            let cpu = cpu.zip(crate::watchdog::thread_cpu_seconds()).map(|(before, after)| after - before);
            crate::watchdog::waited(crate::watchdog::refund(called.blocked, cpu));
            match called.result {
                Ok(reply) => Ok((LuaValue::String(lua.create_string(reply)?), None)),
                Err(failure) => {
                    if failure.capped
                        && let Some(timeout) = &timeout
                    {
                        timeout.wall_exceeded();
                    }
                    Ok((LuaValue::Nil, Some(format!("Context.HostCall: {}", failure.message))))
                }
            }
        })?;
        let chunk = modules::load_tiny_engine_luau(
            lua,
            engine,
            "local Call = ... return function(Request) local Reply, Problem = Call(Request) if Problem then error(Problem, 2) end return Reply end",
            "=r-interface.hostcall",
            None,
        )?;
        context.set("HostCall", crate::cost::engine_luau(lua, chunk)?.call::<LuaFunction>(call)?)?;
    }
    // Context.ReseedRandoms(Seed): every Random alive now (made with or without a seed, a Prepare's
    // included) restarts from Seed and the order it was made in, so a setup that made them before the
    // run had its seed (a frame checkpoint's) still draws by the run's seed; how many it restarted
    let e = engine.clone();
    context.set(
        "ReseedRandoms",
        crate::lua::lua_fn(lua, move |_, seed: f64| {
            if !seed.is_finite() {
                return Err(LuaError::runtime("Context.ReseedRandoms: a finite number expected"));
            }
            Ok(e.state.borrow_mut().sched.randoms.reseed(seed))
        })?,
    )?;
    // Context.Holders(Filters, Examples?): what keeps the trees outside the DataModel whose root reads
    // "Class Name" starting with a filter alive, as a JSON string (lua/holders.rs)
    let e = engine.clone();
    context.set(
        "Holders",
        crate::lua::lua_fn(lua, move |lua, (filters, examples, requeue): (Vec<String>, Option<usize>, Option<bool>)| {
            let report = crate::lua::holders::report(lua, &e, filters, examples.unwrap_or(2), requeue.unwrap_or(false))?;
            Ok(serde_json::to_string(&report).unwrap_or_default())
        })?,
    )?;
    // A loopback run's sides (src/loopback): Context.Side is "server" or "client"; the server's harness also gets the player
    // that is to join (Context.Player, a Player not in Players yet: Context.SetJoinData works on it) and HoldJoin() (the player
    // joins when the harness calls Join(), at that frame's end, not before frame 1)
    let loopback = engine.loopback();
    if let Some(endpoint) = &loopback {
        context.set("Side", endpoint.side.name())?;
        if endpoint.side == crate::loopback::Side::Server {
            if let Some((player, _)) = endpoint.bridge.player.get() {
                context.set("Player", instance_value(lua, engine, player)?)?;
            }
            let bridge = endpoint.bridge.clone();
            context.set("HoldJoin", crate::lua::lua_fn(lua, move |_, ()| {
                if !bridge.joined.get() {
                    bridge.hold_join.set(true);
                }
                Ok(())
            })?)?;
        }
    }
    // A play run's players (a client's, a server's, a loopback pair's server): Context.Join(Profile?) lets a player in and returns
    // it, Context.Leave(Player?) lets one go (services/players.rs join, leave_soon); a game script cannot make a Player
    if !engine.options.edit_mode() && loopback.as_ref().is_none_or(|endpoint| endpoint.side == crate::loopback::Side::Server) {
        install_players(lua, engine, &context, loopback)?;
    }
    // Context.Mount(Path, File): `--mount Path=File` from the harness (what a run varies, a bundle
    // say, mounted after its checkpoint); the instance at Path, nil when the mount made none there
    let e = engine.clone();
    context.set(
        "Mount",
        crate::lua::lua_fn(lua, move |lua, (path, file): (String, String)| {
            let segments: Vec<String> = path.split(['/', '\\']).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect();
            if segments.is_empty() {
                return Err(LuaError::runtime("Context.Mount: an instance path (Service/Name) expected"));
            }
            if !std::path::Path::new(&file).is_absolute() {
                return Err(LuaError::runtime(format!("Context.Mount: {file} is not an absolute path")));
            }
            let mount = project::Mount { segments: segments.clone(), target: project::MountTarget::Path(file), ignored: Vec::new(), emit_legacy_scripts: true, node: project::RojoNode::default() };
            crate::timing::time("harness: Context.Mount", || project::mount_at(&e, &mount)).map_err(|error| LuaError::runtime(format!("Context.Mount: {error}")))?;
            project::resolve_rojo_refs(&e);
            let game = e.world().game;
            let mut found = services::find_service(&e, game, &segments[0]);
            for segment in &segments[1..] {
                found = found.and_then(|parent| e.state.borrow().dom.find_child(parent, segment.as_bytes()));
            }
            found.map(|id| instance_value(lua, &e, id)).transpose()
        })?,
    )?;
    Ok(context)
}

/// Context.Replace's work: replaces `target`'s method and answers the spy (`Calls`, `Restore`), or what is wrong with the arguments.
/// Refused while the harness runs in the Studio VM: the handler runs on the calling game thread, where game code could reach it.
fn replace_method(lua: &Lua, engine: &Rc<Engine>, target: &LuaValue, method: &LuaValue, handler: LuaValue) -> LuaResult<Result<LuaTable, String>> {
    if crate::lua::vms::harness_vm(engine) == crate::lua::vms::Vm::Studio {
        return Ok(Err("refused while the harness runs in the Studio VM (a play run at --identity 4 or 5)".into()));
    }
    let Some(id) = engine_lua::instance_id(target) else { return Ok(Err(format!("an Instance expected, got {}", engine_lua::typeof_value(engine, target)))) };
    let handler = match handler {
        LuaValue::Nil => None,
        LuaValue::Function(handler) => Some(handler),
        other => return Ok(Err(format!("a function or nil expected for the handler, got {}", engine_lua::typeof_value(engine, &other)))),
    };
    let LuaValue::String(method) = method else { return Ok(Err(format!("a method name expected, got {}", engine_lua::typeof_value(engine, method)))) };
    // (a bundle's placeholder becomes the bundle's instance first, as a script's call of the method makes it: raw.rs namecall_fast)
    if engine.state.borrow().dom.at(id).has(crate::dom::flags::BUNDLE_ROOT) {
        engine_lua::instance::reveal_bundle(engine, id);
    }
    let class = engine.state.borrow().dom.at(id).class;
    let name = engine.reflection.name_id_bytes(&method.as_bytes()).filter(|&name| matches!(engine.resolve_member(class, name), core::Member::Method { .. }));
    let Some(name) = name else { return Ok(Err(format!("{} has no method {}", engine.reflection.class(class).name, method.to_string_lossy()))) };
    let name = engine_lua::raw::replaced_name(engine, class, name);
    let original: LuaFunction = lua.unpack(engine_lua::instance::method_function(lua, engine, class, name)?)?;
    let calls = engine_lua::raw::replace(lua, engine, target, id, name, original, handler)?;
    let spy = lua.create_table()?;
    spy.raw_set("Calls", calls.clone())?;
    let e = engine.clone();
    spy.raw_set("Restore", crate::lua::lua_fn(lua, move |_, _: LuaMultiValue| engine_lua::raw::restore(&e, id, name, &calls))?)?;
    Ok(Ok(spy))
}

/// Context.Join(Profile?) and Context.Leave(Player?) in a play run (not an edit run's, nor a loopback client's: its server's harness
/// adds the players).
///
/// Join lets a player in and returns its Player. Profile (a client profile's player fields, a table or JSON text, unset fields the
/// format's defaults: client_profile.rs player_profile) makes a new player of that identity, whose answers (policy, ownership,
/// social, country) are its own. Without one it is the run's own player, the run's client profile's: a client's local player, a
/// loopback pair's client (let in at the end of the frame when the harness held its join, HoldJoin), or on a server a Player made
/// the first time and again after it left. A user in the game already is refused, as is a loopback client's while it is connected;
/// once that client left, its user may join again with a profile, as a player with no client (services/players.rs join).
///
/// Leave lets the player go as its client leaving does, at the next frame's network step (services/players.rs leave_soon), the
/// engine's own step no script pays for; a loopback pair's client leaves at the next frame boundary (its client steps no more, the
/// InvokeClient calls waiting on it raise: loopback::leave). Without a Player it is the run's own player; a client's stays.
fn install_players(lua: &Lua, engine: &Rc<Engine>, context: &LuaTable, loopback: Option<Rc<crate::loopback::Endpoint>>) -> LuaResult<()> {
    // (a server run's own player once it joined)
    let own = Rc::new(std::cell::Cell::new(None));
    let (e, joined, bridge) = (engine.clone(), own.clone(), loopback.as_ref().map(|endpoint| endpoint.bridge.clone()));
    context.set(
        "Join",
        crate::lua::lua_fn(lua, move |lua, profile: LuaValue| {
            let failed = |problem: String| LuaError::runtime(format!("Context.Join: {problem}"));
            let player = if !profile.is_nil() {
                let json: Json = match &profile {
                    LuaValue::String(text) => serde_json::from_slice(&text.as_bytes()).map_err(|error| failed(error.to_string()))?,
                    LuaValue::Table(_) => lua.from_value::<Json>(profile.clone()).map(crate::client_profile::empty_lists).map_err(|error| failed(error.to_string()))?,
                    _ => return Err(failed("a client profile (a table or JSON text) expected".into())),
                };
                let profile = crate::client_profile::player_profile(&json).map_err(failed)?;
                services::players::join(lua, &e, Rc::new(profile), false).map_err(failed)?
            } else if let Some(bridge) = &bridge {
                if bridge.left.get() {
                    return Err(failed("the run's player left; a loopback pair's client does not come back".into()));
                }
                bridge.join_asked.set(true);
                bridge.player.get().map(|(player, _)| player).ok_or_else(|| failed("no loopback player".into()))?
            } else if let Some(local) = e.world().local_player {
                local
            } else if let Some(player) = joined.get().filter(|&player| services::players::in_players(&e.state.borrow(), player)) {
                player
            } else {
                let player = services::players::join(lua, &e, e.profile(), true).map_err(failed)?;
                joined.set(Some(player));
                player
            };
            instance_value(lua, &e, player)
        })?,
    )?;
    let e = engine.clone();
    context.set(
        "Leave",
        crate::lua::lua_fn(lua, move |_, player: LuaValue| {
            let failed = |problem: String| LuaError::runtime(format!("Context.Leave: {problem}"));
            let given = match &player {
                LuaValue::Nil => None,
                other => Some(engine_lua::instance_id(other).filter(|&id| e.reflection.is_a(e.state.borrow().dom.at(id).class, "Player")).ok_or_else(|| failed("a Player expected".into()))?),
            };
            if let Some(endpoint) = &loopback
                && let Some((client_player, _)) = endpoint.bridge.player.get()
                && given.is_none_or(|given| given == client_player)
            {
                endpoint.bridge.leave_asked.set(true);
                return Ok(());
            }
            // (a session's other client's player: that client leaves at the next frame boundary)
            if let (Some(endpoint), Some(given)) = (&loopback, given)
                && let Some(link) = endpoint.links.borrow().iter().find(|link| link.player.get().is_some_and(|(held, _)| held == given))
            {
                link.leave_asked.set(true);
                return Ok(());
            }
            let local = e.world().local_player;
            let player = match given {
                Some(player) if Some(player) != local => player,
                Some(_) => return Err(failed("a client run's own player stays (pass another player)".into())),
                None if local.is_some() => return Err(failed("a client run's own player stays (pass another player)".into())),
                None => own.get().ok_or_else(|| failed("the run's player has not joined (Context.Join)".into()))?,
            };
            if !services::players::leave_soon(&mut e.state.borrow_mut(), player) {
                let name = String::from_utf8_lossy(e.state.borrow().dom.at(player).name.as_bytes()).into_owned();
                return Err(failed(format!("{name} is not in the game")));
            }
            Ok(())
        })?,
    )?;
    Ok(())
}

/// A `Context` with Join and Leave alone ([`install_players`]), for a test that runs a script of `engine` without a harness
#[cfg(test)]
pub(crate) fn players_context(lua: &Lua, engine: &Rc<Engine>) -> LuaTable {
    let context = lua.create_table().expect("table");
    install_players(lua, engine, &context, engine.loopback()).expect("Context.Join");
    context
}

/// What a harness's Run gets that its Prepare did not: the command's `--context` fields, Seconds and Fps. Fields named
/// ReadSource or HostCall stay r-engine's, as in a Context made with the fields ([`context_table`]).
fn fill_context(lua: &Lua, context: &LuaTable, late: &Late) -> LuaResult<()> {
    if let Some(Json::Object(fields)) = &late.context {
        for (key, value) in fields.iter().filter(|(key, _)| !matches!(key.as_str(), "ReadSource" | "HostCall")) {
            context.set(key.as_str(), lua.to_value_with(value, context_options())?)?;
        }
    }
    context.set("Seconds", late.seconds)?;
    context.set("Fps", late.fps)
}

#[cfg(test)]
mod warm_tests {
    /// A warm-up reads its project's lists, leaves another live checkout's alone and deletes a removed checkout's
    #[test]
    fn a_warm_up_reads_its_projects_lists_and_drops_those_of_removed_checkouts() {
        let root = std::env::temp_dir().join(format!("r-engine-warm-lists-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let slash = |path: &std::path::Path| path.to_string_lossy().replace('\\', "/");
        let project = root.join("Project");
        let other = root.join("Other");
        let lists = root.join("record");
        for dir in [project.join("shared"), project.join("src"), project.join("external/Data/src"), other.join("src"), lists.clone()] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let ours = [slash(&project.join("src/A.luau")), slash(&project.join("shared/B.luau")), slash(&project.join("external/Data/src/C.json"))];
        let theirs = slash(&other.join("src/D.luau"));
        let gone = slash(&root.join("Removed/src/E.luau"));
        std::fs::write(lists.join("ours.txt"), format!("{}\n{}\n", ours[0], ours[1])).unwrap();
        std::fs::write(lists.join("ours-too.txt"), format!("{}\r\n{}\r\n", ours[2], ours[0])).unwrap();
        std::fs::write(lists.join("theirs.txt"), format!("{theirs}\n")).unwrap();
        std::fs::write(lists.join("gone.txt"), format!("{gone}\n")).unwrap();
        std::fs::write(lists.join("empty.txt"), "").unwrap();
        let roots = [project.join("shared"), project.join("src")].map(|dir| dir.to_string_lossy().into_owned());
        let files = super::project_module_lists(&lists, &roots);
        assert_eq!(files, { let mut sorted = ours.to_vec(); crate::sort::ord(&mut sorted); sorted });
        assert!(lists.join("theirs.txt").exists(), "another live checkout's list stays");
        assert!(!lists.join("gone.txt").exists(), "a removed checkout's list goes");
        assert!(lists.join("ours.txt").exists() && lists.join("empty.txt").exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}

// The work clock owns the measured fidelity band; the probes follow its current calibration.
use crate::cost::{FIDELITY_BAND, PHONE_SCRIPTS_BAND};

/// The in-frame clock factors a timing check probes, each against the modelled work (the run's own device scale already on
/// it), with what client each stands for: the fastest and the slowest client of the run's device the fidelity band allows,
/// and for a desktop run the slowest phone as well (a game played on phones runs its scripts 2-4x slower there).
/// `R_ENGINE_TIMING_PROBES=a,b` names factors instead.
pub(crate) fn timing_probes(device: &str) -> Vec<(f64, String)> {
    if let Some(given) = crate::env_track::var(crate::env_track::Key::R_ENGINE_TIMING_PROBES) {
        let factors: Vec<f64> = given.split(',').filter_map(|word| word.trim().parse::<f64>().ok()).filter(|factor| factor.is_finite() && *factor > 0.0).collect();
        if !factors.is_empty() {
            return factors.into_iter().map(|factor| (factor, "R_ENGINE_TIMING_PROBES".to_string())).collect();
        }
    }
    let (low, high) = FIDELITY_BAND;
    let scale = crate::cost::device_scale(device);
    if device == "phone" {
        // (a phone run's clock already carries PHONE_SCRIPTS: the phones' spread around it, and the band's)
        return vec![(PHONE_SCRIPTS_BAND.0 / (scale * high), "the fastest phone".into()), (PHONE_SCRIPTS_BAND.1 / (scale * low), "the slowest phone".into())];
    }
    vec![(1.0 / high, "the fastest desktop client".into()), (1.0 / low, "the slowest desktop client".into()), (PHONE_SCRIPTS_BAND.1 / low, "the slowest phone".into())]
}

/// Why a recording with a host has no timing check (record_done)
const TIMING_SKIPPED: &str = "skipped: the recording talks to its host (R_ENGINE_HOST_CALL), and each probe would record it again, talking to the host each time";

/// `r-engine record --timing-check`: records the harness again under each of [`timing_probes`] (the in-frame clock on that many
/// times the modelled work, never frozen: Options::clock_probe), faster and slower clients across the work clock's fidelity
/// band and a phone's, and compares each recording with the first: playback, camera, events (output and sounds) and the work
/// each frame did. A script that times itself on os.clock within a frame (a visual clock's waits, an elapsed-time sum, a
/// work budget) draws, sounds or works differently in a client whenever its real work moves, which r-engine's modelled work, or a
/// frozen clock, does not follow: when a probe differs, an A/B whose recordings read identical has not shown the change
/// keeps the look there. The verdict goes into the summary (`timing`) and `timing.json` with the range tested, and the
/// status line says under which clocks the recording hinges and from when; the probes' files are removed.
fn check_timing(args: &RecordArgs, host: &Host, mut done: Done) -> Done {
    let Some(out) = args.out.clone() else { return done };
    // (the device of the run's client profile, as launch.rs resolves it: the run itself read it alike)
    let device = crate::launch::client_profile(&args.engine, &[]).map_or("desktop", |(profile, _)| profile.device.kind().name()).to_string();
    let mut probes = Vec::new();
    for (index, (factor, client)) in timing_probes(&device).into_iter().enumerate() {
        let probe_out = out.join(format!("timing-check-{index}"));
        let mut probe = args.clone();
        probe.out = Some(probe_out.clone());
        probe.timing_check = false;
        probe.clock_probe = Some(factor);
        let recorded = start(&probe, host, false).and_then(|(emulator, _)| {
            let result = record_in(&emulator, &probe, host);
            release(emulator);
            result
        });
        let mut verdict = match recorded {
            Ok(_) => compare_recordings(&out, &probe_out),
            Err(error) => json!({ "error": error }),
        };
        verdict["factor"] = json!((factor * 1000.0).round() / 1000.0);
        verdict["client"] = json!(client);
        let _ = std::fs::remove_dir_all(&probe_out);
        probes.push(verdict);
    }
    let failed: Vec<&Json> = probes.iter().filter(|probe| probe["error"].is_string()).collect();
    let hinging: Vec<&Json> = probes.iter().filter(|probe| probe["hinges"] == true).collect();
    let rank = |probe: &&Json| difference_rank(probe["first"]["at"].as_f64().unwrap_or(f64::INFINITY), probe["first"]["list"].as_str().unwrap_or(""), args.fps.max(1.0));
    let first = hinging.iter().min_by(|a, b| rank(a).cmp(&rank(b))).map(|probe| {
        let mut first = probe["first"].clone();
        first["factor"] = probe["factor"].clone();
        first["client"] = probe["client"].clone();
        first
    });
    let factors: Vec<f64> = probes.iter().filter_map(|probe| probe["factor"].as_f64()).collect();
    let (lowest, highest) = (factors.iter().copied().fold(f64::INFINITY, f64::min), factors.iter().copied().fold(0.0f64, f64::max));
    let mut verdict = json!({
        "hinges": if failed.len() == probes.len() { Json::Null } else { json!(!hinging.is_empty()) },
        "first": first,
        "probes": probes,
        "range": {
            "factors": [lowest, highest],
            "band": [FIDELITY_BAND.0, FIDELITY_BAND.1], "phone": [PHONE_SCRIPTS_BAND.0, PHONE_SCRIPTS_BAND.1], "device": device,
            "basis": probe_range_basis(),
        },
        "moved": format!("the in-frame clock ran on {} the modelled work, never frozen", factors.iter().map(|factor| format!("{}x", trim_factor(*factor))).collect::<Vec<_>>().join(", ")),
    });
    if let Some(error) = failed.first().and_then(|probe| probe["error"].as_str()) {
        verdict["error"] = json!(error);
    }
    let _ = std::fs::write(out.join("timing.json"), serde_json::to_string_pretty(&verdict).unwrap_or_default());
    if let Ok(text) = std::fs::read_to_string(out.join("summary.json")) {
        if let Ok(mut summary) = serde_json::from_str::<Json>(&text) {
            summary["timing"] = verdict.clone();
            let _ = std::fs::write(out.join("summary.json"), serde_json::to_string(&summary).unwrap_or(text));
        }
    }
    let tested = format!("tested {}x to {}x the modelled clock", trim_factor(lowest), trim_factor(highest));
    match (verdict["hinges"].as_bool(), &verdict["first"]) {
        (Some(true), first) => {
            let under: Vec<String> = hinging.iter().map(|probe| format!("{}x ({})", trim_factor(probe["factor"].as_f64().unwrap_or(0.0)), probe["client"].as_str().unwrap_or("?"))).collect();
            let steady: Vec<String> = verdict["probes"].as_array().into_iter().flatten().filter(|probe| probe["hinges"] == false).map(|probe| format!("{}x", trim_factor(probe["factor"].as_f64().unwrap_or(0.0)))).collect();
            done.line.push_str(&format!(
                "; hinges on sub-frame timing under {} from {:.3} s ({}: {}){}: an identical A/B there is not a pass",
                under.join(", "),
                first["at"].as_f64().unwrap_or(0.0),
                first["list"].as_str().unwrap_or("?"),
                first["what"].as_str().unwrap_or("?"),
                if steady.is_empty() { String::new() } else { format!("; no change at {}", steady.join(", ")) }
            ));
        }
        (Some(false), _) => done.line.push_str(&format!("; sub-frame timing: no change ({tested}: {})", verdict["probes"].as_array().into_iter().flatten().map(|probe| probe["client"].as_str().unwrap_or("?").to_string()).collect::<Vec<_>>().join(", "))),
        _ => done.line.push_str(&format!("; timing check failed: {}", verdict["error"].as_str().unwrap_or("?"))),
    }
    done.summary["timing"] = verdict;
    done
}

/// Which of two recordings' differences comes first: by frame, then what a client sees (playback, camera) before what it
/// hears, then what it prints, then the work a frame did (a budget's last write lands in the frame its work moved)
fn difference_rank(at: f64, list: &str, fps: f64) -> (i64, u8) {
    ((at * fps).round() as i64, match list { "sounds" => 1, "output" => 2, "frame work" => 3, _ => 0 })
}

/// What the probed range rests on, in words: the work clock's fidelity band, as r-engine's figures against a client's and as a
/// client's script time against r-engine's modelled work (the band's inverse), and a phone's script time against a desktop client's
fn probe_range_basis() -> String {
    let (r_engine_over_client_low, r_engine_over_client_high) = FIDELITY_BAND;
    let client_over_r_engine_low = trim_factor(1.0 / r_engine_over_client_high);
    let client_over_r_engine_high = trim_factor(1.0 / r_engine_over_client_low);
    let (phone_low, phone_high) = PHONE_SCRIPTS_BAND;
    format!(
        "the work clock's fidelity band (r-engine/client {r_engine_over_client_low}-{r_engine_over_client_high}x; client/model {client_over_r_engine_low}-{client_over_r_engine_high}x) and phone/desktop script time ({phone_low}-{phone_high}x)"
    )
}

/// A clock factor in a few digits: `0.83`, `2`, `8.32`
fn trim_factor(factor: f64) -> String {
    let text = format!("{factor:.2}");
    text.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// Where two recordings of one harness part: each of playback.json's lists (actions, tweens, motion), camera.json and
/// events.json's (output lines, sounds) compared entry by entry, and the work each frame did (summary.json's
/// `frame_work_ms`, when both recorded it); the first difference by time (an entry's `at`, else its `start` or `time`), and
/// how many entries differ.
pub(crate) fn compare_recordings(a: &Path, b: &Path) -> Json {
    let read = |dir: &Path, file: &str| -> Option<Json> { serde_json::from_str(&std::fs::read_to_string(dir.join(file)).ok()?).ok() };
    let (Some(first), Some(second)) = (read(a, "playback.json"), read(b, "playback.json")) else {
        return json!({ "error": "a recording has no playback.json" });
    };
    let mut lists: Vec<(String, Json, Json)> = ["actions", "tweens", "motion"].iter().map(|key| (key.to_string(), first[key].clone(), second[key].clone())).collect();
    lists.push(("camera".into(), read(a, "camera.json").unwrap_or(Json::Null), read(b, "camera.json").unwrap_or(Json::Null)));
    // (events.json: what the scripts printed, warned and raised, and the sounds they played and stopped, with their times)
    let (events_a, events_b) = (read(a, "events.json").unwrap_or(Json::Null), read(b, "events.json").unwrap_or(Json::Null));
    for key in ["output", "sounds"] {
        lists.push((key.to_string(), events_a[key].clone(), events_b[key].clone()));
    }
    // (the work each frame did: a script budgeting its work on os.clock does more or less of it a frame as the clock moves)
    let frame_work = |dir: &Path| -> Json {
        let Some(summary) = read(dir, "summary.json") else { return Json::Null };
        let fps = summary["fps"].as_f64().filter(|fps| *fps > 0.0).unwrap_or(60.0);
        Json::Array(summary["frame_work_ms"].as_array().cloned().unwrap_or_default().into_iter().enumerate().map(|(frame, ms)| json!({"at": frame as f64 / fps, "ms": ms})).collect())
    };
    let (work_a, work_b) = (frame_work(a), frame_work(b));
    if work_a.as_array().is_some_and(|work| !work.is_empty()) && work_b.as_array().is_some_and(|work| !work.is_empty()) {
        lists.push(("frame work".into(), work_a, work_b));
    }
    let time = |entry: &Json| entry["at"].as_f64().or_else(|| entry["start"].as_f64()).or_else(|| entry["time"].as_f64()).unwrap_or(0.0);
    // (a motion track's keys: where its first differing key is)
    let parted = |x: Option<&Json>, y: Option<&Json>| -> f64 {
        let keys = |entry: Option<&Json>| entry.and_then(|entry| entry["keys"].as_array()).cloned().unwrap_or_default();
        let (left, right) = (keys(x), keys(y));
        if left.is_empty() && right.is_empty() {
            return x.map(time).unwrap_or(f64::INFINITY).min(y.map(time).unwrap_or(f64::INFINITY));
        }
        (0..left.len().max(right.len()))
            .find(|&index| left.get(index) != right.get(index))
            .map(|index| left.get(index).map(time).unwrap_or(f64::INFINITY).min(right.get(index).map(time).unwrap_or(f64::INFINITY)))
            .unwrap_or(0.0)
    };
    let what = |entry: &Json| {
        let target = entry["target"].as_str().or_else(|| entry["path"].as_str()).or_else(|| entry["sound"].as_str()).unwrap_or("");
        let property = entry["property"].as_str().or_else(|| entry["kind"].as_str()).or_else(|| entry["event"].as_str()).unwrap_or("");
        let mut text = format!("{target} {property}").trim().to_string();
        if let Some(message) = entry["message"].as_str() {
            text = format!("{text} {:?}", message.chars().take(60).collect::<String>()).trim().to_string();
        }
        text
    };
    let mut differing = serde_json::Map::new();
    // (the first difference by frame, and within a frame what a client sees or hears before what it prints or works: a
    // budget's last write lands in the frame its work moved)
    let fps = read(a, "summary.json").and_then(|summary| summary["fps"].as_f64()).filter(|fps| *fps > 0.0).unwrap_or(60.0);
    let rank = |at: f64, list: &str| difference_rank(at, list, fps);
    let mut earliest: Option<(f64, String, String)> = None;
    for (name, left, right) in lists {
        let empty = Vec::new();
        let (left, right) = (left.as_array().unwrap_or(&empty), right.as_array().unwrap_or(&empty));
        let mut count = 0usize;
        for index in 0..left.len().max(right.len()) {
            let (x, y) = (left.get(index), right.get(index));
            // (a frame's work by its figure, to the nanosecond)
            let same = match (name.as_str(), x, y) {
                ("frame work", Some(x), Some(y)) => (x["ms"].as_f64().unwrap_or(0.0) - y["ms"].as_f64().unwrap_or(0.0)).abs() <= 1e-6,
                _ => x == y,
            };
            if same {
                continue;
            }
            count += 1;
            let entry = x.or(y).unwrap();
            let at = parted(x, y);
            let described = if name == "frame work" {
                format!("the frame's work {} ms against {} ms", x.and_then(|x| x["ms"].as_f64()).map_or("-".into(), |ms| format!("{ms:.4}")), y.and_then(|y| y["ms"].as_f64()).map_or("-".into(), |ms| format!("{ms:.4}")))
            } else {
                what(entry)
            };
            if earliest.as_ref().is_none_or(|(when, list, _)| rank(at, &name) < rank(*when, list)) {
                earliest = Some((at, name.clone(), described));
            }
        }
        differing.insert(name, json!(count));
    }
    match earliest {
        Some((at, list, what)) => json!({ "hinges": true, "first": { "at": at, "list": list, "what": what }, "differing": differing }),
        None => json!({ "hinges": false, "differing": differing }),
    }
}
