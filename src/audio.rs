//! Prepare a short clip before logging in, so bad input never joins a call.
use discordrs::VoiceOpusFrame;
use hound::{SampleFormat, WavReader, WavSpec};
use opus2::{Application, Bitrate, Channels, Encoder};
use std::{io::Read, path::Path};

use crate::Result;

const FORMAT: WavSpec = WavSpec {
    channels: 2,
    sample_rate: 48_000,
    bits_per_sample: 16,
    sample_format: SampleFormat::Int,
};
const SAMPLES_PER_FRAME: usize = 960 * 2; // 20 ms per channel, interleaved stereo

pub fn load(path: &Path) -> Result<Vec<VoiceOpusFrame>> {
    encode(WavReader::open(path)?)
}

fn encode<R: Read>(mut wav: WavReader<R>) -> Result<Vec<VoiceOpusFrame>> {
    if wav.spec() != FORMAT {
        return Err("expected 48 kHz stereo, signed 16-bit PCM WAV".into());
    }
    if wav.duration() == 0 || wav.duration() > 10 * FORMAT.sample_rate {
        return Err("use a non-empty test clip of at most 10 seconds".into());
    }

    let mut encoder = Encoder::new(FORMAT.sample_rate, Channels::Stereo, Application::Audio)?;
    encoder.set_bitrate(Bitrate::Bits(64_000))?;
    let mut frames = Vec::new();
    let samples = wav
        .samples::<i16>()
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for chunk in samples.chunks(SAMPLES_PER_FRAME) {
        // Pad the final frame if the file ends between 20 ms boundaries.
        let mut stereo = [0; SAMPLES_PER_FRAME];
        stereo[..chunk.len()].copy_from_slice(chunk);
        let bytes = encoder.encode_vec(&stereo, 1_000)?;
        frames.push(VoiceOpusFrame::new(bytes));
    }
    Ok(frames)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hound::WavWriter;
    use opus2::Decoder;
    use std::{io::Cursor, time::Duration};

    fn clip(spec: WavSpec, samples: usize) -> Result<Vec<VoiceOpusFrame>> {
        let mut buf = Cursor::new(Vec::new());
        let mut writer = WavWriter::new(&mut buf, spec)?;
        for i in 0..samples {
            let value: i16 = if (i / 96) % 2 == 0 { 2000 } else { -2000 };
            writer.write_sample(value)?;
        }
        writer.finalize()?;
        buf.set_position(0);
        encode(WavReader::new(buf)?)
    }

    #[test]
    fn encodes_stereo_audio_and_pads_only_the_last_frame() -> Result<()> {
        let frames = clip(FORMAT, 3 * SAMPLES_PER_FRAME + 2)?;
        assert_eq!(frames.len(), 4);
        let mut decoder = Decoder::new(FORMAT.sample_rate, Channels::Stereo)?;
        let mut peak = 0;
        for frame in frames {
            assert_eq!(frame.duration, Duration::from_millis(20));
            let mut pcm = [0; SAMPLES_PER_FRAME];
            let count = decoder.decode(&frame.bytes, &mut pcm, false)?;
            assert_eq!(count, 960);
            peak = peak.max(pcm.iter().map(|s| s.unsigned_abs()).max().unwrap());
        }
        assert!(peak > 100);
        Ok(())
    }

    #[test]
    fn rejects_empty_mono_and_wrong_rate() {
        let mono = WavSpec {
            channels: 1,
            ..FORMAT
        };
        let low_rate = WavSpec {
            sample_rate: 44_100,
            ..FORMAT
        };
        assert!(clip(FORMAT, 0).is_err());
        assert!(clip(mono, 960).is_err());
        assert!(clip(low_rate, 960).is_err());
    }
}
