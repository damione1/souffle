//! Reads an audio file the user chose, decoded by macOS as it is read: an hour
//! of audio is never held in memory. The file is only ever opened for reading.

use std::ffi::c_void;
use std::path::Path;
use std::ptr::NonNull;

use objc2_audio_toolbox::{
    ExtAudioFileDispose, ExtAudioFileGetProperty, ExtAudioFileOpenURL, ExtAudioFilePropertyID,
    ExtAudioFileRead, ExtAudioFileRef, ExtAudioFileSetProperty,
    kExtAudioFileProperty_ClientDataFormat, kExtAudioFileProperty_FileDataFormat,
    kExtAudioFileProperty_FileLengthFrames,
};
use objc2_core_audio_types::{
    AudioBuffer, AudioBufferList, AudioStreamBasicDescription, kAudioFormatFlagIsFloat,
    kAudioFormatFlagIsPacked, kAudioFormatLinearPCM,
};
use objc2_core_foundation::CFURL;

use super::Resampler;

const BLOCK_FRAMES: u32 = 16_384;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioFileError {
    /// macOS cannot open the file or decode what it holds.
    Unreadable,
    /// The file opens and holds no sound.
    Empty,
}

/// A file that opened, not decoded yet.
pub struct AudioFile {
    file: OpenedFile,
    channels: u16,
    source_rate: f64,
    total_frames: u64,
}

pub struct AudioFileReader {
    audio: AudioFile,
    frames_read: u64,
    /// One decoded block, interleaved.
    block: Vec<f32>,
    /// `None` once the end was reached and its tail given out.
    resampler: Option<Resampler>,
}

struct OpenedFile(ExtAudioFileRef);

// SAFETY: the handle is owned, never shared, and AudioToolbox does not tie it
// to the thread that opened it.
unsafe impl Send for OpenedFile {}

impl Drop for OpenedFile {
    fn drop(&mut self) {
        // SAFETY: the handle comes from a successful open and is disposed once.
        unsafe { ExtAudioFileDispose(self.0) };
    }
}

impl OpenedFile {
    fn open(path: &Path) -> Result<Self, AudioFileError> {
        let url = CFURL::from_file_path(path).ok_or(AudioFileError::Unreadable)?;
        let mut file: ExtAudioFileRef = std::ptr::null_mut();
        // SAFETY: both arguments outlive the call.
        let status = unsafe { ExtAudioFileOpenURL(&url, NonNull::from(&mut file)) };
        if status != 0 || file.is_null() {
            return Err(AudioFileError::Unreadable);
        }
        Ok(Self(file))
    }

    /// `T` must be the type AudioToolbox documents for `property`.
    unsafe fn property<T: Copy>(
        &self,
        property: ExtAudioFilePropertyID,
        mut value: T,
    ) -> Result<T, AudioFileError> {
        let mut size = size_of::<T>() as u32;
        // SAFETY: `value` is `size` bytes of the type the caller vouches for.
        let status = unsafe {
            ExtAudioFileGetProperty(
                self.0,
                property,
                NonNull::from(&mut size),
                NonNull::from(&mut value).cast::<c_void>(),
            )
        };
        if status == 0 {
            Ok(value)
        } else {
            Err(AudioFileError::Unreadable)
        }
    }

    fn decode_to(&self, format: &mut AudioStreamBasicDescription) -> Result<(), AudioFileError> {
        // SAFETY: the client format is an AudioStreamBasicDescription.
        let status = unsafe {
            ExtAudioFileSetProperty(
                self.0,
                kExtAudioFileProperty_ClientDataFormat,
                size_of::<AudioStreamBasicDescription>() as u32,
                NonNull::from(format).cast::<c_void>(),
            )
        };
        if status == 0 {
            Ok(())
        } else {
            Err(AudioFileError::Unreadable)
        }
    }
}

impl AudioFile {
    pub fn open(path: &Path) -> Result<Self, AudioFileError> {
        let file = OpenedFile::open(path)?;
        // SAFETY: the types are the documented ones for these two properties.
        let (format, total_frames) = unsafe {
            (
                file.property(kExtAudioFileProperty_FileDataFormat, empty_format())?,
                file.property(kExtAudioFileProperty_FileLengthFrames, 0i64)?,
            )
        };
        let source_rate = format.mSampleRate;
        let channels = u16::try_from(format.mChannelsPerFrame)
            .ok()
            .filter(|channels| *channels > 0)
            .ok_or(AudioFileError::Unreadable)?;
        if !(1.0..=f64::from(u32::MAX)).contains(&source_rate) {
            return Err(AudioFileError::Unreadable);
        }
        let total_frames = u64::try_from(total_frames).unwrap_or(0);
        if total_frames == 0 {
            return Err(AudioFileError::Empty);
        }
        file.decode_to(&mut interleaved_floats(source_rate, channels))?;
        Ok(Self {
            file,
            channels,
            source_rate,
            total_frames,
        })
    }

    pub fn duration_seconds(&self) -> f64 {
        self.total_frames as f64 / self.source_rate
    }

    /// The audio comes out mono, at `rate`.
    pub fn decoded_at(self, rate: u32) -> AudioFileReader {
        AudioFileReader {
            frames_read: 0,
            block: vec![0.0; BLOCK_FRAMES as usize * usize::from(self.channels)],
            resampler: Some(Resampler::new(
                self.source_rate.round() as u32,
                self.channels,
                rate,
                1.0,
            )),
            audio: self,
        }
    }
}

impl AudioFileReader {
    /// Share of the file already read, from 0 to 1.
    pub fn progress(&self) -> f32 {
        (self.frames_read as f64 / self.audio.total_frames as f64).min(1.0) as f32
    }

    /// The next stretch of audio, `None` at the end of the file.
    pub fn next_block(&mut self) -> Result<Option<Vec<f32>>, AudioFileError> {
        let Some(resampler) = self.resampler.as_mut() else {
            return Ok(None);
        };
        let channels = usize::from(self.audio.channels);
        let mut frames = BLOCK_FRAMES;
        let mut buffers = AudioBufferList {
            mNumberBuffers: 1,
            mBuffers: [AudioBuffer {
                mNumberChannels: u32::from(self.audio.channels),
                mDataByteSize: size_of_val(self.block.as_slice()) as u32,
                mData: self.block.as_mut_ptr().cast::<c_void>(),
            }],
        };
        // SAFETY: `buffers` describes `block`, which holds `frames` frames of
        // the interleaved format set on the file.
        let status = unsafe {
            ExtAudioFileRead(
                self.audio.file.0,
                NonNull::from(&mut frames),
                NonNull::from(&mut buffers),
            )
        };
        if status != 0 {
            return Err(AudioFileError::Unreadable);
        }
        if frames == 0 {
            let tail = resampler.flush();
            self.resampler = None;
            return if self.frames_read == 0 {
                Err(AudioFileError::Empty)
            } else {
                Ok(Some(tail))
            };
        }
        self.frames_read += u64::from(frames);
        Ok(Some(
            resampler.process(&self.block[..frames as usize * channels]),
        ))
    }
}

fn empty_format() -> AudioStreamBasicDescription {
    AudioStreamBasicDescription {
        mSampleRate: 0.0,
        mFormatID: 0,
        mFormatFlags: 0,
        mBytesPerPacket: 0,
        mFramesPerPacket: 0,
        mBytesPerFrame: 0,
        mChannelsPerFrame: 0,
        mBitsPerChannel: 0,
        mReserved: 0,
    }
}

fn interleaved_floats(sample_rate: f64, channels: u16) -> AudioStreamBasicDescription {
    let bytes_per_sample = size_of::<f32>() as u32;
    let bytes_per_frame = u32::from(channels) * bytes_per_sample;
    AudioStreamBasicDescription {
        mSampleRate: sample_rate,
        mFormatID: kAudioFormatLinearPCM,
        mFormatFlags: kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked,
        mBytesPerPacket: bytes_per_frame,
        mFramesPerPacket: 1,
        mBytesPerFrame: bytes_per_frame,
        mChannelsPerFrame: u32::from(channels),
        mBitsPerChannel: bytes_per_sample * 8,
        mReserved: 0,
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{AudioFile, AudioFileError, BLOCK_FRAMES};

    const TONE_HZ: f64 = 440.0;
    const RATE: u32 = 16_000;

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/audio/sou-435")
            .join(name)
    }

    /// A tone on the last channel only.
    fn write_tone(path: &Path, rate: u32, channels: u16, seconds: f64) {
        let spec = hound::WavSpec {
            channels,
            sample_rate: rate,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(path, spec).unwrap();
        for frame in 0..(f64::from(rate) * seconds) as u32 {
            let turn = f64::from(frame) / f64::from(rate) * TONE_HZ * std::f64::consts::TAU;
            for channel in 0..channels {
                let level = if channel + 1 == channels {
                    8_000.0
                } else {
                    0.0
                };
                writer.write_sample((turn.sin() * level) as i16).unwrap();
            }
        }
        writer.finalize().unwrap();
    }

    fn decode(path: &Path) -> Result<Vec<f32>, AudioFileError> {
        let mut reader = AudioFile::open(path)?.decoded_at(RATE);
        let mut samples = Vec::new();
        while let Some(block) = reader.next_block()? {
            samples.extend(block);
        }
        assert_eq!(reader.progress(), 1.0);
        Ok(samples)
    }

    fn assert_is_the_tone(name: &str, samples: &[f32], seconds: f64) {
        let heard = samples.len() as f64 / f64::from(RATE);
        assert!((heard - seconds).abs() < 0.1, "{name}: {heard} s");
        // Away from the edges, where the codecs fade.
        let middle = &samples[samples.len() / 4..samples.len() * 3 / 4];
        let level = middle.iter().fold(0.0f32, |peak, s| peak.max(s.abs()));
        assert!(level > 0.03, "{name}: level {level}");
        let rises = middle.windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0);
        let pitch = rises.count() as f64 / (middle.len() as f64 / f64::from(RATE));
        assert!((pitch - TONE_HZ).abs() < 15.0, "{name}: {pitch} Hz");
    }

    #[test]
    fn mp3_and_m4a_files_are_heard_even_on_one_side_only() {
        for name in [
            "tone-mono.mp3",
            "tone-right.mp3",
            "tone-mono.m4a",
            "tone-right.m4a",
        ] {
            assert_is_the_tone(name, &decode(&fixture(name)).unwrap(), 0.5);
        }
    }

    #[test]
    fn wav_files_of_any_rate_are_heard_even_on_one_side_only() {
        let dir = tempfile::tempdir().unwrap();
        for (rate, channels) in [(8_000, 1), (16_000, 1), (44_100, 2), (48_000, 2)] {
            let name = format!("{rate}-{channels}.wav");
            let path = dir.path().join(&name);
            write_tone(&path, rate, channels, 1.0);
            assert_eq!(AudioFile::open(&path).unwrap().duration_seconds(), 1.0);
            assert_is_the_tone(&name, &decode(&path).unwrap(), 1.0);
        }
    }

    #[test]
    fn a_long_file_is_decoded_a_little_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("long.wav");
        write_tone(&path, RATE, 1, 300.0);
        let mut reader = AudioFile::open(&path).unwrap().decoded_at(RATE);
        let mut blocks = 0;
        let mut progress = 0.0;
        while let Some(block) = reader.next_block().unwrap() {
            assert!(block.len() <= BLOCK_FRAMES as usize);
            assert!(reader.progress() >= progress);
            progress = reader.progress();
            blocks += 1;
        }
        assert!(blocks > 200, "{blocks} blocks");
    }

    #[test]
    fn reading_leaves_the_file_and_its_folder_as_they_were() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.m4a");
        std::fs::copy(fixture("tone-mono.m4a"), &path).unwrap();
        let mut permissions = std::fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&path, permissions).unwrap();
        let before = (
            std::fs::read(&path).unwrap(),
            std::fs::metadata(&path).unwrap().modified().unwrap(),
        );

        decode(&path).unwrap();

        let after = (
            std::fs::read(&path).unwrap(),
            std::fs::metadata(&path).unwrap().modified().unwrap(),
        );
        assert_eq!(before, after);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn what_is_not_audio_is_unreadable_and_a_file_without_sound_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let open = |name: &str| AudioFile::open(&dir.path().join(name)).err();

        assert_eq!(open("missing.wav"), Some(AudioFileError::Unreadable));
        std::fs::write(dir.path().join("text.mp3"), "not a sound").unwrap();
        assert_eq!(open("text.mp3"), Some(AudioFileError::Unreadable));
        std::fs::write(dir.path().join("nothing.m4a"), "").unwrap();
        assert_eq!(open("nothing.m4a"), Some(AudioFileError::Unreadable));
        write_tone(&dir.path().join("silent.wav"), RATE, 1, 0.0);
        assert_eq!(open("silent.wav"), Some(AudioFileError::Empty));
    }

    #[test]
    fn a_damaged_file_never_passes_for_a_whole_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cut.m4a");
        let whole = std::fs::read(fixture("tone-mono.m4a")).unwrap();
        std::fs::write(&path, &whole[..whole.len() / 2]).unwrap();
        assert_eq!(decode(&path), Err(AudioFileError::Unreadable));
    }
}
