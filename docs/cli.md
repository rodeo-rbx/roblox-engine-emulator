# Command-line reference (`r-engine`)

Complete CLI reference for `r-engine run`, `r-engine record`, `r-engine serve`, `r-engine profile` (`diff`, `report`, `try`, `view`, `render`) and `r-engine lune`. For a quick first run, see the [README](../README.md); for internal behavioral rules, see [engine.md](engine.md).

Run `r-engine --version` to print the build version, or pass `--help` / `-h` (also after `run` or `record`) for usage.

## Release install vs. source build defaults

An installed [release binary](building.md#release-binaries) runs standalone:
- Never implicitly reads `.env`, checkout snapshots, or local place data from the current directory or binary directory.
- Resolves the project from `--project`, else the folder of the `--rojo` file, else the parent of the first `--roots` entry, else the current directory. `--repo <dir>` supplies input data only (never relocating caches to `<dir>/.cache` or selecting host mode).
- Stores caches in the per-user `r-engine` cache directory (`R_INTERFACE_STATE_DIR` or `R_INTERFACE_CACHE_DIR` overrides; `serve --state-dir <dir>` overrides for a service and its workers). Environment paths (`R_INTERFACE_CLOCK`, `R_INTERFACE_ENGINE_DUMP`, etc.) resolve relative to the client's current directory before starting a standalone service.
- Writes unnamed profiles to `<state dir>/r-engine-profile`, boundary profiles to `<state dir>/r-engine-boundary.json`, `profile try` output to `<state dir>/what-if/<file>`, `profile diff` / `profile report` defaults to `<state dir>/r-engine-profile`, and spooled script output to `<state dir>/output` (deleted on exit). Explicit `--out` paths are used verbatim, and recording profiles stay inside the recording's output directory.
- `--version` and `--help` require no cache; commands that write files check state first and ask for `R_INTERFACE_STATE_DIR` if no cache location exists.
- `profile view` and `profile render` require the separate `r-engine-profile-view` binary from a workspace source build. Manifest bundles require `R_ENGINE_ASSET_WORKER`.

Source checkout builds and library hosts keep their checkout-local `.cache` and host defaults.

## Commands

```sh
r-engine record --harness path/to/Harness.luau --out out/scene --roots "game/shared;game/src" \
    --seconds 3 --fps 60 --context '{"Scenario":"demo"}' --assets-at ReplicatedStorage.Bundles --assets Models \
    [--animations <dir>]                             # Pre-fetched KeyframeSequences (<id>.rbxm, .rbxmx or .rbx)
    [--timing-check]                                 # Probe sub-frame os.clock sensitivity
r-object video out/scene/scene.rbxm --playback out/scene/playback.json --duration 3
r-engine run --harness path/to/Probe.luau --seconds 1     # JSON status + timestamped output (no recording)
r-engine run --harness path/to/Server.luau --run-context server --seconds 60   # Play-mode server (`@done` stops early)
r-engine run --batch jobs.json                            # Many runs in one process ("Batches" below); `--batch -` reads the jobs from standard input
r-engine record --service ...                             # Run via warm background service
r-engine record ... --profile                             # Print wall-time phase breakdown to stderr
r-engine run ... --profile boundary [--profile-out f.json]  # Price Luau-to-engine boundary crossings per call site
r-engine record ... --profile work,alloc,heap [--profile-out dir]  # Full profiling suite
r-engine profile diff before/profile after/profile        # Compare two profiles
r-engine profile try tools/what-if/nested-keys.luau       # Benchmark variants side by side
r-engine profile view before/profile after/profile        # Open interactive terminal profile viewer
r-engine profile render out/scene/profile --view all --out shots   # Render viewer tabs as PNGs
r-engine serve --status                                   # Inspect running services (--stop to shut down)
r-engine serve --warm --roots "game/shared;game/src" --assets-at ReplicatedStorage.Bundles --assets Models
```

**Batches:** `r-engine run --batch <jobs.json>` runs many independent runs in one process, on `workers` threads (as many as the machine's processors when not given; one, the jobs in their order, when the process has a host for `Context.HostCall`): `{"workers": 4, "jobs": [{"id": "a", "args": ["--harness", "A.luau", "--seconds", "1"]}, ...]}`. Each job is an `r-engine run` of its own in every way that shows: its own engine, VM and DataModel, the arguments an `r-engine run` takes, its own summary and exit code, and its own wall-clock cap when its arguments give `--max-wall-seconds` (with a host, every job has a cap unless a `0` turns it off: below). Every job's wall clock (`os.time`, `DateTime.now`, `tick`, LogService's timestamps in a run with a host) starts at the hour the batch started in, unless `R_INTERFACE_EPOCH` or a frozen clock sets one, so a job that starts later reads the same hour; the hour is the batch's alone: another batch, or a run outside the batch in the same process (a library host's own), takes the hour it starts in. The jobs share what the process read and compiled (module bytecode, parsed JSON, directory listings), which stay as they were read for the whole batch. The batch prints one line, `{"results": [{"id", "code", "wallSeconds", "summary"}, ...]}` in the jobs' order (a job whose arguments were refused has `"error"` and code 1 instead of a summary; a job that panicked, a bug, has its error too, and the jobs its worker did not reach say so; `"dependencies": true` on a job adds the files it read; `wallSeconds` is real time), and exits 0 once every job has ended, whatever their codes. `--service` beside `--batch` changes nothing: the batch runs in its own process.

`--batch -` reads the jobs from standard input instead of a file. A job's `"harness"` is its harness's text, given with the job: its `--harness <name.luau>` then only names the harness (the module is named by the file's stem, as a file's would be) and no file is read. A caller that makes its harnesses up, as `tools/parity/run.mjs` does for its probes, therefore writes no file at all for a batch.

**Lune scripts (`r-engine lune`):** `r-engine lune <script.luau> [--] [args...]` runs a standalone Lune script, outside r-engine's engine and with no harness: its `require` gives Lune's seven core libraries (`@lune/fs`, `@lune/luau`, `@lune/process`, `@lune/roblox`, `@lune/serde`, `@lune/stdio`, `@lune/task`), `process.args` holds the arguments after the script, and its files run in r-engine's Luau VM, compiled to native code where the machine supports it. `print` writes to stdout and `warn` to stderr. The command exits with the code the script passes to `process.exit`, else 0, or 1 when the script raises an error; with no arguments it prints its usage and exits 2. `r-engine lune --batch <jobs.json>` runs `{"workers": 4, "jobs": [{"id": "a", "script": "a.luau", "args": ["x"]}, ...]}` on `workers` threads (as many as the machine's processors when not given). Its jobs share compiled bytecode, the output of `git show <hash>:<path>`, and the files and folders read by relative paths inside the current folder until a job writes, copies, moves or removes something there. It prints one line, `{"results": [{"id", "code", "wallSeconds", "output"}, ...]}` in the jobs' order (`output`: what the job printed, stdout and stderr together; `"trace": true` on a job adds `trace`, its read set: `cacheable`, `files`, `dirs`, `stats`, `env`, `gitShows`), and exits 0 once every job has ended.

## Harnesses and `Context`

A harness is a `ModuleScript` mounted at `ReplicatedStorage.RInterfaceFixtures.<name>` that returns either `function(Context)` or `{ Run = function(Context) ... end }`.

- **Sibling modules:** A folder named beside the harness (`Harness.luau` + `Harness/`) or the directory of `Harness/init.luau` mounts as children of the harness `ModuleScript`, so `require(script.Helper)` works. The harness module and the modules mounted under it are the harness's own, wherever they are moved afterwards, and so is a `Clone` of one (whoever clones it); a module made as the run goes on (`Instance.new`, `Context.Mount`) is the game's, as any other, and so is a loopback client's replicated copy of a server harness's module (the client's harness has its own, mounted on its side). The mark is the instance's, not its name's: `require(script.Helper)` finds `Helper` by name at each call, so a module that game code puts there in its place (a same-named replacement) is the game's, and the harness requiring it gets the game's copy. A harness that must have its own keeps the Instance: `local Helper = script.Helper` once, then `require(Helper)`. At identity 2, where the harness runs in the game's VM, game code that requires one of the harness's own modules gets a copy of its own, loaded as any module is, and never the harness's values (its entry functions, a helper it set up). That holds for a Script and a ModuleScript, while the harness is still loading too, and by instance or by path. The harness's code requiring one gets the harness's copy, wherever the module is. The exception is a require that game code schedules on the harness's thread (`task.spawn(require, Module)`, `coroutine.wrap(require)(Module)`), which is the thread a game function runs on when the harness calls it directly: it is required as the harness's and gets the harness's live copy ("What the harness's own choices expose" below). The game's modules the harness requires are the game's, one copy for both. What the harness hands the game's code itself is the harness's choice: see "Keeping the call the harness's" below.
- **Two-phase harnesses (`Prepare` + `Run`):** Return `{ Prepare = function(Context) ... end, Run = function(Context) ... end }` so the warm service can reuse a checkpoint across different scenarios. `Prepare` receives the `Context` without the `--context` fields, `Seconds` and `Fps` (`StandIn`, `ReadSource`, `Mount`, `Checkpoint` and the other members are there); when `Prepare` returns, `r-engine` checkpoints the VM, populates `--context`/`Seconds`/`Fps`, and calls `Run`. A `Prepare` that yields reaches no checkpoint at its end, and `Run` still follows it; in `r-engine run` it can checkpoint after its first yield with `Context.FrameCheckpoint()` (a server's boot that runs frames).
- **Clock and early exit:** Frame 0 samples once the harness starts, then the virtual clock advances at `--fps` for `--seconds` (`--mode play` by default: `RunService:IsRunning() == true`, `Stepped`/`Heartbeat`/render step each frame; `--mode edit` runs the edit clock). Printing an exact line `@done` ends the run cleanly after that frame (`"done": true` in summary).

### `Context` API

| Member | Behavior |
|---|---|
| `Context.Seconds`, `Context.Fps`, `<--context fields>` | Run duration, frame rate, and parsed JSON fields from `--context`. |
| `Context.StandIn(Module, Source)` | Replaces a `ModuleScript`'s source before it is first required (useful for mocking unavailable dependencies). |
| `Context.ReadSource(Script)` | Returns a `Script`'s, `LocalScript`'s or `ModuleScript`'s source text, whatever the harness's identity: the bytes and errors of an allowed `Source` read (its file, a JSON module's generated Luau, a stand-in's text, `""` for none). A game script (identity 2) may not read `Source` in a play run, so a harness reads it here and passes the text, or the reader, to the code that needs it: `Context.StandIn(script.Copy, Context.ReadSource(script.Original))`. A `--context` field of this name does not replace it. |
| `Context.Mount(Path, File)` | Mounts an absolute model file or directory at an instance path (same as `--mount Path=File`) and returns the mounted instance. |
| `Context.Checkpoint()` | Marks the end of deterministic setup (must be called on the harness thread before first yield). Allows `r-engine serve` to pre-warm up to this point for future runs. |
| `Context.FrameCheckpoint()` | Post-yield checkpoint for setups that boot across frames (e.g., server startup in `Prepare`); pauses the harness and resumes before the next frame so `r-engine serve` can cache `r-engine run` up to that point for matching `--fps`/`--frame-times`. |
| `Context.ProfilePhase(Name)` | Marks a named profiling phase boundary (e.g., `"steady"`), capturing heap snapshots and phase counters. |
| `Context.Advance(Seconds)` | (The harness's thread only, in a `pcall` too) Waits as `task.wait(Seconds)` does and returns what it returns. On a server run without physics, frames in which nothing would run or change are skipped while it waits, the clocks moving as stepping them would; the Output is the same. |
| `Context.WorkSeconds()` | Returns deterministic script work charged so far in Studio seconds (independent of host CPU speed). |
| `Context.ReseedRandoms(Seed)` | Reseeds all live `Random` objects deterministically from `Seed` + creation order; returns the count reseeded. |
| `Context.SetRandomSeed(Seed)` | Reseeds `math.random` and subsequent unseeded `Random.new()` calls. |
| `Context.FireEvent(Instance, Event, ...)` | Raises an unemulated engine event (e.g., `Humanoid.Running`, `RemoteEvent.OnServerEvent` or `TeleportService.TeleportInitFailed`) with `nil`, boolean, number, string, enum item, copied `buffer`, or `Instance` args. |
| `Context.Replace(Target, Method, Handler?)` | Replaces or spies on one instance's method and returns a `Spy`. Every call of `Method` on `Target` runs `Handler(Target, ...)` on the caller's thread and returns its results, whoever calls it and however (`Target:Method(...)`, or `Target.Method` read while replaced and called later, `pcall(Target.Method, Target, ...)` too). The handler may yield, and its errors reach the caller unchanged. Without a handler the engine's own method runs. A deprecated name that runs the method's behaviour (`findFirstChild`, `children`, the DataModel's `service`, a `BodyPosition`'s `lastForce` with `--physics on`) reaches the same replacement. `Spy.Calls` lists each call's arguments after self, oldest first, as the values passed, recorded before anything runs. Each entry keeps its argument count in `n`, as `table.pack` does, so trailing nils count there and not in `#`. A second `Replace` of the same method takes over, and the earlier spy stops recording. `Spy:Restore()` puts back the engine's own method. Once a second `Replace` took over, the earlier spy's `Restore` does nothing. The instance stays alive until `Restore`, after `Destroy` too. Raises while the harness runs in the Studio VM (a play run at identity 4 or 5). See "Replaced methods" in [engine.md](engine.md#instance-userdata-api-srcluarawrs). |
| `Context.ClientProfile()` | The run's client profile as it is now: its set fields as tables in the profile's JSON format (see "Client profile"). |
| `Context.SetClientProfile(Patch)` | Merges `Patch` (a table or JSON text) over the profile for what is read at call time (`policy`, `ownership`, `social`, `localization.countryRegion`) on this side, and on a server for its stores' `data` (what the patch names is written at once); other fields raise, named. |
| `Context.Join(Profile?)` | (Play runs: a client's, a server's, a loopback pair's server) Lets a player in and returns its `Player`; a game script cannot make one. `Profile` (a table or JSON text in the client profile's format, any field unset) describes a new player: `identity`, `localization.localeId` / `countryRegion`, `policy`, `ownership`, `social`, its answers its own; an unset `identity.userId` is the lowest free one. With none it is the run's own player (`--player`, `--client-profile`): the local player, the loopback client (let in at the frame's end after `HoldJoin()`), or on a server one made the first time. It joins as any player does (containers, team, `PlayerAdded`), charged to no script; a user already in the game is refused, and so is a loopback client's user while that client is connected. Once the loopback client left (`Context.Leave`), its user may join again under the same `UserId`, as a player without a client; `Context.Join()` with none does not bring the client back. |
| `Context.Leave(Player?)` | (Play runs) The player leaves as its client leaving does, at the next frame's network step (a loopback client at the next frame boundary: it steps no more, and the server's `InvokeClient` calls waiting on it raise; a roster's other clients go on; its user may then join again with `Context.Join(Profile)`); none: the run's own player. A client run's own player stays. |
| `Context.SetJoinData(Player, JoinData)` | (Server runs) Attaches teleport/join data (`TeleportData`, `Members`, ...) to a `Player`, returned as a fresh copy by `Player:GetJoinData()`: right after `Context.Join` returns it (its `PlayerAdded` handlers run later), or to `Context.Player` while a loopback join is held. |
| `Context.OnRequest(Handler?)` | (Server runs, a loopback pair's server) The harness answers for Roblox's services: `Handler(Request)` is called for each request the server's scripts make of `DataStoreService`, `MemoryStoreService`, `MessagingService` and `TeleportService`, on the thread that makes it at identity 2 (at identities 4 and 5, where a play run's harness runs in the Studio VM, on a thread of the Studio VM's own, the request waiting for it to end, whoever resumes it). The time it takes (it may yield) is the request's; a string it returns is the error the request fails with; returning nothing lets it through. `Request` holds `Service` and `Method`, a store's, map's, queue's or topic's `Name`, a data store's `Scope` and the `Key`, and a teleport's `PlaceId`, `Players` and `Options` (its `TeleportOptions`). No handler (or `nil`): requests take their frame and teleports report themselves not emulated. See "Requests a harness answers" below. |
| `Context.Secret(Name, Value, Domain)` | Returns the `Secret` that `HttpService:GetSecret` would return for a secret of that name, value and domain (a host such as `example.com`, `*.example.com`, or `*` for any host; required). From then on a server's `GetSecret(Name)` returns a new Secret of it on each call; a second `Context.Secret` with the same name replaces the first for later calls, and Secrets already made keep theirs. `GetSecret` raises `Can't find secret with given key` for any other name. Requests send one only to a host its domain takes ([engine.md](engine.md) "Secret"). |
| `Context.RevealSecret(Secret)` | Returns what a request sends for `Secret`: its prefixes, its value and its suffixes. Raises for anything that is not a Secret. A request handler (`Context.OnRequest`) gets the Secrets a request holds as they were given and reads them with this. |
| `Context.HostCall(Request)` | (When the program that started `r-engine` set `R_ENGINE_HOST_CALL` and `R_ENGINE_HOST_TOKEN`) Sends `Request` (a string, any bytes) to that program and returns its reply's bytes as a string. The run waits for it: no thread resumes, no frame steps and the virtual clock stands, so the run reads the same however long the host takes. A refused, closed or broken connection, or a request or reply over 64 MiB, raises here; a failed connection is gone for the rest of the run. Without a host it is `nil`, and a `--context` field of this name does not replace it. See "Talking to the program that started the run" below. |
| `Context.TraceWrites(Properties?, Depth?, Root?)` | Returns `Drain()`, listing Luau call stacks (`Chunk:line`, innermost `Depth` frames) for `Parent` writes and watched properties (`"*"` includes all properties and `SetAttribute` with `Kind = "attribute"`). |
| `Context.Census(Depth?)` | Returns `Take(Collect?)` producing a JSON snapshot of live threads (creation line, suspension point, wake source), connections, handler/thread churn since last call, pending timers/deferred tasks, and live instances by class/parent (`src/census.rs`). |
| `Context.Holders(Filters, Examples?, Requeue?)` | Explains what keeps unparented instance trees (whose root matches a filter prefix) alive: properties, queued work, pins, or the shortest Luau reference path from modules/handlers/threads/globals/registry (`src/lua/holders.rs`). |

A play run's players come in through the harness (a game script cannot make a `Player`):

```lua
local Owner = Context.Join()                                                      -- the run's player (--player, --client-profile)
local Guest = Context.Join({ identity = { name = "Guest" }, ownership = { gamePasses = { 5 } } })
Context.Leave(Guest)                                                              -- gone at the next frame's network step
```

### Requests a harness answers

A server's own modules (a data wrapper over `DataStoreService`, a lobby that teleports its players) run as they are; the harness stands where Roblox's services do. One handler records, delays and fails what they ask for:

```lua
local Teleports = {}
Context.SetClientProfile({ data = { dataStores = { PlayerData = { global = { ["70001"] = { Level = 40 } } } } } })
Context.OnRequest(function(Request)
	if Request.Method == "TeleportAsync" then
		table.insert(Teleports, Request)                             -- recorded: who, where to, with which options
		task.wait(2)                                                 -- takes two seconds
		return "HTTP 429 (Too Many Requests)"                        -- and fails, as TeleportAsync raises it
	elseif Request.Service == "DataStoreService" and Request.Key == "70001" then
		task.wait(0.5)                                               -- this player's data is slow
	end
end)
```

- **Seeding:** the stores start with the client profile's `data`; `Context.SetClientProfile({ data = ... })` writes more as the run goes on, in the same format (a `Context.Null` removes a key). Neither is a request, so a handler sees and delays nothing of it.
- **Teleports:** `TeleportAsync` checks, throttles and fails as a server's does ([engine.md](engine.md#server-and-edit-run-contexts-srcluaserverluau-srclualoadingrs)). A failed one whose options name a reserved server also fires `Player.OnTeleport` and `TeleportService.TeleportInitFailed`. One let through returns its `TeleportAsyncResult`, and the players stay until the harness lets them go (`Context.Leave(Player)`, after `task.delay` for a slow one). For a teleport that fails after it was taken, call `Context.FireEvent(TeleportService, "TeleportInitFailed", Player, Enum.TeleportResult.GameFull, "full", PlaceId, Options)`. `ReserveServer` answers an access code and a private server id of the run's own.
- **A player without a client** (a `Context.Join(profile)` on a server): the harness sends what its client would send with `Context.FireEvent(Remote, "OnServerEvent", Player, ...)`; what the server sends it goes nowhere. A loopback pair's own player has a real client.

### Talking to the program that started the run (`Context.HostCall`)

A tool that drives runs from outside (it sends the harness the work to do, answers its requests for files or processes, takes its results) can talk to the harness while the run goes on, where `--context` comes only at the start and the summary only at the end. The tool listens on a loopback port and starts `r-engine run` or `r-engine record` with two variables:

```sh
R_ENGINE_HOST_CALL=127.0.0.1:51234 R_ENGINE_HOST_TOKEN=5f0c... r-engine run --harness Tool.luau
```

```lua
return function(Context)
	local Job = Context.HostCall('{"type":"hello"}') -- the host answers with the work to do
	-- ...
	Context.HostCall('{"type":"done"}')
end
```

- **Who has it:** a harness's `Context` alone, only when both variables are set: every harness of `r-engine run` and `r-engine record`, each job of a `--batch`, both sides of a loopback run and each client of a roster. Game scripts never get it; the harness decides what it passes on. Its own modules are its alone ("Sibling modules" above), and `Prepare` and `Run` are read as the harness loads, so game code never receives the Context through the harness's module. A `--context` field named `HostCall` never reaches the harness: without a host, `Context.HostCall` is `nil`.
- **Keeping the call the harness's:** keep `Context` and `Context.HostCall` in locals and in the upvalues of the harness's own functions. Never put them in a global (the harness module's own globals included), `_G`, `shared`, an attribute or value object, or anything a module returns that game code can require or be handed. A function the harness gives game code (a callback, a wrapper, a game library's hook) can be called by anyone who reaches it, so a wrapper that sends what it is given to the host gives game code access to the host. This matters most for a harness that drives a game library, because the library can use whatever it is handed. The other way round, never call a function game code hands the harness, engine builtins included: called by the harness, `require`, `loadstring` or `getfenv` act as the harness's code would.
  - **What the harness's own choices expose:** at identity 2 the harness and the game share a VM, so Luau's reflection reaches what the harness lets it. A direct call the harness makes to a game function (one a game module returned) runs on the harness's stack and thread: there `debug.info(level, "f")` gives the callee the calling function and `debug.traceback` its lines. A handler the harness sets with `Context.OnRequest` runs on the game thread that makes the request at identity 2: while it yields there, game code that holds that thread finds the handler function on its stack (`debug.info(thread, level, "f")`). A function game code finds, or one the harness hands it, can be called, and does what it does with what it captured: a handler that captured the Context, or a wrapper of HostCall, gives game code those. What r-engine runs on a coroutine of its own is not on the harness's stack: a game module's initialization when the harness requires it, the game's handlers of a BindableEvent the harness fires, a BindableFunction's callback it invokes. A game function on the harness's thread makes its coroutines from that thread, so a require it schedules there (`task.spawn(require, Module)`, `coroutine.wrap(require)(Module)`) is required as the harness's own code would require it.
  - **The harness's environment is its own:** game code never obtains nor sets the environment of the harness's code at identity 2 (its modules' globals), wherever it runs. Where `getfenv` would answer game code the harness's environment (of a harness function, of a stack level that is one, of level 0 or of a C function on the harness's thread), it answers the calling function's own, as on a thread of its own script: so a game library the harness drives, which reads "the thread's environment" for the builtins in it (Jest's runtime: `getfenv(0)`, `getfenv(debug.loadmodule).require`), reads the same builtins. With no Luau function calling (a coroutine made of `getfenv` itself on the harness's thread) it raises `'getfenv' cannot reach the harness's environment`. `setfenv` of a harness function, of a thread whose globals are the harness's, or to the harness's environment raises `'setfenv' cannot reach the harness's environment`. `loadstring` on the harness's thread loads game code's chunk in its caller's environment. The harness reads and sets its own environment normally; a call counts as the harness's when the nearest Luau function on the stack is the harness's code. Locals and upvalues are never reachable.
  - **What r-engine guarantees regardless:** no game script is given a `Context`. What r-engine dispatches for the harness runs on threads of the harness's context, never a game thread: its entries, whatever their shape (a function, `{ Prepare, Run }`, a loopback side's either), the threads it spawns, and its handlers and callbacks the engine fires (a `Connect`, an `OnInvoke`). Three run elsewhere: a call the harness makes itself runs where the harness makes it, `Context.OnRequest`'s handler, for a game script's request, runs on the requesting game thread at identity 2 and on a Studio VM thread of its own at identities 4 and 5 (above), and a `Context.Replace` handler runs on the thread that calls the method. At identity 2 game code that holds that thread finds the handler on its stack (`debug.info`) while it yields or from a metamethod the handler triggers, and can call it. `Context.Replace` raises wherever the harness runs in the Studio VM (a play run at identities 4 and 5), because its handler would run on a game thread there. Game code never reads nor sets the harness's environment (above). Which VM and realm a function's code belongs to is read only from what the engine made (the Studio VM's threads, the environments it made for an Actor's VM or the harness's modules, checked by address): a script cannot name a VM or the harness's realm by building a table that looks like one. At identities 4 and 5 a play run's harness runs in the Studio VM, which game code cannot reach at all (an edit run has one VM).
- **Nothing runs the harness twice:** a `--service` run with the variables runs in its own process instead of the service's; a `--profile` whose kinds need a separate CPU pass skips the pass (the profile says so beside its CPU figures); a recording's `--timing-check` (or `R_ENGINE_TIMING_CHECK=1`) is skipped, said in the summary's `timing` and in `timing.json` (a `timing.json` that cannot be written fails the recording); a `--batch` runs its jobs one at a time, in their order, so the host's conversation is the same in every run (its `wallSeconds` are real time all the same). A library host's speculative preparation of a run (`record::prepare`) is refused before it runs anything.
- **The address:** `R_ENGINE_HOST_CALL` is a numeric loopback address and a port, in one of two forms: `127.x.y.z:<port>` or `[::1]:<port>`. These fail the command at its start, exit `2`: a host name (nothing is looked up), `0.0.0.0`, another machine's address, an IPv4-mapped address (`[::ffff:127.0.0.1]`), a scope (`[::1%0]`), a port with leading zeros, a missing or zero port, and one variable without the other. The message names the variable and the form it takes, never its value. An empty variable counts as unset.
- **The variables go no further:** `r-engine` takes both out of its environment as it starts, so no process it starts and no script sees them; the token is sent to the host and written nowhere else (no message, log, summary, recording or profile). The process's memory holds it while it runs.
- **The wire:** one TCP connection a process, opened on the first call. Each message, either way, is a frame: its length as a 4-byte little-endian unsigned integer, then that many bytes. The first frame `r-engine` sends is the token, with no answer expected; after it, each call sends one frame, the request, and reads one frame back, the reply, whose bytes (any bytes) the call returns as a string. The host sends nothing it is not asked for: bytes after a reply are read as the next call's reply. A host that does not know the token closes the connection, and the call raises.
- **Limits:** a request or a reply is at most 64 MiB (67,108,864 bytes). A longer request raises before anything is sent; a reply whose length is over it raises before any of it is read. A reply's buffer starts at 64 KiB and grows as its bytes come. 64 MiB is the ceiling for both peers: a launcher with more to send (a large result) sends it in pieces of its own protocol.
- **Failures raise at the harness's call** (`Context.HostCall: ...`; a `pcall` catches them) and the run goes on. What the call refuses before it sends a byte leaves the connection as it was: a request that is not a string or is over the limit, or a cap that comes while it waits for its turn or before it dials. A failure of the connection itself ends the session: a refused connection, a dial that reached `r-engine` itself (which a port nothing listens on can give), a dial the cap ended, a host that closes it before its reply or in the middle of it, a broken connection, a reply over the limit, or a cap that comes in the middle of an exchange. Every later call then raises that the connection is gone, and `r-engine` never dials again, since nothing would prove that a later listener on the port is the host. Whether the host acted on a request whose reply was lost is unknown. Keep the listener open from before `r-engine` starts until it exits; to go on after a failure, start a new run with a new token.
- **Determinism:** while a call waits, no thread resumes, no frame steps (nor do the other side of a loopback run and the other clients) and the virtual clock stands, so a run gives the same output for the same replies however long the host takes. LogService's timestamps, which are the machine's clock in other runs, are the run's own clock in a run with a host. The wait is no script work: the script timeout never counts it.
- **A host that never answers:** the call waits, since a slow host is no error. The run's wall-clock cap bounds the whole call, its turn, the dial and each read and write ([Limits](#limits-and-process-guards)): the process's cap ends it with exit `124`, and a `--batch` job's cap ends the call with an error and the job with `124`; that cap is the job's `--max-wall-seconds`, else `R_ENGINE_MAX_WALL_SECONDS`, else the default for the job's `--seconds` (`600 + 20 * --seconds` s); a `0` from the flag or the variable is none. A job's cap counts from when its worker takes it: its setup, the run and its frames, not the writing of its files or its teardown; a job whose setup used its whole cap ends with `124` before any of its harness runs (no entry, no `Prepare`, neither side of a loopback pair). A cap that is no cap fails the command before anything runs: NaN, a negative, infinite or too large number, text that is no number, or a variable whose value does not decode as text. A run or a recording then exits `1`, its flag first (a valid `--max-wall-seconds` leaves the variable unread). In a batch with a host the variable is the batch's configuration: one that is no cap fails the whole batch with exit `2` before any job runs, an empty batch and one whose every job gives its own flag included; a job's own flag that is no cap is that job's error. Exit `124` is a valid cap that came. The parent watch still ends `r-engine` when its parent goes.
- **One call at a time:** a call holds the thread the run steps on, so a second call, from any coroutine, is made only after the first has its reply.


## Run contexts and devices

| Flag | Effect |
|---|---|
| `--run-context client` *(default)* | Play-mode client with a `LocalPlayer`. |
| `--run-context server` | Play-mode server (requires `--mode play`): `IsServer() == true`, `IsClient() == false`, empty `Players` (the harness lets players in: `Context.Join`), in-memory `DataStoreService` / `MemoryStoreService` / `MessagingService`, `EncodingService` (Zstd/Base64). `FireClient`/`FireAllClients` are no-ops; `InvokeClient` waits until the player leaves. |
| `--run-context loopback` | Paired server + client in one process (requires `--mode play`; [engine.md](engine.md#loopback-run-context---run-context-loopback-srcloopback)). The server mounts the project, `--player` joins before frame 1, replicated containers sync to the client, and remotes work both ways. Harnesses return `{ Server = ..., Client = ... }` (function or `{ Prepare, Run }`, either side optional; omit `--harness` to boot the place's own scripts). Both sides get `Context.Side` (`"server"` / `"client"`); server also gets `Context.Player` (the client's player before it joins) and `HoldJoin()` (`Join()` then lets it in at the frame's end; `Leave()` lets it go). Use `--latency <frames>` (default `1`) for delivery delay and `--record-side server` to record the server world instead of the client's. Output lines include `side`. Runs cold under `r-engine serve`. Several real clients: a `--client-profile` roster ("Several clients" below). |
| `--run-context edit` | Studio edit DataModel (with `--mode edit`): both `IsClient()` and `IsServer()` return `true`, `EncodingService` enabled, `Players.LocalPlayer == nil` unless the command line names a player (`--player`, or `identity.name` in a `--client-profile`). Its code hears its own output as a Studio edit session's does: `LogService.MessageOut` and `ScriptContext.Error`, an error's stack as `MessageInfo` lines of their own ([engine.md](engine.md#output-and-logservice)). |
| `--load-module` | Enables `debug.loadmodule` (`FFlagEnableLoadModule`; off raises `debug.loadmodule is not enabled.`). Pair with `--mode edit --run-context edit` to run Jest-Lua 3 suites offline. |
| `--load-string` | Enables `loadstring` on server scripts regardless of `ServerScriptService.LoadStringEnabled`. |
| `--native` | Runs scripts with Luau native code generation and safe environments on and the VM's work counters off, for fast tests: the work clock does not price their instructions. |
| `--studio false` | Sets `RunService:IsStudio() == false` (default `true`) so live-server/client branches execute. It is part of a prepared run's key. |
| `--http-enabled true\|false` | Sets `HttpService.HttpEnabled`, the place's Allow HTTP Requests setting, so a server's requests reach `Context.OnRequest` ([engine.md](engine.md#server-and-edit-run-contexts-srcluaserverluau-srclualoadingrs), "Requests a harness answers"). Without it the setting is off unless the place sets it on (a `--snapshot` place, a Rojo project's `$properties` or a meta file for HttpService, place content). The flag wins over every place setting: a snapshot's, a project file's or place content's. It is part of a prepared run's key. |
| `--identity 2` | A game script's identity, the default in a play run. In an edit run (`--mode edit`) only the explicit `2` makes the run's code a game script's: its capabilities (`Instance.new("PluginAction")`, `settings()` and the like are refused) and the services a game script gets (`CoreGui` nil), with the edit run's clocks and RunService answers. Without `--identity`, or with `5`, an edit run's code is a plugin's; with `4` the harness's own code is the command bar's. It is part of a prepared run's key. |
| `--identity 4` | The harness's own code runs at the command bar's script identity 4 instead of a game script's 2 (the default): it holds a plugin's capabilities and `LocalUser`, so it reads and writes a script's `Source`, writes `Script.RunContext` and `Lighting.LightingStyle` and makes a `PluginAction` (not a `Player`), and so do the threads it spawns, defers or delays, the handlers it connects (whoever fires them), the callbacks it sets and the modules it requires. In a play run (each side of a loopback run) it also runs in the DataModel's Studio VM, as Studio's command bar does: its own `_G` and `shared`, its own copy of each module it requires, its own `math.random` stream; a function it passes through a `BindableEvent` or `BindableFunction` reaches game code as one that raises `Attempt to load a function from a different Lua VM` (and the game's reach it so), while Instances, properties and attributes are shared. A script it starts runs in the game's VM at a game script's identity; a module's function at its caller's. It is part of a prepared run's key. |
| `--identity 5` | The harness's own code runs as a plugin's, at script identity 5: a plugin's capabilities (`Plugin` and `PluginOrOpenCloud`, not `LocalUser`: it reads and writes a script's `Source`, which a game script is refused), and in a play run (each side of a loopback run) the Studio VM as at 4. It and what it spawns, connects and requires get `CoreGui`, `StudioService`, `ScriptEditorService` and the other services Studio keeps for a plugin (by `GetService`, `FindService`, `game.X`, `FindFirstChild`, `FindFirstChildOfClass` and `GetChildren`), which a game script still gets nil for by each of those routes. `ScriptEditorService:UpdateSourceAsync(script, callback)` and `:GetEditorSource(script)` work for a script no editor has open: the callback gets the text, runs at once as its caller, and its string becomes the script's `Source` (nil leaves it); a module required afterwards loads the new text, one required before keeps its result. It is part of a prepared run's key. |
| `--device desktop\|touch\|gamepad\|phone` | The client profile's `device.kind` (also `R_ENGINE_DEVICE`, default `desktop`; see "Client profile"): `UserInputService`'s inputs, `PreferredInput` (`Touch` on `touch` and `phone`, `Gamepad` on `gamepad`, as a client of that device reports; r-engine releases up to 0.12.0 read `KeyboardAndMouse` on every device) and `GetLastInputType()`. `phone` emulates touch input and scales work-clock prices by **2.77x** (sim-to-phone script-time calibration). |

## Client profile

One client profile holds everything about the emulated client and its player: identity, device and screen, settings, locale and country, policy, ownership, groups and friends, the game's ids and the stores' starting data ([engine.md](engine.md#client-profile-srcclient_profilers) lists what reads each field). Every field is optional: an unset field keeps the engine's own answer, so a run without a profile gets the engine's answers throughout. Set client identity only this way.

- `--client-profile <preset|file.json|{json}>` (repeatable; `--client-profile=...` too): a built-in preset's name, a JSON file (relative to the current folder), or inline JSON. Several in one value are separated by `;` (`phone;me.json;{"identity":{"userId":42}}`); inline JSON runs to its closing brace, so it may hold `;` itself. A JSON array of profiles (inline or a file's) is a loopback run's roster of real clients ("Several clients (a roster)").
- `R_ENGINE_CLIENT_PROFILE`: the default profile, in the same spelling, under the command line's.
- The format: `data/client-profile.schema.json` (each field described). A bad field stops the run before it starts, named with its layer: `client profile me.json: identity.userId: expected a number, got "x"`.

```json
{
	"$schema": "data/client-profile.schema.json",
	"identity": { "name": "Tester", "userId": 123, "accountAge": 400, "membershipType": "Premium" },
	"device": { "kind": "phone", "viewport": [844, 390], "topbarInset": 58 },
	"settings": { "preferredTextSize": "Large", "reducedMotion": true },
	"localization": { "localeId": "ja-jp", "robloxLocaleId": "ja-jp", "systemLocaleId": "ja-jp", "countryRegion": "JP" },
	"policy": { "AreAdsAllowed": false },
	"ownership": { "gamePasses": [1001, 1002], "badges": "all", "subscriptions": ["EXP-1"] },
	"social": {
		"groups": [{ "id": 5, "rank": 254, "role": "Admin", "name": "Studio" }],
		"friends": [{ "userId": 2, "name": "Friend", "online": true, "presence": { "PlaceId": 3 } }],
		"blocked": [99]
	},
	"game": { "placeId": 4242, "gameId": 77, "jobId": "test-job" },
	"data": {
		"dataStores": { "PlayerData": { "global": { "Player_123": { "Coins": 500 } } } },
		"orderedDataStores": { "Wins": { "global": { "123": 12 } } },
		"memoryStores": { "hashMaps": { "Lobby": { "open": true } }, "sortedMaps": { "Ranks": { "123": { "value": 1, "sortKey": 5 } } }, "queues": { "Jobs": ["a"] } }
	},
	"web": {
		"groups": { "5": { "Name": "Studio", "Owner": { "Id": 1, "Name": "Owner" }, "Roles": [] } },
		"avatars": { "123": { "HeadColor": [0.64, 0.64, 0.65], "TorsoColor": [0.05, 0.41, 0.67], "BodyTypeScale": 0, "Face": 0 } }
	}
}
```

```sh
r-engine run --harness Probe.luau --client-profile phone --client-profile me.json
r-engine run --harness Shop.luau --client-profile premium-owner --client-profile '{"identity":{"userId":42}}'
r-engine run --harness Server.luau --run-context server --mode play --client-profile saved-player.json
```

**Roblox's web** (`web`): r-engine reaches no web, so `GroupService:GetGroupInfoAsync`, `Players:GetHumanoidDescriptionFromUserIdAsync` and a character's appearance answer as a client that cannot reach it: the measured `HttpError: ConnectFail` errors after 2 s, and the stand-in avatar ([engine.md](engine.md#client-profile-srcclient_profilers)). `web.groups` (group infos by id) and `web.avatars` (a `HumanoidDescription`'s values by user id) answer them as the web would, 0.3 s on, and `web.config` is the experience's config a server's `ConfigService:GetConfigAsync` gets (otherwise `ConfigService: Failed to load config` after 30 s).

**Join data** (`joinData`): what the profile's player arrived with, as if a teleport brought it, in Roblox's keys (`SourcePlaceId`, `SourceGameId`, `Members`, `TeleportData`, `LaunchData`). Its server's `Player:GetJoinData()` answers a copy at each call (a harness's `Context.SetJoinData` goes first), and its client's `TeleportService:GetLocalPlayerTeleportData()` a copy of `TeleportData`. Unset, the player did not arrive by a teleport: an empty table and nil. With `game.placeId` and `game.privateServerId` it starts a place as the target of a teleport into a reserved server (a match a lobby sent the player to).

```sh
r-engine run --rojo match.project.json --run-context loopback --seconds 30 --client-profile '{"game":{"placeId":2,"privateServerId":"reserved-server-1"},"joinData":{"SourcePlaceId":1,"Members":[1],"TeleportData":{"Stage":3}}}'
```

**Roblox's default player scripts** (`playerScripts`, a boolean at the profile's top): a loopback run's server puts Roblox's `PlayerModule` (camera and character control), `PlayerScriptsLoader` and `RbxCharacterSounds` into `StarterPlayerScripts`, and a character's default `Animate` gets Roblox's code, as a play session's do ([engine.md](engine.md#default-player-scripts-srcplayer_scriptsrs)). They are Roblox's code: r-engine reads them at run time from the Roblox Studio install it finds (`R_INTERFACE_ROBLOX_CONTENT`, as r-interface finds Studio's fonts), and a run with none goes on without them after one warning. Unset, a loopback run with no `--harness` (a play session: both sides boot the place's own scripts) gets them and every other run does not, a host's loopback (r-interface's stories) included; `true` gives them to a harness's or a host's loopback run (a harness's client starts them before its harness), `false` keeps them out of a play session. Only a loopback run takes `true`.

```sh
r-engine run --rojo default.project.json --run-context loopback --physics on --seconds 30        # the place plays with them
r-engine run --harness Walk.luau --run-context loopback --client-profile '{"playerScripts":true}'
```

**Presets** (`data/client-profiles/`; configuration, not measurements):

| Preset | What it sets |
|---|---|
| `default` | Nothing: the engine's own answers. |
| `desktop-us` | A desktop, `en-us` locales and the player's `LocaleId`, country `US`. |
| `phone` | A phone (touch input, the phone's work-clock prices) with an 844 x 390 screen. |
| `console` | A gamepad console: gamepad input only, `IsTenFootInterface()` true, a 1920 x 1080 screen. |
| `locale-de` | `de-de` locales and the player's `LocaleId`, country `DE`. |
| `china-policy` | `zh-cn` locales, country `CN`, a policy with `IsSubjectToChinaPolicies`, paid random items restricted and no external links. |
| `premium-owner` | A Premium member of 2,000 days with the verified badge, who owns every game pass, asset, bundle, badge and subscription. |
| `new-account` | A new account (`NewPlayer`, a high user id, 0 days, no membership) with no groups, friends or ownership. |

**Layering:** layers merge as a JSON Merge Patch (RFC 7396), each over the ones before it: objects merge key by key, a list (or any other value) replaces the one before whole, and `null` removes a field (back to the engine's own answer). The order is one rule: the environment (`R_ENGINE_CLIENT_PROFILE`, then the shorthand variables `R_INTERFACE_PLAYER`, `R_INTERFACE_PLAYER_ID`, `R_INTERFACE_PLAYER_DISPLAY`, `R_INTERFACE_PLACE_ID`, `R_INTERFACE_CAMERA`, `R_ENGINE_DEVICE`), then the command line (its `--client-profile` layers in order, then its flags). Fields still unset take the project's place id and streaming radius.

**Flags are shorthands** that write one field each: `--player` (`identity.name`), `--device` (`device.kind`), `--viewport` (`device.viewport`), `--camera` (`device.camera`), `--place-id` (`game.placeId`), `--streaming` (`game.streamingTargetRadius`). A preset is a default the flags go over (`--client-profile phone --viewport 1170x2532` is a phone with that screen). A flag and a `--client-profile` file or inline JSON on the same command line that set one field to different values are refused (`--device desktop and --client-profile (which sets device.kind to "phone") both set device.kind: pass one`); the same value is fine.

**Whose answers:** ownership, policy, groups, friends and the country are the profile's player's, the `Player` whose `UserId` is the profile's (`identity.userId`, else 1): a client's local player, or on a server the player `Context.Join()` lets in; a player `Context.Join(profile)` lets in answers from its own profile; another player gets the engine's answers. The name lookups (`GetNameFromUserIdAsync`, `GetUserIdFromNameAsync`, `UserService:GetUserInfosByUserIdsAsync`) find the profile's player by its id on a server as on its client. A server run (`--run-context server`) and a loopback pair's server start their data stores and memory stores with `data`; a loopback pair's client is the profile's player and the server's `Player` for it has the same identity.

**In a harness:** `Context.ClientProfile()` returns the profile's set fields as tables (a new copy each call); `Context.SetClientProfile(patch)` (a table or JSON text) merges a patch for what is read at call time (`policy`, `ownership`, `social`, `localization.countryRegion`) on the side it runs on, and for a server's `data`: what the patch names is written to its stores at once (a store no script got yet starts with it), `Context.Null` removing a key; any other field raises `Context.SetClientProfile: identity is set when the run starts (pass it with --client-profile); ...`, and so does a `null` that would remove one (`{"localization": null}` while `localeId` is set). In a table patch an empty table is an empty object, or an empty list where the format has a list (`{ social = { blocked = {} } }`), and `Context.Null` removes a field as JSON's `null` does (`{ ownership = Context.Null }`: the ownership members answer as with no profile again).

**Traced:** a run started with a profile layer (`--client-profile` or `R_ENGINE_CLIENT_PROFILE`), `--device` or `R_ENGINE_DEVICE` has `clientProfile` in its summary: `sources` (each layer: a preset's name, a file's path, `inline`, and `R_ENGINE_DEVICE` and `--device` where they name the device), `digest` (16 hex digits over the set fields) and `profile` (the set fields, flags included; the `data` section by its stores' names, scopes and keys only, a queue by its number of items, as a saved player's data can be large). A run with the other flags alone has none.

**Services, batches and pairs:** the profile works through `--service` (a profile file is sent as an absolute path), `r-engine run --batch` (each job its own) and loopback runs. `--client-profile` is part of a prepared run's key, a change to a profile file that a prepared run read makes that run stale, and `R_ENGINE_CLIENT_PROFILE` (its files absolute) is part of the service key: two runs with different profiles never share warm state.

### Several clients (a roster)

A loopback run has several real clients when one `--client-profile` layer is a **roster**: a JSON array of client profiles, inline (`[...]`, which may hold `;`) or a file whose JSON is an array. Each entry starts a client of its own (its engine, DataModel and Luau VM) linked to the one server; the other layers are the profile every entry goes over (`--client-profile phone --client-profile players.json` makes each a phone).

```json
[{ "identity": { "userId": 41 } }, { "identity": { "userId": 93, "name": "Bea" } }]
```

```sh
r-engine record --run-context loopback --client-profile players.json --harness Trade.luau --record-side client:93 --out trade
```

- **Players.** The first entry is the run's own player (`Context.Player`, `Join()` and `Leave()` without a player are it), and takes the other layers' identity too; the others take theirs from their entry alone. An entry's `identity.userId` is its own; one that sets none takes the lowest free id in roster order (the first 1 where it is free), and an entry after the first without a name is `Player2`, `Player3`, .... Each player's answers (ownership, policy, social, country, locale) and each client's device are its entry's; `game` and `data` are the server's, set once in another layer (an entry that sets either is refused). Refused before anything boots: two entries of one user id, an empty or second roster, a bad field (named by entry and field), more than 64 clients, a roster outside `--run-context loopback`.
- **Harness.** `Server(Context)` runs once and `Client(Context)` once a client (each reads its own `Players.LocalPlayer`; at `--identity 4` each in its own client's Studio VM). The clients join together, in roster order, at the one join: before frame 1, or at the end of the frame `Context.Join()` is called in after `Context.HoldJoin()`. `Context.Join(Profile)` still lets in a player with no client (its user id never one of the roster's, even one waiting to join), and `Context.Leave(Player)` of a client's player lets that client go at the next frame boundary while the others go on. The run fails when the server's or any client's harness fails. A client that cannot start fails the run before it begins, named by its place in the roster and its user id.
- **Each frame** the server steps, then each client in roster order. Another player's `PlayerGui` is out of a client's view (a `Context.Join(Profile)` player's too, in a run of one client as of several): a client has no copy of it, what the server moves in leaves the client's DataModel as a move out of the containers does, and comes back with the server's values as the same instance; `Backpack` and `StarterGear` reach every client, as in a real session.
- **Output.** Each client's lines carry its player's `userId` (in `r-engine run`'s `output` and in `events.json`); the server's carry `side: "server"` alone; with `--verbose` each line on stderr starts `[client <userId>]` or `[server]`. `summary.loopback` keeps its fields, their counts summed over the clients (`joinedAt` the first client's), and adds `clients`: each client's `{ userId, joinedAt, toClient: { messages }, toServer: { messages }, replicated: { created, writes } }` in roster order (`joinedAt` the server frame it joined at, `null` if it never did). A run of one client (no roster, or a roster of one) keeps its shape.
- **Recording.** `r-engine record --record-side client:<userId>` records the world of the client whose player is that user, wherever it is in the roster (`client` alone: the first; `server`: the server's). A user id no client has is refused before the run. The recording starts at the join; one whose client the harness lets go ends at its last frame.

## Engine options

Options accept `--key value` or `--key=value` (required for negative numbers).

Play runs accept `--physics on|off`. The default is off. Set `R_ENGINE_PHYSICS=1` to enable it by default, or `R_ENGINE_PHYSICS=0` to disable it. An explicit flag takes precedence. [Physics](engine.md#physics)

`--physics-solver legacy|nextgen` forces a physics solver whatever the place's `Workspace.NextGenerationPhysicsSolver` says; `R_ENGINE_PHYSICS_SOLVER` sets the default. [Physics](engine.md#physics)

`--unemulated report|error` picks what a script's use of a member r-engine does not emulate does; `R_ENGINE_UNEMULATED` sets the default, which is otherwise `report`, and any other value is refused. Embedders set `Options::unemulated`. [Unemulated members](#the-summary)

- **Project & roots (`src/launch.rs`):** `--roots "<dir>;<dir>"` (Rojo service roots; omit to run harness + mounts only), `--project <dir>`, and `--place <name>`.
- **Rojo project file:** `--rojo <file.project.json>` mounts the place a Rojo project file describes, instead of `--roots` (the two are refused together; `--mount` / `--instance` still apply, after it). Works for `run`, `record`, `serve --warm` and through `--service`.
  - A `"$className": "DataModel"` tree mounts each node's `$path` (a folder or file, relative to the project file) at the node's instance path, so `ReplicatedStorage.Shared`, `ServerScriptService.Server` and `StarterPlayer.StarterPlayerScripts.Client` hold what Rojo would put there. Files mount as they do below a `--roots` folder: `*.server.luau` / `*.client.luau` scripts, `init` files, `.model.json`, `.rbxm` / `.rbxmx`, JSON, TOML and YAML modules, `.meta.json` files beside them, and a folder's own `default.project.json`. The project file itself, like every JSON file Rojo reads, may use JSONC (comments, trailing commas, unquoted keys).
  - `{ "optional": "<path>" }` is skipped quietly when it doesn't exist (a node with a `$className`, or a service, still makes its instance, values and children, as Rojo does); a plain `$path` that doesn't exist is skipped with a warning in the output.
  - `$className` nodes without a `$path` become instances of that class (folders between mapped nodes are made as Folders); a `$className` beside a `$path` to a folder makes the folder that class, as Rojo does. A node's child with the same name as something its `$path` made is a second instance after it, as in a Rojo-built place.
  - `$properties` and `$attributes` set the node's instance as `rojo build` sets them: on services (`"Players": { "$properties": { "CharacterAutoLoads": false } }`), `$className` nodes and `$path` nodes (`"$properties": { "RunContext": "Client" }` on a `.server.luau` makes a Client Script), over what meta files gave, with `$attributes` replacing the instance's attributes (`"Tags": []` empties the tags a meta file gave). Values take Rojo's forms (`[1, 2, 3]` for a Vector3, an enum item's name, `{ "UDim2": [[0, 100], [0, 50]] }`, ...). A value Rojo would refuse is reported in Rojo's words and that node's values are not applied; a value Rojo can't parse makes r-engine refuse the project. Ref properties take Rojo's attributes: `"$id": "door"` (or a meta file's `id`, or a `Rojo_Id` attribute) names an instance, and `"$attributes": { "Rojo_Target_PrimaryPart": "door" }` sets another's `PrimaryPart` to it. `$ignoreUnknownInstances` is ignored.
  - `globIgnorePaths` leaves out what `rojo build` leaves out: a file or folder whose path from the project file's folder (`out/shared/a.spec.luau`) a glob matches, and everything below it. A project inside the project (a Wally package's `default.project.json`) adds its own.
  - `"emitLegacyScripts": false` makes `*.server.luau` and `*.client.luau` files (and `init.server.luau` / `init.client.luau`) Scripts with RunContext `Server` and `Client`, as `rojo build` makes them; with it true or absent they are a Script and a LocalScript. Each project file's own setting holds for its part of the tree, a project inside the project included.
  - A JSON module's `Source` is the Luau `rojo build` writes for it (`return {...}`), so code that compiles `Source` itself (`debug.loadmodule`, `loadstring`) gets the value `require` gives.
  - A node whose `$path` names another `*.project.json` becomes that project's tree, as Rojo builds it: its class, its `$path`s (relative to that file) and its children, then the node's own children beside them. The node's `$className` wins only over a Folder; with any other class, both together are refused, as Rojo refuses them. This works at the tree's root too: a root project whose tree is `{ "$path": "default.project.json", "Workspace": { "$path": "world/workspace.project.json" } }` (a code project and a separately synced world) mounts the code project's services and the world's Workspace. Chains of project files are followed; project files whose `$path`s form a cycle are refused with the cycle named.
  - A tree that is not a DataModel (a model or plugin project) mounts at `ReplicatedStorage/<project name>`, or at `--rojo-at Service/Name`.
  - The project file's folder is the run's project (`--project` overrides it) and the place's root for what a `--roots` folder is looked up by: place id, Studio hierarchy snapshot, Studio name map, `r-interface.json` settings.

  ```sh
  r-engine run --harness tests/Probe.luau --rojo default.project.json --seconds 1
  r-engine run --harness tests/Server.luau --rojo default.project.json --run-context server --seconds 5
  ```

- **Place file:** `--place-file <file.rbxl|.rbxlx|.rbx>` loads a place file as the run's place, as a server opens it, instead of
  `--roots` or `--rojo` (either with it is refused; `--mount` / `--instance` still apply, after it). Each top-level instance is
  the service of its class, which takes the file's values for it (Lighting's, `Players.CharacterAutoLoads`, the Workspace's) and
  holds what the file holds below it; the Workspace's Camera and Terrain and StarterPlayer's script folders are the engine's own,
  given the file's values, not second copies; references across the file resolve. A file whose top-level instances are not services
  is a model file, which `--mount` takes. Works for `run`, `record` and through `--service`. A loopback run with no `--harness`
  boots the place from its own scripts, so a place any Rojo builds (with whatever its project file uses) runs as a play session:

  ```sh
  rojo build fixtures/inventory.project.json -o out/inventory.rbxl
  r-engine run --place-file out/inventory.rbxl --run-context loopback --seconds 5
  r-engine record --place-file out/inventory.rbxl --run-context loopback --seconds 5 --out out/inventory
  ```

  A roblox-ts-shaped `default.project.json` it mounts:

  ```json
  {
  	"name": "my-game",
  	"globIgnorePaths": ["**/package.json", "**/tsconfig.json"],
  	"tree": {
  		"$className": "DataModel",
  		"ReplicatedStorage": {
  			"$className": "ReplicatedStorage",
  			"rbxts_include": {
  				"$path": "include",
  				"node_modules": { "$className": "Folder", "@rbxts": { "$path": "node_modules/@rbxts" } }
  			},
  			"TS": { "$path": "out/shared" }
  		},
  		"ServerScriptService": { "$className": "ServerScriptService", "TS": { "$path": "out/server" } },
  		"StarterPlayer": {
  			"$className": "StarterPlayer",
  			"StarterPlayerScripts": { "$className": "StarterPlayerScripts", "TS": { "$path": "out/client" } }
  		},
  		"Workspace": { "$className": "Workspace", "$properties": { "FilteringEnabled": true }, "Map": { "$path": { "optional": "assets/map.rbxm" } } }
  	}
  }
  ```
- **Mounts & snapshots:**
  - `--mount Service/Name=<dir|file>` and `--instance Service/Name=<ClassName>` (repeatable).
  - `--snapshot <place.rbxlx>` or `--snapshot <place.rbxl>` loads the saved services into the DataModel, including the live Workspace stepping method and the place's Allow HTTP Requests setting (HttpService.HttpEnabled, which no script can write).
  - `--snapshot-dir <dir>` / `--snapshot <Service.rbxm>` (`.rbxmx` and `.rbx` too; in checkouts, `data/place-content/<Place>/<parent>/*.rbxm`, `.rbxmx` or `.rbx` auto-replaces matching placeholders, and `data/place-content/<Place>/<instance path>/init.meta.json` gives that instance, a service too, the values the place stores for it).
  - **Roblox archives (`.rbx`):** read wherever a model file is (`--mount Service/Name=<file.rbx>`, `--snapshot`, `--snapshot-dir`, place content, `--animations`, `Context.Mount`, manifest bundles, and `roblox.deserializeModel` / `deserializePlace` in `r-engine lune`), as the `.rbxl` / `.rbxm` they hold with the values kept outside the scene (script sources) put back. A file is read by its bytes, so an archive saved under a model file's name reads too. Inside a `--roots` folder or a `--rojo` tree only the files Rojo reads mount, so a `.rbx` there (or a `$path` to one) makes nothing. An archive that does not read gives a warning that names the file and the reason, and so does what the reader read past or could not restore (content kept as objects with no documented layout reads as empty). The format and the reader: r-object's `docs/archives.md`.
- **World & client settings:** `--client-profile <preset|file|json>` (see "Client profile"), and the shorthands that write its fields: `--player <name>`, `--place-id <n>`, `--streaming <radius>` (sets `Workspace.StreamingEnabled` and `StreamingTargetRadius`), `--viewport WxH`, `--camera WxH`, `--device <kind>`; `--offline`, `--verbose`.
- **Relative content paths:** Local paths (`file://<path>` or relative paths like `output/x.mesh` passed to `CreateMeshPartAsync`, `CreateEditableMeshAsync`, `CreateEditableImageAsync`) resolve against `--project`, else the `--rojo` file's folder, else the first root's parent, else the current directory.
- **Asset bundles:** `--assets-at <Service.Path>` and `--assets <prefix>,...` (or `*` for all) configure manifest bundle mounting, overriding `r-interface.json`'s `modelAssets` ([engine.md](engine.md#asset-bundles-srcprojectmodel_assetsrs-feature-bundles)).
  Bundles are fetched by the external worker named by `R_ENGINE_ASSET_WORKER` ([engine.md](engine.md#asset-bundles-srcprojectmodel_assetsrs-feature-bundles)).

## The summary

`r-engine run` prints its summary as JSON on stdout (`r-engine record` too, and writes it as `summary.json`), and a one-line `r-engine: run ...` / `r-engine: record ...` status on stderr. Through `--service` the summary is the same.

- `status` (`ok`, `yielded`, `error`), `failure` (how it failed), `harness`, `mode`, `frames`, `fps`, `duration`, and `errors`: the output lines of kind `error`.
- `clientProfile` (a run started with a `--client-profile` or `R_ENGINE_CLIENT_PROFILE` layer, `--device` or `R_ENGINE_DEVICE`): `sources`, `digest` and `profile`, the set fields of the client profile it started with. A recording's `clientProfile.profile.device.kind` is the device it ran on (`desktop` where it says none).
- `output` (`r-engine run`; a recording's lines are in `events.json`): every line in the order written, `{kind, message, time[, trace][, side][, userId]}` (`userId`: a roster's client's). Kinds: `print`, `info`, `warn`, `error`, and `missing`.
- **Unemulated members:** a member that a script uses and `r-engine` does not emulate reports itself ([engine.md](engine.md#design-principles)): a method nothing implements, such as `Humanoid:UnequipTools`; a stub that would otherwise do nothing; or, with physics off, what only physics decides of a member, such as the walk `Humanoid:MoveTo` starts. A method nothing implements answers a stand-in value of the type Roblox's reflection gives it (`false`, `0`, `""`, an empty table, a new instance, the enum's first item, a connection nothing fires, a frame later for a method that yields), so the next line runs as in Roblox, and nil where the type fixes no value; a stub returns what it did. The value is never Roblox's answer: a run that lists any member is not trustworthy for what depends on it. A member is named by the class that declares it (`BasePart.GetTouchingParts`, whether a script called it on a `Part` or a `WedgePart`), so it has one entry and one count. A member that Roblox's reflection data lists for the class and `r-engine` lacks altogether (StudioService's methods and events, which rbx-dom does not describe; `src/lua/listed_members.rs`) is one too: a method reads as a function whose call reports it, and a property's or an event's read reports it and then raises `is not a valid member` as before, or with `--unemulated error` raises `StudioService.GetUserId is not emulated`. Where the script's identity lacks a capability the member needs, it answers what a client does and reports nothing: a property's read raises `The current thread cannot read 'Secrets' (lacking capability RobloxScript)`, a method reads as a function whose call raises `cannot call`, an event as a signal whose `Connect` raises `cannot connect` (measured at identity 4: `studio_service_members.luau`). A name the data does not list (`GetUserID`) raises `is not a valid member` in both modes. Its first use writes an output line of kind `missing` (`Humanoid.UnequipTools is not emulated`, its `trace` the script position), which LogService never sees and `errors` doesn't count. Later uses only add to the count, except with `--unemulated error` (below). The summary's `unemulated` lists every member used, most used first, then by name:

  ```json
  "unemulated": [{ "member": "Humanoid.UnequipTools", "count": 3, "first": "ReplicatedStorage.RInterfaceFixtures.Probe:8" }]
  ```

  With `--unemulated error` the use raises instead of answering the stand-in or doing nothing: an ordinary Luau string error in the calling thread, `<script path>:<line>: Humanoid.UnequipTools is not emulated`, whose text after the position is the `missing` line's. `pcall` catches it, so a test runner fails only the test that used the member, and a method that would yield raises before it waits. Every use writes its own `missing` line, not only the first, where it happened in the output's order and with that use's position as its `trace`, also when the script catches the error: a runner that prints a marker as each test starts can read which test made a use. A member's lines are as many as its `count`. They have no cap of their own. Like printed lines they count towards the output limit of a `--batch` job (256 MiB), and a job that passes it fails, so a run that succeeds has every line. Every use `unemulated` counts raises, except one the engine makes itself with no script call to raise into (a tween's step, a joining player's character load), which is only written and counted. A stub that stays quiet because a client does nothing a script can see is the same in both modes.

  `member` and `count` are the fields r-interface's scene diagnostics list too; `first` is where a script first used it (`<script path>:<line>`, the script's path in the DataModel, as error positions name it; in a `loadstring` chunk, the chunk as Luau's own errors write it, `[string "Chunk"]:1`, a long name cut as Luau cuts it), or `null` when the engine itself did (a tween's step). A loopback run lists both sides' uses together. The key is left out when nothing unemulated was used, and the status line then has no count of them; otherwise it adds `; N unemulated` after the errors. A test runner can fail or warn on the key's presence.

## Exit codes

`r-engine run` and `r-engine record` exit with:

| Code | Meaning |
|---|---|
| `0` | The run ended with status `ok` or `yielded`, including an early end through `@done`. Errors raised by other scripts (handlers, spawned threads) are counted in the summary's `errors` and don't change the code. |
| `1` | The run's status is `error`: the harness function or a frame failed (`failure` says how; in a loopback run, either side's harness or any roster client's). The summary is printed on stdout and a recording's files are written, as for any other run. Also used when no run started (a missing `--harness` or harness file, an option value it cannot read); then stdout is empty and the reason is on stderr. |
| `2` | Usage error: an unknown command, a `--profile` kind `r-engine` does not know, `R_ENGINE_HOST_CALL` / `R_ENGINE_HOST_TOKEN` values it cannot use (an address that is not numeric loopback, one variable without the other), or a `--batch` with a host whose `R_ENGINE_MAX_WALL_SECONDS` is no cap (the whole batch, before any job, an empty one too). |
| `101` | `r-engine` panicked (a bug): no summary. |
| `124`, `125`, `126` | A process guard stopped the run ([below](#limits-and-process-guards)): `124` a valid wall-clock cap that came (a cap that is no cap is a `1` or a batch's `2`, before anything runs). After `126` the summary is printed, with status `error`. |

Through `--service`, the client exits with the job's code, and `r-engine serve --status` counts a job that exited non-zero (other than `125`) under `jobs.failed`. A caller should read the summary whenever stdout has one: exit `1` with a summary is a run that failed, not a crash.

## Limits and process guards

`r-engine` enforces timeouts and resource limits (`src/watchdog.rs`) to keep a runaway script from hanging the machine:

| Guard | Default | Flag / Env | Exit code |
|---|---|---|---|
| Script execution timeout | 10 s of the work clock (or 60 s of the run thread's CPU time) per non-yielding resumption, counted from its start (a long call in it included; the same safepoint in every run, with or without `--profile`) | `--script-timeout <s>` / `R_ENGINE_SCRIPT_TIMEOUT` (`0` = off) | Raises `Script timeout: exhausted allowed execution time` on every safepoint (un-catchable by `pcall`); logs `r-engine: script timeout <n> at <stack>` |
| Max script timeouts | 3 timeouts abort the run | `--max-script-timeouts <n>` / `R_ENGINE_MAX_SCRIPT_TIMEOUTS` (`0` = never) | `126` (status `error` in summary) |
| Wall-clock cap | `600 + 20 * --seconds` s for the process (a `--service` client's waits for its job no longer either). A `--batch` job has a cap of its own only when its arguments give `--max-wall-seconds`, or, in a batch with a host (`R_ENGINE_HOST_CALL`), always unless a `0` turns it off: its flag, else `R_ENGINE_MAX_WALL_SECONDS`, else the default for the job's own `--seconds`; it counts from when its worker takes the job, its setup included, and is looked at after the setup (a job whose setup used it all runs none of its harness), at frame boundaries and at script safepoints (a non-yielding resumption that runs past it gets the script timeout). NaN, a negative, infinite or too large value, text that is no number, and a variable that does not decode as text fail the command before it runs (exit `1`; a host's batch: the whole batch, exit `2`, as above) | `--max-wall-seconds <s>` / `R_ENGINE_MAX_WALL_SECONDS` (`0` = off) | `124` (a valid cap that came) |
| Parent process watchdog | Exits immediately if spawning process dies | `--no-parent-watch` / `R_ENGINE_PARENT_WATCH=0` | `125` |

When running via `--service`, the client enforces wall-clock and parent watches; if the client disconnects, queued jobs cancel and running jobs stop before the next frame (`exit 125`, no files written).

**Script resource limits (raised as script errors without crashing `r-engine`):**
- `task.spawn`/`defer`/`delay` error past **900,000** held registry values (`wait` errors past **950,000**, protecting `mlua`'s 1M reference stack; see [engine.md](engine.md)).
- `HttpService:JSONEncode` rejects cyclic tables and nesting past **300** levels.
- Commands and service workers run on a **64 MiB** OS stack.

## What a recording holds (`r-engine record`)

`r-engine record` writes:
- `scene.rbxm`: every instance that ever entered `Workspace` (in its initial state, hidden before entry and after removal), and in a client's recording its players, teams and core GUI switches: `~Players`, a Players service holding each Player (the local player first) with its `Character`, `Team` and `leaderstats`; `~Teams`, a Teams service holding the teams; `~StarterGui`, a StarterGui whose boolean properties are the `SetCoreGuiEnabled` switches and `TopbarEnabled`. When no place's Lighting stands for the run's (no Studio hierarchy, no value, attribute or child that a place gave Lighting, no `Clouds` in the Terrain), the scene also holds `Lighting`: the run's Lighting as the first frame found it, as a place file holds one, which a renderer draws in; any other run's Lighting is its place's (r-object's `--lighting-from`).
- `playback.json`: compact `r-object`-compatible timeline: appearances/removals, `set` actions, keyed tweens, motion tracks, `Emit(n)`/`Clear()` (including emitter world CFrame at emit time; an `Emit` after a frame's render carries the next frame's time, as a client spawns it then), reparents, post-spawn instance references (the players' `Character` and `Team` among them), the players' `DisplayName`, `FaceControls` values (a dynamic head's face; files keep none), the core GUI switches, and `Lighting` changes.
- `events.json`: timestamped prints, warnings and errors in `output` (loopback runs tag each line with `side`, and a roster's client lines with `userId` too), and the sound log in `sounds` ([below](#the-sound-log-eventsjson-sounds)).
- `camera.json`: camera keyframes.
- `summary.json`: run summary (also printed to stdout, with a short `r-engine: record ...` line on stderr). Its `sounds` counts the sound log's `play` and `resume` rows.

### The sound log (`events.json` `sounds`)

The sound log says what a mixer needs to play a recording's sounds back: a row for each change of what a Sound plays, written when the change happens, with everything it plays from then on. `events.json` holds `"soundVersion": 2`. A file without `soundVersion` is version 1: rows of `event` `play` (a `Play`, `Resume` or `PlayLocalSound` call) or `stop` (`Stop` or `Pause`) with `time, frame, event, local, sound, soundId, volume, playbackSpeed`, read when the frame was sampled.

The log comes from the recorded side only (a loopback run's client, or the server with `--record-side server`). Rows are in the order their changes happened, and `time` never decreases. In the file each row is one line of compact JSON (the example is spread out to read), and so is each `listener` entry (below); `events.json` is otherwise pretty JSON, and its spacing carries nothing a reader needs. Example row:

```json
{
  "time": 0.2,
  "frame": 12,
  "event": "resume",
  "voice": 1,
  "local": false,
  "sound": "Workspace.Speaker.Tone",
  "soundId": "rbxassetid://9100000007",
  "volume": 0.25,
  "groupVolume": 0.5,
  "playbackSpeed": 1.0,
  "timePosition": 1.55,
  "looped": false,
  "playbackRegion": null,
  "loopRegion": null
}
```

| Field | Meaning |
|---|---|
| `time` | Seconds on the recording's timeline, which `playback.json` and `camera.json` also use (frame `n` at `n / fps`, or its `--frame-times` moment), when the change happened. A change made at a frame's start, before its simulation step (a remote's handler, a legacy `wait` resuming), carries the previous frame's time, as `time()` does there. |
| `frame` | The frame whose sample took the row: the first frame drawn after the change. |
| `event` | `play`, `resume`, `pause`, `stop`, `end` or `set` (below). |
| `voice` | A positive integer for one playback, unique in the recording. Every row of that playback has it, across renames, moves and Sounds of the same name. |
| `local` | `true` for a `SoundService:PlayLocalSound` copy (a `PlayOnRemove` copy is `false`). |
| `sound` | The Sound's full name at the change, for display. Two Sounds can share it; use `voice` to tell playbacks apart. |
| `soundId` | The asset the voice plays. |
| `volume` | The Sound's own `Volume`. |
| `groupVolume` | The gain of the group the Sound's `SoundGroup` property names (a Sound parented under a group is not in it): the group's `Volume` times that of each SoundGroup it is parented to in turn, up to the first parent that is not one; `1` without a group, or with one outside the DataModel (no parent, under something with none, destroyed). Products above 1 are not held (a client heard 10 × 10 at 100). The voice's gain is `volume * groupVolume`. |
| `playbackSpeed` | The Sound's `PlaybackSpeed`: source seconds played per second (`0` holds the voice in place while it still plays). |
| `timePosition` | Where in the asset (seconds) the voice is at `time`. |
| `looped` | The Sound's `Looped`; `false` for a copy (a local play, `PlayOnRemove`'s), which plays once. |
| `playbackRegion` | `null`, or `[start, end]` in source seconds: with `PlaybackRegionsEnabled`, the part of the asset played (held to the asset's length once it loaded). |
| `loopRegion` | `null`, or `[start, end]`: the part a looped voice loops, within the played part. |

What each event does to its voice:

- `play` starts it from `timePosition`: `Sound:Play()`, at the call. It opens the voice, or starts an open voice again (a `Play()` of a playing or paused Sound). A `Play()` of a Sound whose asset is still loading is heard at the call too, as a client's audio starts in the call's mixer block whether the asset was loaded or not; a Sound played outside the DataModel is heard when it comes in. A Sound whose asset r-engine cannot load is never heard and writes no rows; the run's output then has `Failed to load sound <id>: <why>`. A copy is a `play` of a voice of its own: a local play (`PlayLocalSound`), and `PlayOnRemove`'s, for each time a Sound with it set leaves the DataModel (`Destroy`, `Parent` nil, an ancestor's either; a Sound never in it, or already out of it, plays none).
- `resume` starts it from `timePosition` in any other way: `Resume()`, a `Playing = true` write, or the asset loading again after the Sound came back into the DataModel or took a new `SoundId` while playing. With no open voice it opens one.
- `pause` holds it where it is, open for a later `resume` or `play`: `Pause()`, a `Playing = false` write, the Sound leaving the DataModel, or a new `SoundId` until that asset loads.
- `stop` closes it: `Stop()` of a playing Sound, or the Sound destroyed or freed while its voice is open.
- `end` closes it at its natural end (a voice that is not looped reached the end of its asset or playback region).
- `set` changes it in place without starting or stopping it: a `TimePosition` write (a seek; one before the playback region plays from the region's start from the write, as a client's does), `PlaybackSpeed`, `Volume`, `Looped`, the regions, the Sound's `SoundGroup`, a group's `Volume` or parent, a group leaving or coming back into the DataModel, or a new `SoundId` while it is held. A region changed while the voice plays is heard at the next frame's sound step, where the playhead takes it (a client's audio follows it a frame after the write). A `set` also comes from a frame whose script work ran over its length: the game clock, and every playhead with it, then moves further than the frames do (by up to 1/15 s a frame), and the row moves each playing voice to where its playhead is.

Each row gives the voice's whole state, so a reader can apply a row without looking at earlier ones. After `stop` or `end`, the next start of that Sound is a new voice. Each copy is its own voice that starts with one row: it plays from `timePosition`, the Sound's `TimePosition` as a read gave it at the call or the removal (a playing Sound's playhead, a paused one's place), to the end of its played part, never looped, and nothing done to the Sound afterwards reaches it. It plays in the SoundGroup the Sound had then, so while it plays, a `set` of the copy follows that group's gain (the group's `Volume`, the groups it is moved into), as a client's copy does. Once that group leaves the DataModel, the copy's last `set` has `groupVolume` 1 and it plays without a group from then on, even if the group comes back. Loops write no rows.

To mix a voice: from each row, advance `timePosition` by the elapsed time times `playbackSpeed` while the voice plays. A client plays a mono asset at `volume × groupVolume × √½` in each ear and a stereo one left to left and right to right at `volume × groupVolume`. With a `playbackRegion`, play only that part (a position before its start plays from the start). A looped voice goes round from the end of `loopRegion` (or of `playbackRegion`, or of the asset) to its start, keeping the time past the end. A voice that is not looped ends at the end of its played part. To start a clip partway through, apply every row up to the clip's start, then continue each open voice from its last row. A reader ignores fields it does not know: one that knows no places (below) mixes every voice flat. `tests/data/sound-log/events.json` is a shared example of every event: its recording is `tests/data/sound-log/harness.luau`, and its tones are `tests/data/sounds/two_44k_mono.ogg` (`rbxassetid://9100000007`, 2 s) and `half_44k_mono.ogg` (`rbxassetid://9100000006`, 0.5 s).

#### Where a voice is heard from

A Sound whose parent is a `BasePart` or an `Attachment` is heard from there, as a client hears it: quieter the farther it is from the listener, and panned to the side it is on. Every row of such a voice has six more fields, and `events.json` has `listener`:

| Field | Meaning |
|---|---|
| `emitter` | `{kind, path, position}`: `kind` is `BasePart` or `Attachment`, `path` the parent's full name (for display), `position` `[x, y, z]` in world studs: a part's `Position` (its centre, whatever its size), an attachment's `WorldPosition`. `null` on the rows of a voice that was placed before and now plays flat (its Sound moved to the Workspace, a Folder or a Model). |
| `rollOffMode` | The Sound's `RollOffMode`: `Inverse`, `Linear`, `LinearSquare` or `InverseTapered`. |
| `rollOffMinDistance`, `rollOffMaxDistance` | The Sound's, in studs. |
| `rollOffScale` | `SoundService.RolloffScale`. |
| `dopplerScale`, `distanceFactor` | `SoundService.DopplerScale` and `SoundService.DistanceFactor`, which set how much a moving voice's pitch changes (below). Optional: a missing one means 1 and 3.33; a recording from before they were written has neither, and its voices play without Doppler. |
| `listener` (top level) | `[{time, cframe}]`: the CFrame the recorded side hears from (12 numbers, as in `camera.json`), from the first placed voice on and at each change: the CurrentCamera's CFrame; the CFrame given to `SoundService:SetListener`; with `ObjectPosition`, the object's position turned as the camera is; with `ObjectCFrame`, the object's CFrame (a Model's pivot). |

A voice that never was placed has none of these fields, and a recording without one has no `listener`: its `events.json` holds what an older r-engine wrote. A placed voice writes a `set` at each frame where its place, roll-off, `RolloffScale`, `DopplerScale` or `DistanceFactor` changed (at most one row a voice a frame, none while it keeps still). Such a row's `timePosition` is where the voice's previous row has played to (unrounded), so a reader that starts the voice again at every row, as a flat one does, plays on without a seam. A local play (`PlayLocalSound`) of a placed Sound is heard from where its Sound's parent was at the call, as a client hears it: its one row carries that place, which it keeps (the part moving or the Sound moving afterwards changes nothing). A `PlayOnRemove` copy is heard from where the Sound's parent was at the removal (the part it left, when it was the Sound that left), and keeps that place too.

To mix a placed voice as a 0.747 client does (measured on own tones; every level within 0.1 % of the flat one): with `d` its distance from the listener, `d' = min + max(rollOffScale, 0.001) × (d − min)`. Its gain is 0 when `d > max` or `d' ≥ max`, 1 when `d ≤ min`, else `min / d'` (Inverse), `(max − d') / (max − min)` (Linear), that squared (LinearSquare), or the lesser of Inverse and LinearSquare (InverseTapered). With `x` the direction to it along the listener's RightVector (0 at the listener), the left ear hears `gain × (√(2 − x²) − x) / 2` of a mono source and the right ear `gain × (√(2 − x²) + x) / 2`, where a flat mono Sound is `√½` in each ear. A stereo source is its channels summed and panned so. Front and back, and above and below, sound alike.

A moving voice changes pitch as a client's does (Doppler, measured the same way): its pitch is multiplied by `1 + dopplerScale × v / (distanceFactor × 10,190)`, where `v` is the speed in studs a second at which emitter and listener close on each other along the line between them (negative as they part). The emitter's velocity comes from two of its rows one `frame` apart and holds for one frame after the second; the listener's from two `listener` entries a frame apart. A moving emitter writes a row every frame, so its velocity is known while it moves. A client hears a one-frame jump after a hold (a teleport) on only about half of them, so a jump between rows more than a frame apart gives no velocity. `tests/data/sound-log/spatial/events.json` (recorded from `spatial/harness.luau`) is a shared example.

#### AudioPlayers in the sound log

An `AudioPlayer` whose output reaches an `AudioDeviceOutput` along Connected wires is heard in the log as a client hears it (a 0.747 client's output, two sessions of own tones), with the rows a Sound's voice has:

- **Flat:** its paths to an output that pass no `AudioEmitter` are one voice. `sound` is the player's full name, `soundId` its `Asset`, `volume` its `Volume`, `playbackSpeed`, `looped` its `Looping`, and the regions are given only when they are not the whole asset. `groupVolume` is the sum over those paths of each path's `AudioFader` volumes multiplied together (a bypassed fader counts 1). Gains above 1 are kept: a client plays a fader at `Volume` 2 twice as loud. Mix it as a Sound's: a mono source at `volume × groupVolume × √½` in each ear, a stereo one channel to channel.
- **Through an emitter:** its paths into an `AudioEmitter` heard by an `AudioListener` (both in the DataModel, of one `AudioInteractionGroup`), then from the listener to an output, are a second voice with `groupVolume` 0 and `ears: [left, right]`: each ear's share of the source, summed over those paths. A path's share is the emitter's `GetAudibilityFor` the listener, times the faders after the listener, panned by the law above with `x` the direction to the emitter along the listener's RightVector. Play a mono source at `volume × left` and `volume × right`; a stereo one is first mixed down to `(left channel + right channel) × √½`, as a client does. A row with new shares is a `set` at the frame they changed, reached over one mixer block. A reader that knows no `ears` plays the voice at gain 0, so it hears nothing of it.
- **Effects:** `effects`, on the rows of a voice whose paths pass any, names the classes of the effects there that change the sound and are not bypassed (`["AudioFilter", "AudioReverb"]`). The log does not describe what they do: a mixer plays the voice without them.
- **Rows:** the voice is read at each frame's sample. `play` when it is first heard (playing in the DataModel, its asset loaded or loading, an output reached), `set` when a field changes or its playhead jumps (a `TimePosition` write), `stop` when it is no longer heard (`Stop`, a wire undone, the player or the output out of the DataModel), `end` at its natural end with the end of its played part. Each row's `timePosition` is where the player's playhead is. These voices have no `emitter` or roll-off fields; where they are heard from is in `ears`.
- **Not heard:** a path ending at something with no output (an `AudioAnalyzer`, an `AudioRecorder`), an `AudioDeviceOutput` outside the DataModel, a wire whose pins do not connect. A recording without an `AudioPlayer` writes what it wrote before.

### Sub-frame timing sensitivity (`--timing-check`)

Pass `--timing-check` (or `R_ENGINE_TIMING_CHECK=1`) to test whether your script's visual or audio output depends on intra-frame `os.clock()` speed. `r-engine` re-records across scaled in-frame work clocks covering real client variance:
- Desktop calibration spans `0.63–1.35x` client time → probes `0.74x` (fast desktop), `1.59x` (slow desktop), and `6.6x` (slow phone, since phones run `2.13–4.16x` slower than desktop).
- `--device phone` (already `2.77x`) probes `0.56x` and `2.50x`.
- Override probe factors with `R_ENGINE_TIMING_PROBES=a,b`.

Each probe diffs `playback.json`, `camera.json`, `events.json`, and per-frame `frame_work_ms`. The result goes to `timing.json` and `summary.timing` (`hinges`, earliest divergence, tested `range`), and `r-engine` cleans up the temporary probe files. A recording with a host (`R_ENGINE_HOST_CALL`, [Context.HostCall](#talking-to-the-program-that-started-the-run-contexthostcall)) skips the check: a probe would record it again and talk to the host each time; `summary.timing.skipped` and the status line say so.

## Sounds

A `Sound` loads its `SoundId` while it is in the DataModel and plays on r-engine's clock ([engine.md](engine.md) "Sounds"): `TimeLength` is the asset's own length, `TimePosition`, `IsPlaying`, `IsPaused`, `Ended`, `DidLoop`, `PlaybackSpeed`, the regions and `Pause`/`Resume`/`Stop` follow it, with no audio device.

- **Asset lookup:** `<state dir>/sounds` cache →
  external asset worker (`asset` command), as animations.
  Roblox delivers sounds as Ogg Vorbis, and some older uploads as MP3: r-engine reads a length from both, the frames a client plays.
- **A sound that does not load** (not cached under `--offline`, refused, neither Ogg Vorbis nor MP3, an `rbxasset://` file of Studio's but the eight a client's character sounds play) writes `Failed to load sound <id>: <why>` once an id and stays unloaded: `IsLoaded` false, `TimeLength` 0, and a `Play()` sets `Playing` and `IsPlaying` with the playhead at 0 and no `Ended`, as a client's does. A harness that waits on `Loaded` or `Ended` of such a sound waits until the run ends.
- **The audio graph:** an `AudioPlayer` loads its `Asset` the same way and plays on the same clock; Wires, pins, attenuation curves, audibility and `SoundService:GetMixerTime` answer as a client's do ([engine.md](engine.md) "The audio graph"). A recording's sound log hears an `AudioPlayer` whose wires reach an `AudioDeviceOutput` as a voice ([AudioPlayers in the sound log](#audioplayers-in-the-sound-log)).

## Animation

`Animator:LoadAnimation` (also via `Humanoid` and `AnimationController`) plays both `KeyframeSequence` and `CurveAnimation` clips, writing blended transforms to `Motor6D`, `AnimationConstraint` and `Bone` `Transform` properties every play-mode frame; in a loopback run a server's tracks, and a client's on its own character, play on the other side as a play session's do, each side posing its own rigs ([engine.md](engine.md) "Animation").

- **Asset lookup:** `--animations <dir>` (`<id>.rbxm`/`.rbxmx`/`.rbx`) → `<state dir>/animations` cache →
  external asset worker (`asset` command).
  Missing IDs warn once and load with `Length = 0`.
- **Async load latency:** First request for an animation asset resolves **0.45 s** later (matching Studio; `Length = 0` until loaded). Later loads of it, and assets awaited via `ContentProvider:PreloadAsync`, load immediately.
- `KeyframeSequenceProvider:GetKeyframeSequenceAsync` returns a `KeyframeSequence` copy (converting `CurveAnimation` just like Studio; errors if missing). `AnimationClipProvider:GetAnimationClipAsync` returns the clip copy. Registered clips return as registered.
- Roblox's default `Animate` script runs in a loopback run that has Roblox's default player scripts (`playerScripts`, "Client profile"): a character's default `Animate` gets Roblox's code from the Studio install, the client runs it, and its animations load through the asset lookup above. In any other run, or with no Studio install found, that `Animate` holds its animation values and no code.

## What is not simulated

- Particle/trail/beam visual simulation happens in `r-object`, not `r-engine` (`r-engine` records emits, switches, and transforms).
- With physics off, free assemblies follow r-engine's free-fall rules. With physics on (`--physics on` or `R_ENGINE_PHYSICS=1`; early, off by default), the engine simulates rigid bodies as Roblox's current default solver does, measured on Studio 0.747: contacts, joints, five constraint types (hinge, ball socket, prismatic, cylindrical, universal), movers, touch events and Humanoid movement. A place saved with `Workspace.NextGenerationPhysicsSolver = Enabled`, or a run with `--physics-solver nextgen`, steps with Roblox's Next Generation Physics Solver (the Studio beta) instead, measured on Studio 0.749. Spring, rope, rod, torsion-spring and plane constraints are simulated only by the Next Generation solver: under the legacy solver they hold nothing, and the run's `unemulated` report lists each one that would act (Enabled, both attachments on two parts in the Workspace). Sliding-ball constraints are not simulated in either solver. [Physics](engine.md#physics)
- Spatial queries treat `Block` as box, `Ball` as sphere, `Cylinder` as cylinder, wedges and corner wedges as their own shapes, and all other parts (`MeshPart`, unions) as oriented bounding boxes; with physics on, a `Raycast` meets a MeshPart's or union's saved collision pieces ([MeshPart and union physics](engine.md#meshpart-and-union-physics)).
- Rigid joint kinematics (`Weld`, `Motor6D` + `Transform`, `WeldConstraint`, etc.) **are** simulated: moving a `HumanoidRootPart` moves the attached rig ([engine.md](engine.md)).

## The warm service (`r-engine serve` / `--service`)

`--service` delegates `r-engine run` and `r-engine record` to a warm `r-engine serve` daemon sharing the same build and environment. The daemon keeps the reflection database, compiled module bytecode, and converted bundle plans in memory (~0.25 GB idle) while isolating every job in its own fresh engine, Luau VM, and `DataModel`.

- **Auto-start & lifecycle:** A lone command runs in-process (avoiding ~0.4 s daemon startup). A second invocation within 10 s starts the daemon detached, with no copy of the binary where the system allows: on Linux and macOS it runs the binary itself (a running program's file can be removed and replaced there), and on Windows a hard link to it in `<state dir>/bin`, so Cargo and installers that remove or rename `r-engine` before writing the new one still work while a service runs (a newer build's service replaces it; the link is a copy where none can be made, such as a state dir on another volume). With the link, the binary cannot be written over in place while its service runs, because Windows refuses that for a running program: `R_ENGINE_SERVICE_LINK=0` makes the service run from a copy in `<state dir>/bin` for that (a virus scanner reads every new copy of an executable in full), and `R_ENGINE_SERVICE_LINK=1` asks for the link on every system. Runs with CWD = `<state dir>` so git worktrees aren't locked, and exits 20 s after its last job (`--idle`, else `R_ENGINE_SERVE_IDLE`; health checks and pre-warming don't reset idle).
- **Concurrency:** Runs `R_ENGINE_SERVE_WORKERS` parallel workers (default: `clamp(min(threads/4, ram_gb/4), 1, 4)`, or `r-engine serve --workers <n>`), refusing concurrent starts when free RAM < 2 GB.
- **Service key & security:** Keyed by build +
  environment variables a run reads (`R_INTERFACE_*`, `R_ENGINE_*`, `R_OBJECT_*`).
  Binds to `127.0.0.1` only and requires `X-R-Engine: 1`, a local `Host` and an `X-R-Engine-Token` made from this account's service token; a request without them is answered `403` from its head, its body unread. Falls back to in-process if unreachable or when `R_INTERFACE_LUAU_PROFILE` is set.
- **Service token:** The first service of a state dir makes `<state dir>/services/service.token` (32 random bytes as hex) readable by this account alone: on Windows its owner is this account and its only access entry is this account's, elsewhere it is `0600` in a `0700` folder. A service uses an existing token file only while those permissions hold, and replaces one whose permissions do not. A request carries `X-R-Engine-Token: <proof>`, the hex HMAC-SHA256 of `<port>/<nonce>` keyed with the token file's text, where `nonce` is the service's own: its record (`<state dir>/services/<build>-<env>.json`) has it, and so does the `403` that refuses a request without a good proof. A proof works only for the one service it was made for, so the token never leaves the state dir and a program listening on a stale record's port gets nothing it can use. `r-engine`'s own clients send it; an older `r-engine` gets a `403` that says to update it.
- **Prepared checkpoints (`Context.Checkpoint` / `FrameCheckpoint`):** When repeated jobs arrive within 10 s, idle workers pre-execute the harness up to its checkpoint (~0.2 GB per worker, up to 2 warm workers) and resume matching jobs directly if all pre-checkpoint reads (files, directory listings, wall-clock hour) remain unchanged. That cuts a typical 3 s sim from ~290 ms to ~35 ms, and the recording is byte-identical to the one the same job makes when it runs from the start.
- **Pre-warming (`r-engine serve --warm [engine options]`):** Starts the service if absent
  (using the same environment as recordings)
  and preloads recent module lists (`record/*.txt`), bundle plans, project scans, Studio hierarchy, and `Engine.Start`. Prints `{"warm":true,"modules":...,"modulesRead":...,"bundles":...,"bundlesRead":...,"seconds":...}`.

## Profiles and caches

Passing `--profile` alone prints wall-time mount/frame phases to stderr. Passing `--profile boundary` writes Luau-to-engine boundary crossing costs to `--profile-out <file.json>`.

Passing `--profile <kinds> [--profile-out <dir>]` runs the full profiling suite (`kinds` is a comma-separated list; unknown kinds exit `2`). Profiled runs execute in-process (never via `--service`), allocate nothing on the Luau heap, and do not alter `os.clock` or recordings. When no profile flags are set, runtime overhead is a single thread-local check. Environment fallback: `R_ENGINE_PROFILE`, `R_ENGINE_PROFILE_OUT`, `R_ENGINE_PROFILE_COUNTERS`.

### Profile kinds

| Kind | What it records |
|---|---|
| `work` *(aliases: `instructions`, `lines`)* | Exact VM instruction counts and client-priced work-clock ms per function, line, opcode, caller/callee, and C function call site (`table.sort`, `Instance:GetAttribute`, etc.). Deterministic across runs. Tracks `-O2`-inlined local functions separately under `inlined functions`. |
| `caches` | Exact software counts from the patched VM (`patches/luau/12-profiling.patch`) for every Luau inline cache site (hits, repredictions, absent keys, inserts, rehashes, metatable walks, unsafe envs, non-table metamethods) and fast-call builtin hits/declines with savings breakdowns (`charged_work_us` = `first_touch_us` + `outcome_charged_us`; `presized_us` for rehashes; `decline_charged_us` vs. `fast_equivalent_us`; uncharged outcomes priced in `extra_work_us` from committed ratios in `profiler/prices.rs`, excluding noise). Also tracks `r-engine`'s internal caches under `emulator` and game facts under `game`. Tool/harness overhead is separated into `luau_caches.tool` / `builtins_tool`. (Software caches only: CPU hardware cache misses are in `hw`.) |
| `alloc` | Every VM allocation by type (tables, table storage, functions, strings, userdata by class/datatype, threads/stacks, buffers, prototypes) and Luau call stack (every allocation unless sampled via `--profile-alloc-step <bytes>`), plus table growth rehashes (`alloc.rehash`: rehash stack, creator stack, moved keys, before/after sizes). |
| `heap` | Reachable heap snapshots at start, each `Context.ProfilePhase` mark, and end; taking one forces no GC. Reports reachable bytes by type/class, biggest retainers (dominated size + retention path), reachable allocations by stack, reachable table shapes/distributions/nesting/rehashes (`tables`), uncollected garbage separately, and GC work (steps, cycles, bytes freed, host time). |
| `timeline` | Per-frame rows (split at mid-frame phase marks): work (`game_ms` / `harness_ms`), instructions, heap, allocs, GC, live/unparented/destroyed instances, connections, and threads, plus compact `function_stats`, over-budget `node_frames`/`site_frames`/`replacement_frames`, and `function_contexts`. (Host time/cycles omitted when slow profilers are active; `cpu` supplies them.) |
| `cpu` | Unestimated OS measurements: run-thread CPU cycles/time by phase and frame, process CPU time, page faults, working set / private bytes growth, and peak frame working set. When combined with slow kinds (including `all`), runs an automatic uninstrumented pre-pass into `<profile>/cpu-pass` first (flagging `cpu.pass_differs` if timeout/frame counts diverged). |
| `hw` | Windows CPU hardware performance counters on the run thread ([Hardware counters](#hardware-counters)). |
| `phases` | Hierarchical wall-time phase tree (`phase_tree` in `profile.json`, where own times sum to total command time). |
| `time` | 1 ms CPU-time-weighted safepoint sampling (~1.2x slowdown on tight loops): attributes host CPU time across Luau call/return/loop safepoints, C calls, engine steps, and `-O2`-inlined functions (`inlined.estimated_time_ms`). |
| `boundary` | Luau-to-engine crossing report (`boundary.json`): flags repeat unchanged property reads (same call / caller / cross-function) and no-op writes. |
| `all` | Shorthand for `work,caches,alloc,heap,timeline,cpu,phases`. (`time`, `hw`, and `boundary` are requested explicitly; `all` takes ~1.3x longer due to the separate `cpu` pass.) |

### Profile outputs and scoping

Writes to `--profile-out` (default `<out>/profile` for `record`, `<state dir>/r-engine-profile` for standalone `run`, `./r-engine-profile` in a checkout):
- `summary.txt` (also stderr), `profile.json` (`version: 2`), `report.html` (self-contained interactive report), `profile.speedscope.json`, and folded flame-graph stacks (`work.folded` in us, `instructions.folded`, `time.folded`, `alloc.folded`, `alloc.counts.folded`, `heap.folded`, `counters.<name>.folded`).
- `--profile-top <n>`: row limit in text tables.
- `--profile-phase <a,b|all>`: phase filter for summary tables and boundary reports (defaults to `steady` if marked via `Context.ProfilePhase`, else all phases).
- **Game vs. harness split:** Harness code (`ReplicatedStorage.RInterfaceFixtures` + `r-interface.record`) is isolated from game code in summaries and `profile.json` (`harness`, `harness_self_work_ms`, `harness_cold_work_ms`, `scope`); `r-engine`'s own wrapper chunks carry `tool = true`.
- **Work breakdown & fidelity:** Each function splits `self.cold_work_ms`, `collector_ms`, `dispatch_ms`, `by_provenance_ms`, and `saving_ms` (hot work + exclusive cold charges). `profile.json` also records `cold` objects, `handlers`, `resumptions`, `clock_reads` (detecting `budget_loop` patterns reading `os.clock` repeatedly per frame), `unmeasured_fires`, `work.prices`, `work.unpriced` (`0` for cache-tiered large buffers, with `priced_large_buffer_fresh_bytes` and `priced_large_buffer_big_bytes`), `scope.engine` operation counts (`cloned`, `created`, `destroyed`, `entered`, `writes`, `changed`, `geometry`, `toggles`, `pivots`, `bulk_moved`, `emits`, `queries`), per-mark cumulative counters (`marks` / `end`), and weighted calibration error bands (`fidelity`, folding phone scaling spread into `band`).

### Comparing and regenerating profiles

- **`r-engine profile diff <before> <after> [--out <dir>]`:** Writes `diff.txt` (printed), `diff.json`, and `diff.html`. Pairs functions by module/name, and anonymous closures across line moves via `code_hash`/`source_hash` (`moved from :15 to :18`). Separates `price only` functions (identical calls, instructions, and opcode histograms whose delta is explained within 0.01% + 2 us by shifted cold/first-use charges), hides < 1 ns floating-point order noise, marks single-run measured metrics (`~`) without verdicts, omits stepped-interpreter host times, and compares profiles of two `profile.json` versions (one without `version` is version 1) on what both measure alike: a note names the two versions; functions still pair and their allocations compare, while their work, calls and instructions (`-` in the tables) are left out, as are the lines, host time and Luau's and r-engine's cache counts.
- **`r-engine profile report <dir>`:** Reprints `summary.txt` and regenerates `report.html` from `profile.json`.

### State directory caches

`<state dir>` keeps time-saving caches (all validated automatically; stale entries fall back cleanly):
- `animations/<id>.rbxm`: cached animation clips (delete to re-fetch).
- `sounds/<id>`: cached sound assets, as delivered (Ogg Vorbis), that a `Sound`'s `TimeLength` is read from (delete to re-fetch; with `--offline`, a sound not cached here or in the worker's own cache stays unloaded).
- `model-bundles/`: versioned bundle files (`asset-<AssetId>-v<Version>.rbxm`), manifest catalog, memory-mapped compiled `<file>.plan` files (keyed by `build.rs` conversion digest), and `recent-*.txt` preload hints.
- `record/<harness-and-project>.txt`: module list from the previous run for parallel pre-compilation.
- `services/`, `bin/`, `serve.log`: warm service state.

## Hardware counters

*(Windows only)* `--profile hw` reads real CPU PMU counters on `r-engine`'s run thread to diagnose memory stalls, cache-miss latency, and branch mispredictions inside `r-engine`'s interpreter. (Use `work` to estimate Roblox client frame costs; use `hw` to see why code stalls on hardware.)

Because user-mode processes cannot execute `rdpmc` or open kernel PMU traces on Windows, `r-engine` talks to a local Windows service (`tools/hw-counters/`, see [its README](../tools/hw-counters/README.md)).

### Installing the service (two-step, non-elevated build)

1. From a **standard (non-elevated)** PowerShell:
   ```powershell
   powershell -NoProfile -ExecutionPolicy Bypass -File <checkout>\tools\hw-counters\setup.ps1
   ```
   Compiles the zero-dependency Rust binary in `%LOCALAPPDATA%\r-engine-hw-counters-build` and prints its SHA-256, the script's SHA-256, how to launch a profile-free elevated shell (`Start-Process powershell.exe -Verb RunAs -ArgumentList '-NoProfile -ExecutionPolicy Bypass'`), and the exact hash-checked install command.
2. Run that printed command in the elevated shell. It verifies both SHA-256 hashes before writing, locks down `%ProgramFiles%\r-engine-hw-counters` with an explicit Administrators/SYSTEM-only write ACL (rejecting symlinks/junctions), installs the service, and runs `r-engine-hw-counters probe`. Pass `-User <name>` to install for another account or `-Uninstall` to remove. Re-run `setup.ps1` whenever counter tables change.

**Service privileges & limits:** Runs as `LocalSystem` trimmed to `SeSystemProfilePrivilege` + folder traversal (falling back to default LocalSystem privileges only if the probe requires it), starts on demand, idles out after 1 minute, serves only the installed user over a local pipe (1 connection/process, up to 8 concurrent clients sharing one kernel trace session on matching/subset counters, max 30 min/client), and caps captures at **2,000,000 context-switch slices** (~180 MB; 3 s on busy idle loops, 23–64 s on typical runs, ~280 s on heavy frames; truncations are flagged **CUT SHORT**). On AMD Family 1Ah (Zen 5), registers PMC events via `wpr.exe` until reboot; no kernel driver is installed.

### Available counters and derived metrics

Default 6-counter set (matching Zen 5's 6 simultaneous PMCs): `instructions,cycles,load-stall-cycles,miss-buffer-occupancy,miss-buffer-allocs,branch-misses`. Override with `--profile-counters a,b,...` (legacy aliases `l1d-misses`, `l2-misses`, `llc-misses`, `l1d-accesses` still work; any source listed by `r-engine-hw-counters sources` / `wpr -pmcsources` is accepted).

| Counter | Measures | AMD Family 1Ah (Zen 5) event |
|---|---|---|
| `instructions` | Retired instructions | Built-in |
| `cycles` | Core clock cycles | Built-in |
| `load-stall-cycles` | Cycles with no retirement while oldest op waited on load data | `ex_no_retire.load_not_complete` (`0xD6`, `0xA2`) |
| `op-stall-cycles` | Cycles with no retirement while oldest op was incomplete | `ex_no_retire.not_complete` (`0xD6`, `0x02`) |
| `no-retire-cycles` | Cycles with no retirement for any reason | `ex_no_retire.all` (`0xD6`, `0x1B`) |
| `miss-buffer-occupancy` | Sum of outstanding L1D misses per cycle (up to ~20 overlapping) | `ls_alloc_mab_count` (`0x5F`) |
| `miss-buffer-allocs` | L1D miss-buffer entries allocated (loads, stores, prefetcher, page walks) | `ls_mab_alloc.all_allocations` (`0x41`, `0x0F`) |
| `miss-buffer-allocs-ls` | Load/store pipe miss-buffer allocations (includes page walks) | `ls_mab_alloc.load_store_allocations` (`0x41`, `0x07`) |
| `miss-buffer-allocs-prefetch` | Hardware prefetcher miss-buffer allocations | `ls_mab_alloc.hardware_prefetcher_allocations` (`0x41`, `0x08`) |
| `demand-fills` | L1D cache-line fills for demand loads/stores (1/line; excludes prefetched lines) | `ls_dmnd_fills_from_sys.all` (`0x43`, `0xFF`) |
| `demand-fills-beyond-l2` | Demand fills served past local L2 | `ls_dmnd_fills_from_sys` (`0x43`, `0xFE`) |
| `demand-fills-beyond-l3` | Demand fills served past local L3 (remote cache / DRAM) | `ls_dmnd_fills_from_sys` (`0x43`, `0xDC`) |
| `ls-dispatched` | Dispatched load/store ops (including speculative) | `ls_dispatch.all` (`0x29`, `0x07`) |
| `branches`, `branch-misses` | Retired and mispredicted branches | Built-in |

**Derived metrics:**
- **Load stall share (`load-stall-cycles / cycles`):** Primary impact metric: it captures every stall, whether or not demand fills counted the line.
- **Load stall cycles per 1,000 instructions:** Stall cost normalized to work.
- **L1D miss latency (`miss-buffer-occupancy / miss-buffer-allocs`):** Average miss duration (~12–16 cycles L2, 50–70 L3, hundreds DRAM; neutral informational metric, not colored better/worse).
- **L1D misses outstanding per cycle (`miss-buffer-occupancy / cycles`):** > 1 indicates overlapping misses (high stall share + low occupancy = dependent pointer-chase chain; high + high = bandwidth stream).
- **IPC**, **memory share of op stalls** (`load-stall-cycles / op-stall-cycles`), and per-1k-instruction event rates.

### Function attribution and accuracy

- **Context-switch bracket readings:** The run thread and a helper thread pin to one CPU (`R_ENGINE_HW_PIN=0` disables) and yield to take exact counter snapshots (~1.6–1.8 us/reading; self-overhead calibrated from 64 back-to-back readings and subtracted). Readings bracket the run, VM start, frames, phase marks, engine steps, coroutine switches with active sampled calls, and sampled Luau calls.
- **Adaptive call sampling:** Every function's first 4 calls are measured; functions averaging < 10 us are excluded from sampling (hysteresis stop at 7.5 us, periodically re-checked every 64 → 65,536 calls) and rolled into their callers to avoid context-switch cache perturbation. Calls >= threshold (starting at 100 us, dynamically tuned between 20 us and 1 ms to stay <= 10,000 call readings/s) are sampled 100%; shorter ones sample at `1 / (threshold / mean)`, weighted back so function totals sum exactly to the run total. Recursive calls sample up to 64 levels together as one unit.
- **Caveats:** Thin wrappers (`pcall`, comparators, `coroutine.wrap`) can show noisy positive or negative `self` estimates; read the callee's figure instead. `-O2`-inlined functions, `--!native` code, and C calls roll into their caller. Lines report call-site totals rather than per-line self counts. Pass `--script-timeout 0` during hardware measurements so the 0.1 s watchdog check doesn't inflate instruction counts by up to 20%.
- **Testing & fallback:** Verify with `r-engine-hw-counters probe` (48 kernel checks), `tools/hw-counters/attribution.ps1`, `tools/hw-counters/sampling.luau`, and `tools/hw-counters/setup-test.ps1`. If the service is unavailable, `r-engine` continues and logs why (`R_ENGINE_HW_COUNTERS=mock` uses synthetic cycle shares for tests; `R_ENGINE_HW_COUNTERS=console` talks to an elevated `r-engine-hw-counters serve`). Combining `hw` with slow profilers (`work`/`caches`/`alloc`/`heap`) logs a warning because profiler overhead enters the counters.

## What-if comparisons (`r-engine profile try`)

`r-engine profile try <file.luau>` benchmarks alternative Luau implementations side by side in fresh engines across growing input sizes and writes profiles, `compare.txt`, `compare.json`, and `diff/<variant>/` (see [tools/what-if/README.md](../tools/what-if/README.md) for examples).

### Variant module format

```lua
return {
	title = "t[k][v] or t[v][k]",          -- Optional (defaults to filename)
	about = "two keys, many values each",  -- Optional one-line summary
	sizes = { 10, 100, 1000, 10000 },      -- Input sizes n (default { 1 })
	frames = 1,                            -- Calls to run(), 1 per frame (default 1)
	per_frame = 1,                         -- Expected game calls/frame (sets materiality floor)
	setup = function(n) return data end,   -- Measured in setup phase
	variants = {
		["t[k][v]"] = function(data) return result end,
		["t[v][k]"] = { setup = function(n) return layout end, run = function(layout) return result end },
	},
	check = function(a, b, n) return a == b end, -- Optional (`true` = deep equality; omitted = digest match)
}
```

- Variants can be a dictionary (alphabetical order) or array `{ name, setup?, run }`; the first variant is the baseline.
- **Module versions:** Set `versions = { before = "old.luau", after = "new.luau" }` (or list of `{ name, file }`) with `setup(n, Module)` and `run(data, Module)`. Add `module = "ReplicatedStorage/Shared/Handler"` to inject each version via `Context.StandIn` inside a mounted project.
- **Correctness check:** Runs in a separate unprofiled engine. A variant whose result differs from the baseline wins nothing and causes exit code `1`.

### Options and methodology

| Flag | Description |
|---|---|
| `--out <dir>` | Output folder (default `<state dir>/what-if/<file>` standalone, `what-if/<file>` in checkout; refuses non-comparison folders). |
| `--sizes a,b`, `--variants a,b` | Subset of sizes or variants (first listed becomes baseline). |
| `--frames <n>`, `--rounds <n>`, `--max-rounds <n>`, `--time-ms <ms>` | Frame count, timed rounds (default `9`), adaptive round cap (default `3 * rounds`), warm batch target ms (default `10`). |
| `--jobs <n>` | Parallel processes for exact profiled runs (default `4`; timed runs always run serially). |
| `--no-time`, `--no-hw`, `--no-check`, `--keep-timed` | Skip host timing, skip hardware counters, skip result verification, or retain `timed/` folders. |
| `--script-timeout <s>` + engine flags | Forwarded to every variant run. |

**Exact vs. measured metrics & statistical verdicts:**
- **Exact (`1` profiled run):** `work_ms`, `warm_ms`, `insns`, `alloc_bytes`, `allocs`, `heap_bytes`, `gc_steps`, `gc_freed`, table shapes, `rehashes`/`rehash_keys`, `cold_tables`/`cold_ms`, and inline cache counts (`cache_hits`, `cache_lookups`, `cache_hit_rate`, `cache_uncharged_ms`). Clear difference threshold: >= 1%.
- **Host time (`--rounds` interleaved rounds + baseline A/A pair):** Uses fastest round as the headline metric. Paired verdicts discard > 1.15x single-run slowdowns via median polish, then require: two-sided sign test (`p <= 0.02`, tightened to `0.005` if adaptive extra rounds ran), 95% Hodges-Lehmann confidence interval excluding 1.0, shift exceeding both 2% and the 99th-percentile pooled A/A noise (and any separated A/A interval), and fastest-round agreement (>= max(shift/3, 2%)). Undecided pairs add 6 rounds at a time up to `--max-rounds`.
- **Hardware counters (`3` rounds when service installed):** Clear difference requires winning all 3 rounds by >= 5%.
- **Materiality floor:** Gaps below `floor.ms` (0.1% of a 60 FPS frame divided by `per_frame`, min 1 ns), < max(0.1% of instructions, 10), or < 1 KB are marked non-material (`material = false`, never `clear`).
- **Scaling (`scaling` / `functions`):** Fits `a + b * n^k` to isolate fixed per-call overhead `a`, reporting the asymptotic exponent `k` from the growing part between the two largest sizes alongside per-segment log-log slopes.

`compare.json` (`format: "r-engine-what-if"`, `version: 2`) stores full metadata, `metrics`, per-(variant, size) `runs` (`setup`, `run`, `host`, `hw`, `heap`, `tables` with allocation-site histograms/nesting/rehashes, `hot`), `scaling`, `functions`, `winners` (with `ranking` and `baseline` comparisons), `aa`, `noise`, `host`, `hw`, `check`, `diffs`, `notes`, and `fidelity_profile`. Exit codes: `0` clean, `1` run/check failure, `2` CLI error.

## The profile viewer

`r-engine profile view <dir> [<dir2>]` opens an interactive terminal UI (`r-engine-profile-view`, built alongside `r-engine` from `profile-view/` via `cargo build --release`) for a single profile, a before/after pair (opens on **Diff**), or a what-if folder containing `compare.json` (opens on **Compare**).

<img src="media/profile-view-source.webp" width="100%" alt="The Source view of tools/profile-demo/leaderboard.luau: each line's work, instructions and allocations beside the code on a heat scale, the sort's comparator the hottest line, and the selected line's opcodes below">

### Views

| Key | View | Shows |
|---|---|---|
| `1` | **Overview** | Totals (mount vs. frames), fidelity band, engine operation counts, frame sparkline, issues, and top game functions (with harness code separated unless > 99% harness). |
| `2` | **Flame** | Call-tree icicle graph starting on heaviest phase (`down` = heaviest callee, `enter` = zoom, `esc` = back out). |
| `3` | **Calls** | Selected function flanked by callers, callees, and hottest lines. |
| `4` | **Source** | Annotated Luau source with per-line heat, instructions, allocs, cache misses, and opcode breakdown for the selected line. |
| `5` | **Allocations** | Allocation sites (bytes, objects, mean size, steady bytes/frame, types, call stacks). |
| `6` | **Heap** | Reachable snapshots, top retainers/dominated sizes, breakdown by type, allocating stacks, and GC stats. |
| `7` | **Timeline** | Frame-by-frame columns by phase; compares selected frame against phase median across metrics/counters. |
| `8` | **Caches** | Luau inline caches by outcome and call site, plus `r-engine`'s internal caches. |
| `9` | **Issues** | Prioritized, measured optimization findings with exact/bounded savings and direct jump (`enter`) to offending lines/views. |
| `d` | **Diff** | Before/after headline, function/line/allocation deltas (`moved`, `gone`, `new`, `price only ≈`, measured `~`), and engine-op counts. |
| `c` | **Compare** | What-if log-log scaling plots, baseline ratios, clear winners (`◆`), ties/noise (`≈`), wrong outputs (`✗`), and table shapes (`enter` opens run, `D` diffs against baseline). |

### Navigation keys and colors

- **Movement & search:** Arrows / `hjkl`, `enter` (drill in), `esc`/`backspace` (back), `/` (search), `n`/`N` (next/prev match).
- **Controls:** `m`/`M` (cycle metric: Studio work, host time, instructions, alloc bytes, allocs, cache misses, hardware counters), `s` (sort), `f` (scripts-only mode folding C/engine calls into callers), `y` (copy name/path), `x` (swap diff side), `t` (light/dark theme), `?` (help), `q` (quit).
- **Colors:** Perceptually uniform inferno-like heat scale (>= 0.1% share, gray below), red `▲` / blue `▼` for regressions/improvements, 24-bit color when supported or nearest 256-color (`R_ENGINE_VIEW_COLOR=truecolor|256`; rendered screenshots always use 24-bit).

### Issue detection and pricing rules

Issues are generated from measured profile data alone (game code only, unless the run is harness-only):
- **Checks run:** Hot functions/lines, per-frame `table.sort`, inline cache misses/rehashes, fast-call builtin declines, redundant property reads and no-op writes, steady-state allocations & table growth, GC spikes, growing heap/connections/instances/threads, memory-stall functions (`>= 5%` of stall cycles and `>= 30%` of own cycles stalled under `hw`), super-linear scaling (`> O(n)` in `try`), and divergent variant outputs. Unpriceable issues explain why (**not priced: ...**) and rank after priced ones; missing prerequisites list under *not checked*.
- **Mean-rate pricing:** Every saving is expressed as `(removed_work - replacement_cost) / reported_frames` (even one-off events report their per-frame mean, because spreading work across frames does not save total work). Labels `steady`, `recurring`, and `once` are descriptive only.
- **Precision tags:**
  - **Exact:** Clock-charged site work minus known replacement cost (only exact prices enter clock-saving totals).
  - **Estimate:** Uncharged `extra_work_us` with `[low_ns, high_ns]` calibration spread (never added to clock totals or strongest-saving claims).
  - **At most:** Upper bound when rewrite setup cost is unknown.
  - **Part:** Recorded subtotal (e.g., sort, repeat read, unchanged write) that omits surrounding caller instructions; source edits default to bounding the complete edit by scoped code work. Only two operand-preserving builtin rewrites (`string.byte(s)` → `string.byte(s, 1)` and `string.sub(s, i)` → `string.sub(s, i, #s)`) maintain a strict site-only bound.
- **Display floor, overlap, and severity:** Listed if mean saving >= `41.7 us/frame` (0.25% of 60 FPS) or peak own frame >= 2.5% of frame budget (`1000 / fps`); remaining work rolls into one closing row. Totals deduplicate overlapping call-tree nodes/sites (`counted_ms`); frame hitches report contributors without double-counting work. Severity uses the worse of mean price (`1/10` budget = critical, `1/40` = serious, `1/200` = warning) and own work in over-budget frames (`> 1x` = warning, `+0.25x` = serious, `+1x` = critical). `timeline.issue_stats` records full-run activity so severity never depends on timeline truncation.
- **Caches & builtins:** Cache savings exclude invariant `first_touch_us` (and `presized_us` for rehashes); builtin savings subtract `fast_equivalent_us` and warm rewrite opcodes (`fix_instructions_us`; `fix_cold_us` is `null` where unknown). Early `unsafe_env` declines advise fixing environment + signature together without double-counting fallback cache lookups.

### Headless rendering (`r-engine profile render`)

Renders exact terminal views deterministically (default `160x48`, JetBrains Mono at `9x20 px/cell` for `--scale 1`):

```sh
r-engine profile render <dir> [<dir2>] --out <file.png|.svg|.txt|dir|-> \
    [--view <name>|all|<a,b>] [--metric <m>] [--select <fn|Module:line>] \
    [--keys "<keys>"] [--size <cols>x<rows>] [--theme dark|light] [--scale <n>] [--format png|svg|txt]
```

- `--out -` prints plain text to stdout (fastest way for agents to inspect `--view issues`).
- `--view all --out <dir>` exports every applicable view as `<dir>/<view>.png` and prints Markdown image lines.
- `--select` focuses a function or `file.luau:line`; `--keys` replays keystrokes (`"2 down enter"`, named keys `enter`, `esc`, `backspace`, `up`, `down`, `left`, `right`, `pgup`, `pgdn`, `home`, `end`, `tab`, `backtab`, `space`, `/text`).

## Environment variables

Many variables retain `R_INTERFACE_*` names for compatibility with `r-interface` tooling (full list in [engine.md](engine.md)):

| Variable | Purpose |
|---|---|
| `R_INTERFACE_STATE_DIR` / `R_INTERFACE_CACHE_DIR` | Override state/cache directory |
| `R_INTERFACE_VERBOSE=1` | Mirror script output to stderr |
| `R_INTERFACE_ENGINE_TIMINGS=1` | Print mount phase timings |
| `R_INTERFACE_ENGINE_DUMP=<file>` | Dump full instance tree after mounting |
| `R_INTERFACE_EPOCH` | Pin initial wall-clock timestamp |
| `R_INTERFACE_CLOCK` | Replay a recorded Studio clock |
| `R_ENGINE_CLIENT_PROFILE` | The default client profile (presets, files or inline JSON, as `--client-profile` takes them) |
| `R_INTERFACE_CAMERA`, `R_INTERFACE_PLACE_ID`, `R_INTERFACE_PLAYER`, `R_INTERFACE_PLAYER_ID`, `R_INTERFACE_PLAYER_DISPLAY` | Write fields of the client profile, below the command line's layers and flags |
| `R_INTERFACE_ROTATION_CLIPPING`, `R_INTERFACE_PROFILE_CALLBACKS` | Client/environment overrides |
| `R_INTERFACE_LUAU_PROFILE=<file>` | Folded Luau stack samples (`R_INTERFACE_LUAU_PROFILE_CLOCK=work`, `R_INTERFACE_LUAU_PROFILE_UNIT=us`) |
| `R_INTERFACE_LUAU_ALLOC_PROFILE=<file>` | Folded allocation bytes (+ `<file>.counts`; `R_INTERFACE_LUAU_ALLOC_STEP=<bytes>`, default `1024`) |
| `R_ENGINE_PROFILE`, `R_ENGINE_PROFILE_OUT`, `R_ENGINE_PROFILE_COUNTERS`, `R_ENGINE_HW_COUNTERS`, `R_ENGINE_HW_PIN` | Profiling & hardware counter controls |
| `R_ENGINE_SCRIPT_TIMEOUT`, `R_ENGINE_MAX_SCRIPT_TIMEOUTS`, `R_ENGINE_MAX_WALL_SECONDS`, `R_ENGINE_PARENT_WATCH` | Watchdog & limit controls |
| `R_ENGINE_HOST_CALL`, `R_ENGINE_HOST_TOKEN` | The program a harness's `Context.HostCall` talks to: its numeric loopback `ip:port` and the token sent first (read once and taken out of the environment at start; "Talking to the program that started the run") |
| `R_ENGINE_DEVICE` (the client profile's `device.kind`), `R_ENGINE_TIMING_CHECK`, `R_ENGINE_TIMING_PROBES`, `R_ENGINE_FROZEN_CLOCK`, `R_ENGINE_SERVE_WORKERS`, `R_ENGINE_SERVE_IDLE`, `R_ENGINE_SERVICE_LINK`, `R_ENGINE_ASSET_WORKER`, `R_ENGINE_ASSET_WORKER_ARGS`, `R_ENGINE_VIEW_COLOR` | Runtime, service, and viewer controls |
| `R_ENGINE_LOCALIZED_PLACES`, `R_ENGINE_MATCH_PLACES` | Place IDs with extra client localization/geometry write costs ([engine.md](engine.md)) |
