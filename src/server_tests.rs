//! The server run context (`--run-context server`, lua/server.luau) through the script API: RunService's
//! answers and no local player, the in-memory DataStoreService, MemoryStoreService and MessagingService,
//! Player:Kick and the server side of remotes; EncodingService, and a client that keeps its stubs.

use std::rc::Rc;

use mlua::prelude::*;

use super::{
    Engine, Options, RunContext,
    lua::{self as engine_lua, globals::CallOutcome},
    scheduler,
};

#[inline(never)]
fn start(run_context: RunContext) -> (Lua, Rc<Engine>) {
    let options = match run_context {
        RunContext::Server => Options { mode: "play".into(), run_context, local_player: false, ..Options::default() },
        RunContext::Client | RunContext::Loopback => Options { mode: "play".into(), ..Options::default() },
        RunContext::Edit => Options { run_context, ..Options::default() },
    };
    let engine = Engine::new(options).expect("engine");
    let lua = Lua::new();
    engine_lua::start(&lua, &engine).expect("start");
    (lua, engine)
}

/// Runs `source` as a script of a fresh engine, then its clock to `until`: the output lines ("kind: message"),
/// none of which may be an error.
#[inline(never)]
fn run(run_context: RunContext, source: &str, until: f64) -> Vec<String> {
    let (lua, engine) = start(run_context);
    run_in(&lua, &engine, source, until)
}

#[inline(never)]
fn run_in(lua: &Lua, engine: &Rc<Engine>, source: &str, until: f64) -> Vec<String> {
    run_with(lua, engine, source, until, &[])
}

/// [`run_in`] with `globals` set in the script's environment.
#[inline(never)]
fn run_with(lua: &Lua, engine: &Rc<Engine>, source: &str, until: f64, globals: &[(&str, LuaValue)]) -> Vec<String> {
    let lines = run_lines(lua, engine, source, until, globals);
    let errors: Vec<&String> = lines.iter().filter(|line| line.starts_with("error")).collect();
    assert!(errors.is_empty(), "{errors:?}");
    lines
}

/// [`run_with`], errors in the output allowed.
#[inline(never)]
fn run_lines(lua: &Lua, engine: &Rc<Engine>, source: &str, until: f64, globals: &[(&str, LuaValue)]) -> Vec<String> {
    let script = {
        let mut state = engine.state.borrow_mut();
        let class = engine.reflection.class_id("ModuleScript").unwrap();
        super::instance::create_named(&mut state, &engine.reflection, class, "Test")
    };
    let env = engine_lua::modules::environment(lua, engine, script).expect("environment");
    // (a test script lets its players in as a harness does: Context.Join, record/run.rs)
    env.set("Context", crate::record::run::players_context(lua, engine)).expect("Context");
    for (name, value) in globals {
        env.set(*name, value.clone()).expect("global");
    }
    let function = lua.load(source).set_name("=Test").set_environment(env).into_function().expect("compile");
    let call = engine_lua::globals::call(lua, engine, function, LuaMultiValue::new()).expect("call");
    if let CallOutcome::Failed(message, _) = call.outcome().unwrap() {
        panic!("test script failed: {message}");
    }
    let now = engine.state.borrow().sched.now;
    scheduler::run_until(lua, engine, now + until).unwrap();
    // (then to the script's end: what follows a wait past `until` is checked too)
    if let Err(message) = call.finish(lua, engine) {
        panic!("test script failed: {message}");
    }
    engine.state.borrow().output.entries.iter().map(|e| format!("{}: {}", e.kind, e.message)).collect()
}

#[inline(never)]
fn has(lines: &[String], wanted: &str) -> bool {
    lines.iter().any(|line| line == wanted)
}

/// A printed line `label` then an error ending in `message` (after the script position, when it has one).
#[inline(never)]
fn has_error(lines: &[String], label: &str, message: &str) -> bool {
    let start = format!("print: {label} ");
    lines.iter().any(|line| line.starts_with(&start) && line.ends_with(message))
}

/// A server has no typesetting (measured on a Studio 0.747 server, tools/parity/probes/text_bounds.luau): GetTextSize answers (0, 0)
/// whatever it is asked, and GetTextBoundsAsync raises once its argument is a GetTextBoundsParams. r-engine measured text there as a client.
#[test]
fn a_server_measures_no_text() {
    let lines = run(
        RunContext::Server,
        r#"
        local TextService = game:GetService("TextService")
        print("size", TextService:GetTextSize("Hello world", 20, Enum.Font.SourceSans, Vector2.new(1e5, 1e5)))
        print("bounds", pcall(TextService.GetTextBoundsAsync, TextService, Instance.new("GetTextBoundsParams")))
        print("nil", pcall(TextService.GetTextBoundsAsync, TextService, nil))
        "#,
        0.1,
    );
    assert!(has(&lines, "print: size 0, 0"), "{lines:?}");
    assert!(has(&lines, "print: bounds false Typesetting is not enabled in this DataModel"), "{lines:?}");
    assert!(has(&lines, "print: nil false Argument 1 missing or nil"), "{lines:?}");
}

#[test]
fn a_server_has_no_local_player_and_renders_nothing() {
    let lines = run(
        RunContext::Server,
        r#"
        local RunService = game:GetService("RunService")
        local Players = game:GetService("Players")
        assert(RunService:IsServer() and not RunService:IsClient() and RunService:IsStudio() and RunService:IsRunning())
        assert(not RunService:IsRunMode())
        -- (measured on a Studio 0.744 server, tools/parity/probes/run_service_sides.luau: a game script may not call IsEdit
        -- nor connect to RenderStepped; PreRender and BindToRenderStep are taken and never run)
        print("is-edit", pcall(RunService.IsEdit, RunService))
        print("render-stepped", pcall(function() RunService.RenderStepped:Connect(function() end) end))
        assert(Players.LocalPlayer == nil and #Players:GetPlayers() == 0)
        local Rendered, Bound, Beats = 0, 0, 0
        RunService.PreRender:Connect(function() Rendered += 1 end)
        RunService:BindToRenderStep("Test", 1, function() Bound += 1 end)
        RunService.Heartbeat:Connect(function() Beats += 1 end)
        Players.PlayerAdded:Connect(function(Player)
            print("added", Player.Name, Player.UserId)
            local Names = {}
            for _, Child in Player:GetChildren() do
                table.insert(Names, Child.ClassName)
            end
            table.sort(Names)
            print("containers", table.concat(Names, ","))
            -- (measured, Studio 0.747 server: PlayerGui is locked by class, the Backpack not at all)
            print("locks", select(2, pcall(function() Player.PlayerGui.Parent = Player end)), pcall(function() Player.Backpack.Parent = Player end))
        end)
        Players.PlayerRemoving:Connect(function(Player) print("removing", Player.Name) end)
        local Player = Context.Join({ identity = { name = "Fake", userId = 7 } })
        task.wait(0.1)
        print("frames", Rendered, Bound, Beats > 3, #Players:GetPlayers())
        Player:Kick("bye")
        print("kicked", Player.Parent == Players)
        task.wait(1.1)
        print("left", Player.Parent)
        "#,
        0.5,
    );
    for wanted in [
        "print: is-edit false The current thread cannot call 'IsEdit' (lacking capability PluginOrOpenCloud)",
        "print: render-stepped false RenderStepped event can only be used from local scripts",
        "print: added Fake 7",
        "print: containers Backpack,PlayerGui,StarterGear",
        "print: locks Cannot change Parent of type PlayerGui true",
        "print: frames 0 0 true 1",
        "print: kicked true",
        "print: removing Fake",
        "print: left nil",
    ] {
        assert!(has(&lines, wanted), "{wanted}: {lines:?}");
    }
}

#[test]
fn data_stores_keep_copies_versions_and_metadata() {
    let (lua, engine) = start(RunContext::Server);
    let lines = run_in(
        &lua,
        &engine,
        r#"
        local DataStoreService = game:GetService("DataStoreService")
        local Store = DataStoreService:GetDataStore("Profiles")
        assert(DataStoreService:GetDataStore("Profiles") == Store and Store.Name == "Profiles" and Store:IsA("GlobalDataStore"))
        assert(DataStoreService:GetRequestBudgetForRequestType(Enum.DataStoreRequestType.UpdateAsync) == 60)
        local Before = time()
        local Value = { Coins = 5, Items = { "a", "b" }, Blob = buffer.fromstring("zz") }
        local Options = Instance.new("DataStoreSetOptions")
        Options:SetMetadata({ Tag = "x" })
        local Version = Store:SetAsync("1", Value, { 1 }, Options)
        assert(time() > Before, "SetAsync yields a frame")
        Value.Coins = 6
        local Read, Info = Store:GetAsync("1")
        assert(Read.Coins == 5 and Read.Items[2] == "b" and buffer.tostring(Read.Blob) == "zz", "a copy of what was written")
        assert(Info:IsA("DataStoreKeyInfo") and Info.Version == Version and Info:GetMetadata().Tag == "x" and Info:GetUserIds()[1] == 1)
        local Updated, UpdatedInfo = Store:UpdateAsync("1", function(Old, OldInfo)
            assert(OldInfo.Version == Version)
            Old.Coins += 10
            return Old, { 2 }, { Tag = "y" }
        end)
        assert(Updated.Coins == 15 and UpdatedInfo.Version ~= Version and UpdatedInfo:GetUserIds()[1] == 2)
        assert(UpdatedInfo.CreatedTime == Info.CreatedTime and UpdatedInfo:GetMetadata().Tag == "y")
        assert(Store:UpdateAsync("1", function() return nil end) == nil and Store:GetAsync("1").Coins == 15, "a nil transform cancels")
        assert(Store:GetVersionAsync("1", Version).Coins == 5)
        print("increment", Store:IncrementAsync("n", 3), Store:IncrementAsync("n"))
        local Removed = Store:RemoveAsync("1")
        assert(Removed.Coins == 15 and Store:GetAsync("1") == nil)
        local Versions = Store:ListVersionsAsync("1"):GetCurrentPage()
        print("versions", #Versions, Versions[1].IsDeleted, Versions[3].IsDeleted)
        local Keys = Store:ListKeysAsync("", 0, "", true):GetCurrentPage()
        print("keys", #Keys, Keys[1].KeyName)
        for _, Bad in {
            function() Store:GetAsync("") end,
            function() Store:GetAsync(string.rep("k", 51)) end,
            function() Store:SetAsync("f", print) end,
            function() Store:SetAsync("t", { 1, x = 2 }) end,
            function() Store:SetAsync("big", string.rep("x", 4194304)) end,
            function() Store:UpdateAsync("y", function() task.wait() return 1 end) end,
        } do
            print("error", (select(2, pcall(Bad))))
        end
        "#,
        1.0,
    );
    for wanted in ["print: increment 3 4", "print: versions 3 false true", "print: keys 1 n"] {
        assert!(has(&lines, wanted), "{wanted}: {lines:?}");
    }
    for wanted in [
        "Test:33: 101: Key name can't be empty.",
        "Test:34: 102: Key name exceeds the 50 character limit.",
        "Test:35: 104: Cannot store function in data store. Data stores can only accept valid UTF-8 characters.",
        "Test:36: 104: Cannot store Array in data store. Data stores can only accept valid UTF-8 characters.",
        "Test:37: 105: Serialized value exceeds 4MB limit.",
        "UpdateAsync: the transform function cannot yield",
    ] {
        assert!(has(&lines, &format!("print: error {wanted}")), "{wanted}: {lines:?}");
    }
    // another run's stores start empty
    let other = run(RunContext::Server, r#"print("other", game:GetService("DataStoreService"):GetDataStore("Profiles"):GetAsync("n"))"#, 0.1);
    assert!(has(&other, "print: other nil"), "{other:?}");
}

/// Data stores, memory stores and MessagingService convert a value as an event copies a table (lua/bindable.rs): a table
/// that would sit above the Lua stack's slot 300 raises "Max lua stack size reached" and a table inside itself "tables
/// cannot be cyclic", without a position and before anything that cannot be stored, wherever it is. The outermost table
/// sits at 1 for SetAsync and AddAsync, 6 for an UpdateAsync transform's result, 4 for PublishAsync (measured in a 0.747
/// playing server, tools/parity/probes/table_depth.luau); 100,000 levels raise the same error. A message's size counts
/// its JSON's separators, one fewer than its entries.
#[test]
fn stores_refuse_tables_nested_past_the_lua_stack() {
    let lines = run(
        RunContext::Server,
        r#"
        local function Nest(Depth, Key)
            local Root = {}
            local At = Root
            for _ = 2, Depth do
                local Inner = {}
                At[Key or 1] = Inner
                At = Inner
            end
            return Root
        end
        local function Ring(Depth)
            local Root = Nest(Depth)
            local At = Root
            while At[1] do
                At = At[1]
            end
            At[1] = Root
            return Root
        end
        local function Try(Name, Call)
            print(Name, pcall(Call))
        end
        local Store = game:GetService("DataStoreService"):GetDataStore("Depth")
        local Memory = game:GetService("MemoryStoreService")
        local Map, Hash, Queue = Memory:GetSortedMap("Depth"), Memory:GetHashMap("Depth"), Memory:GetQueue("Depth")
        local Messaging = game:GetService("MessagingService")
        Try("set 300", function() Store:SetAsync("k", Nest(300)) end)
        Try("set 301", function() Store:SetAsync("k", Nest(301)) end)
        Try("set dict 150", function() Store:SetAsync("k", Nest(150, "a")) end)
        Try("set dict 151", function() Store:SetAsync("k", Nest(151, "a")) end)
        Try("update 295", function() Store:UpdateAsync("k", function() return Nest(295) end) end)
        Try("update 296", function() Store:UpdateAsync("k", function() return Nest(296) end) end)
        Try("sorted 300", function() Map:SetAsync("k", Nest(300), 30) end)
        Try("sorted 301", function() Map:SetAsync("k", Nest(301), 30) end)
        Try("sorted update 296", function() Map:UpdateAsync("k", function() return Nest(296) end, 30) end)
        Try("hash 301", function() Hash:SetAsync("k", Nest(301), 30) end)
        Try("hash update 296", function() Hash:UpdateAsync("k", function() return Nest(296) end, 30) end)
        Try("queue 300", function() Queue:AddAsync(Nest(300), 30) end)
        Try("queue 301", function() Queue:AddAsync(Nest(301), 30) end)
        Try("publish 297", function() Messaging:PublishAsync("t", Nest(297)) end)
        Try("publish 298", function() Messaging:PublishAsync("t", Nest(298)) end)
        Try("publish dict 149", function() Messaging:PublishAsync("t", Nest(149, "a")) end)
        Try("publish dict 150", function() Messaging:PublishAsync("t", Nest(150, "a")) end)
        Try("set ring", function() Store:SetAsync("k", Ring(3)) end)
        Try("set function then ring", function() Store:SetAsync("k", { print, Ring(3) }) end)
        Try("set function then deep", function() Store:SetAsync("k", { print, Nest(400) }) end)
        Try("set ring 300", function() Store:SetAsync("k", Ring(300)) end)
        Try("publish ring", function() Messaging:PublishAsync("t", Ring(3)) end)
        Try("set 100000", function() Store:SetAsync("k", Nest(100000)) end)
        Try("publish 100000", function() Messaging:PublishAsync("t", Nest(100000)) end)
        Try("queue 100000", function() Queue:AddAsync(Nest(100000), 30) end)
        "#,
        3.0,
    );
    let deep = "Max lua stack size reached";
    for label in ["set 300", "set dict 150", "update 295", "sorted 300", "queue 300", "publish 297", "publish dict 149"] {
        assert!(has(&lines, &format!("print: {label} true")), "{label}: {lines:?}");
    }
    for label in [
        "set 301", "set dict 151", "update 296", "sorted 301", "sorted update 296", "hash 301", "hash update 296", "queue 301", "publish 298",
        "publish dict 150", "set function then deep", "set ring 300", "set 100000", "publish 100000", "queue 100000",
    ] {
        assert!(has(&lines, &format!("print: {label} false {deep}")), "{label}: {lines:?}");
    }
    for label in ["set ring", "set function then ring", "publish ring"] {
        assert!(has(&lines, &format!("print: {label} false tables cannot be cyclic")), "{label}: {lines:?}");
    }
}

/// A store converts a value as an event copies it, a table once for each place it appears (lua/bindable.rs), its time
/// growing with what it writes (a 0.747 server: SetAsync of one table of 1,000 numbers held 8,000 times took 0.4 s, and a
/// cycle after all of it still raised first). r-engine stops copying once the value's JSON is longer than the store takes, goes
/// on looking for the errors that win over its size, and stops looking past its guard on a copy (bindable.rs
/// `COPY_VALUES`) with the store's size error: the same 100,000 trues held 100,000 times (10^10 values without the guard)
/// raise each store's size error, a cycle after 5 MB of them is still found, and a function before them still gives the 104
/// error once the walk for a cycle stops at the guard. A value below the limits is stored whole, a table for each place.
#[test]
fn stores_stop_at_rees_guard_on_a_table_converted_for_each_place_it_appears() {
    let prelude = r#"
        local function Try(Name, Call)
            print(Name, pcall(Call))
        end
        local Store = game:GetService("DataStoreService"):GetDataStore("Breadth")
        local Map = game:GetService("MemoryStoreService"):GetSortedMap("Breadth")
        local Messaging = game:GetService("MessagingService")
    "#;
    let error_cases = [
        ("set huge", "local Huge = table.create(100000, table.create(100000, true))\nTry(\"set huge\", function() Store:SetAsync(\"k\", Huge) end)", "105: Serialized value exceeds 4MB limit."),
        ("update huge", "local Huge = table.create(100000, table.create(100000, true))\nTry(\"update huge\", function() Store:UpdateAsync(\"k\", function() return Huge end) end)", "105: Serialized value exceeds 4MB limit."),
        ("sorted huge", "local Huge = table.create(100000, table.create(100000, true))\nTry(\"sorted huge\", function() Map:SetAsync(\"k\", Huge, 30) end)", "Code: ItemValueSizeTooLarge, Error: Value size exceeds limit (32 KB)."),
        ("publish huge", "local Huge = table.create(100000, table.create(100000, true))\nTry(\"publish huge\", function() Messaging:PublishAsync(\"t\", Huge) end)", "PublishAsync: the message is larger than 1 kB"),
        ("set big", "local Big = table.create(1000, table.create(1000, true))\nTry(\"set big\", function() Store:SetAsync(\"k\", Big) end)", "105: Serialized value exceeds 4MB limit."),
        ("set big then ring", "local Big = table.create(1000, table.create(1000, true))\nlocal Ring = {}\nRing[1] = Ring\nTry(\"set big then ring\", function() Store:SetAsync(\"k\", { Big, Ring }) end)", "tables cannot be cyclic"),
        ("set function then huge", "local Huge = table.create(100000, table.create(100000, true))\nTry(\"set function then huge\", function() Store:SetAsync(\"k\", { print, Huge }) end)", "104: Cannot store function in data store. Data stores can only accept valid UTF-8 characters."),
    ];
    std::thread::scope(|s| {
        let handles: Vec<_> = error_cases
            .into_iter()
            .map(|(label, snippet, message)| {
                s.spawn(move || {
                    let lines = run(RunContext::Server, &format!("{prelude}\n{snippet}\n"), 3.0);
                    assert!(has_error(&lines, &format!("{label} false"), message), "{label}: {lines:?}");
                })
            })
            .collect();
        let fan = s.spawn(|| {
            let lines = run(
                RunContext::Server,
                &format!(
                    "{prelude}\nTry(\"set fan\", function() Store:SetAsync(\"k\", table.create(100, table.create(1000, true))) end)\nlocal Read = Store:GetAsync(\"k\")\nprint(\"read\", #Read, #Read[100], Read[1] ~= Read[2])\n"
                ),
                3.0,
            );
            assert!(has(&lines, "print: set fan true"), "{lines:?}");
            assert!(has(&lines, "print: read 100 1000 true"), "{lines:?}");
        });
        for handle in handles {
            handle.join().unwrap();
        }
        fan.join().unwrap();
    });
}

#[test]
fn ordered_data_stores_page_by_value() {
    let lines = run(
        RunContext::Server,
        r#"
        local Board = game:GetService("DataStoreService"):GetOrderedDataStore("Board")
        for Index, Score in { 30, 10, 50, 20, 40 } do
            Board:SetAsync("p" .. Index, Score)
        end
        local Pages = Board:GetSortedAsync(false, 2)
        local First = Pages:GetCurrentPage()
        print("first", First[1].key, First[1].value, First[2].value, Pages.IsFinished)
        Pages:AdvanceToNextPageAsync()
        Pages:AdvanceToNextPageAsync()
        print("last", #Pages:GetCurrentPage(), Pages.IsFinished, (select(2, pcall(Pages.AdvanceToNextPageAsync, Pages))))
        print("ranged", #Board:GetSortedAsync(true, 100, 20, 40):GetCurrentPage())
        print("bad", (select(2, pcall(Board.GetSortedAsync, Board, true, 0))))
        "#,
        1.0,
    );
    for wanted in ["print: first p3 50 40 false", "print: last 1 true Test:11: No pages to advance to.", "print: ranged 3", "print: bad Test:13: 106: PageSize must be within a predefined range."] {
        assert!(has(&lines, wanted), "{wanted}: {lines:?}");
    }
}

#[test]
fn memory_stores_order_expire_and_hide_read_items() {
    let lines = run(
        RunContext::Server,
        r#"
        local MemoryStoreService = game:GetService("MemoryStoreService")
        local Map = MemoryStoreService:GetSortedMap("Ranks")
        print("overwrote", Map:SetAsync("b", 1, 60, 5), Map:SetAsync("b", 2, 60, 5))
        Map:SetAsync("a", 3, 60, 5)
        Map:SetAsync("c", 4, 60, "s")
        Map:SetAsync("d", 5, 60)
        Map:SetAsync("e", 6, 60, -1)
        local Order = {}
        for _, Item in Map:GetRangeAsync(Enum.SortDirection.Ascending, 10) do
            table.insert(Order, Item.key)
        end
        print("order", table.concat(Order, ","))
        local After = {}
        for _, Item in Map:GetRangeAsync(Enum.SortDirection.Descending, 2, { key = "a", sortKey = 5 }) do
            table.insert(After, Item.key)
        end
        print("after", table.concat(After, ","))
        print("update", Map:UpdateAsync("a", function(Value, Sort) return Value + 1, Sort end, 60))
        local Hash = MemoryStoreService:GetHashMap("Cache")
        Hash:SetAsync("k", { 1 }, 1)
        print("hash", Hash:GetAsync("k")[1])
        task.wait(1.05)
        print("expired", Hash:GetAsync("k"), Map:GetSizeAsync())
        local Queue = MemoryStoreService:GetQueue("Jobs", 0.5)
        Queue:AddAsync("low", 60)
        Queue:AddAsync("high", 60, 5)
        local Items, Id = Queue:ReadAsync(1)
        print("read", Items[1], Queue:GetSizeAsync(), Queue:GetSizeAsync(true))
        Queue:RemoveAsync(Id)
        print("removed", Queue:GetSizeAsync())
        print("hidden", Queue:ReadAsync(1)[1], #Queue:ReadAsync(1, false, 0))
        task.wait(0.6)
        print("visible", Queue:ReadAsync(1)[1])
        print("bad", (select(2, pcall(Map.SetAsync, Map, "x", 1, 4000000))))
        "#,
        3.0,
    );
    for wanted in [
        "print: overwrote false true",
        "print: order e,a,b,c,d",
        "print: after d,c",
        "print: update 4 5",
        "print: hash 1",
        "print: expired nil 5",
        "print: read high 2 1",
        "print: removed 1",
        "print: hidden low 0",
        "print: visible low",
        "print: bad Test:35: Code: InvalidExpirationTime, Error: The field 'expiration' time must be between 0 and 3,888,000.",
    ] {
        assert!(has(&lines, wanted), "{wanted}: {lines:?}");
    }
}

#[test]
fn messages_reach_subscribers_and_remotes_reach_no_client() {
    let lines = run(
        RunContext::Server,
        r#"
        local MessagingService = game:GetService("MessagingService")
        local Got = {}
        local Connection = MessagingService:SubscribeAsync("Topic", function(Message)
            table.insert(Got, `{Message.Data.N}:{type(Message.Sent)}`)
        end)
        MessagingService:PublishAsync("Topic", { N = 1 })
        task.wait()
        Connection:Disconnect()
        MessagingService:PublishAsync("Topic", { N = 2 })
        task.wait()
        print("messages", table.concat(Got, ","))
        local Player = Context.Join()
        local Remote = Instance.new("RemoteEvent") Remote.Parent = game:GetService("ReplicatedStorage")
        Remote.OnServerEvent:Connect(function() end)
        Remote:FireClient(Player, 1)
        Remote:FireAllClients(2)
        Instance.new("UnreliableRemoteEvent"):FireAllClients(3)
        print("fire server", (select(2, pcall(Remote.FireServer, Remote))))
        print("fire client", (select(2, pcall(Remote.FireClient, Remote, workspace))))
        local Function = Instance.new("RemoteFunction") Function.Parent = game:GetService("ReplicatedStorage")
        print("invoke server", (select(2, pcall(Function.InvokeServer, Function))))
        local Answered = false
        task.spawn(function()
            local Ok, Message = pcall(Function.InvokeClient, Function, Player, 1)
            Answered = true
            print("invoke client", Ok, Message)
        end)
        task.wait(0.5)
        print("waiting", Answered)
        Player.Parent = nil
        "#,
        1.0,
    );
    for wanted in [
        "print: messages 1:number",
        "print: fire server FireServer can only be called from the client",
        "print: fire client FireClient: player argument must be a Player object",
        "print: invoke server InvokeServer can only be called from the client",
        "print: waiting false",
        "print: invoke client false Player Player disconnected during remote call to ReplicatedStorage.RemoteFunction",
    ] {
        assert!(has(&lines, wanted), "{wanted}: {lines:?}");
    }
}

/// A client keeps what it had: its local player, and no data stores and memory stores, which it is refused.
#[test]
fn a_client_keeps_its_stubs() {
    let lines = run(
        RunContext::Client,
        r#"
        local RunService = game:GetService("RunService")
        local DataStoreService = game:GetService("DataStoreService")
        print("client", RunService:IsClient(), RunService:IsServer(), game.Players.LocalPlayer.Name)
        print("data", pcall(function() return DataStoreService:GetDataStore("X") end))
        print("memory", pcall(function() return game:GetService("MemoryStoreService"):GetSortedMap("m") end))
        print("children", #DataStoreService:GetChildren())
        "#,
        0.1,
    );
    // (measured, a 0.747 client whose stores are the engine's own; the parity captures' client, whose sessions keep stores of their own,
    // makes a data store: tools/parity/probes/stores_sync.luau)
    for wanted in [
        "print: client true false Player",
        "print: data false DataStore can't be accessed from client",
        "print: memory false MemoryStoreService must be called from a Server.",
        "print: children 0",
    ] {
        assert!(has(&lines, wanted), "{wanted}: {lines:?}");
    }
}

/// An edit run is no client: Studio's edit DataModel is both sides at once (lua/sides.rs), so MemoryStoreService makes its structures
/// there as a server does (one instance a name and casts, a child of MemoryStoreService named "Instance": measured, a 0.747 server,
/// tools/parity/probes/stores_sync.luau) and as an edit run's DataStoreService makes data stores; their members report themselves
/// not emulated, as a data store's do there.
#[test]
fn an_edit_run_makes_memory_structures_as_a_server() {
    let lines = run(
        RunContext::Edit,
        r#"
        local RunService = game:GetService("RunService")
        local MemoryStoreService = game:GetService("MemoryStoreService")
        print("sides", RunService:IsClient(), RunService:IsServer())
        local Map, Hash, Queue = MemoryStoreService:GetSortedMap("m"), MemoryStoreService:GetHashMap("m"), MemoryStoreService:GetQueue("m", 5)
        for _, Structure in { Map, Hash, Queue } do
            print("made", Structure.ClassName, Structure.Name, Structure.Parent == MemoryStoreService)
        end
        print("once", MemoryStoreService:GetSortedMap("m") == Map, MemoryStoreService:GetSortedMap(5) == MemoryStoreService:GetSortedMap("5"))
        print("queue", MemoryStoreService:GetQueue("m", 5.2) == Queue, MemoryStoreService:GetQueue("m") == Queue)
        print("cast", pcall(function() return MemoryStoreService:GetQueue("m", "x") end))
        print("name", pcall(function() return MemoryStoreService:GetHashMap() end))
        print("counter", pcall(function() return MemoryStoreService:GetDistributedCounter("c") end))
        Map:GetAsync("k")
        "#,
        0.1,
    );
    for wanted in [
        "print: sides true true",
        "print: made MemoryStoreSortedMap Instance true",
        "print: made MemoryStoreHashMap Instance true",
        "print: made MemoryStoreQueue Instance true",
        "print: once true true",
        "print: queue true false",
        "print: cast false Unable to cast string to int",
        "print: name false Argument 1 missing or nil",
        "print: counter false MemoryStoreDistributedCounter is not enabled.",
        "missing: MemoryStoreSortedMap.GetAsync is not emulated",
    ] {
        assert!(has(&lines, wanted), "{wanted}: {lines:?}");
    }
}

/// The stores' members a capture cannot answer (the harness's stores are its own Luau), as Roblox's documentation describes them:
/// ListDataStoresAsync lists the data stores that hold a key by name, with their first and last write; OnUpdate runs its callback
/// with each value this server writes, as a deferred handler, until disconnected; BatchGetAsync reads an OrderedDataStore's keys at
/// once, leaving out those that hold nothing, and a standard data store raises; SetRateLimitForRequestType's limit is the budget.
#[test]
fn data_stores_list_watch_and_batch_as_documented() {
    let lines = run(
        RunContext::Server,
        r#"
        local DataStoreService = game:GetService("DataStoreService")
        local A, B, Empty = DataStoreService:GetDataStore("Alpha"), DataStoreService:GetDataStore("Beta", "other"), DataStoreService:GetDataStore("Empty")
        local Seen = {}
        local Connection = A:OnUpdate("k", function(Value)
            table.insert(Seen, tostring(Value))
        end)
        print("connection", typeof(Connection))
        A:SetAsync("k", 1)
        A:IncrementAsync("k", 2)
        A:UpdateAsync("k", function(Old) return Old * 10 end)
        A:SetAsync("other", 5)
        B:SetAsync("k", 1)
        task.wait()
        print("updates", table.concat(Seen, ","))
        Connection:Disconnect()
        A:SetAsync("k", 7)
        task.wait()
        print("after disconnect", #Seen)
        local Pages = DataStoreService:ListDataStoresAsync()
        local Names = {}
        for _, Info in Pages:GetCurrentPage() do
            assert(Info:IsA("DataStoreInfo") and Info.CreatedTime <= Info.UpdatedTime)
            table.insert(Names, Info.DataStoreName)
        end
        print("stores", Pages.ClassName, table.concat(Names, ","), Pages.IsFinished)
        local Small = DataStoreService:ListDataStoresAsync("", 1)
        print("first page", Small:GetCurrentPage()[1].DataStoreName, Small.IsFinished, Small.Cursor)
        Small:AdvanceToNextPageAsync()
        print("second page", Small:GetCurrentPage()[1].DataStoreName, Small.IsFinished)
        print("prefix", #DataStoreService:ListDataStoresAsync("Be"):GetCurrentPage())
        local Ordered = DataStoreService:GetOrderedDataStore("Scores")
        Ordered:SetAsync("x", 3)
        Ordered:SetAsync("y", 4)
        local Batch = Ordered:BatchGetAsync({ "x", "y", "z" })
        print("batch", Batch.x.value, Batch.y.value, Batch.z)
        print("batch standard", pcall(function() return A:BatchGetAsync({ "k" }) end))
        print("batch empty", pcall(function() return Ordered:BatchGetAsync({}) end))
        DataStoreService:SetRateLimitForRequestType(Enum.DataStoreRequestType.GetSortedAsync, 3, 1)
        print("budget", DataStoreService:GetRequestBudgetForRequestType(Enum.DataStoreRequestType.GetSortedAsync))
        print("counter", pcall(function() return game:GetService("MemoryStoreService"):GetDistributedCounter("c") end))
        "#,
        1.0,
    );
    for wanted in [
        "print: connection RBXScriptConnection",
        "print: updates 1,3,30",
        "print: after disconnect 3",
        "print: stores DataStoreListingPages Alpha,Beta true",
        "print: first page Alpha false Beta",
        "print: second page Beta true",
        "print: prefix 1",
        "print: batch 3 4 nil",
        "print: batch empty false Test:38: BatchGetAsync: the keys array must contain at least one key",
        "print: budget 3",
        "print: counter false MemoryStoreDistributedCounter is not enabled.",
    ] {
        assert!(has(&lines, wanted), "{wanted}: {lines:?}");
    }
    assert!(lines.iter().any(|line| line.starts_with("print: batch standard false") && line.ends_with("BatchGetAsync is currently only supported on OrderedDataStore")), "{lines:?}");
}

/// EncodingService answers buffers on a playing client as on a server, with the client's errors (measured in a 0.747
/// client and server: tools/parity/probes/encoding.luau).
#[test]
fn clients_and_servers_compress_and_encode_buffers() {
    for run_context in [RunContext::Client, RunContext::Server] {
        let lines = run(
            run_context,
            r#"
        local EncodingService = game:GetService("EncodingService")
        local Text = string.rep("abc", 1000)
        local Packed = EncodingService:CompressBuffer(buffer.fromstring(Text), Enum.CompressionAlgorithm.Zstd, 4)
        assert(buffer.len(Packed) < 100)
        assert(EncodingService:GetDecompressedBufferSize(Packed, Enum.CompressionAlgorithm.Zstd) == 3000)
        assert(buffer.tostring(EncodingService:DecompressBuffer(Packed, Enum.CompressionAlgorithm.Zstd)) == Text)
        assert(buffer.tostring(EncodingService:Base64Encode(buffer.fromstring("hi!"))) == "aGkh")
        assert(buffer.tostring(EncodingService:Base64Decode(buffer.fromstring("aGkh"))) == "hi!")
        print("bad", pcall(EncodingService.DecompressBuffer, EncodingService, buffer.fromstring("nope"), Enum.CompressionAlgorithm.Zstd))
        print("level", pcall(EncodingService.CompressBuffer, EncodingService, buffer.fromstring("x"), Enum.CompressionAlgorithm.Zstd, 23))
        print("size", EncodingService:GetDecompressedBufferSize(buffer.fromstring("nope"), Enum.CompressionAlgorithm.Zstd))
        print("unpadded", pcall(EncodingService.Base64Decode, EncodingService, buffer.fromstring("aGVsbG8gd29ybGQ")))
        print("string", pcall(EncodingService.Base64Encode, EncodingService, "hi!"))
        "#,
            0.1,
        );
        assert!(has(&lines, "print: size nil"), "{run_context:?}: {lines:?}");
        assert!(has_error(&lines, "bad false", "DecompressBuffer: decompression failed - Unspecified error code"), "{run_context:?}: {lines:?}");
        assert!(has_error(&lines, "level false", "CompressBuffer: unsupported compression level for Zstd"), "{run_context:?}: {lines:?}");
        assert!(has_error(&lines, "unpadded false", "Base64Decode: input is not a base64 string"), "{run_context:?}: {lines:?}");
        assert!(has_error(&lines, "string false", "Argument 1 missing or nil"), "{run_context:?}: {lines:?}");
    }
}

/// EncodingService:ComputeBufferHash and ComputeStringHash on a playing client and a server alike (measured in a 0.747 client and
/// server, the same lines on both: tools/parity/probes/encoding_hash.luau): each HashAlgorithm's digest, as a buffer and as a string
/// of its bytes, Blake2b's 32 bytes long; the algorithm is cast before the input (an item, its exact name, or its value cut toward
/// zero), then the input, a string parameter's (a boolean warns and is hashed as its text). They answered nil and reported
/// themselves `missing`.
#[test]
fn clients_and_servers_hash_buffers_and_strings() {
    for run_context in [RunContext::Client, RunContext::Server] {
        let lines = run(
            run_context,
            r#"
        local EncodingService = game:GetService("EncodingService")
        local function hex(Text)
            return (string.gsub(Text, ".", function(Byte)
                return string.format("%02x", string.byte(Byte))
            end))
        end
        for _, Algorithm in Enum.HashAlgorithm:GetEnumItems() do
            local Digest = EncodingService:ComputeBufferHash(buffer.fromstring("abc"), Algorithm)
            local Text = EncodingService:ComputeStringHash("abc", Algorithm)
            print(Algorithm.Name, typeof(Digest), typeof(Text), Text == buffer.tostring(Digest), hex(Text))
        end
        print("empty", hex(buffer.tostring(EncodingService:ComputeBufferHash(buffer.create(0), Enum.HashAlgorithm.Blake3))))
        print("casts", hex(EncodingService:ComputeStringHash("abc", 2.5)), hex(EncodingService:ComputeStringHash("abc", "Sha1")))
        print("boolean", hex(EncodingService:ComputeStringHash(true, Enum.HashAlgorithm.Md5)))
        print("none", pcall(EncodingService.ComputeBufferHash, EncodingService))
        print("string", pcall(EncodingService.ComputeBufferHash, EncodingService, "abc", Enum.HashAlgorithm.Md5))
        print("zstd", pcall(EncodingService.ComputeStringHash, EncodingService, "abc", Enum.CompressionAlgorithm.Zstd))
        print("enum", pcall(EncodingService.ComputeStringHash, EncodingService, "abc", Enum.HashAlgorithm))
        print("lower", pcall(EncodingService.ComputeStringHash, EncodingService, "abc", "sha1"))
        print("first", pcall(EncodingService.ComputeStringHash, EncodingService, true, "Nope"))
        "#,
            0.1,
        );
        for wanted in [
            "print: Blake2b buffer string true bddd813c634239723171ef3fee98579b94964e3bb1cb3e427262c8c068d52319",
            "print: Blake3 buffer string true 6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85",
            "print: Md5 buffer string true 900150983cd24fb0d6963f7d28e17f72",
            "print: Sha1 buffer string true a9993e364706816aba3e25717850c26c9cd0d89d",
            "print: Sha256 buffer string true ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            "print: empty af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262",
            "print: casts 900150983cd24fb0d6963f7d28e17f72 a9993e364706816aba3e25717850c26c9cd0d89d",
            "print: boolean b326b5062b2f0e69046810717534cb09",
        ] {
            assert!(has(&lines, wanted), "{run_context:?}: {wanted}: {lines:?}");
        }
        assert!(has_error(&lines, "none false", "Argument 2 missing or nil"), "{run_context:?}: {lines:?}");
        assert!(has_error(&lines, "string false", "Argument 1 missing or nil"), "{run_context:?}: {lines:?}");
        assert!(has_error(&lines, "zstd false", "Unable to cast CompressionAlgorithm to HashAlgorithm"), "{run_context:?}: {lines:?}");
        assert!(has_error(&lines, "enum false", "Unable to cast null to HashAlgorithm"), "{run_context:?}: {lines:?}");
        assert!(has_error(&lines, "lower false", "Unable to cast string to HashAlgorithm"), "{run_context:?}: {lines:?}");
        assert!(has_error(&lines, "first false", "Unable to cast string to HashAlgorithm"), "{run_context:?}: {lines:?}");
        // (one warning: the boolean of the call whose algorithm is refused is never cast)
        let warned = lines.iter().filter(|line| line.starts_with("warn: argument #1 expects a string, but boolean was passed")).count();
        assert_eq!(warned, 1, "{run_context:?}: {lines:?}");
        assert!(!lines.iter().any(|line| line.starts_with("missing:")), "{run_context:?}: {lines:?}");
    }
}

/// A server's output reaches its scripts: LogService.MessageOut (message, MessageType) for each line and ScriptContext.Error
/// (message, stack trace, nil) for a script error, deferred. MessageOut gets them after the frame's Heartbeat, an error with
/// its stack lines, on a playing client and a server alike (measured: tools/parity/probes/logservice.luau, run.mjs and
/// run.mjs --server; a server passes the script to ScriptContext.Error, here nil); a playing client's ScriptContext.Error is
/// not emulated.
#[test]
fn a_server_hears_its_output_through_log_service_and_script_context() {
    for run_context in [RunContext::Server, RunContext::Client] {
        let (lua, engine) = start(run_context);
        let script = {
            let mut state = engine.state.borrow_mut();
            let class = engine.reflection.class_id("ModuleScript").unwrap();
            super::instance::create_named(&mut state, &engine.reflection, class, "Test")
        };
        let env = engine_lua::modules::environment(&lua, &engine, script).expect("environment");
        let source = r#"
            local Heard, Errors = {}, {}
            game:GetService("LogService").MessageOut:Connect(function(Message, Kind)
                table.insert(Heard, `{Kind.Name}={Message}`)
            end)
            game:GetService("ScriptContext").Error:Connect(function(Message, Trace, Script)
                table.insert(Errors, `{Message}|{Trace ~= ""}|{Script}`)
            end)
            print("one", 2)
            warn("careful")
            task.spawn(function() error("boom", 0) end)
            task.wait(0.05)
            print(`heard {table.concat(Heard, ";")}`)
            print(`errors {table.concat(Errors, ";")}`)
        "#;
        let function = lua.load(source).set_name("=Test").set_environment(env).into_function().expect("compile");
        let call = engine_lua::globals::call(&lua, &engine, function, LuaMultiValue::new()).expect("call");
        assert!(!matches!(call.outcome().unwrap(), CallOutcome::Failed(..)));
        let now = engine.state.borrow().sched.now;
        scheduler::run_until(&lua, &engine, now + 0.2).unwrap();
        call.finish(&lua, &engine).expect("the script runs to its end");
        let lines: Vec<String> = engine.state.borrow().output.entries.iter().map(|e| format!("{}: {}", e.kind, e.message)).collect();
        let heard = "print: heard MessageOutput=one 2;MessageWarning=careful;MessageError=boom\n    Stack Begin\n    Script 'Test', Line 11\n    Stack End";
        assert!(has(&lines, heard), "{run_context:?}: {lines:?}");
        assert!(has(&lines, "print: errors boom|true|Test"), "{run_context:?}: {lines:?}");
    }
}

/// A server's LogService.MessageOut gets its lines as a playing client's does (measured in a server game script, Studio 0.744):
/// after the frame's Heartbeat handlers, not when the line is logged, three arguments, the third a table (a LogService
/// method's converted context, an empty one for print); a line logged in a MessageOut handler reaches no handler. Its
/// LogService methods log and throw as a client's.
#[test]
fn a_servers_message_out_is_queued_with_a_context_argument() {
    let (lua, engine) = start(RunContext::Server);
    let script = {
        let mut state = engine.state.borrow_mut();
        let class = engine.reflection.class_id("ModuleScript").unwrap();
        super::instance::create_named(&mut state, &engine.reflection, class, "Test")
    };
    let env = engine_lua::modules::environment(&lua, &engine, script).expect("environment");
    let source = r##"
        local LogService = game:GetService("LogService")
        local Marks = {}
        LogService.MessageOut:Connect(function(...)
            local Message, Kind, Context = ...
            local Keys = {}
            for Key, Value in Context do
                table.insert(Keys, tostring(Key) .. "=" .. tostring(Value))
            end
            table.insert(Marks, Message .. ":" .. Kind.Name .. ":" .. select("#", ...) .. ":" .. table.concat(Keys, ";"))
            if Message == "outer" then
                LogService:Info("inner")
            end
        end)
        game:GetService("RunService").Heartbeat:Once(function()
            table.insert(Marks, "|hb")
        end)
        LogService:Info("i {a}", { a = 1 })
        table.insert(Marks, "after-info")
        print("p")
        local Ok, Thrown = pcall(LogService.Error, LogService, "e {a}", { a = 2 })
        table.insert(Marks, "after-error:" .. typeof(Thrown) .. ":" .. tostring(Thrown))
        LogService:Info("outer")
        task.wait(0.05)
        print("marks " .. table.concat(Marks, ","))
    "##;
    let function = lua.load(source).set_name("=Test").set_environment(env).into_function().expect("compile");
    let call = engine_lua::globals::call(&lua, &engine, function, LuaMultiValue::new()).expect("call");
    assert!(!matches!(call.outcome().unwrap(), CallOutcome::Failed(..)));
    let now = engine.state.borrow().sched.now;
    scheduler::run_until(&lua, &engine, now + 0.1).unwrap();
    call.finish(&lua, &engine).expect("the script runs to its end");
    let lines: Vec<String> = engine.state.borrow().output.entries.iter().map(|e| format!("{}: {}", e.kind, e.message)).collect();
    assert!(has(&lines, "print: marks after-info,after-error:table:e 2,|hb,i 1:MessageInfo:3:a=1,p:MessageOutput:3:,e 2:MessageError:3:a=2,outer:MessageInfo:3:"), "{lines:?}");
    // (the output keeps every line, the one no handler heard included)
    assert!(has(&lines, "info: i 1") && has(&lines, "error: e 2") && has(&lines, "info: inner"), "{lines:?}");
}

/// An R15 body's MeshParts keep the size their meshes were made at as MeshSize (InitialSize), each part's unscaled size, when
/// the body is scaled (the blank description's BodyTypeScale 0.3) and on a loaded character: a client scales each mesh by
/// Size / MeshSize, and a renderer given none drew the body's meshes Size times too big (its torso 3.9 studs wide).
#[test]
fn an_r15_bodys_meshes_keep_the_size_they_were_made_at() {
    let lines = run(
        RunContext::Server,
        r#"
        local Players = game:GetService("Players")
        local function Show(Label, Part)
            local M, S = Part.MeshSize, Part.Size
            print(Label, Part.Name, string.format("%.5f %.5f %.5f / %.5f %.5f %.5f", M.X, M.Y, M.Z, S.X, S.Y, S.Z))
        end
        local Body = Players:CreateHumanoidModelFromDescription(Instance.new("HumanoidDescription"), Enum.HumanoidRigType.R15)
        for _, Name in { "UpperTorso", "LowerTorso", "Head", "LeftHand" } do
            Show("scaled", Body[Name])
        end
        local Player = Context.Join()
        local Character = Player.Character or Player.CharacterAdded:Wait()
        Show("loaded", Character:WaitForChild("UpperTorso"))
        "#,
        3.0,
    );
    for wanted in [
        "print: scaled UpperTorso 2.00000 1.60000 1.00000 / 1.94321 1.69803 1.00400",
        "print: scaled LowerTorso 2.00000 0.40010 1.00000 / 1.99141 0.40065 1.00400",
        "print: scaled Head 1.19620 1.20294 1.19791 / 1.15898 1.18201 1.16064",
        "print: scaled LeftHand 1.00000 0.30010 1.00000 / 0.98427 0.31577 1.02827",
    ] {
        assert!(has(&lines, wanted), "{wanted}: {lines:?}");
    }
    assert!(lines.iter().any(|line| line.starts_with("print: loaded UpperTorso 2.00000 1.60000 1.00000 / ")), "{lines:?}");
}

/// Players:CreateHumanoidModelFromDescription(Async) makes the measured rigs (rigs.luau; tools/parity/probes/loopback/
/// description_rigs.luau): R6 the default R6 rig (its Head the PrimaryPart, the standard Motor6Ds, Animate and Body Colors), R15
/// the default R15 body with its AnimationConstraint joints, both named Player; InsertService:LoadAsset, LoadAssetVersion and
/// AssetService:LoadAssetAsync of what an offline run cannot get raise as on a server that cannot reach the web (`HttpError:
/// ConnectFail`, 2.2 s on); Player:LoadCharacterAsync returns nothing.
#[test]
fn a_server_makes_description_rigs_and_raises_on_load_asset() {
    let lines = run(
        RunContext::Server,
        r#"
        local Players = game:GetService("Players")
        local Rig = Players:CreateHumanoidModelFromDescriptionAsync(Instance.new("HumanoidDescription"), Enum.HumanoidRigType.R6)
        local Names = {}
        for _, Child in Rig:GetChildren() do
            table.insert(Names, Child.Name)
        end
        table.sort(Names)
        print("rig", table.concat(Names, ","), Rig.PrimaryPart and Rig.PrimaryPart.Name, Rig.Humanoid.RigType.Name)
        local Neck = Rig.Torso.Neck
        print("neck", Neck.Part0.Name, Neck.Part1.Name, Rig.HumanoidRootPart.RootJoint.Part1.Name, #Rig.Torso:GetChildren())
        local R15 = Players:CreateHumanoidModelFromDescription(Instance.new("HumanoidDescription"), Enum.HumanoidRigType.R15)
        local Joints = 0
        for _, X in R15:GetDescendants() do
            Joints += if X:IsA("AnimationConstraint") then 1 else 0
        end
        print("r15", R15.Name, #R15:GetChildren(), Joints, R15.PrimaryPart.Name, R15.Humanoid.HipHeight, R15.LeftHand.Size.Y)
        print("cast", pcall(Players.CreateHumanoidModelFromDescription, Players, 5, Enum.HumanoidRigType.R6))
        local Before = time()
        local Ok, Message = pcall(game:GetService("InsertService").LoadAsset, game:GetService("InsertService"), 123)
        print("load", Ok, Message, time() > Before)
        local VersionBefore = time()
        local VersionOk, VersionMessage = pcall(game:GetService("InsertService").LoadAssetVersion, game:GetService("InsertService"), 456)
        print("version", VersionOk, VersionMessage, time() > VersionBefore)
        local AsyncBefore = time()
        local AsyncOk, AsyncMessage = pcall(game:GetService("AssetService").LoadAssetAsync, game:GetService("AssetService"), 789)
        print("async", AsyncOk, AsyncMessage, time() > AsyncBefore)
        Players.CharacterAutoLoads = false
        local Player = Context.Join()
        print("character", select('#', Player:LoadCharacterAsync()), Player.Character)
        "#,
        9.5,
    );
    assert!(has(&lines, "print: rig Animate,Body Colors,Head,Humanoid,HumanoidRootPart,Left Arm,Left Leg,Right Arm,Right Leg,Torso Head R6"), "{lines:?}");
    assert!(has(&lines, "print: neck Torso Head Torso 14"), "{lines:?}");
    // (the blank description's body, scaled by its BodyTypeScale 0.3: a hand 0.31576556 tall, HipHeight 2.19242311)
    assert!(has(&lines, "print: r15 Player 19 15 HumanoidRootPart 2.192423105239868 0.3157655596733093"), "{lines:?}");
    // (a playing server, Roblox 0.747: tools/parity/probes/argument_checks_members.luau)
    assert!(has(&lines, "print: cast false Unable to cast value to Object"), "{lines:?}");
    assert!(has(&lines, "print: load false HttpError: ConnectFail true"), "{lines:?}");
    assert!(has(&lines, "print: version false HttpError: ConnectFail true"), "{lines:?}");
    assert!(has(&lines, "print: async false HttpError: ConnectFail true"), "{lines:?}");
    assert!(has(&lines, "print: character 0 Player"), "{lines:?}");
}

/// A server's Player:LoadCharacter (server.luau "Characters", services/players.rs load_character; measured in Roblox 0.747,
/// tools/parity/probes/loopback/character_load.luau): it waits for the avatar's appearance (121 frames for the request that fails
/// with no web, character_appearance_offline.luau; 11 with the web's avatar, below), then spawns in one step,
/// CharacterRemoving, the old character out, CharacterAdded, Character's Changed, CharacterAppearanceLoaded, then the character
/// entering the Workspace, its scripts after StarterCharacterScripts' copies; the old one is destroyed a second on. Without the
/// appearance it waits for nothing and that event does not fire; a StarterCharacter is copied as it is. The default R15 rig has its
/// body (character_r15.luau), whose RightHand holds a tool with a handle.
#[test]
fn a_server_loads_characters_in_a_spawns_order() {
    let lines = run(
        RunContext::Server,
        r#"
        local Players = game:GetService("Players")
        Players.CharacterAutoLoads = false
        local Scripts = game:GetService("StarterPlayer"):FindFirstChildOfClass("StarterCharacterScripts")
        Instance.new("Folder", Scripts).Name = "Own"
        local Player = Context.Join()
        local Order = {}
        Player.CharacterRemoving:Connect(function() table.insert(Order, "CharacterRemoving") end)
        Player.CharacterAdded:Connect(function() table.insert(Order, "CharacterAdded") end)
        Player.CharacterAppearanceLoaded:Connect(function() table.insert(Order, "CharacterAppearanceLoaded") end)
        Player:GetPropertyChangedSignal("Character"):Connect(function() table.insert(Order, "Character") end)
        workspace.ChildAdded:Connect(function(C) table.insert(Order, "in " .. C.Name) end)
        workspace.ChildRemoved:Connect(function(C) table.insert(Order, "out " .. C.Name) end)
        task.wait()
        local Frames = 0
        local Counting = game:GetService("RunService").Heartbeat:Connect(function() Frames += 1 end)
        Player:LoadCharacter()
        print("first waited", Frames)
        local First = Player.Character
        local Destroyed = false
        First.Destroying:Connect(function() Destroyed = true end)
        Frames = 0
        Player:LoadCharacter()
        print("second waited", Frames)
        task.wait()
        print("order", table.concat(Order, ", "))
        local C = Player.Character
        local Names = {}
        for _, X in C:GetChildren() do table.insert(Names, X.Name) end
        print("holds", table.concat(Names, ","), C.Name, C.Archivable, C.PrimaryPart.Name, C.Humanoid.RigType.Name, string.format("%.2f", C.HumanoidRootPart.Position.Y))
        task.wait(1.1)
        print("first destroyed", Destroyed, First.Parent)
        table.clear(Order)
        Player.CanLoadCharacterAppearance = false
        Frames = 0
        Player:LoadCharacter()
        local Waited = Frames
        task.wait()
        print("no appearance", Waited, table.concat(Order, ", "))
        -- (the default R15 body holds a tool with a handle by its RightHand's RightGripAttachment)
        local Tool = Instance.new("Tool")
        Instance.new("Part", Tool).Name = "Handle"
        Tool.Parent = workspace
        Player.Character.Humanoid:EquipTool(Tool)
        local Grip = Player.Character.RightHand:FindFirstChild("RightGrip")
        print("R15 grip", Grip and Grip.Part0.Name, Grip and Grip.Part1.Name, Grip and string.format("%.4f", Grip.C0.Y), #Player.Character:GetChildren())
        local Rig = Instance.new("Model")
        Rig.Name = "StarterCharacter"
        local Root = Instance.new("Part")
        Root.Name = "HumanoidRootPart"
        Root.Size = Vector3.new(2, 2, 1)
        Root.Parent = Rig
        Instance.new("Humanoid").Parent = Rig
        Rig.PrimaryPart = Root
        Rig.Parent = game:GetService("StarterPlayer")
        Player.CanLoadCharacterAppearance = true
        Frames = 0
        Player:LoadCharacter()
        table.clear(Names)
        for _, X in Player.Character:GetChildren() do table.insert(Names, X.ClassName) end
        print("starter", Frames, table.concat(Names, ","), string.format("%.2f", Player.Character.HumanoidRootPart.Position.Y), Player.Character.Humanoid:FindFirstChildOfClass("Animator") ~= nil)
        print("blocking", pcall(Player.LoadCharacterBlocking, Player))
        print("description", pcall(Player.LoadCharacterWithHumanoidDescription, Player, Instance.new("Part")))
        Counting:Disconnect()
        "#,
        7.0,
    );
    assert!(has(&lines, "print: first waited 121"), "{lines:?}");
    assert!(has(&lines, "print: second waited 121"), "{lines:?}");
    assert!(
        has(&lines, "print: order CharacterAdded, Character, CharacterAppearanceLoaded, in Player, CharacterRemoving, out Player, CharacterAdded, Character, CharacterAppearanceLoaded, in Player"),
        "{lines:?}"
    );
    // (the default R15 body, in a server's order, and the offline avatar's appearance: a blank HumanoidDescription's Body Colors)
    assert!(
        has(&lines, "print: holds HumanoidRootPart,LeftHand,RightHand,LeftLowerArm,RightLowerArm,LeftUpperArm,RightUpperArm,LeftFoot,LeftLowerLeg,UpperTorso,LeftUpperLeg,RightFoot,RightLowerLeg,LowerTorso,RightUpperLeg,Humanoid,Head,Own,Health,Animate,Body Colors Player false HumanoidRootPart R15 103.01"),
        "{lines:?}"
    );
    assert!(has(&lines, "print: first destroyed true nil"), "{lines:?}");
    assert!(has(&lines, "print: no appearance 0 CharacterRemoving, out Player, CharacterAdded, Character, in Player"), "{lines:?}");
    assert!(has(&lines, "print: R15 grip RightHand Handle -0.1500 21"), "{lines:?}");
    assert!(has(&lines, "print: starter 0 Part,Humanoid,Folder,Script,LocalScript 101.01 true"), "{lines:?}");
    assert!(has(&lines, "print: blocking false The current thread cannot call 'LoadCharacterBlocking' (lacking capability LocalUser)"), "{lines:?}");
    assert!(has(&lines, "print: description false Argument 1 is invalid: expected 'HumanoidDescription' instance type"), "{lines:?}");
    // (an R15 avatar with no web is the client's stand-in, emulated: nothing reports itself)
    assert!(!lines.iter().any(|line| line.starts_with("missing: Player.LoadCharacter")), "{lines:?}");
}

/// Players.CharacterAutoLoads (services/players.rs joined, humanoid_died; measured: tools/parity/probes/loopback/character_spawn.luau,
/// character_join.luau, character_appearance_offline.luau): a joining player's character loads by itself at the third frame on, then
/// waits 125 frames for the avatar's appearance, the request a server that cannot reach the web makes and that fails, and spawns at
/// the last one's start; a dead one's again RespawnTime after the death, and none with it off at the death.
#[test]
fn a_server_loads_characters_by_itself() {
    let lines = run(
        RunContext::Server,
        r#"
        local Players = game:GetService("Players")
        Players.RespawnTime = 1
        local Player = Context.Join()
        print("at once", Player.Character)
        local T0 = time()
        local First = Player.CharacterAdded:Wait()
        -- (a network step three frames on, then 125 frames for the avatar's appearance that never comes, the spawn at the last one's start)
        print("loaded", First.Name, First.Parent, math.round((time() - T0) * 60))
        Player.CanLoadCharacterAppearance = false
        task.wait(0.2)
        local Added = nil
        Player.CharacterAdded:Connect(function() Added = time() end)
        local Died = time()
        First.Humanoid.Health = 0
        task.wait(1.5)
        print("respawned", Player.Character ~= First, Added and math.round((Added - Died) * 60))
        Players.CharacterAutoLoads = false
        local Second = Player.Character
        task.wait(0.2)
        Second.Humanoid.Health = 0
        task.wait(1.5)
        print("off", Player.Character == Second)
        "#,
        6.0,
    );
    assert!(has(&lines, "print: at once nil"), "{lines:?}");
    assert!(has(&lines, "print: loaded Player Workspace 127"), "{lines:?}");
    assert!(has(&lines, "print: respawned true 61"), "{lines:?}");
    assert!(has(&lines, "print: off true"), "{lines:?}");
}

/// Player:LoadCharacterBlocking by code holding LocalUser (the command bar's identity 4) loads as LoadCharacter does on a server, its
/// wait for the avatar's appearance too, an argument passed over (measured in Roblox 0.747, a server at identity 4, two sessions: 12
/// frames, none without the appearance); the first load makes the server's SpawnerService, which a script's Character write does not.
/// A game script's call is refused by the guard of lua/capabilities.rs EMULATED, which holds for a Luau behaviour too
/// (a_server_loads_characters_in_a_spawns_order). The run's profile gives the player the web's avatar (`web.avatars`), as the
/// measurement had it.
#[test]
fn code_holding_local_user_loads_characters_by_blocking() {
    let root = std::env::temp_dir().join(format!("r-engine-blocking-test-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    std::fs::create_dir_all(root.join("place")).unwrap();
    std::fs::write(
        root.join("Harness.luau"),
        r#"return function(Context)
        local Players = game:GetService("Players")
        Players.CharacterAutoLoads = false
        local Player = Context.Join()
        local Frames = 0
        game:GetService("RunService").Heartbeat:Connect(function() Frames += 1 end)
        task.wait()
        local Written = Instance.new("Model")
        Instance.new("Part", Written).Name = "HumanoidRootPart"
        Written.Parent = workspace
        Player.Character = Written
        print("written", game:FindService("SpawnerService"))
        Frames = 0
        print("blocking", pcall(Player.LoadCharacterBlocking, Player, 5))
        print("waited", Frames, Player.Character ~= Written, Player.Character.Parent == workspace)
        local Spawner = game:FindService("SpawnerService")
        print("spawner", Spawner and Spawner.ClassName, Spawner and Spawner.Archivable, game:GetService("SpawnerService") == Spawner)
        Player.CanLoadCharacterAppearance = false
        local Old = Player.Character
        Frames = 0
        Player:LoadCharacterBlocking()
        print("no appearance", Frames, Player.Character ~= Old)
        print("dot", pcall(Player.LoadCharacterBlocking))
        end"#,
    )
    .unwrap();
    let args: Vec<String> = ["--harness", &root.join("Harness.luau").to_string_lossy(), "--roots", &root.join("place").to_string_lossy(), "--seconds", "1", "--mode", "play", "--run-context", "server", "--identity", "4", "--client-profile", r#"{"web":{"avatars":{"1":{}}}}"#]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let parsed = crate::record::run::parse(&args, false).expect("arguments");
    let (done, emulator) = crate::record::run::execute_with(&parsed, &crate::launch::Host::default(), false, false).expect("run");
    let mut bytes = Vec::new();
    done.print(&mut bytes).expect("printed");
    drop(emulator);
    let _ = std::fs::remove_dir_all(&root);
    let summary: serde_json::Value = serde_json::from_str(&String::from_utf8(bytes).expect("UTF-8")).expect("one line of JSON");
    let lines: Vec<String> = summary["output"].as_array().expect("output").iter().filter(|line| line["kind"] == "print").map(|line| format!("print: {}", line["message"].as_str().unwrap_or_default())).collect();
    assert!(has(&lines, "print: written nil"), "{lines:?}");
    assert!(has(&lines, "print: blocking true"), "{lines:?}");
    assert!(has(&lines, "print: waited 11 true true"), "{lines:?}");
    assert!(has(&lines, "print: spawner SpawnerService false true"), "{lines:?}");
    assert!(has(&lines, "print: no appearance 0 true"), "{lines:?}");
    assert!(has(&lines, "print: dot false Expected ':' not '.' calling member function LoadCharacterBlocking"), "{lines:?}");
}

/// Humanoid:EquipTool / UnequipTools and a Tool's Equipped / Unequipped and grip (services/tools.rs; measured:
/// tools/parity/probes/loopback/character_tools.luau), on a server's model holding an R6 Humanoid that can hold a handle.
#[test]
fn a_humanoid_equips_and_unequips_tools() {
    let lines = run(
        RunContext::Server,
        r#"
        local Players = game:GetService("Players")
        Players.CharacterAutoLoads = false
        local Rig = Instance.new("Model")
        local function Part(Name, Position)
            local P = Instance.new("Part")
            P.Name = Name
            P.Position = Position
            P.Parent = Rig
            return P
        end
        local Torso, Arm = Part("Torso", Vector3.new(0, 3, 0)), Part("Right Arm", Vector3.new(1.5, 3, 0))
        local Shoulder = Instance.new("Motor6D")
        Shoulder.Name = "Right Shoulder"
        Shoulder.Part0, Shoulder.Part1 = Torso, Arm
        Shoulder.Parent = Torso
        local Humanoid = Instance.new("Humanoid")
        Humanoid.Parent = Rig
        Rig.Parent = workspace
        local Order = {}
        local function Tool(Name, Handle)
            local T = Instance.new("Tool")
            T.Name = Name
            T.RequiresHandle = Handle
            if Handle then
                Instance.new("Part", T).Name = "Handle"
            end
            T.Grip = CFrame.new(0, 0, -1)
            T.Equipped:Connect(function(Mouse) table.insert(Order, Name .. " Equipped " .. Mouse.ClassName) end)
            T.Unequipped:Connect(function() table.insert(Order, Name .. " Unequipped") end)
            T.Activated:Connect(function() table.insert(Order, Name .. " Activated") end)
            return T
        end
        local A, B = Tool("A", true), Tool("B", false)
        A.Parent = workspace
        Humanoid:EquipTool(A)
        local Grip = Arm:FindFirstChild("RightGrip")
        print("grip", Grip and Grip.ClassName, Grip and Grip.Part1 == A.Handle, Grip and tostring(Grip.C0.Position), Grip and tostring(Grip.C1.Position))
        A:Activate()
        Humanoid:EquipTool(B)
        print("after B", A.Parent, B.Parent, Arm:FindFirstChild("RightGrip"))
        Humanoid:UnequipTools()
        print("unequipped", B.Parent)
        Humanoid:EquipTool(Instance.new("Folder"))
        Humanoid:EquipTool(nil)
        print("argument", pcall(Humanoid.EquipTool, Humanoid))
        task.wait()
        print("order", table.concat(Order, ", "))
        "#,
        0.1,
    );
    assert!(has(&lines, "print: grip Weld true 0, -1, 0 0, 0, -1"), "{lines:?}");
    // (the model is no player's character: UnequipTools puts its tools in nil, measured: loopback/character_outside_workspace.luau)
    assert!(has(&lines, "print: after B nil Model nil"), "{lines:?}");
    assert!(has(&lines, "print: unequipped nil"), "{lines:?}");
    assert!(has(&lines, "print: argument false Argument 1 missing or nil"), "{lines:?}");
    assert!(has(&lines, "print: order A Equipped Mouse, A Activated, A Unequipped, B Equipped Mouse, B Unequipped"), "{lines:?}");
}

#[test]
fn a_live_server_is_not_studio_and_its_players_carry_join_data() {
    let options = Options { mode: "play".into(), run_context: RunContext::Server, local_player: false, studio: false, ..Options::default() };
    let engine = Engine::new(options).expect("engine");
    let lua = Lua::new();
    engine_lua::start(&lua, &engine).expect("start");
    let set_join_data: LuaValue = lua.named_registry_value(crate::lua::stubs::SET_JOIN_DATA).expect("SetJoinData");
    let lines = run_with(
        &lua,
        &engine,
        r#"
        local RunService = game:GetService("RunService")
        local Players = game:GetService("Players")
        print("studio", RunService:IsStudio(), RunService:IsServer())
        local Host = Context.Join({ identity = { userId = 11 } })
        local Plain = Context.Join({ identity = { userId = 12 } })
        local Given = { TeleportData = { Stage = "Stage1", MatchPlayers = { 11, 12 } }, Members = { 11, 12 } }
        SetJoinData(Host, Given)
        Given.TeleportData.Stage = "Changed"
        local First, Second = Host:GetJoinData(), Host:GetJoinData()
        print("join", First.TeleportData.Stage, #First.TeleportData.MatchPlayers, First.Members[2], First ~= Second, next(Plain:GetJoinData()))
        print("bad", pcall(SetJoinData, Host, { Part = Instance.new("Part") }))
        print("not player", pcall(SetJoinData, workspace, {}))
        "#,
        0.1,
        &[("SetJoinData", set_join_data)],
    );
    assert!(has(&lines, "print: studio false true"), "{lines:?}");
    assert!(has(&lines, "print: join Stage1 2 12 true nil"), "{lines:?}");
    assert!(lines.iter().any(|line| line.starts_with("print: bad false") && line.contains("not Instance")), "{lines:?}");
    assert!(lines.iter().any(|line| line.starts_with("print: not player false") && line.contains("a Player expected")), "{lines:?}");
    let (studio_lua, studio_engine) = start(RunContext::Server);
    let studio = run_in(&studio_lua, &studio_engine, r#"print("studio", game:GetService("RunService"):IsStudio())"#, 0.0);
    assert!(has(&studio, "print: studio true"), "{studio:?}");
}

/// A play run's harness lets players in with Context.Join (record/run.rs install_players, services/players.rs join): the run's own
/// player from the run's client profile, made once and the same while it is in, made anew after it left; another from a profile
/// of its own (a table or JSON text), whose answers are its own, given the lowest free UserId when it sets none; a user in the
/// game and the run's sections refused. Context.Leave lets a player go at the next frame's network step, the run's own with no
/// argument. Each join fires PlayerAdded.
#[test]
fn a_harness_lets_players_in_and_out() {
    let profile = crate::client_profile::ClientProfile::parse(r#"{"identity":{"name":"Owner","userId":5},"ownership":{"gamePasses":[1]}}"#).unwrap();
    let options = Options { mode: "play".into(), run_context: RunContext::Server, local_player: false, profile, ..Options::default() };
    let engine = Engine::new(options).expect("engine");
    let lua = Lua::new();
    engine_lua::start(&lua, &engine).expect("start");
    let lines = run_in(
        &lua,
        &engine,
        r#"
        local Players = game:GetService("Players")
        local MS = game:GetService("MarketplaceService")
        local Added = {}
        Players.PlayerAdded:Connect(function(P) table.insert(Added, P.Name .. "=" .. P.UserId) end)
        local Owner = Context.Join()
        print("own", Owner.Name, Owner.UserId, Owner.Parent == Players, Context.Join() == Owner, #Owner:GetChildren())
        local Guest = Context.Join({ identity = { name = "Guest" }, ownership = { gamePasses = { 2 } }, localization = { countryRegion = "SE" }, policy = { AreAdsAllowed = false } })
        local Plain = Context.Join({ identity = { name = "Plain" } })
        local Json = Context.Join('{"identity":{"name":"Json","userId":9}}')
        print("ids", Guest.UserId, Plain.UserId, Json.Name, Json.UserId)
        print("owns", MS:UserOwnsGamePassAsync(5, 1), MS:UserOwnsGamePassAsync(5, 2), MS:UserOwnsGamePassAsync(Guest.UserId, 2), MS:UserOwnsGamePassAsync(Guest.UserId, 1), MS:UserOwnsGamePassAsync(Plain.UserId, 2),
            game:GetService("LocalizationService"):GetCountryRegionForPlayerAsync(Guest), game:GetService("LocalizationService"):GetCountryRegionForPlayerAsync(Plain),
            game:GetService("PolicyService"):GetPolicyInfoForPlayerAsync(Guest).AreAdsAllowed, game:GetService("PolicyService"):GetPolicyInfoForPlayerAsync(Plain).AreAdsAllowed)
        print("dup", select(2, pcall(Context.Join, { identity = { userId = 5 } })))
        print("device", select(2, pcall(Context.Join, { device = { kind = "phone" } })))
        print("locale", select(2, pcall(Context.Join, { localization = { robloxLocaleId = "de-de" } })))
        print("bad", select(2, pcall(Context.Join, 5)), select(2, pcall(Context.Leave, workspace)))
        task.wait()
        print("added", table.concat(Added, " "))
        Context.Leave(Guest)
        print("still", Guest.Parent == Players)
        task.wait()
        print("gone", Guest.Parent, select(2, pcall(Context.Leave, Guest)))
        Context.Leave()
        task.wait()
        print("own gone", Owner.Parent)
        local Again = Context.Join()
        print("again", Again ~= Owner, Again.Name, Again.UserId, Again.Parent == Players)
        "#,
        0.2,
    );
    let printed: Vec<&str> = lines.iter().filter_map(|line| line.strip_prefix("print: ")).collect();
    let join = "Context.Join: ";
    assert_eq!(printed[0], "own Owner 5 true true 3", "{lines:?}");
    assert_eq!(printed[1], "ids 1 2 Json 9", "{lines:?}");
    assert_eq!(printed[2], "owns true false true false false SE US false true", "{lines:?}");
    assert!(printed[3].contains(&format!("{join}user 5 is in the game already (Owner)")), "{lines:?}");
    assert!(printed[4].contains(&format!("{join}device is the run's, not a player's")), "{lines:?}");
    assert!(printed[5].contains(&format!("{join}localization.robloxLocaleId is the run's")), "{lines:?}");
    assert!(printed[6].contains("a client profile (a table or JSON text) expected") && printed[6].contains("Context.Leave: a Player expected"), "{lines:?}");
    assert_eq!(&printed[7..9], ["added Owner=5 Guest=1 Plain=2 Json=9", "still true"], "{lines:?}");
    assert!(printed[9].starts_with("gone nil ") && printed[9].contains("Context.Leave: Guest is not in the game"), "{lines:?}");
    assert_eq!(&printed[10..], ["own gone nil", "again true Owner 5 true"], "{lines:?}");
}

/// What follows a wait in a test script runs and is checked: the helper steps frames until the script ends (an assert after a
/// wait past the helper's clock used to pass unchecked, the call left waiting).
#[test]
#[should_panic(expected = "checked after the wait")]
fn a_test_script_is_checked_after_it_waits() {
    run(RunContext::Server, "task.wait(1) assert(false, 'checked after the wait')", 0.1);
}

/// A departing player's scene: a Player "Leaver" in Players (on a server, with the containers a joining player gets) and a
/// Model "Body" with a Humanoid and two anchored parts in the Workspace, the player's Character when `Character` is true; then
/// `Leave` (a statement) makes it leave. The script records the events a script sees, in the order they fire, and prints them
/// a frame on (`order ...`), what the player and the body hold in the leaving thread (`same thread ...`) and a frame on, and
/// when (time from the leave) the body and the player were destroyed six seconds on (`destroyed <body> <player>`, -1: not).
const LEAVING_SCENE: &str = r#"
local Players = game:GetService("Players")
local Order = {}
local Player = Context.Join({ identity = { name = "Leaver", userId = 5 } })
local Body = Instance.new("Model")
Body.Name = "Body"
Instance.new("Humanoid").Parent = Body
for I = 1, 2 do
	local Part = Instance.new("Part")
	Part.Anchored = true
	Part.Position = Vector3.new(300, I * 4, 0)
	Part.Parent = Body
end
Body.Parent = workspace
if Character then
	Player.Character = Body
end
task.wait()
local function Mine(X)
	return X == Player or X == Body or X.Parent == Player
end
local function Note(Text)
	table.insert(Order, Text)
end
Players.DescendantRemoving:Connect(function(X) if Mine(X) then Note("Players.DescendantRemoving " .. X.Name) end end)
game.DescendantRemoving:Connect(function(X) if Mine(X) then Note("game.DescendantRemoving " .. X.Name) end end)
workspace.DescendantRemoving:Connect(function(X) if Mine(X) then Note("Workspace.DescendantRemoving " .. X.Name) end end)
workspace.ChildRemoved:Connect(function(X) if Mine(X) then Note("Workspace.ChildRemoved " .. X.Name) end end)
Player.CharacterRemoving:Connect(function(X) Note("CharacterRemoving " .. X.Name) end)
Body.AncestryChanged:Connect(function(X, Parent) if X == Body then Note("Body.AncestryChanged " .. tostring(Parent)) end end)
Player:GetPropertyChangedSignal("Character"):Connect(function() Note("Character " .. tostring(Player.Character)) end)
Player.Destroying:Connect(function() if #Order < 30 then Note("Leaver.Destroying") end end)
Players.PlayerRemoving:Connect(function(X) Note("PlayerRemoving " .. X.Name) end)
Players.ChildRemoved:Connect(function(X) if Mine(X) then Note("Players.ChildRemoved " .. X.Name) end end)
Player.AncestryChanged:Connect(function(X, Parent) if X == Player then Note("Leaver.AncestryChanged " .. tostring(Parent)) end end)
Player.Changed:Connect(function(Property) if Property == "Parent" then Note("Leaver.Changed Parent") end end)
local Gone = { Body = -1, Player = -1 }
local Left = time()
Leave
print("same thread", Player.Parent, Player.Character, Body.Parent)
Body.Destroying:Connect(function() Gone.Body = time() - Left end)
Player.Destroying:Connect(function() Gone.Player = time() - Left end)
task.wait()
print("order " .. table.concat(Order, ", "))
print("after", Player.Parent, Player.Character, Body.Parent)
task.wait(6)
print("destroyed", string.format("%.2f %.2f", Gone.Body, Gone.Player))
"#;

/// Runs [`LEAVING_SCENE`] with `leave` (the statement) on a fresh engine of `run_context`, the body the player's Character or
/// not, the place's Workspace.PlayerCharacterDestroyBehavior `behavior` (None: as the reflection's default leaves it), then
/// `after` (more statements, the scene's locals in reach).
#[inline(never)]
fn leaving(run_context: RunContext, leave: &str, character: bool, behavior: Option<&str>, after: &str) -> Vec<String> {
    let (lua, engine) = start(run_context);
    if let Some(behavior) = behavior {
        let workspace = engine.world().workspace;
        let name = engine.reflection.name_id("PlayerCharacterDestroyBehavior").unwrap();
        let item = engine.reflection.enum_item("PlayerCharacterDestroyBehavior", behavior).unwrap();
        super::instance::raw_set_silent(&mut engine.state.borrow_mut(), &engine.reflection, workspace, name, super::value::Value::EnumItem(item));
    }
    let source = format!("local Character = {character}\n{}\n{after}", LEAVING_SCENE.replace("\nLeave\n", &format!("\n{leave}\n")));
    run_in(&lua, &engine, &source, 7.0)
}

/// The scene of [`LEAVING_SCENE`] up to the leave, its player and body
#[inline(never)]
fn leaving_scene(character: bool) -> (Lua, Rc<Engine>, super::InstanceId, super::InstanceId) {
    let (lua, engine) = start(RunContext::Server);
    let source = format!("game:GetService('Players').CharacterAutoLoads = false\nlocal Character = {character}\n{}", LEAVING_SCENE.split("\nlocal function Mine").next().unwrap());
    run_in(&lua, &engine, &source, 0.1);
    let players = crate::services::find_service(&engine, engine.world().game, "Players").unwrap();
    let workspace = engine.world().workspace;
    let (player, body) = {
        let state = engine.state.borrow();
        (state.dom.find_child(players, b"Leaver").unwrap(), state.dom.find_child(workspace, b"Body").unwrap())
    };
    (lua, engine, player, body)
}

/// What a server's script sees when a player leaves Players (Parent = nil here, Kick and Destroy below), as measured in 0.747
/// play sessions of one server and four clients (services/players.rs): Players' DescendantRemoving of the player, then the
/// player's CharacterRemoving, its character leaving the Workspace and Character becoming nil, then the rest of the player's
/// DescendantRemoving events, PlayerRemoving, and the player's own removal events, all done in the leaving thread; the
/// player's Parent locked; the character destroyed a second on and the Player five. The character used to stay in the
/// Workspace with Character still set, and PlayerRemoving fired last.
#[test]
fn a_leaving_players_character_leaves_with_it_and_is_destroyed_a_second_on() {
    let lines = leaving(
        RunContext::Server,
        "Player.Parent = nil",
        true,
        None,
        r#"print("locked", select(2, pcall(function() Player.Parent = Players end)))
        print("body", Body.Parent, #Body:GetChildren(), select(2, pcall(function() Body.Parent = workspace end)))"#,
    );
    let order = "print: order Players.DescendantRemoving Leaver, CharacterRemoving Body, Workspace.DescendantRemoving Body, \
        game.DescendantRemoving Body, Workspace.ChildRemoved Body, Body.AncestryChanged nil, Character nil, game.DescendantRemoving Leaver, \
        Players.DescendantRemoving StarterGear, game.DescendantRemoving StarterGear, Players.DescendantRemoving Backpack, \
        game.DescendantRemoving Backpack, PlayerRemoving Leaver, Players.ChildRemoved Leaver, Leaver.AncestryChanged nil, Leaver.Changed Parent";
    for wanted in [
        "print: same thread nil nil nil",
        order,
        "print: after nil nil nil",
        "print: destroyed 1.00 5.00",
        "print: locked The Parent property of Leaver is locked, current parent: NULL, new parent Players",
        "print: body nil 0 The Parent property of Body is locked, current parent: NULL, new parent Workspace",
    ] {
        assert!(has(&lines, wanted), "{wanted}: {lines:?}");
    }
}

/// Kick and Destroy make the player leave the same way: Kick about a second on (the scene waits for it, then counts from the
/// leave), Destroy in the call, the player's Destroying first; a player whose Character is nil leaves with no
/// CharacterRemoving, its model left where it is.
#[test]
fn kick_and_destroy_take_the_character_with_the_player() {
    let order = "CharacterRemoving Body, Workspace.DescendantRemoving Body, game.DescendantRemoving Body, Workspace.ChildRemoved Body, \
        Body.AncestryChanged nil, Character nil, game.DescendantRemoving Leaver";
    let kicked = leaving(RunContext::Server, r#"Player:Kick("bye") while Player.Parent do task.wait() end Left = time()"#, true, None, "");
    for wanted in [
        "print: same thread nil nil nil".to_string(),
        format!("print: order Players.DescendantRemoving Leaver, {order}, Players.DescendantRemoving StarterGear"),
        "print: after nil nil nil".to_string(),
        "print: destroyed 1.00 5.00".to_string(),
    ] {
        assert!(kicked.iter().any(|line| line.starts_with(&wanted)), "{wanted}: {kicked:?}");
    }
    // (the player's children are destroyed too: their DescendantRemoving handlers find them parentless, so the scene leaves them out)
    let destroyed = leaving(RunContext::Server, "Player:Destroy()", true, None, "");
    for wanted in [
        "print: same thread nil nil nil".to_string(),
        format!("print: order Leaver.Destroying, Players.DescendantRemoving Leaver, {order}, PlayerRemoving Leaver, Players.ChildRemoved Leaver"),
        // (the player is destroyed already: only the body is, a second on)
        "print: destroyed 1.00 -1.00".to_string(),
    ] {
        assert!(destroyed.iter().any(|line| line.starts_with(&wanted)), "{wanted}: {destroyed:?}");
    }
    let plain = leaving(RunContext::Server, "Player.Parent = nil", false, None, r#"print("body", Body.Parent)"#);
    for wanted in ["print: same thread nil nil Workspace", "print: destroyed -1.00 5.00", "print: body Workspace"] {
        assert!(has(&plain, wanted), "{wanted}: {plain:?}");
    }
    assert!(plain.iter().any(|line| line.starts_with("print: order Players.DescendantRemoving Leaver, game.DescendantRemoving Leaver, ")), "{plain:?}");
}

/// A place whose Workspace.PlayerCharacterDestroyBehavior is Disabled keeps a departed player's character and the Player:
/// both only leave (the character unparented, the player's Parent locked), as measured; Enabled is the default's way.
#[test]
fn a_place_that_disables_the_destroy_keeps_departed_characters() {
    let lines = leaving(
        RunContext::Server,
        "Player.Parent = nil",
        true,
        Some("Disabled"),
        r#"print("locked", select(2, pcall(function() Player.Parent = Players end)))
        print("body", Body.Parent, #Body:GetChildren(), pcall(function() Body.Parent = workspace end))"#,
    );
    for wanted in [
        "print: same thread nil nil nil",
        "print: destroyed -1.00 -1.00",
        "print: locked The Parent property of Leaver is locked, current parent: NULL, new parent Players",
        "print: body nil 3 true",
    ] {
        assert!(has(&lines, wanted), "{wanted}: {lines:?}");
    }
    let enabled = leaving(RunContext::Server, "Player.Parent = nil", true, Some("Enabled"), "");
    assert!(has(&enabled, "print: destroyed 1.00 5.00"), "{enabled:?}");
}

/// What a client sees of another player leaving (a harness's Player): the character's removal first, then CharacterRemoving
/// and Character's change, then (Destroy) the player's Destroying, then its own removal events with PlayerRemoving before
/// ChildRemoved; nothing is destroyed later (the server's destroys never reach a client), as measured.
#[test]
fn a_client_sees_the_character_leave_before_the_players_events() {
    let order = "Workspace.DescendantRemoving Body, game.DescendantRemoving Body, Workspace.ChildRemoved Body, Body.AncestryChanged nil, \
        CharacterRemoving Body, Character nil";
    let lines = leaving(RunContext::Client, "Player.Parent = nil", true, None, "");
    for wanted in [
        "print: same thread nil nil nil".to_string(),
        format!(
            "print: order {order}, Players.DescendantRemoving Leaver, game.DescendantRemoving Leaver, PlayerRemoving Leaver, Players.ChildRemoved Leaver, \
            Leaver.AncestryChanged nil, Leaver.Changed Parent"
        ),
        "print: destroyed -1.00 -1.00".to_string(),
    ] {
        assert!(has(&lines, &wanted), "{wanted}: {lines:?}");
    }
    let destroyed = leaving(RunContext::Client, "Player:Destroy()", true, None, "");
    let wanted = format!("print: order {order}, Leaver.Destroying, Players.DescendantRemoving Leaver, game.DescendantRemoving Leaver, PlayerRemoving Leaver");
    assert!(destroyed.iter().any(|line| line.starts_with(&wanted)), "{wanted}: {destroyed:?}");
}

/// The work clock: a script's leave pays for the character's removal what removing that model costs (its reparent's prices),
/// no more and no less; Kick's leave and the destroys after it are the engine's own step, so a kicked player's character costs
/// the run nothing.
#[test]
fn a_leaving_players_character_costs_what_its_removal_does() {
    let work = |engine: &Engine| engine.state.borrow().sched.work_total();
    let spent = |engine: &Rc<Engine>, id| {
        let before = work(engine);
        engine_lua::instance::set_parent(engine, id, None).unwrap();
        work(engine) - before
    };
    let (_lua, with, player, _) = leaving_scene(true);
    let leave_with = spent(&with, player);
    let (_lua, without, player, body) = leaving_scene(false);
    let (leave_alone, body_alone) = (spent(&without, player), spent(&without, body));
    assert!(body_alone > 0.0 && (leave_with - (leave_alone + body_alone)).abs() < 1e-12, "{leave_with} where {leave_alone} + {body_alone}");

    let kicked = |character: bool| {
        let (lua, engine, _, _) = leaving_scene(character);
        let before = work(&engine);
        run_in(&lua, &engine, r#"game:GetService("Players").Leaver:Kick()"#, 6.5);
        work(&engine) - before
    };
    let (with, without) = (kicked(true), kicked(false));
    assert!((with - without).abs() < 1e-12, "a kick's leave and destroys: {with} with the character, {without} without");
}

/// Kick leaves the player where it is for about a second, as a 0.747 server whose client ran in a process of its own (and a
/// client busy for four seconds, or reading its replication a second late, the same): its Parent, Character and place in
/// GetPlayers stay, a second Kick changes nothing, and it leaves at the network step of the frame after the first that starts
/// more than a second after the call, 62 frames at 60 Hz (services/players.rs kick). It used to leave at the next resumption
/// point.
#[test]
fn a_kicked_player_leaves_about_a_second_on() {
    let lines = run(
        RunContext::Server,
        r#"
local Players = game:GetService("Players")
local Player = Context.Join({ identity = { name = "Leaver" } })
local Body = Instance.new("Model")
Body.Name = "Body"
Body.Parent = workspace
Player.Character = Body
local Frame = 0
game:GetService("RunService").Heartbeat:Connect(function() Frame += 1 end)
local Removing
Players.PlayerRemoving:Connect(function(X) if X == Player then Removing = Frame end end)
task.wait()
task.wait()
local F0, T0 = Frame, time()
Player:Kick("bye")
print("in the call", Player.Parent, Player.Character)
local During
while Player.Parent ~= nil do
	task.wait()
	if Frame - F0 == 10 then
		Player:Kick("again")
		During = string.format("%s %s %s %s", tostring(Player.Parent), tostring(Player.Character), tostring(Body.Parent), tostring(table.find(Players:GetPlayers(), Player) ~= nil))
	end
end
print("during", During)
print(string.format("left %d %.3f", Frame - F0, time() - T0))
task.wait()
print("removing", Removing - F0)
"#,
        3.0,
    );
    for wanted in ["print: in the call Players Body", "print: during Players Body Workspace true", "print: left 62 1.033", "print: removing 62"] {
        assert!(has(&lines, wanted), "{wanted}: {lines:?}");
    }
}

/// A server's leave destroys the player's PlayerGui after the character's step and before the rest of the player's
/// DescendantRemoving events (measured: its Destroying, then its removal events), while the Backpack and StarterGear stay in
/// the departed player; a joining player's containers come in a 0.747 server's order, StarterGear, Backpack, PlayerGui. The
/// PlayerGui used to stay, and the containers came Backpack first.
#[test]
fn a_servers_leave_destroys_the_players_gui() {
    let lines = run(
        RunContext::Server,
        r#"
local Players = game:GetService("Players")
local Player = Context.Join({ identity = { name = "Leaver" } })
local Names = {}
for _, Child in Player:GetChildren() do table.insert(Names, Child.Name) end
print("containers", table.concat(Names, " "))
local Gui, Pack, Gear = Player.PlayerGui, Player.Backpack, Player.StarterGear
local Order = {}
local function Tag(X) return if X == Player then "Leaver" elseif X == Gui then "PlayerGui" elseif X == Pack then "Backpack" elseif X == Gear then "StarterGear" else nil end
for _, Pair in { { "Leaver", Player }, { "Players", Players }, { "game", game } } do
	Pair[2].DescendantRemoving:Connect(function(X) if Tag(X) then table.insert(Order, Pair[1] .. ".DescendantRemoving " .. Tag(X)) end end)
end
Player.ChildRemoved:Connect(function(X) table.insert(Order, "Leaver.ChildRemoved " .. (Tag(X) or X.Name)) end)
Gui.Destroying:Connect(function() table.insert(Order, "PlayerGui.Destroying") end)
Gui.AncestryChanged:Connect(function(X, P) if X == Gui then table.insert(Order, "PlayerGui.AncestryChanged " .. tostring(P)) end end)
Players.PlayerRemoving:Connect(function() table.insert(Order, "PlayerRemoving") end)
task.wait()
Player.Parent = nil
task.wait()
print("order " .. table.concat(Order, ", "))
print("after", Gui.Parent, Pack.Parent, Gear.Parent)
"#,
        0.2,
    );
    for wanted in [
        "print: containers StarterGear Backpack PlayerGui",
        "print: order Players.DescendantRemoving Leaver, PlayerGui.Destroying, Leaver.DescendantRemoving PlayerGui, Players.DescendantRemoving PlayerGui, \
        game.DescendantRemoving PlayerGui, Leaver.ChildRemoved PlayerGui, PlayerGui.AncestryChanged nil, game.DescendantRemoving Leaver, \
        Players.DescendantRemoving StarterGear, game.DescendantRemoving StarterGear, Players.DescendantRemoving Backpack, game.DescendantRemoving Backpack, \
        PlayerRemoving",
        "print: after nil Leaver Leaver",
    ] {
        assert!(has(&lines, wanted), "{wanted}: {lines:?}");
    }
}

/// A script's Character writes, as a 0.747 server and client measured them (services/players.rs set_character). `Prepare`:
/// statements run before the writes (the engine and `Player` in reach). Each case prints its events in the order they fired.
const CHARACTER_WRITES: &str = r#"
local Players = game:GetService("Players")
local Player = Context.Join({ identity = { name = "P" } })
local Holder = Instance.new("Folder")
Holder.Name = "Holder"
Holder.Parent = game:GetService("ReplicatedStorage")
local function Model(Name, Parent) local M = Instance.new("Model") M.Name = Name M.Parent = Parent return M end
local Order = {}
local function Note(Text) table.insert(Order, Text) end
local Removed, Gone = {}, {}
local function Watch(M)
	M.AncestryChanged:Connect(function(X, P) if X == M then Note(M.Name .. ".AncestryChanged " .. tostring(P)) end end)
	M.Destroying:Connect(function() Gone[M.Name] = if Removed[M.Name] then time() - Removed[M.Name] else -1 end)
	return M
end
local M1 = Watch(Model("M1", workspace))
Player.Character = M1
task.wait()
Player.CharacterRemoving:Connect(function(X) Removed[X.Name] = time() Note("CharacterRemoving " .. X.Name) end)
Player.CharacterAdded:Connect(function(X) Note("CharacterAdded " .. X.Name) end)
Player.Changed:Connect(function(P) if P == "Character" then Note("Changed Character") end end)
Player:GetPropertyChangedSignal("Character"):Connect(function() Note("Character " .. tostring(Player.Character)) end)
workspace.ChildRemoved:Connect(function(X) Note("Workspace.ChildRemoved " .. X.Name) end)
local function Case(Label, Act)
	Act()
	local Thread = tostring(Player.Character)
	task.wait()
	print(Label .. " [" .. table.concat(Order, ", ") .. "] " .. Thread)
	table.clear(Order)
end
Case("replace", function() Player.Character = Watch(Model("M2", workspace)) print("same thread", M1.Parent) end)
Case("same", function() Player.Character = Player.Character end)
Case("elsewhere", function() Player.Character = Watch(Model("M3", Holder)) end)
Case("nil", function() Player.Character = nil end)
Case("parentless", function() Player.Character = Watch(Model("M4", nil)) end)
Case("from parentless", function() Player.Character = Watch(Model("M5", workspace)) end)
Case("destroyed", function() Player.Character:Destroy() Player.Character = Watch(Model("M6", workspace)) end)
task.wait(1.5)
local Times = {}
for _, Name in { "M1", "M2", "M3", "M4", "M5" } do table.insert(Times, Name .. " " .. (if Gone[Name] then string.format("%.2f", Gone[Name]) else "-")) end
print("destroyed " .. table.concat(Times, ", "))
"#;

/// A script's write of Character on a server takes the old character out (its removal events between CharacterRemoving and
/// CharacterAdded, done in the writing thread) and destroys it a second on, wherever it was, parentless too; CharacterAdded
/// fires before Changed; the same value fires nothing. Measured in 0.747 play sessions (a server and two clients, each case
/// twice). Character used to change alone, CharacterAdded after Changed.
#[test]
fn a_servers_character_write_takes_the_old_character_out() {
    let lines = run(RunContext::Server, CHARACTER_WRITES, 3.0);
    for wanted in [
        "print: same thread nil",
        "print: replace [CharacterRemoving M1, Workspace.ChildRemoved M1, M1.AncestryChanged nil, CharacterAdded M2, Changed Character, Character M2] M2",
        "print: same [] M2",
        "print: elsewhere [CharacterRemoving M2, Workspace.ChildRemoved M2, M2.AncestryChanged nil, CharacterAdded M3, Changed Character, Character M3] M3",
        "print: nil [CharacterRemoving M3, M3.AncestryChanged nil, Changed Character, Character nil] nil",
        "print: parentless [CharacterAdded M4, Changed Character, Character M4] M4",
        "print: from parentless [CharacterRemoving M4, CharacterAdded M5, Changed Character, Character M5] M5",
        "print: destroyed [Workspace.ChildRemoved M5, M5.AncestryChanged nil, CharacterRemoving M5, CharacterAdded M6, Changed Character, Character M6] M6",
        "print: destroyed M1 1.00, M2 1.00, M3 1.00, M4 1.00, M5 -1.00",
    ] {
        assert!(has(&lines, wanted), "{wanted}: {lines:?}");
    }
}

/// A place whose Workspace.PlayerCharacterDestroyBehavior is Disabled keeps a replaced character, unparented (measured on a
/// 0.747 server, as for a departed player's).
#[test]
fn a_place_that_disables_the_destroy_keeps_replaced_characters() {
    let (lua, engine) = start(RunContext::Server);
    let workspace = engine.world().workspace;
    let name = engine.reflection.name_id("PlayerCharacterDestroyBehavior").unwrap();
    let item = engine.reflection.enum_item("PlayerCharacterDestroyBehavior", "Disabled").unwrap();
    super::instance::raw_set_silent(&mut engine.state.borrow_mut(), &engine.reflection, workspace, name, super::value::Value::EnumItem(item));
    let lines = run_in(&lua, &engine, &format!("{CHARACTER_WRITES}\nprint(\"kept\", M1.Parent, #Holder:GetChildren())"), 3.0);
    for wanted in ["print: destroyed M1 -, M2 -, M3 -, M4 -, M5 -1.00", "print: kept nil 0"] {
        assert!(has(&lines, wanted), "{wanted}: {lines:?}");
    }
}

/// A client script's Character write fires CharacterRemoving, CharacterAdded and Changed as a server's does, and moves and
/// destroys nothing (measured in a 0.747 client, its own player and another's).
#[test]
fn a_clients_character_write_fires_its_events_and_moves_nothing() {
    let lines = run(RunContext::Client, CHARACTER_WRITES, 3.0);
    for wanted in [
        "print: same thread Workspace",
        "print: replace [CharacterRemoving M1, CharacterAdded M2, Changed Character, Character M2] M2",
        "print: same [] M2",
        "print: nil [CharacterRemoving M3, Changed Character, Character nil] nil",
        "print: destroyed M1 -, M2 -, M3 -, M4 -, M5 -1.00",
    ] {
        assert!(has(&lines, wanted), "{wanted}: {lines:?}");
    }
}

/// The work clock: a server script's Character write pays the old character's removal what that reparent costs (as a leave
/// does) on top of the write, and nothing for the old character's destroy a second on (the engine's own step).
#[test]
fn a_character_write_costs_the_old_characters_removal() {
    let scene = |held: bool| {
        let (lua, engine) = start(RunContext::Server);
        let source = format!(
            r#"
game:GetService("Players").CharacterAutoLoads = false
local Player = Context.Join({{ identity = {{ name = "P" }} }})
local function Model(Name) local M = Instance.new("Model") M.Name = Name local Part = Instance.new("Part") Part.Anchored = true Part.Parent = M M.Parent = workspace return M end
local Old, New = Model("Old"), Model("New")
if {held} then Player.Character = Old end
"#
        );
        run_in(&lua, &engine, &source, 0.1);
        let players = crate::services::find_service(&engine, engine.world().game, "Players").unwrap();
        let workspace = engine.world().workspace;
        let (player, old, new) = {
            let state = engine.state.borrow();
            (state.dom.find_child(players, b"P").unwrap(), state.dom.find_child(workspace, b"Old").unwrap(), state.dom.find_child(workspace, b"New").unwrap())
        };
        (lua, engine, player, old, new)
    };
    let work = |engine: &Engine| engine.state.borrow().sched.work_total();
    let write = |engine: &Rc<Engine>, player, new| {
        let before = work(engine);
        let character = engine.reflection.name_id("Character").unwrap();
        engine_lua::instance::script_set_property(engine, player, character, super::value::Value::Instance(new));
        work(engine) - before
    };
    let (with_lua, with, player, _, new) = scene(true);
    let replaced = write(&with, player, new);
    let (without_lua, without, player, old, new) = scene(false);
    let set = write(&without, player, new);
    let before = work(&without);
    engine_lua::instance::set_parent(&without, old, None).unwrap();
    let removal = work(&without) - before;
    assert!(removal > 0.0 && (replaced - (set + removal)).abs() < 1e-12, "{replaced} where {set} + {removal}");
    let idle = |lua: &Lua, engine: &Rc<Engine>| {
        let before = work(engine);
        let now = engine.state.borrow().sched.now;
        scheduler::run_until(lua, engine, now + 1.5).unwrap();
        work(engine) - before
    };
    let (after_with, after_without) = (idle(&with_lua, &with), idle(&without_lua, &without));
    assert!((after_with - after_without).abs() < 1e-12, "the destroy: {after_with} against {after_without}");
}

/// A script's write of a Character instance on a server is a spawn (services/players.rs respawn_backpack, reset_player_gui; measured
/// in 0.747 play sessions, tools/parity/probes/loopback/character_respawn.luau): a new Backpack with StarterPack's copies, then the
/// StarterGear's, before CharacterAdded (the old one destroyed, with what a script put in it); when the character is in the
/// DataModel, the PlayerGui's guis that reset on spawn copied again from StarterGui between CharacterAdded and Changed, all of
/// StarterGui's the first time. A parentless character gets the Backpack only, nil and the same value nothing. r-engine left both as
/// they were.
#[test]
fn a_servers_character_write_is_a_spawn() {
    let lines = run(
        RunContext::Server,
        r#"
        local Players = game:GetService("Players")
        local function Make(Class, Name, Parent) local X = Instance.new(Class) X.Name = Name X.Parent = Parent return X end
        Make("Tool", "PackTool", game:GetService("StarterPack"))
        Make("Folder", "PackFolder", game:GetService("StarterPack"))
        Make("ScreenGui", "Reset", game:GetService("StarterGui"))
        Make("ScreenGui", "Keep", game:GetService("StarterGui")).ResetOnSpawn = false
        Make("Folder", "GuiFolder", game:GetService("StarterGui"))
        local Player = Context.Join()
        Make("Tool", "GearTool", Player:FindFirstChildOfClass("StarterGear"))
        local Gui = Player:FindFirstChildOfClass("PlayerGui")
        local function Names(X)
            local Out = {}
            for _, Child in X:GetChildren() do table.insert(Out, Child.Name) end
            return table.concat(Out, ",")
        end
        local Order = {}
        Player.ChildAdded:Connect(function(X) table.insert(Order, "+" .. X.Name) end)
        Player.ChildRemoved:Connect(function(X) table.insert(Order, "-" .. X.Name) end)
        Player.CharacterAdded:Connect(function(X) table.insert(Order, "added " .. X.Name) end)
        Gui.ChildAdded:Connect(function(X) table.insert(Order, "gui+" .. X.Name) end)
        Gui.ChildRemoved:Connect(function(X) table.insert(Order, "gui-" .. X.Name) end)
        Player:GetPropertyChangedSignal("Character"):Connect(function() table.insert(Order, "changed") end)
        local function Case(Label, Value)
            local Pack = Player:FindFirstChildOfClass("Backpack")
            Make("Folder", "Extra", Pack)
            Player.Character = Value
            task.wait()
            print(Label, Player:FindFirstChildOfClass("Backpack") ~= Pack, Pack.Parent, Names(Player:FindFirstChildOfClass("Backpack")), Names(Gui), table.concat(Order, " "))
            table.clear(Order)
        end
        local function Model(Name, Parent) return Make("Model", Name, Parent) end
        Case("first", Model("M1", workspace))
        Case("again", Model("M2", game:GetService("ReplicatedStorage")))
        Case("same", Player.Character)
        Case("nil", nil)
        Case("parentless", Model("M3", nil))
        "#,
        0.5,
    );
    let printed: Vec<&str> = lines.iter().filter_map(|line| line.strip_prefix("print: ")).collect();
    assert_eq!(
        printed,
        [
            "first true nil PackTool,PackFolder,GearTool Reset,Keep,GuiFolder -Backpack +Backpack added M1 gui+Reset gui+Keep gui+GuiFolder changed",
            "again true nil PackTool,PackFolder,GearTool Keep,Reset,GuiFolder -Backpack +Backpack added M2 gui-GuiFolder gui-Reset gui+Reset gui+GuiFolder changed",
            "same false Player PackTool,PackFolder,GearTool,Extra Keep,Reset,GuiFolder ",
            "nil false Player PackTool,PackFolder,GearTool,Extra,Extra Keep,Reset,GuiFolder changed",
            "parentless true nil PackTool,PackFolder,GearTool Keep,Reset,GuiFolder -Backpack +Backpack added M3 changed",
        ],
        "{lines:?}"
    );
}

/// A server's StarterGui answers a client's core GUI calls with a warning (measured on a 0.747 server, service_answers.luau): the
/// arguments cast as a client casts them, then "StarterGui:SetCoreGuiEnabled must be called from a local script." and nothing
/// done, GetCoreGuiEnabled false after its warning, SetCore a warning and nothing. r-engine answered true and reported them missing.
#[test]
fn a_servers_core_gui_calls_warn() {
    let lines = run(
        RunContext::Server,
        r#"
        local SG = game:GetService("StarterGui")
        SG:SetCoreGuiEnabled(Enum.CoreGuiType.Chat, false)
        print(SG:GetCoreGuiEnabled(Enum.CoreGuiType.Chat), pcall(SG.SetCoreGuiEnabled, SG, 99, false))
        SG:SetCore("Nope", 1)
        "#,
        0.1,
    );
    let wanted: Vec<&str> = lines.iter().filter(|line| line.starts_with("print: ") || line.starts_with("warn: ")).map(String::as_str).collect();
    assert_eq!(
        wanted,
        [
            "warn: StarterGui:SetCoreGuiEnabled must be called from a local script.",
            "warn: StarterGui:GetCoreGuiEnabled must be called from a local script.",
            "print: false false Unable to cast double to CoreGuiType",
            "warn: StarterGui:SetCore must be called from a local script.",
        ],
        "{lines:?}"
    );
}

/// Lighting's time of day as a server and a client of Roblox 0.747 keep it (services/clock.rs): each write of
/// tests/data/lighting-time/probeN.luau (ClockTime, TimeOfDay, SetMinutesAfterMidnight, from TimeOfDay 13:42:36 as the place
/// stores it) reads back, and fires the change events, as simN.txt's lines say (NaN's text left out: the C library's)
#[test]
fn lighting_time_matches_the_sim() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/lighting-time");
    let nan = |line: &str| line.replace("-nan(ind)", "nan").replace("-nan", "nan");
    for probe in ["1", "2"] {
        let source = std::fs::read_to_string(dir.join(format!("probe{probe}.luau"))).unwrap();
        let sim = std::fs::read_to_string(dir.join(format!("sim{probe}.txt"))).unwrap();
        for (run_context, side) in [(RunContext::Server, "s"), (RunContext::Client, "c")] {
            let script = format!("game:GetService(\"Lighting\").TimeOfDay = \"13:42:36\"\ntask.wait()\n{source}\nRun(print, \"{side}\")");
            let lines: Vec<String> = run(run_context, &script, 5.0).iter().filter_map(|line| line.strip_prefix("print: ").map(nan)).collect();
            // (the client's start reads the server's last write in the session)
            let expected: Vec<String> = sim.lines().filter(|line| line.starts_with(&format!("{side} ")) && *line != "c start" && !line.starts_with("c start ")).map(nan).collect();
            let got: Vec<String> = lines.into_iter().filter(|line| !line.starts_with("c start ")).collect();
            assert_eq!(got, expected, "probe{probe} {side}");
        }
    }
}

/// HttpService's requests never leave a run: with the place's HttpEnabled off they raise Roblox's refusal, with it on what a
/// Roblox play server raises for a host that does not resolve (measured, Studio 0.748, services/mod.rs's HttpService)
#[test]
fn http_requests_answer_as_a_server_with_no_network() {
    for (enabled, expected) in [(false, "Http requests are not enabled. Enable via game settings"), (true, "HttpError: DnsResolve")] {
        let (lua, engine) = start(RunContext::Server);
        let http = super::services::get_service(&engine, engine.world().game, "HttpService").expect("HttpService");
        let name = engine.reflection.name_id("HttpEnabled").unwrap();
        super::instance::raw_set_silent(&mut engine.state.borrow_mut(), &engine.reflection, http, name, super::value::Value::Bool(enabled));
        let lines = run_in(&lua, &engine, r#"
            local Http = game:GetService("HttpService")
            print(select(2, pcall(function() return Http:GetAsync("https://example.com/") end)))
            print(select(2, pcall(function() return Http:PostAsync("http://127.0.0.1:9/", "x") end)))
            print(select(2, pcall(function() return Http:RequestAsync({ Url = "https://www.roblox.com/", Method = "GET" }) end)))
        "#, 0.1);
        let printed: Vec<&String> = lines.iter().filter(|line| line.starts_with("print: ")).collect();
        assert_eq!(printed, vec![&format!("print: {expected}"); 3], "HttpEnabled {enabled}");
    }
}

/// A place file's "Allow HTTP Requests" (HttpService.HttpEnabled, which no script can write) is the run's: a place snapshot
/// that saved it on lets the requests go on to their answer, one that saved it off (or does not say) leaves them refused
#[test]
fn a_place_snapshot_carries_its_http_setting() {
    let saved = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/http-enabled.rbxlx");
    let (lua, engine) = start(RunContext::Server);
    // (the service there before the snapshot, as in every run: the snapshot's service merges into it)
    super::services::get_service(&engine, engine.world().game, "HttpService").expect("HttpService");
    super::project::load_snapshot(&engine, &saved, engine.world().game).unwrap();
    let lines = run_in(&lua, &engine, r#"
        local Http = game:GetService("HttpService")
        print(select(2, pcall(function() return Http:GetAsync("https://example.com/") end)))
    "#, 0.1);
    assert!(lines.iter().any(|line| line == "print: HttpError: DnsResolve"), "{lines:?}");
    let (lua, engine) = start(RunContext::Server);
    let lines = run_in(&lua, &engine, r#"print(game:GetService("HttpService").HttpEnabled)"#, 0.1);
    assert!(lines.iter().any(|line| line == "print: false"), "{lines:?}");
}

/// A harness's request handler (Context.OnRequest, the one lua::stubs::on_request gives a host) answers HttpService's requests:
/// a response's Body for a 2xx code, `HTTP <code> (<reason>)` for another, RequestAsync's table; a string fails the request, nil
/// leaves it unanswered as before; a response that is not one is the harness's error; HttpEnabled off refuses before asking
#[test]
fn a_harness_answers_http_requests() {
    let (lua, engine) = start(RunContext::Server);
    let http = super::services::get_service(&engine, engine.world().game, "HttpService").expect("HttpService");
    let name = engine.reflection.name_id("HttpEnabled").unwrap();
    super::instance::raw_set_silent(&mut engine.state.borrow_mut(), &engine.reflection, http, name, super::value::Value::Bool(true));
    let on_request = LuaValue::Function(crate::lua::stubs::on_request(&lua).expect("OnRequest"));
    let lines = run_lines(
        &lua,
        &engine,
        r#"
        local Http = game:GetService("HttpService")
        local Seen = {}
        OnRequest(function(Request)
            table.insert(Seen, Request)
            if Request.Url == "https://mm.test/missing" then
                return { StatusCode = 404 }
            elseif Request.Url == "https://mm.test/limited" then
                return { StatusCode = 429, Body = "slow down" }
            elseif Request.Url == "https://mm.test/down" then
                return "HttpError: Timedout"
            elseif Request.Url == "https://mm.test/none" then
                return nil
            elseif Request.Url == "https://mm.test/bad" then
                return { StatusCode = "x" }
            end
            return { Body = '{"data":{"status":"queued"}}', Headers = { ["x-test"] = "1" } }
        end)
        local Frames = 0
        game:GetService("RunService").Heartbeat:Connect(function() Frames += 1 end)
        task.wait()
        local Before = Frames
        print("get", Http:GetAsync("https://mm.test/status", false, { Authorization = "test" }), Frames - Before)
        print("post", Http:PostAsync("https://mm.test/enqueue", "{}", Enum.HttpContentType.ApplicationJson, false, { Authorization = "test" }))
        print("text", Http:PostAsync("https://mm.test/text", "hi", Enum.HttpContentType.TextPlain))
        print("missing", pcall(Http.GetAsync, Http, "https://mm.test/missing"))
        print("limited", pcall(Http.PostAsync, Http, "https://mm.test/limited", "{}"))
        print("down", pcall(Http.GetAsync, Http, "https://mm.test/down"))
        print("none", pcall(Http.GetAsync, Http, "https://mm.test/none"))
        print("bad", pcall(Http.GetAsync, Http, "https://mm.test/bad"))
        local Missing = Http:RequestAsync({ Url = "https://mm.test/missing", Method = "post", Body = "x" })
        print("request", Missing.Success, Missing.StatusCode, Missing.StatusMessage, Missing.Body == "", next(Missing.Headers))
        local Ok = Http:RequestAsync({ Url = "https://mm.test/ok" })
        print("request ok", Ok.Success, Ok.StatusCode, Ok.StatusMessage, Ok.Body, Ok.Headers["x-test"])
        local Get, Post, Text, Request = Seen[1], Seen[2], Seen[3], Seen[9]
        print("seen", #Seen, Get.Service, Get.Method, Get.HttpMethod, Get.Url, Get.Headers.Authorization, Get.Body)
        print("seen post", Post.Method, Post.HttpMethod, Post.Body, Post.Headers["Content-Type"], Post.Headers.Authorization, Text.Headers["Content-Type"])
        print("seen request", Request.Method, Request.HttpMethod, Request.Body)
        "#,
        1.0,
        &[("OnRequest", on_request)],
    );
    let prints: Vec<&str> = lines.iter().filter_map(|line| line.strip_prefix("print: ")).collect();
    assert_eq!(
        prints,
        [
            "get {\"data\":{\"status\":\"queued\"}} 1",
            "post {\"data\":{\"status\":\"queued\"}}",
            "text {\"data\":{\"status\":\"queued\"}}",
            "missing false HTTP 404 (Not Found)",
            "limited false HTTP 429 (Too Many Requests)",
            "down false HttpError: Timedout",
            "none false HttpError: DnsResolve",
            "bad false HttpError: DnsResolve",
            "request false 404 Not Found true nil",
            "request ok true 200 OK {\"data\":{\"status\":\"queued\"}} 1",
            "seen 10 HttpService GetAsync GET https://mm.test/status test nil",
            "seen post PostAsync POST {} application/json test text/plain",
            "seen request RequestAsync POST x",
        ],
        "{lines:?}"
    );
    let errors: Vec<&String> = lines.iter().filter(|line| line.starts_with("error")).collect();
    assert!(errors.len() == 1 && errors[0].contains("an HTTP response's StatusCode"), "{errors:?}");
    // (off: refused, the handler not asked)
    let (lua, engine) = start(RunContext::Server);
    let on_request = LuaValue::Function(crate::lua::stubs::on_request(&lua).expect("OnRequest"));
    let lines = run_with(
        &lua,
        &engine,
        r#"
        local Asked = 0
        OnRequest(function() Asked += 1 return { Body = "x" } end)
        local Ok, Message = pcall(function() return game:GetService("HttpService"):GetAsync("https://mm.test/") end)
        print("off", Ok, Message, Asked)
        "#,
        0.1,
        &[("OnRequest", on_request)],
    );
    assert!(has(&lines, "print: off false Http requests are not enabled. Enable via game settings 0"), "{lines:?}");
}

/// A server run with HttpEnabled on and a harness's Context.Secret and Context.RevealSecret as the globals Secret and RevealSecret
fn secret_server(handler: bool) -> (Lua, Rc<Engine>, Vec<(&'static str, LuaValue)>) {
    let (lua, engine) = start(RunContext::Server);
    let http = super::services::get_service(&engine, engine.world().game, "HttpService").expect("HttpService");
    let name = engine.reflection.name_id("HttpEnabled").unwrap();
    super::instance::raw_set_silent(&mut engine.state.borrow_mut(), &engine.reflection, http, name, super::value::Value::Bool(true));
    let mut globals = vec![
        ("Secret", LuaValue::Function(crate::lua::secret::make_function(&lua).unwrap())),
        ("RevealSecret", LuaValue::Function(crate::lua::secret::reveal_function(&lua, &engine).unwrap())),
    ];
    if handler {
        globals.push(("OnRequest", LuaValue::Function(crate::lua::stubs::on_request(&lua).expect("OnRequest"))));
    }
    (lua, engine, globals)
}

/// A Secret's members, text, errors, and copies, as a live server has them (0.750.0.7502040, lua/secret.rs), and the harness's
/// Context.Secret and Context.RevealSecret. The value shows in no Output line.
#[test]
fn secrets_follow_a_live_server() {
    let (lua, engine, globals) = secret_server(false);
    let lines = run_with(
        &lua,
        &engine,
        r#"
        local Http = game:GetService("HttpService")
        local function Fails(Text, Function, ...)
            local Ok, Message = pcall(Function, ...)
            assert(not Ok and Message == Text, tostring(Message))
        end
        local function FailsAt(Pattern, Function)
            local Ok, Message = pcall(Function)
            assert(not Ok and string.find(tostring(Message), "^Test:%d+: " .. Pattern .. "$"), tostring(Message))
        end
        local S = Secret("r_engine_exact", "fake-root-value", "example.com")
        assert(typeof(S) == "Secret" and type(S) == "userdata" and tostring(S) == "Secret(r_engine_exact)" and getmetatable(S) == "The metatable is locked")
        local P = S:AddPrefix("Bearer ")
        assert(tostring(P) == "Bearer Secret(r_engine_exact)" and tostring(S) == "Secret(r_engine_exact)" and typeof(P) == "Secret" and not rawequal(P, S))
        local Both = S:AddPrefix("p1"):AddPrefix("p2"):AddSuffix("s1"):AddSuffix("s2")
        assert(tostring(Both) == "p2p1Secret(r_engine_exact)s1s2" and tostring(S:AddSuffix("s1"):AddPrefix("p1"):AddSuffix("s2"):AddPrefix("p2")) == "p2p1Secret(r_engine_exact)s1s2")
        assert(RevealSecret(Both) == "p2p1fake-root-values1s2" and RevealSecret(S) == "fake-root-value" and tostring(S:AddPrefix("")) == "Secret(r_engine_exact)")
        for _, Case in { { 1, "1" }, { 1.5, "1.5" }, { -0, "-0" }, { 1e20, "100000000000000000000" }, { 0.1, "0.1" }, { 1 / 0, "inf" }, { -1 / 0, "-inf" }, { 0 / 0, "nan" }, { 2 ^ 53, "9007199254740992" }, { 1e-7, "1e-07" } } do
            assert(tostring(S:AddPrefix(Case[1])) == Case[2] .. "Secret(r_engine_exact)", tostring(S:AddPrefix(Case[1])))
        end
        assert(tostring(S:AddSuffix(42)) == "Secret(r_engine_exact)42" and tostring(S:addPrefix("x"):addSuffix("y")) == "xSecret(r_engine_exact)y" and tostring(S:AddPrefix("a", "b")) == "aSecret(r_engine_exact)")
        for Name, Value in { table = {}, boolean = true, Secret = S } do
            FailsAt(`invalid argument #2 %(string expected, got {Name}%)`, function() S:AddPrefix(Value) end)
            FailsAt(`invalid argument #2 %(string expected, got {Name}%)`, function() S:AddSuffix(Value) end)
        end
        FailsAt("invalid argument #2 %(string expected, got nil%)", function() S:AddPrefix(nil) end)
        FailsAt("missing argument #2 %(string expected%)", function() S:AddPrefix() end)
        FailsAt("missing argument #2 %(string expected%)", function() S:AddSuffix() end)
        FailsAt("invalid argument #1 to 'AddPrefix' %(Secret expected, got string%)", function() S.AddPrefix("x") end)
        FailsAt("invalid argument #1 to 'AddPrefix' %(Secret expected, got nil%)", function() S.AddPrefix(nil, "x") end)
        FailsAt("invalid argument #1 to 'AddSuffix' %(Secret expected, got Instance%)", function() S.AddSuffix(workspace, "x") end)
        FailsAt("missing argument #1 to 'AddPrefix' %(Secret expected%)", function() S.AddPrefix() end)
        local Dotted = S.AddPrefix
        assert(tostring(Dotted(Secret("other", "v", "*"), "x")) == "xSecret(other)" and S.AddPrefix ~= S.AddPrefix and typeof(S.addSuffix) == "function")
        Fails("Name is not a valid member of Secret", function() return S.Name end)
        Fails("Value is not a valid member of Secret", function() return S.Value end)
        Fails("Foo is not a valid member of Secret", function() S.Foo = 1 end)
        Fails("AddPrefix is not a valid member of Secret", function() S.AddPrefix = 1 end)
        Fails("1 is not a valid member of Secret", function() S[1] = 1 end)
        Fails("Foo is not a valid member of Secret", function() return S:Foo() end)
        FailsAt("invalid argument #2 %(string expected, got number%)", function() return S[1] end)
        FailsAt("attempt to concatenate string with Secret", function() return "a" .. S end)
        FailsAt("attempt to concatenate Secret with string", function() return S .. "a" end)
        FailsAt("attempt to perform arithmetic %(add%) on Secret and number", function() return S + 1 end)
        FailsAt("attempt to compare Secret < Secret", function() return S < S end)
        FailsAt("invalid argument #1 to 'setmetatable' %(table expected, got Secret%)", function() setmetatable(S, {}) end)
        FailsAt("invalid argument #2 to 'format' %(string expected, got Secret%)", function() return string.format("%s", S) end)
        FailsAt("invalid value %(Secret%) at index 1 in table for 'concat'", function() return table.concat({ S }) end)
        assert(string.format("%*", S) == "Secret(r_engine_exact)" and `{S}` == "Secret(r_engine_exact)")
        local Same = Secret("r_engine_exact", "fake-root-value", "example.com")
        assert(not (S == S) and rawequal(S, S) and S ~= Same and S ~= S:AddPrefix(""))
        local Keyed = { [S] = 1 }
        assert(Keyed[S] == 1 and Keyed[Same] == nil and rawequal(next(Keyed), S))
        assert(Http:JSONEncode(S) == "null" and Http:JSONEncode({ a = S }) == '{"a":null}' and Http:JSONEncode({ 1, S, 2 }) == "[1,null,2]", Http:JSONEncode({ a = S }))
        assert(Http:JSONEncode({ [S] = 1 }) == '{"<Secret> (Secret(r_engine_exact))":1}', Http:JSONEncode({ [S] = 1 }))
        assert(Http:UrlEncode(S) == "Secret%28r%5Fengine%5Fexact%29")
        Fails("Secret is not a supported attribute type", function() workspace:SetAttribute("S", S) end)
        Fails("Unable to assign property Value. string expected, got Secret", function() Instance.new("StringValue").Value = S end)
        local Ok, Raised = pcall(error, S)
        assert(not Ok and rawequal(Raised, S))
        local Bindable = Instance.new("BindableFunction")
        Bindable.OnInvoke = function(...)
            return ...
        end
        local Copy, Table = Bindable:Invoke(P), Bindable:Invoke({ S })
        assert(typeof(Copy) == "Secret" and not rawequal(Copy, P) and tostring(Copy) == "Bearer Secret(r_engine_exact)" and RevealSecret(Copy) == "Bearer fake-root-value")
        assert(typeof(Table[1]) == "Secret" and not rawequal(Table[1], S) and RevealSecret(Table[1]) == "fake-root-value")
        local Event, Fired = Instance.new("BindableEvent"), nil
        Event.Event:Connect(function(Value) Fired = Value end)
        Event:Fire(S)
        task.wait()
        assert(typeof(Fired) == "Secret" and not rawequal(Fired, S) and tostring(Fired) == "Secret(r_engine_exact)")
        print(S)
        print("pre", S:AddPrefix("Bearer "):AddSuffix("!"), "post")
        warn(S)
        local function Refused(...)
            local Ok, Message = pcall(...)
            return if Ok then "made" else (string.match(tostring(Message), "Context%.%a+: .*$"))
        end
        print(Refused(Secret, "n", "v"))
        print(Refused(Secret, "n", "v", ""))
        print(Refused(Secret, 1, "v", "*"))
        print(Refused(Secret, "n", nil, "*"))
        print(Refused(RevealSecret, "fake-root-value"))
        "#,
        0.1,
        &globals,
    );
    assert!(lines.iter().all(|line| !line.contains("fake-root-value")), "{lines:?}");
    let shown: Vec<&String> = lines.iter().filter(|line| !line.starts_with("warn: argument #1 expects a string")).collect();
    assert_eq!(
        shown,
        [
            "print: Secret(r_engine_exact)",
            "print: pre Bearer Secret(r_engine_exact)! post",
            "warn: Secret(r_engine_exact)",
            "print: Context.Secret: a domain (a host, *.host or *) expected",
            "print: Context.Secret: a domain (a host, *.host or *) expected",
            "print: Context.Secret: a name (a string) expected",
            "print: Context.Secret: a value (a string) expected",
            "print: Context.RevealSecret: a Secret expected, got string",
        ],
        "{lines:?}"
    );
    // (UrlEncode's string parameter casts a Secret after the warning a live server gave)
    assert_eq!(lines.iter().filter(|line| line.starts_with("warn: argument #1 expects a string, but Secret was passed")).count(), 1, "{lines:?}");
}

/// HttpService:GetSecret raises a live server's error for a name it has none of (0.750.0.7502040). The requests take a Secret as a
/// header's value and as the Url and send it only to a host its domain takes, raising the server's error before the handler is
/// asked and before they yield, as they do for a missing Url or one that is no string or Secret. The handler gets the Secrets as
/// they were given. A request that holds no Secret is not checked.
#[test]
fn secrets_go_only_to_their_domains() {
    let (lua, engine, globals) = secret_server(true);
    let lines = run_with(
        &lua,
        &engine,
        r#"
        local Http = game:GetService("HttpService")
        local Seen = {}
        OnRequest(function(Request)
            table.insert(Seen, Request)
            return { Body = "answered" }
        end)
        print(pcall(Http.GetSecret, Http, "no_such_secret"))
        print(pcall(Http.GetSecret, Http, 1))
        print(pcall(Http.GetSecret, Http))
        print(pcall(Http.GetSecret, "r_engine_exact"))
        local Exact = Secret("exact", "fake-root-value", "example.com")
        local Wild = Secret("wild", "fake-wild-value", "*.Example.COM")
        local Any = Secret("any", "fake-any-value", "*")
        local function Sent(Options)
            local Done, Ok, Result
            task.spawn(function()
                Ok, Result = pcall(Http.RequestAsync, Http, Options)
                Done = true
            end)
            local Raised = Done
            while not Done do
                task.wait()
            end
            return if Ok then Result.StatusCode else `{Result} {if Raised then "at once" else "later"}`
        end
        local function Header(Url, Value)
            return Sent({ Url = Url, Headers = { Authorization = Value } })
        end
        local Bearer = Exact:AddPrefix("Bearer ")
        print("exact", Header("https://example.com/v1", Bearer), Header("https://WWW.Example.com:443/", Exact), Header("https://a.b.example.com/", Exact), Header("https://example.org/", Exact))
        print("wild", Header("https://example.com/", Wild), Header("https://a.b.example.com/", Wild), Header("https://example.org/", Wild))
        print("any", Header("https://example.org/", Any), Header("not a url", Any))
        print("two", Sent({ Url = "https://www.example.com/", Headers = { A = Wild, B = Exact } }), Sent({ Url = "https://a.example.com/", Headers = { A = Wild, B = Exact } }))
        print("url", Sent({ Url = Exact:AddPrefix("https://example.com/?k=") }), Sent({ Url = Exact:AddPrefix("https://example.org/?k=") }))
        print("body", Sent({ Url = "https://example.com/", Method = "POST", Body = Exact }))
        print("get", pcall(Http.GetAsync, Http, "https://example.com/", false, { Authorization = Exact }))
        print("get", pcall(Http.GetAsync, Http, "https://example.org/", false, { Authorization = Exact }))
        print("get url", pcall(Http.GetAsync, Http, Exact:AddPrefix("https://example.org/?k=")))
        print("post", pcall(Http.PostAsync, Http, "https://example.org/", "x", Enum.HttpContentType.TextPlain, false, { Authorization = Exact }))
        print("post data", pcall(Http.PostAsync, Http, "https://example.org/", Exact))
        local First, Url, Get, Post = Seen[1], Seen[8], Seen[9], Seen[10]
        print("seen", #Seen, rawequal(First.Headers.Authorization, Bearer), RevealSecret(First.Headers.Authorization) == "Bearer fake-root-value", First.Url)
        print("seen url", typeof(Url.Url), RevealSecret(Url.Url) == "https://example.com/?k=fake-root-value", rawequal(Get.Headers.Authorization, Exact), Post.Body)
        print("no url", Header(nil, Exact), Header(5, Any), Header({}, Any))
        print("no url body", Sent({ Method = "POST", Body = Any }), Sent({ Url = 5, Method = "POST", Body = Any }))
        print("get no url", pcall(Http.GetAsync, Http, nil, false, { Authorization = Any }))
        print("post url table", pcall(Http.PostAsync, Http, {}, "x", Enum.HttpContentType.TextPlain, false, { Authorization = Any }))
        print("no secret", #Seen, Sent({}), Sent({ Url = 5 }), #Seen)
        "#,
        1.0,
        &globals,
    );
    assert!(lines.iter().all(|line| !line.contains("fake-")), "{lines:?}");
    let prints: Vec<&str> = lines.iter().filter_map(|line| line.strip_prefix("print: ")).collect();
    let refused = "This secret cannot be used for a specified domain at once";
    assert_eq!(
        prints,
        [
            "false Can't find secret with given key",
            "false Can't find secret with given key",
            "false Argument 1 missing or nil",
            "false Expected ':' not '.' calling member function GetSecret",
            &format!("exact 200 200 {refused} {refused}"),
            &format!("wild 200 200 {refused}"),
            "any 200 200",
            &format!("two 200 {refused}"),
            &format!("url 200 {refused}"),
            "body Invalid request options, Body should be a string at once",
            "get true answered",
            "get false This secret cannot be used for a specified domain",
            "get url false This secret cannot be used for a specified domain",
            "post false This secret cannot be used for a specified domain",
            "post data true answered",
            "seen 10 true true https://example.com/v1",
            "seen url Secret true true Secret(exact)",
            "no url Invalid request options, Url is empty at once Invalid URL type, URL should be a string or secret. at once Invalid URL type, URL should be a string or secret. at once",
            "no url body Invalid request options, Url is empty at once Invalid URL type, URL should be a string or secret. at once",
            "get no url false Argument 1 missing or nil",
            "post url table false Invalid URL type, URL should be a string or secret.",
            "no secret 10 200 200 12",
        ],
        "{lines:?}"
    );
}

/// Context.Secret gives the run that secret: GetSecret(name) returns a new Secret of it on each call (two calls on a live server,
/// 0.750.0.7502040, were not rawequal), and a second Context.Secret of the name replaces it for later calls, the Secrets already
/// made keeping theirs. Other names raise, case-sensitively.
#[test]
fn a_harness_gives_the_run_its_secrets() {
    let (lua, engine, globals) = secret_server(true);
    let lines = run_with(
        &lua,
        &engine,
        r#"
        local Http = game:GetService("HttpService")
        OnRequest(function()
            return { Body = "answered" }
        end)
        local Given = Secret("r_engine_exact", "fake-first-value", "example.com")
        local A, B = Http:GetSecret("r_engine_exact"), Http:GetSecret("r_engine_exact")
        print(typeof(A), tostring(A), A == B, rawequal(A, B), rawequal(A, Given), RevealSecret(A) == "fake-first-value")
        print(pcall(Http.GetSecret, Http, "R_ENGINE_EXACT"))
        Secret("r_engine_exact", "fake-second-value", "*")
        local C = Http:GetSecret("r_engine_exact")
        print(RevealSecret(C) == "fake-second-value", RevealSecret(A) == "fake-first-value")
        print(pcall(Http.GetAsync, Http, "https://example.org/", false, { Authorization = C }))
        print(pcall(Http.GetAsync, Http, "https://example.org/", false, { Authorization = A }))
        "#,
        1.0,
        &globals,
    );
    assert!(lines.iter().all(|line| !line.contains("fake-")), "{lines:?}");
    let prints: Vec<&str> = lines.iter().filter_map(|line| line.strip_prefix("print: ")).collect();
    assert_eq!(
        prints,
        [
            "Secret Secret(r_engine_exact) false false false true",
            "false Can't find secret with given key",
            "true true",
            "true answered",
            "false This secret cannot be used for a specified domain",
        ],
        "{lines:?}"
    );
}

/// The client profile's joinData is what its player arrived with: its server's Player:GetJoinData (a copy each call, a harness's
/// SetJoinData first, a joined player's from its own profile) and its client's GetLocalPlayerTeleportData
#[test]
fn the_profile_gives_its_player_join_data() {
    let join = r#"{"identity":{"userId":5},"game":{"placeId":2,"privateServerId":"reserved-server-1"},"joinData":{"SourcePlaceId":1,"Members":[5,7],"TeleportData":{"Stage":"Stage1","Act":2,"Players":[5,7]}}}"#;
    let profile = crate::client_profile::ClientProfile::parse(join).unwrap();
    let options = Options { mode: "play".into(), run_context: RunContext::Server, local_player: false, profile: profile.clone(), ..Options::default() };
    let engine = Engine::new(options).expect("engine");
    let lua = Lua::new();
    engine_lua::start(&lua, &engine).expect("start");
    let set_join_data: LuaValue = lua.named_registry_value(crate::lua::stubs::SET_JOIN_DATA).expect("SetJoinData");
    let lines = run_with(
        &lua,
        &engine,
        r#"
        local Me = Context.Join()
        local Data = Me:GetJoinData()
        Data.TeleportData.Stage = "Changed"
        local Again = Me:GetJoinData()
        print("join", Again.SourcePlaceId, Again.Members[2], Again.TeleportData.Stage, Again.TeleportData.Act, #Again.TeleportData.Players, game.PlaceId, game.PrivateServerId)
        print("other", next(Context.Join({ identity = { userId = 6 } }):GetJoinData()))
        print("party", Context.Join({ identity = { userId = 7 }, joinData = { TeleportData = { Stage = "Stage1" } } }):GetJoinData().TeleportData.Stage)
        SetJoinData(Me, { TeleportData = { Stage = "Given" } })
        print("given", Me:GetJoinData().TeleportData.Stage)
        "#,
        0.1,
        &[("SetJoinData", set_join_data)],
    );
    for wanted in ["print: join 1 7 Stage1 2 2 2 reserved-server-1", "print: other nil", "print: party Stage1", "print: given Given"] {
        assert!(has(&lines, wanted), "{wanted}: {lines:?}");
    }
    let options = Options { mode: "play".into(), profile, ..Options::default() };
    let engine = Engine::new(options).expect("engine");
    let lua = Lua::new();
    engine_lua::start(&lua, &engine).expect("start");
    let lines = run_in(
        &lua,
        &engine,
        r#"
        local Teleport = game:GetService("TeleportService")
        local Data = Teleport:GetLocalPlayerTeleportData()
        Data.Stage = "Changed"
        print("client", Teleport:GetLocalPlayerTeleportData().Stage, Data.Act, next(game:GetService("Players").LocalPlayer:GetJoinData()))
        "#,
        0.1,
    );
    assert!(has(&lines, "print: client Stage1 2 nil"), "{lines:?}");
    let plain = run(RunContext::Client, r#"print("plain", game:GetService("TeleportService"):GetLocalPlayerTeleportData())"#, 0.0);
    assert!(has(&plain, "print: plain nil"), "{plain:?}");
}

/// Changing StarterPlayer.AvatarJointUpgrade_SerializedRollout at runtime immediately flips the joints built
/// by both CreateHumanoidModelFromDescription and LoadCharacter on the very next call (no yield), and
/// CreateHumanoidModelFromDescription reports asset fields only while non-empty.
#[test]
fn changing_avatar_joint_upgrade_at_runtime_switches_rigs_immediately() {
    let (lua, engine) = start(RunContext::Server);
    let starter = super::services::get_service(&engine, engine.world().game, "StarterPlayer").expect("StarterPlayer");
    let prop = engine.reflection.name_id("AvatarJointUpgrade_SerializedRollout").unwrap();
    let e = engine.clone();
    let set_rollout = engine_lua::lua_fn(&lua, move |_, state_name: String| {
        let item = e.reflection.enum_item("RolloutState", &state_name).expect("RolloutState item");
        super::instance::raw_set_silent(&mut e.state.borrow_mut(), &e.reflection, starter, prop, super::value::Value::EnumItem(item));
        Ok(())
    })
    .unwrap();
    let lines = run_with(
        &lua,
        &engine,
        r#"
        local Players = game:GetService("Players")
        Players.CharacterAutoLoads = false
        local Player = Context.Join()
        Player.CanLoadCharacterAppearance = false
        local function Counts(Model)
            local Anim, Motor = 0, 0
            for _, X in Model:GetDescendants() do
                if X:IsA("AnimationConstraint") then Anim += 1
                elseif X:IsA("Motor6D") then Motor += 1 end
            end
            return Anim, Motor
        end
        local function Check(Tag)
            local D = Players:CreateHumanoidModelFromDescriptionAsync(Instance.new("HumanoidDescription"), Enum.HumanoidRigType.R15)
            local da, dm = Counts(D)
            Player:LoadCharacter()
            local la, lm = Counts(Player.Character)
            print(Tag, da, dm, la, lm)
        end
        Check("default")
        SetRollout("Disabled")
        Check("disabled")
        SetRollout("Enabled")
        Check("enabled")
        local Desc = Instance.new("HumanoidDescription")
        Desc.Head = 12345
        Desc.HatAccessory = "99"
        Players:CreateHumanoidModelFromDescriptionAsync(Desc, Enum.HumanoidRigType.R15)
        Desc.Head = 0
        Desc.HatAccessory = ""
        Players:CreateHumanoidModelFromDescriptionAsync(Desc, Enum.HumanoidRigType.R15)
        "#,
        0.1,
        &[("SetRollout", LuaValue::Function(set_rollout))],
    );
    assert!(has(&lines, "print: default 15 0 15 0"), "{lines:?}");
    assert!(has(&lines, "print: disabled 0 15 0 15"), "{lines:?}");
    assert!(has(&lines, "print: enabled 15 0 15 0"), "{lines:?}");
    let missing_assets: Vec<&String> = lines.iter().filter(|line| line.contains("the description's assets:")).collect();
    assert_eq!(missing_assets.len(), 1, "asset warning only when non-empty: {lines:?}");
    assert!(missing_assets[0].contains("Head, HatAccessory"), "{missing_assets:?}");
}

/// HttpService:GetSecret in a run, which has no secrets, raises as in a place with none set: "Can't find secret with given key" for
/// any key (the empty one, a number's text), "Argument 1 missing or nil" for none (measured, Studio 0.748, a playing server and
/// client and the edit DataModel alike), and is no member the run reports as not emulated
#[test]
fn a_secret_read_raises_as_in_a_place_with_no_secrets() {
    let script = r#"
        local Http = game:GetService("HttpService")
        for _, key in { "growagame", "", 5 } do
            print(select(2, pcall(Http.GetSecret, Http, key)))
        end
        print(select(2, pcall(Http.GetSecret, Http)))
        print(select(2, pcall(Http.GetSecret, Http, nil)))
    "#;
    let missing = "print: Can't find secret with given key";
    let none = "print: Argument 1 missing or nil";
    for run_context in [RunContext::Server, RunContext::Client, RunContext::Edit] {
        let lines = run(run_context, script, 0.1);
        let printed: Vec<&str> = lines.iter().map(String::as_str).filter(|line| line.starts_with("print: ")).collect();
        assert_eq!(printed, [missing, missing, missing, none, none], "{run_context:?}: {lines:?}");
        assert!(!lines.iter().any(|line| line.contains("GetSecret is not emulated")), "{run_context:?}: {lines:?}");
    }
}
