//! Default-output-device introspection for system-audio capture.
//!
//! The system tap's aggregate device must reference the current default
//! output device, and echo cancellation is only useful when that output can
//! actually leak into the microphone: built-in speakers, not muted, and at
//! an audible volume. The tap delivers audio pre-volume, so a muted or
//! silenced speaker output still hands the canceller a full-level signal it
//! will never hear echoed back, which makes an unconverged canceller
//! suppress the mic instead.

#![cfg(target_os = "macos")]

use std::ffi::c_void;
use std::ptr::NonNull;

use objc2_core_audio::{
    AudioObjectGetPropertyData, AudioObjectHasProperty, AudioObjectID, AudioObjectPropertyAddress,
    kAudioDevicePropertyDataSource, kAudioDevicePropertyDeviceUID, kAudioDevicePropertyMute,
    kAudioDevicePropertyTransportType, kAudioDevicePropertyVolumeScalar,
    kAudioDeviceTransportTypeBuiltIn, kAudioHardwarePropertyDefaultOutputDevice,
    kAudioObjectPropertyElementMain, kAudioObjectPropertyScopeGlobal,
    kAudioObjectPropertyScopeOutput, kAudioObjectSystemObject,
};
use objc2_core_foundation::{CFRetained, CFString};

/// Built-in output data source: internal speaker ('ispk').
const DATA_SOURCE_INTERNAL_SPEAKER: u32 = u32::from_be_bytes(*b"ispk");

fn global_address(selector: u32) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    }
}

fn get_property<T>(
    object: AudioObjectID,
    mut address: AudioObjectPropertyAddress,
    out: &mut T,
) -> Result<(), String> {
    let mut size = size_of::<T>() as u32;
    let status = unsafe {
        AudioObjectGetPropertyData(
            object,
            NonNull::from(&mut address),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
            NonNull::new(out as *mut T as *mut c_void).expect("non-null out pointer"),
        )
    };
    if status != 0 {
        return Err(format!(
            "AudioObjectGetPropertyData({:#x}) failed: {status}",
            address.mSelector
        ));
    }
    Ok(())
}

/// The current default output device.
pub fn default_output_device() -> Result<AudioObjectID, String> {
    let mut device: AudioObjectID = 0;
    get_property(
        kAudioObjectSystemObject as AudioObjectID,
        global_address(kAudioHardwarePropertyDefaultOutputDevice),
        &mut device,
    )?;
    if device == 0 {
        return Err("No default output device".into());
    }
    Ok(device)
}

/// The persistent UID of a device, as used in aggregate-device compositions.
pub fn device_uid(device: AudioObjectID) -> Result<String, String> {
    // The property hands back a +1 retained CFString.
    let mut uid: *const CFString = std::ptr::null();
    get_property(
        device,
        global_address(kAudioDevicePropertyDeviceUID),
        &mut uid,
    )?;
    let ptr = NonNull::new(uid.cast_mut()).ok_or("Device UID is null")?;
    let uid = unsafe { CFRetained::from_raw(ptr) };
    Ok(uid.to_string())
}

fn output_address(selector: u32) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: kAudioObjectPropertyScopeOutput,
        mElement: kAudioObjectPropertyElementMain,
    }
}

/// Whether the default output device routes to the built-in speakers rather
/// than headphones or an external device. Built-in transport covers both
/// the speakers and the headphone jack; the data source ('ispk' vs 'hdpn')
/// tells them apart. If the device doesn't have one, assume speakers. `None`
/// when it has one that can't be read.
fn output_is_builtin_speakers(device: AudioObjectID) -> Result<Option<bool>, String> {
    let mut transport: u32 = 0;
    get_property(
        device,
        global_address(kAudioDevicePropertyTransportType),
        &mut transport,
    )?;
    if transport != kAudioDeviceTransportTypeBuiltIn {
        return Ok(Some(false));
    }

    let mut address = output_address(kAudioDevicePropertyDataSource);
    let mut source: u32 = 0;
    let read = get_property(device, address, &mut source).map(|()| source);
    Ok(is_internal_speaker(read.ok(), || unsafe {
        AudioObjectHasProperty(device, NonNull::from(&mut address))
    }))
}

fn is_internal_speaker(source: Option<u32>, has_source: impl FnOnce() -> bool) -> Option<bool> {
    match source {
        Some(source) => Some(source == DATA_SOURCE_INTERNAL_SPEAKER),
        None => (!has_source()).then_some(true),
    }
}

/// `None` when the output cannot be read.
pub(crate) fn plays_on_builtin_speakers() -> Option<bool> {
    default_output_device()
        .and_then(output_is_builtin_speakers)
        .ok()
        .flatten()
}

/// Whether the default output device is muted. Treated as not muted if the
/// property can't be read (not every device implements it).
fn output_is_muted(device: AudioObjectID) -> bool {
    let mut muted: u32 = 0;
    match get_property(device, output_address(kAudioDevicePropertyMute), &mut muted) {
        Ok(()) => muted != 0,
        Err(_) => false,
    }
}

/// The default output device's scalar volume (0.0 to 1.0). Falls back from
/// the main element to channel 1, then assumes audible if neither can be
/// read (some devices only expose per-channel volume, others none at all).
fn output_volume(device: AudioObjectID) -> f32 {
    let mut volume: f32 = 0.0;
    if get_property(
        device,
        output_address(kAudioDevicePropertyVolumeScalar),
        &mut volume,
    )
    .is_ok()
    {
        return volume;
    }

    let channel_one = AudioObjectPropertyAddress {
        mSelector: kAudioDevicePropertyVolumeScalar,
        mScope: kAudioObjectPropertyScopeOutput,
        mElement: 1,
    };
    match get_property(device, channel_one, &mut volume) {
        Ok(()) => volume,
        Err(_) => 1.0,
    }
}

/// Minimum scalar volume treated as audible. Below this, the render signal
/// reaching the speakers is effectively silence.
const AUDIBLE_VOLUME_THRESHOLD: f32 = 0.01;

/// Pure decision: can output audio acoustically leak back into the mic?
/// Only true for unmuted, audible built-in speakers, headphones and
/// external devices can't leak regardless of volume or mute state.
fn can_leak(is_speakers: bool, muted: bool, volume: f32) -> bool {
    is_speakers && !muted && volume > AUDIBLE_VOLUME_THRESHOLD
}

/// Whether the default output can acoustically leak into the microphone
/// right now: built-in speakers, unmuted, and at an audible volume. This is
/// the only case where echo cancellation does useful work; running it
/// against a muted or silenced output starves the canceller of any real
/// echo to converge on and it ends up suppressing the mic instead.
pub fn output_can_leak_into_mic() -> bool {
    let Ok(device) = default_output_device() else {
        return false;
    };

    let is_speakers =
        output_is_builtin_speakers(device).is_ok_and(|speakers| speakers.unwrap_or(true));
    if !is_speakers {
        return false;
    }

    can_leak(is_speakers, output_is_muted(device), output_volume(device))
}

#[cfg(test)]
mod tests {
    use super::{
        DATA_SOURCE_INTERNAL_SPEAKER, can_leak, is_internal_speaker, output_is_builtin_speakers,
    };

    /// SOU-440 AC11: not the same as an output that is not the speakers.
    #[test]
    fn an_output_that_cannot_be_read_is_an_error() {
        assert!(output_is_builtin_speakers(0).is_err());
    }

    /// SOU-440 AC11.
    #[test]
    fn only_a_device_without_a_data_source_is_assumed_to_be_the_speakers() {
        let headphones = u32::from_be_bytes(*b"hdpn");
        for (source, has_one, speakers) in [
            (Some(DATA_SOURCE_INTERNAL_SPEAKER), true, Some(true)),
            (Some(headphones), true, Some(false)),
            (None, false, Some(true)),
            (None, true, None),
        ] {
            assert_eq!(is_internal_speaker(source, || has_one), speakers);
        }
    }

    #[test]
    fn speakers_unmuted_audible_can_leak() {
        assert!(can_leak(true, false, 1.0));
    }

    #[test]
    fn muted_speakers_cannot_leak() {
        assert!(!can_leak(true, true, 1.0));
    }

    #[test]
    fn zero_volume_speakers_cannot_leak() {
        assert!(!can_leak(true, false, 0.0));
    }

    #[test]
    fn headphones_cannot_leak() {
        assert!(!can_leak(false, false, 1.0));
    }
}
