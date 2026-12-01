//! AnimationTracks: Animator:LoadAnimation (and the Humanoid's and AnimationController's), the
//! track's playback members and events, and the Animator's step, which writes the blended pose into
//! the rig's Motor6D.Transform, AnimationConstraint.Transform (its rotation turned once more: [`pose`]) and Bone.Transform each
//! frame. A track plays a KeyframeSequence
//! ([`clip`]) or a CurveAnimation ([`curve_clip`], measured in Studio; the curve instances' own
//! members are in `curves`). A track of either steps as Studio 0.747 steps one (measured with
//! Animator:StepAnimations in an edit session, docs/engine.md "Animation curves", Stepping; golden scripts in
//! `curve_golden/`):
//!
//! - The step runs after RunService.PreAnimation and before Stepped (the task scheduler's order), in
//!   play mode only (an Animator does not run in edit mode; Animator:StepAnimations steps one there); the
//!   Motor6D batch after PreSimulation then poses the parts in the same frame. That order is Roblox's
//!   documentation.
//! - TimePosition, WeightCurrent and the fade are float32 ([`advance`], [`fade_step`]). A fade (Play, Stop,
//!   AdjustWeight) starts from the weight the track has and takes effect with the next step, a fade of 0 too.
//!   A track whose fade is over and that is stopped, or whose target weight is 0, ends with the next step:
//!   Stopped if it was playing, then Ended, and it is stepped no more (its WeightCurrent stays as it was).
//! - Per joint, priorities from the highest down each take the smaller of their tracks' summed weight and
//!   what is left; tracks of one priority blend by their weights; whatever no track takes stays at the rest
//!   pose. A clip's FaceControls values blend the same way into the rig's FaceControls instance ([`pose`]).
//!   A weight below 0.001 poses nothing. While an animator has a track that is stepped it writes every joint
//!   of its rig each step (the rest pose into those no track poses); with none it writes nothing, so the
//!   pose of a track stopped with a fade of 0 stays.
//! - A track that reaches its end without looping fires Stopped and fades out over 0.3 s. KeyframeReached
//!   (a KeyframeSequence's keyframes not named "Keyframe"; "End" for a CurveAnimation) and
//!   GetMarkerReachedSignal(name) fire for what the step passed. Events are deferred.
//! - Translations scale with the rig model's Scale (Model:ScaleTo scales the animations it plays).
//! - A track of an `active://` id follows its clip instance as scripts change it ([`clip_changed`]).

pub mod clip;
pub mod curve;
pub mod curve_clip;
mod curves;
mod kept_clip;
mod members;
pub mod source;
#[cfg(test)]
mod curve_tests;
#[cfg(test)]
mod tests;

use std::{
    cell::RefCell,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use glam::{Affine3A, Quat, Vec3A, Vec4};
use mlua::prelude::*;
use rustc_hash::FxHashMap;

use crate::{
    ClassId, Engine, InstanceId, NameId, Reflection, ScriptError, State,
    instance as core,
    lua::{Args, Flow, instance_value, none, signal_value, values},
    services::{Behaviors, FIRST, method, strings},
    signal::SignalId,
    value::{Str, Value},
};
use clip::{Clip, Tree, priority_rank};
pub use source::{Loading, enable};

/// Roblox's default fade time (Play, Stop, AdjustWeight): 0.100000001.
pub const DEFAULT_FADE: f64 = 0.1;

/// How long a track that reached its end fades out (measured, Studio 0.747: a sixth of the pose is left 0.25 s after
/// the end, none after 0.3 s; a KeyframeSequence's the same).
const END_FADE: f64 = 0.3;

/// The weight below which a track poses nothing (measured: 0.00099 leaves the joint at rest, 0.00101 poses).
const POSING_WEIGHT: f32 = 0.001;

/// A target weight this near 0 ends the track once its fade is over (measured: 1e-5 does, 2e-5 does not, -1 does not).
const IDLE_WEIGHT: f32 = 1e-5;

struct Track {
    animator: InstanceId,
    clip: Option<Arc<Clip>>,
    /// IsPlaying
    playing: bool,
    /// Stepped and posing: playing, or fading out after it stopped
    active: bool,
    /// TimePosition as the step last wrote it, a float32 (a different stored value was set by a script)
    time: f64,
    speed: f64,
    /// WeightCurrent
    weight: f32,
    weight_target: f32,
    /// What is left of the fade to `weight_target`, in seconds
    fade_left: f32,
    /// When it was last played (GetPlayingAnimationTracks' order)
    order: u64,
    markers: Vec<(String, SignalId)>,
    /// Its asset on the way: when it arrives and the clip it holds (until then Length 0, no pose)
    pending: Option<(f64, Arc<Clip>)>,
    /// Looped / Priority written by a script (the asset's own do not replace them when it arrives)
    set_looped: bool,
    set_priority: bool,
    /// The clip instance an `active://` track follows ([`clip_changed`])
    live: Option<InstanceId>,
    /// The instance changed since `clip` was read from it
    stale: bool,
    /// The TimePosition a script wrote since the last step, as written (the property reads it as the step will take it)
    written: Option<f64>,
    /// The asset it plays, as its Animation named it when it was loaded (the key of its copies on the other side of a loopback
    /// pair: [`replicate`])
    asset: Str,
    relay: Relay,
    /// Instance version when `cached_looped`, `cached_priority_rank` and the stored values below were last synced.
    prop_version: u32,
    prop_cached: bool,
    cached_looped: bool,
    cached_priority_rank: u32,
    stored_time: f64,
    stored_weight: f32,
    stored_playing: bool,
}

/// Where a track's changes go in a loopback pair ([`replicate`]): a script's own track sends them when it replicates; a copy of
/// another side's track ([`receive`]) sends nothing on a client, and on the server goes on to the other clients, not to the one
/// whose player it came from (`Some(player)`)
#[derive(Clone, Copy, PartialEq)]
enum Relay {
    Own,
    Copy(Option<InstanceId>),
}

/// A change of a track that its copy on the other side of a loopback pair follows ([`receive`]; loopback/replicate.rs carries it):
/// what a script did to the track, with the values the copy takes
#[derive(Clone, Debug, PartialEq)]
pub enum TrackOp {
    /// Played (fade, weight, speed) from `time`, with the Looped and Priority a script wrote, which the copy takes first
    Play { fade: f64, weight: f64, speed: f64, time: f64, looped: Option<bool>, priority: Option<crate::reflection::EnumItemId> },
    /// Stopped, with this fade
    Stop(f64),
    /// AdjustSpeed
    Speed(f64),
    /// AdjustWeight: the weight and the fade
    Weight(f64, f64),
    /// TimePosition written
    Time(f64),
    Looped(bool),
    Priority(crate::reflection::EnumItemId),
}

/// One [`TrackOp`] on its way: the sender's Animator (mapped at delivery), the asset its track plays, and (the server passing on a
/// client's track) the player whose client it came from, which is not sent it back
#[derive(Clone)]
pub struct TrackMsg {
    pub animator: InstanceId,
    pub asset: Str,
    pub op: TrackOp,
    pub except: Option<InstanceId>,
}

#[derive(Default)]
struct Animations {
    tracks: FxHashMap<InstanceId, Track>,
    /// Active tracks in the order they were played
    active: Vec<InstanceId>,
    /// Tracks whose asset is on the way
    pending: Vec<InstanceId>,
    /// The tracks of `active://` ids by the clip instance they follow
    live: FxHashMap<InstanceId, Vec<InstanceId>>,
    /// Whether the hooks that tell of a followed clip's changes are in
    following: bool,
    /// Each animator's rig maps with the model and the version they were built for (dom.watch_rig): rebuilt only when
    /// something inside the model changed, not every step
    rigs: FxHashMap<InstanceId, (InstanceId, u32, Rc<Rig>)>,
    played: u64,
    /// The copies of the other side's tracks ([`receive`]) by Animator: each asset's one track, kept (pinned) as long as the Animator
    copies: FxHashMap<InstanceId, Vec<(Str, InstanceId)>>,
    /// Cached [`placement`] results valid while `state.dom.structure_version == placement_version`
    placement_version: u64,
    placement_cache: FxHashMap<InstanceId, Placement>,
    /// Last written finite pose per animator, so unchanged frames (frozen, held, weight-0) skip sampling and writes
    last_poses: FxHashMap<InstanceId, LastPose>,
    /// Reused scratch storage for [`step_of`] and [`pose`]
    scratch: StepScratch,
}

#[derive(Default)]
struct LastPose {
    rig_id: u64,
    /// `(clip_id, time_bits, weight_bits, priority_rank)`
    tracks: Vec<(u64, u32, u32, u32)>,
    /// `state.dom.get(joint).map(|i| i.version)` for each joint in `rig.all`
    joint_versions: Vec<Option<u32>>,
    /// `(face_id, version)` when `rig.face` was written
    face_version: Option<(InstanceId, u32)>,
}

/// Up to 4 layers stored inline for multi-track joint blending without heap allocations.
struct SmallLayers {
    inline: [Layer; 4],
    len: u8,
    spill: Vec<Layer>,
}

impl SmallLayers {
    fn new() -> Self {
        SmallLayers { inline: [(0, 0.0, Quat::IDENTITY, Vec3A::ZERO); 4], len: 0, spill: Vec::new() }
    }

    #[inline]
    fn clear(&mut self) {
        self.len = 0;
        if !self.spill.is_empty() {
            self.spill.clear();
        }
    }

    #[inline]
    fn push(&mut self, layer: Layer) {
        if (self.len as usize) < 4 {
            self.inline[self.len as usize] = layer;
            self.len += 1;
        } else {
            if self.spill.is_empty() {
                self.spill.extend_from_slice(&self.inline);
            }
            self.spill.push(layer);
        }
    }

    #[inline]
    fn as_mut_slice(&mut self) -> &mut [Layer] {
        if !self.spill.is_empty() { &mut self.spill } else { &mut self.inline[..self.len as usize] }
    }

    fn clone_into(&self, dst: &mut SmallLayers) {
        dst.len = self.len;
        dst.inline = self.inline;
        dst.spill.clear();
        if !self.spill.is_empty() {
            dst.spill.extend_from_slice(&self.spill);
        }
    }
}

struct JointSlot {
    layers: SmallLayers,
    has_turning: bool,
    turning: SmallLayers,
}

impl JointSlot {
    fn new() -> Self {
        JointSlot { layers: SmallLayers::new(), has_turning: false, turning: SmallLayers::new() }
    }
}

#[derive(Default)]
struct PoseScratch {
    slot_epoch: Vec<u32>,
    epoch: u32,
    posed_order: Vec<u32>,
    slots: Vec<JointSlot>,
    face_values: Vec<(NameId, Vec<(u32, f32, f32)>)>,
}

impl PoseScratch {
    fn begin(&mut self, rig_joints: usize) -> u32 {
        if self.epoch == u32::MAX {
            self.slot_epoch.fill(0);
            self.epoch = 1;
        } else {
            self.epoch += 1;
        }
        if self.slot_epoch.len() < rig_joints {
            self.slot_epoch.resize(rig_joints, 0);
        }
        if self.slots.len() < rig_joints {
            self.slots.resize_with(rig_joints, JointSlot::new);
        }
        self.posed_order.clear();
        self.epoch
    }
}

#[derive(Default)]
struct StepScratch {
    active: Vec<InstanceId>,
    held: FxHashMap<InstanceId, bool>,
    rigs: FxHashMap<InstanceId, Option<Rc<Rig>>>,
    animators: Vec<(InstanceId, Vec<PosingTrack>)>,
    track_pool: Vec<Vec<PosingTrack>>,
    animator_at: FxHashMap<InstanceId, usize>,
    fired: Vec<Fire>,
    pose: PoseScratch,
}

type Shared = Rc<RefCell<Animations>>;

/// Names and classes resolved once.
struct Names {
    animation: NameId,
    animation_id: NameId,
    animation_content: NameId,
    is_playing: NameId,
    length: NameId,
    looped: NameId,
    priority: NameId,
    speed: NameId,
    time_position: NameId,
    weight_current: NameId,
    weight_target: NameId,
    transform: NameId,
    part0: NameId,
    part1: NameId,
    scale: NameId,
    did_loop: NameId,
    ended: NameId,
    keyframe_reached: NameId,
    stopped: NameId,
    animation_played: NameId,
    track_class: ClassId,
    animator_class: ClassId,
    animation_class: ClassId,
    motor6d: ClassId,
    bone: ClassId,
    /// AnimationConstraint, and the attachments that name its parts ([`rig_of`])
    animation_constraint: Option<ClassId>,
    attachment0: Option<NameId>,
    attachment1: Option<NameId>,
    model: ClassId,
    humanoid: ClassId,
    animation_controller: ClassId,
    face_controls: Option<ClassId>,
    world_root: ClassId,
    data_model: ClassId,
    /// Enum.AnimationPriority items by value
    priorities: Vec<(u32, crate::reflection::EnumItemId)>,
    /// Reusable identity CFrame value for unposed rig joints
    identity_cframe: Value,
}

impl Names {
    fn new(reflection: &Reflection) -> Option<Names> {
        let n = |name: &str| reflection.name_id(name);
        let c = |name: &str| reflection.class_id(name);
        let priorities = ["Idle", "Movement", "Action", "Action2", "Action3", "Action4", "Core"]
            .iter()
            .filter_map(|name| reflection.enum_item("AnimationPriority", name))
            .map(|item| (reflection.enum_item_info(item).value as u32, item))
            .collect();
        Some(Names {
            animation: n("Animation")?,
            animation_id: n("AnimationId")?,
            animation_content: n("AnimationContent")?,
            is_playing: n("IsPlaying")?,
            length: n("Length")?,
            looped: n("Looped")?,
            priority: n("Priority")?,
            speed: n("Speed")?,
            time_position: n("TimePosition")?,
            weight_current: n("WeightCurrent")?,
            weight_target: n("WeightTarget")?,
            transform: n("Transform")?,
            part0: n("Part0")?,
            part1: n("Part1")?,
            scale: n("Scale")?,
            did_loop: n("DidLoop")?,
            ended: n("Ended")?,
            keyframe_reached: n("KeyframeReached")?,
            stopped: n("Stopped")?,
            animation_played: n("AnimationPlayed")?,
            track_class: c("AnimationTrack")?,
            animator_class: c("Animator")?,
            animation_class: c("Animation")?,
            motor6d: c("Motor6D")?,
            bone: c("Bone")?,
            animation_constraint: c("AnimationConstraint"),
            attachment0: n("Attachment0"),
            attachment1: n("Attachment1"),
            model: c("Model")?,
            humanoid: c("Humanoid")?,
            animation_controller: c("AnimationController")?,
            face_controls: c("FaceControls"),
            world_root: c("WorldRoot")?,
            data_model: c("DataModel")?,
            priorities,
            identity_cframe: crate::world::frame::cframe_value(&Affine3A::IDENTITY),
        })
    }

    fn priority_item(&self, value: u32) -> Option<crate::reflection::EnumItemId> {
        self.priorities.iter().find(|(v, _)| *v == value).map(|(_, item)| *item)
    }
}

fn number_arg(args: &Args, index: usize, default: f64) -> f64 {
    args.number(index).filter(|n| n.is_finite()).unwrap_or(default)
}

fn set(state: &mut State, reflection: &Reflection, id: InstanceId, name: NameId, value: Value) {
    core::raw_set_silent(state, reflection, id, name, value);
}

fn track_of(args: &Args) -> Result<InstanceId, Flow> {
    args.instance(0).ok_or_else(|| Flow::Error(ScriptError::plain("Expected ':' not '.' calling member function")))
}

/// The Animator of a Humanoid or AnimationController: its Animator child, else a new one (as
/// Humanoid:LoadAnimation makes it).
fn animator_of(engine: &Engine, names: &Names, owner: InstanceId, make: bool) -> Result<Option<InstanceId>, Flow> {
    let mut state = engine.state.borrow_mut();
    if state.dom.at(owner).class == names.animator_class {
        return Ok(Some(owner));
    }
    let found = state.dom.children_of(owner).iter().copied().find(|&child| state.dom.at(child).class == names.animator_class);
    if found.is_some() || !make {
        return Ok(found);
    }
    let hooks = engine.hooks.borrow();
    let animator = core::new_instance(&mut state, &engine.reflection, &hooks, "Animator", Some(owner)).map_err(Flow::Error)?;
    Ok(Some(animator))
}

/// The asset an Animation names: its AnimationId, else AnimationContent's URI (bundles store only the
/// Content form).
fn animation_uri(state: &State, names: &Names, animation: InstanceId) -> String {
    let id = state.dom.raw_get(animation, names.animation_id).and_then(Value::as_str).map(|s| s.to_str_lossy().into_owned()).unwrap_or_default();
    if !id.trim().is_empty() {
        return id;
    }
    match state.dom.raw_get(animation, names.animation_content) {
        Some(Value::Content(content)) => match &**content {
            crate::value::ContentValue::Uri(uri) => uri.to_str_lossy().into_owned(),
            _ => id,
        },
        _ => id,
    }
}

/// What ContentProvider:PreloadAsync reports of one item ([`preload`]): each AnimationId it holds, with whether it
/// loads; None for an item that holds no Animation.
pub type Preloaded = Option<Vec<(String, bool)>>;

/// ContentProvider:PreloadAsync's animations: every Animation among `items` and their descendants
/// starts its asset's fetch (cost::ANIMATION_FETCH). Returns the seconds until the last of them arrives
/// (0 when all are here) and, for each item that is or holds an Animation, the ids of those that have one, in tree
/// order, with whether each loads ([`source::preloaded`]): what PreloadAsync calls back with (None for an item that
/// holds none). Measured:
/// PreloadAsync waits for them, then LoadAnimation has Length at once; in Studio 0.747's client
/// (2026-11-24) it calls back once per Animation that has an id, with that id and Success or Failure,
/// and not for the Folder holding them or an Animation without one.
pub fn preload(engine: &Rc<Engine>, items: &[InstanceId]) -> (f64, Vec<Preloaded>) {
    let Some((_, names)) = extension(engine).state.borrow().clone() else { return (0.0, vec![None; items.len()]) };
    let uris: Vec<Option<Vec<String>>> = {
        let state = engine.state.borrow();
        let mut uris = Vec::new();
        for &item in items {
            let mut held = Vec::new();
            if state.dom.get(item).is_some() {
                for id in std::iter::once(item).chain(state.dom.descendants(item)) {
                    if state.dom.at(id).class == names.animation_class {
                        held.push(animation_uri(&state, &names, id));
                    }
                }
            }
            uris.push((!held.is_empty()).then_some(held));
        }
        uris
    };
    let now = engine.state.borrow().sched.now;
    let mut wait: f64 = 0.0;
    let mut reports = Vec::with_capacity(uris.len());
    for held in uris {
        let Some(held) = held else {
            reports.push(None);
            continue;
        };
        let mut report = Vec::new();
        for uri in held {
            if uri.is_empty() {
                continue;
            }
            let (fetched, loads) = source::preloaded(engine, &uri);
            if fetched {
                wait = wait.max(source::arrival(engine, &uri) - now);
            }
            report.push((uri, loads));
        }
        reports.push(Some(report));
    }
    (wait, reports)
}

fn load(lua: &Lua, engine: &Rc<Engine>, shared: &Shared, names: &Names, owner: InstanceId, args: &Args) -> Result<LuaMultiValue, Flow> {
    let animation = args.instance(1).filter(|&id| engine.state.borrow().dom.at(id).class == names.animation_class);
    let Some(animation) = animation else {
        return Err(Flow::Error(ScriptError::plain("LoadAnimation requires an Animation object")));
    };
    let animator = animator_of(engine, names, owner, true)?.expect("made");
    let track = load_track(engine, shared, names, animator, animation, Relay::Own)?;
    Ok(values([instance_value(lua, engine, track)?]))
}

/// A new track of `animator` for `animation` (LoadAnimation's work)
fn load_track(engine: &Rc<Engine>, shared: &Shared, names: &Names, animator: InstanceId, animation: InstanceId, relay: Relay) -> Result<InstanceId, Flow> {
    let (uri, animation_name) = {
        let state = engine.state.borrow();
        (animation_uri(&state, names, animation), state.dom.at(animation).name.clone())
    };
    // (measured: an `active://` id that is none, or names no registered clip, raises here)
    let live = match source::active_clip(engine, &uri) {
        Some(found) => Some(found.map_err(|problem| Flow::Error(ScriptError::plain(problem)))?),
        None => None,
    };
    // (measured in Studio 0.747's client, 2026-11-24: an empty id, and one the Animator cannot read, raise here too;
    // crate::content_id::animation)
    if uri.is_empty() {
        return Err(Flow::Error(ScriptError::plain(crate::content_id::EMPTY_FOR_LOAD)));
    }
    // An Animator outside the DataModel reads no id: one no client can read ("SoundId", "4848") gives it a track of no length
    // that plays, with no warning, and still plays once the Animator is moved in; inside the DataModel (under any service) the
    // same id raises (measured, Studio 0.748, a playing client and a server alike, 2026-12-01: an Animator with no parent, or
    // under a Humanoid or an AnimationController in a parentless model or one taken out of the Workspace)
    let unread_outside = !source::is_registered(engine, &uri) && crate::content_id::animation(&uri).is_err() && !crate::services::in_data_model(&engine.state.borrow(), animator);
    if !unread_outside && !source::is_registered(engine, &uri) {
        crate::content_id::animation(&uri).map_err(|problem| Flow::Error(ScriptError::plain(problem)))?;
    }
    let clip = match source::resolve(engine, &uri) {
        _ if unread_outside => None,
        Ok(clip) => clip,
        Err(error) => {
            if source::first_failure(engine, &uri) {
                engine.warn(format!("Failed to load animation {uri}: {error} (its tracks play without keyframes)"));
            }
            None
        }
    };
    // An asset not fetched yet arrives later (cost::ANIMATION_FETCH); a registered sequence is here
    let registered = source::is_registered(engine, &uri);
    let mut pending = None;
    let clip = match clip {
        Some(found) if !registered => {
            let arrives = source::arrival(engine, &uri);
            if arrives > engine.state.borrow().sched.now + 1e-9 {
                pending = Some((arrives, found));
                None
            } else {
                Some(found)
            }
        }
        other => other,
    };
    let reflection = &engine.reflection;
    let track = {
        let mut state = engine.state.borrow_mut();
        let track = core::create(&mut state, reflection, names.track_class);
        set(&mut state, reflection, track, crate::K::Name as NameId, Value::String(animation_name));
        set(&mut state, reflection, track, names.animation, Value::Instance(animation));
        let (length, looped, priority) = clip.as_ref().map_or((0.0, false, clip::PRIORITY_ACTION), |clip| (clip.length as f64, clip.looped, clip.priority));
        set(&mut state, reflection, track, names.length, Value::Number(length));
        set(&mut state, reflection, track, names.looped, Value::Bool(looped));
        if let Some(item) = names.priority_item(priority) {
            set(&mut state, reflection, track, names.priority, Value::EnumItem(item));
        }
        set(&mut state, reflection, track, names.is_playing, Value::Bool(false));
        set(&mut state, reflection, track, names.speed, Value::Number(1.0));
        set(&mut state, reflection, track, names.time_position, Value::Number(0.0));
        // (measured: WeightTarget is 0 until the track is played)
        set(&mut state, reflection, track, names.weight_current, Value::Number(0.0));
        set(&mut state, reflection, track, names.weight_target, Value::Number(0.0));
        track
    };
    if live.is_some() {
        follow(engine, shared, names);
    }
    let mut animations = shared.borrow_mut();
    if pending.is_some() {
        animations.pending.push(track);
    }
    if let Some(live) = live {
        animations.live.entry(live).or_default().push(track);
    }
    animations.tracks.insert(track, Track {
        animator,
        clip,
        pending,
        live,
        stale: false,
        written: None,
        set_looped: false,
        set_priority: false,
        playing: false,
        active: false,
        time: 0.0,
        speed: 1.0,
        weight: 0.0,
        weight_target: 0.0,
        fade_left: 0.0,
        order: 0,
        markers: Vec::new(),
        asset: Str::from(uri.as_str()),
        relay,
        prop_version: 0,
        prop_cached: false,
        cached_looped: false,
        cached_priority_rank: priority_rank(clip::PRIORITY_ACTION),
        stored_time: 0.0,
        stored_weight: 0.0,
        stored_playing: false,
    });
    Ok(track)
}

fn playing_tracks(lua: &Lua, engine: &Rc<Engine>, shared: &Shared, names: &Names, owner: InstanceId) -> Result<LuaMultiValue, Flow> {
    let table = lua.create_table()?;
    if let Some(animator) = animator_of(engine, names, owner, false)? {
        let mut found: Vec<(u64, InstanceId)> = shared
            .borrow()
            .tracks
            .iter()
            .filter(|(_, track)| track.animator == animator && track.playing)
            .map(|(&id, track)| (track.order, id))
            .collect();
        crate::sort::ord(&mut found);
        for (_, id) in found {
            table.raw_push(instance_value(lua, engine, id)?)?;
        }
    }
    Ok(values([LuaValue::Table(table)]))
}

/// A followed clip changed: `changed` is the clip instance or something inside it (anything else is nothing to
/// this). Its tracks take the clip's Length now, and its Loop and Priority unless a script wrote the track's own,
/// without a Changed event (measured in Studio 0.747 for a track of AnimationClipProvider:RegisterActiveAnimationClip's
/// id: after a key is inserted at 2 s the track's Length reads 2 before any step, and a signal on its Length did not
/// fire); the poses, joints and markers are read again with the next step ([`refresh`]).
fn clip_changed(animations: &mut Animations, names: &Names, reflection: &Reflection, state: &mut State, changed: InstanceId) {
    let mut at = Some(changed);
    while let Some(id) = at {
        if let Some(tracks) = animations.live.get(&id) {
            let header = {
                let tree = clip::EngineTree { state, reflection };
                let curve = tree.class(id) == "CurveAnimation";
                (state.dom.get(id).is_some() && (curve || tree.class(id) == "KeyframeSequence")).then(|| clip::header(&tree, id, curve))
            };
            let (length, looped, priority) = header.unwrap_or((0.0, false, clip::PRIORITY_ACTION));
            for &track in tracks {
                let Some(kept) = animations.tracks.get_mut(&track) else { continue };
                kept.stale = true;
                kept.prop_cached = false;
                if state.dom.get(track).is_none() {
                    continue;
                }
                set(state, reflection, track, names.length, Value::Number(length as f64));
                if header.is_some() && !kept.set_looped {
                    set(state, reflection, track, names.looped, Value::Bool(looped));
                }
                if let Some(item) = names.priority_item(priority).filter(|_| header.is_some() && !kept.set_priority) {
                    set(state, reflection, track, names.priority, Value::EnumItem(item));
                }
            }
        }
        at = state.dom.get(id).and_then(|instance| instance.parent);
    }
}

/// A curve's keys were written (curves.rs stores them without a hook): [`clip_changed`] for it.
pub(super) fn keys_changed(engine: &Engine, curve: InstanceId) {
    let Some((shared, names)) = engine.extension::<AnimationExtension>().and_then(|found| found.state.borrow().clone()) else { return };
    if shared.borrow().live.is_empty() {
        return;
    }
    clip_changed(&mut shared.borrow_mut(), &names, &engine.reflection, &mut engine.state.borrow_mut(), curve);
}

/// Puts in the hooks that tell [`clip_changed`] of property and hierarchy changes, with the first `active://` track
/// of an engine (an engine without one runs none of this).
fn follow(engine: &Engine, shared: &Shared, names: &Names) {
    if std::mem::replace(&mut shared.borrow_mut().following, true) {
        return;
    }
    let mut hooks = engine.hooks.borrow_mut();
    // (the engine and the names are reached through the extension: a hook that held them would keep the engine alive)
    let told = |shared: &Shared, names: &Rc<Names>, reflection: &Arc<Reflection>, state: &mut State, id: InstanceId| {
        if let Ok(mut animations) = shared.try_borrow_mut() {
            if !animations.live.is_empty() {
                clip_changed(&mut animations, names, reflection, state, id);
            }
        }
    };
    let Some((_, names_rc)) = extension(engine).state.borrow().clone() else { return };
    let _ = names;
    let reflection = engine.reflection.clone();
    let (s, n, r) = (Rc::downgrade(shared), names_rc.clone(), reflection.clone());
    hooks.property_changed.push(Box::new(move |state, id, _| {
        if let Some(shared) = s.upgrade() {
            told(&shared, &n, &r, state, id);
        }
    }));
    let (s, n, r) = (Rc::downgrade(shared), names_rc, reflection);
    hooks.hierarchy_changed.push(Box::new(move |state, id, old, new| {
        if let Some(shared) = s.upgrade() {
            for changed in [old, new.or(Some(id))].into_iter().flatten() {
                told(&shared, &n, &r, state, changed);
            }
        }
    }));
}

/// Reads a followed clip again for the track that plays it, when it changed since.
fn refresh(engine: &Engine, shared: &Shared, id: InstanceId) {
    let live = match shared.borrow().tracks.get(&id) {
        Some(track) if track.stale => track.live,
        _ => return,
    };
    let Some(live) = live else { return };
    let clip = {
        let state = engine.state.borrow();
        let tree = clip::EngineTree { state: &state, reflection: &engine.reflection };
        match tree.class(live) {
            "CurveAnimation" => Clip::of(&tree, live, true),
            "KeyframeSequence" => Clip::of(&tree, live, false),
            // (the instance is gone)
            _ => Clip::default(),
        }
    };
    if let Some(track) = shared.borrow_mut().tracks.get_mut(&id) {
        track.clip = Some(Arc::new(clip));
        track.stale = false;
    }
}

/// Starts a fade of `track`'s weight to `target` over `fade` seconds (one below 0 is 0). The weight itself moves with
/// the next step, also for a fade of 0 (measured: AdjustWeight(0.5, 0) leaves WeightCurrent at 1 until a step, of 0 s
/// even, and Play(0) leaves a new track's at 0).
fn fade_to(track: &mut Track, target: f64, fade: f64) {
    track.weight_target = target as f32;
    track.fade_left = fade.max(0.0) as f32;
}

fn play(engine: &Engine, shared: &Shared, names: &Names, id: InstanceId, fade: f64, weight: f64, speed: f64) {
    refresh(engine, shared, id);
    let animator = {
        let mut guard = shared.borrow_mut();
        let animations = &mut *guard;
        animations.played += 1;
        let order = animations.played;
        let Some(track) = animations.tracks.get_mut(&id) else { return };
        // (the fade starts from the weight the track has: 0 for a new one or one that faded out, and whatever a track
        // stopped with a fade of 0 was left with, measured 1)
        fade_to(track, weight, fade);
        if track.pending.is_some() {
            // (its fade starts when the asset arrives)
            track.weight = 0.0;
        }
        track.playing = true;
        track.prop_cached = false;
        // (measured: a track played backwards starts at the last key)
        track.time = track.clip.as_ref().filter(|_| speed < 0.0).map_or(0.0, |clip| clip.length as f64);
        track.speed = speed;
        track.order = order;
        let animator = track.animator;
        if !track.active {
            track.active = true;
            animations.active.push(id);
            // A playing track stays alive without script references
            engine.state.borrow_mut().dom.pin(id);
        }
        (animator, track.time)
    };
    let (animator, time) = animator;
    let reflection = &engine.reflection;
    {
        let mut state = engine.state.borrow_mut();
        set(&mut state, reflection, id, names.is_playing, Value::Bool(true));
        set(&mut state, reflection, id, names.time_position, Value::Number(time));
        set(&mut state, reflection, id, names.speed, Value::Number(speed));
        set(&mut state, reflection, id, names.weight_target, Value::Number(weight as f32 as f64));
        if state.dom.get(animator).is_some() {
            core::fire_event(&mut state, animator, names.animation_played, vec![Value::Instance(id)]);
        }
    }
    replicate(engine, shared, id, || {
        let (looped, priority) = written_flags(engine, shared, names, id);
        TrackOp::Play { fade, weight, speed, time, looped, priority }
    });
}

/// The Looped and Priority a script wrote to `id` (None where it wrote none: the asset's own hold)
fn written_flags(engine: &Engine, shared: &Shared, names: &Names, id: InstanceId) -> (Option<bool>, Option<crate::reflection::EnumItemId>) {
    let (looped, priority) = shared.borrow().tracks.get(&id).map_or((false, false), |track| (track.set_looped, track.set_priority));
    let state = engine.state.borrow();
    (looped.then(|| state.dom.boolean(id, names.looped).unwrap_or(false)), priority.then(|| state.dom.raw_get(id, names.priority).and_then(Value::as_enum)).flatten())
}

/// Stops a playing track: IsPlaying false and Stopped now, the fade-out from here.
fn stop(engine: &Engine, shared: &Shared, names: &Names, id: InstanceId, fade: f64) {
    {
        let mut animations = shared.borrow_mut();
        let Some(track) = animations.tracks.get_mut(&id) else { return };
        if !track.playing {
            return;
        }
        track.playing = false;
        track.prop_cached = false;
        fade_to(track, 0.0, fade);
    }
    {
        let reflection = &engine.reflection;
        let mut state = engine.state.borrow_mut();
        set(&mut state, reflection, id, names.is_playing, Value::Bool(false));
        set(&mut state, reflection, id, names.weight_target, Value::Number(0.0));
        core::fire_event(&mut state, id, names.stopped, Vec::new());
    }
    replicate(engine, shared, id, || TrackOp::Stop(fade));
}

/// AdjustSpeed: the speed from the next step (the same speed again leaves a copy on the other side as it is: nothing is sent)
fn adjust_speed(engine: &Engine, shared: &Shared, names: &Names, id: InstanceId, speed: f64) {
    let changed = shared.borrow_mut().tracks.get_mut(&id).is_some_and(|track| std::mem::replace(&mut track.speed, speed).to_bits() != speed.to_bits());
    set(&mut engine.state.borrow_mut(), &engine.reflection, id, names.speed, Value::Number(speed));
    if changed {
        replicate(engine, shared, id, || TrackOp::Speed(speed));
    }
}

/// AdjustWeight: a fade to `weight` over `fade` seconds, for a playing track (measured: a track that is not playing takes no weight:
/// after Stop(0.3), AdjustWeight(0.5, 0) leaves WeightTarget at 0 and the fade-out as it was)
fn adjust_weight(engine: &Engine, shared: &Shared, names: &Names, id: InstanceId, weight: f64, fade: f64) {
    {
        let mut animations = shared.borrow_mut();
        let Some(track) = animations.tracks.get_mut(&id) else { return };
        if !track.playing {
            return;
        }
        fade_to(track, weight, fade);
    }
    set(&mut engine.state.borrow_mut(), &engine.reflection, id, names.weight_target, Value::Number(weight as f32 as f64));
    replicate(engine, shared, id, || TrackOp::Weight(weight, fade));
}

/// TimePosition written (a number, NaN aside): it reads at once as the step will take it (measured, a 0.747 playing client and
/// server, a track of a 4.3 s asset, playing or not: animation_writes.luau): looped, the time into the clip (-0.3 reads 4, 5 reads
/// 0.699999809, 4.3 reads 0, in float32); not looped, held in [0, Length] (-0.3 reads 0, 5 reads 4.30000019). A clip of Length 0,
/// or one not arrived, keeps the time as written. The step takes the time as written (`Track::written`).
fn write_time(engine: &Engine, shared: &Shared, names: &Names, id: InstanceId, time: f64) {
    let mut shown = time;
    let looped = engine.state.borrow().dom.boolean(id, names.looped).unwrap_or(false);
    if let Some(track) = shared.borrow_mut().tracks.get_mut(&id) {
        track.written = Some(time);
        track.prop_cached = false;
        if let Some(clip) = track.clip.as_ref().filter(|clip| clip.length > 0.0 && track.pending.is_none()) {
            let (time, length) = (time as f32, clip.length);
            if time.is_finite() {
                shown = if looped { time.rem_euclid(length) } else { time.clamp(0.0, length) } as f64;
            }
        }
    }
    // (stored as the other setters store: assign_member prices the write once, cost.rs measured_write)
    crate::lua::instance::set_property(engine, id, names.time_position, Value::Number(shown));
    replicate(engine, shared, id, || TrackOp::Time(time));
}

/// Looped or Priority written: it holds when the asset arrives (measured)
fn write_flag(engine: &Engine, shared: &Shared, names: &Names, id: InstanceId, property: NameId, value: Value) {
    let looped = property == names.looped;
    if let Some(track) = shared.borrow_mut().tracks.get_mut(&id) {
        track.prop_cached = false;
        if looped { track.set_looped = true } else { track.set_priority = true }
    }
    let op = match &value {
        Value::Bool(on) if looped => Some(TrackOp::Looped(*on)),
        Value::EnumItem(item) if !looped => Some(TrackOp::Priority(*item)),
        _ => None,
    };
    crate::lua::instance::set_property(engine, id, property, value);
    if let Some(op) = op {
        replicate(engine, shared, id, || op);
    }
}

/// Passes a change of track `id` to the other side of a loopback pair when the track replicates from here: a server's track of an
/// Animator its clients have, a client's of an Animator of its own character that the server made, and the server's copy of a
/// client's track on to the other clients (measured, Studio 0.747 sessions of a server and two clients, three takes:
/// tools/parity/probes/loopback/animation_replication*.luau; loopback/replicate.rs track_changed). A track never played sends no
/// write (its Play takes what was written). A run that is no pair: one check.
#[inline]
fn replicate(engine: &Engine, shared: &Shared, id: InstanceId, op: impl FnOnce() -> TrackOp) {
    if engine.loopback.borrow().is_none() {
        return;
    }
    replicate_now(engine, shared, id, op());
}

#[inline(never)]
fn replicate_now(engine: &Engine, shared: &Shared, id: InstanceId, op: TrackOp) {
    let Some(endpoint) = engine.loopback() else { return };
    let Some((animator, asset, relay, played)) = shared.borrow().tracks.get(&id).map(|track| (track.animator, track.asset.clone(), track.relay, track.order > 0)) else { return };
    if !played || asset.is_empty() {
        return;
    }
    let except = match (relay, endpoint.side) {
        (Relay::Own, _) => None,
        (Relay::Copy(from), crate::loopback::Side::Server) => from,
        (Relay::Copy(_), crate::loopback::Side::Client) => return,
    };
    crate::loopback::replicate::track_changed(engine, &endpoint, TrackMsg { animator, asset, op, except });
}

/// The other side's track changed (loopback/replicate.rs): its copy here, the one track of `animator` for `asset` (however many
/// tracks of the asset the sender has, they all drive the one copy: measured, two played on the server list one track on a client,
/// with the weight of the last played and the Looped written to the first, and a stop of either stops it), made by the first Play
/// (named "Animation" after its Animation, a new one that is in no place with the sender's AnimationId) and kept while the Animator
/// is, takes the change as a script's own call would: AnimationPlayed fires at each Play, the fade starts from the weight it has,
/// the time runs on from the sender's time at the change, held while its asset is on the way here, and it steps and poses here. On
/// the server, `from` is the player whose client sent it: its changes go on to the other clients ([`replicate`]).
pub(crate) fn receive(engine: &Rc<Engine>, animator: InstanceId, asset: &Str, op: &TrackOp, from: Option<InstanceId>) {
    let Some((shared, names)) = engine.extension::<AnimationExtension>().and_then(|found| found.state.borrow().clone()) else { return };
    if engine.state.borrow().dom.get(animator).is_none_or(|instance| instance.class != names.animator_class || instance.has(crate::dom::flags::DESTROYED)) {
        return;
    }
    let found = shared.borrow().copies.get(&animator).and_then(|copies| copies.iter().find(|(kept, _)| kept == asset).map(|&(_, track)| track));
    let track = match found {
        Some(track) => track,
        None => {
            if !matches!(op, TrackOp::Play { .. }) {
                return;
            }
            let animation = {
                let hooks = engine.hooks.borrow();
                let mut state = engine.state.borrow_mut();
                let Ok(animation) = core::new_instance(&mut state, &engine.reflection, &hooks, "Animation", None) else { return };
                set(&mut state, &engine.reflection, animation, names.animation_id, Value::String(asset.clone()));
                animation
            };
            let relay = Relay::Copy(from);
            let Ok(track) = load_track(engine, &shared, &names, animator, animation, relay) else { return };
            engine.state.borrow_mut().dom.pin(track);
            shared.borrow_mut().copies.entry(animator).or_default().push((asset.clone(), track));
            track
        }
    };
    match *op {
        TrackOp::Play { fade, weight, speed, time, looped, priority } => {
            if let Some(looped) = looped {
                write_flag(engine, &shared, &names, track, names.looped, Value::Bool(looped));
            }
            if let Some(priority) = priority {
                write_flag(engine, &shared, &names, track, names.priority, Value::EnumItem(priority));
            }
            play(engine, &shared, &names, track, fade, weight, speed);
            let started = shared.borrow().tracks.get(&track).map(|kept| kept.time);
            if started.is_some_and(|started| started != time) {
                write_time(engine, &shared, &names, track, time);
            }
        }
        TrackOp::Stop(fade) => {
            // (one already stopped, by the sender's other track of its asset, fires Stopped again: measured, two stopped in one frame
            // fire it twice on each client)
            if shared.borrow().tracks.get(&track).is_some_and(|kept| kept.playing) {
                stop(engine, &shared, &names, track, fade);
            } else {
                let mut state = engine.state.borrow_mut();
                if state.dom.get(track).is_some() {
                    core::fire_event(&mut state, track, names.stopped, Vec::new());
                }
            }
        }
        TrackOp::Speed(speed) => adjust_speed(engine, &shared, &names, track, speed),
        TrackOp::Weight(weight, fade) => adjust_weight(engine, &shared, &names, track, weight, fade),
        TrackOp::Time(time) => write_time(engine, &shared, &names, track, time),
        TrackOp::Looped(looped) => write_flag(engine, &shared, &names, track, names.looped, Value::Bool(looped)),
        TrackOp::Priority(priority) => write_flag(engine, &shared, &names, track, names.priority, Value::EnumItem(priority)),
    }
}

/// The tracks playing on the Animators `keep` takes, as their copies start on the other side: an instance's copy arriving whole (a
/// client's join, a rig entering the replicated containers) brings its Animator's playing tracks, each from where it is now at the
/// weight it fades to (measured for the join: a track the server played before a client joined plays on that client, its time the
/// server's; a rig entering later is taken to bring them as the join does)
pub(crate) fn carried(engine: &Engine, state: &State, keep: impl Fn(InstanceId) -> bool) -> Vec<TrackMsg> {
    let Some((shared, names)) = engine.extension::<AnimationExtension>().and_then(|found| found.state.borrow().clone()) else { return Vec::new() };
    let animations = shared.borrow();
    if animations.active.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for id in &animations.active {
        let track = &animations.tracks[id];
        if !track.playing || track.asset.is_empty() || !keep(track.animator) {
            continue;
        }
        let looped = track.set_looped.then(|| state.dom.boolean(*id, names.looped).unwrap_or(false));
        let priority = track.set_priority.then(|| state.dom.raw_get(*id, names.priority).and_then(Value::as_enum)).flatten();
        let except = match track.relay {
            Relay::Own => None,
            Relay::Copy(from) => from,
        };
        let op = TrackOp::Play { fade: 0.0, weight: track.weight_target as f64, speed: track.speed, time: track.written.unwrap_or(track.time), looped, priority };
        out.push(TrackMsg { animator: track.animator, asset: track.asset.clone(), op, except });
    }
    out
}

pub fn install(engine: &Rc<Engine>, behaviors: &mut Behaviors) {
    let Some(names) = Names::new(&engine.reflection) else { return };
    let names = Rc::new(names);
    let shared: Shared = Rc::default();

    // A freed track (unreachable and not playing) drops its state and marker signals
    let freed = shared.clone();
    engine.hooks.borrow_mut().instance_freed.push(Box::new(move |state, id| {
        let mut animations = freed.borrow_mut();
        if let Some(track) = animations.tracks.remove(&id) {
            for (_, signal) in track.markers {
                state.signals.free(signal);
            }
            animations.active.retain(|&active| active != id);
            animations.pending.retain(|&pending| pending != id);
            if let Some(live) = track.live {
                if let Some(tracks) = animations.live.get_mut(&live) {
                    tracks.retain(|&kept| kept != id);
                    if tracks.is_empty() {
                        animations.live.remove(&live);
                    }
                }
            }
        }
        // (an Animator freed lets its copies of the other side's tracks go: receive)
        if !animations.copies.is_empty()
            && let Some(copies) = animations.copies.remove(&id)
        {
            for (_, track) in copies {
                state.dom.unpin(track);
            }
        }
        if !animations.rigs.is_empty() {
            animations.rigs.remove(&id);
        }
        if !animations.last_poses.is_empty() {
            animations.last_poses.remove(&id);
        }
        if !animations.placement_cache.is_empty() {
            animations.placement_cache.remove(&id);
        }
    }));

    // Looped and Priority a script writes hold when the asset arrives (measured)
    for property in [names.looped, names.priority] {
        let (s, n) = (shared.clone(), names.clone());
        let setter: crate::services::SetterFn = Rc::new(move |lua, engine, id, value| {
            let class = engine.state.borrow().dom.at(id).class;
            let Some(info) = engine.reflection.class_property(class, property).cloned() else { return Ok(()) };
            let coerced = crate::lua::convert::coerce(lua, engine, &info, &value)?;
            write_flag(engine, &s, &n, id, property, coerced);
            Ok(())
        });
        behaviors.add_setter(names.track_class, property, setter);
    }


    // TimePosition written by a script reads at once as the step will take it ([`write_time`])
    let (s, n) = (shared.clone(), names.clone());
    behaviors.add_setter(names.track_class, names.time_position, Rc::new(move |lua, engine, id, value| {
        let class = engine.state.borrow().dom.at(id).class;
        let Some(info) = engine.reflection.class_property(class, n.time_position).cloned() else { return Ok(()) };
        let coerced = crate::lua::convert::coerce(lua, engine, &info, &value)?;
        // (NaN changes nothing, a quiet write: the time held reads on, playing or not; measured, a 0.747 client and server, a track
        // whose asset had not arrived: track_write_price.luau)
        if matches!(coerced, Value::Number(time) if time.is_nan()) {
            return Ok(());
        }
        match coerced {
            Value::Number(time) => write_time(engine, &s, &n, id, time),
            other => {
                crate::lua::instance::set_property(engine, id, n.time_position, other);
            }
        }
        Ok(())
    }));
    // A Transform a script writes fires no Changed, a Motor6D's, a Bone's or an AnimationConstraint's (measured likewise; the
    // constraint's in a 0.747 client and server, animation_constraints.luau), as the Animator's own writes
    for class in [Some(names.motor6d), Some(names.bone), names.animation_constraint].into_iter().flatten() {
        let n = names.clone();
        behaviors.add_setter(class, names.transform, Rc::new(move |lua, engine, id, value| {
            let class = engine.state.borrow().dom.at(id).class;
            let Some(info) = engine.reflection.class_property(class, n.transform).cloned() else { return Ok(()) };
            let coerced = crate::lua::convert::coerce(lua, engine, &info, &value)?;
            let hooks = engine.hooks.borrow();
            let mut state = engine.state.borrow_mut();
            if core::raw_set_unsignalled(&mut state, &engine.reflection, &hooks, id, n.transform, coerced) {
                crate::world::joints::property_changed(&mut state, &engine.reflection, &hooks, id, n.transform, None);
            }
            Ok(())
        }));
    }

    let reflection = engine.reflection.clone();
    let add = |behaviors: &mut Behaviors, class: &str, name: &str, function: crate::services::MethodFn| {
        if let (Some(class), Some(name)) = (reflection.class_id(class), reflection.name_id(name)) {
            behaviors.add_method(class, name, function);
        }
    };

    for class in ["Animator", "Humanoid", "AnimationController"] {
        let (s, n) = (shared.clone(), names.clone());
        add(behaviors, class, "LoadAnimation", method(move |lua, engine, id, args| load(lua, engine, &s, &n, id, args)));
        let (s, n) = (shared.clone(), names.clone());
        add(behaviors, class, "GetPlayingAnimationTracks", method(move |lua, engine, id, _| playing_tracks(lua, engine, &s, &n, id)));
    }

    // Animator:GetTrackByAnimationId(id): the first played of this animator's tracks that play or fade out whose Animation's
    // AnimationId is that text exactly (measured, a 0.747 playing client: a track loaded and not played, or stopped and faded,
    // is not found; " rbxassetid://0" and "rbxassetid://00" do not find one of "rbxassetid://0"; an AnimationId changed after the
    // load counts as it is now). The id is a ContentId: nil "Argument 1 missing or nil", another value "Unable to cast <value> to
    // ContentId".
    let (s, n) = (shared.clone(), names.clone());
    add(behaviors, "Animator", "GetTrackByAnimationId", method(move |lua, engine, id, args| {
        let wanted = match args.get(1) {
            LuaValue::Nil => return Err(Flow::Error(ScriptError::plain("Argument 1 missing or nil"))),
            LuaValue::String(text) => text.as_bytes().to_vec(),
            other => return Err(Flow::Error(ScriptError::plain(format!("Unable to cast {} to ContentId", crate::services::tween::cast_name(engine, other))))),
        };
        let mut found: Vec<(u64, InstanceId)> = s.borrow().tracks.iter().filter(|(_, track)| track.animator == id && track.active).map(|(&id, track)| (track.order, id)).collect();
        crate::sort::ord(&mut found);
        let matching = {
            let state = engine.state.borrow();
            found.into_iter().map(|(_, track)| track).find(|&track| match state.dom.get(track).and_then(|instance| instance.stored(n.animation)) {
                Some(Value::Instance(animation)) => state.dom.get(*animation).is_some() && state.dom.raw_get(*animation, n.animation_id).and_then(Value::as_str).is_some_and(|text| text.as_bytes() == wanted.as_slice()),
                _ => false,
            })
        };
        match matching {
            Some(track) => Ok(values([instance_value(lua, engine, track)?])),
            None => Ok(values([LuaValue::Nil])),
        }
    }));

    // Animator:StepAnimations(delta): this animator's tracks advance and pose its rig, as the frame's step does for all.
    // Plugin security (Roblox's API reference): a game's script may not call it (lua/capabilities.rs), the command bar and
    // plugins of an edit session may (measured there, Studio 0.747), where a running game refuses the command bar's call.
    let edit = engine.options.edit_mode();
    add(behaviors, "Animator", "StepAnimations", method(move |_, engine, id, args| {
        if !edit {
            return Err(Flow::Error(ScriptError::plain("Animator:StepAnimations() can only be used when the game is not running!")));
        }
        // (measured: a number, or a string of one. A delta below 0, or one that is no number, steps like any other:
        // `advance` and `fade_step` say what comes of it)
        let delta = match args.get(1) {
            LuaValue::Nil => return Err(Flow::Error(ScriptError::plain("Argument 1 missing or nil"))),
            LuaValue::Number(n) => *n,
            LuaValue::Integer(n) => *n as f64,
            LuaValue::Boolean(flag) => *flag as u8 as f64,
            LuaValue::String(text) => match text.to_string_lossy().trim().parse::<f64>() {
                Ok(number) => number,
                Err(_) => return Err(Flow::Error(ScriptError::plain("Unable to cast string to float"))),
            },
            LuaValue::Table(_) => return Err(Flow::Error(ScriptError::plain("Unable to cast Array to float"))),
            other => return Err(Flow::Error(ScriptError::plain(format!("Unable to cast {} to float", crate::lua::typeof_value(engine, other))))),
        };
        step_of(engine, delta, Some(id));
        Ok(none())
    }));

    let (s, n) = (shared.clone(), names.clone());
    add(behaviors, "AnimationTrack", "Play", method(move |_, engine, _, args| {
        play(engine, &s, &n, track_of(args)?, number_arg(args, 1, DEFAULT_FADE), number_arg(args, 2, 1.0), number_arg(args, 3, 1.0));
        Ok(none())
    }));
    let (s, n) = (shared.clone(), names.clone());
    add(behaviors, "AnimationTrack", "Stop", method(move |_, engine, _, args| {
        stop(engine, &s, &n, track_of(args)?, number_arg(args, 1, DEFAULT_FADE));
        Ok(none())
    }));
    let (s, n) = (shared.clone(), names.clone());
    add(behaviors, "AnimationTrack", "AdjustSpeed", method(move |_, engine, _, args| {
        adjust_speed(engine, &s, &n, track_of(args)?, number_arg(args, 1, 1.0));
        Ok(none())
    }));
    let (s, n) = (shared.clone(), names.clone());
    add(behaviors, "AnimationTrack", "AdjustWeight", method(move |_, engine, _, args| {
        adjust_weight(engine, &s, &n, track_of(args)?, number_arg(args, 1, 1.0), number_arg(args, 2, DEFAULT_FADE));
        Ok(none())
    }));
    let s = shared.clone();
    // (a marker's and a keyframe's name read as a client reads a string parameter: services::strings)
    add(behaviors, "AnimationTrack", "GetMarkerReachedSignal", strings(FIRST, method(move |lua, engine, _, args| {
        let id = track_of(args)?;
        let name = args.string(1).map(|s| s.to_string_lossy()).unwrap_or_default();
        let existing = s.borrow().tracks.get(&id).and_then(|track| track.markers.iter().find(|(n, _)| *n == name).map(|(_, signal)| *signal));
        let signal = match existing {
            Some(signal) => signal,
            None => {
                let signal = engine.state.borrow_mut().signals.create(Str::from(name.as_str()));
                if let Some(track) = s.borrow_mut().tracks.get_mut(&id) {
                    track.markers.push((name, signal));
                }
                signal
            }
        };
        Ok(values([signal_value(lua, engine, signal)?]))
    })));
    let s = shared.clone();
    add(behaviors, "AnimationTrack", "GetTimeOfKeyframe", strings(FIRST, method(move |_, _, _, args| {
        let id = track_of(args)?;
        let name = args.string(1).map(|s| s.to_string_lossy()).unwrap_or_default();
        let clip = s.borrow().tracks.get(&id).and_then(|track| track.clip.clone());
        // Measured (Studio 0.747): a CurveAnimation's track knows no keyframe names
        if clip.as_ref().is_some_and(|clip| clip.curve) {
            return Err(Flow::Error(ScriptError::plain("Invalid operation for this animation format.")));
        }
        // Measured (a 0.747 playing client and server: animation_writes.luau): before the clip arrived it raises the format's
        // error; a name no keyframe has "Could not find a keyframe by that name!" (Studio 0.747)
        let Some(clip) = clip.filter(|clip| clip.length > 0.0 || !clip.names.is_empty()) else {
            return Err(Flow::Error(ScriptError::plain("Invalid operation for this animation format.")));
        };
        match clip.time_of(&name) {
            Some(time) => Ok(values([LuaValue::Number(time as f64)])),
            None => Err(Flow::Error(ScriptError::plain("Could not find a keyframe by that name!"))),
        }
    })));

    // Registering a clip of this run: a temporary id for it (GetKeyframeSequenceAsync and GetAnimationClipAsync yield: Luau
    // stubs, lua/services.luau, over source::sequence and source::animation_clip). Measured in Studio 0.747:
    // KeyframeSequenceProvider:RegisterKeyframeSequence takes a CurveAnimation as it takes a KeyframeSequence, and does
    // not look inside it; it takes any other instance too, a Folder say, whose id plays nothing (source::register).
    // AnimationClipProvider's two refuse a CurveAnimation whose Position or Rotation child is of another class
    // (curve_clip::validate) and anything that is not a clip; the Active ones give "active://N", counted from 0 across
    // each service (source::active_clip), and KeyframeSequenceProvider's takes a KeyframeSequence only. The two that
    // are not Active keep the clip as it is when registered and give the id that content has (source::register).
    // A live game (`--studio false`) refuses all four first, before their argument: "Usage error: RegisterKeyframeSequence can
    // only be called in Studio." and "... can only be used in Solo mode." (RegisterActiveAnimationClip's names
    // RegisterActiveKeyframeSequence), as a running 0.747 client and server do (tools/parity/probes/animation_members.luau); a
    // Studio session, r-engine's default, registers, as Studio's previews of unpublished animations do.
    let register = |active: bool, curves: bool, checked: bool, refusal: &'static str, live: &'static str| {
        method(move |lua, engine, _, args| {
            if !engine.options.studio && !engine.options.edit_mode() {
                return Err(Flow::Error(ScriptError::plain(live)));
            }
            if args.get(1).is_nil() {
                return Err(Flow::Error(ScriptError::plain("Argument 1 missing or nil")));
            }
            if !active && args.instance(1).is_none() {
                return Err(Flow::Error(ScriptError::plain("Unable to cast value to Object")));
            }
            let class = args.instance(1).map(|id| engine.reflection.class(engine.state.borrow().dom.at(id).class).name.clone());
            // (whether it is a CurveAnimation; None for what is no clip)
            let (instance, curve) = match (args.instance(1), class.as_deref()) {
                (Some(id), Some("KeyframeSequence")) => (id, Some(false)),
                (Some(id), Some("CurveAnimation")) if curves => (id, Some(true)),
                (Some(id), _) if !active && !checked => (id, None),
                _ => return Err(Flow::Error(ScriptError::plain(refusal))),
            };
            if checked && curve == Some(true) {
                let state = engine.state.borrow();
                let tree = clip::EngineTree { state: &state, reflection: &engine.reflection };
                curve_clip::validate(&tree, instance).map_err(|problem| Flow::Error(ScriptError::plain(problem)))?;
            }
            let uri = if active {
                let mut loader = source::loader(engine).borrow_mut();
                // (AnimationClipProvider's list is the one that checks its clips)
                let list = if checked { &mut loader.active_clips } else { &mut loader.active_sequences };
                list.push(instance);
                let uri = format!("active://{}", list.len() - 1);
                drop(loader);
                engine.state.borrow_mut().dom.pin(instance);
                uri
            } else {
                source::register(engine, instance, curve)
            };
            Ok(values([LuaValue::String(lua.create_string(&uri)?)]))
        })
    };
    add(behaviors, "KeyframeSequenceProvider", "RegisterKeyframeSequence", register(false, true, false, "RegisterKeyframeSequence requires a KeyframeSequence", "Usage error: RegisterKeyframeSequence can only be called in Studio."));
    add(behaviors, "KeyframeSequenceProvider", "RegisterActiveKeyframeSequence", register(true, false, false, "Argument must be a 'KeyframeSequence' object", "Usage error: RegisterActiveKeyframeSequence can only be used in Solo mode."));
    add(behaviors, "AnimationClipProvider", "RegisterAnimationClip", register(false, true, true, "Invalid AnimationClip instance passed to registerAnimationClip", "Usage error: RegisterAnimationClip can only be called in Studio."));
    add(behaviors, "AnimationClipProvider", "RegisterActiveAnimationClip", register(true, true, true, "Argument must be an 'AnimationClip' object", "Usage error: RegisterActiveKeyframeSequence can only be used in Solo mode."));

    curves::install(engine, behaviors);
    members::install(engine, behaviors);

    *extension(engine).state.borrow_mut() = Some((shared, names));
}

/// An engine's animation state: the tracks (for [`step`]) and the keyframe loader.
#[derive(Default)]
pub(crate) struct AnimationExtension {
    pub(crate) loader: RefCell<source::Loader>,
    state: RefCell<Option<(Shared, Rc<Names>)>>,
}

impl crate::Extension for AnimationExtension {
    fn teardown(&self) {
        drop(self.state.borrow_mut().take());
        drop(std::mem::take(&mut *self.loader.borrow_mut()));
        clear_pose_cache();
    }
}

pub(crate) fn extension(engine: &Engine) -> &AnimationExtension {
    engine.extension_or_insert_with(AnimationExtension::default)
}

/// Events a track's step fires, in order.
enum Fire {
    Keyframe(String),
    Marker(String, Vec<u8>),
    DidLoop,
    Stopped,
    Ended,
}

/// A stretch of a clip a step passes: from the lower time to the higher, each end counting when its flag says so.
type Stretch = (f32, f32, bool, bool);

/// The markers, then the named keyframes, of `clip` inside `stretches`, a stretch after the other, each from its low
/// end up or (`back`) from its high end down. Within a stretch a CurveAnimation's MarkerCurves fire one after the
/// other in the clip's order, each its own markers in the step's direction (measured: curves a, b, c with one
/// marker each at 0, 0.25 and 0.5 s fire b then c going backwards from 0.7 to 0.2 s, where one curve holding both
/// fires the later first).
fn passed(clip: &Clip, stretches: &[Stretch], back: bool, out: &mut Vec<Fire>) {
    let inside = |time: f32, &(low, high, low_counts, high_counts): &Stretch| {
        (time > low || low_counts && time == low) && (time < high || high_counts && time == high)
    };
    if !clip.markers.is_empty() {
        for stretch in stretches {
            let mut found: Vec<&clip::Marker> = clip.markers.iter().filter(|marker| inside(marker.time, stretch)).collect();
            if back {
                found.reverse();
            }
            crate::sort::by_key(&mut found, |marker| marker.curve);
            out.extend(found.into_iter().map(|marker| Fire::Marker(marker.name.clone(), marker.value.clone())));
        }
    }
    if !clip.keyframes.is_empty() {
        for stretch in stretches {
            let found = clip.keyframes.iter().filter(|(time, _)| inside(*time, stretch)).map(|(_, name)| Fire::Keyframe(name.clone()));
            if back { out.extend(found.rev()) } else { out.extend(found) }
        }
    }
}

/// Advances a playing track by `delta` seconds of the clock, as Studio 0.747 steps one (Animator:StepAnimations in
/// an edit session; docs/engine.md "Animation curves", Stepping): its new time and what it fired. `looped` is the
/// track's Looped.
///
/// The time is a float32 that each step adds `delta * speed` to; the direction is the speed's sign, whatever the
/// delta's. A looped track's new time is taken into the clip (the last key's time is 0 s); one that does not loop
/// is held inside it and ends when it reaches the last key forwards or 0 s backwards: Stopped, and a fade-out over
/// 0.3 s. DidLoop fires whenever the sum left the clip, looped or not (landing on an end exactly fires none).
///
/// A step fires the markers and named keyframes from where it starts up to, but not at, where it stops, so one at
/// the time a step lands on fires with the next step that moves and one at the start time with the first. When the
/// new time lies behind the old one in the track's direction, the track is taken to have gone round: the rest of
/// the clip to its end, the end's own, and from the other end to the new time. A CurveAnimation's track does so
/// looped or not and fires KeyframeReached("End") after the markers; a KeyframeSequence's does so only when
/// looped (not looping, such a step fires nothing) and has no "End". A step of several rounds lands where the
/// remainder puts it and fires only what lies between the old time and the new. That covers a delta below 0 (a
/// track at 0.35 s stepped by -0.2 s is at 0.15 s having fired everything from 0.35 s round to 0.15 s) and one
/// that is no number (the time is no number from then on; a KeyframeSequence's track fires the rest of the clip
/// once, a CurveAnimation's nothing).
///
/// A clip of Length 0 has no end: its time runs on, below 0 too; a CurveAnimation's markers fire as it passes
/// their times, a KeyframeSequence's only when it is packed and has more than one keyframe: every keyframe of such a one is
/// at 0 s and it keeps the first one's markers and name, which its first step fires (measured, a 0.747 playing client and
/// server, keyframes all at or before 0 s: clip::pack, animation_clips.luau). One not packed fires nothing (keys before
/// 0 s), nor does one keyframe alone (Studio 0.747, sequence_steps.luau).
fn advance(track: &mut Track, clip: &Clip, delta: f64, looped: bool, out: &mut Vec<Fire>) {
    let length = clip.length;
    let from = track.time as f32;
    let raw = from + (delta * track.speed) as f32;
    let back = track.speed < 0.0;
    if length <= 0.0 {
        if clip.curve || (clip.even && clip.names.len() > 1) {
            passed(clip, &[if back { (raw, from, false, true) } else { (from, raw, true, false) }], back, out);
        }
        track.time = raw as f64;
        return;
    }
    let beyond = raw > length || raw < 0.0;
    let ends = !looped && if back { raw <= 0.0 } else { raw >= length };
    let to = if ends {
        if back { 0.0 } else { length }
    } else if !looped {
        raw.clamp(0.0, length)
    } else if raw == length {
        0.0
    } else {
        raw.rem_euclid(length)
    };
    // (a time that is no number compares as neither: a CurveAnimation then fires nothing, a looped KeyframeSequence goes round)
    let behind = if back { to > from } else { to < from };
    let ahead = if back { to <= from } else { to >= from };
    let round = !ends && if clip.curve { behind } else { looped && !ahead && !from.is_nan() };
    let mut stretches: [Stretch; 3] = [(0.0, 0.0, false, false); 3];
    let count = if ends || round {
        if back {
            stretches[0] = (0.0, from, false, true);
            stretches[1] = (0.0, 0.0, true, true);
            stretches[2] = (to, length, false, true);
        } else {
            stretches[0] = (from, length, true, false);
            stretches[1] = (length, length, true, true);
            stretches[2] = (0.0, to, true, false);
        }
        if ends { 2 } else { 3 }
    } else if ahead {
        stretches[0] = if back { (to, from, false, true) } else { (from, to, true, false) };
        1
    } else {
        0
    };
    passed(clip, &stretches[..count], back, out);
    if clip.curve && (ends || round) {
        out.push(Fire::Keyframe("End".to_string()));
    }
    track.time = to as f64;
    if ends {
        track.playing = false;
        fade_to(track, 0.0, END_FADE);
        out.push(Fire::Stopped);
    }
    if beyond {
        out.push(Fire::DidLoop);
    }
}

/// A track that stopped and is fading out still moves (measured: one set to 0.25 s after its end is at 0.375 s
/// after a step of 0.125 s, backwards at 0.125 s), firing nothing. It is held inside the clip, or goes round a
/// looped one (measured, a 0.747 playing client and server: a looped 1 s clip stopped at 0.9 s with a fade of 0.5 s reads
/// past 0.9, then its time into the clip from the next round on, firing nothing; animation_clips.luau).
fn drift(track: &mut Track, clip: &Clip, delta: f64, looped: bool) {
    let length = clip.length;
    let raw = track.time as f32 + (delta * track.speed) as f32;
    track.time = if length <= 0.0 {
        raw
    } else if looped {
        raw.rem_euclid(length)
    } else {
        raw.clamp(0.0, length)
    } as f64;
}

/// Moves the weight `delta` seconds along its fade, in float32 as Studio does (62 measured weights of seven fades
/// agree to the last digit): what is left of the fade shrinks by `delta`, and the distance to the target shrinks
/// by the same ratio; with nothing left the weight is the target. So Play(0.3) stepped by 0.05 s reads 0.166666687,
/// 0.333333313, 0.5, and a delta below 0 on a finished fade divides by 0: the weight is no number from then on.
fn fade_step(track: &mut Track, delta: f64) {
    let left = track.fade_left - delta as f32;
    if left > 0.0 {
        track.weight = track.weight_target + (track.weight - track.weight_target) * (left / track.fade_left);
        track.fade_left = left;
    } else {
        track.weight = track.weight_target;
        track.fade_left = 0.0;
    }
}

/// Tracks whose asset has arrived take its clip: Length, and Looped / Priority unless a script set
/// them; a playing one starts from its TimePosition and its fade from weight 0 (measured).
fn arrive(engine: &Rc<Engine>, shared: &Shared, names: &Names) {
    let now = engine.state.borrow().sched.now;
    let arrived: Vec<(InstanceId, Arc<Clip>, bool, bool)> = {
        let mut guard = shared.borrow_mut();
        let animations = &mut *guard;
        let mut arrived = Vec::new();
        let state = engine.state.borrow();
        animations.pending.retain(|id| {
            let Some(track) = animations.tracks.get_mut(id) else { return false };
            // (an asset arrives for an animator in the DataModel only: [`placement`])
            if placement(&state, &engine.reflection, names, track.animator) == Placement::Outside && state.dom.get(track.animator).is_some_and(|instance| !instance.has(crate::dom::flags::DESTROYED)) {
                return true;
            }
            let Some((_, clip)) = track.pending.take_if(|(at, _)| *at <= now + 1e-9) else { return track.pending.is_some() };
            track.clip = Some(clip.clone());
            track.prop_cached = false;
            if track.playing {
                track.weight = 0.0;
            }
            arrived.push((*id, clip, track.set_looped, track.set_priority));
            false
        });
        arrived
    };
    let reflection = &engine.reflection;
    let mut state = engine.state.borrow_mut();
    for (id, clip, set_looped, set_priority) in arrived {
        if state.dom.get(id).is_none() {
            continue;
        }
        set(&mut state, reflection, id, names.length, Value::Number(clip.length as f64));
        if !set_looped {
            set(&mut state, reflection, id, names.looped, Value::Bool(clip.looped));
        }
        if let Some(item) = names.priority_item(clip.priority).filter(|_| !set_priority) {
            set(&mut state, reflection, id, names.priority, Value::EnumItem(item));
        }
    }
}

/// Animation assets arriving where no Animator steps (edit mode).
pub fn arrivals(engine: &Rc<Engine>) {
    let Some((shared, names)) = engine.extension::<AnimationExtension>().and_then(|found| found.state.borrow().clone()) else { return };
    if !shared.borrow().pending.is_empty() {
        arrive(engine, &shared, &names);
    }
}

/// Whether the Animator step has nothing to do: no asset to arrive, no track to step (scheduler.rs skip_idle)
pub fn idle(engine: &Engine) -> bool {
    let Some((shared, _)) = engine.extension::<AnimationExtension>().and_then(|found| found.state.borrow().clone()) else { return true };
    let animations = shared.borrow();
    animations.pending.is_empty() && animations.active.is_empty()
}

/// The Animator step (play mode, after PreAnimation): every active track advances by `delta`, then
/// each animator writes its rig's blended pose.
pub fn step(engine: &Rc<Engine>, delta: f64) {
    step_of(engine, delta, None);
}

/// Where an Animator is, as the frame's step treats it (measured, a 0.747 playing client, the tracks of an asset played
/// with a fade of 0 and read after 1.5 s: tools/parity/probes/animation_stepping.luau). Under a WorldRoot (the Workspace, a
/// Folder in it, a WorldModel even in ReplicatedStorage) its tracks step. Elsewhere in the DataModel (ReplicatedStorage) its
/// assets arrive (Length reads the asset's) but nothing steps: TimePosition and WeightCurrent stay 0 and a track stopped is
/// never ended (GetTrackByAnimationId still finds it). Outside the DataModel not even the asset arrives (Length 0).
#[derive(Clone, Copy, PartialEq)]
enum Placement {
    World,
    DataModel,
    Outside,
}

fn placement(state: &State, reflection: &Reflection, names: &Names, animator: InstanceId) -> Placement {
    let mut at = Some(animator);
    let mut top = animator;
    while let Some(id) = at {
        let Some(instance) = state.dom.get(id) else { break };
        if reflection.class(instance.class).is_a(names.world_root) {
            return Placement::World;
        }
        top = id;
        at = instance.parent;
    }
    if state.dom.get(top).is_some_and(|instance| instance.class == names.data_model) { Placement::DataModel } else { Placement::Outside }
}

/// [`step`] for every animator, or for `only` (Animator:StepAnimations).
fn step_of(engine: &Rc<Engine>, delta: f64, only: Option<InstanceId>) {
    let Some((shared, names)) = engine.extension::<AnimationExtension>().and_then(|found| found.state.borrow().clone()) else { return };
    {
        let animations = shared.borrow();
        if animations.pending.is_empty() && animations.active.is_empty() {
            return;
        }
    }
    if !shared.borrow().pending.is_empty() {
        arrive(engine, &shared, &names);
    }
    if shared.borrow().active.is_empty() {
        return;
    }
    let reflection = &engine.reflection;
    let mut scratch = std::mem::take(&mut shared.borrow_mut().scratch);
    scratch.active.clear();
    scratch.held.clear();
    scratch.rigs.clear();
    for (_, mut tracks) in scratch.animators.drain(..) {
        tracks.clear();
        scratch.track_pool.push(tracks);
    }
    scratch.animator_at.clear();
    // (the frame's step passes over the animators outside a WorldRoot, but for a destroyed one, which stops its tracks;
    // Animator:StepAnimations steps the one it is called on)
    let has_live = {
        let mut animations = shared.borrow_mut();
        let state = engine.state.borrow();
        let structure_version = state.dom.structure_version;
        if animations.placement_version != structure_version {
            animations.placement_version = structure_version;
            animations.placement_cache.clear();
        }
        let Animations { active, tracks, placement_cache, live, .. } = &mut *animations;
        for &id in active.iter() {
            let animator = tracks[&id].animator;
            let include = match only {
                Some(only) => animator == only,
                None => {
                    let skipped = *scratch.held.entry(animator).or_insert_with(|| {
                        let destroyed = state.dom.get(animator).is_none_or(|instance| instance.has(crate::dom::flags::DESTROYED));
                        if destroyed {
                            return false;
                        }
                        let where_is = *placement_cache.entry(animator).or_insert_with(|| placement(&state, reflection, &names, animator));
                        where_is != Placement::World
                    });
                    !skipped
                }
            };
            if include {
                scratch.active.push(id);
            }
        }
        !live.is_empty()
    };
    if has_live {
        for &id in &scratch.active {
            refresh(engine, &shared, id);
        }
    }
    // Advance every active track under one borrow of `shared` and `state` (no hooks run here: only raw_set_silent and
    // deferred event queueing).
    let mut last_poses = {
        let mut animations = shared.borrow_mut();
        let mut state = engine.state.borrow_mut();
        for &id in &scratch.active {
            scratch.fired.clear();
            let animator = animations.tracks[&id].animator;
            let still = only.is_none()
                && scratch
                    .rigs
                    .entry(animator)
                    .or_insert_with(|| cached_rig_in(&mut animations.rigs, &mut state, reflection, &names, animator))
                    .as_ref()
                    .is_some_and(|rig| rig.all.is_empty());
            let alive_animator = state.dom.get(animator).is_some_and(|instance| !instance.has(crate::dom::flags::DESTROYED));
            let track_inst = state.dom.get(id);
            let alive = alive_animator && track_inst.is_some();
            let inst_version = track_inst.map(|i| i.version);
            let track = animations.tracks.get_mut(&id).expect("active track");
            let cache_valid = track.prop_cached && inst_version == Some(track.prop_version);
            let (looped, priority_rank_val, set_time) = if cache_valid {
                (track.cached_looped, track.cached_priority_rank, track.written)
            } else {
                let looped = state.dom.boolean(id, names.looped).unwrap_or(false);
                let priority = state.dom.raw_get(id, names.priority).and_then(Value::as_enum).map_or(clip::PRIORITY_ACTION, |item| reflection.enum_item_info(item).value as u32);
                let set_time = track.written.or_else(|| state.dom.number(id, names.time_position).filter(|&t| t != track.time && !(t.is_nan() && track.time.is_nan())));
                (looped, priority_rank(priority), set_time)
            };
            track.written = None;
            // (a track whose asset is on the way holds: TimePosition as set, weight 0)
            let waiting = track.pending.is_some();
            let mut finished = !alive;
            // (measured: a track whose weight is no number, after a delta below 0 on a finished fade, is stepped no
            // more: its time, weight and IsPlaying stay)
            if alive && !waiting && track.weight.is_finite() {
                if track.fade_left <= 0.0 && (!track.playing || track.weight_target.abs() <= IDLE_WEIGHT) {
                    // Its fade is over and it is stopped or was faded to nothing: it ends before anything else moves
                    finished = true;
                } else {
                    let clip = track.clip.clone();
                    if let (Some(time), Some(clip)) = (set_time, clip.as_ref()) {
                        // A script set TimePosition: play on from there (what was skipped does not fire). Measured: a clip of
                        // Length 0 takes any time; a looped track takes the time into the clip (5 or 1 of a 1 s clip read
                        // 0, 7.25 reads 0.25, -0.3 reads 0.7, -2.5 reads 0.5), and a CurveAnimation's that lands on 0 s from
                        // below ends a pass (-1 fires "End"); one that does not loop is held inside the clip
                        let (time, length) = (time as f32, clip.length);
                        track.time = if length <= 0.0 {
                            time
                        } else if looped {
                            let inside = time.rem_euclid(length);
                            if clip.curve && time < 0.0 && inside == 0.0 {
                                scratch.fired.push(Fire::Keyframe("End".to_string()));
                            }
                            inside
                        } else {
                            time.clamp(0.0, length)
                        } as f64;
                    }
                    if !still {
                        fade_step(track, delta);
                        if let Some(clip) = clip {
                            if track.playing { advance(track, &clip, delta, looped, &mut scratch.fired) } else { drift(track, &clip, delta, looped) }
                        }
                    }
                }
            }
            let (time, weight, mut playing) = (track.time, track.weight, track.playing);
            let (prev_time, prev_weight, prev_playing) = (track.stored_time, track.stored_weight, track.stored_playing);
            if finished {
                track.active = false;
                track.prop_cached = false;
                if track.playing {
                    // (it was faded to nothing, or its rig was destroyed)
                    track.playing = false;
                    playing = false;
                    scratch.fired.push(Fire::Stopped);
                }
                scratch.fired.push(Fire::Ended);
                animations.active.retain(|&active| active != id);
            }
            if inst_version.is_none() {
                continue;
            }
            if !finished {
                if !waiting && (!cache_valid || time.to_bits() != prev_time.to_bits()) {
                    set(&mut state, reflection, id, names.time_position, Value::Number(time));
                }
                if !cache_valid || weight.to_bits() != prev_weight.to_bits() {
                    set(&mut state, reflection, id, names.weight_current, Value::Number(weight as f64));
                }
            }
            let new_playing = playing && !finished;
            if !cache_valid || new_playing != prev_playing {
                set(&mut state, reflection, id, names.is_playing, Value::Bool(new_playing));
            }
            if !scratch.fired.is_empty() {
                let markers = &animations.tracks[&id].markers;
                for fire in scratch.fired.drain(..) {
                    match fire {
                        Fire::Keyframe(name) => core::fire_event(&mut state, id, names.keyframe_reached, vec![Value::String(Str::from(name.as_str()))]),
                        Fire::Marker(name, value) => {
                            if let Some((_, signal)) = markers.iter().find(|(n, _)| *n == name) {
                                core::fire(&mut state, *signal, vec![Value::String(Str::new(&value))]);
                            }
                        }
                        Fire::DidLoop => core::fire_event(&mut state, id, names.did_loop, Vec::new()),
                        Fire::Stopped => {
                            set(&mut state, reflection, id, names.weight_target, Value::Number(0.0));
                            core::fire_event(&mut state, id, names.stopped, Vec::new());
                        }
                        Fire::Ended => core::fire_event(&mut state, id, names.ended, Vec::new()),
                    }
                }
            }
            if finished {
                state.dom.unpin(id);
            } else if !waiting && time.is_finite() && weight.is_finite() {
                let track = animations.tracks.get_mut(&id).expect("active track");
                track.prop_version = state.dom.at(id).version;
                track.prop_cached = true;
                track.cached_looped = looped;
                track.cached_priority_rank = priority_rank_val;
                track.stored_time = time;
                track.stored_weight = weight;
                track.stored_playing = new_playing;
            } else {
                animations.tracks.get_mut(&id).expect("active track").prop_cached = false;
            }
        }
        // Each animator's tracks that are still stepped, gathered in one pass over the active ones (every animator looked through
        // all of them: with 60 enemies of two tracks each 7,000 track lookups and clip clones a step), the animators in
        // creation order, not the map's: a joint two animators pose is written by the later one, and a slot is reused when
        // the collector frees an instance, so slot order differs between two runs of one scene
        for &id in &animations.active {
            let track = &animations.tracks[&id];
            if only.is_some_and(|only| track.animator != only) || scratch.held.get(&track.animator) == Some(&true) {
                continue;
            }
            let index = *scratch.animator_at.entry(track.animator).or_insert_with(|| {
                let buf = scratch.track_pool.pop().unwrap_or_default();
                scratch.animators.push((track.animator, buf));
                scratch.animators.len() - 1
            });
            let Some(clip) = track.clip.clone() else { continue };
            // (a weight that is no number poses nothing either, nor does a CurveAnimation at a time that is none)
            if !(track.weight >= POSING_WEIGHT) || clip.curve && track.time.is_nan() {
                continue;
            }
            let rank = if track.prop_cached && state.dom.get(id).is_some_and(|i| i.version == track.prop_version) {
                track.cached_priority_rank
            } else {
                let priority = state.dom.raw_get(id, names.priority).and_then(Value::as_enum).map_or(clip::PRIORITY_ACTION, |item| reflection.enum_item_info(item).value as u32);
                priority_rank(priority)
            };
            scratch.animators[index].1.push((clip, track.time as f32, track.weight, rank));
        }
        if scratch.animators.len() > 1 {
            crate::sort::by_key(&mut scratch.animators, |(id, _)| state.dom.get(*id).map_or(0, |instance| instance.serial));
        }
        // Ensure every posing animator has its rig resolved before releasing the `shared` borrow (so hooks running
        // during `pose` never collide with a held borrow on `shared`).
        for &(animator, _) in &scratch.animators {
            scratch.rigs.entry(animator).or_insert_with(|| cached_rig_in(&mut animations.rigs, &mut state, reflection, &names, animator));
        }
        std::mem::take(&mut animations.last_poses)
    };
    let should_cache = engine.loopback.borrow().is_some() || scratch.animators.len() > 1;
    // (Animator:StepAnimations, Studio's edit session, takes sampled rotations through an axis and an angle; a running game's
    // frame step does not: clip::through_angle. A server drives no FaceControls: a 0.747 server's stay where a script put them)
    let posing = Posing { turn: only.is_some(), faces: !engine.options.server() };
    {
        let hooks = engine.hooks.borrow();
        let mut state = engine.state.borrow_mut();
        for &(animator, ref tracks) in &scratch.animators {
            let Some(rig) = scratch.rigs.get(&animator).and_then(|r| r.as_ref()) else { continue };
            pose_rig(&mut state, reflection, &hooks, &names, animator, rig, tracks, should_cache, posing, &mut last_poses, &mut scratch.pose);
        }
    }
    let mut animations = shared.borrow_mut();
    animations.last_poses = last_poses;
    animations.scratch = scratch;
}

/// A playing track as `pose` blends it: its clip, time, weight and priority rank.
type PosingTrack = (Arc<Clip>, f32, f32, u32);

/// How a step poses: whether sampled rotations go through [`clip::through_angle`] (Animator:StepAnimations, as Studio's edit
/// session gives them; a running 0.747 client's and server's frame step writes them as they are, animation_clips.luau) and
/// whether it drives the rig's FaceControls (not on a server: a 0.747 server's values stay where a script put them).
#[derive(Clone, Copy)]
struct Posing {
    turn: bool,
    faces: bool,
}

static NEXT_RIG_ID: AtomicU64 = AtomicU64::new(1);

/// Pre-resolved mapping from one [`Clip`]'s joints (and FaceControls channels) into one [`Rig`]'s slots.
struct ClipBinding {
    /// `(clip_joint_index, rig_all_slot, rotates)` in `clip.joints` order
    joints: Box<[(u32, u32, bool)]>,
    /// True when no two entries in `joints` map to the same rig slot
    unique_slots: bool,
    /// Number of distinct rig slots matched by `joints`
    matched_slots: usize,
    /// Parallel to `rig.all`: true for slots matched by `joints`
    matched_mask: Box<[bool]>,
    /// `(clip_face_index, prop_name_id)` resolved for `rig.face_class`
    face: Box<[(u32, NameId)]>,
}

/// A rig's joints by the names an animation's Poses give them.
struct Rig {
    id: u64,
    /// The Motor6Ds and AnimationConstraints by their parts' names, and the Bones by their parent's name and their own (slot indexes in
    /// `all`, in the model's order): a Pose moves every one of either kind its names fit (measured, a 0.747 playing client and server:
    /// two Motor6Ds joining a Root to two parts named Arm and two Bones named Arm under the Root all take Arm's pose;
    /// animation_clips.luau)
    motors: FxHashMap<(Str, Str), Vec<u32>>,
    bones: FxHashMap<(Str, Str), Vec<u32>>,
    /// The joints by the one name a CurveAnimation gives them (slot indexes in `all`, in the model's order): every Motor6D or
    /// AnimationConstraint by its Part1's name and every Bone by its own, wherever it is (measured, a 0.747 playing client and
    /// server: a Bone named Arm under the Arm part or under another Bone takes Arm's pose too; animation_clips.luau)
    named: FxHashMap<Str, Vec<u32>>,
    /// Every Motor6D, AnimationConstraint and Bone of the rig, in the model's order
    all: Vec<InstanceId>,
    /// Parallel to `all`: whether each joint is an AnimationConstraint ([`pose_rig`])
    is_constraint: Vec<bool>,
    has_constraints: bool,
    all_constraints: bool,
    /// The rig's FaceControls: the first instance of that class and name in the model, and its class when built
    face: Option<(InstanceId, ClassId)>,
    scale: f32,
    /// Cached per-clip joint bindings, keyed by [`Clip::id`]
    bindings: RefCell<FxHashMap<u64, Rc<ClipBinding>>>,
}

impl Rig {
    fn binding(&self, clip: &Clip, reflection: &Reflection) -> Rc<ClipBinding> {
        if let Some(found) = self.bindings.borrow().get(&clip.id) {
            return found.clone();
        }
        let mut joints = Vec::with_capacity(clip.joints.len());
        let mut matched_mask = vec![false; self.all.len()];
        let mut matched_slots = 0usize;
        let mut unique_slots = true;
        let mut slots: Vec<u32> = Vec::new();
        for (ci, joint) in clip.joints.iter().enumerate() {
            slots.clear();
            if clip.curve {
                slots.extend(self.named.get(&Str::from(joint.name.as_str())).into_iter().flatten().copied());
            } else {
                let key = (Str::from(joint.parent.as_str()), Str::from(joint.name.as_str()));
                slots.extend(self.motors.get(&key).into_iter().chain(self.bones.get(&key)).flatten().copied());
            }
            for &slot in &slots {
                if matched_mask[slot as usize] {
                    unique_slots = false;
                } else {
                    matched_mask[slot as usize] = true;
                    matched_slots += 1;
                }
                joints.push((ci as u32, slot, joint.rotation));
            }
        }
        let mut face = Vec::new();
        if let Some((_, class)) = self.face {
            for (fi, channel) in clip.face.iter().enumerate() {
                let Some(name) = reflection.name_id(&channel.name) else { continue };
                if reflection.class_property(class, name).is_some_and(|info| info.owner == class && !info.read_only) {
                    face.push((fi as u32, name));
                }
            }
        }
        let binding = Rc::new(ClipBinding {
            joints: joints.into_boxed_slice(),
            unique_slots,
            matched_slots,
            matched_mask: matched_mask.into_boxed_slice(),
            face: face.into_boxed_slice(),
        });
        let mut bindings = self.bindings.borrow_mut();
        // Keep bounded if active:// clips generate many distinct Clip ids on one rig
        if bindings.len() >= 64 {
            bindings.clear();
        }
        bindings.insert(clip.id, binding.clone());
        binding
    }
}

#[cfg(test)]
thread_local! {
    /// How many rigs `rig_of` has built on this thread (tests)
    pub(crate) static RIG_BUILDS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// `animator`'s rig maps: kept while nothing inside its model changed (the walk over every descendant ran per animator per
/// step: 0.046 host ms a frame for 60 enemies).
fn cached_rig_in(rigs: &mut FxHashMap<InstanceId, (InstanceId, u32, Rc<Rig>)>, state: &mut State, reflection: &Reflection, names: &Names, animator: InstanceId) -> Option<Rc<Rig>> {
    let owner = state.dom.get(animator)?.parent?;
    let model = state.dom.get(owner)?.parent?;
    let version = state.dom.watch_rig(model, [crate::K::Name as NameId, names.part0, names.part1, names.scale, names.attachment0.unwrap_or(names.part0), names.attachment1.unwrap_or(names.part1)]);
    if let Some((cached_model, cached_version, rig)) = rigs.get(&animator) {
        if *cached_model == model && *cached_version == version {
            return Some(rig.clone());
        }
    }
    let rig = Rc::new(rig_of(state, reflection, names, animator)?);
    // (animators that are gone leave their entry behind: swept now and then)
    if rigs.len() >= 512 && rigs.len().is_power_of_two() {
        rigs.retain(|id, _| state.dom.get(*id).is_some());
    }
    rigs.insert(animator, (model, version, rig.clone()));
    Some(rig)
}

fn rig_of(state: &State, reflection: &Reflection, names: &Names, animator: InstanceId) -> Option<Rig> {
    #[cfg(test)]
    RIG_BUILDS.with(|builds| builds.set(builds.get() + 1));
    let owner = state.dom.get(animator)?.parent?;
    let model = state.dom.get(owner)?.parent?;
    let scale = if reflection.class(state.dom.at(model).class).is_a(names.model) {
        state.dom.number(model, names.scale).filter(|scale| *scale > 0.0).unwrap_or(1.0) as f32
    } else {
        1.0
    };
    let mut rig = Rig {
        id: NEXT_RIG_ID.fetch_add(1, Ordering::Relaxed),
        motors: FxHashMap::default(),
        bones: FxHashMap::default(),
        named: FxHashMap::default(),
        all: Vec::new(),
        is_constraint: Vec::new(),
        has_constraints: false,
        all_constraints: false,
        face: None,
        scale,
        bindings: RefCell::new(FxHashMap::default()),
    };
    let mut named_bones: Vec<(Str, u32)> = Vec::new();
    let descendants = state.dom.descendants(model);
    // A model inside this one with its own Humanoid or AnimationController is a rig of its own: its joints are not this rig's,
    // however they are named
    let carried: Vec<InstanceId> = descendants
        .iter()
        .filter(|id| {
            let class = reflection.class(state.dom.at(**id).class);
            class.is_a(names.humanoid) || class.is_a(names.animation_controller)
        })
        .filter_map(|id| state.dom.parent_of(*id))
        .filter(|parent| *parent != model)
        .collect();
    let in_carried_rig = |id: InstanceId| {
        let mut at = state.dom.parent_of(id);
        while let Some(parent) = at.filter(|parent| *parent != model) {
            if carried.contains(&parent) {
                return true;
            }
            at = state.dom.parent_of(parent);
        }
        false
    };
    for id in descendants {
        let inst = state.dom.at(id);
        let class = reflection.class(inst.class);
        if rig.face.is_none() && Some(inst.class) == names.face_controls && inst.name.as_bytes() == b"FaceControls" && !in_carried_rig(id) {
            rig.face = Some((id, inst.class));
        }
        let constraint = names.animation_constraint.is_some_and(|attached| class.is_a(attached));
        if !(class.is_a(names.motor6d) || class.is_a(names.bone) || constraint) || in_carried_rig(id) {
            continue;
        }
        let slot = rig.all.len() as u32;
        rig.all.push(id);
        rig.is_constraint.push(constraint);
        if constraint {
            rig.has_constraints = true;
        }
        if class.is_a(names.motor6d) || constraint {
            let instance = |name| state.dom.raw_get(id, name).and_then(Value::as_instance).and_then(|target| state.dom.get(target).map(|_| target));
            // (a Motor6D names its parts; an AnimationConstraint's are its attachments' parents, by the names the poses give them as a
            // Motor6D's: measured, 13 joints of an R15 rig posed alike either way, animation_constraints.luau)
            let ends = if constraint {
                [names.attachment0, names.attachment1].map(|name| name.and_then(instance).and_then(|attachment| state.dom.parent_of(attachment)))
            } else {
                [instance(names.part0), instance(names.part1)]
            };
            let name = |end: Option<InstanceId>| end.and_then(|part| state.dom.get(part)).map(|part| part.name.clone());
            if let (Some(part0), Some(part1)) = (name(ends[0]), name(ends[1])) {
                rig.named.entry(part1.clone()).or_default().push(slot);
                rig.motors.entry((part0, part1)).or_default().push(slot);
            }
        } else if class.is_a(names.bone) {
            named_bones.push((inst.name.clone(), slot));
            if let Some(parent) = state.dom.parent_of(id).and_then(|parent| state.dom.get(parent)) {
                rig.bones.entry((parent.name.clone(), inst.name.clone())).or_default().push(slot);
            }
        }
    }
    rig.all_constraints = rig.has_constraints && rig.is_constraint.iter().all(|&c| c);
    for (name, slot) in named_bones {
        rig.named.entry(name).or_default().push(slot);
    }
    Some(rig)
}

/// Bounded thread-local 2-way set-associative cache sharing decoded clip samples and single-track poses across
/// identical rigs and across server/client sides in a loopback pair.
const CACHE_SETS: usize = 128;

#[derive(Clone, Copy, PartialEq, Eq)]
struct SinglePoseKey {
    clip_id: u64,
    time_bits: u32,
    weight_bits: u32,
    scale_bits: u32,
    constraint: bool,
    turn: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct SampleKey {
    clip_id: u64,
    time_bits: u32,
    turn: bool,
}

struct PoseCache {
    single: Box<[(Option<SinglePoseKey>, Option<(Rc<[Value]>, bool)>)]>,
    single_lru: [u8; CACHE_SETS],
    samples: Box<[(Option<SampleKey>, Option<Rc<[(Quat, Vec3A)]>>)]>,
    samples_lru: [u8; CACHE_SETS],
}

impl PoseCache {
    fn new() -> Self {
        PoseCache {
            single: vec![(None, None); CACHE_SETS * 2].into_boxed_slice(),
            single_lru: [0; CACHE_SETS],
            samples: vec![(None, None); CACHE_SETS * 2].into_boxed_slice(),
            samples_lru: [0; CACHE_SETS],
        }
    }

    #[inline]
    fn single_set(key: &SinglePoseKey) -> usize {
        let h = key.clip_id.wrapping_mul(0x9e37_79b9_7f4a_7c15)
            ^ (u64::from(key.time_bits).wrapping_mul(0xbf58_476d_1ce4_e5b9))
            ^ (u64::from(key.weight_bits) << 17)
            ^ (u64::from(key.scale_bits) << 3)
            ^ u64::from(key.constraint)
            ^ (u64::from(key.turn) << 1);
        ((h ^ (h >> 32)) as usize) & (CACHE_SETS - 1)
    }

    #[inline]
    fn sample_set(key: &SampleKey) -> usize {
        let h = key.clip_id.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ u64::from(key.time_bits).wrapping_mul(0xbf58_476d_1ce4_e5b9) ^ u64::from(key.turn);
        ((h ^ (h >> 32)) as usize) & (CACHE_SETS - 1)
    }

    fn get_single(&mut self, key: SinglePoseKey) -> Option<(Rc<[Value]>, bool)> {
        let set = Self::single_set(&key);
        let base = set * 2;
        for way in 0..2 {
            if self.single[base + way].0 == Some(key) {
                self.single_lru[set] = (way ^ 1) as u8;
                return self.single[base + way].1.clone();
            }
        }
        None
    }

    fn put_single(&mut self, key: SinglePoseKey, value: (Rc<[Value]>, bool)) {
        let set = Self::single_set(&key);
        let way = self.single_lru[set] as usize;
        self.single[set * 2 + way] = (Some(key), Some(value));
        self.single_lru[set] = (way ^ 1) as u8;
    }

    fn get_samples(&mut self, key: SampleKey) -> Option<Rc<[(Quat, Vec3A)]>> {
        let set = Self::sample_set(&key);
        let base = set * 2;
        for way in 0..2 {
            if self.samples[base + way].0 == Some(key) {
                self.samples_lru[set] = (way ^ 1) as u8;
                return self.samples[base + way].1.clone();
            }
        }
        None
    }

    fn put_samples(&mut self, key: SampleKey, value: Rc<[(Quat, Vec3A)]>) {
        let set = Self::sample_set(&key);
        let way = self.samples_lru[set] as usize;
        self.samples[set * 2 + way] = (Some(key), Some(value));
        self.samples_lru[set] = (way ^ 1) as u8;
    }
}

thread_local! {
    static POSE_CACHE: RefCell<Option<Box<PoseCache>>> = const { RefCell::new(None) };
}

fn clear_pose_cache() {
    let _ = POSE_CACHE.try_with(|cache| {
        if let Ok(mut slot) = cache.try_borrow_mut() {
            *slot = None;
        }
    });
}

fn cached_single_pose(clip: &Clip, time: f32, weight: f32, scale: f32, constraint: bool, turn: bool) -> (Rc<[Value]>, bool) {
    let key = SinglePoseKey {
        clip_id: clip.id,
        time_bits: time.to_bits(),
        weight_bits: weight.to_bits(),
        scale_bits: scale.to_bits(),
        constraint,
        turn,
    };
    if let Some(hit) = POSE_CACHE.with(|cache| cache.borrow_mut().as_mut().and_then(|c| c.get_single(key))) {
        return hit;
    }
    let bracket = clip.bracket(time);
    let mut all_finite = true;
    let mut values = Vec::with_capacity(clip.joints.len());
    for joint in &clip.joints {
        let (q, t) = clip::sample_bracketed(&joint.keys, time, clip.even, bracket, turn);
        let (mut rot, trans) = blend_single(weight, q, t);
        if !joint.rotation {
            rot = Quat::IDENTITY;
        }
        if constraint {
            rot = clip::through_angle(rot);
        }
        let affine = Affine3A::from_rotation_translation(rot, (trans * scale).into());
        all_finite &= affine.is_finite();
        values.push(crate::world::frame::cframe_value(&affine));
    }
    let entry = (Rc::from(values), all_finite);
    POSE_CACHE.with(|cache| {
        let mut slot = cache.borrow_mut();
        slot.get_or_insert_with(|| Box::new(PoseCache::new())).put_single(key, entry.clone());
    });
    entry
}

fn cached_clip_samples(clip: &Clip, time: f32, turn: bool) -> Rc<[(Quat, Vec3A)]> {
    let key = SampleKey { clip_id: clip.id, time_bits: time.to_bits(), turn };
    if let Some(hit) = POSE_CACHE.with(|cache| cache.borrow_mut().as_mut().and_then(|c| c.get_samples(key))) {
        return hit;
    }
    let bracket = clip.bracket(time);
    let mut out = Vec::with_capacity(clip.joints.len());
    for joint in &clip.joints {
        out.push(clip::sample_bracketed(&joint.keys, time, clip.even, bracket, turn));
    }
    let entry: Rc<[(Quat, Vec3A)]> = Rc::from(out);
    POSE_CACHE.with(|cache| {
        let mut slot = cache.borrow_mut();
        slot.get_or_insert_with(|| Box::new(PoseCache::new())).put_samples(key, entry.clone());
    });
    entry
}

/// One track's sample of a joint: (priority rank, weight, rotation, translation).
pub type Layer = (u32, f32, Quat, Vec3A);

/// [`blend`] for a single posing track (bit-identical to `blend(&mut [(rank, weight, q, t)])`).
#[inline]
pub(crate) fn blend_single(weight: f32, q: Quat, t: Vec3A) -> (Quat, Vec3A) {
    let align = |q: Quat| if q.w < 0.0 { -q } else { q };
    let mut remaining = 1.0f32;
    let mut rotation = Vec4::ZERO;
    let mut translation = Vec3A::ZERO;
    let total = 0.0f32 + weight.max(0.0);
    if total > 0.0 {
        let level_rotation = Vec4::ZERO + Vec4::from(align(q)) * total;
        let level_translation = Vec3A::ZERO + t * total;
        let share = total.min(remaining);
        rotation += level_rotation.normalize_or_zero() * share;
        translation += level_translation / total * share;
        remaining -= share;
    }
    rotation += Vec4::from(Quat::IDENTITY) * remaining.max(0.0);
    let rotation = Quat::from_vec4(rotation.normalize_or_zero());
    (if rotation.length_squared() > 0.0 { rotation } else { Quat::IDENTITY }, translation)
}

/// The blended offset of a joint: priorities from the highest down each take their summed weight, at most what is
/// left of 1, blending their tracks by weight; the rest stays at the rest pose. Measured in Studio 0.747 (13 mixes of
/// five tracks at four priorities, a KeyframeSequence's and a CurveAnimation's alike): two Action tracks of weight
/// 0.25 at 8 and 2 studs under an Action2 track of weight 0.5 at 4 studs give 4.5, the lower level taking all of the
/// half that is left, not half of it.
pub fn blend(layers: &mut [Layer]) -> (Quat, Vec3A) {
    crate::sort::by(layers, |a, b| b.0.cmp(&a.0));
    let align = |q: Quat| if q.w < 0.0 { -q } else { q };
    let mut remaining = 1.0f32;
    let mut rotation = Vec4::ZERO;
    let mut translation = Vec3A::ZERO;
    let mut start = 0;
    while start < layers.len() && remaining > 0.0 {
        let rank = layers[start].0;
        let end = start + layers[start..].iter().take_while(|layer| layer.0 == rank).count();
        let group = &layers[start..end];
        start = end;
        let total: f32 = group.iter().map(|layer| layer.1.max(0.0)).sum();
        if total <= 0.0 {
            continue;
        }
        let mut level_rotation = Vec4::ZERO;
        let mut level_translation = Vec3A::ZERO;
        // (in float32 as measured: the weighted sum, over the level's weight, times its share: 8 studs at 0.4 with 2 at
        // 0.8 give 4, and with 2 at 0.2 give 3.60000014)
        for &(_, weight, q, t) in group {
            let weight = weight.max(0.0);
            level_rotation += Vec4::from(align(q)) * weight;
            level_translation += t * weight;
        }
        let share = total.min(remaining);
        rotation += level_rotation.normalize_or_zero() * share;
        translation += level_translation / total * share;
        remaining -= share;
    }
    rotation += Vec4::from(Quat::IDENTITY) * remaining.max(0.0);
    let rotation = Quat::from_vec4(rotation.normalize_or_zero());
    (if rotation.length_squared() > 0.0 { rotation } else { Quat::IDENTITY }, translation)
}

/// Writes `animator`'s blended pose into its rig's joints, and the rest pose into every other joint of the rig
/// (measured: while a track of the animator is stepped, a Transform a script wrote to a joint no track poses is back
/// at the identity after the step, a Bone's too; `tracks` are the ones that pose, possibly none).
#[allow(clippy::too_many_arguments)]
fn pose_rig(
    state: &mut State,
    reflection: &Reflection,
    hooks: &crate::Hooks,
    names: &Names,
    animator: InstanceId,
    rig: &Rig,
    tracks: &[PosingTrack],
    should_cache: bool,
    posing: Posing,
    last_poses: &mut FxHashMap<InstanceId, LastPose>,
    scratch: &mut PoseScratch,
) {
    if let Some(last) = last_poses.get(&animator)
        && last.rig_id == rig.id
        && last.tracks.len() == tracks.len()
        && last.joint_versions.len() == rig.all.len()
        && last.tracks.iter().zip(tracks).all(|(&(cid, tb, wb, rk), (clip, time, weight, rank))| {
            cid == clip.id && tb == time.to_bits() && wb == weight.to_bits() && rk == *rank
        })
        && last.joint_versions.iter().zip(&rig.all).all(|(&ver, &joint)| state.dom.get(joint).map(|i| i.version) == ver)
        && last.face_version.is_none_or(|(face, fver)| state.dom.get(face).is_some_and(|i| i.version == fver))
    {
        return;
    }
    let scale = rig.scale;
    let mut all_finite = scale.is_finite() && tracks.iter().all(|(_, time, weight, _)| time.is_finite() && weight.is_finite());

    if tracks.is_empty() {
        for &joint in &rig.all {
            if state.dom.get(joint).is_some() {
                write_transform_value(state, reflection, hooks, names, joint, names.identity_cframe.clone());
            }
        }
    } else if tracks.len() == 1 {
        let (ref clip, time, weight, _) = tracks[0];
        let binding = rig.binding(clip, reflection);
        if binding.unique_slots {
            let uniform_constraint = !rig.has_constraints || rig.all_constraints;
            if should_cache && all_finite && uniform_constraint && binding.joints.len() * 2 >= clip.joints.len() {
                let (values, pose_finite) = cached_single_pose(clip, time, weight, scale, rig.all_constraints, posing.turn);
                all_finite &= pose_finite;
                for &(ci, slot, _) in &binding.joints {
                    write_transform_value(state, reflection, hooks, names, rig.all[slot as usize], values[ci as usize].clone());
                }
            } else {
                let bracket = clip.bracket(time);
                for &(ci, slot, rotates) in &binding.joints {
                    let (q, t) = clip::sample_bracketed(&clip.joints[ci as usize].keys, time, clip.even, bracket, posing.turn);
                    let (mut rot, trans) = blend_single(weight, q, t);
                    if !rotates {
                        rot = Quat::IDENTITY;
                    }
                    if rig.is_constraint[slot as usize] {
                        rot = clip::through_angle(rot);
                    }
                    let affine = Affine3A::from_rotation_translation(rot, (trans * scale).into());
                    all_finite &= affine.is_finite();
                    write_transform(state, reflection, hooks, names, rig.all[slot as usize], affine);
                }
            }
            if binding.matched_slots < rig.all.len() {
                for (slot, &joint) in rig.all.iter().enumerate() {
                    if !binding.matched_mask[slot] && state.dom.get(joint).is_some() {
                        write_transform_value(state, reflection, hooks, names, joint, names.identity_cframe.clone());
                    }
                }
            }
        } else {
            all_finite &= pose_multi(state, reflection, hooks, names, rig, tracks, should_cache, posing.turn, scratch);
        }
    } else {
        all_finite &= pose_multi(state, reflection, hooks, names, rig, tracks, should_cache, posing.turn, scratch);
    }

    // The rig's FaceControls: each property a posing track has a channel for takes the tracks' blend, held in 0 to 1.
    // A property no posing track has is not written, so unlike a joint it keeps what it last had (measured: 0.9
    // fading out over 0.3 s reads 0.6, 0.3 and then stays 0.3).
    let mut face_version = None;
    if let Some((face, cached_class)) = rig.face.filter(|_| posing.faces)
        && tracks.iter().any(|(clip, ..)| !clip.face.is_empty())
        && let Some(face_inst) = state.dom.get(face)
    {
        let class = face_inst.class;
        scratch.face_values.clear();
        for &(ref clip, time, weight, rank) in tracks {
            if clip.face.is_empty() {
                continue;
            }
            if class == cached_class {
                let binding = rig.binding(clip, reflection);
                for &(fi, name) in &binding.face {
                    let value = clip::sample_value(&clip.face[fi as usize].keys, time, clip.even);
                    match scratch.face_values.iter_mut().find(|(kept, _)| *kept == name) {
                        Some((_, layers)) => layers.push((rank, weight, value)),
                        None => scratch.face_values.push((name, vec![(rank, weight, value)])),
                    }
                }
            } else {
                for channel in &clip.face {
                    let Some(name) = reflection.name_id(&channel.name) else { continue };
                    if !reflection.class_property(class, name).is_some_and(|info| info.owner == class && !info.read_only) {
                        continue;
                    }
                    let value = clip::sample_value(&channel.keys, time, clip.even);
                    match scratch.face_values.iter_mut().find(|(kept, _)| *kept == name) {
                        Some((_, layers)) => layers.push((rank, weight, value)),
                        None => scratch.face_values.push((name, vec![(rank, weight, value)])),
                    }
                }
            }
        }
        if !scratch.face_values.is_empty() {
            for (name, mut layers) in scratch.face_values.drain(..) {
                let value = blend_values(&mut layers).clamp(0.0, 1.0);
                all_finite &= value.is_finite();
                core::raw_set_unsignalled(state, reflection, hooks, face, name, Value::Number(value as f64));
            }
            face_version = state.dom.get(face).map(|i| (face, i.version));
        }
    }

    if all_finite {
        let entry = last_poses.entry(animator).or_default();
        entry.rig_id = rig.id;
        entry.tracks.clear();
        entry.tracks.extend(tracks.iter().map(|(clip, time, weight, rank)| (clip.id, time.to_bits(), weight.to_bits(), *rank)));
        entry.joint_versions.clear();
        entry.joint_versions.extend(rig.all.iter().map(|&joint| state.dom.get(joint).map(|i| i.version)));
        entry.face_version = face_version;
    } else {
        last_poses.remove(&animator);
    }
}

#[allow(clippy::too_many_arguments)]
fn pose_multi(
    state: &mut State,
    reflection: &Reflection,
    hooks: &crate::Hooks,
    names: &Names,
    rig: &Rig,
    tracks: &[PosingTrack],
    should_cache: bool,
    turn: bool,
    scratch: &mut PoseScratch,
) -> bool {
    let epoch = scratch.begin(rig.all.len());
    for &(ref clip, time, weight, rank) in tracks {
        let binding = rig.binding(clip, reflection);
        if binding.joints.is_empty() {
            continue;
        }
        let samples = if should_cache && time.is_finite() && binding.joints.len() * 2 >= clip.joints.len() {
            Some(cached_clip_samples(clip, time, turn))
        } else {
            None
        };
        let bracket = if samples.is_none() { clip.bracket(time) } else { clip::ClipBracket::General };
        for &(ci, slot, rotates) in &binding.joints {
            let (q, t) = match &samples {
                Some(sampled) => sampled[ci as usize],
                None => clip::sample_bracketed(&clip.joints[ci as usize].keys, time, clip.even, bracket, turn),
            };
            let s = slot as usize;
            if scratch.slot_epoch[s] != epoch {
                scratch.slot_epoch[s] = epoch;
                scratch.posed_order.push(slot);
                let cell = &mut scratch.slots[s];
                cell.layers.clear();
                cell.has_turning = false;
            }
            let cell = &mut scratch.slots[s];
            if !rotates && !cell.has_turning {
                cell.layers.clone_into(&mut cell.turning);
                cell.has_turning = true;
            }
            if cell.has_turning && rotates {
                cell.turning.push((rank, weight, q, t));
            }
            cell.layers.push((rank, weight, q, t));
        }
    }
    let scale = rig.scale;
    let mut all_finite = true;
    for &slot in &scratch.posed_order {
        let s = slot as usize;
        let cell = &mut scratch.slots[s];
        let (mut rotation, translation) = blend(cell.layers.as_mut_slice());
        if cell.has_turning {
            rotation = blend(cell.turning.as_mut_slice()).0;
        }
        // An AnimationConstraint takes the blended rotation once more through the axis and angle a sampled rotation goes through
        // (Studio 0.747, a playing client and its server: each of 15 joints of an R15 rig, held, blending two tracks and at weight
        // 0.3, reads its Motor6D twin's Transform so turned, within 2.1e-7 per entry, where the two differ by up to 1.2e-5; the
        // translation is the same to the bit; animation_constraints.luau). A Transform a script writes is kept as written.
        if rig.is_constraint[s] {
            rotation = clip::through_angle(rotation);
        }
        let affine = Affine3A::from_rotation_translation(rotation, (translation * scale).into());
        all_finite &= affine.is_finite();
        write_transform(state, reflection, hooks, names, rig.all[s], affine);
    }
    if scratch.posed_order.len() < rig.all.len() {
        for (s, &joint) in rig.all.iter().enumerate() {
            if scratch.slot_epoch[s] != epoch && state.dom.get(joint).is_some() {
                write_transform_value(state, reflection, hooks, names, joint, names.identity_cframe.clone());
            }
        }
    }
    all_finite
}

/// [`blend`] for a number whose rest is 0 (a FaceControls property; measured with the same mixes: 0.8 and 0.2 at
/// weight 0.25 each under a higher 0.4 at weight 0.5 give 0.45).
pub fn blend_values(layers: &mut [(u32, f32, f32)]) -> f32 {
    crate::sort::by(layers, |a, b| b.0.cmp(&a.0));
    let mut remaining = 1.0f32;
    let mut value = 0.0f32;
    let mut start = 0;
    while start < layers.len() && remaining > 0.0 {
        let rank = layers[start].0;
        let end = start + layers[start..].iter().take_while(|layer| layer.0 == rank).count();
        let group = &layers[start..end];
        start = end;
        let total: f32 = group.iter().map(|layer| layer.1.max(0.0)).sum();
        if total <= 0.0 {
            continue;
        }
        let level: f32 = group.iter().map(|&(_, weight, value)| value * weight.max(0.0)).sum();
        let share = total.min(remaining);
        value += level / total * share;
        remaining -= share;
    }
    value
}

/// Sets a joint's Transform as an Animator does: no Changed event (measured: animation_writes.luau), a Motor6D's
/// joining the batch applied after PreSimulation.
#[inline]
fn write_transform(state: &mut State, reflection: &Reflection, hooks: &crate::Hooks, names: &Names, joint: InstanceId, transform: Affine3A) {
    write_transform_value(state, reflection, hooks, names, joint, crate::world::frame::cframe_value(&transform));
}

#[inline]
fn write_transform_value(state: &mut State, reflection: &Reflection, hooks: &crate::Hooks, names: &Names, joint: InstanceId, value: Value) {
    if core::raw_set_unsignalled(state, reflection, hooks, joint, names.transform, value) {
        crate::world::joints::property_changed(state, reflection, hooks, joint, names.transform, None);
    }
}
