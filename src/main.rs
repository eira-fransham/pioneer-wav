use std::{
    cell::RefCell,
    fs::{self, File},
    io::{self, BufWriter},
    path::{Path, PathBuf},
    sync::{Once, mpsc},
};

use chromaprint::Fingerprinter;
use clap::Parser;
use hound::{FmtKind, SampleFormat, WavSpec, WavSpecEx, WavWriter};
use indicatif::{MultiProgress, ProgressBar, ProgressFinish, ProgressStyle};
use lofty::{
    config::WriteOptions,
    file::{AudioFile, FileType, TaggedFile, TaggedFileExt},
    picture::PictureType,
    tag::{Accessor, ItemKey, ItemValue, Tag, TagItem, TagSupport, TagType},
};
use rayon::iter::{ParallelIterator, walk_tree};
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
};
use tempfile::NamedTempFile;

use crate::resampler::Resampler;

mod resampler;

#[derive(Parser)]
struct Args {
    input: PathBuf,
    output: PathBuf,
    #[arg(short, long, requires = "recursive")]
    deduplicate: bool,
    #[arg(short, long)]
    recursive: bool,
}

struct Converter {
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

/// Sample rates supported by XDJ700, used as a lowest common denominator
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
enum SampleRate {
    Rate44100 = 44100,
    Rate48000 = 48000,
}

impl From<u32> for SampleRate {
    fn from(rate: u32) -> Self {
        match rate {
            ..=44100 => Self::Rate44100,
            _ => Self::Rate48000,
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
    fn convert_one(
        &self,
        input: &Path,
        output: &Path,
        progress: &ProgressBar,
    ) -> anyhow::Result<Option<&'static str>> {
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

        if let Some(duration) = default_audio_track.duration {
            progress.set_length(duration.get());
        } else {
            progress.set_style(ProgressStyle::default_spinner());
        }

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

        progress.inc(first_packet.dur.get());
        let decoded = decoder.decode(&first_packet)?;

        let packet_spec = decoded.spec();

        let (sample_rate, mut resampler) = try_resampler::<i24>(&packet_spec, decoded.frames());

        let output_spec = WavSpecEx {
            // Pioneer CDJs and XDJs will refuse to read a wav marked with `FmtKind::Extensible` even
            // though they can read 24-bit files just fine.
            fmt_kind: FmtKind::PcmWaveFormat,
            ..WavSpec {
                channels: packet_spec.channels().count().try_into()?,
                sample_rate: sample_rate as u32,
                bits_per_sample: 24,
                sample_format: SampleFormat::Int,
            }
            .into()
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

            for sample in data {
                writer.write_sample(sample.inner())?;
            }

            Ok::<(), anyhow::Error>(())
        })?;

        while let Some(packet) = reader.next_packet()? {
            progress.inc(packet.dur.get());
            let decoded = decoder.decode(&packet)?;

            OUT_BUF.with_borrow_mut(|buf| {
                let data = if let Some(resampler) = resampler.as_mut() {
                    resampler.resample(decoded, buf)
                } else {
                    decoded.copy_to_vec_interleaved(buf);
                    buf
                };

                for sample in data {
                    writer.write_sample(sample.inner())?;
                }

                Ok::<(), anyhow::Error>(())
            })?;
        }

        if let Some(mut resampler) = resampler {
            OUT_BUF.with_borrow_mut(|buf| {
                let data = resampler.flush(buf);
                for sample in data {
                    writer.write_sample(sample.inner())?;
                }

                Ok::<(), anyhow::Error>(())
            })?;
        }

        writer.finalize()?;

        let warning = if let Some(mut tagged_file) = tagged_file {
            static ARTIST_KEYS: &[ItemKey] = &[ItemKey::TrackArtist, ItemKey::AlbumArtist];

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
                for tags in file.primary_tag().into_iter().chain(file.tags()) {
                    if extract_tag(tags, &ARTIST_KEYS).is_some()
                        && extract_tag(tags, &[ItemKey::AlbumTitle]).is_some()
                    {
                        return Some(tags.tag_type());
                    }
                }
                None
            }

            let primary_tag_type = usable_tag_type(&tagged_file);

            let mut new_converted_riff = None;
            let mut new_converted_id3v2 = None;
            if let Some(primary_tag_type) = primary_tag_type
                && FileType::Wav.tag_support(primary_tag_type) != TagSupport::ReadWrite
                && let Some(primary) = tagged_file.tag(primary_tag_type).cloned()
            {
                for (new_converted, tag_type) in [
                    (&mut new_converted_riff, TagType::RiffInfo),
                    (&mut new_converted_id3v2, TagType::Id3v2),
                ] {
                    let converted = if let Some(out_tag) = tagged_file.tag_mut(tag_type) {
                        out_tag
                    } else {
                        new_converted.insert(Tag::new(tag_type))
                    };

                    if let Some((title, _)) = extract_tag(&primary, &[ItemKey::TrackTitle]) {
                        converted.set_title(title.trim().into());
                    }
                    if let Some((artist, _)) = extract_tag(&primary, &ARTIST_KEYS) {
                        converted.set_artist(artist.trim().into());
                    }
                    if let Some((album, _)) = extract_tag(&primary, &[ItemKey::AlbumTitle]) {
                        converted.set_album(album.trim().into());
                    }
                    if let Some((genre, _)) = extract_tag(&primary, &[ItemKey::Genre]) {
                        converted.set_genre(genre.trim().into());
                    }
                    if let Some((bpm, _)) =
                        extract_tag(&primary, &[ItemKey::Bpm, ItemKey::IntegerBpm])
                    {
                        converted.push(TagItem::new(
                            ItemKey::Bpm,
                            ItemValue::Text(bpm.trim().into()),
                        ));
                    }

                    if let Some(cover) = primary.get_picture_type(PictureType::CoverFront) {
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
            Some("Could not read input metadata")
        };

        temp_out.persist(output)?;

        progress.finish();

        Ok(warning)
    }
}

const OUTPUT_EXTENSION: &str = "wav";

fn output_name(input: &Path, output_folder: &Path) -> PathBuf {
    assert!(input.is_relative());

    let mut output = output_folder.join(input);
    output.set_extension(OUTPUT_EXTENSION);
    output
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();

    let converter = Converter::default();

    let progress_style = ProgressStyle::default_bar()
        .template("{msg:120!} {bar:40.cyan/blue} ({elapsed}/{duration})")
        .unwrap();
    let err_style = ProgressStyle::default_bar()
        .template("{msg:120!} {prefix:50.red}")
        .unwrap();
    let warning_style = ProgressStyle::default_bar()
        .template("{msg:120!} {prefix:50.yellow}")
        .unwrap();

    rayon::ThreadPoolBuilder::new()
        .num_threads(num_cpus::get())
        .build_global()?;

    if args.recursive {
        let (failed_paths_sender, failed_paths) = mpsc::channel();

        let progress = MultiProgress::new();

        let walk = walk_tree(Err(args.input.clone()), |dir| {
            let dir = match dir {
                Ok(_file) => return vec![],
                Err(dir) => dir,
            };

            fs::read_dir(dir)
                .ok()
                .into_iter()
                .flatten()
                .filter_map(|entry| entry.ok())
                .map(|entry| {
                    let is_dir = entry
                        .metadata()
                        .map(|meta| meta.is_dir())
                        .unwrap_or_default();
                    let path = dir.join(entry.path());

                    if is_dir { Err(path) } else { Ok(path) }
                })
                .collect::<Vec<_>>()
        });

        walk.try_for_each(|input| -> anyhow::Result<()> {
            let Ok(input) = input else {
                return Ok(());
            };

            if input
                .extension()
                .and_then(|ext| ext.to_str())
                .is_none_or(|ext| !lofty::file::EXTENSIONS.contains(&ext))
            {
                return Ok(());
            }

            let input_file_name = input.strip_prefix(&args.input)?;
            let output = output_name(&input_file_name, &args.output);

            if let Some(parent) = output.parent() {
                fs::create_dir_all(parent)?;
            }

            let input_base_name = input
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or("{unknown}".into());
            let progress = progress.add(
                ProgressBar::no_length()
                    .with_style(progress_style.clone())
                    .with_finish(ProgressFinish::AndLeave)
                    .with_message(input_base_name.clone()),
            );

            let result = converter.convert_one(&input, &output, &progress);

            match result {
                Ok(None) => progress.finish(),
                Ok(Some(warning)) => {
                    progress.set_style(warning_style.clone());
                    progress.set_prefix(warning.to_string());
                    progress.finish();
                }
                Err(e) => {
                    let _ = failed_paths_sender.send((input_file_name.to_owned(), e.to_string()));
                    progress.set_style(err_style.clone());
                    progress.set_prefix(e.to_string());
                    progress.finish();
                }
            }

            Ok(())
        })?;

        let failed_once = Once::new();
        while let Ok((failed_path, err)) = failed_paths.try_recv() {
            if failed_path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_none_or(|ext| !lofty::file::EXTENSIONS.contains(&ext))
            {
                continue;
            }

            failed_once.call_once(|| eprintln!("Failed for:"));

            let failed_path = failed_path.to_string_lossy();
            eprintln!("{failed_path}");
            eprintln!("\t{err}");
        }
    } else {
        let progress = ProgressBar::no_length()
            .with_style(progress_style.clone())
            .with_finish(ProgressFinish::AndLeave);
        converter.convert_one(&args.input, &args.output, &progress)?;
        progress.finish();
    }

    Ok(())
}
