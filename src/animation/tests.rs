//! AnimationTracks: sampling, easing and blending (Rust), and the script API in a running game:
//! playback, fades, priorities, looping, markers, Stopped / Ended, loading from files.

use std::rc::Rc;

use glam::{Quat, Vec3A};
use mlua::prelude::*;

use super::clip::{self, Key, ease, sample};
use super::{Loading, blend, enable};
use crate::{
    Engine, Options,
    lua::{self as engine_lua, globals::CallOutcome},
};

fn key(time: f32, x: f32, style: u32, direction: u32) -> Key {
    Key { time, translation: Vec3A::new(x, 0.0, 0.0), rotation: Quat::IDENTITY, style, direction }
}

#[test]
fn easing_ends_and_legacy_directions() {
    for style in 0..=5 {
        for direction in 0..=2 {
            if style == 1 {
                continue;
            }
            assert!(ease(style, direction, 0.0).abs() < 1e-4, "{style} {direction}");
            assert!((ease(style, direction, 1.0) - 1.0).abs() < 1e-4, "{style} {direction}");
        }
    }
    // Constant holds the later key with In, the earlier with Out and changes half way with InOut; legacy Cubic "In"
    // eases out, CubicV2 "In" eases in
    assert_eq!((ease(1, 0, 0.1), ease(1, 1, 0.9), ease(1, 2, 0.4), ease(1, 2, 0.6)), (1.0, 0.0, 0.0, 1.0));
    assert!(ease(3, 0, 0.25) > 0.25);
    assert!(ease(5, 0, 0.25) < 0.25);
}

#[test]
fn sampling_holds_and_interpolates() {
    let keys = [key(0.5, 1.0, 0, 0), key(1.5, 3.0, 0, 0)];
    // (before the first key a sequence that is not packed leaves the joint at rest: measured, a 0.747 playing client)
    assert_eq!(sample(&keys, 0.0, false, false).1.x, 0.0);
    assert_eq!(sample(&keys, 1.0, false, false).1.x, 2.0);
    assert_eq!(sample(&keys, 9.0, false, false).1.x, 3.0);
    // (Constant with Out holds the earlier key, with In the later one)
    let constant = [key(0.0, 0.0, 1, 1), key(1.0, 5.0, 0, 0)];
    assert_eq!(sample(&constant, 0.99, false, false).1.x, 0.0);
    assert_eq!(sample(&constant, 1.0, false, false).1.x, 5.0);
    let early = [key(0.0, 0.0, 1, 0), key(1.0, 5.0, 0, 0)];
    assert_eq!((sample(&early, 0.0, false, false).1.x, sample(&early, 0.01, false, false).1.x), (0.0, 5.0));
    let rotated = [
        Key { rotation: Quat::IDENTITY, ..key(0.0, 0.0, 0, 0) },
        Key { rotation: Quat::from_rotation_x(1.0), ..key(1.0, 0.0, 0, 0) },
    ];
    // (the short way round at an even rate; Animator:StepAnimations then takes it through Studio's angle, 1 rad reading
    // 1.0000431 rad, where a running game's step leaves it as it is)
    assert!((sample(&rotated, 0.5, false, true).0.angle_between(Quat::from_rotation_x(0.5))).abs() < 1e-4);
    let whole = sample(&rotated, 1.0, false, true).0;
    assert!((2.0 * whole.x.atan2(whole.w) - 1.000_043_1).abs() < 2e-6, "{whole:?}");
    let plain = sample(&rotated, 1.0, false, false).0;
    assert!((2.0 * plain.x.atan2(plain.w) - 1.0).abs() < 2e-7, "{plain:?}");
    // a packed clip mixes the two quaternions instead: a quarter of 2 rad reads 0.46675 rad
    let packed = [
        Key { rotation: Quat::IDENTITY, ..key(0.0, 0.0, clip::PACKED, 0) },
        Key { rotation: Quat::from_rotation_x(2.0), ..key(1.0, 0.0, clip::PACKED, 0) },
    ];
    let quarter = sample(&packed, 0.25, true, true).0;
    assert!((2.0 * quarter.x.atan2(quarter.w) - 0.46675).abs() < 1e-4, "{quarter:?}");
}

#[test]
fn blending_by_priority_then_weight() {
    let x = |angle: f32| Quat::from_rotation_x(angle);
    let angle = |(q, _): (Quat, Vec3A)| q.angle_between(Quat::IDENTITY) * q.x.signum();
    // a higher priority at full weight overrides
    assert!((angle(blend(&mut [(1, 1.0, x(1.0), Vec3A::ZERO), (3, 1.0, x(0.2), Vec3A::ZERO)])) - 0.2).abs() < 1e-5);
    // one priority blends by weight
    let (q, t) = blend(&mut [(3, 1.0, x(0.0), Vec3A::X), (3, 3.0, x(0.8), Vec3A::ZERO)]);
    assert!((q.angle_between(Quat::IDENTITY) - 0.6).abs() < 2e-2, "{q:?}");
    assert!((t.x - 0.25).abs() < 1e-5);
    // a fading higher priority leaves the rest to the lower one
    assert!((angle(blend(&mut [(1, 1.0, x(1.0), Vec3A::ZERO), (3, 0.5, x(0.0), Vec3A::ZERO)])) - 0.5).abs() < 2e-2);
    // weight below 1 with nothing under it blends toward the rest pose
    let (_, t) = blend(&mut [(2, 0.25, Quat::IDENTITY, Vec3A::new(4.0, 0.0, 0.0))]);
    assert!((t.x - 1.0).abs() < 1e-5);
    assert_eq!(clip::priority_rank(1000), 0);
    assert!(clip::priority_rank(0) < clip::priority_rank(5));
}

#[inline(never)]
pub(super) fn start(mode: &str) -> (Lua, Rc<Engine>) {
    let engine = Engine::new(Options { mode: mode.into(), ..Options::default() }).expect("engine");
    let lua = Lua::new();
    engine_lua::start(&lua, &engine).expect("start");
    (lua, engine)
}

/// Runs `source` for `seconds` of play; panics with the script's error. Returns the output lines.
#[inline(never)]
pub(super) fn run(lua: &Lua, engine: &Rc<Engine>, source: &str, seconds: f64) -> Vec<String> {
    let script = {
        let mut state = engine.state.borrow_mut();
        let class = engine.reflection.class_id("ModuleScript").unwrap();
        crate::instance::create_named(&mut state, &engine.reflection, class, "Test")
    };
    let env = engine_lua::modules::environment(lua, engine, script).expect("environment");
    let function = lua.load(format!("{RIG}\n{source}")).set_name("=Test").set_environment(env).into_function().expect("compile");
    let call = engine_lua::globals::call(lua, engine, function, LuaMultiValue::new()).expect("call");
    crate::scheduler::run_until(lua, engine, seconds).expect("run");
    match call.outcome().unwrap() {
        CallOutcome::Failed(message, trace) => panic!("test script failed: {message}\n{}", trace.unwrap_or_default()),
        CallOutcome::Pending => panic!("test script did not finish"),
        CallOutcome::Finished(_) => {}
    }
    engine.state.borrow().output.entries.iter().map(|line| format!("{}: {}", line.kind, line.message)).collect()
}

#[inline(never)]
pub(super) fn check(source: &str, seconds: f64) {
    let (lua, engine) = start("play");
    run(&lua, &engine, source, seconds);
}

/// A rig (root, torso, arm joined by Motor6Ds), and a sequence builder registered with
/// KeyframeSequenceProvider: `Sequence({ {Time, ArmAngle, Name?, Markers?} ... }, Loop, Priority)`.
const RIG: &str = r#"
local function near(a, b, tolerance) return math.abs(a - b) < (tolerance or 1e-3) end
local function angle(cframe) local x = cframe:ToEulerAnglesXYZ() return x end
local Provider = game:GetService("KeyframeSequenceProvider")
local function Rig()
	local Model = Instance.new("Model")
	local Root = Instance.new("Part")
	Root.Name = "HumanoidRootPart"
	Root.Anchored = true
	Root.CFrame = CFrame.new(0, 3, 0)
	Root.Parent = Model
	local Torso = Instance.new("Part")
	Torso.Name = "Torso"
	Torso.Parent = Model
	local Arm = Instance.new("Part")
	Arm.Name = "Right Arm"
	Arm.Size = Vector3.new(1, 2, 1)
	Arm.Parent = Model
	local RootJoint = Instance.new("Motor6D")
	RootJoint.Name = "RootJoint"
	RootJoint.Part0, RootJoint.Part1 = Root, Torso
	RootJoint.Parent = Root
	local Shoulder = Instance.new("Motor6D")
	Shoulder.Name = "Right Shoulder"
	Shoulder.Part0, Shoulder.Part1 = Torso, Arm
	Shoulder.C0 = CFrame.new(1.5, 0.5, 0)
	Shoulder.C1 = CFrame.new(0, 0.5, 0)
	Shoulder.Parent = Torso
	local Humanoid = Instance.new("Humanoid")
	Humanoid.Parent = Model
	local Animator = Instance.new("Animator")
	Animator.Parent = Humanoid
	Model.Parent = workspace
	return Model, Animator, Shoulder, Arm
end
local function Sequence(Keys, Loop, Priority)
	local Sequence = Instance.new("KeyframeSequence")
	Sequence.Loop = Loop == true
	Sequence.Priority = Priority or Enum.AnimationPriority.Action
	for _, Entry in Keys do
		local Keyframe = Instance.new("Keyframe")
		Keyframe.Time = Entry[1]
		if Entry[3] then Keyframe.Name = Entry[3] end
		local Root = Instance.new("Pose")
		Root.Name = "HumanoidRootPart"
		Root.Weight = 0
		Root.Parent = Keyframe
		local Torso = Instance.new("Pose")
		Torso.Name = "Torso"
		Torso.Weight = 0
		Torso.Parent = Root
		local Arm = Instance.new("Pose")
		Arm.Name = "Right Arm"
		Arm.CFrame = CFrame.Angles(Entry[2], 0, 0)
		Arm.Parent = Torso
		for Name, Value in Entry[4] or {} do
			local Marker = Instance.new("KeyframeMarker")
			Marker.Name = Name
			Marker.Value = Value
			Marker.Parent = Keyframe
		end
		Keyframe.Parent = Sequence
	end
	local Animation = Instance.new("Animation")
	Animation.Name = "Swing"
	Animation.AnimationId = Provider:RegisterKeyframeSequence(Sequence)
	return Animation
end
"#;

#[test]
fn a_track_poses_its_rig_over_time() {
    check(
        r#"
        local Model, Animator, Shoulder, Arm = Rig()
        local Track = Animator:LoadAnimation(Sequence({ {0, 0}, {1, 1} }))
        assert(Track:IsA("AnimationTrack") and Track.Name == "Swing", "a track named after its animation")
        assert(near(Track.Length, 1) and not Track.IsPlaying and Track.Looped == false, "Length / IsPlaying / Looped")
        assert(Track.Priority == Enum.AnimationPriority.Action, tostring(Track.Priority))
        assert(Track.Animation and Track.Speed == 1 and Track.WeightTarget == 0 and Track.WeightCurrent == 0, "WeightTarget is 0 until the track is played")
        local Rest = Arm.CFrame
        Track:Play(0)
        assert(Track.IsPlaying and Track.TimePosition == 0)
        assert(#Animator:GetPlayingAnimationTracks() == 1 and Model.Humanoid:GetPlayingAnimationTracks()[1] == Track)
        task.wait(0.5)
        assert(near(Track.TimePosition, 0.5, 0.03), "TimePosition " .. Track.TimePosition)
        assert(near(angle(Shoulder.Transform), Track.TimePosition, 0.02), "Transform " .. angle(Shoulder.Transform) .. " at " .. Track.TimePosition)
        local Posed = Model.Torso.CFrame * Shoulder.C0 * Shoulder.Transform * Shoulder.C1:Inverse()
        assert((Arm.Position - Posed.Position).Magnitude < 1e-3, "the arm follows its Transform")
        assert((Arm.Position - Rest.Position).Magnitude > 0.1, "the arm moved")
        -- frozen, then a jump
        Track:AdjustSpeed(0)
        local Held = Track.TimePosition
        task.wait(0.2)
        assert(Track.TimePosition == Held and Track.Speed == 0, "AdjustSpeed(0) holds")
        Track.TimePosition = 0.9
        task.wait()
        assert(near(angle(Shoulder.Transform), 0.9, 0.02), "TimePosition jumps")
        Track:AdjustSpeed(1)
        "#,
        2.0,
    );
}

/// A rig joined by AnimationConstraints alone plays (a rig of no Motor6D and no Bone does not): its time moves, the constraints are
/// posed by their attachments' parts' names, and each one's Transform is its Motor6D twin's turned once more through its axis and
/// angle (Studio 0.747, a playing client and its server: tools/parity/probes/animation_constraints.luau). One that is not kinematic
/// is posed too, its parts left where they are.
#[test]
fn a_rig_joined_by_animation_constraints_plays() {
    check(
        r#"
        local function Most(A, B)
            local X, Y = { A:GetComponents() }, { B:GetComponents() }
            local W = 0
            for I = 1, 12 do W = math.max(W, math.abs(X[I] - Y[I])) end
            return W
        end
        local function Turned(C)
            local X, Y, Z, R00, R01, R02, R10, R11, R12, R20, R21, R22 = C:GetComponents()
            assert(R00 + R11 + R22 > 0, "a turn this test does not read")
            local S = math.sqrt(R00 + R11 + R22 + 1) * 2
            local QX, QY, QZ, QW = (R21 - R12) / S, (R02 - R20) / S, (R10 - R01) / S, S / 4
            local Sine = math.sqrt(1 - QW * QW)
            local Half = (((-0.0187293 * QW + 0.0742610) * QW - 0.2121144) * QW + 1.5707288) * math.sqrt(1 - QW)
            local K = math.sin(Half) / Sine
            return CFrame.new(X, Y, Z, QX * K, QY * K, QZ * K, math.cos(Half))
        end
        local Animation = Sequence({ {0, 0}, {1, 2} })
        local Model, Animator, Shoulder, Arm = Rig()
        local Twin, TwinAnimator, TwinShoulder = Rig()
        Twin:PivotTo(CFrame.new(10, 3, 0))
        -- the first rig's Motor6Ds become kinematic AnimationConstraints between attachments at their C0 and C1
        local Constraints = {}
        for _, Motor in Model:GetDescendants() do
            if Motor:IsA("Motor6D") then
                local A0 = Instance.new("Attachment")
                A0.CFrame = Motor.C0
                A0.Parent = Motor.Part0
                local A1 = Instance.new("Attachment")
                A1.CFrame = Motor.C1
                A1.Parent = Motor.Part1
                local J = Instance.new("AnimationConstraint")
                J.Name = Motor.Name
                J.Attachment0, J.Attachment1, J.IsKinematic = A0, A1, true
                J.Parent = Motor.Parent
                Constraints[Motor.Name] = J
                Motor:Destroy()
            end
        end
        local Constraint = Constraints["Right Shoulder"]
        local Track, TwinTrack = Animator:LoadAnimation(Animation), TwinAnimator:LoadAnimation(Animation)
        Track:Play(0)
        TwinTrack:Play(0)
        task.wait(0.5)
        assert(Track.TimePosition > 0.4 and Track.TimePosition == TwinTrack.TimePosition, "the time did not move: " .. Track.TimePosition)
        assert(Most(Constraint.Transform, CFrame.identity) > 0.1, "the constraint was not posed")
        assert(Most(Constraint.Transform, TwinShoulder.Transform) > 1e-6, "the constraint's turn is the Motor6D's")
        assert(Most(Constraint.Transform, Turned(TwinShoulder.Transform)) < 1e-6, "the constraint's turn is not the Motor6D's turned")
        local Torso = Model.Torso
        local A0, A1 = Constraint.Attachment0, Constraint.Attachment1
        assert(Most(Arm.CFrame, Torso.CFrame * A0.CFrame * Constraint.Transform * A1.CFrame:Inverse()) < 1e-4, "the arm is not where its joint puts it")
        -- not kinematic: posed, the arm left where it is
        Constraint.IsKinematic = false
        local Left = Arm.CFrame
        task.wait(0.2)
        assert(Most(Arm.CFrame, Left) < 1e-6 and Arm.AssemblyRootPart == Arm, "a constraint that is not kinematic moved its arm")
        assert(Most(Constraint.Transform, Turned(TwinShoulder.Transform)) < 1e-6, "a constraint that is not kinematic was not posed")
        "#,
        2.0,
    );
}

/// A model can carry other rigs inside it, each with its own Humanoid or AnimationController and joints named like the
/// outer rig's. A track poses the joints of the rig its animator belongs to, even when a carried rig comes first in the tree.
#[test]
fn a_track_poses_its_own_rig_and_not_a_rig_carried_inside_it() {
    check(
        r#"
        local Carried, _, CarriedShoulder = Rig()
        Carried.Name = "Carried"
        Carried.Humanoid:Destroy()
        local Controller = Instance.new("AnimationController")
        Controller.Parent = Carried
        local CarriedAnimator = Instance.new("Animator")
        CarriedAnimator.Parent = Controller
        local Model, Animator, Shoulder = Rig()
        Carried.Parent = Model
        for _, Child in Model:GetChildren() do
            if Child ~= Carried then
                Child.Parent = nil
                Child.Parent = Model
            end
        end
        assert(Model:GetChildren()[1] == Carried, "the carried rig comes first")
        local Track = Animator:LoadAnimation(Sequence({ {0, 0}, {1, 1} }))
        Track:Play(0)
        task.wait(0.5)
        assert(near(angle(Shoulder.Transform), Track.TimePosition, 0.02), "the outer rig's shoulder " .. angle(Shoulder.Transform))
        assert(near(angle(CarriedShoulder.Transform), 0), "the carried rig's shoulder " .. angle(CarriedShoulder.Transform))
        Track:Stop(0)
        local CarriedTrack = CarriedAnimator:LoadAnimation(Sequence({ {0, 0}, {1, 1} }))
        CarriedTrack:Play(0)
        task.wait(0.5)
        assert(near(angle(CarriedShoulder.Transform), CarriedTrack.TimePosition, 0.02), "its own track poses the carried rig " .. angle(CarriedShoulder.Transform))
        "#,
        2.0,
    );
}

/// `pose` rebuilt each posed rig's joint maps (a walk over every descendant of the model) every step: 0.046 host ms a frame for 60
/// enemies in r-engine's `(r-engine engine step: animation)` row. They are kept per animator while nothing inside the model
/// changed, and rebuilt when a Name, Part0, Part1 or Scale is written inside it or a child is added or removed: renaming the arm's
/// part stops the track posing the shoulder, naming it back poses it again.
#[test]
fn a_rigs_joint_maps_are_built_once_and_follow_changes_inside_it() {
    let (lua, engine) = start("play");
    super::RIG_BUILDS.with(|builds| builds.set(0));
    run(
        &lua,
        &engine,
        r#"
        local Model, Animator, Shoulder, Arm = Rig()
        local Track = Animator:LoadAnimation(Sequence({ {0, 0}, {1, 1} }, true))
        Track:Play(0)
        task.wait(0.5)
        assert(angle(Shoulder.Transform) > 0.3, "posed " .. angle(Shoulder.Transform))
        Arm.Name = "Left Arm"
        task.wait(0.1)
        assert(near(angle(Shoulder.Transform), 0, 1e-3), "a part the animation does not name is not posed: " .. angle(Shoulder.Transform))
        Arm.Name = "Right Arm"
        task.wait(0.2)
        assert(angle(Shoulder.Transform) > 0.05, "named back, posed again: " .. angle(Shoulder.Transform))
        print("follows")
        "#,
        1.5,
    );
    let builds = super::RIG_BUILDS.with(|builds| builds.get());
    assert!((3..=5).contains(&builds), "{builds} rig builds over 50 posed frames and two renames (about 50 without the cache)");
}

/// A Pose moves a Bone only when the bone's parent has the parent Pose's name, as a Motor6D needs both names. Measured in the
/// real engine (docs/engine.md, Log 2026-11-09): a clip's root bone keyed under its part's Pose stayed at rest once the part
/// was renamed, while the bones under it, whose parent Pose is that root bone, still played.
#[test]
fn a_bone_is_posed_only_under_its_parent_poses_name() {
    check(
        r#"
        local function BoneRig(PartName)
            local Model = Instance.new("Model")
            local Body = Instance.new("Part")
            Body.Name = PartName
            Body.Anchored = true
            Body.Parent = Model
            local Root = Instance.new("Bone")
            Root.Name = "Root"
            Root.Parent = Body
            local Tip = Instance.new("Bone")
            Tip.Name = "Tip"
            Tip.Position = Vector3.new(0, 1, 0)
            Tip.Parent = Root
            local Controller = Instance.new("AnimationController")
            Controller.Parent = Model
            local Animator = Instance.new("Animator")
            Animator.Parent = Controller
            Model.Parent = workspace
            return Animator, Body, Root, Tip
        end
        local Sequence = Instance.new("KeyframeSequence")
        Sequence.Loop = true
        for _, Time in { 0, 1 } do
            local Keyframe = Instance.new("Keyframe")
            Keyframe.Time = Time
            local Part = Instance.new("Pose")
            Part.Name = "Body"
            Part.Weight = 0
            Part.Parent = Keyframe
            local Root = Instance.new("Pose")
            Root.Name = "Root"
            Root.CFrame = CFrame.Angles(0.6, 0, 0)
            Root.Parent = Part
            local Tip = Instance.new("Pose")
            Tip.Name = "Tip"
            Tip.CFrame = CFrame.Angles(0.3, 0, 0)
            Tip.Parent = Root
            Keyframe.Parent = Sequence
        end
        local Animation = Instance.new("Animation")
        Animation.AnimationId = Provider:RegisterKeyframeSequence(Sequence)
        local Named, _, NamedRoot, NamedTip = BoneRig("Body")
        local Renamed, RenamedBody, RenamedRoot, RenamedTip = BoneRig("Mesh")
        Named:LoadAnimation(Animation):Play(0)
        Renamed:LoadAnimation(Animation):Play(0)
        task.wait(0.2)
        assert(near(angle(NamedRoot.Transform), 0.6) and near(angle(NamedTip.Transform), 0.3), "under the Pose's part both bones play")
        assert(near(angle(RenamedRoot.Transform), 0), "a bone under a part the Pose does not name stays at rest: " .. angle(RenamedRoot.Transform))
        assert(near(angle(RenamedTip.Transform), 0.3), "its child bone, under the named root bone, still plays: " .. angle(RenamedTip.Transform))
        RenamedBody.Name = "Body"
        task.wait(0.2)
        assert(near(angle(RenamedRoot.Transform), 0.6), "named back, the root bone plays again: " .. angle(RenamedRoot.Transform))
        "#,
        1.0,
    );
}

/// Two Animators on one model pose its joints, and the one stepped later leaves its pose (a character's cape bones had
/// two). The order is the Animators' creation, not their slots: a slot is reused when the collector frees an instance, which differs
/// between two runs of one scene, and the map of posed Animators visited them by slot hash. Both engines make 300 instances before the
/// scene; the second lets them go, so the scene's Animators take other slots (the serials stay equal).
#[test]
fn animators_pose_in_creation_order_whatever_their_slots() {
    const SCENE: &str = r#"
        local Shoulders = {}
        for Index = 1, 24 do
            local Model, First, Shoulder = Rig()
            local Controller = Instance.new("AnimationController")
            Controller.Parent = Model
            local Second = Instance.new("Animator")
            Second.Parent = Controller
            First:LoadAnimation(Sequence({ {0, 0.3}, {1, 0.3} }, true)):Play(0)
            Second:LoadAnimation(Sequence({ {0, 0.6}, {1, 0.6} }, true)):Play(0)
            Shoulders[Index] = Shoulder
        end
        task.wait(0.3)
        local Winners = {}
        for Index, Shoulder in Shoulders do table.insert(Winners, near(angle(Shoulder.Transform), 0.6, 0.02) and "second" or "first") end
        print("winners " .. table.concat(Winners, ","))
    "#;
    let outputs: Vec<Vec<String>> = [false, true]
        .into_iter()
        .map(|release| {
            let (lua, engine) = start("play");
            run(&lua, &engine, r#"_G.Held = {} for _ = 1, 300 do table.insert(_G.Held, Instance.new("Folder")) end"#, 0.1);
            if release {
                run(&lua, &engine, "_G.Held = nil", 0.2);
            }
            lua.gc_collect().unwrap();
            lua.gc_collect().unwrap();
            let freed = engine_lua::raw::collect(&lua, &engine).unwrap();
            assert_eq!(freed >= 300, release, "freed {freed}");
            run(&lua, &engine, SCENE, 1.0).into_iter().filter(|line| line.starts_with("print: winners")).collect()
        })
        .collect();
    let expected = vec![format!("print: winners {}", vec!["second"; 24].join(","))];
    assert_eq!(outputs[0], expected, "the later Animator of each model leaves its pose");
    assert_eq!(outputs[1], expected, "the scene's Animators took other slots and were stepped in another order");
}

#[test]
fn a_script_made_rig_takes_its_poses_translation() {
    check(
        r#"
        local Model, Animator = Rig()
        assert(Model:GetScale() == 1, "a new model reports scale 1")
        local Sequence = Instance.new("KeyframeSequence")
        for _, Time in { 0, 1 } do
            local Keyframe = Instance.new("Keyframe")
            Keyframe.Time = Time
            local Root = Instance.new("Pose")
            Root.Name = "HumanoidRootPart"
            Root.Weight = 0
            Root.Parent = Keyframe
            local Torso = Instance.new("Pose")
            Torso.Name = "Torso"
            Torso.CFrame = CFrame.new(0, 0, 2)
            Torso.Parent = Root
            Keyframe.Parent = Sequence
        end
        local Animation = Instance.new("Animation")
        Animation.AnimationId = Provider:RegisterKeyframeSequence(Sequence)
        local Track = Animator:LoadAnimation(Animation)
        Track:Play(0)
        task.wait(0.5)
        local Joint = Model.HumanoidRootPart.RootJoint
        assert(near(Joint.Transform.Position.Z, 2, 1e-3), "the pose's translation reaches the Transform: " .. tostring(Joint.Transform.Position))
        assert(near((Model.Torso.Position - Model.HumanoidRootPart.Position).Magnitude, 2, 1e-3), "the torso moves with it")
        "#,
        1.0,
    );
}

#[test]
fn fades_stops_and_ends() {
    check(
        r#"
        local Model, Animator, Shoulder = Rig()
        local Track = Animator:LoadAnimation(Sequence({ {0, 1}, {0.5, 1} }, true))
        local Events = {}
        Track.Stopped:Connect(function() table.insert(Events, "Stopped " .. tostring(Track.IsPlaying)) end)
        Track.Ended:Connect(function() table.insert(Events, "Ended " .. Track.WeightCurrent) end)
        Track:Play(0.4)
        task.wait(0.2)
        assert(near(Track.WeightCurrent, 0.5, 0.06), "fade in " .. Track.WeightCurrent)
        assert(near(angle(Shoulder.Transform), 0.5, 0.06), "half way to the pose " .. angle(Shoulder.Transform))
        task.wait(0.4)
        assert(near(Track.WeightCurrent, 1) and near(angle(Shoulder.Transform), 1, 0.01))
        Track:Stop(0.2)
        assert(not Track.IsPlaying and Track.WeightTarget == 0, "Stop: IsPlaying false at once")
        assert(#Animator:GetPlayingAnimationTracks() == 0)
        task.wait(0.1)
        assert(Events[1] == "Stopped false" and Events[2] == nil, table.concat(Events, ","))
        assert(near(angle(Shoulder.Transform), 0.5, 0.1), "fading out " .. angle(Shoulder.Transform))
        task.wait(0.2)
        assert(Events[2] == "Ended 0", table.concat(Events, ","))
        assert(near(angle(Shoulder.Transform), 0), "back at rest")
        -- a track that is not looped ends by itself, holding its last pose while it fades
        local Once = Animator:LoadAnimation(Sequence({ {0, 0}, {0.3, 1} }))
        local Order = {}
        Once.Stopped:Connect(function() table.insert(Order, "Stopped") end)
        Once.Ended:Connect(function() table.insert(Order, "Ended") end)
        Once.DidLoop:Connect(function() table.insert(Order, "DidLoop") end)
        Once:Play(0)
        task.wait(0.35)
        assert(not Once.IsPlaying and near(Once.TimePosition, 0.3), "ended at its length")
        -- (it passed its end: DidLoop, and it fades out over 0.3 s before Ended)
        assert(table.concat(Order, ",") == "Stopped,DidLoop", table.concat(Order, ","))
        task.wait(0.2)
        assert(table.concat(Order, ",") == "Stopped,DidLoop", "still fading: " .. table.concat(Order, ","))
        task.wait(0.2)
        assert(table.concat(Order, ",") == "Stopped,DidLoop,Ended", table.concat(Order, ","))
        "#,
        2.0,
    );
}

#[test]
fn looping_markers_and_keyframes() {
    check(
        r#"
        local Model, Animator, Shoulder = Rig()
        local Track = Animator:LoadAnimation(Sequence({ {0, 0, "Start"}, {0.25, 0.5, "Hit", { Impact = "big" }}, {0.5, 0} }, true))
        assert(Track.Looped, "Looped comes from the sequence")
        assert(Track:GetTimeOfKeyframe("Hit") == 0.25)
        local Found, Message = pcall(Track.GetTimeOfKeyframe, Track, "Nope")
        assert(not Found and Message == "Could not find a keyframe by that name!", Message)
        local Seen = {}
        Track.KeyframeReached:Connect(function(Name) table.insert(Seen, Name) end)
        Track:GetMarkerReachedSignal("Impact"):Connect(function(Value) table.insert(Seen, "Impact=" .. Value) end)
        local Loops = 0
        Track.DidLoop:Connect(function() Loops += 1 end)
        Track:Play(0)
        task.wait(1.1)
        assert(Loops == 2, "DidLoop " .. Loops)
        assert(Track.IsPlaying and Track.TimePosition < 0.5)
        -- (a keyframe's markers fire before its name)
        assert(table.concat(Seen, ","):sub(1, 23) == "Start,Impact=big,Hit,St", table.concat(Seen, ","))
        local Hits = 0
        for _, Name in Seen do if Name == "Hit" then Hits += 1 end end
        assert(Hits == 2, "Hit fired each loop: " .. table.concat(Seen, ","))
        -- Looped off from a script: it ends at the next end
        Track.Looped = false
        task.wait(0.6)
        assert(not Track.IsPlaying, "ended once Looped was turned off")
        "#,
        2.0,
    );
}

#[test]
fn higher_priorities_override_and_equal_ones_blend() {
    check(
        r#"
        local Model, Animator, Shoulder = Rig()
        local Idle = Animator:LoadAnimation(Sequence({ {0, 0.2}, {1, 0.2} }, true, Enum.AnimationPriority.Idle))
        local Action = Animator:LoadAnimation(Sequence({ {0, 1}, {1, 1} }, true, Enum.AnimationPriority.Action))
        Idle:Play(0)
        Action:Play(0)
        task.wait(0.1)
        assert(near(angle(Shoulder.Transform), 1, 0.01), "Action over Idle " .. angle(Shoulder.Transform))
        Action.Priority = Enum.AnimationPriority.Idle
        Action:AdjustWeight(1, 0)
        task.wait()
        assert(near(angle(Shoulder.Transform), 0.6, 0.02), "equal priorities blend " .. angle(Shoulder.Transform))
        Action:AdjustWeight(3, 0)
        task.wait()
        assert(near(angle(Shoulder.Transform), 0.8, 0.02), "by weight " .. angle(Shoulder.Transform))
        Action:Stop(0)
        Idle:Stop(0)
        task.wait()
        -- (a track stopped at once writes no pose again: the joint keeps the last one)
        assert(near(angle(Shoulder.Transform), 0.8, 0.02), "the pose stays once nothing plays " .. angle(Shoulder.Transform))
        assert(near(Action.WeightCurrent, 3) and not Action.IsPlaying, "and the weight " .. Action.WeightCurrent)
        "#,
        1.0,
    );
}

#[test]
fn humanoids_make_their_animator_and_bad_arguments_raise() {
    check(
        r#"
        local Model, Animator = Rig()
        Animator:Destroy()
        local Track = Model.Humanoid:LoadAnimation(Sequence({ {0, 0}, {1, 1} }))
        assert(Model.Humanoid:FindFirstChildOfClass("Animator"), "Humanoid:LoadAnimation made an Animator")
        local Ok, Message = pcall(function() Model.Humanoid.Animator:LoadAnimation(nil) end)
        assert(not Ok and Message:find("LoadAnimation requires an Animation object"), Message)
        local Played
        Model.Humanoid.Animator.AnimationPlayed:Connect(function(Playing) Played = Playing end)
        Track:Play()
        task.wait()
        assert(Played == Track, "AnimationPlayed")
        -- a destroyed rig stops its tracks
        local Stopped = false
        Track.Stopped:Connect(function() Stopped = true end)
        Model:Destroy()
        task.wait()
        task.wait()
        assert(not Track.IsPlaying and Stopped, "the track stopped with its rig")
        "#,
        0.5,
    );
}

#[test]
fn edit_mode_does_not_animate() {
    let (lua, engine) = start("edit");
    run(
        &lua,
        &engine,
        r#"
        local Model, Animator, Shoulder = Rig()
        local Track = Animator:LoadAnimation(Sequence({ {0, 1}, {1, 1} }))
        Track:Play(0)
        task.wait(0.3)
        assert(Track.TimePosition == 0 and near(angle(Shoulder.Transform), 0), "an Animator does not run in edit mode")
        "#,
        0.5,
    );
}

/// A KeyframeSequence file holding a two-key arm swing.
#[inline(never)]
fn write_sequence(path: &std::path::Path) {
    use rbx_dom_weak::{InstanceBuilder, WeakDom, types::{CFrame, Enum, Matrix3, Variant, Vector3}};
    let pose = |name: &str, angle: f32, weight: f32| {
        let (s, c) = angle.sin_cos();
        let rotation = Matrix3::new(Vector3::new(1.0, 0.0, 0.0), Vector3::new(0.0, c, -s), Vector3::new(0.0, s, c));
        InstanceBuilder::new("Pose")
            .with_name(name)
            .with_property("Weight", Variant::Float32(weight))
            .with_property("CFrame", Variant::CFrame(CFrame::new(Vector3::new(0.0, 0.0, 0.0), rotation)))
            .with_property("EasingStyle", Variant::Enum(Enum::from_u32(0)))
            .with_property("EasingDirection", Variant::Enum(Enum::from_u32(0)))
    };
    let keyframe = |time: f32, angle: f32| {
        InstanceBuilder::new("Keyframe")
            .with_name("Keyframe")
            .with_property("Time", Variant::Float32(time))
            .with_child(pose("HumanoidRootPart", 0.0, 0.0).with_child(pose("Torso", 0.0, 0.0).with_child(pose("Right Arm", angle, 1.0))))
    };
    let sequence = InstanceBuilder::new("KeyframeSequence")
        .with_name("Swing")
        .with_property("Loop", Variant::Bool(false))
        .with_property("Priority", Variant::Enum(Enum::from_u32(4)))
        .with_child(keyframe(0.0, 0.0))
        .with_child(keyframe(0.8, 1.0));
    let mut dom = WeakDom::new(InstanceBuilder::new("DataModel"));
    let root = dom.root_ref();
    let id = dom.insert(root, sequence);
    let mut bytes = Vec::new();
    rbx_binary::to_writer(&mut bytes, &dom, &[id]).expect("write");
    std::fs::write(path, bytes).expect("write file");
}

/// A file's decoded clip kept in the clip store: what a process decodes it into is stored, and another process (another cache,
/// the same store) reads that back instead of decoding the file, field for field the clip the decode made (but its id, a new
/// one, as a decode gives); bytes the store's layout does not hold whole read as nothing.
#[test]
fn a_files_decoded_clip_is_kept_for_the_next_process() {
    let directory = std::env::temp_dir().join(format!("r-engine-kept-clips-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    std::fs::create_dir_all(&directory).unwrap();
    let file = directory.join("4343.rbxm");
    write_sequence(&file);
    let (_lua, engine) = start("play");
    let store = || crate::lua::modules::store::derived_store(&directory.join("state"), "clip-store", "test").expect("a store");
    let decoded = super::source::clip_from_file_stored(&engine, &file, store(), |dom| clip::Clip::find(&clip::FileTree(dom), dom.root_ref())).expect("decoded");
    store().flush();
    // (another process: a store opened on the same folder, which reads what the first published)
    let versioned = std::fs::read_dir(directory.join("state").join("clip-store")).unwrap().next().unwrap().unwrap().path();
    let other = crate::lua::modules::store::Store::open_at(versioned, crate::lua::modules::store::sha256(b"test"));
    let read = super::source::clip_from_file_stored(&engine, &file, other, |_| panic!("the stored clip is read, not decoded again")).expect("read");
    let fields = |clip: &clip::Clip| format!("{:?}", clip::Clip { id: 0, ..clip.clone() });
    assert_ne!(decoded.id, read.id, "a read clip has an id of its own");
    assert_eq!(fields(&decoded), fields(&read));
    assert!(decoded.length > 0.0 && !decoded.joints.is_empty(), "the file's keyframes");
    // the layout, every field: written, read back the same; cut short or added to, not read
    let mut full = (*decoded).clone();
    full.keyframes.push((0.25, "Hit".into()));
    full.markers.push(clip::Marker { time: 0.5, name: "Spark".into(), value: vec![0, 1, 2], curve: 1 });
    full.face.push(clip::ValueTrack { name: "JawDrop".into(), keys: vec![clip::ValueKey { time: 0.1, value: f64::NAN, style: 2, direction: 1 }] });
    full.uniform_times = true;
    full.even = true;
    full.curve = true;
    let bytes = super::kept_clip::write(&full);
    assert_eq!(fields(&super::kept_clip::read(&bytes).expect("read back")), fields(&full));
    assert!(super::kept_clip::read(&bytes[..bytes.len() - 1]).is_none());
    assert!(super::kept_clip::read(&[bytes.as_slice(), &[0]].concat()).is_none());
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn sequences_load_from_mounted_files_and_missing_ids_warn_once() {
    let directory = std::env::temp_dir().join(format!("r-engine-animations-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    write_sequence(&directory.join("4242.rbxm"));
    let (lua, engine) = start("play");
    enable(&engine, Loading { directories: vec![directory.clone()], download: false });
    // (the state dir's cache is the checkout's; nothing is cached under 999999999 there)
    let lines = run(
        &lua,
        &engine,
        r#"
        local Model, Animator, Shoulder = Rig()
        local Animation = Instance.new("Animation")
        Animation.AnimationId = "rbxassetid://4242"
        local Track = Animator:LoadAnimation(Animation)
        repeat task.wait() until Track.Length > 0
        assert(near(Track.Length, 0.8) and Track.Looped == false, "from the file: " .. Track.Length)
        assert(Track.Priority == Enum.AnimationPriority.Action3, tostring(Track.Priority))
        Track:Play(0)
        task.wait(0.4)
        assert(near(angle(Shoulder.Transform), 0.5, 0.05), "posed from the file " .. angle(Shoulder.Transform))
        local Missing = Instance.new("Animation")
        Missing.AnimationId = "rbxassetid://999999999"
        local A = Animator:LoadAnimation(Missing)
        local B = Animator:LoadAnimation(Missing)
        assert(A.Length == 0 and B.Length == 0)
        A:Play()
        task.wait(0.1)
        assert(A.IsPlaying, "a track without keyframes plays on")
        "#,
        1.0,
    );
    let _ = std::fs::remove_dir_all(&directory);
    let warnings: Vec<&String> = lines.iter().filter(|line| line.contains("999999999")).collect();
    assert_eq!(warnings.len(), 1, "{lines:?}");
}

#[test]
fn an_asset_arrives_after_its_first_fetch() {
    let directory = std::env::temp_dir().join(format!("r-engine-animation-fetch-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    write_sequence(&directory.join("4444.rbxm"));
    write_sequence(&directory.join("4545.rbxm"));
    let (lua, engine) = start("play");
    enable(&engine, Loading { directories: vec![directory.clone()], download: false });
    run(
        &lua,
        &engine,
        r#"
        local Model, Animator, Shoulder = Rig()
        local function Animation(Id)
            local Animation = Instance.new("Animation")
            Animation.AnimationId = Id
            return Animation
        end
        -- on its way: Length 0, the defaults, IsPlaying when played, no pose, TimePosition as set
        local Track = Animator:LoadAnimation(Animation("rbxassetid://4444"))
        assert(Track.Length == 0 and Track.Looped == false and Track.Priority == Enum.AnimationPriority.Action, "on its way")
        Track:Play()
        local Held = Animator:LoadAnimation(Animation("http://www.roblox.com/asset/?id=4444"))
        Held.Priority = Enum.AnimationPriority.Movement
        Held.Looped = false
        Held:Play(0)
        Held.TimePosition = 0.4
        local Waited = task.wait(0.2)
        assert(Track.IsPlaying and Track.TimePosition == 0 and Track.WeightCurrent == 0, "it waits")
        assert(near(Held.TimePosition, 0.4, 1e-6) and angle(Shoulder.Transform) == 0, "no pose before it arrives")
        repeat Waited += task.wait() until Track.Length > 0
        assert(near(Waited, 0.45, 0.04), "the first fetch " .. Waited)
        assert(near(Track.Length, 0.8) and Track.Priority == Enum.AnimationPriority.Action3, "the asset's own")
        assert(near(Held.Length, 0.8) and Held.Priority == Enum.AnimationPriority.Movement, "a track of the same asset shares its fetch; what a script set holds")
        -- a playing track starts there: its time from where it was, its fade from 0
        task.wait(0.05)
        assert(Track.TimePosition > 0 and Track.TimePosition < 0.1 and Track.WeightCurrent > 0 and Track.WeightCurrent < 1, "from its start " .. Track.TimePosition .. " " .. Track.WeightCurrent)
        assert(Held.TimePosition > 0.4 and Held.TimePosition < 0.5, "from the TimePosition set " .. Held.TimePosition)
        -- fetched: at once, under any spelling of the asset (a pinned version is its latest to a client)
        assert(near(Animator:LoadAnimation(Animation("rbxassetid://4444&version=3")).Length, 0.8), "an asset fetched before loads at once")
        -- PreloadAsync waits for the animations among its items and their descendants
        local Folder = Instance.new("Folder")
        Animation("rbxassetid://4545").Parent = Folder
        local Start = os.clock()
        game:GetService("ContentProvider"):PreloadAsync({ Folder, "rbxassetid://4545" })
        assert(near(os.clock() - Start, 0.45, 0.05), "PreloadAsync waits " .. os.clock() - Start)
        assert(near(Animator:LoadAnimation(Animation("rbxassetid://4545")).Length, 0.8), "preloaded: at once")
        Start = os.clock()
        game:GetService("ContentProvider"):PreloadAsync({ Folder })
        assert(os.clock() - Start < 0.05, "a fetched asset's preload is one frame")
        "#,
        2.0,
    );
    let _ = std::fs::remove_dir_all(&directory);
}

/// An AnimationId read as Studio 0.747's client reads it (2026-11-24; crate::content_id::animation): the digits after
/// `rbxassetid://` name the asset and what follows them is never read, so `&version=V` (Roblox's pinned spelling),
/// `?version=V`, `/` or `#` all load its latest version; an id the client cannot read raises from LoadAnimation in its
/// words; and PreloadAsync calls back with each Animation's id and whether it loads.
#[test]
fn pinned_animation_ids_load_the_assets_latest_version() {
    let directory = std::env::temp_dir().join(format!("r-engine-animation-pinned-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    write_sequence(&directory.join("4848.rbxm"));
    let (lua, engine) = start("play");
    enable(&engine, Loading { directories: vec![directory.clone()], download: false });
    let lines = run(
        &lua,
        &engine,
        r#"
        local Model, Animator = Rig()
        local function Animation(Id)
            local Animation = Instance.new("Animation")
            Animation.AnimationId = Id
            return Animation
        end
        for _, Id in {
            "rbxassetid://4848&version=1", "rbxassetid://4848&version=999", "rbxassetid://4848?version=1", "rbxassetid://4848&id=1",
            "rbxassetid://4848/&version=1", "rbxassetid://4848#x", "rbxassetid://04848abc", "http://www.roblox.com/asset/?id=4848#x",
        } do
            local A = Animation(Id)
            assert(A.AnimationId == Id and A.AnimationContent.Uri == Id, "kept as written: " .. A.AnimationId)
            local Track = Animator:LoadAnimation(A)
            local Waited = 0
            while Track.Length == 0 and Waited < 1 do Waited += task.wait() end
            assert(near(Track.Length, 0.8), Id .. ": " .. Track.Length)
        end
        for Id, Expected in {
            ["4848"] = "Invalid animation id '<error: unknown AssetId protocol>': ",
            [" rbxassetid://4848"] = "Invalid animation id '<error: unknown AssetId protocol>': ",
            ["RBXASSETID://4848"] = "Invalid animation id '<error: unknown AssetId protocol>': ",
            ["www.roblox.com/asset/?id=4848"] = "Invalid animation id '<error: unknown AssetId protocol>': ",
            ["rbxassetid:///4848&version=1"] = "Invalid animation id '<error:  assetid does not start with a number>': ",
            ["http://www.roblox.com/asset/?id=4848&foo=bar"] = "Invalid animation id 'rbxassetid://4848': ",
            ["rbxtemp://12"] = "Invalid animation id '<error: rbxtemp:// not allowed>': ",
            [""] = "LoadAnimation requires the asset id to not be empty",
        } do
            local Ok, Message = pcall(Animator.LoadAnimation, Animator, Animation(Id))
            assert(not Ok and Message == Expected, `{Id}: {Message}`)
        end
        -- a web URL's last value is the asset a client asks for: ?id=N&version=V is asset V
        local Other = Animator:LoadAnimation(Animation("http://www.roblox.com/asset/?id=4848&version=7"))
        task.wait(0.6)
        assert(Other.Length == 0, "asset 7 is not here")
        local Folder = Instance.new("Folder")
        for _, Id in { "rbxassetid://4848&version=2", "", "4848", "rbxassetid://4848#x", "rbxassetid://7" } do
            Animation(Id).Parent = Folder
        end
        local Seen = {}
        game:GetService("ContentProvider"):PreloadAsync({ Folder, Instance.new("Part") }, function(Id, Status)
            table.insert(Seen, `{Id} {Status.Name}`)
        end)
        local Text = table.concat(Seen, ", ")
        assert(Text == "rbxassetid://4848&version=2 Success, 4848 Failure, rbxassetid://4848#x Failure, rbxassetid://7 Failure, Part Success", Text)
        "#,
        3.0,
    );
    let _ = std::fs::remove_dir_all(&directory);
    // (an id no client can read raises; it is never a load that failed)
    assert!(!lines.iter().any(|line| line.contains("Failed to load animation 4848") || line.contains("Failed to load animation  rbxassetid")), "{lines:?}");
}

/// An Animator outside the DataModel reads no id (measured, Studio 0.748, a playing client and a server alike, 2026-12-01): one
/// no client can read loads a track of no length that plays, with no warning, under no parent or under a Humanoid or an
/// AnimationController in a parentless model or one taken out of the Workspace, and the track still plays once its Animator is
/// moved in; the same id raises from an Animator in the DataModel, under any service
#[test]
fn an_animator_outside_the_data_model_reads_no_id() {
    let (lua, engine) = start("play");
    let lines = run(
        &lua,
        &engine,
        r#"
        local function holder(Class, Parent)
            local Model = Instance.new("Model")
            local Holder = Instance.new(Class)
            Holder.Parent = Model
            Model.Parent = Parent
            return Holder
        end
        local function load(Parent, Id)
            local Animator = Instance.new("Animator")
            Animator.Parent = Parent
            local Animation = Instance.new("Animation")
            Animation.AnimationId = Id
            return pcall(Animator.LoadAnimation, Animator, Animation)
        end
        local TakenOut = holder("AnimationController", workspace)
        TakenOut.Parent.Parent = nil
        for _, Parent in { false, holder("Humanoid", nil), holder("AnimationController", nil), TakenOut } do
            for _, Id in { "SoundId", "4848" } do
                local Ok, Track = load(Parent or nil, Id)
                assert(Ok and typeof(Track) == "Instance" and Track.ClassName == "AnimationTrack" and Track.Length == 0, `{Id}: {Track}`)
                assert(pcall(Track.Play, Track), Id)
            end
        end
        for _, Parent in { holder("Humanoid", workspace), holder("AnimationController", workspace), holder("AnimationController", game:GetService("ReplicatedStorage")) } do
            local Ok, Message = load(Parent, "SoundId")
            assert(not Ok and Message == "Invalid animation id '<error: unknown AssetId protocol>': ", Message)
        end
        local Animator = Instance.new("Animator")
        local Animation = Instance.new("Animation")
        Animation.AnimationId = "SoundId"
        local Track = Animator:LoadAnimation(Animation)
        Animator.Parent = holder("AnimationController", workspace)
        assert(pcall(Track.Play, Track), "moved in")
        "#,
        0.5,
    );
    assert!(!lines.iter().any(|line| line.contains("Failed to load animation")), "{lines:?}");
}

/// `Describe(Sequence)`: a KeyframeSequence's tree as text (classes, names, nesting, the values a
/// clip reads), for comparing copies.
const DESCRIBE: &str = r#"
local function Describe(Sequence)
	local Lines = { `{Sequence.ClassName} {Sequence.Name} Loop={Sequence.Loop} {Sequence.Priority.Name}` }
	local function Visit(Node, Depth)
		for _, Child in Node:GetChildren() do
			local Line = `{string.rep(" ", Depth)}{Child.ClassName} {Child.Name}`
			if Child:IsA("Keyframe") then
				Line ..= ` Time={Child.Time}`
			elseif Child:IsA("Pose") then
				Line ..= ` Weight={Child.Weight} X={string.format("%.4f", angle(Child.CFrame))} {Child.EasingStyle.Name} {Child.EasingDirection.Name}`
			elseif Child:IsA("KeyframeMarker") then
				Line ..= ` Value={Child.Value}`
			end
			table.insert(Lines, Line)
			Visit(Child, Depth + 1)
		end
	end
	Visit(Sequence, 1)
	return table.concat(Lines, "\n")
end
"#;

#[test]
fn get_keyframe_sequence_async_copies_a_registered_sequence() {
    check(
        &format!(
            "{DESCRIBE}{}",
            r#"
        local Sequence = Instance.new("KeyframeSequence")
        Sequence.Name = "Wave"
        Sequence.Loop = true
        Sequence.Priority = Enum.AnimationPriority.Movement
        for Index, Time in { 0, 0.5 } do
            local Keyframe = Instance.new("Keyframe")
            Keyframe.Time = Time
            if Index == 1 then Keyframe.Name = "Start" end
            local Root = Instance.new("Pose")
            Root.Name = "HumanoidRootPart"
            Root.Weight = 0
            Root.Parent = Keyframe
            local Torso = Instance.new("Pose")
            Torso.Name = "Torso"
            Torso.Weight = 0.5
            Torso.CFrame = CFrame.Angles(Time, 0, 0)
            Torso.EasingStyle = Enum.PoseEasingStyle.Cubic
            Torso.EasingDirection = Enum.PoseEasingDirection.Out
            Torso.Parent = Root
            local Marker = Instance.new("KeyframeMarker")
            Marker.Name = "Step"
            Marker.Value = tostring(Index)
            Marker.Parent = Keyframe
            Keyframe.Parent = Sequence
        end
        local Id = Provider:RegisterKeyframeSequence(Sequence)
        -- (a `:` call returns through the namecall continuation, a `.` call straight from the stub)
        local Order = {}
        local A
        task.spawn(function()
            A = Provider:GetKeyframeSequenceAsync(Id)
            table.insert(Order, "returned")
        end)
        table.insert(Order, "spawned")
        local B = Provider.GetKeyframeSequenceAsync(Provider, Id)
        assert(table.concat(Order, ",") == "spawned,returned", "the call yields: " .. table.concat(Order, ","))
        assert(typeof(A) == "Instance" and A:IsA("KeyframeSequence") and A.Parent == nil, "an unparented KeyframeSequence")
        assert(A ~= Sequence and A == B, "one copy, the same each call")
        -- (the copy has the class's name, not the sequence's)
        local Original = Describe(Sequence)
        local Expected = string.gsub(Original, "KeyframeSequence Wave", "KeyframeSequence KeyframeSequence", 1)
        assert(Describe(A) == Expected, Describe(A) .. "\n--\n" .. Expected)
        local Root = A:FindFirstChild("Start").HumanoidRootPart
        assert(Root:IsA("Pose") and Root.Weight == 0 and Root.Torso.Weight == 0.5, "the weight-0 parent pose and its child")
        Root.Torso.Weight = 1
        assert(Describe(Sequence) == Original, "the copy is its own")
        assert(Provider:GetKeyframeSequenceAsync(Id) == A and Root.Torso.Weight == 1, "the same instance again, as the script left it")
        -- the sequence changed after it was registered: the copy is the sequence as registered
        Sequence.Loop = false
        Sequence:GetChildren()[2]:Destroy()
        A:Destroy()
        local Again = Provider:GetKeyframeSequenceAsync(Id)
        assert(Again == A, "even destroyed")
        -- an id that loads nothing raises (this engine loads no files), after the yield
        local Failed = {}
        task.spawn(function()
            local Ok, Message = pcall(function()
                return Provider:GetKeyframeSequenceAsync("rbxassetid://999999999")
            end)
            table.insert(Failed, Ok)
            table.insert(Failed, Message)
        end)
        assert(#Failed == 0, "it yields before it raises")
        local Ok, Message = pcall(Provider.GetKeyframeSequenceAsync, Provider, "rbxassetid://999999999")
        assert(not Ok and Message:find("Failed to load animation rbxassetid://999999999", 1, true) == 1, tostring(Message))
        assert(Failed[1] == false and Failed[2] == Message, tostring(Failed[2]))
        local Missing, Why = pcall(function() return Provider:GetKeyframeSequenceAsync() end)
        assert(not Missing and Why:find("Argument 1 missing or nil", 1, true), tostring(Why))
        "#
        ),
        1.0,
    );
}

#[test]
fn get_keyframe_sequence_async_makes_a_files_sequence() {
    let directory = std::env::temp_dir().join(format!("r-engine-keyframe-sequences-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    write_sequence(&directory.join("4343.rbxm"));
    let (lua, engine) = start("play");
    enable(&engine, Loading { directories: vec![directory.clone()], download: false });
    run(
        &lua,
        &engine,
        &format!(
            "{DESCRIBE}{}",
            r#"
        local First
        for _, Id in { "rbxassetid://4343", "http://www.roblox.com/asset/?id=4343", "rbxassetid://4343&version=2", "rbxassetid://4343?version=9" } do
            local Sequence = Provider:GetKeyframeSequenceAsync(Id)
            -- (measured, a 0.747 playing client and server: named as a registered one's copy is, the same copy every call
            -- and for every form of the id)
            assert(Sequence:IsA("KeyframeSequence") and Sequence.Name == "KeyframeSequence" and Sequence.Parent == nil, Id)
            assert(Sequence.Loop == false and Sequence.Priority == Enum.AnimationPriority.Action3, tostring(Sequence.Priority))
            local Keyframes = Sequence:GetChildren()
            assert(#Keyframes == 2 and near(Keyframes[2].Time, 0.8), "the file's keyframes")
            local Root = Keyframes[2].HumanoidRootPart
            assert(Root.Weight == 0 and Root.Torso.Weight == 0, "weight-0 parent poses")
            local Arm = Root.Torso["Right Arm"]
            assert(Arm.Weight == 1 and near(angle(Arm.CFrame), 1), tostring(Arm.CFrame))
            assert(Arm.EasingStyle == Enum.PoseEasingStyle.Linear and Arm.EasingDirection == Enum.PoseEasingDirection.In)
            assert(First == nil or Sequence == First, "one copy of the id")
            if First then
                assert(Describe(Sequence) == Describe(First), Describe(Sequence))
            end
            First = Sequence
        end
        local Ok, Message = pcall(function()
            return Provider:GetKeyframeSequenceAsync("rbxassetid://999999999")
        end)
        assert(not Ok and Message:find("Failed to load animation rbxassetid://999999999", 1, true) == 1, tostring(Message))
        -- what a client cannot read raises its own words (measured in Studio 0.747)
        for Id, Expected in {
            ["4343"] = "Invalid animation id '<error: unknown AssetId protocol>': ",
            [" rbxassetid://4343"] = "Invalid animation id '<error: unknown AssetId protocol>': ",
            ["rbxassetid:// 4343"] = "Invalid animation id '<error:  assetid does not start with a number>': ",
            [""] = "Invalid animation id '<error: null id>': ",
        } do
            local Read, Why = pcall(function() return Provider:GetKeyframeSequenceAsync(Id) end)
            assert(not Read and Why == Expected, `{Id}: {Why}`)
        end
        "#
        ),
        1.0,
    );
    let _ = std::fs::remove_dir_all(&directory);
}

/// A track's marker signal fires when tracks before it that had a marker signal were collected: the signals' slots are
/// reused, and a script must get the new signal, not what it held for the slot before.
#[test]
fn a_marker_signal_fires_after_earlier_tracks_were_collected() {
    check(
        r#"
        local Seen = {}
        for Round = 1, 8 do
            local Model, Animator = Rig()
            local Track = Animator:LoadAnimation(Sequence({ {0, 0}, {0.1, 0.5, "Hit", { Impact = "big" }}, {0.2, 0} }))
            local Count = 0
            Track:GetMarkerReachedSignal("Impact"):Connect(function() Count += 1 end)
            Track:Play(0)
            task.wait(0.4)
            table.insert(Seen, Count)
            Model:Destroy()
            for _ = 1, 200 do local _ = table.create(1000, 0) end
            task.wait(0.2)
        end
        assert(table.concat(Seen, " ") == "1 1 1 1 1 1 1 1", table.concat(Seen, " "))
        "#,
        6.0,
    );
}

/// Registering a clip keeps it as it is then (source::register), for the Get...Async members to give later. It is kept
/// as data: no instance is made and no serial used, so a script that registers a sequence and never changes it sees
/// what it saw before clips were kept, and keeping a sequence of 1,200 instances takes well under a millisecond (about
/// 0.2 ms on the machine this was written on).
#[test]
fn registering_a_clip_makes_nothing_a_script_sees() {
    let (lua, engine) = start("play");
    let counts = |engine: &Rc<Engine>| {
        let state = engine.state.borrow();
        (state.dom.live_count(), state.dom.created())
    };
    run(
        &lua,
        &engine,
        r#"
        local Sequence = Instance.new("KeyframeSequence")
        Sequence.Name = "Registered"
        for Index = 1, 300 do
            local Keyframe = Instance.new("Keyframe")
            Keyframe.Time = Index / 30
            local Root = Instance.new("Pose")
            Root.Name = "HumanoidRootPart"
            Root.Weight = 0
            Root.Parent = Keyframe
            local Torso = Instance.new("Pose")
            Torso.Name = "Torso"
            Torso.CFrame = CFrame.Angles(Index / 100, 0, 0)
            Torso.Parent = Root
            local Arm = Instance.new("Pose")
            Arm.Name = "Right Arm"
            Arm.CFrame = CFrame.new(Index, 0, 0)
            Arm.Parent = Torso
            Keyframe.Parent = Sequence
        end
        Sequence.Parent = workspace
        "#,
        0.1,
    );
    // (what running a script that does nothing makes: the script's own instance; the Workspace's Terrain is made by the first look at
    // its children)
    run(&lua, &engine, "local _ = workspace.Registered", 0.1);
    let before = counts(&engine);
    run(&lua, &engine, "local _ = workspace.Registered", 0.1);
    let idle = counts(&engine);
    run(&lua, &engine, r#"_G.Id = Provider:RegisterKeyframeSequence(workspace.Registered)"#, 0.1);
    let registered = counts(&engine);
    assert_eq!((registered.0 - idle.0, registered.1 - idle.1), (idle.0 - before.0, idle.1 - before.1), "registering made instances");
    let sequence = {
        let state = engine.state.borrow();
        let workspace = state.dom.at(engine.world().workspace);
        *workspace.children.iter().find(|&&child| state.dom.at(child).name.as_bytes() == b"Registered").expect("the sequence")
    };
    let started = std::time::Instant::now();
    let rounds = 20;
    for _ in 0..rounds {
        let kept = crate::instance::KeptTree::of(&engine.state.borrow(), sequence).expect("kept");
        assert_eq!(kept.nodes().len(), 1201);
    }
    let each = started.elapsed().as_secs_f64() * 1000.0 / rounds as f64;
    println!("keeping a sequence of 1,201 instances: {each:.3} ms");
    assert!(each < 2.0, "keeping a sequence of 1,201 instances took {each:.3} ms");
    // and the copy made later is the sequence as it was registered
    run(
        &lua,
        &engine,
        r#"
        local Sequence = workspace.Registered
        Sequence:GetChildren()[1]:Destroy()
        Sequence.Loop = false
        local Copy = Provider:GetKeyframeSequenceAsync(_G.Id)
        assert(#Copy:GetChildren() == 300 and #Sequence:GetChildren() == 299, "the copy has the keyframe destroyed since")
        assert(Copy.Loop == true and Copy.Name == "KeyframeSequence", "and the Loop it had")
        assert(#Copy:GetDescendants() == 1200, #Copy:GetDescendants())
        "#,
        0.5,
    );
}

/// KeyframeSequence, Keyframe and Pose list methods are Parent writes and child lists (measured on a 0.747 playing client and
/// server: tools/parity/probes/animation_lists.luau).
#[test]
fn keyframe_list_methods_are_parent_writes_and_child_lists() {
    check(
        r#"
        local Sequence = Instance.new("KeyframeSequence")
        local A, B = Instance.new("Keyframe"), Instance.new("Keyframe")
        A.Name, B.Name, A.Time, B.Time = "A", "B", 2, 1
        Sequence:AddKeyframe(A)
        Sequence:AddKeyframe(B)
        local Part = Instance.new("Part")
        Sequence:AddKeyframe(Part)
        assert(Part.Parent == Sequence, "any instance is parented")
        local Listed = Sequence:GetKeyframes()
        assert(#Listed == 2 and Listed[1] == A and Listed[2] == B, "keyframes in child order, Time not looked at")
        Sequence:RemoveKeyframe(Part)
        assert(Part.Parent == nil, "any child is taken out")
        local Elsewhere = Instance.new("Keyframe")
        Elsewhere.Parent = workspace
        Sequence:RemoveKeyframe(Elsewhere)
        assert(Elsewhere.Parent == workspace, "a keyframe that is no child stays")
        Sequence:AddKeyframe(nil)
        local Ok, Why = pcall(function() Sequence:AddKeyframe() end)
        assert(not Ok and Why == "Argument 1 missing or nil", Why)
        Ok, Why = pcall(function() Sequence:AddKeyframe(5) end)
        assert(not Ok and Why == "Unable to cast value to Object", Why)
        Ok, Why = pcall(function() Sequence:AddKeyframe(Sequence) end)
        assert(not Ok and Why == "Attempt to set KeyframeSequence as its own parent", Why)
        local Pose, Number = Instance.new("Pose"), Instance.new("NumberPose")
        A:AddPose(Pose)
        A:AddPose(Number)
        assert(#A:GetPoses() == 1 and A:GetPoses()[1] == Pose, "a NumberPose is no Pose")
        assert(A:GetPoses() ~= A:GetPoses(), "a new table each call")
        local Sub = Instance.new("Pose")
        Pose:AddSubPose(Sub)
        assert(#Pose:GetSubPoses() == 1 and Pose:GetSubPoses()[1] == Sub)
        local Marker = Instance.new("KeyframeMarker")
        A:AddMarker(Marker)
        assert(#A:GetMarkers() == 1 and A:GetMarkers()[1] == Marker)
        A:RemoveMarker(Marker)
        assert(Marker.Parent == nil)
        "#,
        0.1,
    );
}

/// ValueCurve and CompositeValueCurve cast their arguments and keep nothing (measured: animation_value_curves.luau).
#[test]
fn value_curves_cast_their_arguments_and_keep_nothing() {
    check(
        r#"
        local Curve = Instance.new("ValueCurve")
        local Inserted = Curve:InsertKeyValue(1, 10, Enum.KeyInterpolationMode.Linear)
        assert(type(Inserted) == "table" and next(Inserted) == nil and Curve.Length == 0 and Curve.ValueType == "nil")
        assert(Curve:GetValueAtTime(1) == nil and #Curve:GetKeys() == 0 and #Curve:GetKeyIndicesAtTime(1) == 0)
        assert(Curve:RemoveKeyAtIndex(1) == 0 and Curve:SetKeys({ 1, 2 }) == 0)
        local Key = Curve:GetKeyAtIndex(7)
        assert(typeof(Key) == "ValueCurveKey" and Key.Time == 0 and Key.Value == nil and Key.Interpolation == Enum.KeyInterpolationMode.Constant)
        assert(Key == Curve:GetKeyAtIndex(1) and not rawequal(Key, Curve:GetKeyAtIndex(1)), "new keys that are equal")
        local Ok, Why = pcall(function() Curve:InsertKeyValue({}, 1, Enum.Material.Plastic) end)
        assert(Why == "Unable to cast Material to KeyInterpolationMode", Why)
        Ok, Why = pcall(function() Curve:InsertKeyValue({}, nil) end)
        assert(Why == "Argument 2 missing or nil", Why)
        Ok, Why = pcall(function() Curve:InsertKeyValue({}, 1) end)
        assert(Why == "Unable to cast Array to float", Why)
        Ok, Why = pcall(function() Curve:InsertKey(FloatCurveKey.new(0, 1)) end)
        assert(Why == "Unable to cast FloatCurveKey to ValueCurveKey", Why)
        Ok, Why = pcall(function() Curve:SetKeys({ a = 1 }) end)
        assert(Why == "Unable to cast Dictionary to Array", Why)
        local Composite = Instance.new("CompositeValueCurve")
        assert(#Composite:GetComponentCurves() == 0 and Composite:GetValueAtTime(0) == nil)
        "#,
        0.1,
    );
}

/// A frame steps the Animators under a WorldRoot only, and an animator over a rig without joints holds its tracks (measured on
/// a 0.747 playing client and server: animation_stepping.luau); GetTrackByAnimationId finds the tracks that have not ended.
#[test]
fn only_animators_under_a_world_root_step() {
    check(
        r#"
        local Model, Animator = Rig()
        local Animation = Sequence({ {0, 0}, {1, 1} })
        local Track = Animator:LoadAnimation(Animation)
        assert(Animator:GetTrackByAnimationId(Animation.AnimationId) == nil, "a track not played is not found")
        Model.Parent = game:GetService("ReplicatedStorage")
        Track:Play(0)
        task.wait(0.2)
        assert(Track.TimePosition == 0 and Track.WeightCurrent == 0, "an animator outside a WorldRoot does not step")
        assert(Animator:GetTrackByAnimationId(Animation.AnimationId) == Track, "a played track is found")
        Track:Stop(0)
        task.wait(0.1)
        assert(Animator:GetTrackByAnimationId(Animation.AnimationId) == Track, "nor does it end there")
        Model.Parent = workspace
        task.wait(0.1)
        assert(Animator:GetTrackByAnimationId(Animation.AnimationId) == nil, "in the Workspace it ends")
        local Bare = Instance.new("Model")
        local Controller = Instance.new("AnimationController")
        Controller.Parent = Bare
        local Lone = Instance.new("Animator")
        Lone.Parent = Controller
        Bare.Parent = workspace
        local Held = Lone:LoadAnimation(Animation)
        Held:Play(0)
        task.wait(0.2)
        assert(Held.TimePosition == 0 and Held.WeightCurrent == 0, "a rig without joints holds its tracks")
        Held:Stop(0)
        task.wait(0.1)
        assert(Lone:GetTrackByAnimationId(Animation.AnimationId) == nil, "a stop still ends them")
        "#,
        1.0,
    );
}

/// IKControl's chain reads before any solve, the members a game script may not call, the node pins and the track parameters
/// (measured: animation_members.luau).
#[test]
fn ik_chains_pins_parameters_and_locked_members() {
    check(
        r#"
        local Model, Animator, Shoulder, Arm = Rig()
        local IK = Instance.new("IKControl")
        IK.ChainRoot = Model.HumanoidRootPart
        IK.EndEffector = Arm
        assert(IK:GetChainCount() == 1, IK:GetChainCount())
        assert(near(IK:GetChainLength(), math.sqrt(2.5), 1e-5), IK:GetChainLength())
        assert((IK:GetNodeWorldCFrame(2).Position - Vector3.new(1.5, 3.5, 0)).Magnitude < 1e-5, tostring(IK:GetNodeWorldCFrame(2)))
        assert(IK:GetNodeWorldCFrame(0) == CFrame.identity and IK:GetNodeLocalCFrame(1) == IK:GetNodeWorldCFrame(1))
        local Provider = game:GetService("KeyframeSequenceProvider")
        local Ok, Why = pcall(function() return Provider:GetMemStats() end)
        assert(Why == "The current thread cannot call 'GetMemStats' (lacking capability RobloxScript)", Why)
        Ok, Why = pcall(function() return Provider:GetKeyframeSequence("rbxassetid://1") end)
        assert(Why == "The current thread cannot call 'GetKeyframeSequence' (lacking capability Plugin)", Why)
        Ok, Why = pcall(function() return Provider:GetAnimationsAsync("x") end)
        assert(Why == "Unable to cast string to User", Why)
        Ok, Why = pcall(function() return Provider:GetAnimationsAsync(1) end)
        assert(Why == "HTTP 403", Why)
        local Node = Instance.new("AnimationNodeDefinition")
        local Fired = 0
        Node.InputPinsChanged:Connect(function() Fired += 1 end)
        Node:AddInputPin("a")
        Node:AddInputPin("a")
        Node:RemoveInputPin("zz")
        Node:SetOrderedInputPinNames({ "x", 1 })
        task.wait()
        local Pins = Node:GetOrderedInputPinNames()
        assert(#Pins == 2 and Pins[1] == "a" and Fired == 3, #Pins .. " " .. Fired)
        local Track = Animator:LoadAnimation(Sequence({ {0, 0}, {1, 1} }))
        Track:SetParameter("v", Vector3.new(1, 2, 3))
        Track:SetParameter("v", {})
        assert(Track:GetParameter("v") == Vector3.new(1, 2, 3), "a table changes nothing")
        Track:SetParameter(5, 0 / 0)
        assert(Track:GetParameter("5") == 0, "NaN is kept as 0")
        Ok, Why = pcall(function() Track:GetTargetNames() end)
        assert(Why == "AnimationTrack:GetTargetNames is not available yet!", Why)
        Ok, Why = pcall(function() Animator:ApplyJointVelocities({ Arm }) end)
        assert(Why == "Value at index 1 was not a Motor6D.", Why)
        Ok, Why = pcall(function() Animator:RegisterEvaluationParallelCallback(print) end)
        assert(Why == "RegisterEvaluationParallelCallback is not enabled!", Why)
        "#,
        1.0,
    );
}

/// TimePosition written reads at once as the step will take it, and a Transform a script writes fires no Changed (measured on a
/// 0.747 playing client and server: animation_writes.luau).
#[test]
fn time_position_writes_read_as_taken_and_transform_writes_are_silent() {
    check(
        r#"
        local Model, Animator, Shoulder = Rig()
        local Track = Animator:LoadAnimation(Sequence({ {0, 0}, {1, 1} }, true))
        Track.TimePosition = -0.25
        assert(Track.TimePosition == 0.75, "looped, the time into the clip: " .. Track.TimePosition)
        Track.TimePosition = 2.5
        assert(Track.TimePosition == 0.5, Track.TimePosition)
        Track.Looped = false
        Track.TimePosition = 5
        assert(Track.TimePosition == 1, "not looped, held in the clip: " .. Track.TimePosition)
        Track.TimePosition = -1
        assert(Track.TimePosition == 0, Track.TimePosition)
        local Fired = 0
        Shoulder.Changed:Connect(function() Fired += 1 end)
        Shoulder:GetPropertyChangedSignal("Transform"):Connect(function() Fired += 1 end)
        Shoulder.Transform = CFrame.new(0, 1, 0)
        task.wait()
        assert(Fired == 0 and Shoulder.Transform.Y == 1, "a Transform write is silent")
        "#,
        0.2,
    );
}

/// An AnimationTrack's TimePosition, Priority and Looped writes and a FloatCurve's Name cost what a 0.747 client and server spend,
/// each charged once (cost.rs measured_write, ANIMATION_TRACK_WRITE; a numeric TimePosition string cost.rs numeric_string). The
/// TimePosition and Name setters wrote through script_set_property and assign_member priced the write again: 0.60 us a change.
#[test]
fn track_and_curve_writes_cost_what_a_client_and_a_server_spend_once() {
    use crate::cost::*;
    let source = r#"
        task.wait()
        local _, Animator = Rig()
        local Track = Animator:LoadAnimation(Sequence({ {0, 0}, {4.3, 1} }, true))
        local Curve = Instance.new("FloatCurve")
        Curve.Parent = workspace
        local Action, Idle = Enum.AnimationPriority.Action, Enum.AnimationPriority.Idle
        local function Each(Call)
            Call()
            local Start = os.clock()
            for _ = 1, 50 do Call() end
            return (os.clock() - Start) / 50
        end
        -- (two writes a call; a quiet write's statements, so a row reads its price less a quiet write's)
        local Empty = Each(function() end)
        local Quiet = Each(function() Curve.Name = "a" Curve.Name = "a" end) - Empty
        local function Row(Name, Call)
            print("price " .. Name .. " " .. string.format("%.1f", (Each(Call) - Empty - Quiet) / 2 * 1e9))
        end
        for _, State in { "playing", "stopped" } do
            if State == "playing" then Track:Play(0) else Track:Stop(0) end
            task.wait()
            Row(State .. "/tp", function() Track.TimePosition = 0.5 Track.TimePosition = 1 end)
            Row(State .. "/tp held", function() Track.TimePosition = 0.5 Track.TimePosition = 0.5 end)
            Row(State .. "/tp text", function() Track.TimePosition = "0.5" Track.TimePosition = "1" end)
            Row(State .. "/tp nan", function() Track.TimePosition = 0 / 0 Track.TimePosition = 0 / 0 end)
            Track.TimePosition = 0.5
            Track.TimePosition = 0 / 0
            print("nan reads " .. Track.TimePosition)
            Row(State .. "/priority", function() Track.Priority = Action Track.Priority = Idle end)
            Row(State .. "/priority held", function() Track.Priority = Idle Track.Priority = Idle end)
            Row(State .. "/looped", function() Track.Looped = false Track.Looped = true end)
        end
        Row("curve name", function() Curve.Name = "a" Curve.Name = "b" end)
    "#;
    let ns = |seconds: f64| seconds * 1e9;
    for server in [false, true] {
        let run_context = if server { crate::RunContext::Server } else { crate::RunContext::Client };
        let engine = Engine::new(Options { mode: "play".into(), run_context, ..Options::default() }).expect("engine");
        let lua = Lua::new();
        engine_lua::start(&lua, &engine).expect("start");
        let lines = run(&lua, &engine, source, 1.0);
        let price = |row: &str| -> f64 {
            let line = lines.iter().find(|line| line.starts_with(&format!("print: price {row} "))).unwrap_or_else(|| panic!("no {row} in {lines:#?}"));
            line.rsplit(' ').next().unwrap().parse().unwrap()
        };
        let near = |row: &str, want: f64, within: f64| {
            let got = price(row);
            assert!((got - want).abs() <= within, "server {server} {row}: {got} ns over a quiet write, not {want}\n{lines:#?}");
        };
        let track = ns(ANIMATION_TRACK_WRITE[usize::from(server)] - WRITE_QUIET);
        for state in ["playing", "stopped"] {
            let at = |row: &str| format!("{state}/{row}");
            near(&at("tp"), track, 1.0);
            near(&at("tp held"), 0.0, 1.0);
            near(&at("tp nan"), 0.0, 1.0);
            near(&at("tp text"), track + ns(numeric_string("AnimationTrack", "TimePosition", server).unwrap()), 1.0);
            // (an enum's upvalue and a boolean against the quiet row's constant: a few interpreted ops apart)
            near(&at("priority"), track, 3.0);
            near(&at("priority held"), 0.0, 3.0);
            near(&at("looped"), track, 3.0);
        }
        // (NaN changes nothing: the time held reads on)
        assert_eq!(lines.iter().filter(|line| line.as_str() == "print: nan reads 0.5").count(), 2, "{lines:#?}");
        near("curve name", ns(measured_write("FloatCurve", "Name", server).unwrap() - WRITE_QUIET), 1.0);
    }
}

/// `blend_single` matches `blend` bit-for-bit on every component, including negative zeros, weights above 1,
/// zero/subnormal weights and non-finite inputs.
#[test]
fn blend_single_is_bit_identical_to_blend() {
    let mut seed: u64 = 0x517c_c1b7_2722_0a95;
    let next_u32 = |s: &mut u64| {
        *s ^= *s << 13;
        *s ^= *s >> 7;
        *s ^= *s << 17;
        (*s >> 32) as u32
    };
    let next_f32 = |s: &mut u64| (next_u32(s) as f32 / u32::MAX as f32) * 4.0 - 2.0;
    let weights = [-1.0f32, -0.0, 0.0, 1e-6, 0.001, 0.3, 0.5, 1.0, 1.5, 2.5, f32::INFINITY, f32::NAN];
    let special_quats = [
        Quat::IDENTITY,
        Quat::from_xyzw(-0.0, -0.0, -0.0, 1.0),
        Quat::from_xyzw(-0.0, 0.0, -0.0, -1.0),
        Quat::from_xyzw(0.0, 0.0, 0.0, 0.0),
        Quat::from_rotation_x(1.2345),
        -Quat::from_rotation_y(2.3456),
        Quat::from_xyzw(f32::NAN, 0.0, 0.0, 1.0),
    ];
    let special_trans = [
        Vec3A::ZERO,
        Vec3A::new(-0.0, -0.0, -0.0),
        Vec3A::new(1.5, -2.25, 0.125),
        Vec3A::new(f32::NAN, 1.0, -1.0),
    ];
    let assert_bits = |w: f32, q: Quat, t: Vec3A| {
        let mut layers = [(3u32, w, q, t)];
        let (bq, bt) = blend(&mut layers);
        let (sq, st) = super::blend_single(w, q, t);
        let eq = |a: f32, b: f32| a.to_bits() == b.to_bits() || (a.is_nan() && b.is_nan());
        assert!(
            eq(bq.x, sq.x) && eq(bq.y, sq.y) && eq(bq.z, sq.z) && eq(bq.w, sq.w),
            "quat mismatch for w={w:?} q={q:?}: blend={bq:?} single={sq:?}"
        );
        assert!(
            eq(bt.x, st.x) && eq(bt.y, st.y) && eq(bt.z, st.z),
            "trans mismatch for w={w:?} t={t:?}: blend={bt:?} single={st:?}"
        );
    };
    for &w in &weights {
        for &q in &special_quats {
            for &t in &special_trans {
                assert_bits(w, q, t);
            }
        }
    }
    for _ in 0..2000 {
        let w = (next_u32(&mut seed) as f32 / u32::MAX as f32) * 2.5;
        let raw = Quat::from_xyzw(
            next_f32(&mut seed),
            next_f32(&mut seed),
            next_f32(&mut seed),
            next_f32(&mut seed),
        );
        let q = if raw.length_squared() > 0.0 {
            raw.normalize()
        } else {
            Quat::IDENTITY
        };
        let t = Vec3A::new(next_f32(&mut seed), next_f32(&mut seed), next_f32(&mut seed));
        assert_bits(w, q, t);
    }
}

/// `sample_bracketed` matches `sample` bit-for-bit for packed evenly-keyed clips and 30 Hz sampled CurveAnimations.
#[test]
fn sample_bracketed_is_bit_identical_to_sample() {
    let mut packed = clip::Clip::default();
    packed.even = true;
    packed.uniform_times = true;
    packed.length = 1.0;
    packed.joints.push(clip::JointTrack {
        parent: "HumanoidRootPart".into(),
        name: "Torso".into(),
        rotation: true,
        keys: vec![
            Key { time: 0.0, translation: Vec3A::new(0.0, 0.0, 0.0), rotation: Quat::IDENTITY, style: clip::PACKED, direction: 0 },
            Key { time: 0.5, translation: Vec3A::new(1.0, -2.0, 3.0), rotation: Quat::from_rotation_x(1.0), style: clip::PACKED, direction: 0 },
            Key { time: 1.0, translation: Vec3A::new(-1.5, 4.0, 0.5), rotation: -Quat::from_rotation_y(2.0), style: clip::PACKED, direction: 0 },
        ],
    });
    let mut sampled = clip::Clip::default();
    sampled.curve = true;
    sampled.uniform_times = true;
    sampled.length = 0.5;
    sampled.joints.push(clip::JointTrack {
        parent: String::new(),
        name: "Torso".into(),
        rotation: true,
        keys: (0..=16)
            .map(|i| Key {
                time: (i as f32 / 30.0).min(0.5),
                translation: Vec3A::new(i as f32 * 0.1, -(i as f32) * 0.05, 0.25),
                rotation: Quat::from_rotation_z(i as f32 * 0.2),
                style: clip::SAMPLED,
                direction: 0,
            })
            .collect(),
    });
    let times = [-1.0f32, -0.0, 0.0, 1e-7, 1e-5, 0.0333333, 0.25, 0.5, 0.75, 1.0, 2.5, f32::NAN, f32::INFINITY, f32::NEG_INFINITY];
    for (clip, turn) in [(&packed, false), (&sampled, false), (&packed, true), (&sampled, true)] {
        for &time in &times {
            let bracket = clip.bracket(time);
            let (q1, t1) = clip::sample(&clip.joints[0].keys, time, clip.even, turn);
            let (q2, t2) = clip::sample_bracketed(&clip.joints[0].keys, time, clip.even, bracket, turn);
            assert_eq!(q1.to_array().map(f32::to_bits), q2.to_array().map(f32::to_bits), "quat at time={time:?}");
            assert_eq!(t1.to_array().map(f32::to_bits), t2.to_array().map(f32::to_bits), "trans at time={time:?}");
        }
    }
}

/// A script writing Motor6D.Transform while an animator's tracks are frozen or at weight 0 is overwritten on the
/// next step (the unchanged-pose skip invalidates when any joint's version changes).
#[test]
fn frozen_and_zero_weight_rigs_reapply_after_script_transform_write() {
    check(
        r#"
        local Model, Animator, Shoulder = Rig()
        local Track = Animator:LoadAnimation(Sequence({ {0, 0}, {1, 2} }, true))
        Track:Play(0, 1, 0)
        Track.TimePosition = 0.5
        task.wait(0.1)
        local Posed = angle(Shoulder.Transform)
        assert(near(Posed, 1, 2e-2), "frozen track posed: " .. tostring(Posed))
        -- Script overwrites Transform while track is frozen; next step must restore the track's pose
        Shoulder.Transform = CFrame.new(99, 0, 0)
        task.wait(0.05)
        assert(near(angle(Shoulder.Transform), 1, 2e-2) and math.abs(Shoulder.Transform.X) < 1e-4, "frozen track restored: " .. tostring(Shoulder.Transform))
        -- Weight 0.0005 (< POSING_WEIGHT) holds rest pose; script write must be reset back to identity
        Track:AdjustWeight(0.0005, 0)
        task.wait(0.05)
        assert(Shoulder.Transform == CFrame.identity, "weight-0 holds identity")
        Shoulder.Transform = CFrame.new(5, 6, 7)
        task.wait(0.05)
        assert(Shoulder.Transform == CFrame.identity, "weight-0 resets script write back to identity")
        "#,
        0.5,
    );
}
