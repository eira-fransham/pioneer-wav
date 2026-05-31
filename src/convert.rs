use std::{
    borrow::Cow,
    cell::RefCell,
    fs::File,
    io::{self, BufWriter},
    path::Path,
};

use hound::{FmtKind, SampleFormat, WavSpec, WavSpecEx, WavWriter};
use indicatif::ProgressBar;
use lofty::{
    config::WriteOptions,
    file::{AudioFile as _, FileType, TaggedFile, TaggedFileExt as _},
    picture::PictureType,
    tag::{ItemKey, ItemValue, Tag, TagItem, TagType},
};
use symphonia::core::{
    audio::{
        AudioSpec,
        conv::{FromSample, IntoSample},
        sample::{Sample, i24},
    },
    formats::{
        TrackType,
        probe::{Hint, Probe},
    },
    io::MediaSourceStream,
    units::Timestamp,
};
use tempfile::NamedTempFile;

use crate::{SampleRate, dedup::Fingerprinter, resampler::Resampler};

pub struct Converter {
    hint: Hint,
    probe: &'static Probe,
}

impl Default for Converter {
    fn default() -> Self {
        Self {
            hint: Hint::new(),
            probe: symphonia::default::get_probe(),
        }
    }
}

fn try_resampler<T>(spec: &AudioSpec, chunk_size: usize) -> (SampleRate, Option<Resampler<T>>)
where
    T: Sample + FromSample<f32> + IntoSample<f32>,
{
    let standard_rate = SampleRate::from(spec.rate());
    let resampler = if spec.rate() == standard_rate as u32 {
        None
    } else {
        Some(Resampler::<T>::new(spec, standard_rate as _, chunk_size))
    };

    (standard_rate, resampler)
}

impl Converter {
    pub fn convert_one(
        &self,
        input: &Path,
        output: &Path,
        progress: &ProgressBar,
        mut fingerprinter: Option<Fingerprinter<'_>>,
    ) -> anyhow::Result<Option<Cow<'static, str>>> {
        thread_local! {
            static OUT_BUF: RefCell<Vec<i24>> = RefCell::new(Vec::new());
        }

        let file = File::open(input)?;
        let tagged_file = lofty::probe::read_from(&mut file.try_clone().unwrap()).ok();

        let mss = MediaSourceStream::new(Box::new(file), Default::default());
        let mut reader =
            self.probe
                .probe(&self.hint, mss, Default::default(), Default::default())?;

        let default_audio_track = reader
            .default_track(TrackType::Audio)
            .ok_or_else(|| io::Error::from(io::ErrorKind::Unsupported))?;

        let inc_progress_only = |amt| progress.inc(amt);
        let inc_progress_and_len = |amt| {
            progress.inc(amt);
            progress.inc_length(amt);
        };
        let inc: &dyn Fn(u64) = if let Some(duration) = default_audio_track.duration {
            progress.set_length(duration.get());

            if let Some(timebase) = default_audio_track.time_base
                && let Ok(timestamp) = duration.get().try_into().map(|ts| Timestamp::new(ts))
                && let Some(time) = timebase.calc_time(timestamp)
                && time.as_secs() < 8
            {
                // Fingerprinting doesn't work on really short samples, so we just accept that we may duplicate.
                fingerprinter = None;
            }

            &inc_progress_only
        } else {
            &inc_progress_and_len
        };

        let audio_codec_params = default_audio_track
            .codec_params
            .as_ref()
            .and_then(|params| params.audio())
            .ok_or_else(|| io::Error::from(io::ErrorKind::Unsupported))?;

        let mut decoder = symphonia::default::get_codecs()
            .make_audio_decoder(audio_codec_params, &Default::default())?;

        let Some(first_packet) = reader.next_packet()? else {
            anyhow::bail!("Audio file contains no packets!");
        };

        inc(first_packet.dur.get());
        let decoded = decoder.decode(&first_packet)?;

        let packet_spec = decoded.spec();

        if let Some(fprint) = &mut fingerprinter {
            fprint.start(packet_spec)?;
        }

        let (sample_rate, mut resampler) = try_resampler::<i24>(&packet_spec, decoded.frames());

        let output_spec = WavSpecEx {
            // Pioneer CDJs and XDJs will refuse to read a wav marked with `FmtKind::Extensible` even
            // though they can read 24-bit files just fine.
            fmt_kind: FmtKind::PcmWaveFormat,
            ..WavSpecEx::from(WavSpec {
                channels: packet_spec.channels().count().try_into()?,
                sample_rate: sample_rate as u32,
                bits_per_sample: 24,
                sample_format: SampleFormat::Int,
            })
        };

        let mut temp_out = NamedTempFile::new()?;

        let mut writer =
            WavWriter::new_with_spec_ex(BufWriter::new(temp_out.as_file_mut()), output_spec)?;

        OUT_BUF.with_borrow_mut(|buf| {
            let data = if let Some(resampler) = resampler.as_mut() {
                resampler.resample(decoded, buf)
            } else {
                decoded.copy_to_vec_interleaved(buf);
                buf
            };

            if let Some(fingerprinter) = &mut fingerprinter {
                // TODO: This failing should be a warning
                fingerprinter.feed_samples(data)?;
            }

            for sample in data {
                writer.write_sample(sample.inner())?;
            }

            Ok::<(), anyhow::Error>(())
        })?;

        while let Some(packet) = reader.next_packet()? {
            inc(packet.dur.get());
            let decoded = decoder.decode(&packet)?;

            OUT_BUF.with_borrow_mut(|buf| {
                let data = if let Some(resampler) = resampler.as_mut() {
                    resampler.resample(decoded, buf)
                } else {
                    decoded.copy_to_vec_interleaved(buf);
                    buf
                };

                if let Some(fingerprinter) = &mut fingerprinter {
                    // TODO: This failing should be a warning
                    fingerprinter.feed_samples(data)?;
                }

                for sample in data {
                    writer.write_sample(sample.inner())?;
                }

                Ok::<(), anyhow::Error>(())
            })?;
        }

        if let Some(mut resampler) = resampler {
            OUT_BUF.with_borrow_mut(|buf| {
                let data = resampler.flush(buf);

                if let Some(fingerprinter) = &mut fingerprinter {
                    // TODO: This failing should be a warning
                    fingerprinter.feed_samples(data)?;
                }

                for sample in data {
                    writer.write_sample(sample.inner())?;
                }

                Ok::<(), anyhow::Error>(())
            })?;
        }

        writer.finalize()?;

        let mut warning = if let Some(mut tagged_file) = tagged_file {
            const KEYSETS: &[&[ItemKey]] = &[
                &[ItemKey::TrackTitle],
                &[ItemKey::TrackArtist, ItemKey::AlbumArtist],
                &[ItemKey::AlbumTitle],
                &[ItemKey::Genre],
                &[ItemKey::Bpm, ItemKey::IntegerBpm],
            ];

            fn extract_tag<'a>(
                tags: &'a Tag,
                keys: &'a [ItemKey],
            ) -> Option<(&'a str, &'a ItemKey)> {
                for key in keys {
                    if let Some(value) = tags.get_string(*key) {
                        return Some((value, key));
                    }
                }
                None
            }

            // Return the first file tag type that already has artist and album set
            fn usable_tag_type(file: &TaggedFile) -> Option<TagType> {
                file.primary_tag()
                    .into_iter()
                    .chain(file.tags())
                    .find(|tags| {
                        KEYSETS
                            .iter()
                            .any(|keyset| extract_tag(tags, keyset).is_some())
                    })
                    .map(|tags| tags.tag_type())
            }

            let primary_tag_type = usable_tag_type(&tagged_file);

            // Do some conversion, mostly this is to add RIFF metadata
            let mut new_converted_riff = None;
            let mut new_converted_id3v2 = None;
            if let Some(primary_tag_type) = primary_tag_type
                && let Some(primary) = tagged_file.tag(primary_tag_type).cloned()
            {
                for (new_converted, tag_type) in [
                    (&mut new_converted_riff, TagType::RiffInfo),
                    (&mut new_converted_id3v2, TagType::Id3v2),
                ] {
                    if tag_type == primary_tag_type {
                        continue;
                    }

                    let converted = if let Some(out_tag) = tagged_file.tag_mut(tag_type) {
                        out_tag
                    } else {
                        new_converted.insert(Tag::new(tag_type))
                    };

                    for keyset in KEYSETS {
                        if extract_tag(converted, keyset).is_none()
                            && let Some((value, key)) = extract_tag(&primary, keyset)
                        {
                            converted
                                .push(TagItem::new(*key, ItemValue::Text(value.trim().into())));
                        }
                    }

                    if converted
                        .get_picture_type(PictureType::CoverFront)
                        .is_none()
                        && let Some(cover) = primary.get_picture_type(PictureType::CoverFront)
                    {
                        converted.push_picture(cover.clone());
                    }
                }
            }

            tagged_file.change_file_type(FileType::Wav);

            for new_converted in [new_converted_riff, new_converted_id3v2] {
                if let Some(converted) = new_converted {
                    tagged_file.insert_tag(converted);
                }
            }

            tagged_file.save_to(temp_out.as_file_mut(), WriteOptions::new())?;

            None
        } else {
            Some("Could not read input metadata".into())
        };

        if let Some(fprint) = fingerprinter
            && let Some(existing) = fprint.finish()?
        {
            let existing = existing.display();
            warning = Some(format!("File already exists at {existing}").into());
        } else {
            temp_out.persist(output)?;
        };

        progress.finish();

        Ok(warning)
    }
}
