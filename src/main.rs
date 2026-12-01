//! `r-engine`: the engine's command line (docs/cli.md).
//!
//!   r-engine record --harness <file.luau> --out <dir> [options]   run a harness and record the 3D world
//!   r-engine run --harness <file.luau> [options]                  run a harness, print its output as JSON
//!   r-engine record|run --service ...                             the same, run by the warm service
//!   r-engine serve [--status | --stop]                            the service (src/serve)
//!   r-engine --version

use r_engine::{launch::Host, record, serve};

/// mimalloc instead of the system heap: the same results, faster allocation-heavy script code. What a
/// warm service keeps across runs goes to a heap of its own (r_engine::alloc).
#[cfg(not(feature = "dhat-heap"))]
#[global_allocator]
static GLOBAL: Allocator = Allocator;

#[cfg(not(feature = "dhat-heap"))]
struct Allocator;

#[cfg(not(feature = "dhat-heap"))]
mod heap {
    use std::ffi::c_void;

    // (mimalloc, linked by the mimalloc crate)
    unsafe extern "C" {
        pub fn mi_malloc(size: usize) -> *mut c_void;
        pub fn mi_zalloc(size: usize) -> *mut c_void;
        pub fn mi_realloc(p: *mut c_void, size: usize) -> *mut c_void;
        pub fn mi_malloc_aligned(size: usize, alignment: usize) -> *mut c_void;
        pub fn mi_zalloc_aligned(size: usize, alignment: usize) -> *mut c_void;
        pub fn mi_realloc_aligned(p: *mut c_void, size: usize, alignment: usize) -> *mut c_void;
        pub fn mi_free(p: *mut c_void);
        fn mi_heap_new() -> *mut c_void;
        pub fn mi_heap_malloc_aligned(heap: *mut c_void, size: usize, alignment: usize) -> *mut c_void;
        pub fn mi_heap_zalloc_aligned(heap: *mut c_void, size: usize, alignment: usize) -> *mut c_void;
        pub fn mi_heap_realloc_aligned(heap: *mut c_void, p: *mut c_void, size: usize, alignment: usize) -> *mut c_void;
        #[cfg(not(all(windows, target_env = "msvc", target_arch = "x86_64")))]
        pub fn mi_option_set_enabled_default(option: i32, enable: bool);
        pub fn mi_option_set_default(option: i32, value: std::ffi::c_long);
        pub fn mi_option_set(option: i32, value: std::ffi::c_long);
        pub fn mi_collect(force: bool);
    }

    /// What `r-engine serve` asks of the allocator (r_engine::alloc::Controls), done by mimalloc
    pub fn controls() -> r_engine::alloc::Controls {
        r_engine::alloc::Controls {
            collect: || unsafe { mi_collect(true) },
            set_purge_delay: |milliseconds| unsafe { mi_option_set(MI_OPTION_PURGE_DELAY, milliseconds as std::ffi::c_long) },
        }
    }

    /// mimalloc v2's `mi_option_eager_commit`
    #[cfg(not(all(windows, target_env = "msvc", target_arch = "x86_64")))]
    pub const MI_OPTION_EAGER_COMMIT: i32 = 3;
    /// mimalloc v2's `mi_option_purge_delay`
    pub const MI_OPTION_PURGE_DELAY: i32 = 15;

    thread_local! {
        static HEAP: std::cell::Cell<*mut c_void> = const { std::cell::Cell::new(std::ptr::null_mut()) };
    }

    /// This thread's long-lived heap (mimalloc's heaps belong to the thread that made them; any
    /// thread frees their blocks), made on first use
    pub fn long_lived() -> *mut c_void {
        HEAP.with(|heap| {
            if heap.get().is_null() {
                heap.set(unsafe { mi_heap_new() });
            }
            heap.get()
        })
    }

    /// mimalloc commits a thread's segments page by page as they fill instead of 32 MiB at once: the same allocations,
    /// ~28 MB less committed for the `--service` client and each pool thread (MIMALLOC_EAGER_COMMIT still overrides it).
    /// Asked for before the first allocation, which a C++ static initializer may make before `main` (`src/cpp_heap.cpp`):
    /// the main thread's first segment is otherwise committed whole (measured: 28 MB more committed by every process).
    /// Synchronized via `InitOnceExecuteOnce` on Windows x64 MSVC (or `std::sync::Once` elsewhere, called before any
    /// worker threads start) so concurrent threads never race before eager-commit is disabled.
    #[inline]
    pub fn commit_as_filled() {
        #[cfg(all(windows, target_env = "msvc", target_arch = "x86_64"))]
        {
            unsafe extern "C" {
                fn r_engine_mi_commit_as_filled();
            }
            unsafe { r_engine_mi_commit_as_filled() };
        }
        #[cfg(not(all(windows, target_env = "msvc", target_arch = "x86_64")))]
        {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| unsafe {
                mi_option_set_enabled_default(MI_OPTION_EAGER_COMMIT, false);
            });
        }
    }

    /// Whether mimalloc's plain functions give this alignment (as the mimalloc crate decides)
    #[inline]
    pub fn plain(size: usize, align: usize) -> bool {
        align <= 16 && align <= size
    }
}

#[cfg(not(feature = "dhat-heap"))]
unsafe impl std::alloc::GlobalAlloc for Allocator {
    #[inline]
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        let (size, align) = (layout.size(), layout.align());
        unsafe {
            if r_engine::alloc::in_long_lived() {
                heap::mi_heap_malloc_aligned(heap::long_lived(), size, align).cast()
            } else if heap::plain(size, align) {
                heap::mi_malloc(size).cast()
            } else {
                heap::mi_malloc_aligned(size, align).cast()
            }
        }
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: std::alloc::Layout) -> *mut u8 {
        let (size, align) = (layout.size(), layout.align());
        unsafe {
            if r_engine::alloc::in_long_lived() {
                heap::mi_heap_zalloc_aligned(heap::long_lived(), size, align).cast()
            } else if heap::plain(size, align) {
                heap::mi_zalloc(size).cast()
            } else {
                heap::mi_zalloc_aligned(size, align).cast()
            }
        }
    }

    #[inline]
    unsafe fn dealloc(&self, ptr: *mut u8, _layout: std::alloc::Layout) {
        unsafe { heap::mi_free(ptr.cast()) }
    }

    #[inline]
    unsafe fn realloc(&self, ptr: *mut u8, layout: std::alloc::Layout, new_size: usize) -> *mut u8 {
        let align = layout.align();
        unsafe {
            if r_engine::alloc::in_long_lived() {
                heap::mi_heap_realloc_aligned(heap::long_lived(), ptr.cast(), new_size, align).cast()
            } else if heap::plain(new_size, align) {
                heap::mi_realloc(ptr.cast(), new_size).cast()
            } else {
                heap::mi_realloc_aligned(ptr.cast(), new_size, align).cast()
            }
        }
    }
}

/// C++'s `operator new` and `operator delete` in this binary live in `src/cpp_heap.cpp` (compiled on 64-bit
/// Windows MSVC by `build.rs` when `cli` is enabled and `dhat-heap` is disabled), routing scalar, array, sized,
/// `std::nothrow`, and C++17 over-aligned (`std::align_val_t`) allocations through mimalloc while preserving
/// standard `std::bad_alloc` / `std::nothrow` OOM behavior.
#[cfg(all(windows, target_env = "msvc", target_arch = "x86_64", not(feature = "dhat-heap")))]
mod cpp_heap {
    #[cfg(test)]
    use std::ffi::c_void;

    unsafe extern "C" {
        pub fn r_engine_cpp_heap_allocations() -> u64;
        #[cfg(test)]
        pub fn r_engine_cpp_test_new(size: usize) -> *mut c_void;
        #[cfg(test)]
        pub fn r_engine_cpp_test_delete(ptr: *mut c_void);
        #[cfg(test)]
        pub fn r_engine_cpp_test_new_aligned(size: usize, align: usize) -> *mut c_void;
        #[cfg(test)]
        pub fn r_engine_cpp_test_delete_aligned(ptr: *mut c_void, align: usize);
        #[cfg(test)]
        pub fn r_engine_cpp_test_nothrow_oom() -> i32;
        /// 1 when every nothrow form answered nullptr while a new handler threw something that is no `std::bad_alloc`
        #[cfg(test)]
        pub fn r_engine_cpp_test_nothrow_handler_throws() -> i32;
        #[cfg(test)]
        pub fn r_engine_cpp_test_throwing_oom() -> i32;
    }

    // Touch a symbol from `r_engine_cpp_heap` so the linker always pulls in `cpp_heap.obj`
    // and its global `operator new` / `operator delete` overrides before libcmt/msvcrt.
    #[inline]
    pub fn link_anchor() -> u64 {
        unsafe { r_engine_cpp_heap_allocations() }
    }
}

/// `--features dhat-heap`: every allocation recorded for a heap profile (dhat-heap.json)
#[cfg(feature = "dhat-heap")]
#[global_allocator]
static GLOBAL: dhat::Alloc = dhat::Alloc;
// (mimalloc: the allocator above, and the service's idle collection)
extern crate mimalloc;

const USAGE: &str = "usage: r-engine record --harness <file.luau> --out <dir> [--seconds 3] [--fps 60] [--context <json|file>]\n                  [--assets-at <Service.Path>] [--assets <prefix>,...] [engine options]\n       r-engine run --harness <file.luau> [--seconds 3] [--fps 60] [--context <json|file>] [engine options]\n       r-engine run --batch <jobs.json | ->   (run multiple independent jobs in one process sharing compiled bytecode and caches;\n                   - reads the jobs from standard input, and a job's \"harness\" may be its harness's text)\n       r-engine lune <script.luau> [args...] | r-engine lune --batch <jobs.json>   (run standalone Lune scripts with native JIT)\n       r-engine record|run --service ...   (run by the warm service, started when missing; --profile prints timings)\n       r-engine run ... --profile boundary [--profile-out <file.json>] [--profile-phase <a,b|all>] [--profile-top <n>]\n                   (Luau-to-engine crossings per call site, priced; not through --service)\n       r-engine record|run ... --profile <kinds> [--profile-out <dir>] [--profile-top <n>] [--profile-phase <a,b|all>] [--profile-counters <a,b>]\n                   kinds: work, caches, alloc, heap, timeline, cpu, phases, time, hw, boundary, all (docs/cli.md)\n       r-engine profile diff <before dir> <after dir> [--out <dir>]   |   r-engine profile report <dir>\n       r-engine profile try <file.luau> [--sizes a,b] [--variants a,b] [--out <dir>]   (variants side by side)\n       r-engine serve [--status | --stop] [--idle <s>] [--workers <n>]\nengine options: --roots \"<dir>;<dir>\" [--project <dir>] [--place <name>], --mount Service/Name=<dir|file>,\n                --instance Service/Name=<ClassName>, --rojo <file.project.json> [--rojo-at Service/Name],\n                --place-file <file.rbxl>, --snapshot-dir <dir>, --mode play|edit, --physics on|off [--physics-solver legacy|nextgen], --player <name>,\n                --unemulated report|error, --place-id <n>, --streaming <radius>, --viewport WxH, --offline, --native, --verbose (docs/cli.md)";

#[cfg(feature = "dhat-heap")]
static PROFILER: std::sync::Mutex<Option<dhat::Profiler>> = std::sync::Mutex::new(None);

/// How long mimalloc keeps freed pages committed before it returns them to the system, by command, in milliseconds
/// (MIMALLOC_PURGE_DELAY still overrides it).
///
/// A run, a recording and a `--batch` keep them [`RUN_PURGE_DELAY`]: each frame, and in a batch each job, frees what the
/// next one allocates again, and a job or a heavy frame under load lasts longer than 100 ms, so its pages were returned
/// and then touched again one by one (a batch of 30 jobs faulted 4.7 times its own peak memory in). Pages nothing has
/// used for that long are still returned, so what an outlier job or a mount's decoding needed does not stay for the
/// rest of a long run. Everything else keeps the 100 ms a heavy cutscene's frames were measured with (mimalloc's own
/// default is 10 ms; 0 returns them at once, which spent ~10% of a recording in commit calls and page faults for 5-15%
/// less peak memory); `r-engine serve` sets its own once it runs (serve/mod.rs).
#[cfg(not(feature = "dhat-heap"))]
fn purge_delay(argv: &[String]) -> std::ffi::c_long {
    match argv.get(1).map(String::as_str) {
        Some("record" | "run") => RUN_PURGE_DELAY,
        _ => 100,
    }
}

/// What [`purge_delay`] gives a run, a recording and a batch: ten seconds
#[cfg(not(feature = "dhat-heap"))]
const RUN_PURGE_DELAY: std::ffi::c_long = 10_000;

/// Whether the command runs no engine on the thread that runs it, so that it can stay on the process's first thread
/// with no 64 MiB stack reserved and no thread started for it ([`record::run::on_run_stack`]):
///
/// - it only prints (`--version`, `--help`, a usage error) or starts the profile viewer;
/// - it asks a service (`serve --status | --stop | --warm`);
/// - it is a `--service` client, whose own run of the command, when it comes to that, starts that thread itself
///   (serve/client.rs);
/// - it is a `run --batch`, whose jobs run on the batch's worker threads, each with that stack.
///
/// `serve` itself, `profile diff | report | try` and `lune` keep the thread: what they do on it is not measured here.
fn runs_no_engine(argv: &[String], service: bool) -> bool {
    let rest = argv.get(2..).unwrap_or(&[]);
    match argv.get(1).map(String::as_str) {
        Some("record") => service || asks_for_help(argv),
        Some("run") => service || asks_for_help(argv) || is_batch(argv),
        Some("serve") => rest.first().is_some_and(|arg| arg == "--warm") || rest.iter().any(|arg| matches!(arg.as_str(), "--status" | "--stop" | "--help" | "-h")),
        Some("profile") => !matches!(rest.first().map(String::as_str), Some("diff" | "report" | "try")),
        Some("lune") => false,
        _ => true,
    }
}

/// `r-engine run --batch <jobs.json>` (or `--batch=<jobs.json>`), or `r-engine run --batch-stream`
fn is_batch(argv: &[String]) -> bool {
    argv.iter().any(|arg| arg == "--batch" || arg.starts_with("--batch="))
        || argv.iter().any(|arg| arg == "--batch-stream")
}

fn main() {
    #[cfg(not(feature = "dhat-heap"))]
    heap::commit_as_filled();
    #[cfg(all(windows, target_env = "msvc", target_arch = "x86_64", not(feature = "dhat-heap")))]
    let _ = cpp_heap::link_anchor();
    let argv: Vec<String> = std::env::args().collect();
    // (R_ENGINE_HOST_CALL and R_ENGINE_HOST_TOKEN out of the environment before anything else runs, so no process r-engine starts sees them; a
    // run's Context.HostCall reads them from here: hostcall.rs)
    // SAFETY: the process's first thread, before it starts any other
    let host_call = unsafe { r_engine::hostcall::take_environment(matches!(argv.get(1).map(String::as_str), Some("record" | "run"))) };
    // (and it keeps freed pages a while before it returns them: [`purge_delay`])
    #[cfg(not(feature = "dhat-heap"))]
    unsafe {
        heap::mi_option_set_default(heap::MI_OPTION_PURGE_DELAY, purge_delay(&argv));
    }
    // (the service's idle collection and purge delay: the library calls mimalloc through these)
    #[cfg(not(feature = "dhat-heap"))]
    let _ = r_engine::alloc::set_controls(heap::controls());
    #[cfg(feature = "dhat-heap")]
    {
        *PROFILER.lock().unwrap() = Some(dhat::Profiler::new_heap());
        let _ = r_engine::BEFORE_EXIT.set(|| drop(PROFILER.lock().unwrap().take()));
    }
    if let Err(error) = select_defaults(&argv) {
        eprintln!("r-engine: {error}");
        std::process::exit(2);
    }
    // (a launcher setting that is wrong fails the run before it starts: it is never dropped quietly)
    if let Err(error) = host_call
        && !asks_for_help(&argv)
    {
        eprintln!("r-engine {}: {error}", argv[1]);
        std::process::exit(2);
    }
    if std::env::var_os("R_INTERFACE_CHARGE_TALLY").is_some() {
        r_engine::cost::enable_tally();
    }
    let service = argv.iter().any(|arg| arg == "--service");
    // (a service's client sizes it when it runs the command itself)
    if matches!(argv.get(1).map(String::as_str), Some("record" | "run")) && (!service || is_batch(&argv)) {
        r_engine::serve::size_pool();
    }
    let code = if runs_no_engine(&argv, service) { run_command(&argv, service) } else { record::run::on_run_stack(|| run_command(&argv, service)) };
    #[cfg(feature = "dhat-heap")]
    drop(PROFILER.lock().unwrap().take());
    std::process::exit(code);
}

/// Picks r-engine's checkout or standalone defaults ([`r_engine::init_binary`]), which must happen
/// before anything reads a default repo or a cache folder. Only the `r-engine` binary does this: a library host
/// that never calls it keeps the nearest-`Cargo.lock` lookup.
///
/// A service may run from a link or a copy in its state dir, so it takes its defaults from its starter
/// (`serve --source`), not from where its own file sits. `serve --state-dir` is the cache of a standalone
/// service.
fn select_defaults(argv: &[String]) -> Result<(), String> {
    let args = r_engine::launch::split_equals(argv);
    let value_after = |key: &str| args.iter().position(|arg| arg == key).and_then(|index| args.get(index + 1));
    let is_service = args.get(1).map(String::as_str) == Some("serve");
    let (starter, state_dir) = if is_service {
        (value_after("--source"), value_after("--state-dir").map(std::path::PathBuf::from))
    } else {
        (None, None)
    };
    if let Some(starter) = starter {
        return r_engine::init_binary(std::path::Path::new(starter), state_dir);
    }
    let exe = std::env::current_exe().map_err(|error| format!("cannot find the r-engine executable: {error}"))?;
    r_engine::init_binary_exe(&exe, state_dir)
}

/// `r-engine profile view|render ...`: the profile viewer, a binary of its own beside this one (profile-view/, which
/// `cargo build --release` builds with r-engine), so the engine's crate carries no terminal UI. Its standard streams are
/// this process's: the terminal UI runs in this terminal.
fn profile_viewer(args: &[String]) -> i32 {
    // a release install holds r-engine alone, with no profile viewer beside it
    if r_engine::is_standalone(&r_engine::default_repo()) {
        eprintln!("r-engine profile {}: release installs contain only r-engine; build the workspace from source for the profile viewer, or use `r-engine profile report <dir>`", args[0]);
        return 2;
    }
    let name = format!("r-engine-profile-view{}", std::env::consts::EXE_SUFFIX);
    let Some(exe) = std::env::current_exe().ok().map(|exe| exe.with_file_name(&name)).filter(|exe| exe.is_file()) else {
        eprintln!("r-engine profile {}: the profile viewer ({name}) is not beside r-engine: `cargo build --release` in the checkout builds both", args[0]);
        return 2;
    };
    match std::process::Command::new(&exe).args(args).status() {
        Ok(status) => status.code().unwrap_or(1),
        Err(error) => {
            eprintln!("r-engine profile {}: {}: {error}", args[0], exe.display());
            1
        }
    }
}

/// `r-engine record|run ... --help` (or `-h`) asks for the usage. Their parser ignores flags it does not know, so without
/// this the command runs, or fails on the missing `--harness`. `serve` and `profile` print their own usage.
fn asks_for_help(argv: &[String]) -> bool {
    matches!(argv.get(1).map(String::as_str), Some("record" | "run")) && argv[2..].iter().any(|arg| arg == "--help" || arg == "-h")
}

fn run_command(argv: &[String], service: bool) -> i32 {
    if asks_for_help(argv) {
        println!("{USAGE}");
        return 0;
    }
    let batch = is_batch(argv);
    let host = Host::default();
    let code = match argv.get(1).map(String::as_str) {
        // (a batch runs in this process, `--service` or not: a service runs one job a request, and its client's own run of the
        // command would take the batch's flags for one run's)
        Some("run") if batch => record::run::batch_cli(&argv[2..], &host),
        Some("record") if service => serve::client::cli(&argv[2..], true),
        Some("run") if service => serve::client::cli(&argv[2..], false),
        Some("lune") => r_engine::lune_run::cli(&argv[2..]),
        Some("record") => record::run::cli(&argv[2..], &host, true),
        Some("run") => record::run::cli(&argv[2..], &host, false),
        Some("serve") => serve::cli(&argv[2..]),
        Some("profile") => match argv.get(2).map(String::as_str) {
            Some("diff") => r_engine::profiler::diff::cli(&argv[3..]),
            Some("report") => r_engine::profiler::diff::report_cli(&argv[3..]),
            Some("view" | "render") => profile_viewer(&argv[2..]),
            Some("try") => r_engine::profiler::whatif::cli(&argv[3..]),
            _ => {
                eprintln!("usage: r-engine profile diff <before dir> <after dir> [--out <dir>] [--top <n>]
       r-engine profile report <profile dir>
       r-engine profile view <dir> [<dir2>]   |   r-engine profile render <dir> [<dir2>] --view <name|all> --out <file|dir>
       r-engine profile try <file.luau> [--sizes a,b] [--variants a,b] [--out <dir>]   (docs/cli.md \"What-if comparisons\")");
                2
            }
        },
        Some("--version" | "-V" | "version") => {
            println!("r-engine {}", env!("CARGO_PKG_VERSION"));
            0
        }
        Some("--help" | "-h" | "help") => {
            println!("{USAGE}");
            0
        }
        _ => {
            eprintln!("{USAGE}");
            2
        }
    };
    // (the tally is the command thread's)
    r_engine::cost::dump_tally();
    code
}

#[cfg(test)]
mod tests {
    /// The controls the binary installs reach mimalloc: the purge delay `r-engine serve` sets reads back from mimalloc, and a
    /// collect runs.
    #[cfg(not(feature = "dhat-heap"))]
    #[test]
    fn the_services_allocator_controls_are_mimallocs() {
        unsafe extern "C" {
            fn mi_option_get(option: i32) -> std::ffi::c_long;
        }
        let controls = super::heap::controls();
        let before = unsafe { mi_option_get(super::heap::MI_OPTION_PURGE_DELAY) };
        (controls.set_purge_delay)(1500);
        assert_eq!(unsafe { mi_option_get(super::heap::MI_OPTION_PURGE_DELAY) }, 1500);
        (controls.set_purge_delay)(before as i64);
        assert_eq!(unsafe { mi_option_get(super::heap::MI_OPTION_PURGE_DELAY) }, before);
        (controls.collect)();
    }

    /// C++ in this binary allocates from mimalloc: the Luau compiler's blocks come through `operator new` here, a block it
    /// gives is one of mimalloc's, `operator delete` takes it back, over-aligned `align_val_t` allocations honor alignment
    /// in mimalloc, and OOM returns `nullptr` for `std::nothrow` and throws `std::bad_alloc` for throwing `new`.
    #[cfg(all(windows, target_env = "msvc", target_arch = "x86_64", not(feature = "dhat-heap")))]
    #[test]
    fn the_luau_compilers_allocations_are_mimallocs() {
        unsafe extern "C" {
            fn mi_is_in_heap_region(block: *const std::ffi::c_void) -> bool;
        }
        let count = || super::cpp_heap::link_anchor();
        let before = count();
        let bytecode = mlua::chunk::Compiler::new().compile("local List = {} for Index = 1, 100 do List[Index] = tostring(Index) end return List").expect("compiles");
        assert!(!bytecode.is_empty());
        assert!(count() > before, "the compiler allocated through this binary's operator new");
        let block = unsafe { super::cpp_heap::r_engine_cpp_test_new(4096) };
        assert!(!block.is_null() && unsafe { mi_is_in_heap_region(block) }, "a block of mimalloc's");
        unsafe { std::ptr::write_bytes(block.cast::<u8>(), 0xA5, 4096) };
        unsafe { super::cpp_heap::r_engine_cpp_test_delete(block) };

        let aligned = unsafe { super::cpp_heap::r_engine_cpp_test_new_aligned(256, 64) };
        assert!(!aligned.is_null() && (aligned as usize) % 64 == 0 && unsafe { mi_is_in_heap_region(aligned) }, "over-aligned mimalloc block");
        unsafe { std::ptr::write_bytes(aligned.cast::<u8>(), 0x5A, 256) };
        unsafe { super::cpp_heap::r_engine_cpp_test_delete_aligned(aligned, 64) };

        assert_eq!(unsafe { super::cpp_heap::r_engine_cpp_test_nothrow_oom() }, 1, "std::nothrow new must return nullptr on OOM");
        assert_eq!(unsafe { super::cpp_heap::r_engine_cpp_test_nothrow_handler_throws() }, 1, "std::nothrow new must return nullptr whatever a new handler throws");
        assert_eq!(unsafe { super::cpp_heap::r_engine_cpp_test_throwing_oom() }, 1, "throwing operator new must throw std::bad_alloc on OOM");
    }

    use super::*;

    /// `--help` and `-h` after `record` or `run` ask for the usage, not for a run; `serve` and `profile` keep their own.
    #[test]
    fn help_after_run_or_record_asks_for_the_usage() {
        let asks = |words: &[&str]| asks_for_help(&std::iter::once("r-engine").chain(words.iter().copied()).map(String::from).collect::<Vec<_>>());
        for words in [&["run", "--help"][..], &["run", "-h"], &["record", "--help"], &["record", "-h"], &["run", "--service", "--help"], &["run", "--harness", "a.luau", "-h"]] {
            assert!(asks(words), "{words:?}");
        }
        for words in [&[][..], &["run"], &["run", "--harness", "a.luau"], &["serve", "--help"], &["profile", "--help"], &["profile", "try", "--help"], &["profile", "view", "--help"], &["--help"], &["bogus", "--help"]] {
            assert!(!asks(words), "{words:?}");
        }
    }

    fn argv(words: &[&str]) -> Vec<String> {
        std::iter::once("r-engine").chain(words.iter().copied()).map(String::from).collect()
    }

    /// A command that prints, asks a service or hands its jobs to worker threads stays on the process's first thread; one
    /// that runs an engine on its own thread gets the run stack. (`serve --stop` and `--status` are found wherever they
    /// stand, as `serve` itself finds them.)
    #[test]
    fn only_a_command_that_runs_an_engine_gets_the_run_stack() {
        let thin = |words: &[&str]| {
            let argv = argv(words);
            runs_no_engine(&argv, argv.iter().any(|arg| arg == "--service"))
        };
        let stays: [&[&str]; 23] = [
            &[],
            &["--version"],
            &["-V"],
            &["version"],
            &["--help"],
            &["help"],
            &["bogus"],
            &["run", "--help"],
            &["record", "-h"],
            &["run", "--service", "--harness", "a.luau"],
            &["record", "--harness", "a.luau", "--out", "o", "--service"],
            &["run", "--batch", "jobs.json"],
            &["run", "--batch=jobs.json", "--no-parent-watch"],
            &["serve", "--status"],
            &["serve", "--stop"],
            &["serve", "--idle", "5", "--stop"],
            &["serve", "--warm", "--roots", "a"],
            &["serve", "--help"],
            &["serve", "-h"],
            &["profile"],
            &["profile", "view", "dir"],
            &["profile", "render", "dir", "--view", "all", "--out", "o"],
            &["profile", "bogus"],
        ];
        for words in stays {
            assert!(thin(words), "{words:?}");
        }
        let runs: [&[&str]; 13] = [
            &["run", "--harness", "a.luau"],
            &["run"],
            &["record", "--harness", "a.luau", "--out", "o"],
            &["record", "--batch", "jobs.json"],
            &["serve"],
            &["serve", "--idle", "5"],
            &["serve", "--state-dir", "s", "--build", "b", "--env", "e"],
            &["profile", "diff", "a", "b"],
            &["profile", "report", "a"],
            &["profile", "try", "a.luau"],
            &["lune", "a.luau"],
            &["lune", "--batch", "jobs.json"],
            &["lune", "--help"],
        ];
        for words in runs {
            assert!(!thin(words), "{words:?}");
        }
    }

    /// A run, a recording and a batch keep freed pages ten seconds (a `--service` client too: it may run the command
    /// itself); every other command the 100 ms the service starts from.
    #[cfg(not(feature = "dhat-heap"))]
    #[test]
    fn a_run_keeps_freed_pages_longer_than_other_commands() {
        for words in [&["run", "--harness", "a.luau"][..], &["record", "--harness", "a.luau", "--out", "o"], &["run", "--batch", "jobs.json"], &["run", "--service", "--harness", "a.luau"]] {
            assert_eq!(purge_delay(&argv(words)), 10_000, "{words:?}");
        }
        for words in [&[][..], &["serve"], &["serve", "--stop"], &["lune", "a.luau"], &["profile", "report", "a"], &["--version"]] {
            assert_eq!(purge_delay(&argv(words)), 100, "{words:?}");
        }
    }
}
