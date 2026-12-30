pub mod aec;
pub mod aec_replay;
pub mod capture;
pub mod device;
pub mod device_watch;
pub(crate) mod diagnostic;
pub mod feedback;
mod file_reader;
pub mod level_probe;
pub mod mic_capture_probe;
pub mod mixer;
#[cfg(all(target_os = "macos", feature = "native-voice"))]
pub mod native_voice;
pub mod output_route;
pub mod priority;
pub mod recorder;
pub mod resampler;
pub mod retention;
pub mod route_notice;
pub mod sample_rate;
pub mod start_gate;
pub mod system_tap;

pub use capture::{AudioCapture, AudioChunk, AudioMessage};
pub use device::{AudioInputDevice, TransportType};
pub use file_reader::{AudioFile, AudioFileError, AudioFileReader};
pub use priority::{InputPriority, KnownDevice, ResolveInputParams, resolve_input, touch_known};
pub use resampler::Resampler;
