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

/// Bounds on what a header may announce, since a block is reserved for it. No
/// recording comes near them.
const MAX_CHANNELS: u16 = 64;
const SOURCE_RATES: std::ops::RangeInclusive<f64> = 1_000.0..=768_000.0;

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
    /// Compressed files only announce an estimate.
    length_is_exact: bool,
}

pub struct AudioFileReader {
    audio: AudioFile,
    rate: u32,
    frames_read: u64,
    samples_given: u64,
    /// Samples to drop from the start, which the resampler adds.
    lead: usize,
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
            .filter(|channels| (1..=MAX_CHANNELS).contains(channels))
            .ok_or(AudioFileError::Unreadable)?;
        if !SOURCE_RATES.contains(&source_rate) {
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
            length_is_exact: format.mFormatID == kAudioFormatLinearPCM,
        })
    }

    pub fn duration_seconds(&self) -> f64 {
        self.total_frames as f64 / self.source_rate
    }

    /// The audio comes out mono, at `rate`.
    pub fn decoded_at(self, rate: u32) -> AudioFileReader {
        let source_rate = self.source_rate.round() as u32;
        let resampler = Resampler::new(source_rate, self.channels, rate, 1.0);
        AudioFileReader {
            rate,
            frames_read: 0,
            samples_given: 0,
            lead: resampler.delay(),
            block: vec![0.0; BLOCK_FRAMES as usize * usize::from(self.channels)],
            resampler: Some(resampler),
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
        if frames > 0 {
            self.frames_read += u64::from(frames);
            let samples = resampler.process(&self.block[..frames as usize * channels]);
            return Ok(Some(self.after_the_lead(samples)));
        }
        let tail = resampler.drain();
        self.resampler = None;
        if self.frames_read == 0 {
            return Err(AudioFileError::Empty);
        }
        if self.audio.length_is_exact && self.frames_read < self.audio.total_frames {
            return Err(AudioFileError::Unreadable);
        }
        let whole = self.frames_read as f64 * f64::from(self.rate) / self.audio.source_rate;
        let missing = (whole.ceil() as u64).saturating_sub(self.samples_given);
        let mut tail = self.after_the_lead(tail);
        tail.truncate(usize::try_from(missing).unwrap_or(usize::MAX));
        Ok(Some(tail))
    }

    fn after_the_lead(&mut self, mut samples: Vec<f32>) -> Vec<f32> {
        let dropped = self.lead.min(samples.len());
        samples.drain(..dropped);
        self.lead -= dropped;
        self.samples_given += samples.len() as u64;
        samples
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

    use rubato::{FftFixedInOut, Resampler as _};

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

    fn write_samples(path: &Path, rate: u32, samples: &[f32]) {
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: rate,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let mut writer = hound::WavWriter::create(path, spec).unwrap();
        for sample in samples {
            writer.write_sample(*sample).unwrap();
        }
        writer.finalize().unwrap();
    }

    /// The header of a 16-bit WAV that announces `channels` at `rate`, and
    /// four frames of silence.
    fn write_header(path: &Path, rate: u32, channels: u16) {
        let frame = u32::from(channels) * 2;
        let data = frame * 4;
        let mut wav = Vec::new();
        wav.extend(b"RIFF");
        wav.extend((36 + data).to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16u32.to_le_bytes());
        wav.extend(1u16.to_le_bytes());
        wav.extend(channels.to_le_bytes());
        wav.extend(rate.to_le_bytes());
        wav.extend(rate.saturating_mul(frame).to_le_bytes());
        wav.extend((frame as u16).to_le_bytes());
        wav.extend(16u16.to_le_bytes());
        wav.extend(b"data");
        wav.extend(data.to_le_bytes());
        wav.resize(wav.len() + data as usize, 0);
        std::fs::write(path, wav).unwrap();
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
    fn a_click_on_the_first_or_the_last_sample_is_heard_where_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("click.wav");
        for rate in [8_000, 11_025, 16_000, 44_100, 48_000] {
            let chunk = if rate == RATE {
                1_024
            } else {
                FftFixedInOut::<f32>::new(rate as usize, RATE as usize, 1_024, 1)
                    .unwrap()
                    .input_frames_next()
            };
            for frames in [
                chunk * 8,
                chunk * 8 + 1,
                chunk * 8 + chunk / 2,
                chunk * 9 - 1,
                100,
            ] {
                let expected = frames as f64 * f64::from(RATE) / f64::from(rate);
                for at_end in [false, true] {
                    let mut samples = vec![0.0f32; frames];
                    samples[if at_end { frames - 1 } else { 0 }] = 1.0;
                    write_samples(&path, rate, &samples);

                    let heard = decode(&path).unwrap();

                    let case = format!("{rate} Hz, {frames} frames, at the end: {at_end}");
                    assert_eq!(heard.len(), expected.ceil() as usize, "{case}");
                    let loudest = (0..heard.len())
                        .max_by(|a, b| heard[*a].abs().total_cmp(&heard[*b].abs()))
                        .unwrap();
                    let place = if at_end { heard.len() - 1 } else { 0 };
                    assert!(loudest.abs_diff(place) <= 2, "{case}: heard at {loudest}");
                    let level = heard[loudest].abs();
                    assert!(level > 0.1, "{case}: level {level}");
                }
            }
        }
    }

    #[test]
    fn a_wav_cut_short_while_it_is_read_never_passes_for_a_whole_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cut.wav");
        for rate in [RATE, 48_000] {
            write_tone(&path, rate, 1, 60.0);
            let mut reader = AudioFile::open(&path).unwrap().decoded_at(RATE);
            assert!(reader.next_block().unwrap().is_some());
            let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            file.set_len(44 + u64::from(BLOCK_FRAMES) * 2).unwrap();
            let end = loop {
                match reader.next_block() {
                    Ok(Some(_)) => {}
                    end @ (Ok(None) | Err(_)) => break end,
                }
            };
            assert_eq!(end, Err(AudioFileError::Unreadable), "{rate} Hz");
        }
    }

    #[test]
    fn a_header_out_of_bounds_is_refused_before_anything_is_reserved_for_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("header.wav");
        for (rate, channels) in [
            (1, 1),
            (999, 1),
            (16_000, u16::MAX),
            (16_000, 65),
            (4_000_000_000, 1),
        ] {
            write_header(&path, rate, channels);
            let opened = AudioFile::open(&path).err();
            assert_eq!(
                opened,
                Some(AudioFileError::Unreadable),
                "{rate} Hz, {channels} channels"
            );
        }
        for (rate, channels) in [(8_000, 1), (11_025, 2), (192_000, 8), (48_000, 32)] {
            write_header(&path, rate, channels);
            let opened = AudioFile::open(&path).err();
            assert_eq!(opened, None, "{rate} Hz, {channels} channels");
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
