//! The audio listener a playing client makes for `SoundService.DefaultListenerLocation` (measured, Studio 0.748, 2026-12-01: a
//! playtest client of a place set to each value, its camera's, SoundService's and its character's audio instances listed):
//!   - Camera: an `AudioListener` named "AudioListener" under the client's camera, a `Wire` named "Wire" under that from the
//!     listener (SourceInstance) to SoundService's `AudioDeviceOutput` (TargetInstance), which the client makes too, named
//!     "AudioDeviceOutput". A game that listens through the camera waits for it (`Camera:WaitForChild("AudioListener")`).
//!   - Character: the same on an `Attachment` named "Attachment" in the character's HumanoidRootPart, made with the character;
//!     not emulated (said once).
//!   - Default and None: nothing.
//!
//! A game script cannot read the property (its Read permit needs PluginOrOpenCloud: data/capability-properties.rs); a place file
//! or a Rojo project sets it, and it replicates to a loopback client with SoundService.

use std::rc::Rc;

use crate::{Engine, InstanceId, instance as core, services, value::Value};

/// The listener of a playing client ([`crate::lua::globals::join_local_player`]: once its place is mounted, or a loopback client's
/// copy of it has arrived), as SoundService's DefaultListenerLocation asks; nothing on a server or in an edit run.
pub fn make(engine: &Rc<Engine>) {
    if engine.options.mode != "play" || engine.options.server() || engine.world().local_player.is_none() {
        return;
    }
    let reflection = &engine.reflection;
    let Ok(sound) = services::get_service(engine, engine.world().game, "SoundService") else { return };
    let Some(location) = reflection.name_id("DefaultListenerLocation") else { return };
    let set = match engine.state.borrow().dom.raw_get(sound, location) {
        Some(Value::EnumItem(item)) => Some(*item),
        _ => None,
    };
    let is = |name: &str| set.is_some() && set == reflection.enum_item("ListenerLocation", name);
    if is("Character") {
        engine.missing_unprompted("SoundService", "DefaultListenerLocation Character (the AudioListener a client puts on its character)");
        return;
    }
    if !is("Camera") {
        return;
    }
    let (Some(listener_class), Some(wire_class), Some(output_class)) = (reflection.class_id("AudioListener"), reflection.class_id("Wire"), reflection.class_id("AudioDeviceOutput")) else {
        return;
    };
    let camera = engine.world().camera;
    let mut state = engine.state.borrow_mut();
    let output = core::create_named(&mut state, reflection, output_class, "AudioDeviceOutput");
    state.dom.attach(output, sound);
    let listener = core::create_named(&mut state, reflection, listener_class, "AudioListener");
    state.dom.attach(listener, camera);
    let wire: InstanceId = core::create_named(&mut state, reflection, wire_class, "Wire");
    for (name, value) in [("SourceInstance", listener), ("TargetInstance", output)] {
        if let Some(name) = reflection.name_id(name) {
            core::raw_set_silent(&mut state, reflection, wire, name, Value::Instance(value));
        }
    }
    state.dom.attach(wire, listener);
}
