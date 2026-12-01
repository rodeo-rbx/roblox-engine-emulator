//! `r-engine record --service ...` / `r-engine run --service ...`: the command run by the service of this
//! build and environment ([`super`]) when one runs, or when jobs come in a burst ([`BURST`]): then it
//! is started (once, under a lock, detached from the caller) when missing. The client prints what the
//! command printed and exits with its code. It runs the command itself otherwise (a lone job), when
//! the service cannot be reached, and for a Luau profile (R_INTERFACE_LUAU_PROFILE or
//! R_INTERFACE_LUAU_ALLOC_PROFILE, sampled in the process that runs the VM).

use std::{
    fs::OpenOptions,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};

use serde_json::json;

use super::{ServiceInfo, build_id, env_digest, http, record_path, services_dir, token};
use crate::{launch, record::run as command};

const START_TIMEOUT: Duration = Duration::from_secs(60);

/// `r-engine record|run --service <args>`: the exit code.
pub fn cli(argv: &[String], record: bool) -> i32 {
    let started = Instant::now();
    let args: Vec<String> = launch::split_equals(argv).into_iter().filter(|arg| arg != "--service").collect();
    let host = launch::Host::default();
    // the client waits for the service's reply no longer than a run of its own would run (watchdog.rs)
    if let Err(error) = command::guard_process(if record { "record" } else { "run" }, &args, started) {
        eprintln!("{} {}: {error}", host.name, if record { "record" } else { "run" });
        return 1;
    }
    // (a profile is of this process, and so is a run's host, Context.HostCall's: the client runs the command itself)
    if ["R_INTERFACE_LUAU_PROFILE", "R_INTERFACE_LUAU_ALLOC_PROFILE"].iter().any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty())) || crate::profiler::requested(&args) || crate::hostcall::configured() {
        return run_here(&args, record);
    }
    let Some(state_dir) = super::default_state_dir("r-engine") else { return 2 };
    let name = if record { "record" } else { "run" };
    let body = json!({ "command": name, "args": absolute_paths(&named_project(args.clone())) }).to_string();
    let (build, env) = (build_id(), env_digest());
    let burst = burst(&state_dir, &build, &env);
    // the recorded service first, without a health check (a refused or foreign answer falls back
    // to finding or starting one, in a burst of jobs)
    let recorded = read_info(&record_path(&state_dir, &build, &env)).ok_or_else(String::new).and_then(|info| post(&state_dir, &info, body.as_bytes()));
    let replied = match recorded {
        Ok(reply) => Ok(reply),
        Err(_) if burst => ensure(&state_dir).and_then(|info| post(&state_dir, &info, body.as_bytes())),
        Err(_) => return run_here(&args, record),
    };
    match replied {
        Ok(reply) => {
            if args.iter().any(|arg| arg == "--profile") {
                eprintln!("client: {:.1} ms from its start to the reply", started.elapsed().as_secs_f64() * 1000.0);
            }
            eprint!("{}", reply["stderr"].as_str().unwrap_or_default());
            print!("{}", reply["stdout"].as_str().unwrap_or_default());
            reply["code"].as_i64().unwrap_or(1) as i32
        }
        Err(error) => {
            eprintln!("r-engine: no service ({error}); running here");
            run_here(&args, record)
        }
    }
}

/// The command run by this process after all, on a thread with an engine's stack ([`command::on_run_stack`]): the client
/// itself asks a service and prints its reply, which the thread it was called on is enough for (the `r-engine` binary calls
/// it on the process's first thread, with 1 MiB). The charge tally (`R_INTERFACE_CHARGE_TALLY`) is the thread's that ran the
/// engine, so it is printed from there.
fn run_here(args: &[String], record: bool) -> i32 {
    // (the pool a run of its own sizes, whichever way the client came to run it: a profile, a host, no service)
    super::size_pool();
    command::on_run_stack(|| {
        // (a host is its thread's: it holds the engine's constructor)
        let code = command::cli(args, &launch::Host::default(), record);
        crate::cost::dump_tally();
        code
    })
}

/// A job comes in a burst when one with this build and environment came within [`BURST`] before it
/// (the services folder's `<build>-<env>.last`, touched by every client): only then is a service
/// started. A lone job runs in its client: a warm service saved it nothing measurable (the core/slam
/// sim: 0.63 s and 1.31 core-s here, 0.75 s and 1.22 core-s through a warm service, 2026-11-02), and
/// starting one cost ~0.4 s and ~0.4 core-s more and left ~400 MB held until it exited. The jobs of a
/// burst (a batch, @align passes, parallel lanes) share the service and its prepared runs.
const BURST: Duration = Duration::from_secs(10);

fn burst(state_dir: &Path, build: &str, env: &str) -> bool {
    let last = services_dir(state_dir).join(format!("{build}-{env}.last"));
    let now = SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis();
    let previous = std::fs::read_to_string(&last).ok().and_then(|text| text.trim().parse::<u128>().ok());
    if std::fs::create_dir_all(services_dir(state_dir)).and_then(|()| std::fs::write(&last, now.to_string())).is_err() {
        return true;
    }
    previous.is_some_and(|previous| now.saturating_sub(previous) <= BURST.as_millis())
}

/// `r-engine serve --warm [engine options]`: this build's service for this environment (started when
/// missing) reads in what a first recording of the project reads (record::run::warm); prints its
/// JSON summary. The exit code: 0 when warm, 1 when there is no service or the warm-up failed.
pub fn warm(args: &[String]) -> i32 {
    let Some(state_dir) = super::default_state_dir("r-engine serve --warm") else { return 2 };
    // the service runs in its state dir, so a standalone warm-up carries the current folder as its project
    let args = if crate::is_standalone_binary() { named_project(args.to_vec()) } else { args.to_vec() };
    let body = json!({ "command": "warm", "args": absolute_paths(&args) }).to_string();
    match ensure(&state_dir).and_then(|info| post(&state_dir, &info, body.as_bytes())) {
        Ok(reply) => {
            eprint!("{}", reply["stderr"].as_str().unwrap_or_default());
            print!("{}", reply["stdout"].as_str().unwrap_or_default());
            reply["code"].as_i64().unwrap_or(1) as i32
        }
        Err(error) => {
            eprintln!("r-engine serve --warm: no service ({error})");
            1
        }
    }
}

/// The arguments with the client's current folder added as `--project`, because the service runs in its state dir and
/// cannot tell which folder the run's relative local paths belong to. A standalone run with no project and no roots
/// gets it, whatever `--repo` names. A host, or a binary in a checkout, only gets it for a run of mounts alone.
pub fn named_project(mut args: Vec<String>) -> Vec<String> {
    let mut standalone_without_project = false;
    if crate::is_standalone_binary() {
        // Decide from the parsed arguments, as a direct run does: `--roots ""` and `--roots ";;"` parse as no roots, and a
        // repeated `--roots` keeps its last value. Arguments that do not parse go to the service as they are, which
        // reports the error.
        let Ok(parsed) = launch::parse(&args) else { return args };
        standalone_without_project = parsed.project.is_none() && parsed.roots.is_empty() && parsed.rojo.is_none() && parsed.place_file.is_none();
    }
    // The mounts-only check looks at the argument words only, so an empty `--roots` value counts as a project. A Rojo
    // project file names the project's folder itself (its own folder), as the client's absolute path.
    let has = |key: &str| args.iter().any(|arg| arg == key);
    let host_mounts_without_project = !has("--project") && !has("--roots") && !has("--rojo") && !has("--place-file") && (has("--mount") || has("--instance"));
    if standalone_without_project || host_mounts_without_project {
        if let Ok(dir) = std::env::current_dir() {
            args.push("--project".into());
            args.push(dir.to_string_lossy().into_owned());
        }
    }
    args
}

/// The arguments with every path the service reads or writes absolute (it runs elsewhere).
pub fn absolute_paths(args: &[String]) -> Vec<String> {
    let absolute = |path: &str| launch::absolute(path);
    let mut result = Vec::with_capacity(args.len());
    let mut index = 0;
    while index < args.len() {
        let key = args[index].as_str();
        result.push(args[index].clone());
        let Some(value) = args.get(index + 1) else { break };
        let converted = match key {
            "--harness" | "--out" | "--dir" | "--dump-scene" | "--project" | "--snapshot" | "--snapshot-dir" | "--repo" | "--rojo" | "--place-file" => Some(absolute(value)),
            // the service runs in another folder, so a standalone client's relative file name must name the client's file;
            // a host keeps forwarding it unchanged
            "--frame-times" if crate::is_standalone_binary() => Some(absolute(value)),
            "--context" if !value.trim_start().starts_with('{') => Some(absolute(value)),
            // (a client profile's files: its presets and inline JSON as they are)
            "--client-profile" => Some(crate::client_profile::absolute_spec(value)),
            "--roots" | "--animations" => Some(value.split(';').filter(|dir| !dir.is_empty()).map(absolute).collect::<Vec<_>>().join(";")),
            "--mount" => Some(match value.split_once('=') {
                Some((at, path)) => format!("{at}={}", absolute(path)),
                None => value.clone(),
            }),
            _ => None,
        };
        if let Some(converted) = converted {
            result.push(converted);
            index += 2;
        } else {
            index += 1;
        }
    }
    result
}

/// The service a record names, when its process still runs an r-engine binary. A record outlives a service
/// that did not exit by itself (a crash, a kill, a reboot), and connecting to a port nothing listens
/// on takes Windows ~0.5 s per attempt.
fn read_info(path: &Path) -> Option<ServiceInfo> {
    let info: ServiceInfo = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    alive(info.pid).then_some(info)
}

#[cfg(windows)]
fn alive(pid: u32) -> bool {
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut std::ffi::c_void;
        fn GetExitCodeProcess(process: *mut std::ffi::c_void, code: *mut u32) -> i32;
        fn QueryFullProcessImageNameW(process: *mut std::ffi::c_void, flags: u32, name: *mut u16, size: *mut u32) -> i32;
        fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
    }
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return false;
    }
    let mut code = 0u32;
    let running = unsafe { GetExitCodeProcess(process, &mut code) } != 0 && code == STILL_ACTIVE;
    // (a pid another process has since: its image is not an r-engine binary)
    let mut name = [0u16; 1024];
    let mut size = name.len() as u32;
    let image = (unsafe { QueryFullProcessImageNameW(process, 0, name.as_mut_ptr(), &mut size) } != 0).then(|| String::from_utf16_lossy(&name[..size as usize]));
    unsafe { CloseHandle(process) };
    running && image.is_some_and(|image| Path::new(&image).file_name().is_some_and(|file| file.to_string_lossy().to_ascii_lowercase().starts_with("r-engine")))
}

#[cfg(not(windows))]
fn alive(_pid: u32) -> bool {
    true
}

/// Every service recorded for the state dir, running or not.
fn recorded(state_dir: &Path) -> Vec<ServiceInfo> {
    let Ok(entries) = std::fs::read_dir(services_dir(state_dir)) else { return Vec::new() };
    entries.flatten().filter(|entry| entry.path().extension().is_some_and(|extension| extension == "json")).filter_map(|entry| read_info(&entry.path())).collect()
}

/// The proof a request to the service `info` records carries ([`token`]): none for a service from before tokens, whose
/// record has no nonce, or when the state dir holds no token this account can read.
fn proof(state_dir: &Path, info: &ServiceInfo) -> Option<String> {
    if info.nonce.is_empty() {
        return None;
    }
    token::read(&services_dir(state_dir)).map(|token| token::proof(&token, info.port, &info.nonce))
}

/// A request to the service `info` records, with its proof.
fn request(state_dir: &Path, info: &ServiceInfo, method: &str, path: &str, body: &[u8], timeout: Duration) -> Result<(u16, Vec<u8>), String> {
    http::request(info.port, method, path, proof(state_dir, info).as_deref(), body, timeout)
}

pub(super) fn health(state_dir: &Path, info: &ServiceInfo) -> Option<serde_json::Value> {
    let (status, body) = request(state_dir, info, "GET", "/health", b"", Duration::from_secs(3)).ok()?;
    (status == 200).then(|| serde_json::from_slice(&body).ok()).flatten()
}

fn ready(state_dir: &Path, info: &ServiceInfo, build: &str, env: &str) -> bool {
    info.build == build && info.env == env && health(state_dir, info).is_some_and(|health| !health["shuttingDown"].as_bool().unwrap_or(false))
}

/// The running services of the state dir with their health.
pub fn status(state_dir: &Path) -> Vec<(ServiceInfo, serde_json::Value)> {
    recorded(state_dir).into_iter().filter_map(|info| Some((info.clone(), health(state_dir, &info)?))).collect()
}

/// Asks every service of the state dir to exit once its jobs finish; how many agreed to.
pub fn stop(state_dir: &Path) -> usize {
    recorded(state_dir).iter().filter(|info| request(state_dir, info, "POST", "/shutdown", b"{}", Duration::from_secs(3)).is_ok_and(|(status, _)| status == 200)).count()
}

/// The record of the service running this build with this environment, started if needed.
pub fn ensure(state_dir: &Path) -> Result<ServiceInfo, String> {
    let (build, env) = (build_id(), env_digest());
    let record = record_path(state_dir, &build, &env);
    if let Some(info) = read_info(&record).filter(|info| ready(state_dir, info, &build, &env)) {
        return Ok(info);
    }
    std::fs::create_dir_all(services_dir(state_dir)).map_err(|e| e.to_string())?;
    let lock = services_dir(state_dir).join(format!("{build}-{env}.lock"));
    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        match OpenOptions::new().write(true).create_new(true).open(&lock) {
            Ok(_) => break,
            Err(_) => {
                // another client is starting it: wait for theirs, or take over a stale lock
                if let Some(info) = read_info(&record).filter(|info| ready(state_dir, info, &build, &env)) {
                    return Ok(info);
                }
                let stale = std::fs::metadata(&lock).and_then(|meta| meta.modified()).map(|time| SystemTime::now().duration_since(time).unwrap_or_default() > START_TIMEOUT).unwrap_or(true);
                if stale {
                    let _ = std::fs::remove_file(&lock);
                    continue;
                }
                if Instant::now() > deadline {
                    return Err("timed out waiting for another process to start the service".into());
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
    let result = match read_info(&record).filter(|info| ready(state_dir, info, &build, &env)) {
        Some(info) => Ok(info),
        None => start(state_dir, &build, &env),
    };
    let _ = std::fs::remove_file(&lock);
    result
}

/// Where a service's process gets its program from, so that the binary can be rebuilt, removed or renamed while the
/// service runs, without a copy of it where the system allows ([`ServiceBinary::chosen`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ServiceBinary {
    /// The binary itself, at its own path. Unix: a running program's file can be removed and replaced, and the
    /// process keeps the file it started from.
    Itself,
    /// Another name of the binary's file in the state dir (`<state dir>/bin/r-engine-<build>.exe`, a hard link), and a
    /// copy where no link can be made (another volume, a file system without links). Windows keeps the last name of a
    /// running program's file and lets every other name go: Cargo and an installer that remove or rename the binary
    /// before they write the new one go on working, and the service's own name keeps the old file until it exits
    /// (measured 2026-11-28 on NTFS and ReFS: with a process running from one of three names of a file, the other two
    /// were deleted and made again as new files, as a build does; the running name itself could be renamed, not
    /// deleted). What a link gives up is writing over the binary in place while its service runs: the system refuses
    /// that for every name of a running program's file.
    Link,
    /// A copy in the state dir, the binary's own file left alone: for a binary something writes over in place while
    /// its services run. A virus scanner reads every new copy of an executable in full (Windows Defender: half a
    /// second of CPU and of wall time for each copy of r-engine), and a link to a file it has read is no new file to it.
    Copy,
}

impl ServiceBinary {
    /// `R_ENGINE_SERVICE_LINK`: `0` a copy, `1` a link, and otherwise what costs no copy on the system (`unix`: the binary
    /// itself; Windows: a link).
    fn chosen(setting: Option<&str>, unix: bool) -> ServiceBinary {
        match setting {
            Some("0") => ServiceBinary::Copy,
            Some("1") => ServiceBinary::Link,
            _ if unix => ServiceBinary::Itself,
            _ => ServiceBinary::Link,
        }
    }
}

/// Whether the file `target` in a state dir's `bin` is the binary `exe` as a service asked for it: with `link` a name
/// of the binary's own file, or a file of its own with the binary's bytes (where no link could be made); without, only
/// a file of its own with the binary's bytes. A file that merely has the name is not taken for the binary: a link is
/// no independent copy, and a file of other bytes is not this build.
fn usable(target: &Path, exe: &Path, link: bool) -> bool {
    match crate::files::same_file_checked(target, exe) {
        Some(true) => link,
        Some(false) => same_bytes(target, exe),
        None => link && same_bytes(target, exe),
    }
}

/// Whether two files hold the same bytes (their lengths first, then their content, block by block)
fn same_bytes(left: &Path, right: &Path) -> bool {
    use std::io::Read;
    let (Ok(left_meta), Ok(right_meta)) = (std::fs::metadata(left), std::fs::metadata(right)) else { return false };
    if left_meta.len() != right_meta.len() || !left_meta.is_file() || !right_meta.is_file() {
        return false;
    }
    let (Ok(mut left), Ok(mut right)) = (std::fs::File::open(left), std::fs::File::open(right)) else { return false };
    let (mut left_block, mut right_block) = (vec![0u8; 1 << 16], vec![0u8; 1 << 16]);
    let mut remaining = left_meta.len();
    while remaining > 0 {
        let take = remaining.min(left_block.len() as u64) as usize;
        if left.read_exact(&mut left_block[..take]).is_err() || right.read_exact(&mut right_block[..take]).is_err() || left_block[..take] != right_block[..take] {
            return false;
        }
        remaining -= take as u64;
    }
    true
}

/// Publishes `exe` to `target` (linking when `link` is true and supported, else copying) via a unique temp file.
fn publish_binary(exe: &Path, directory: &Path, name: &str, target: &Path, link: bool) -> Result<PathBuf, String> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let temporary = directory.join(format!("{name}.{}-{seq}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&temporary);
    // (the link names the file itself: a link to a symbolic link would start whatever it pointed at later)
    let linked = link && std::fs::canonicalize(exe).and_then(|file| std::fs::hard_link(file, &temporary)).is_ok();
    if !linked {
        std::fs::copy(exe, &temporary).map_err(|e| {
            let _ = std::fs::remove_file(&temporary);
            format!("copying the service binary: {e}")
        })?;
    }
    match std::fs::rename(&temporary, target) {
        Ok(()) => Ok(target.to_path_buf()),
        Err(error) => {
            let _ = std::fs::remove_file(&temporary);
            // (a file in the way that a running service holds: taken only when it is the binary as asked for)
            if target.exists() && usable(target, exe, link) {
                return Ok(target.to_path_buf());
            }
            Err(format!("publishing the service binary {}: {error}", target.display()))
        }
    }
}

/// The lock on a state dir's service binaries (`<state dir>/services/bin.lock`, outside `bin/`), held while one
/// starter publishes its binary, removes other builds' and starts its service: released when dropped.
struct BinLock(#[allow(dead_code)] std::fs::File);

/// Takes the lock on the state dir's service binaries, waiting for another starter's. A lock that cannot be taken is
/// an error: without it this starter would publish and remove files while another does, so it does neither.
fn lock_bin(state_dir: &Path) -> Result<BinLock, String> {
    let dir = services_dir(state_dir);
    std::fs::create_dir_all(&dir).map_err(|e| format!("making {}: {e}", dir.display()))?;
    let path = dir.join("bin.lock");
    let file = OpenOptions::new().create(true).truncate(false).write(true).open(&path).map_err(|e| format!("opening {}: {e}", path.display()))?;
    file.lock().map_err(|e| format!("locking {}: {e}", path.display()))?;
    Ok(BinLock(file))
}

/// The file a service of `build` runs in the state dir (`<state dir>/bin/r-engine-<build>.exe`), made when missing: with
/// `link` a hard link to the binary `exe` where one can be made, else a copy of it ([`ServiceBinary`]). Other builds'
/// files there are removed once not running.
#[cfg(test)]
fn service_binary(exe: &Path, state_dir: &Path, build: &str, link: bool) -> Result<PathBuf, String> {
    service_binary_held(exe, state_dir, build, link).map(|(path, _lock)| path)
}

/// [`service_binary`]'s file and the lock it was published under ([`BinLock`]). The caller keeps the lock until its
/// service's process is started from the file: another starter, of another build, removes every file in `bin` that is
/// no build's on record, and a file published a moment ago has no record yet. Released before the start, the file
/// could be gone when the process is made; a running program's file stays (Windows refuses to remove the name a
/// process runs from, and elsewhere the process keeps the file whatever happens to its name).
///
/// A file already there under the build's name is used only when it is the binary as asked for ([`usable`]); else it
/// is replaced, or, when a running service holds it, the build's second name (`r-engine-<build>-copy.exe`) is used the
/// same way.
fn service_binary_held(exe: &Path, state_dir: &Path, build: &str, link: bool) -> Result<(PathBuf, BinLock), String> {
    let bin_lock = lock_bin(state_dir)?;
    let directory = state_dir.join("bin");
    std::fs::create_dir_all(&directory).map_err(|e| e.to_string())?;
    let extension = exe.extension().map(|extension| format!(".{}", extension.to_string_lossy())).unwrap_or_default();
    let mut chosen = None;
    let mut failure = None;
    for name in [format!("r-engine-{build}{extension}"), format!("r-engine-{build}-copy{extension}")] {
        let target = directory.join(&name);
        if target.exists() && usable(&target, exe, link) {
            chosen = Some((target, name));
            break;
        }
        match publish_binary(exe, &directory, &name, &target, link) {
            Ok(path) => {
                chosen = Some((path, name));
                break;
            }
            Err(error) => failure = failure.or(Some(error)),
        }
    }
    let Some((chosen_path, chosen_name)) = chosen else {
        return Err(failure.unwrap_or_else(|| "publishing the service binary".into()));
    };
    remove_other_builds(&directory, Some(&chosen_name), &kept_builds(state_dir));
    Ok((chosen_path, bin_lock))
}

/// The builds whose files in a state dir's `bin` stay: those with a service on record, and those a starter is
/// starting now (its start lock in `services`, `<build>-<env>.lock`, not stale: [`ensure`]), whose service has no
/// record yet.
fn kept_builds(state_dir: &Path) -> Vec<String> {
    let mut builds: Vec<String> = recorded(state_dir).into_iter().map(|info| info.build).collect();
    if let Ok(entries) = std::fs::read_dir(services_dir(state_dir)) {
        let now = SystemTime::now();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            // (`<build>-<env>.lock`: the build's own name holds `-` too, the environment's digest none)
            let Some((build, _env)) = name.strip_suffix(".lock").and_then(|stem| stem.rsplit_once('-')) else { continue };
            let stale = entry.metadata().ok().and_then(|meta| meta.modified().ok()).and_then(|time| now.duration_since(time).ok()).is_some_and(|age| age > START_TIMEOUT);
            if !stale {
                builds.push(build.to_string());
            }
        }
    }
    builds
}

/// Removes the service binaries in a state dir's `bin` but `keep` (and any build in `live_builds`: one with a service
/// on record or being started, [`kept_builds`]; and an in-flight `.tmp` file from a concurrent starter): other builds'
/// (one that still runs stays on Windows and goes on a later start), and every non-live one when the service runs the
/// binary itself. The caller holds the state dir's [`BinLock`].
fn remove_other_builds(directory: &Path, keep: Option<&str>, live_builds: &[String]) {
    let Ok(entries) = std::fs::read_dir(directory) else { return };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let file = entry.file_name().to_string_lossy().into_owned();
        if Some(file.as_str()) == keep || !file.starts_with("r-engine-") {
            continue;
        }
        // Never delete another concurrent starter's fresh temp file; only reap genuinely stale ones.
        if file.ends_with(".tmp") {
            let stale = entry
                .metadata()
                .ok()
                .and_then(|meta| meta.modified().ok())
                .and_then(|time| now.duration_since(time).ok())
                .is_some_and(|age| age > START_TIMEOUT);
            if !stale {
                continue;
            }
        }
        if live_builds.iter().any(|build| { let stem = format!("r-engine-{build}"); file.starts_with(&stem) && (file.len() == stem.len() || matches!(file.as_bytes()[stem.len()], b'.' | b'-')) }) {
            continue;
        }
        let _ = std::fs::remove_file(entry.path());
    }
}

fn source() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    // Hand the service the checkout-matching candidate when either the unresolved launch path (junctioned
    // or symlinked `target`) or the resolved executable (symlinked binary such as `~/.local/bin/r-engine`) is
    // inside a checkout; otherwise keep the unresolved launch path.
    Some(crate::service_source(&exe).display().to_string())
}

fn same_source(a: Option<&str>, b: Option<&str>) -> bool {
    let (Some(a), Some(b)) = (a, b) else { return false };
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn start(state_dir: &Path, build: &str, env: &str) -> Result<ServiceInfo, String> {
    // (the service runs in its state dir: a relative one is the caller's)
    let state_dir = &std::path::absolute(state_dir).map_err(|e| format!("{}: {e}", state_dir.display()))?;
    let running = std::env::current_exe().map_err(|e| format!("locating r-engine: {e}"))?;
    // (the binaries' lock is kept until the service's process is started from its file: service_binary_held)
    let (exe, bin_lock) = match ServiceBinary::chosen(std::env::var("R_ENGINE_SERVICE_LINK").ok().as_deref(), cfg!(unix)) {
        ServiceBinary::Itself => {
            // (what an earlier start left in the state dir; a service that still runs from one, or is being started
            // from one, keeps its file. Without the lock nothing is removed: the files go on a later start.)
            let bin_lock = lock_bin(state_dir).ok();
            if bin_lock.is_some() {
                remove_other_builds(&state_dir.join("bin"), None, &kept_builds(state_dir));
            }
            (running, bin_lock)
        }
        ServiceBinary::Link => service_binary_held(&running, state_dir, build, true).map(|(exe, lock)| (exe, Some(lock)))?,
        ServiceBinary::Copy => service_binary_held(&running, state_dir, build, false).map(|(exe, lock)| (exe, Some(lock)))?,
    };
    let log = OpenOptions::new().create(true).append(true).open(state_dir.join("serve.log")).map_err(|e| format!("opening serve.log: {e}"))?;
    let source = source();
    let mut command = std::process::Command::new(&exe);
    command.arg("serve").arg("--state-dir").arg(state_dir).arg("--build").arg(build).arg("--env").arg(env);
    if let Some(source) = &source {
        command.arg("--source").arg(source);
    }
    // started in its state dir: a process holds the folder it runs in, and the caller's may be a worktree about to be removed
    command.current_dir(state_dir);
    if crate::is_standalone_binary() {
        // exactly the environment the service key was hashed from
        command.env_clear().envs(launch::worker_environment());
    } else {
        command.envs(launch::path_variables());
    }
    command.stdin(std::process::Stdio::null()).stdout(log.try_clone().map_err(|e| e.to_string())?).stderr(log);
    let child = spawn_detached(&mut command).map_err(|e| format!("starting the service: {e}"))?;
    drop(bin_lock);
    let pid = child.id();
    let deadline = Instant::now() + START_TIMEOUT;
    let record = record_path(state_dir, build, env);
    while Instant::now() < deadline {
        if let Some(info) = read_info(&record).filter(|info| info.pid == pid && health(state_dir, info).is_some()) {
            // earlier builds of the same executable are superseded: they finish and exit
            for old in recorded(state_dir) {
                if old.build != build && same_source(old.source.as_deref(), source.as_deref()) {
                    let _ = request(state_dir, &old, "POST", "/shutdown", b"{}", Duration::from_secs(3));
                }
            }
            return Ok(info);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Err(format!("the service did not come up (see {})", state_dir.join("serve.log").display()))
}

#[cfg(windows)]
fn spawn_detached(command: &mut std::process::Command) -> std::io::Result<std::process::Child> {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    const HANDLE_FLAG_INHERIT: u32 = 1;
    // STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE
    const STANDARD: [u32; 3] = [-10i32 as u32, -11i32 as u32, -12i32 as u32];
    unsafe extern "system" {
        fn GetStdHandle(which: u32) -> *mut std::ffi::c_void;
        fn SetHandleInformation(handle: *mut std::ffi::c_void, mask: u32, flags: u32) -> i32;
    }
    // The child would otherwise inherit this process's stdout / stderr: a caller reading them
    // through a pipe (a preview tool, a shell) would never see them close while the
    // service lives.
    let handles: Vec<_> = STANDARD.iter().map(|&which| unsafe { GetStdHandle(which) }).filter(|handle| !handle.is_null() && *handle as isize != -1).collect();
    for &handle in &handles {
        unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) };
    }
    // Outlive the caller's job object (some shells kill their process trees) when allowed.
    command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB);
    let child = command.spawn().or_else(|_| {
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
        command.spawn()
    });
    for &handle in &handles {
        unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) };
    }
    child
}

#[cfg(not(windows))]
fn spawn_detached(command: &mut std::process::Command) -> std::io::Result<std::process::Child> {
    use std::os::unix::process::CommandExt;
    command.process_group(0);
    command.spawn()
}

fn post(state_dir: &Path, info: &ServiceInfo, body: &[u8]) -> Result<serde_json::Value, String> {
    let (status, response) = request(state_dir, info, "POST", "/job", body, Duration::from_secs(3600))?;
    let value: serde_json::Value = serde_json::from_slice(&response).map_err(|e| format!("service reply: {e}"))?;
    if status != 200 {
        return Err(value["error"].as_str().unwrap_or("the job failed").to_string());
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A record whose process is gone, or whose pid another program has now, names no service.
    #[test]
    fn a_dead_or_foreign_pid_is_no_service() {
        assert!(!alive(std::process::id()), "this test binary is not an r-engine binary");
        let mut child = std::process::Command::new("cmd").args(["/C", "exit 0"]).spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        assert!(!alive(pid), "an exited process");
    }

    /// The service's binary is a copy of the running one, or with `link` a hard link to it; a build's
    /// file is made once, and other builds' files go
    #[cfg(feature = "bundles")]
    #[test]
    fn the_service_binary_is_a_copy_or_with_link_a_hard_link() {
        let state = std::env::temp_dir().join(format!("r-engine-service-binary-{}-{}", std::process::id(), SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let (copied, linked) = (state.join("copied"), state.join("linked"));
        std::fs::create_dir_all(linked.join("bin")).unwrap();
        std::fs::write(linked.join("bin").join("r-engine-old"), "an earlier build's").unwrap();
        // (a stand-in for the binary beside them, on their volume: a copy of this test's own would be a 100 MB one)
        let exe = state.join("r-engine.exe");
        std::fs::write(&exe, "the running binary").unwrap();
        let copy = service_binary(&exe, &copied, "b", false).unwrap();
        let link = service_binary(&exe, &linked, "b", true).unwrap();
        assert_eq!(copy, copied.join("bin").join("r-engine-b.exe"));
        assert_eq!(std::fs::read(&copy).unwrap(), b"the running binary");
        assert!(!crate::files::same_file(&copy, &exe), "a copy is a file of its own");
        assert!(crate::files::same_file(&link, &exe), "a link is the binary's own file");
        assert_eq!(service_binary(&exe, &linked, "b", true).unwrap(), link, "made once");
        let left: Vec<String> = std::fs::read_dir(linked.join("bin")).unwrap().map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(left, [link.file_name().unwrap().to_string_lossy().into_owned()], "no other build's file nor a temporary one");
        // Switching from link=true to link=false (R_ENGINE_SERVICE_LINK=0) must produce an independent copy rather than reusing the hard link.
        let copy_after_link = service_binary(&exe, &linked, "b", false).unwrap();
        assert!(!crate::files::same_file(&copy_after_link, &exe), "R_ENGINE_SERVICE_LINK=0 must not reuse an existing hard link");
        assert_eq!(std::fs::read(&copy_after_link).unwrap(), b"the running binary");
        // Cleanup must not delete another concurrent starter's fresh .tmp file.
        let fresh_tmp = linked.join("bin").join("r-engine-other.99999-0.tmp");
        std::fs::write(&fresh_tmp, "in-flight").unwrap();
        let _ = service_binary(&exe, &linked, "b", false).unwrap();
        assert!(fresh_tmp.exists(), "cleanup must preserve another starter's fresh temp file");
        // A rename failure when target does not exist must return Err, never silently succeed.
        let bad_target = linked.join("bin").join("missing-dir").join("r-engine-z.exe");
        assert!(publish_binary(&exe, &linked.join("bin"), "r-engine-z.exe", &bad_target, false).is_err());
        let _ = std::fs::remove_dir_all(&state);
    }

    /// A file that is already there under the build's name is the service's binary only when it is the binary as asked
    /// for: a copy must be a file of its own with the binary's bytes, a link the binary's own file (or such a copy,
    /// where no link can be made). Any other file of that name is replaced, not started.
    #[test]
    fn a_file_under_the_builds_name_is_used_only_when_it_is_the_binary() {
        let state = std::env::temp_dir().join(format!("r-engine-service-verify-{}-{}", std::process::id(), SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let bin = state.join("state").join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = state.join("r-engine.exe");
        std::fs::write(&exe, "the running binary").unwrap();
        let target = bin.join("r-engine-b.exe");
        for link in [false, true] {
            // another file of the build's name: the same length and other bytes, then another length
            for other in ["the running binarx", "something else entirely"] {
                // (a file of its own: written through a link left by the round before, it would be the binary's own file)
                let _ = std::fs::remove_file(&target);
                std::fs::write(&target, other).unwrap();
                assert!(!usable(&target, &exe, link));
                let chosen = service_binary(&exe, &state.join("state"), "b", link).unwrap();
                assert_eq!(chosen, target, "replaced in place");
                assert_eq!(std::fs::read(&chosen).unwrap(), b"the running binary", "a file that only has the name is not started (link {link})");
                assert_eq!(crate::files::same_file(&chosen, &exe), link && crate::files::same_file(&chosen, &exe));
                assert!(usable(&chosen, &exe, link));
            }
        }
        // a copy that is the binary's bytes is kept as it is, for a copy and for a link alike
        std::fs::remove_file(&target).unwrap();
        std::fs::copy(&exe, &target).unwrap();
        let id = crate::files::file_id(&target);
        for link in [false, true] {
            assert_eq!(service_binary(&exe, &state.join("state"), "b", link).unwrap(), target);
            assert_eq!(crate::files::file_id(&target), id, "not made again (link {link})");
        }
        // a link is no independent copy
        std::fs::remove_file(&target).unwrap();
        std::fs::hard_link(&exe, &target).unwrap();
        assert!(usable(&target, &exe, true) && !usable(&target, &exe, false));
        assert!(!same_bytes(&target, &state.join("missing")) && same_bytes(&target, &exe));
        let _ = std::fs::remove_dir_all(&state);
    }

    /// A starter keeps the binaries' lock from the moment its binary is published until its service's process is
    /// started, and another starter's cleanup leaves the files of a build that is being started (its start lock) or
    /// has a service on record. Before, the lock was let go as soon as the file was published: another build's starter
    /// then removed it, a file no record named yet, before the first one's process was made.
    #[test]
    fn a_binary_published_a_moment_ago_is_not_removed_by_another_builds_start() {
        let state = std::env::temp_dir().join(format!("r-engine-service-race-{}-{}", std::process::id(), SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let dir = state.join("state");
        std::fs::create_dir_all(&dir).unwrap();
        let exe = state.join("r-engine.exe");
        std::fs::write(&exe, "the running binary").unwrap();
        // (build names hold `-`, as build_id's do)
        let (first_build, second_build) = ("0.1.0-18-1000", "0.1.0-18-2000");
        // the first starter publishes its binary and still holds the lock: its process is not started yet
        let (first, held) = service_binary_held(&exe, &dir, first_build, true).unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        let second = {
            let (exe, dir) = (exe.clone(), dir.clone());
            std::thread::spawn(move || {
                let published = service_binary(&exe, &dir, second_build, true).unwrap();
                sender.send(()).unwrap();
                published
            })
        };
        assert!(receiver.recv_timeout(Duration::from_millis(300)).is_err(), "another build's starter waits for the lock");
        assert!(first.exists(), "the binary is there while its starter holds the lock");
        // (a stand-in for the start: the first starter's process is made, then the lock is let go)
        drop(held);
        receiver.recv_timeout(Duration::from_secs(20)).expect("the second starter goes on once the lock is free");
        let second = second.join().unwrap();
        assert!(second.exists() && !first.exists(), "a build with no service and no start under way is removed, as before");
        // a build that is being started (its start lock) keeps its file through another build's start
        let (first, held) = service_binary_held(&exe, &dir, first_build, true).unwrap();
        drop(held);
        let start_lock = services_dir(&dir).join(format!("{first_build}-0123456789abcdef.lock"));
        std::fs::write(&start_lock, "").unwrap();
        assert_eq!(kept_builds(&dir), [first_build.to_string()]);
        let second = service_binary(&exe, &dir, second_build, true).unwrap();
        assert!(first.exists() && second.exists(), "the file of a build that is being started stays");
        std::fs::remove_file(&start_lock).unwrap();
        assert!(kept_builds(&dir).is_empty());
        let _ = service_binary(&exe, &dir, second_build, true).unwrap();
        assert!(!first.exists(), "and goes once its start is over and it has no service");
        // a lock that cannot be taken fails the start: nothing is published or removed without it
        let blocked = state.join("blocked");
        std::fs::create_dir_all(&blocked).unwrap();
        std::fs::write(blocked.join("services"), "a file where the folder of the lock should be").unwrap();
        assert!(lock_bin(&blocked).is_err());
        assert!(service_binary(&exe, &blocked, first_build, true).is_err(), "no binary without the lock");
        assert!(!blocked.join("bin").exists());
        let _ = std::fs::remove_dir_all(&state);
    }

    /// With no setting a service's binary costs no copy: the binary itself on Unix, a link on Windows. `R_ENGINE_SERVICE_LINK`
    /// asks for a copy (0) or a link (1) on either.
    #[test]
    fn a_services_binary_is_no_copy_unless_one_is_asked_for() {
        for unix in [false, true] {
            assert_eq!(ServiceBinary::chosen(Some("0"), unix), ServiceBinary::Copy);
            assert_eq!(ServiceBinary::chosen(Some("1"), unix), ServiceBinary::Link);
        }
        for setting in [None, Some(""), Some("yes")] {
            assert_eq!(ServiceBinary::chosen(setting, true), ServiceBinary::Itself);
            assert_eq!(ServiceBinary::chosen(setting, false), ServiceBinary::Link);
        }
    }

    /// What lets a service run from a link to a binary that is rebuilt meanwhile (Windows): while a process runs from
    /// the link, the binary's own name is removed and made again as a new file, as Cargo and an installer do, and the
    /// process goes on with the old file, whose last name it keeps until it exits. Writing over the binary in place is
    /// what the system refuses meanwhile.
    #[cfg(all(windows, feature = "bundles"))]
    #[test]
    fn a_binary_is_removed_and_built_again_while_a_service_runs_from_its_link() {
        use std::process::Stdio;
        let state = std::env::temp_dir().join(format!("r-engine-service-link-{}-{}", std::process::id(), SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let install = state.join("install");
        std::fs::create_dir_all(&install).unwrap();
        // (a small program that runs a minute: the system's ping, as the binary)
        let ping = PathBuf::from(std::env::var_os("SystemRoot").expect("SystemRoot")).join("System32").join("ping.exe");
        let exe = install.join("r-engine.exe");
        std::fs::copy(ping, &exe).unwrap();
        let link = service_binary(&exe, &state.join("state"), "b", true).unwrap();
        assert!(crate::files::same_file(&link, &exe));
        let mut service = std::process::Command::new(&link).args(["-n", "60", "127.0.0.1"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        assert!(OpenOptions::new().write(true).open(&exe).is_err(), "a running program's file is not written over, under any of its names");
        std::fs::remove_file(&exe).expect("the binary's own name is removed while a service runs from the link");
        std::fs::write(&exe, "the next build").expect("and made again");
        assert!(!crate::files::same_file(&link, &exe), "the service keeps the file it started from");
        assert!(std::fs::remove_file(&link).is_err(), "whose last name stays while it runs");
        assert!(service.try_wait().unwrap().is_none(), "the service runs on");
        service.kill().unwrap();
        service.wait().unwrap();
        // (the system lets a program's file go a moment after its process ended)
        let deadline = Instant::now() + Duration::from_secs(5);
        let next = loop {
            let next = service_binary(&exe, &state.join("state"), "c", true).unwrap();
            if !link.exists() || Instant::now() > deadline {
                break next;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(next.exists() && !link.exists(), "once it exited its file goes, as another build's does");
        let _ = std::fs::remove_dir_all(&state);
    }

    /// A lone job runs in its client; one within [`BURST`] of the last (this build and environment)
    /// starts a service.
    #[test]
    fn only_a_burst_of_jobs_starts_a_service() {
        let state = std::env::temp_dir().join(format!("r-engine-burst-{}-{}", std::process::id(), SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        assert!(!burst(&state, "b", "e"), "the first job");
        assert!(burst(&state, "b", "e"), "the next one at once");
        assert!(!burst(&state, "b", "other"), "another environment's first");
        let old = SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() - BURST.as_millis() - 1000;
        std::fs::write(services_dir(&state).join("b-e.last"), old.to_string()).unwrap();
        assert!(!burst(&state, "b", "e"), "a job long after the last");
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn paths_are_made_absolute_and_other_arguments_kept() {
        let args: Vec<String> = ["--harness", "h.luau", "--seconds", "2", "--context", "{\"A\":1}", "--roots", "a;b", "--mount", "ReplicatedStorage/X=dir", "--verbose", "--animations", "anims", "--out", "o", "--rojo", "game.project.json", "--rojo-at", "ServerStorage/Game", "--client-profile", "phone;me.json", "--client-profile", "{\"device\":{\"kind\":\"touch\"}}", "--client-profile", "console;{\"identity\":{\"name\":\"a;b\"}};you.json"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let converted = absolute_paths(&args);
        let at = |key: &str| converted[converted.iter().position(|a| a == key).unwrap() + 1].clone();
        assert!(Path::new(&at("--harness")).is_absolute());
        assert!(Path::new(&at("--out")).is_absolute());
        assert_eq!(at("--seconds"), "2");
        assert_eq!(at("--context"), "{\"A\":1}");
        assert!(at("--roots").split(';').all(|root| Path::new(root).is_absolute()));
        assert!(Path::new(&at("--animations")).is_absolute());
        assert!(at("--mount").starts_with("ReplicatedStorage/X=") && Path::new(at("--mount").split_once('=').unwrap().1).is_absolute());
        assert!(Path::new(&at("--rojo")).is_absolute());
        assert_eq!(at("--rojo-at"), "ServerStorage/Game");
        // (a client profile's file absolute, its presets and inline JSON kept)
        let profiles: Vec<&String> = converted.iter().enumerate().filter(|(_, a)| *a == "--client-profile").map(|(i, _)| &converted[i + 1]).collect();
        let (preset, file) = profiles[0].split_once(';').unwrap();
        assert!(preset == "phone" && Path::new(file).is_absolute(), "{}", profiles[0]);
        assert_eq!(profiles[1], "{\"device\":{\"kind\":\"touch\"}}");
        // (a preset and inline JSON beside a file: only the file made absolute, the JSON's own `;` kept)
        let (head, file) = profiles[2].rsplit_once(';').unwrap();
        assert_eq!(head, "console;{\"identity\":{\"name\":\"a;b\"}}");
        assert!(Path::new(file).is_absolute() && file.ends_with("you.json"), "{}", profiles[2]);
        assert!(converted.contains(&"--verbose".to_string()));
        assert_eq!(converted.len(), args.len());
    }

    /// A run of mounts alone reads its content's relative local paths from its client's directory,
    /// which the service, in its state dir, is told as `--project`; one naming a project or roots is
    /// sent as it is
    #[test]
    fn a_run_of_mounts_alone_names_its_project() {
        let words = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let here = std::env::current_dir().unwrap().to_string_lossy().into_owned();
        let mounted = named_project(words(&["--harness", "h.luau", "--mount", "ReplicatedStorage/X=x"]));
        assert_eq!(mounted[mounted.len() - 2..], [String::from("--project"), here]);
        // (a Rojo project file's folder is its project)
        for kept in [&["--harness", "h.luau"][..], &["--mount", "A/B=b", "--project", "p"], &["--instance", "A=A", "--roots", "r"], &["--mount", "A/B=b", "--rojo", "g.project.json"]] {
            assert_eq!(named_project(words(kept)), words(kept), "{kept:?}");
        }
    }

    /// Hosts keep the original presence checks, including an empty roots value.
    #[test]
    fn a_host_keeps_empty_roots_as_named() {
        let words = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        for roots in [&["--roots", ""][..], &["--roots", ";;"], &["--roots", "r", "--roots", ""]] {
            let args = words(&[&["--mount", "A/B=b"][..], roots].concat());
            let named = named_project(args.clone());
            assert_eq!(named, args, "{roots:?}");
        }
    }
}
