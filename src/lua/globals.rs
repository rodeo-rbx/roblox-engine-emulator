//! Engine.Start (port of `runtime/engine/init.luau`) and the shared global environment scripts
//! run in (port of `runtime/engine/globals.luau`).

use std::rc::Rc;

use mlua::prelude::*;

use super::{
    actors, Args, Flow, LuaRefs, Prelude, enum_item_value, instance, instance_value, lock_metatable, modules, none, raise_plain,
    library_function, named, refs::{self, Hold}, types, values,
    cfunction::{self, Kind::Library},
};
use crate::{
    Engine, InstanceId, K, NameId, World,
    dom::flags,
    instance as core,
    scheduler::{self, TimerKind},
    services,
    value::{Str, Value},
};

pub(crate) static PRELUDE: &str = include_str!("prelude.luau");
pub(crate) static VECTOR3: &str = include_str!("vector3.luau");

/// Services Engine.Start creates, in its order.
const START_SERVICES: &[&str] = &[
    "ReplicatedStorage",
    "ReplicatedFirst",
    "StarterGui",
    "StarterPlayer",
    "Lighting",
    "CoreGui",
    "RunService",
    "TweenService",
    "UserInputService",
    "GuiService",
    "TextService",
    "HttpService",
    "SoundService",
    "CollectionService",
];

fn primitive<F>(lua: &Lua, engine: &Rc<Engine>, f: F) -> LuaResult<LuaFunction>
where
    F: Fn(&Lua, &Rc<Engine>, LuaMultiValue) -> LuaResult<LuaMultiValue> + 'static,
{
    let engine = engine.clone();
    super::create_boxed_fn(lua, Box::new(move |lua, args| f(lua, &engine, args)))
}

#[inline(never)]
fn charge_fn(lua: &Lua, engine: &Rc<Engine>) -> LuaResult<LuaFunction> {
    let e = engine.clone();
    super::lua_fn(lua, move |_, seconds: f64| {
        let state = e.state.borrow();
        state.sched.charge(seconds);
        if !state.sched.is_muted() {
            crate::boundary::add_cost(seconds);
        }
        Ok(())
    })
}

/// A thread's memory category (debug.setmemorycategory), kept by thread in a table with weak keys: none for a thread that never
/// set one nor was made by one that had (app data, see [`memory_categories`])
struct MemoryCategories(LuaTable);

/// Whether any script set a memory category in this process (until then a new thread has nothing to take over)
static MEMORY_CATEGORIES_SET: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether any script set a memory category yet (coroutine.create's C function asks before calling into Rust)
pub(crate) fn memory_categories_set() -> bool {
    MEMORY_CATEGORIES_SET.load(std::sync::atomic::Ordering::Relaxed)
}

/// A thread made by the running one takes the running one's memory category (task.spawn / defer / delay of a function, the legacy
/// spawn and delay, coroutine.create; measured, see [`memory_categories`])
pub(crate) fn inherit_memory_category(lua: &Lua, thread: &LuaThread) {
    if !MEMORY_CATEGORIES_SET.load(std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let Some(categories) = lua.app_data_ref::<MemoryCategories>() else { return };
    if let Ok(name @ LuaValue::String(_)) = categories.0.raw_get::<LuaValue>(lua.current_thread()) {
        let _ = categories.0.raw_set(thread.clone(), name);
    }
}

/// The memory category `thread` runs with: `source`'s (none set: its script's, lazily), as a BindableFunction's callback takes the
/// category of the thread that set the callback at every run (lua/bindable.rs run_own)
pub(crate) fn memory_category_from(lua: &Lua, thread: &LuaThread, source: Option<&LuaThread>) {
    if !MEMORY_CATEGORIES_SET.load(std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let Some(categories) = lua.app_data_ref::<MemoryCategories>() else { return };
    let name = match source {
        Some(source) => categories.0.raw_get::<LuaValue>(source).unwrap_or(LuaValue::Nil),
        None => LuaValue::Nil,
    };
    let _ = categories.0.raw_set(thread.clone(), name);
}

/// The thread a handler of `connection` runs `callback` on, as a client's: the thread its last run returned on, when it did
/// (signal.rs take_threads, kept by [`handler_ran`]: a client reuses it, its memory category with it), else a new one, which takes
/// the memory category of the thread that connected it at this time (measured, a 0.747 client and server, deferred events and
/// RunService's: tools/parity/probes/engine_threads.luau). A connection made before any script set a category takes its handler's
/// script's (r-engine keeps the connecting thread only once categories are in use).
pub(crate) fn handler_thread(lua: &Lua, kept: Option<LuaThread>, connector: Option<LuaThread>, maker: Option<LuaThread>, callback: LuaFunction) -> LuaResult<LuaThread> {
    handler_thread_lazy(lua, kept, connector, maker, callback, || None)
}

/// [`handler_thread`], resolving the connecting script thread lazily only when a fresh handler thread must be created.
pub(crate) fn handler_thread_lazy(
    lua: &Lua,
    kept: Option<LuaThread>,
    connector: Option<LuaThread>,
    maker: Option<LuaThread>,
    callback: LuaFunction,
    resolve_maker: impl FnOnce() -> Option<LuaThread>,
) -> LuaResult<LuaThread> {
    if let Some(thread) = kept
        && reuse_thread(lua, &thread, &callback)
    {
        return Ok(thread);
    }
    let thread = lua.create_thread(callback)?;
    if connector.is_some() {
        memory_category_from(lua, &thread, connector.as_ref());
    }
    let maker = maker.or_else(resolve_maker);
    // (its connecting thread's script globals and owner tag, as a client's handler reads its connecting script's: scripts.rs)
    crate::scripts::adopt_if(lua, &thread, maker.as_ref());
    Ok(thread)
}

/// After a handler of `connection` ran on `thread`: the thread is kept for the connection's next run when the handler returned
/// (not when it yielded or raised: measured, tools/parity/probes/engine_threads.luau)
pub(crate) fn handler_ran(engine: &Engine, connection: crate::signal::ConnectionId, thread: &LuaThread) {
    if thread.status() == LuaThreadStatus::Finished {
        engine.state.borrow_mut().signals.keep_thread(connection, thread);
    }
}

/// Whether any script in this process has set a thread memory category via `debug.setmemorycategory`.
#[inline]
pub(crate) fn memory_categories_active() -> bool {
    MEMORY_CATEGORIES_SET.load(std::sync::atomic::Ordering::Relaxed)
}

/// Per-VM shared ownership handle to `raw::install`'s registry-rooted bridge table so [`reuse_thread`]
/// pushes a function directly onto a finished thread's empty stack without `lua.exec_raw` (zero pcall /
/// C-closure allocation). Holding `Rc<raw::BridgeSlot>` keeps the underlying `LuaRegistryKey` alive even
/// if `raw::Api` is dropped or reinstalled while the VM lives.
struct ReuseBridge(Rc<super::raw::BridgeSlot>);

/// Registers `raw::install`'s registry-rooted bridge table on `lua` for [`reuse_thread`].
pub(crate) fn install_reuse_bridge(lua: &Lua, bridge: Rc<super::raw::BridgeSlot>) {
    lua.set_app_data(ReuseBridge(bridge));
}

/// Puts `function` at the bottom of `thread`, a thread that returned (dead, its stack empty), so a resumption calls it as a new
/// thread's: false when the thread is not in that state
pub(crate) fn reuse_thread(lua: &Lua, thread: &LuaThread, function: &LuaFunction) -> bool {
    if thread.status() != LuaThreadStatus::Finished {
        return false;
    }
    let thread_state = thread.state();
    if let Some(bridge) = lua.app_data_ref::<ReuseBridge>() {
        // SAFETY: `thread_state` is a live Finished thread of `lua`'s VM; `ReuseBridge` owns an
        // `Rc<BridgeSlot>` keeping the registry ref rooted for as long as it is used. `lua_gettop == 0`
        // ensures the stack is empty and `BridgeSlot::push` checks 3 free slots in-code.
        unsafe {
            if mlua::ffi::lua_gettop(thread_state) == 0 && bridge.0.push(thread_state, function) {
                return thread.status() == LuaThreadStatus::Resumable;
            }
        }
    }
    // SAFETY: the dead thread's stack is empty; the function is copied onto it from the running thread's
    unsafe {
        lua.exec_raw::<()>(function, |state| {
            if mlua::ffi::lua_gettop(thread_state) == 0 && mlua::ffi::lua_checkstack(thread_state, 1) != 0 {
                mlua::ffi::lua_xmove(state, thread_state, 1);
            }
        })
        .is_ok()
            && thread.status() == LuaThreadStatus::Resumable
    }
}

/// [`reuse_thread`] through the raw bridge table (zero `exec_raw` pcall or C closure allocation).
#[inline]
pub(crate) fn reuse_thread_in(lua: &Lua, _engine: &Engine, thread: &LuaThread, function: &LuaFunction) -> bool {
    reuse_thread(lua, thread, function)
}

/// debug.setmemorycategory, resetmemorycategory and getmemorycategory, measured in a 0.747 playing client and a server
/// (tools/parity/probes/memory_category.luau): a category is a thread's own. setmemorycategory takes a string or a number (its
/// text; "" and 300 characters too) and answers the category it replaces; anything else raises `invalid argument #1 to
/// 'setmemorycategory' (string expected, got <type>)`, nothing `missing argument #1 ...`, at the calling line as a C function's
/// argument check. A thread starts with its script's Name (a server Script's `ParityProbe`; where no script runs, a client's job,
/// `=` and its chunk name), and resetmemorycategory goes back to it (where no script runs it changes nothing) and answers nothing.
/// A thread task.spawn makes starts with its maker's category, and its own set does not reach back; so does one coroutine.create
/// or wrap makes. A connection's new handler thread takes the category its connecting thread has then and a reused one keeps its
/// own ([`handler_thread`]); a BindableFunction's callback runs with its setting thread's at every run (lua/bindable.rs run_own);
/// a module's chunk runs on a thread of its own, which starts with the module's Name (measured, a 0.747 client and server:
/// tools/parity/probes/engine_threads.luau).
fn memory_categories(lua: &Lua, engine: &Rc<Engine>, r: &LuaTable) -> LuaResult<()> {
    let table = lua.create_table()?;
    let weak = lua.create_table()?;
    weak.raw_set("__mode", "k")?;
    table.set_metatable(Some(weak))?;
    lua.set_app_data(MemoryCategories(table));
    // (the running thread's script's Name; none where no script runs: the innermost Luau's chunk as `=<chunk>`)
    fn start_category(lua: &Lua, engine: &Engine) -> (bool, String) {
        // SAFETY: the running thread's state, valid while the callback runs
        if let Some(script) = unsafe { super::script_of_thread(lua.state()) } {
            let state = engine.state.borrow();
            if let Some(instance) = state.dom.get(script) {
                return (true, instance.name.to_string());
            }
        }
        let chunk = super::script_chunk(lua);
        (false, chunk.map_or_else(|| "default".to_string(), |chunk| format!("={chunk}")))
    }
    fn current(lua: &Lua, engine: &Engine) -> LuaResult<LuaValue> {
        let categories = lua.app_data_ref::<MemoryCategories>().expect("memory categories");
        match categories.0.raw_get::<LuaValue>(lua.current_thread())? {
            LuaValue::Nil => Ok(LuaValue::String(lua.create_string(start_category(lua, engine).1)?)),
            name => Ok(name),
        }
    }
    r.set(
        "SetMemoryCategory",
        primitive(lua, engine, |lua, engine, args| {
            super::encode(lua, (|| {
                let args = Args::new(args);
                let name = match args.get(0) {
                    LuaValue::String(name) => LuaValue::String(name.clone()),
                    value @ (LuaValue::Number(_) | LuaValue::Integer(_)) => LuaValue::String(lua.coerce_string(value.clone())?.expect("a number's text")),
                    _ if args.0.is_empty() => return super::raise_at_caller("missing argument #1 to 'setmemorycategory' (string expected)"),
                    other => {
                        return super::raise_at_caller(format!(
                            "invalid argument #1 to 'setmemorycategory' (string expected, got {})",
                            super::typeof_value(engine, other)
                        ));
                    }
                };
                let previous = current(lua, engine)?;
                MEMORY_CATEGORIES_SET.store(true, std::sync::atomic::Ordering::Relaxed);
                lua.app_data_ref::<MemoryCategories>().expect("memory categories").0.raw_set(lua.current_thread(), name)?;
                Ok(values([previous]))
            })())
        })?,
    )?;
    r.set(
        "ResetMemoryCategory",
        primitive(lua, engine, |lua, engine, _| {
            if start_category(lua, engine).0 {
                lua.app_data_ref::<MemoryCategories>().expect("memory categories").0.raw_set(lua.current_thread(), LuaValue::Nil)?;
            }
            super::encode(lua, Ok(none()))
        })?,
    )?;
    r.set("GetMemoryCategory", primitive(lua, engine, |lua, engine, _| super::encode(lua, Ok(values([current(lua, engine)?])))) ?)?;
    Ok(())
}

/// The thread task.spawn / defer / delay (`call`) runs: a thread as it is, a function in a new thread. Roblox's errors
/// (measured in a playing client, Studio 0.744, tools/parity/probes/task_order.luau): `invalid argument #1 to 'spawn'
/// (function or thread expected)` (#2 for delay), at the line that called it, as a C function's argument check places it (none
/// from `pcall(task.spawn, 5)`; measured, Studio 0.747, engine_functions.luau), and for a thread an earlier task.defer or
/// task.delay queued that has not resumed yet, or one waiting in task.wait, `Cannot call task.spawn on a thread that is already
/// 'deferred' in the task library` ('delayed', 'waiting'; measured through pcall only: raised without a position; checked before
/// any other: a waiting thread given arguments raises this, a client and a server alike, Studio 0.747: task_states.luau).
fn to_thread(lua: &Lua, engine: &Engine, value: &LuaValue, index: usize, call: &str) -> Result<(LuaThread, bool), Flow> {
    match value {
        LuaValue::Thread(thread) => {
            if let Some(state) = engine.state.borrow().sched.task_state(thread) {
                charge_refused(engine);
                return raise_plain(format!("Cannot call task.{call} on a thread that is already '{state}' in the task library"));
            }
            Ok((thread.clone(), true))
        }
        LuaValue::Function(function) => {
            let thread = lua.create_thread(function.clone())?;
            inherit_memory_category(lua, &thread);
            Ok((thread, false))
        }
        _ => super::raise_at_caller(format!("invalid argument #{index} to '{call}' (function or thread expected)")),
    }
}

/// task.defer and task.delay of a thread that is not suspended (running, resuming another, dead, a cancelled one closed) refuse
/// arguments for it, `cannot defer non-suspended coroutine with arguments` (`delay`), as task.spawn does (measured, a 0.747 playing
/// client and a server: tools/parity/probes/callback_threads.luau).
#[inline]
fn refuse_arguments(lua: &Lua, engine: &Engine, is_thread: bool, has_extra: bool, thread: &LuaThread, call: &str) -> Result<(), Flow> {
    // SAFETY: the running thread and `thread` are live threads of the VM; lua_costatus only reads them
    if is_thread
        && has_extra
        && unsafe { mlua::ffi::lua_costatus(lua.state(), thread.state()) } != mlua::ffi::LUA_COSUS
    {
        charge_refused(engine);
        return raise_plain(format!("cannot {call} non-suspended coroutine with arguments"));
    }
    Ok(())
}

/// The thread the legacy spawn / delay run: a function's own, or a new thread with the value itself at its bottom, which the
/// resumption calls as any value is called. Measured in a 0.747 playing client and a server (tools/parity/probes/
/// legacy_spawn_args.luau): the call takes any value; when it is due, a table with `__call` gets itself and the two numbers a
/// function gets, and any other value, a thread or a coroutine too, logs `attempt to call a <type> value` (its typeof: "a
/// Instance value"), with no stack (Engine::output_error_frameless).
fn legacy_thread(lua: &Lua, value: &LuaValue) -> LuaResult<LuaThread> {
    let thread = if let LuaValue::Function(function) = value {
        lua.create_thread(function.clone())?
    } else {
        // SAFETY: the value is the one argument on the stack; a new thread is pushed above it, the value is moved onto the new
        // thread's stack, and the thread is left as the one result
        unsafe {
            lua.exec_raw::<LuaThread>(value.clone(), |state| {
                let thread = mlua::ffi::lua_newthread(state);
                mlua::ffi::lua_pushvalue(state, -2);
                mlua::ffi::lua_xmove(state, thread, 1);
                mlua::ffi::lua_remove(state, -2);
            })?
        }
    };
    inherit_memory_category(lua, &thread);
    Ok(thread)
}

/// The calling script, kept for a legacy thread whose value is no function: its error has no frame to name the script by, and
/// ScriptContext.Error names the script that called spawn or delay (measured, a 0.747 server's Script: legacy_spawn_args.luau)
fn legacy_script(lua: &Lua, engine: &Engine, thread: &LuaThread) {
    // SAFETY: the running thread's state, valid while the callback runs
    if let Some(script) = unsafe { super::script_of_thread(lua.state()) } {
        engine.state.borrow_mut().sched.set_thread_script(thread, script);
    }
}

/// task.delay's and task.wait's seconds: nil is none; a number, or a string Luau reads as one, goes; anything else is
/// `invalid argument #1 to 'delay' (number expected, got string)` (measured likewise), at the line that called it (task.wait's,
/// measured: engine_functions.luau, as the task library's other argument checks).
fn task_seconds(lua: &Lua, engine: &Engine, value: &LuaValue, call: &str) -> Result<Option<f64>, Flow> {
    match value {
        LuaValue::Nil => Ok(None),
        LuaValue::Number(number) => Ok(Some(*number)),
        LuaValue::Integer(number) => Ok(Some(*number as f64)),
        LuaValue::String(_) => match lua.coerce_number(value.clone())? {
            Some(number) => Ok(Some(number)),
            None => super::raise_at_caller(format!("invalid argument #1 to '{call}' (number expected, got string)")),
        },
        other => super::raise_at_caller(format!("invalid argument #1 to '{call}' (number expected, got {})", super::typeof_value(engine, other))),
    }
}

/// What one of the task library's refusals of a thread (already 'deferred', 'delayed' or 'waiting'; task.spawn of one it cannot
/// resume, given arguments) costs a client beyond the error's own price (cost.rs TASK_REFUSED), charged as it raises
fn charge_refused(engine: &Engine) {
    let state = engine.state.borrow();
    state.sched.charge(crate::cost::TASK_REFUSED);
    if !state.sched.is_muted() {
        crate::boundary::add_cost(crate::cost::TASK_REFUSED);
    }
}

/// Charges `seconds` for a task thread call using an already-borrowed [`crate::State`].
#[inline]
fn charge_thread_in(lua: &Lua, state: &crate::State, call: &str, seconds: f64) {
    state.sched.charge(seconds);
    if crate::boundary::active() && !state.sched.is_muted() {
        crate::boundary::enter(lua.state());
        crate::boundary::record_named(crate::boundary::Kind::Method, "task", call, seconds);
    }
}

/// [`charge_thread_in`] borrowing `engine.state`.
fn charge_thread_at(lua: &Lua, engine: &Engine, call: &str, seconds: f64) {
    let state = engine.state.borrow();
    charge_thread_in(lua, &state, call, seconds);
}

fn load_prelude(lua: &Lua, engine: &Rc<Engine>) -> LuaResult<()> {
    let r = lua.create_table()?;
    r.set("SIGNAL", super::signal_marker())?;
    // (the prelude's thread-making functions charge a script as task.spawn does)
    r.set("ThreadCost", crate::cost::THREAD)?;
    r.set("VectorLerpCost", crate::cost::VECTOR_LERP)?;
    r.set("VectorFuzzyEqCost", crate::cost::VECTOR_FUZZY_EQ)?;
    // (what copying a RaycastParams' or OverlapParams' instance list costs a script: prelude.luau ListCopy, AddToFilter)
    r.set("ParamsListWriteCost", crate::cost::PARAMS_LIST_WRITE)?;
    r.set("ParamsWrittenCost", crate::cost::PARAMS_WRITTEN)?;
    r.set("ParamsFilterWrittenCost", crate::cost::PARAMS_FILTER_WRITTEN)?;
    r.set("ParamsListReadCost", crate::cost::PARAMS_LIST_READ)?;
    r.set("ParamsReadCost", crate::cost::PARAMS_READ)?;
    // (what a params list write or AddToFilter that raises spends on its error: prelude.luau ParamsListWrite)
    r.set("RaisedCost", crate::cost::RAISED)?;
    // (what a proxy value's missing member costs a script: prelude.luau Members.ReadMiss / WriteMiss)
    r.set("MemberMissedCost", crate::cost::MEMBER_MISSED)?;
    // Vector3:Angle's atan2 in floats (the C runtime's atan2f), as a playing client takes it (Studio 0.744,
    // tools/parity/probes/cframe_order.luau and datatypes.luau: math.atan2's doubles differ in the last digits)
    r.set("Atan2f", super::lua_fn(lua, |_, (y, x): (f64, f64)| Ok(f64::from((y as f32).atan2(x as f32))))?)?;
    r.set("Charge", charge_fn(lua, engine)?)?;
    r.set(
        "EnumItemName",
        super::create_boxed_val(lua, Box::new(|lua, value: LuaValue| {
            let engine = lua.app_data_ref::<Rc<Engine>>().expect("engine").clone();
            Ok(match &value {
                LuaValue::UserData(ud) => match ud.borrow::<types::LEnumItem>() {
                    Ok(item) => LuaValue::String(lua.create_string(&*engine.reflection.enum_item_info(item.0).name)?),
                    Err(_) => LuaValue::Nil,
                },
                _ => LuaValue::Nil,
            })
        }))?,
    )?;
    r.set(
        "EnumItemType",
        super::create_boxed_val(lua, Box::new(|lua, value: LuaValue| {
            let engine = lua.app_data_ref::<Rc<Engine>>().expect("engine").clone();
            Ok(match &value {
                LuaValue::UserData(ud) => match ud.borrow::<types::LEnumItem>() {
                    Ok(item) => LuaValue::String(lua.create_string(engine.reflection.enum_item_type_name(item.0))?),
                    Err(_) => LuaValue::Nil,
                },
                _ => LuaValue::Nil,
            })
        }))?,
    )?;
    r.set(
        "GetEnumItem",
        super::lua_fn(lua, |lua, (enum_name, item_name): (String, String)| {
            let engine = lua.app_data_ref::<Rc<Engine>>().expect("engine").clone();
            match engine.reflection.enum_item(&enum_name, &item_name) {
                Some(item) => enum_item_value(lua, &engine, item),
                None => Ok(LuaValue::Nil),
            }
        })?,
    )?;
    r.set(
        "Output",
        primitive(lua, engine, |_, engine, args| {
            let args = Args::new(args);
            let kind = match args.string(0).map(|s| s.to_string_lossy()).as_deref() {
                Some("warn") => "warn",
                Some("error") => "error",
                _ => "print",
            };
            let message = args.string(1).map(|s| s.to_string_lossy()).unwrap_or_default();
            engine.output(kind, message, None);
            Ok(none())
        })?,
    )?;
    // print and warn's mark on a SharedTable they write (lua/shared_table.rs `mark_value`)
    r.set(
        "MarkSharedTable",
        super::create_boxed_void_val(lua, Box::new(|_, value: LuaValue| {
            super::shared_table::mark_value(&value);
            Ok(())
        }))?,
    )?;
    // ValueCurveKey's table values, copied as an event's argument is (lua/bindable.rs): `R.Copied(height, value)`, the height
    // of the frame the copy starts above; and SecurityCapabilities.fromCurrent's report in the edit run context, where a
    // plugin's set was not measured (prelude.luau)
    r.set("Copied", primitive(lua, engine, |lua, engine, mut args| {
        let height = match args.pop_front() {
            Some(LuaValue::Integer(height)) => usize::try_from(height).unwrap_or(0),
            Some(LuaValue::Number(height)) if height >= 0.0 => height as usize,
            _ => 0,
        };
        super::encode(lua, super::bindable::copied(lua, engine, args, height, false))
    })?)?;
    super::stubs::set_missing(lua, engine, &r)?;
    r.set("EditMode", engine.options.edit_mode())?;
    // The prelude's engine functions as scripts see them (lua/cfunction.rs): `EngineFunction(name, served, luau, function)`, one
    // C function named `name` over `function`, a Rust function answering the call protocol or (`luau`) the prelude's own Luau
    r.set(
        "EngineFunction",
        super::lua_fn(lua, |lua, (name, served, luau, function): (LuaString, bool, bool, LuaFunction)| {
            let kind = if served { cfunction::Kind::Served } else { cfunction::Kind::Library };
            let name = name.to_string_lossy();
            if luau { cfunction::over_luau(lua, &name, kind, function) } else { cfunction::over_rust(lua, &name, kind, function) }
        })?,
    )?;
    r.set("Nothing", super::create_boxed_void(lua, Box::new(|_| Ok(())))?)?;
    memory_categories(lua, engine, &r)?;
    // utf8.nfcnormalize and utf8.nfdnormalize (lua/normalize.rs)
    r.set("NfcNormalize", primitive(lua, engine, |lua, engine, args| super::encode(lua, super::normalize::normalize(lua, engine, args, true)))?)?;
    r.set("NfdNormalize", primitive(lua, engine, |lua, engine, args| super::encode(lua, super::normalize::normalize(lua, engine, args, false)))?)?;
    // task library primitives (scheduler.luau Task)
    r.set(
        "TaskSpawn",
        primitive(lua, engine, |lua, engine, args| {
            super::encode(lua, (|| {
                let args = Args::new(args);
                let (thread, is_thread) = to_thread(lua, engine, args.get(0), 1, "spawn")?;
                refs::admit(engine, Hold::Work, "task.spawn")?;
                // A thread it cannot resume (dead, running, resuming another, cancelled): given arguments the call raises; else a
                // thread that returned or was cancelled is left as it is and any other logs the client's error (scheduler.rs
                // refused_resume), at a price of its own (cost.rs THREAD_NOT_RESUMED). Measured in a 0.747 playing client and a
                // server: tools/parity/probes/task_spawn_dead.luau
                if is_thread && !scheduler::can_resume(engine, &thread) {
                    if args.0.len() > 1 {
                        charge_refused(engine);
                        return raise_plain(scheduler::NOT_SUSPENDED_ARGUMENTS);
                    }
                    charge_thread_at(lua, engine, "spawn", crate::cost::THREAD_NOT_RESUMED);
                    scheduler::refused_resume(lua, engine, &thread);
                    return Ok(values([LuaValue::Thread(thread)]));
                }
                let caller_script = unsafe { super::script_of_thread(lua.state()) };
                {
                    let mut state = engine.state.borrow_mut();
                    charge_thread_in(lua, &state, "spawn", crate::cost::THREAD);
                    if let Some(script) = caller_script {
                        state.sched.set_thread_script(&thread, script);
                    }
                }
                scheduler::resume_spawned(lua, engine, &thread, args.rest(1));
                Ok(values([LuaValue::Thread(thread)]))
            })())
        })?,
    )?;
    r.set(
        "TaskDefer",
        primitive(lua, engine, |lua, engine, args| {
            super::encode(lua, (|| {
                let args = Args::new(args);
                let (thread, is_thread) = to_thread(lua, engine, args.get(0), 1, "defer")?;
                refs::admit(engine, Hold::Work, "task.defer")?;
                let has_extra = args.0.len() > 1;
                refuse_arguments(lua, engine, is_thread, has_extra, &thread, "defer")?;
                let caller_script = unsafe { super::script_of_thread(lua.state()) };
                let rest: Vec<Value> = if has_extra { args.0.iter().skip(1).map(super::convert::from_lua).collect() } else { Vec::new() };
                let overflow = {
                    let mut state = engine.state.borrow_mut();
                    charge_thread_in(lua, &state, "defer", crate::cost::THREAD);
                    if state.sched.growth_cut() {
                        // (a round past the cut of growing work queues nothing and logs nothing: scheduler.rs GROWTH_CUT_FLOOR)
                        false
                    } else if state.sched.can_defer_event() {
                        if let Some(script) = caller_script {
                            state.sched.set_thread_script(&thread, script);
                        }
                        state.sched.defer_task(scheduler::JobTarget::Thread(thread.clone()), rest);
                        state.sched.set_task_state(&thread, "deferred");
                        false
                    } else {
                        true
                    }
                };
                if overflow {
                    // Past the cut of a chain the thread is not queued; the call returns and Roblox logs an error
                    // (measured in a playing client, Studio 0.744: pcall(task.defer, f) is ok, the chain stops)
                    let message = format!("Maximum re-entrancy depth ({}) exceeded calling task.defer", scheduler::MAX_REENTRANCY);
                    engine.output("error", message, None);
                }
                Ok(values([LuaValue::Thread(thread)]))
            })())
        })?,
    )?;
    r.set(
        "TaskDelay",
        primitive(lua, engine, |lua, engine, args| {
            super::encode(lua, (|| {
                let args = Args::new(args);
                let delay = task_seconds(lua, engine, args.get(0), "delay")?.unwrap_or(0.0);
                let (thread, is_thread) = to_thread(lua, engine, args.get(1), 2, "delay")?;
                refs::admit(engine, Hold::Work, "task.delay")?;
                let has_extra = args.0.len() > 2;
                refuse_arguments(lua, engine, is_thread, has_extra, &thread, "delay")?;
                let caller_script = unsafe { super::script_of_thread(lua.state()) };
                let rest: Vec<Value> = if has_extra { args.0.iter().skip(2).map(super::convert::from_lua).collect() } else { Vec::new() };
                let mut state = engine.state.borrow_mut();
                charge_thread_in(lua, &state, "delay", crate::cost::THREAD);
                // (its timer, a thread or a function's: cost.rs DELAYED; separate charge preserves exact float order)
                state.sched.charge(crate::cost::DELAYED);
                crate::boundary::add_cost(crate::cost::DELAYED);
                if let Some(script) = caller_script {
                    state.sched.set_thread_script(&thread, script);
                }
                state.sched.schedule_call(TimerKind::Delay, delay, thread.clone(), rest);
                state.sched.set_task_state(&thread, "delayed");
                Ok(values([LuaValue::Thread(thread)]))
            })())
        })?,
    )?;
    // (task.wait and wait: the thread registered, a yield from the C function, lua/cfunction.rs. Where the thread cannot yield
    // both raise `thread is not yieldable` first, before task.wait reads its argument, and register nothing: lua/mod.rs
    // NOT_YIELDABLE. task.wait's argument error names the line that called it, none from pcall(task.wait, "x"): measured in a
    // 0.747 playing client and server, tools/parity/probes/yield_refused.luau and task_order.luau)
    r.set("ScheduleWait", primitive(lua, engine, |lua, engine, args| super::encode(lua, schedule_wait(lua, engine, Args::new(args), false)))?)?;
    r.set(
        "ScheduleLegacyWait",
        primitive(lua, engine, |lua, engine, args| {
            super::encode(lua, (|| {
                let args = Args::new(args);
                let thread = lua.current_thread();
                super::refuse_unyieldable(&thread, super::NOT_YIELDABLE)?;
                let duration = args.number(0);
                refs::admit(engine, Hold::Wait, "wait")?;
                engine.state.borrow_mut().sched.schedule_legacy(TimerKind::LegacyWait, duration, thread);
                Err(Flow::Yield)
            })())
        })?,
    )?;
    r.set(
        "TaskCancel",
        primitive(lua, engine, |lua, engine, args| {
            super::encode(lua, (|| {
                let args = Args::new(args);
                // (the running thread and one that resumed it raise `cannot cancel thread`, without a position, before anything
                // else; measured in a playing client, Studio 0.744, tools/parity/probes/task_order.luau; the argument's error is
                // at the line that called it, none from pcall: Studio 0.747, engine_functions.luau)
                let LuaValue::Thread(thread) = args.get(0) else {
                    let got = super::typeof_value(engine, args.get(0));
                    return super::raise_at_caller(format!("invalid argument #1 to 'cancel' (thread expected, got {got})"));
                };
                if matches!(thread.status(), LuaThreadStatus::Running | LuaThreadStatus::Normal) {
                    return raise_plain("cannot cancel thread");
                }
                if thread.status() == LuaThreadStatus::Resumable {
                    let close = engine.lua.borrow().coroutine_close.clone();
                    if let Some(close) = close {
                        let _ = close.call::<LuaMultiValue>(thread.clone());
                    }
                }
                // (after the close: only a thread that is still alive is listed)
                let mut state = engine.state.borrow_mut();
                state.sched.cancel(thread);
                state.sched.clear_task_state(thread);
                Ok(none())
            })())
        })?,
    )?;
    let require_begin = primitive(lua, engine, |lua, engine, args| {
        let args = Args::new(args);
        modules::require_begin_in(lua, engine, args.get(0).clone(), args.get(1).clone(), modules::realm_of(args.get(2)))
    })?;
    r.set("RequireBegin", require_begin.clone())?;
    // task.synchronize / task.desynchronize of a parallel handler's thread: a yield from their C function when its thread parks
    // (actors.rs; a thread that cannot yield raises), nothing when it is in the phase already
    for (name, to_serial) in [("Synchronize", true), ("Desynchronize", false)] {
        r.set(
            name,
            primitive(lua, engine, move |lua, engine, _| {
                super::encode(lua, actors::park(lua, engine, to_serial).and_then(|park| if park { Err(Flow::Yield) } else { Ok(none()) }))
            })?,
        )?;
    }
    let require_run = primitive(lua, engine, |lua, engine, args| {
        let args = Args::new(args);
        let LuaValue::Function(chunk) = args.get(0).clone() else {
            return Err(LuaError::runtime("RequireRun: chunk expected"));
        };
        modules::require_run_in(lua, engine, chunk, args.get(1).clone(), modules::realm_of(args.get(2)))
    })?;
    r.set("RequireRun", require_run.clone())?;
    {
        let mut refs = engine.lua.borrow_mut();
        refs.require_begin = Some(require_begin);
        refs.require_run = Some(require_run);
    }

    // Vector3 is the native vector type, as in Roblox (vector3.luau, loaded by the prelude): vectors
    // get their members through the type's metatable, and Lune's CFrame / Ray / Region3 convert,
    // through their own metatables reached here (they are locked for scripts)
    // (Vector3's native methods with a client's argument errors: lua/vector_methods.rs)
    r.set("VectorMethods", super::vector_methods::methods(lua)?)?;
    // a method read as a value: a new function of it at every read (cfunction::copy, as a client's: measured,
    // tools/parity/probes/method_values.luau; vector3.luau's __index)
    r.set("CopyFunction", super::lua_fn(lua, |lua, function: LuaFunction| cfunction::copy(lua, &function))?)?;
    r.set(
        "MakeVectorNamecall",
        super::lua_fn(lua, |lua, extras: LuaTable| super::vector_methods::namecall(lua, extras))?,
    )?;
    r.set(
        "Vector3",
        crate::cost::engine_luau(
            lua,
            modules::load_engine_luau_in(lua, engine, VECTOR3, "=r-interface.vector3", None)?,
        )?,
    )?;
    r.set(
        "RawMetatable",
        super::lua_fn(lua, |lua, value: LuaAnyUserData| unsafe {
            lua.exec_raw::<LuaValue>(value, |state| {
                if mlua::ffi::lua_getmetatable(state, -1) == 0 {
                    mlua::ffi::lua_pushnil(state);
                }
                mlua::ffi::lua_remove(state, -2);
            })
        })?,
    )?;
    r.set(
        "SetVectorMetatable",
        super::lua_fn(lua, |lua, metatable: LuaTable| {
            lua.set_type_metatable::<mlua::Vector>(Some(metatable));
            Ok(())
        })?,
    )?;

    let roblox = lune_roblox::module(lua.clone())?;
    let prelude = modules::load_engine_luau_in(lua, engine, PRELUDE, "=r-interface.prelude", None)?;
    let exports: LuaTable = crate::cost::engine_luau(lua, prelude)?.call((r, roblox))?;
    name_datatype_methods(lua, &exports)?;
    let prelude = Prelude {
        wrap: exports.get("Wrap")?,
        // typeof as a C function over the same registry (lua/raw.rs)
        typeof_fn: super::raw::typeof_function(lua, exports.get("TypeRegistry")?)?,
        register: exports.get("Register")?,
        traceback: exports.get("Traceback")?,
        exports,
    };
    let globals = lua.globals();
    let coroutine: LuaTable = globals.get("coroutine")?;
    let math: LuaTable = globals.get("math")?;
    let mut refs = engine.lua.borrow_mut();
    refs.coroutine_close = Some(coroutine.get("close")?);
    refs.randomseed = Some(math.get("randomseed")?);
    refs.prelude = Some(Rc::new(prelude));
    drop(refs);
    super::strip_callback_tracebacks(lua)
}

/// The methods of Lune's datatypes with methods (CFrame, Color3, UDim2, Vector2, Ray, Region3), read as values (`cf.Lerp`) or
/// called with `:` alike: each a C function of its name (lua/cfunction.rs), as a client's are (measured, Studio 0.747:
/// `debug.info(cf.Lerp, "sln")` gives `[C]`, -1 and `Lerp`, engine_functions.luau). The type's methods are the table its
/// `__namecall` dispatches over (lune-roblox's MethodMembers, its first upvalue), which its `__index` reads too. They were C
/// functions already, and stay priced as one ([`cfunction::Kind::Library`]).
fn name_datatype_methods(lua: &Lua, exports: &LuaTable) -> LuaResult<()> {
    let datatypes: LuaTable = exports.get("Datatypes")?;
    let zero = || LuaValue::Vector(mlua::Vector::new(0.0, 0.0, 0.0));
    for (name, args) in [("CFrame", vec![]), ("Color3", vec![]), ("UDim2", vec![]), ("Vector2", vec![]), ("Ray", vec![zero(), zero()]), ("Region3", vec![zero(), zero()])] {
        let library: LuaTable = datatypes.get(name)?;
        let new: LuaFunction = library.get("new")?;
        let Ok(sample) = new.call::<LuaValue>(LuaMultiValue::from_vec(args)) else { continue };
        // SAFETY: the sample is pushed as the argument; its metatable's __namecall's first upvalue (or nil) is left as the one result
        let methods: LuaValue = unsafe {
            lua.exec_raw(sample.clone(), |state| {
                use mlua::ffi;
                let found = ffi::lua_getmetatable(state, 1) != 0 && {
                    ffi::lua_pushstring(state, c"__namecall".as_ptr());
                    ffi::lua_rawget(state, -2);
                    ffi::lua_iscfunction(state, -1) != 0 && !ffi::lua_getupvalue(state, -1, 1).is_null()
                };
                if found {
                    ffi::lua_replace(state, 1);
                } else {
                    ffi::lua_pushnil(state);
                    ffi::lua_replace(state, 1);
                }
                ffi::lua_settop(state, 1);
            })?
        };
        let LuaValue::Table(methods) = methods else { continue };
        let functions = methods.pairs::<LuaString, LuaValue>().filter_map(|pair| match pair {
            Ok((key, LuaValue::Function(function))) => Some((key, function)),
            _ => None,
        });
        for (key, function) in functions.collect::<Vec<_>>() {
            let key_name = key.to_string_lossy();
            methods.raw_set(key, cfunction::over_rust(lua, &key_name, Library, function)?)?;
        }
        if name != "Ray" && name != "Region3" {
            fresh_method_reads(lua, &sample, &methods)?;
        }
    }
    Ok(())
}

/// A method of a CFrame, Color3, UDim2 or Vector2 read as a value is a new function at every read, as a client's is (not rawequal
/// to another read, the same call; measured in a 0.747 playing client and a server: tools/parity/probes/method_values.luau).
/// The type's methods move to a table of their own, which its `__namecall` reads (a `:` call stays as fast), and the table its
/// `__index` reads, left empty, answers a key through [`fresh_method`]: a new closure of the method, or the type's own refusal
/// of a member it lacks. Field reads (CFrame.Position, Color3.R) are answered before it, as they were.
fn fresh_method_reads(lua: &Lua, sample: &LuaValue, methods: &LuaTable) -> LuaResult<()> {
    let own = lua.create_table()?;
    for pair in methods.pairs::<LuaValue, LuaValue>() {
        let (key, value) = pair?;
        own.raw_set(key, value)?;
    }
    let keys: Vec<LuaValue> = own.pairs::<LuaValue, LuaValue>().map(|pair| pair.map(|(key, _)| key)).collect::<LuaResult<_>>()?;
    for key in keys {
        methods.raw_set(key, LuaValue::Nil)?;
    }
    let Some(meta) = methods.metatable() else { return Ok(()) };
    let refusal: LuaValue = meta.raw_get("__index")?;
    // SAFETY: the sample, the method table, its refusal and the type's own table are pushed as the arguments; the namecall's first
    // upvalue becomes the own table, and the method table's metatable gets the new __index (upvalues: the own table, the refusal)
    unsafe {
        lua.exec_raw::<()>((sample.clone(), LuaValue::Table(meta), refusal, LuaValue::Table(own)), |state| {
            use mlua::ffi;
            if ffi::lua_getmetatable(state, 1) != 0 {
                ffi::lua_pushstring(state, c"__namecall".as_ptr());
                ffi::lua_rawget(state, -2);
                if ffi::lua_iscfunction(state, -1) != 0 {
                    ffi::lua_pushvalue(state, 4);
                    ffi::lua_setupvalue(state, -2, 1);
                }
                ffi::lua_pop(state, 2);
            }
            ffi::lua_pushstring(state, c"__index".as_ptr());
            ffi::lua_pushvalue(state, 4);
            ffi::lua_pushvalue(state, 3);
            ffi::lua_pushcclosurek(state, fresh_method, c"__index".as_ptr(), 2, None);
            ffi::lua_rawset(state, 2);
            ffi::lua_settop(state, 0);
        })
    }
}

/// The `__index` of a datatype's emptied method table ([`fresh_method_reads`]): (table, key) answers a new closure of the method
/// in upvalue 1's table, any other value there as it is, else what upvalue 2 (the type's refusal: "X is not a valid member of
/// CFrame") does.
unsafe extern "C-unwind" fn fresh_method(state: *mut mlua::ffi::lua_State) -> std::ffi::c_int {
    use mlua::ffi;
    unsafe {
        ffi::lua_settop(state, 2);
        ffi::lua_pushvalue(state, 2);
        let kind = ffi::lua_rawget(state, ffi::lua_upvalueindex(1));
        if kind == ffi::LUA_TFUNCTION {
            cfunction::replace_with_copy(state);
            return 1;
        }
        if kind != ffi::LUA_TNIL {
            return 1;
        }
        ffi::lua_pop(state, 1);
        ffi::lua_pushvalue(state, ffi::lua_upvalueindex(2));
        if ffi::lua_type(state, -1) != ffi::LUA_TFUNCTION {
            ffi::lua_pushnil(state);
            return 1;
        }
        ffi::lua_insert(state, 1);
        ffi::lua_call(state, 2, 1);
        1
    }
}

/// Hooks.MissingChild (edit mode): the running client's PlayerGui a script waits for or indexes
/// is created on first use, and PlayerScripts children are copied from StarterPlayerScripts as a
/// starting client's would be. FindFirstChild never asks. Indexing (`__index`) cannot yield, so
/// the client gui mount (r-interface.json clientGui) waits for a lookup that may: see
/// [`missing_child_yieldable`].
pub fn missing_child(lua: &Lua, engine: &Rc<Engine>, parent: InstanceId, name: &[u8]) -> LuaResult<Option<InstanceId>> {
    missing_child_in(lua, engine, parent, name, false)
}

/// Hooks.MissingChild from a lookup that may yield (WaitForChild): a pending client gui mount
/// (init.luau MountClient) runs first. (Added for the services port: the one caller is
/// lua/instance.rs wait_for_child.)
pub fn missing_child_yieldable(lua: &Lua, engine: &Rc<Engine>, parent: InstanceId, name: &[u8]) -> LuaResult<Option<InstanceId>> {
    missing_child_in(lua, engine, parent, name, true)
}

/// init.luau MountClient: Engine.ClientGuiMount once, from a yieldable lookup. It runs as a
/// plain call here (a Luau yield inside it cannot cross the Rust frame: the mount then fails with
/// a warning where the Luau runtime would wait).
fn mount_client(lua: &Lua, engine: &Rc<Engine>, yieldable: bool) -> LuaResult<()> {
    if !yieldable {
        return Ok(());
    }
    let mount = {
        let mut state = engine.state.borrow_mut();
        if !state.project.client_mount_pending {
            return Ok(());
        }
        state.project.client_mount_pending = false;
        state.project.client_gui_mount.clone()
    };
    if let Some(mount) = mount {
        if let Err(error) = mount.call::<()>(()) {
            engine.warn(format!("r-interface.json clientGui: {}", scheduler::error_message(&error)));
        }
        let _ = lua;
    }
    Ok(())
}

/// StarterGui's child `name` copied into `gui` (FindFirstChild on StarterGui: Studio-only children
/// materialize first, so a gui that exists only in the place is copied too).
fn copy_starter_gui(engine: &Rc<Engine>, gui: InstanceId, name: &[u8]) -> Option<InstanceId> {
    let starter = {
        let state = engine.state.borrow();
        state.dom.find_child_of_class(engine.world().game, engine.reflection.class_id("StarterGui").unwrap_or(u32::MAX))
    };
    let template = starter.and_then(|s| instance::find_first_child(engine, s, Some(name), false))?;
    let copy = instance::clone(engine, template)?;
    // (the copy stands in for the one the player's spawn made before the run: its scripts are the harness's to start, scripts.rs)
    let quiet = crate::scripts::Quiet::enter(&mut engine.state.borrow_mut());
    instance::set_parent(engine, copy, Some(gui)).ok();
    quiet.leave(&mut engine.state.borrow_mut());
    Some(copy)
}

fn missing_child_in(lua: &Lua, engine: &Rc<Engine>, parent: InstanceId, name: &[u8], yieldable: bool) -> LuaResult<Option<InstanceId>> {
    if !engine.options.edit_mode() {
        // A playing client's PlayerGui holds StarterGui's copies (Roblox copies them when the local
        // player spawns): copied when first looked up, as the edit-mode PlayerGui below. What the
        // client's own boot builds there (r-interface.json clientGui) is not mounted: that is the whole client.
        // A loopback client has a server, whose spawn copies them (services/players.rs reset_player_gui) and sends the
        // copies over, as a client gets them: before the spawn a lookup finds none (WaitForChild waits for the spawn's), and
        // a copy made here would come twice.
        let Some(player) = engine.world().local_player else { return Ok(None) };
        if engine.loopback().is_some() {
            return Ok(None);
        }
        let is_player_gui = {
            let state = engine.state.borrow();
            let instance = state.dom.at(parent);
            instance.parent == Some(player) && Some(instance.class) == engine.reflection.class_id("PlayerGui")
        };
        return Ok(if is_player_gui { copy_starter_gui(engine, parent, name) } else { None });
    }
    let Some(player) = engine.world().local_player else { return Ok(None) };
    let reflection = &engine.reflection;
    if parent == player && name == b"PlayerGui" {
        let existing = engine.state.borrow().project.client_gui;
        if let Some(gui) = existing {
            mount_client(lua, engine, yieldable)?;
            return Ok(Some(gui));
        }
        let gui = {
            let hooks = engine.hooks.borrow();
            let mut state = engine.state.borrow_mut();
            let class = reflection.class_id("PlayerGui").expect("PlayerGui");
            let gui = core::create_named(&mut state, reflection, class, "PlayerGui");
            let _ = core::set_parent(&mut state, reflection, &hooks, gui, Some(player));
            state.project.client_gui = Some(gui);
            state.project.client_mount_pending = state.project.client_gui_mount.is_some();
            gui
        };
        engine.warn(
            "edit mode has no PlayerGui; created one as a play test would (in Studio this story previews only while playing)",
        );
        mount_client(lua, engine, yieldable)?;
        return Ok(Some(gui));
    }
    let parent_class = engine.state.borrow().dom.at(parent).class;
    let player_scripts = reflection.class_id("PlayerScripts");
    if Some(parent_class) == player_scripts && engine.state.borrow().dom.at(parent).parent == Some(player) {
        // FindFirstChild, as the reference does: materializes Studio-only children first
        let starter = {
            let state = engine.state.borrow();
            state.dom.find_child_of_class(engine.world().game, reflection.class_id("StarterPlayer").unwrap_or(u32::MAX))
        };
        let scripts = starter.and_then(|s| instance::find_first_child(engine, s, Some(b"StarterPlayerScripts"), false));
        let template = scripts.and_then(|s| instance::find_first_child(engine, s, Some(name), false));
        if let Some(template) = template
            && let Some(copy) = instance::clone(engine, template)
        {
            let quiet = crate::scripts::Quiet::enter(&mut engine.state.borrow_mut());
            instance::set_parent(engine, copy, Some(parent)).ok();
            quiet.leave(&mut engine.state.borrow_mut());
            return Ok(Some(copy));
        }
        return Ok(None);
    }
    let client_gui = engine.state.borrow().project.client_gui;
    if client_gui == Some(parent) {
        mount_client(lua, engine, yieldable)?;
        let built = instance::find_first_child(engine, parent, Some(name), false);
        if let Some(built) = built {
            return Ok(Some(built));
        }
        // StarterGui:FindFirstChild(Name), as the reference does: it materializes StarterGui's
        // Studio-only children first, so a gui that exists only in the place (the game place's
        // StarterGui.Windows) is copied into PlayerGui. A raw child lookup missed it and
        // PlayerGui:WaitForChild("Windows") yielded forever.
        if let Some(copy) = copy_starter_gui(engine, parent, name) {
            return Ok(Some(copy));
        }
    }
    Ok(None)
}

/// Engine.Start: reflection-backed types, behaviours, the DataModel with its services, the local
/// player, camera and mouse, and the shared script environment.
pub fn start(lua: &Lua, engine: &Rc<Engine>) -> LuaResult<()> {
    // (where a start goes, in a command's profile: timing.rs)
    let timer = crate::timing::start("start: VM setup");
    lua.set_app_data(engine.clone());
    // Scripts flush subnormal results to zero, as Roblox's engine runs them (lua/float_mode.rs)
    super::float_mode::start(lua);
    lua.set_compiler(modules::compiler());
    // The string metatable is locked: getmetatable("") is a string in a playing client (measured, Studio 0.744:
    // tools/parity/probes/values.luau; the text is the lock text Roblox's other metatables give, not measured here).
    // Set directly via the C API to avoid compiling and JITing a one-shot Luau chunk on every VM start.
    unsafe {
        lua.exec_raw::<()>((), |state| {
            #[cfg(feature = "jit")]
            modules::set_raw_state(engine, lua, state);
            mlua::ffi::lua_pushlstring(state, c"".as_ptr(), 0);
            if mlua::ffi::lua_getmetatable(state, -1) != 0 {
                let key = b"__metatable";
                let msg = b"The metatable is locked";
                mlua::ffi::lua_pushlstring(state, key.as_ptr().cast(), key.len());
                mlua::ffi::lua_pushlstring(state, msg.as_ptr().cast(), msg.len());
                mlua::ffi::lua_rawset(state, -3);
                mlua::ffi::lua_pop(state, 1);
            }
            mlua::ffi::lua_pop(state, 1);
        })?;
    }
    // Engine boot chunks (vector3.luau, prelude.luau, services.luau, server.luau: ~187 KB) load
    // without eager x86-64 codegen so VM startup skips 40-70 ms of compiling cold setup/stub code.
    // Unless the VM interprets everything (interpret_all), arm on-demand tiered compilation before
    // loading them so hot runtime helpers (Vector3:FuzzyEq/Angle, datatype wrappers, prelude/stub
    // hot paths) compile natively in place after 16 calls in both default and --native modes.
    #[cfg(feature = "jit")]
    {
        lua.enable_jit(false);
        if !modules::interprets_all(engine) && unsafe { mlua::ffi::luau_codegen_supported() } != 0 {
            unsafe extern "C" {
                fn luau_codegen_set_tiered(state: *mut mlua::ffi::lua_State, threshold: u32);
            }
            let threshold = if modules::work_jit(engine) { modules::work_jit_threshold() } else { 16 };
            unsafe {
                lua.exec_raw::<()>((), |state| {
                    luau_codegen_set_tiered(state, threshold);
                })?;
            }
        } else if modules::work_jit(engine) {
            // (a VM that interprets everything but its hot script functions, modules::jit_scripts: the engine's own
            // chunks stay interpreted, so load-time tiering is off again at once)
            modules::set_tiered_threshold(lua, engine, modules::work_jit_threshold())?;
            modules::set_tiered_load(lua, engine, false)?;
        }
    }
    // getfenv and setfenv keep the harness's own environments from game code (lua/builtins.rs install_environment_guard)
    super::builtins::install_environment_guard();
    // Instances are raw tagged userdata with C metamethods (lua/raw.rs)
    super::raw::install(lua, engine)?;
    // Connection handlers live in one Luau table, and their threads in another (signal.rs)
    engine.state.borrow_mut().signals.hold_in(lua.create_table()?, lua.create_table()?);
    // What the VM holds for scripts has a ceiling: past it a script errors, as for an exhausted resource (refs.rs)
    engine.lua.borrow_mut().gauge = refs::Gauge::find(lua);
    refs::quiet_panics();
    timer.stop();
    let timer = crate::timing::start("start: prelude");
    load_prelude(lua, engine)?;
    timer.stop();
    let timer = crate::timing::start("start: types, instances");
    types::register(lua, engine)?;
    instance::register(lua, engine)?;
    timer.stop();
    let timer = crate::timing::start("start: behaviours");
    services::install(engine);
    crate::derived::install(engine);
    // Lighting's time of day: TimeOfDay, and ClockTime a view of it (services/clock.rs)
    services::clock::install(engine);
    // The 3D world's views, queries and reported calls (engine::world; after the derived views)
    crate::world::install(engine);
    services::install_gui_behaviors(engine);
    // The GUI's layout (gui/mod.rs), before the host's layers, which read it; a server's for its scripts' reads
    if crate::gui::enabled() {
        crate::gui::install(engine);
    }
    super::arguments::check_stand_ins(engine);
    super::capabilities::guard_emulated(engine);
    // The host's layers (r-interface: its text measurement, input, drawing), in their order
    for layer in engine.layers() {
        layer.install(engine);
        engine.clear_member_cache();
    }

    timer.stop();
    let timer = crate::timing::start("start: DataModel, services");
    let reflection = engine.reflection.clone();
    let options = engine.options.clone();
    let class = |name: &str| reflection.class_id(name).unwrap_or_else(|| panic!("class {name}"));

    // (a server's DataModel is named Game, a client's as the place: measured, a Studio 0.748 playtest's server and client)
    let name = if options.server() { "Game" } else { &options.place_name };
    let game = core::create_named(&mut engine.state.borrow_mut(), &reflection, class("DataModel"), name);
    {
        let mut state = engine.state.borrow_mut();
        state.collection.game = Some(game);
        state.starting.begin(!options.edit_mode(), options.server());
        state.starting.note(game, "DataModel");
    }
    // A provisional world so services can be reached while the rest is built
    engine.set_world(World { game, workspace: game, camera: game, local_player: None });
    let workspace = services::get_service(engine, game, "Workspace").map_err(flow_error)?;
    let camera = {
        let hooks = engine.hooks.borrow();
        let mut state = engine.state.borrow_mut();
        let camera = core::create_named(&mut state, &reflection, class("Camera"), "Camera");
        core::set_parent(&mut state, &reflection, &hooks, camera, Some(workspace)).map_err(|e| LuaError::runtime(e.message))?;
        core::raw_set_silent(&mut state, &reflection, workspace, K::CurrentCamera as NameId, Value::Instance(camera));
        camera
    };
    engine.set_world(World { game, workspace, camera, local_player: None });
    // The place file's streaming (scripts cannot set it): Workspace.StreamingEnabled and its radius
    if let Some(radius) = options.profile.game.streaming_target_radius {
        let mut state = engine.state.borrow_mut();
        for (name, value) in [("StreamingEnabled", Value::Bool(true)), ("StreamingTargetRadius", Value::Number(radius))] {
            if let Some(name) = reflection.name_id(name) {
                core::raw_set_silent(&mut state, &reflection, workspace, name, value);
            }
        }
    }

    let players = services::get_service(engine, game, "Players").map_err(flow_error)?;
    let mut local_player = None;
    if options.local_player {
        let hooks = engine.hooks.borrow();
        let mut state = engine.state.borrow_mut();
        let player = core::create_named(&mut state, &reflection, class("Player"), options.profile.identity.name());
        set_identity(&mut state, &reflection, player, &options.profile);
        // Measured: in edit mode the local player has PlayerScripts and Backpack but no PlayerGui
        let mut containers = vec!["PlayerScripts", "Backpack"];
        if !options.edit_mode() {
            containers.insert(0, "PlayerGui");
        }
        for name in containers {
            let child = core::create_named(&mut state, &reflection, class(name), name);
            core::set_parent(&mut state, &reflection, &hooks, child, Some(player)).map_err(|e| LuaError::runtime(e.message))?;
        }
        state.starting.note(player, "Player");
        core::set_parent(&mut state, &reflection, &hooks, player, Some(players)).map_err(|e| LuaError::runtime(e.message))?;
        local_player = Some(player);
    }
    engine.set_world(World { game, workspace, camera, local_player });

    // The host's record of the mouse, which Player:GetMouse()'s PlayerMouse reads (world/mouse.rs)
    let mouse = crate::world::mouse::record(lua, engine)?;
    for name in START_SERVICES {
        // (a play run's game scripts have no CoreGui: not made, an index, FindFirstChildOfClass and GetChildren find none, as a
        // client's do; engine code that needs it makes it: services/mod.rs HIDDEN_SERVICES)
        if *name == "CoreGui" && !engine.options.edit_mode() {
            continue;
        }
        services::get_service(engine, game, name).map_err(flow_error)?;
    }
    instance::lock(lua, engine, game)?;

    timer.stop();
    let timer = crate::timing::start("start: script environment");
    let shared = build_shared(lua, engine)?;
    shared.raw_set(crate::world::mouse::RECORD, mouse)?;
    engine.lua.borrow_mut().shared = Some(shared.clone());
    timer.stop();
    let timer = crate::timing::start("start: stubs");
    super::stubs::load(lua, engine)?;
    timer.stop();
    if engine.options.native {
        crate::cost::set_safe_global_base(lua, &shared)?;
        #[cfg(feature = "jit")]
        if !modules::interprets_all(engine) && unsafe { mlua::ffi::luau_codegen_supported() } != 0 {
            lua.enable_jit(false);
            modules::use_tiered_jit(engine);
        }
        unsafe {
            lua.exec_raw::<()>((), |state| {
                mlua::ffi::lua_gc(state, mlua::ffi::LUA_GCSETGOAL, 400);
            })?;
        }
    } else {
        // Stop arming arbitrary chunks by default, and enable work-clocked tiered codegen so hot
        // script protos loaded via modules::load compile natively in place with exact work-clock,
        // cold-tracking, GC and FP parity while already-armed engine Luau protos stay unclocked.
        #[cfg(feature = "jit")]
        {
            if !modules::interprets_all(engine) && unsafe { mlua::ffi::luau_codegen_supported() } != 0 {
                modules::set_tiered_load(lua, engine, false)?;
                if !modules::work_jit_disabled() {
                    modules::set_work_clocked(lua, engine, true)?;
                }
            } else if modules::work_jit(engine) {
                modules::set_work_clocked(lua, engine, true)?;
            }
            lua.enable_jit(!modules::interprets_all(engine));
        }
    }
    modules::finish_boot(engine);

    // Scheduler.Configure: math.random starts from the run's seed
    randomseed(engine)?;
    // (every VM's library tables are frozen, as a client's and a server's are: lua/vms.rs)
    super::vms::freeze_libraries_in(lua, &shared)?;
    Ok(())
}

fn flow_error(flow: Flow) -> LuaError {
    match flow {
        Flow::Error(error) => LuaError::runtime(error.message),
        Flow::Fail(error) => error,
        Flow::Yield => LuaError::runtime("unexpected yield"),
        Flow::Raised(value) => LuaError::runtime(Flow::raised_text(&value)),
    }
}

/// math.randomseed(Scheduler.RandomSeed), the game VM's and the Studio VM's (each its own stream: lua/vms.rs)
pub fn randomseed(engine: &Engine) -> LuaResult<()> {
    let seed = engine.state.borrow().sched.random_seed;
    let function = engine.lua.borrow().randomseed.clone();
    if let Some(function) = function {
        function.call::<()>(seed)?;
    }
    super::vms::reseed(engine)
}

/// Gives `player` the profile's identity (client_profile.rs): its DisplayName and UserId, and the properties the profile
/// sets (AccountAge, MembershipType, HasVerifiedBadge, FollowUserId, LocaleId). The local player's, and in a loopback run
/// the server's Player for it.
pub fn set_identity(state: &mut crate::State, reflection: &crate::Reflection, player: InstanceId, profile: &crate::client_profile::ClientProfile) {
    let identity = &profile.identity;
    core::raw_set_silent(state, reflection, player, K::DisplayName as NameId, Value::String(Str::from(identity.display_name())));
    core::raw_set_silent(state, reflection, player, K::UserId as NameId, Value::Number(identity.user_id()));
    let mut set = |name: &str, value: Value| {
        if let Some(name) = reflection.name_id(name) {
            core::raw_set_silent(state, reflection, player, name, value);
        }
    };
    if let Some(days) = identity.account_age {
        set("AccountAge", Value::Number(days));
    }
    if let Some(item) = identity.membership_type.as_deref().and_then(|item| reflection.enum_item("MembershipType", item)) {
        set("MembershipType", Value::EnumItem(item));
    }
    if let Some(flag) = identity.has_verified_badge {
        set("HasVerifiedBadge", Value::Bool(flag));
    }
    if let Some(id) = identity.follow_user_id {
        set("FollowUserId", Value::Number(id));
    }
    if let Some(locale) = &profile.localization.locale_id {
        set("LocaleId", Value::String(Str::from(locale.as_str())));
    }
}

/// Engine.JoinLocalPlayer: a joining player takes these from StarterPlayer (after the project,
/// which may set them, is mounted), and its team.
pub fn join_local_player(engine: &Rc<Engine>) {
    // (the audio listener a playing client makes for SoundService.DefaultListenerLocation)
    services::listener::make(engine);
    let Some(player) = engine.world().local_player else { return };
    let game = engine.world().game;
    let Ok(starter) = services::get_service(engine, game, "StarterPlayer") else { return };
    let reflection = &engine.reflection;
    let pairs = [
        ("CameraMaxZoomDistance", "CameraMaxZoomDistance"),
        ("CameraMinZoomDistance", "CameraMinZoomDistance"),
        ("CameraMode", "CameraMode"),
        ("DevCameraOcclusionMode", "DevCameraOcclusionMode"),
        ("DevComputerCameraMode", "DevComputerCameraMovementMode"),
        ("DevComputerMovementMode", "DevComputerMovementMode"),
        ("DevTouchCameraMode", "DevTouchCameraMovementMode"),
        ("DevTouchMovementMode", "DevTouchMovementMode"),
        ("DevEnableMouseLock", "EnableMouseLockOption"),
        ("HealthDisplayDistance", "HealthDisplayDistance"),
        ("NameDisplayDistance", "NameDisplayDistance"),
        ("AutoJumpEnabled", "AutoJumpEnabled"),
    ];
    let hooks = engine.hooks.borrow();
    let mut state = engine.state.borrow_mut();
    for (player_name, starter_name) in pairs {
        let (Some(player_prop), Some(starter_prop)) = (reflection.name_id(player_name), reflection.name_id(starter_name)) else {
            continue;
        };
        let value = state.dom.raw_get(starter, starter_prop).cloned().unwrap_or(Value::Nil);
        core::raw_set(&mut state, reflection, &hooks, player, player_prop, value);
    }
    drop(state);
    drop(hooks);
    // and its team as a client finds it at its first line (services/teams.rs): in a client-only run the one its server gives
    // the first player, in a loopback client the one the server's TeamColor and Neutral give (Studio's edit DataModel has
    // no server to give one)
    if !engine.options.edit_mode() {
        services::teams::settle_local_player(engine, player, engine.loopback().is_some());
    }
}

fn build_shared(lua: &Lua, engine: &Rc<Engine>) -> LuaResult<LuaTable> {
    let prelude = engine.prelude();
    let exports = &prelude.exports;
    let globals = lua.globals();
    let shared = lua.create_table()?;
    for name in [
        "assert", "error", "getmetatable", "ipairs", "next", "pairs", "pcall", "rawequal", "rawget", "rawlen", "rawset",
        "select", "setmetatable", "tonumber", "tostring", "type", "xpcall", "gcinfo", "newproxy", "getfenv", "setfenv",
        "string", "table", "math", "bit32", "buffer", "vector",
    ] {
        shared.raw_set(name, globals.get::<LuaValue>(name)?)?;
    }
    let table: LuaTable = globals.get("table")?;
    shared.raw_set("unpack", table.get::<LuaValue>("unpack")?)?;
    shared.raw_set("ypcall", globals.get::<LuaValue>("pcall")?)?;
    let gcinfo: LuaFunction = globals.get("gcinfo")?;
    // Roblox accepts only collectgarbage("count") (Studio 0.747, tools/parity/probes/errors.luau), and its errors name the line
    // that called it (Studio 0.747, engine_functions.luau)
    shared.raw_set(
        "collectgarbage",
        library_function(lua, "collectgarbage", move |_, args| {
            let args = Args::new(args);
            match args.get(0) {
                LuaValue::Nil => super::raise_at_caller("missing argument #1 to 'collectgarbage' (string expected)"),
                LuaValue::String(option) if &*option.as_bytes() == b"count" => Ok(values([gcinfo.call::<LuaValue>(())?])),
                _ => super::raise_at_caller("collectgarbage must be called with 'count'; use gcinfo() instead"),
            }
        })?,
    )?;
    // coroutine.create and wrap: the VM's, after charging the script for the thread as task.spawn does (lua/builtins.rs)
    let coroutine: LuaTable = exports.get("Coroutine")?;
    let native_coroutine: LuaTable = globals.get("coroutine")?;
    let charge = charge_fn(lua, engine)?;
    // (coroutine.create's and wrap's thread takes its maker's memory category: inherit_memory_category)
    let inherit = super::lua_fn(lua, |lua, thread: LuaThread| {
        inherit_memory_category(lua, &thread);
        Ok(())
    })?;
    for name in ["create", "wrap"] {
        let native: LuaFunction = native_coroutine.get(name)?;
        coroutine.raw_set(name, super::builtins::coroutine_function(lua, name, native, charge.clone(), crate::cost::THREAD, Some(inherit.clone()))?)?;
    }
    shared.raw_set("coroutine", coroutine)?;
    shared.raw_set("utf8", exports.get::<LuaValue>("Utf8")?)?;
    shared.raw_set("debug", exports.get::<LuaValue>("Debug")?)?;

    // Virtual clocks (scheduler.luau): os.clock() and elapsedTime() stand still within a frame
    // phase; time() and DistributedGameTime are 0 in edit mode; tick() is Unix time plus the
    // standard zone offset; the wall clock starts at the current whole hour.
    let os: LuaTable = exports.get("Os")?;
    let native_os: LuaTable = globals.get("os")?;
    let e = engine.clone();
    os.raw_set(
        "clock",
        named(lua, "clock", Library, super::create_boxed_unit(lua, Box::new(move |lua| {
            let clock = e.state.borrow_mut().sched.clock();
            // (a profile counts the reads by line and the clock's advance between them: a loop that checks a budget reads it once an
            // iteration)
            if crate::profiler::attribution::on() {
                crate::profiler::attribution::clock_read(lua, clock);
            }
            Ok(LuaValue::Number(clock))
        }))?)?,
    )?;
    if crate::env_track::var(crate::env_track::Key::R_INTERFACE_REAL_CLOCK).as_deref() == Some("1") {
        let start = std::time::Instant::now();
        os.raw_set("realclock", super::create_boxed_unit(lua, Box::new(move |_| Ok(LuaValue::Number(start.elapsed().as_secs_f64()))))?)?;
    }
    if crate::env_track::var(crate::env_track::Key::R_ENGINE_WORK_COUNTERS).as_deref() == Some("1") {
        // calibration (cost.rs, tools/cost-parity): the VM's work counters, { ops = {[opcode + 1] = n}, nativeops, allocated, ccalls, ... }
        let e = engine.clone();
        os.raw_set(
            "workcounters",
            super::create_boxed_unit(lua, Box::new(move |lua| {
                let Some(pointer) = e.state.borrow().sched.vm_counters else { return Ok(LuaValue::Nil) };
                let counters = unsafe { &*pointer };
                let ops = lua.create_table()?;
                for (op, count) in counters.ops.iter().enumerate() {
                    if *count > 0 {
                        ops.raw_set(op + 1, *count as f64)?;
                    }
                }
                let nativeops = lua.create_table()?;
                for (op, count) in counters.nativeops.iter().enumerate() {
                    if *count > 0 {
                        nativeops.raw_set(op + 1, *count as f64)?;
                    }
                }
                let result = lua.create_table()?;
                result.raw_set("ops", ops)?;
                result.raw_set("nativeops", nativeops)?;
                result.raw_set("allocated", counters.allocated as f64)?;
                result.raw_set("ccalls", counters.ccalls as f64)?;
                result.raw_set("tmcalls", counters.tmcalls as f64)?;
                result.raw_set("hostcalls", counters.hostcalls as f64)?;
                result.raw_set("hostnanos", counters.hostnanos as f64)?;
                result.raw_set("objects", counters.objects as f64)?;
                result.raw_set("stored", counters.stored as f64)?;
                result.raw_set("rehashed", counters.rehashed as f64)?;
                result.raw_set("hostops", crate::cost::host_instructions(counters) as f64)?;
                for (key, value) in [
                    ("vectormagnitudes", counters.vectormagnitudes),
                    ("vectorunits", counters.vectorunits),
                    ("vectormethods", counters.vectormethods),
                    ("numtostr", counters.numtostr),
                    ("sortcompares", counters.sortcompares),
                    ("sortcalls", counters.sortcalls),
                    ("createitems", counters.createitems),
                    ("cloneitems", counters.cloneitems),
                    ("concatitems", counters.concatitems),
                    ("splitparts", counters.splitparts),
                    ("formats", counters.formats),
                    ("formatspecs", counters.formatspecs),
                    ("newstrings", counters.newstrings),
                    ("slowimports", counters.slowimports),
                    ("coldtables", counters.coldtables),
                    ("coldclosures", counters.coldclosures),
                    ("coldprotos", counters.coldprotos),
                    ("coldcode", counters.coldcode),
                    ("scanned", counters.hostops[crate::cost::SCANNED_SLOT]),
                    ("moved", counters.hostops[crate::cost::MOVED_SLOT]),
                    ("strbytes", counters.hostops[crate::cost::STRBYTES_SLOT]),
                    ("strscanned", counters.hostops[crate::cost::STRSCANNED_SLOT]),
                    ("matchsteps", counters.hostops[crate::cost::MATCHSTEPS_SLOT]),
                    ("bufbytes", counters.hostops[crate::cost::BUFBYTES_SLOT]),
                    ("allocbytes", counters.hostops[crate::cost::ALLOCBYTES_SLOT]),
                    ("libobjects", counters.hostops[crate::cost::LIBOBJECTS_SLOT]),
                    ("casebytes", counters.hostops[crate::cost::CASEBYTES_SLOT]),
                    ("utf8bytes", counters.hostops[crate::cost::UTF8BYTES_SLOT]),
                    ("utf8chars", counters.hostops[crate::cost::UTF8CHARS_SLOT]),
                    ("strchars", counters.hostops[crate::cost::STRCHARS_SLOT]),
                    ("bytevalues", counters.hostops[crate::cost::BYTEVALUES_SLOT]),
                    ("buffers", counters.hostops[crate::cost::BUFFERS_SLOT]),
                    ("matchclasses", counters.hostops[crate::cost::MATCHCLASSES_SLOT]),
                    ("hashrehashed", counters.hostops[crate::cost::HASHREHASHED_SLOT]),
                    ("largeblocks", counters.hostops[crate::cost::LARGEBLOCKS_SLOT]),
                    ("buffreshbytes", counters.hostops[crate::cost::BUFFRESH_SLOT]),
                    ("bufbigcopybytes", counters.hostops[crate::cost::BUFBIGCOPY_SLOT]),
                    ("largebuffers", counters.hostops[crate::cost::LARGEBUFFER_SLOT]),
                    ("bufdramcopybytes", counters.hostops[crate::cost::BUFDRAMCOPY_SLOT]),
                    ("coldcfuncs", counters.hostops[crate::cost::COLD_CFUNCS_SLOT]),
                    ("coldhostfuncs", counters.hostops[crate::cost::COLD_HOSTFUNCS_SLOT]),
                    ("rareprotos", counters.hostops[crate::cost::RARE_PROTOS_SLOT]),
                ] {
                    result.raw_set(key, value as f64)?;
                }
                // (the engine's own counts of what a script asked it for by size: JSON text and values)
                let json = crate::services::json::counts();
                result.raw_set("jsonbytes", json.bytes as f64)?;
                result.raw_set("jsonvalues", json.values as f64)?;
                Ok(LuaValue::Table(result))
            }))?,
        )?;
    }
    // Luau's own os.time and os.date on the virtual clock; their errors are Luau's plain messages (`invalid argument #1
    // to 'time' (table expected, got number)`; Studio 0.744, tools/parity/probes/datetime.luau)
    let native_time: LuaFunction = native_os.get("time")?;
    let e = engine.clone();
    os.raw_set(
        "time",
        library_function(lua, "time", move |_, args| {
            let args = Args::new(args);
            if !args.get(0).is_nil() {
                // (its error at the line that called it, as Luau's os.time places it: Studio 0.747, engine_functions.luau)
                return match native_time.call::<LuaValue>(args.get(0).clone()) {
                    Ok(time) => Ok(values([time])),
                    Err(error) => super::raise_at_caller(scheduler::error_message(&error)),
                };
            }
            let millis = e.state.borrow_mut().sched.unix_millis();
            Ok(values([LuaValue::Number((millis / 1000.0).floor())]))
        })?,
    )?;
    let native_date: LuaFunction = native_os.get("date")?;
    let e = engine.clone();
    os.raw_set(
        "date",
        library_function(lua, "date", move |_, args| {
            let args = Args::new(args);
            let time = match args.get(1) {
                LuaValue::Nil => LuaValue::Number((e.state.borrow_mut().sched.unix_millis() / 1000.0).floor()),
                time => time.clone(),
            };
            match native_date.call::<LuaValue>((args.get(0).clone(), time)) {
                Ok(date) => Ok(values([date])),
                Err(error) => raise_plain(scheduler::error_message(&error)),
            }
        })?,
    )?;
    shared.raw_set("os", os)?;
    // (a string in a playing client's and a server's scripts, measured: tools/parity/probes/errors.luau; "Luau" is Luau's own
    // base library value, the text is not measured)
    shared.raw_set("_VERSION", "Luau")?;

    let game = engine.world().game;
    let workspace = engine.world().workspace;
    shared.raw_set("game", instance_value(lua, engine, game)?)?;
    shared.raw_set("Game", instance_value(lua, engine, game)?)?;
    shared.raw_set("workspace", instance_value(lua, engine, workspace)?)?;
    shared.raw_set("Workspace", instance_value(lua, engine, workspace)?)?;
    shared.raw_set("Enum", engine.lua.borrow().enums_global.clone().expect("Enum global"))?;

    let instance_global = lua.create_table()?;
    // Instance.new: a C function (lua/raw.rs; InstanceModule.New)
    instance_global.raw_set("new", super::raw::instance_new_function(lua, engine)?)?;
    let e = engine.clone();
    instance_global.raw_set(
        "fromExisting",
        library_function(lua, "fromExisting", move |lua, args| {
            let args = Args::new(args);
            let Some(existing) = args.instance(0) else { return raise_plain("Instance expected") };
            // (a copy is made as Instance.new makes one: a client refuses a game script's copy of a Player, "The current thread cannot
            // create 'Player' (lacking capability WritePlayer)", measured in Roblox 0.747, tools/parity/probes/player_new.luau)
            let class = e.state.borrow().dom.at(existing).class;
            let class_name = e.reflection.class(class).name.clone();
            if let Some(message) = core::new_refusal(&class_name, e.capabilities(lua), !e.options.edit_mode()) {
                return raise_plain(message);
            }
            // (nor one of a class it makes none of: a service, the Terrain, a PlayerGui, a Path: measured likewise, a client and a
            // server, every service the DataModel lists: tools/parity/probes/starting_tree.luau)
            if !core::makes(&e.reflection, class) {
                return raise_plain(format!("Unable to create an Instance of type \"{class_name}\""));
            }
            let Some(copy) = instance::clone(&e, existing) else { return Ok(values([LuaValue::Nil])) };
            let children = e.state.borrow().dom.at(copy).children.to_vec();
            for child in children {
                instance::destroy(lua, &e, child)?;
            }
            Ok(values([instance_value(lua, &e, copy)?]))
        })?,
    )?;
    shared.raw_set("Instance", instance_global)?;
    shared.raw_set("typeof", prelude.typeof_fn.clone())?;
    // print and warn: C functions that write their arguments as tostring does, from their own frame (lua/builtins.rs)
    for kind in ["print", "warn"] {
        let e = engine.clone();
        let output = super::lua_fn(lua, move |_, (kind, message): (LuaString, LuaString)| {
            let kind = if &*kind.as_bytes() == b"warn" { "warn" } else { "print" };
            e.output(kind, message.to_string_lossy(), None);
            Ok(())
        })?;
        let mark = super::create_boxed_void_val(lua, Box::new(|_, value: LuaValue| {
            super::shared_table::mark_value(&value);
            Ok(())
        }))?;
        shared.raw_set(kind, super::builtins::output_function(lua, kind, output, mark)?)?;
    }

    // (the C functions below are named as a client names them, each alias a function of its own: `Wait` is named Wait; measured,
    // Studio 0.747, engine_functions.luau)
    let e = engine.clone();
    shared.raw_set("tick", named(lua, "tick", Library, super::create_boxed_unit(lua, Box::new(move |_| Ok(LuaValue::Number(e.state.borrow_mut().sched.tick()))))?)?)?;
    let e = engine.clone();
    let edit = engine.options.edit_mode();
    shared.raw_set(
        "time",
        named(lua, "time", Library, super::create_boxed_unit(lua, Box::new(move |_| Ok(LuaValue::Number(if edit { 0.0 } else { e.state.borrow().sched.time() }))))?)?,
    )?;
    let e = engine.clone();
    let elapsed = super::create_boxed_unit(lua, Box::new(move |_| Ok(LuaValue::Number(e.state.borrow_mut().sched.elapsed_time()))))?;
    shared.raw_set("elapsedTime", named(lua, "elapsedTime", Library, elapsed.clone())?)?;
    shared.raw_set("ElapsedTime", named(lua, "ElapsedTime", Library, elapsed)?)?;
    // (wait: the thread registered, then a yield from the C function, lua/cfunction.rs)
    let legacy_wait: LuaFunction = exports.get("LegacyWait")?;
    shared.raw_set("wait", named(lua, "wait", Library, legacy_wait.clone())?)?;
    shared.raw_set("Wait", named(lua, "Wait", Library, legacy_wait)?)?;
    // (each alias is a C function of its own name, as a client's: `Spawn` is named Spawn; measured, engine_functions.luau. Called
    // with nothing at all, either raises "Spawn function requires 1 argument", and delay or Delay with fewer than two values
    // "delay function requires 2 arguments", without a position: measured, legacy_spawn_args.luau)
    for name in ["spawn", "Spawn"] {
        let e = engine.clone();
        let legacy_spawn = library_function(lua, name, move |lua, args| {
            let args = Args::new(args);
            if args.0.is_empty() {
                return raise_plain("Spawn function requires 1 argument");
            }
            let thread = legacy_thread(lua, args.get(0))?;
            refs::admit(&e, Hold::Work, "spawn")?;
            legacy_script(lua, &e, &thread);
            e.state.borrow_mut().sched.schedule_legacy(TimerKind::Delay, Some(0.0), thread);
            Ok(none())
        })?;
        shared.raw_set(name, legacy_spawn)?;
    }
    for name in ["delay", "Delay"] {
        let e = engine.clone();
        let legacy_delay = library_function(lua, name, move |lua, args| {
            let args = Args::new(args);
            if args.0.len() < 2 {
                return raise_plain("delay function requires 2 arguments");
            }
            let duration = args.number(0);
            let thread = legacy_thread(lua, args.get(1))?;
            refs::admit(&e, Hold::Work, "delay")?;
            legacy_script(lua, &e, &thread);
            e.state.borrow_mut().sched.schedule_legacy(TimerKind::Delay, duration, thread);
            Ok(none())
        })?;
        shared.raw_set(name, legacy_delay)?;
    }
    shared.raw_set("task", exports.get::<LuaValue>("Task")?)?;

    let make_stub: LuaFunction = exports.get("MakeStubTree")?;
    // settings(): refused to a game script, which a play run's scripts are ("The current thread cannot call 'settings' (lacking
    // capability Plugin)", with no position: a playing client and a server, Studio 0.747, tools/parity/probes/global_settings.luau);
    // in edit mode, where a plugin's code runs, the GlobalSettings object with its settings services (services/settings.rs),
    // made on the first call as UserSettings() is, else an inert stub without the class
    let stub_global: LuaValue = make_stub.call("settings")?;
    let global_settings: std::cell::RefCell<Option<LuaValue>> = std::cell::RefCell::new(None);
    let e = engine.clone();
    let settings = library_function(lua, "settings", move |lua, _| {
        // (refused to code without the Plugin capability, a game script's: an edit run's code and the harness's at `--identity 4`
        // or `5` call it, as the command bar's code in a playing client does: settings.rs)
        if !e.plugin_code(lua) {
            return raise_plain("The current thread cannot call 'settings' (lacking capability Plugin)");
        }
        if let Some(existing) = global_settings.borrow().as_ref() {
            return Ok(values([existing.clone()]));
        }
        let made = match services::settings::global_settings(&e) {
            Some(id) => instance_value(lua, &e, id)?,
            None => stub_global.clone(),
        };
        *global_settings.borrow_mut() = Some(made.clone());
        Ok(values([made]))
    })?;
    shared.raw_set("settings", settings)?;
    // UserSettings(): the UserSettings object (its GetService gives UserGameSettings & co. at their
    // defaults: SavedQualityLevel Automatic, ...), made on the first call (an engine that made it at
    // start would number every later instance differently), else an inert stub without the class
    let stub_settings: LuaValue = make_stub.call("UserSettings")?;
    let user_settings: std::cell::RefCell<Option<LuaValue>> = std::cell::RefCell::new(None);
    let e = engine.clone();
    shared.raw_set(
        "UserSettings",
        named(lua, "UserSettings", Library, super::create_boxed_unit(lua, Box::new(move |lua| {
            if let Some(existing) = user_settings.borrow().as_ref() {
                return Ok(existing.clone());
            }
            let made = match services::user_settings(&e) {
                Some(id) => instance_value(lua, &e, id)?,
                None => stub_settings.clone(),
            };
            *user_settings.borrow_mut() = Some(made.clone());
            Ok(made)
        }))?)?,
    )?;
    let version = engine.reflection.version.clone();
    let version = if version.is_empty() { "0.0.0.0".to_string() } else { version };
    let version_fn = super::create_boxed_unit(lua, Box::new(move |lua| Ok(LuaValue::String(lua.create_string(&version)?))))?;
    shared.raw_set("version", named(lua, "version", Library, version_fn.clone())?)?;
    shared.raw_set("Version", named(lua, "Version", Library, version_fn)?)?;
    let e = engine.clone();
    let stats = super::create_boxed_unit(lua, Box::new(move |lua| {
        let game = e.world().game;
        let stats = services::get_service(&e, game, "Stats").map_err(flow_error)?;
        instance_value(lua, &e, stats)
    }))?;
    shared.raw_set("stats", named(lua, "stats", Library, stats.clone())?)?;
    shared.raw_set("Stats", named(lua, "Stats", Library, stats)?)?;
    shared.raw_set("shared", lua.create_table()?)?;
    // (refused to a game script as settings() is: a playing client and a server, tools/parity/probes/user_values.luau; by the caller's
    // Plugin capability, which the harness at `--identity 4` or `5` holds)
    let e = engine.clone();
    shared.raw_set("PluginManager", library_function(lua, "PluginManager", move |lua, _| {
        if !e.plugin_code(lua) {
            return raise_plain("The current thread cannot call 'PluginManager' (lacking capability Plugin)");
        }
        Ok(values([LuaValue::Nil]))
    })?)?;
    // DebuggerManager() is Studio's own: a playtest's client and server have it and refuse a game script (Studio 0.748, a solo playtest,
    // any arguments); a session without Studio's editor has none, at any script identity (Roblox 0.747 and 0.748, a client and a
    // server), nor has a run that answers as a live game (--studio false). A plugin's is not emulated.
    if engine.options.studio {
        let e = engine.clone();
        shared.raw_set("DebuggerManager", library_function(lua, "DebuggerManager", move |lua, _| {
            if !e.plugin_code(lua) {
                return raise_plain("The current thread cannot call 'DebuggerManager' (lacking capability Plugin)");
            }
            e.missing(lua, "Global", "DebuggerManager")?;
            Ok(values([LuaValue::Nil]))
        })?)?;
    }
    // printidentity(prefix?) prints the calling thread's identity after the prefix, "Current identity is" with no argument, and returns
    // nothing (measured: Roblox 0.747, a client's and a server's job at 4 and the game scripts it starts at 2; a Studio 0.748
    // playtest's local plugin at 5, in edit and play: tools/parity/probes/print_identity.luau). The prefix is the last argument as
    // C's lua_tostring reads it: a number its text, anything else but a string "(null)"; nothing raises. A plugin's call also prints
    // "Current asset id is -2" (a local plugin's), which r-engine prints for identity 5.
    let print: LuaFunction = exports.get("Print")?;
    let e = engine.clone();
    shared.raw_set(
        "printidentity",
        named(lua, "printidentity", Library, super::lua_fn(lua, move |lua, args: LuaMultiValue| {
            let identity = super::vms::thread_identity(lua, &e);
            let prefix = match args.into_iter().last() {
                None => "Current identity is".to_string(),
                Some(value) => match lua.coerce_string(value)? {
                    Some(text) => {
                        let bytes = text.as_bytes();
                        let end = bytes.iter().position(|&byte| byte == 0).unwrap_or(bytes.len());
                        String::from_utf8_lossy(&bytes[..end]).into_owned()
                    }
                    None => "(null)".to_string(),
                },
            };
            print.call::<()>(format!("{prefix} {identity}"))?;
            if identity == 5 {
                print.call::<()>("Current asset id is -2")?;
            }
            Ok(())
        })?)?,
    )?;
    let e = engine.clone();
    shared.raw_set("loadstring", library_function(lua, "loadstring", move |lua, args| super::loading::loadstring(lua, &e, args))?)?;
    let e = engine.clone();
    let debug: LuaTable = exports.get("Debug")?;
    debug.raw_set("loadmodule", library_function(lua, "loadmodule", move |lua, args| super::loading::loadmodule(lua, &e, args))?)?;
    let inert: LuaFunction = exports.get("InertLibrary")?;
    for name in ["PluginDrag", "CellId"] {
        shared.raw_set(name, inert.call::<LuaValue>(name)?)?;
    }

    // Datatypes: engine types, prelude proxies, then Lune-backed script libraries
    for name in ["Content", "DateTime", "FloatCurveKey", "Font", "InstanceHandle", "Random", "RotationCurveKey", "SharedTable", "TweenInfo", "User"] {
        let library = engine.lua.borrow().libraries.get(name).cloned().expect("library");
        shared.raw_set(name, library)?;
    }
    for name in [
        "OverlapParams", "RaycastParams", "CatalogSearchParams", "PathWaypoint", "Path2DControlPoint", "DockWidgetPluginGuiInfo", "SecurityCapabilities", "ValueCurveKey",
    ] {
        shared.raw_set(name, exports.get::<LuaValue>(name)?)?;
    }
    let script_library: LuaFunction = exports.get("ScriptLibrary")?;
    for name in [
        "Axes", "BrickColor", "CFrame", "Color3", "ColorSequence", "ColorSequenceKeypoint", "Faces", "NumberRange",
        "NumberSequence", "NumberSequenceKeypoint", "PhysicalProperties", "Ray", "Rect", "Region3", "Region3int16",
        "UDim", "UDim2", "Vector2", "Vector2int16", "Vector3", "Vector3int16",
    ] {
        shared.raw_set(name, script_library.call::<LuaValue>(name)?)?;
    }
    shared.raw_set("_G", lua.create_table()?)?;
    // require: one function every script reads through its environment, which finds the calling script (lua/builtins.rs)
    let (begin, run) = {
        let refs = engine.lua.borrow();
        (refs.require_begin.clone().expect("RequireBegin"), refs.require_run.clone().expect("RequireRun"))
    };
    shared.raw_set("require", super::builtins::require_function_for(lua, engine, begin, run)?)?;
    Ok(shared)
}

/// Engine.Call: runs `function` on a fresh scheduler thread (so it may yield) under xpcall and
/// flushes the deferred queue.
pub fn call(lua: &Lua, engine: &Rc<Engine>, function: LuaFunction, args: LuaMultiValue) -> LuaResult<Call> {
    call_then(lua, engine, function, args, || true)
}

/// [`call`], flushing the deferred queue after the first resumption only when `flush` says so (a
/// recording parked at its harness's checkpoint flushes when it goes on: record/run.rs).
pub fn call_then(lua: &Lua, engine: &Rc<Engine>, function: LuaFunction, args: LuaMultiValue, flush: impl FnOnce() -> bool) -> LuaResult<Call> {
    let body: LuaFunction = engine.prelude().exports.get("CallBody")?;
    let outcome = lua.create_table()?;
    let thread = lua.create_thread(body)?;
    // (the run starts: scripts that come to run from now on start, scripts.rs)
    crate::scripts::open(&mut engine.state.borrow_mut());
    let mut arguments = LuaMultiValue::from_iter([LuaValue::Table(outcome.clone()), LuaValue::Function(function)]);
    arguments.extend(args);
    scheduler::resume(lua, engine, &thread, arguments);
    if flush() {
        scheduler::flush_deferred(lua, engine)?;
    }
    Ok(Call { thread, outcome })
}

/// A pending or finished Engine.Call.
pub struct Call {
    pub thread: LuaThread,
    outcome: LuaTable,
}

pub enum CallOutcome {
    Finished(LuaMultiValue),
    Pending,
    Failed(String, Option<String>),
}

impl Call {
    /// How the call ended so far (Outcome()).
    pub fn outcome(&self) -> LuaResult<CallOutcome> {
        if let Some(results) = self.outcome.get::<Option<LuaTable>>("Results")? {
            let count: i64 = results.get("n")?;
            let mut values = LuaMultiValue::new();
            for index in 2..=count {
                values.push_back(results.get(index)?);
            }
            return Ok(CallOutcome::Finished(values));
        }
        if let Some(failure) = self.outcome.get::<Option<LuaTable>>("Failure")? {
            let message: String = self.outcome.get("Message")?;
            let trace: Option<String> = failure.get("Trace")?;
            return Ok(CallOutcome::Failed(message, trace));
        }
        Ok(CallOutcome::Pending)
    }

    /// (Tests) Runs the call to its end: while it waits (task.wait, an event's Wait) the engine steps frames, one at a time, until
    /// it finishes. Its error (with the trace) when it failed or was still waiting after [`FINISH_FRAMES`]: a test helper that
    /// returned at a script's first yield never ran what follows a wait, its asserts passing unchecked.
    #[cfg(test)]
    pub(crate) fn finish(&self, lua: &Lua, engine: &Rc<Engine>) -> Result<(), String> {
        let mut frames = 0;
        loop {
            match self.outcome().map_err(|error| error.to_string())? {
                CallOutcome::Finished(_) => return Ok(()),
                CallOutcome::Failed(message, trace) => return Err(format!("{message}\n{}", trace.unwrap_or_default())),
                CallOutcome::Pending if frames < FINISH_FRAMES => {
                    scheduler::step(lua, engine, None).map_err(|error| error.to_string())?;
                    frames += 1;
                }
                CallOutcome::Pending => return Err(format!("still waiting after {frames} frames")),
            }
        }
    }
}

/// (Tests) The frames [`Call::finish`] steps a waiting script through before it fails: a minute of 60 frames a second
#[cfg(test)]
pub(crate) const FINISH_FRAMES: u32 = 3600;

impl LuaRefs {
    /// The shared environment table (after `start`).
    pub fn shared_globals(&self) -> Option<LuaTable> {
        self.shared.clone()
    }
}

/// Unused marker to keep the lock helper referenced for types built lazily.
#[allow(dead_code)]
fn _lock(lua: &Lua, ud: &LuaAnyUserData) -> LuaResult<()> {
    lock_metatable(lua, ud)
}

pub fn studio_only(engine: &Engine, id: InstanceId) -> bool {
    engine.state.borrow().dom.at(id).has(flags::STUDIO_ONLY)
}

/// task.wait's call (ScheduleWait): the running thread registered with the scheduler, then its yield. `advance`: Context.Advance's
/// (scheduler.rs schedule_advance), the same wait.
fn schedule_wait(lua: &Lua, engine: &Rc<Engine>, args: Args, advance: bool) -> super::Ret {
    let thread = lua.current_thread();
    super::refuse_unyieldable(&thread, super::NOT_YIELDABLE)?;
    // (a thread that task.defer'd itself raises `Cannot call task.wait on a thread that is already 'deferred' in the
    // task library`, without a position: measured in a 0.747 playing client and a server, task_states.luau)
    let refused = engine.state.borrow().sched.task_state(&thread);
    if let Some(state) = refused {
        charge_refused(engine);
        return raise_plain(format!("Cannot call task.wait on a thread that is already '{state}' in the task library"));
    }
    let delay = match task_seconds(lua, engine, args.get(0), "wait") {
        Err(Flow::Error(error)) => return super::raise_at_caller(error.message),
        seconds => seconds?.unwrap_or(0.0),
    };
    refs::admit(engine, Hold::Wait, "task.wait")?;
    let mut state = engine.state.borrow_mut();
    // (task.spawn / defer / delay of it raise until the wait is over: to_thread)
    state.sched.set_task_state(&thread, "waiting");
    if advance {
        state.sched.schedule_advance(delay, thread);
    } else {
        state.sched.schedule_call(TimerKind::Wait, delay, thread, Vec::new());
    }
    Err(Flow::Yield)
}

/// Context.Advance(Seconds) (record/run.rs): task.wait(Seconds) for the thread `own` says is the harness's. It is one C function
/// named as task.wait is, so what the wait shows a script is task.wait's. The run skips the frames of the wait that would do nothing
/// (scheduler.rs skip_idle). Any other thread's call raises at its line.
pub(crate) fn advance(lua: &Lua, engine: &Rc<Engine>, own: impl Fn(&Lua) -> bool + 'static) -> LuaResult<LuaFunction> {
    let body = primitive(lua, engine, move |lua, engine, args| {
        if !own(lua) {
            return super::encode(lua, super::raise_at_caller("Context.Advance: only the harness's thread may call it"));
        }
        super::encode(lua, schedule_wait(lua, engine, Args::new(args), true))
    })?;
    cfunction::over_rust(lua, "wait", cfunction::Kind::Library, body)
}

/// R.WaitFrameStart for the engine's own Luau (server.luau's character load, on the stubs' R: lua/stubs.rs): the running thread
/// parked until the next frame's start (scheduler.rs schedule_frame_start), one C function as task.wait is (its call protocol's
/// yield is cfunction.rs's to make)
pub(crate) fn wait_frame_start(lua: &Lua, engine: &Rc<Engine>) -> LuaResult<LuaFunction> {
    let body = primitive(lua, engine, |lua, engine, _args| {
        super::encode(lua, (|| {
            let thread = lua.current_thread();
            super::refuse_unyieldable(&thread, super::NOT_YIELDABLE)?;
            refs::admit(engine, Hold::Wait, "wait")?;
            engine.state.borrow_mut().sched.schedule_frame_start(thread);
            Err(Flow::Yield)
        })())
    })?;
    cfunction::over_rust(lua, "wait", cfunction::Kind::Library, body)
}

#[cfg(test)]
mod tests {
    use crate::{Emulator, Engine, Options, RunContext, mount::ProjectSpec};

    #[test]
    fn engine_boot_locks_string_metatable_and_runs_client_server_and_native() {
        let probe = r#"
            assert(getmetatable("") == "The metatable is locked", "string metatable must be locked")
            local ok = pcall(function() setmetatable("", {}) end)
            assert(not ok, "setmetatable on string must fail")
            local v = Vector3.new(3, 4, 12)
            assert(v.Magnitude == 13 and typeof(v) == "Vector3")
            local function hot(n) return n * 3 + 1 end
            local sum = 0
            for i = 1, 25 do sum += hot(i) end
            assert(sum == 1000)
            print("ok", game:GetService("RunService"):IsServer())
        "#;
        for (server, native) in [(false, false), (true, false), (false, true)] {
            let options = Options {
                mode: "play".into(),
                run_context: if server { RunContext::Server } else { RunContext::Client },
                local_player: !server,
                native,
                ..Options::default()
            };
            let emulator = Emulator::start(Engine::new(options).unwrap(), &ProjectSpec::default()).unwrap();
            emulator.run("BootCheck", probe).unwrap();
            emulator.run_until(0.05).unwrap();
            let output = emulator.output();
            let errors: Vec<_> = output.iter().filter(|line| line.kind == "error").map(|line| &line.message).collect();
            assert!(errors.is_empty(), "errors for server={server} native={native}: {errors:?}");
            let expected = if server { "ok true" } else { "ok false" };
            assert!(
                output.iter().any(|line| line.message == expected),
                "missing `{expected}` for server={server} native={native}: {output:?}"
            );
        }
    }

    #[cfg(feature = "jit")]
    #[test]
    fn engine_luau_tiers_up_natively_in_default_and_native_modes_without_jitting_interpreted_user_modules() {
        if unsafe { mlua::ffi::luau_codegen_supported() } == 0 {
            return;
        }
        let workload = r#"
            local a = Vector3.new(1, 2, 3)
            local b = Vector3.new(4, 5, 6)
            local acc = 0
            local function step(i)
                local c = Color3.fromRGB(i % 255, 100, 200)
                local u = UDim2.new(0.5, i, 0.25, -i)
                local eq = a:FuzzyEq(b, 0.01)
                local ang = a:Angle(b)
                return ang + c.R + u.X.Offset + (if eq then 1 else 0)
            end
            for i = 1, 2000 do
                acc += step(i)
            end
            print("done", math.floor(acc))
        "#;
        let run_case = |native: bool, interpret_modules: bool, interpret_all: bool, via_module: bool| -> (u64, u64) {
            let options = Options {
                mode: "play".into(),
                run_context: RunContext::Client,
                native,
                ..Options::default()
            };
            let engine = Engine::new(options).unwrap();
            if interpret_all {
                crate::lua::modules::interpret_all_from_start(&engine);
            } else if interpret_modules {
                crate::lua::modules::interpret_modules(&engine);
            }
            let emulator = Emulator::start(engine, &ProjectSpec::default()).unwrap();
            // Enable VM instruction counters even in --native mode so interpreted engine Luau is
            // observable (otherwise --native turns work counting off and host_instructions is always 0).
            crate::cost::set_work_counting(&emulator.lua, true);
            let read_counts = || -> (u64, u64) {
                unsafe {
                    let mut out = (0u64, 0u64);
                    emulator
                        .lua
                        .exec_raw::<()>((), |state| {
                            let c = &*crate::cost::lua_workcounters(state);
                            out = (crate::cost::host_instructions(c), c.ops.iter().sum::<u64>());
                        })
                        .unwrap();
                    out
                }
            };
            let before = read_counts();
            if via_module {
                let script = {
                    let mut state = emulator.engine.state.borrow_mut();
                    let class = emulator.engine.reflection.class_id("ModuleScript").unwrap();
                    let id = crate::instance::create_named(&mut state, &emulator.engine.reflection, class, "LongMod");
                    state.dom.at_mut(id).set_source(Some(std::rc::Rc::from(workload.as_bytes())));
                    id
                };
                let func = crate::lua::modules::compile(&emulator.lua, &emulator.engine, script, workload.as_bytes()).unwrap();
                crate::lua::globals::call(&emulator.lua, &emulator.engine, func, mlua::MultiValue::new()).unwrap();
            } else {
                emulator.run("LongEngineCheck", workload).unwrap();
            }
            emulator.run_until(0.05).unwrap();
            let errors: Vec<_> = emulator.output().into_iter().filter(|l| l.kind == "error").collect();
            assert!(errors.is_empty(), "errors for native={native} interp_mod={interpret_modules} interp_all={interpret_all}: {errors:?}");
            let after = read_counts();
            (after.0.saturating_sub(before.0), after.1.saturating_sub(before.1))
        };

        // 1) Default mode with interpret_modules (r-engine run / r-engine record): hot engine Luau compiles
        //    after 16 calls (bounded host instructions), while a module loaded through modules::compile
        //    stays interpreted for the work clock.
        let (default_host, default_mod_user) = run_case(false, true, false, true);
        assert!(
            default_host < 20_000,
            "default mode must tier-compile hot engine Luau (got {default_host} host instructions)"
        );
        assert!(
            default_mod_user > 20_000,
            "default mode with interpret_modules must keep module script interpreted (got {default_mod_user} user instructions)"
        );

        // 2) Default mode direct chunk load (Emulator::run without interpret_all): lua.enable_jit(true)
        //    was restored after boot so direct chunks compile natively (fails if restore is removed).
        let (direct_host, direct_user) = run_case(false, false, false, false);
        assert!(
            direct_host < 20_000,
            "default mode direct run must tier-compile hot engine Luau (got {direct_host} host instructions)"
        );
        assert_eq!(
            direct_user, 0,
            "default mode direct chunk must compile natively when JIT is restored after boot (got {direct_user} interpreted user instructions)"
        );

        // 3) --native mode: hot engine Luau compiles after 16 calls (bounded host instructions).
        let (native_host, _native_user) = run_case(true, false, false, true);
        assert!(
            native_host < 20_000,
            "--native mode must tier-compile hot engine Luau (got {native_host} host instructions)"
        );

        // 4) interpret_all_from_start (r-interface / loopback client): engine Luau stays interpreted.
        let (all_host, _all_user) = run_case(false, false, true, true);
        assert!(
            all_host > 100_000,
            "interpret_all_from_start must keep engine Luau interpreted (got {all_host} host instructions)"
        );
    }

    #[cfg(feature = "jit")]
    #[test]
    fn late_engine_chunks_arm_for_tiered_jit_without_eager_codegen_and_restore_post_boot_mode() {
        if unsafe { mlua::ffi::luau_codegen_supported() } == 0 {
            return;
        }
        static LATE_PROBE: &str = "return function(n) local s = 0 for i = 1, n do s += i end return s end";
        let options = Options { mode: "play".into(), run_context: RunContext::Client, ..Options::default() };
        let engine = Engine::new(options).unwrap();
        let emulator = Emulator::start(engine, &ProjectSpec::default()).unwrap();
        crate::cost::set_work_counting(&emulator.lua, true);
        let read_host = || -> u64 {
            unsafe {
                let mut out = 0u64;
                emulator
                    .lua
                    .exec_raw::<()>((), |state| {
                        let c = &*crate::cost::lua_workcounters(state);
                        out = crate::cost::host_instructions(c);
                    })
                    .unwrap();
                out
            }
        };
        let chunk = crate::lua::modules::load_tiny_engine_luau(&emulator.lua, &emulator.engine, LATE_PROBE, "=r-engine.lateprobe", None).unwrap();
        let func: mlua::Function = crate::cost::engine_luau(&emulator.lua, chunk).unwrap().call(()).unwrap();
        // First call must run interpreted (not eagerly JIT-compiled), counting host instructions
        let b1 = read_host();
        assert_eq!(func.call::<i64>(100).unwrap(), 5050);
        let first_call = read_host().saturating_sub(b1);
        assert!(first_call > 50, "late engine chunk must start interpreted before tiering (got {first_call} host instructions)");
        // Warm up past the 16-call tier threshold; hot calls must run natively (0 host instructions)
        for _ in 0..20 {
            assert_eq!(func.call::<i64>(10).unwrap(), 55);
        }
        let b2 = read_host();
        assert_eq!(func.call::<i64>(500).unwrap(), 125250);
        let hot_call = read_host().saturating_sub(b2);
        assert_eq!(hot_call, 0, "hot late engine chunk must tier-compile natively (got {hot_call} host instructions)");
        // Post-boot JIT mode must be restored so direct user chunks still compile eagerly
        let direct: mlua::Function = emulator.lua.load("local s = 0 for i = 1, 500 do s += i end return s").into_function().unwrap();
        let read_user = || -> u64 {
            unsafe {
                let mut out = 0u64;
                emulator
                    .lua
                    .exec_raw::<()>((), |state| {
                        let c = &*crate::cost::lua_workcounters(state);
                        out = c.ops.iter().sum::<u64>();
                    })
                    .unwrap();
                out
            }
        };
        let u0 = read_user();
        assert_eq!(direct.call::<i64>(()).unwrap(), 125250);
        assert_eq!(read_user().saturating_sub(u0), 0, "direct chunk after late engine load must still compile eagerly");
    }

    #[cfg(feature = "jit")]
    #[test]
    fn work_clocked_tiered_jit_and_osr_match_interpreter_counters_and_fp_bits() {
        if unsafe { mlua::ffi::luau_codegen_supported() } == 0 {
            return;
        }
        // Synthetic workload covering:
        // - hot function calls (> 16 calls, triggering call-entry work-clocked compilation)
        // - a single-call long loop (> 64 iterations, triggering loop-backedge OSR)
        // - table reads/writes (cold tables, GETTABLEKS/SETTABLEKS), closures/protos, C calls,
        //   pcall (LOP_FASTPCALL), userdata arithmetic/equality (CFrame), Vector3 .Magnitude/.Unit/:Dot/:Lerp
        // - IEEE-754 a * b + c (zero-FMA3: (1 + 2^-27)^2 - 1 rounds differently under FMA3)
        // - field reads and writes on userdata-typed parameters (the lobby's CameraInput: a work-clocked compile left a
        //   tag load unused there, which Luau's IR checks reject)
        let workload = r#"
            local eps = 2 ^ -27
            local a_fp = 1 + eps
            local b_fp = 1 + eps
            local c_fp = -1 - 2 * eps

            local function hot_step(i, tbl, cf_a, cf_b)
                local v1 = Vector3.new(i * 0.25, 1.5, -0.5)
                local v2 = Vector3.new(0.5, i * 0.125, 2.0)
                local m = v1.Magnitude
                local u = v1.Unit
                local d = u:Dot(v2)
                local lv = v1:Lerp(v2, 0.375)
                local cf_c = cf_a * cf_b
                local same = (cf_a == cf_b)
                tbl.sum = tbl.sum + d + m + lv.X + cf_c.Position.X + (if same then 1 else 0)
                local fma_probe = a_fp * b_fp + c_fp
                local ok, res = pcall(function(x)
                    return math.abs(x) + #tostring(i)
                end, fma_probe)
                return (if ok then res else 0) + fma_probe
            end

            -- 1) Hot calls past the 16-call tier threshold
            local state = { sum = 0, label = "ok" }
            local cf1 = CFrame.new(1, 2, 3)
            local cf2 = CFrame.new(4, 5, 6)
            local acc = 0
            for i = 1, 24 do
                acc += hot_step(i, state, cf1, cf2)
            end

            -- 2) Single-call long loop past the 64-iteration loop-backedge OSR threshold
            local osr_acc = 0
            local osr_tbl = { x = 1.25, y = 2.5 }
            for i = 1, 200 do
                local t = (i % 7) * 0.125
                local p = a_fp * b_fp + c_fp
                osr_tbl.x = osr_tbl.x + p + t
                local v = Vector3.new(t, 1.0, 2.0)
                local mag = v.Magnitude
                local ok, val = pcall(function(k)
                    return k * 0.5
                end, mag)
                osr_acc += (if ok then val else 0) + osr_tbl.x + p
            end

            -- 3) Hot functions with userdata-typed parameters: the loader makes their field read and write speculative
            -- userdata ops, which the first interpreted call patches back to table ops before the functions compile. (They
            -- and part 4's function are called through `calls`: called directly, the compiler would inline them.)
            local calls = {}
            local function typed_read(v: Vector2): number
                return v.Y * 2 + v.X
            end
            local function typed_write(p: Instance, i: number)
                p.Name = "n" .. i
                -- A work-clocked NAMECALL must leave CALL to charge its own instruction, even on a typed receiver.
                assert(p:IsA("Folder"))
            end
            calls.typed_read, calls.typed_write = typed_read, typed_write
            local folder = Instance.new("Folder")
            local typed_acc = 0
            for i = 1, 24 do
                typed_acc += calls.typed_read(Vector2.new(i, -i))
                calls.typed_write(folder, i)
            end

            -- 4) A float32 subnormal through float32 -> number -> float32: the engine's float mode flushes it to zero, so
            -- the round trip writes 0 (buffer.writef32 of a readf32, and vector.create of readf32s: the reference
            -- readvectorf32x3 the buffer_vector_f32 parity probe runs where the engine has none)
            local special = buffer.create(8)
            buffer.writeu32(special, 0, 0x00000001)
            local function float_round_trip(b: buffer): number
                buffer.writef32(b, 4, buffer.readf32(b, 0))
                local v = vector.create(buffer.readf32(b, 0), 0, 0)
                return buffer.readu32(b, 4) + (if v.X == 0 then 0 else 2)
            end
            calls.float_round_trip = float_round_trip
            local float_acc = 0
            for _ = 1, 24 do
                float_acc += calls.float_round_trip(special)
            end

            return acc + osr_acc + state.sum + typed_acc + #folder.Name, hot_step, typed_read, typed_write, float_round_trip,
                float_acc
        "#;

        #[derive(Debug, PartialEq, Eq)]
        struct Snapshot {
            result_bits: u64,
            round_trip_bits: u64,
            luau_cost_bits: u64,
            ops: Vec<u64>,
            nativeops: Vec<u64>,
            lib_hostops: Vec<u64>,
            ccalls: u64,
            tmcalls: u64,
            hostcalls: u64,
            hostnanos: i64,
            slowimports: u64,
            vectormagnitudes: u64,
            vectorunits: u64,
            vectormethods: u64,
            coldtables: u64,
            coldclosures: u64,
            coldprotos: u64,
            coldcode: u64,
        }

        // How the VM runs its modules: interpreted alone, interpret_modules (the work-clocked JIT), or interpret_all with
        // modules::jit_scripts (the JIT for script functions in a VM that interprets everything else)
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Vm {
            Interpreter,
            Modules,
            AllButScripts,
        }
        // Whether `function` runs native code (patches/luau/37-work-clocked-codegen.patch luau_codegen_is_native), read
        // after the counters
        fn is_native(lua: &mlua::Lua, function: &mlua::Function) -> bool {
            unsafe extern "C" {
                fn luau_codegen_is_native(state: *mut mlua::ffi::lua_State, idx: std::ffi::c_int) -> std::ffi::c_int;
            }
            let mut native = false;
            // SAFETY: the function is the one argument exec_raw pushed, on top of the stack
            unsafe { lua.exec_raw::<()>(function.clone(), |state| native = luau_codegen_is_native(state, -1) != 0).unwrap() };
            native
        }
        let run_mode = |vm: Vm| -> (Snapshot, [bool; 5]) {
            let options = Options {
                mode: "play".into(),
                run_context: RunContext::Client,
                native: false,
                ..Options::default()
            };
            let engine = Engine::new(options).unwrap();
            match vm {
                Vm::Interpreter => crate::lua::modules::interpret_all_from_start(&engine),
                Vm::Modules => crate::lua::modules::interpret_modules(&engine),
                Vm::AllButScripts => {
                    crate::lua::modules::interpret_all_from_start(&engine);
                    crate::lua::modules::jit_scripts(&engine);
                }
            }
            let emulator = Emulator::start(engine, &ProjectSpec::default()).unwrap();
            let script = {
                let mut state = emulator.engine.state.borrow_mut();
                let class = emulator.engine.reflection.class_id("ModuleScript").unwrap();
                let id = crate::instance::create_named(&mut state, &emulator.engine.reflection, class, "WorkClockParityMod");
                state.dom.at_mut(id).set_source(Some(std::rc::Rc::from(workload.as_bytes())));
                id
            };
            let func = crate::lua::modules::compile(&emulator.lua, &emulator.engine, script, workload.as_bytes()).unwrap();
            crate::cost::set_work_counting(&emulator.lua, true);
            crate::scheduler::start_cold_tracking(&emulator.lua, &emulator.engine);
            let before = unsafe {
                let mut snap = None;
                emulator
                    .lua
                    .exec_raw::<()>((), |state| {
                        let c = &*crate::cost::lua_workcounters(state);
                        snap = Some((
                            c.ops.to_vec(),
                            c.nativeops.to_vec(),
                            c.hostops[230..256].to_vec(),
                            c.ccalls,
                            c.tmcalls,
                            c.hostcalls,
                            c.hostnanos,
                            c.slowimports,
                            c.vectormagnitudes,
                            c.vectorunits,
                            c.vectormethods,
                            c.coldtables,
                            c.coldclosures,
                            c.coldprotos,
                            c.coldcode,
                            crate::cost::luau(c),
                        ));
                    })
                    .unwrap();
                snap.unwrap()
            };
            let chunk = func.clone();
            let call = crate::lua::globals::call(&emulator.lua, &emulator.engine, func, mlua::MultiValue::new()).unwrap();
            let (res, functions, round_trips): (f64, [mlua::Function; 4], f64) = match call.outcome().unwrap() {
                crate::lua::globals::CallOutcome::Finished(vals) => {
                    let mut vals = vals.into_iter();
                    // (mlua returns an integral number as Value::Integer, which as_number refuses: float_acc is 0 when
                    // the round trip flushes)
                    let number = |v: Option<mlua::Value>| match v {
                        Some(mlua::Value::Number(n)) => Some(n),
                        Some(mlua::Value::Integer(i)) => Some(i as f64),
                        _ => None,
                    };
                    let res = number(vals.next()).expect("workload must return a number");
                    let functions = ["hot_step", "typed_read", "typed_write", "float_round_trip"].map(|name| {
                        let function = vals.next().and_then(|v| v.as_function().cloned());
                        function.unwrap_or_else(|| panic!("workload must return {name}"))
                    });
                    let round_trips = number(vals.next()).expect("workload must return float_acc");
                    (res, functions, round_trips)
                }
                other => panic!("expected Finished outcome for {vm:?}, got {}", match other {
                    crate::lua::globals::CallOutcome::Pending => "Pending".to_string(),
                    crate::lua::globals::CallOutcome::Failed(msg, _) => format!("Failed({msg})"),
                    crate::lua::globals::CallOutcome::Finished(_) => unreachable!(),
                }),
            };
            let errors: Vec<_> = emulator.output().into_iter().filter(|l| l.kind == "error").collect();
            assert!(errors.is_empty(), "errors for {vm:?}: {errors:?}");
            unsafe {
                let mut out = None;
                emulator
                    .lua
                    .exec_raw::<()>((), |state| {
                        let c = &*crate::cost::lua_workcounters(state);
                        out = Some(Snapshot {
                            result_bits: res.to_bits(),
                            round_trip_bits: round_trips.to_bits(),
                            luau_cost_bits: (crate::cost::luau(c) - before.15).to_bits(),
                            ops: c.ops.iter().zip(&before.0).map(|(a, b)| a - b).collect(),
                            nativeops: c.nativeops.iter().zip(&before.1).map(|(a, b)| a - b).collect(),
                            lib_hostops: c.hostops[230..256].iter().zip(&before.2).map(|(a, b)| a - b).collect(),
                            ccalls: c.ccalls - before.3,
                            tmcalls: c.tmcalls - before.4,
                            hostcalls: c.hostcalls - before.5,
                            hostnanos: c.hostnanos - before.6,
                            slowimports: c.slowimports - before.7,
                            vectormagnitudes: c.vectormagnitudes - before.8,
                            vectorunits: c.vectorunits - before.9,
                            vectormethods: c.vectormethods - before.10,
                            coldtables: c.coldtables - before.11,
                            coldclosures: c.coldclosures - before.12,
                            coldprotos: c.coldprotos - before.13,
                            coldcode: c.coldcode - before.14,
                        });
                    })
                    .unwrap();
                let [hot_step, typed_read, typed_write, float_round_trip] = &functions;
                let native = [hot_step, &chunk, typed_read, typed_write, float_round_trip].map(|f| is_native(&emulator.lua, f));
                (out.unwrap(), native)
            }
        };

        let (interp, interp_native) = run_mode(Vm::Interpreter);
        assert!(interp.ops.iter().sum::<u64>() > 3_000, "expected substantial script instruction count");
        assert!(interp.coldcode > 20, "expected cold code tracking to be active");
        assert_eq!(interp_native, [false; 5], "an interpreting VM compiles nothing");
        assert_eq!(interp.round_trip_bits, 0f64.to_bits(), "the float mode flushes the float32 subnormal in the round trip");
        for vm in [Vm::Modules, Vm::AllButScripts] {
            let (jit, native) = run_mode(vm);
            // hot_step and the typed functions past their 16 calls, the chunk's 200-turn loop past 64 backedges (OSR)
            assert_eq!(native, [true; 5], "{vm:?}: the hot functions and the looping chunk run native code");
            assert_eq!(jit.result_bits, interp.result_bits, "{vm:?}: FP result bits must match (zero FMA3 divergence)");
            assert_eq!(jit, interp, "{vm:?}: work-clocked tiered JIT + OSR must match pure interpreter on every work and cold counter");
        }
    }
}
