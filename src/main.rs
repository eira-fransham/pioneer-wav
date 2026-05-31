use std::{
    borrow::Cow,
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    sync::{Once, mpsc},
};

use clap::Parser;
use indicatif::{MultiProgress, ProgressBar, ProgressFinish, ProgressStyle};
use rayon::iter::{ParallelIterator, walk_tree};

use crate::{convert::Converter, dedup::Deduplicator};

mod convert;
mod dedup;
mod resampler;

/// Convert one or more files to wav, keeping metadata and audio compatibility with Pioneer CDJs/XDJs
///
/// Default conversion to wav with almost all software will use the `WAVE_FORMAT_EXTENSIBLE` tag for 24-bit
/// .wav, which CDJs refuse to load. This program will use `WAVE_FORMAT_PCM` instead, which supports 24-bit
/// but is missing out on some other features. In particular, CDJs will ignore ID3v2 tags for .wav files,
/// even though they can read them on other formats. This program will duplicate the ID3v2 tags to the RIFF
/// section, allowing the files to contain both. Applications that can read ID3v2 will show the full metadata,
/// including things like album art, but CDJs will still have enough information to read the track, album and
/// artist.
#[derive(Parser)]
struct Args {
    /// Input file or folder
    input: PathBuf,
    /// Output file or folder
    output: PathBuf,
    /// (Requires `--recursive`) Use AcoustID audio fingerprinting to deduplicate files
    ///
    /// Short files (< 8 seconds) cannot be reliably fingerprinted, and so are ignored
    #[arg(long, requires = "recursive")]
    deduplicate: bool,
    /// (Requires `--deduplicate`) Ignore some files for the purposes of audio fingerprinting
    #[arg(short, long, requires = "deduplicate")]
    ignore_duplicates: Vec<PathBuf>,
    /// Descend into the input folder, and write the results to the output folder (keeping directory structure)
    #[arg(short, long)]
    recursive: bool,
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
        .template("{bar:11.cyan/blue}{elapsed:>4}/{duration:<4}{wide_msg}")
        .unwrap();
    let err_style = ProgressStyle::default_bar()
        // Kinda hacky, but 19 means that the "file already exists" warning will not show the "at ..." part,
        // while still letting the bar look good.
        .template("{prefix:!19.red} {wide_msg}")
        .unwrap();
    let warning_style = ProgressStyle::default_bar()
        .template("{prefix:!19.yellow} {wide_msg}")
        .unwrap();

    rayon::ThreadPoolBuilder::new()
        .num_threads(num_cpus::get())
        .build_global()?;

    if args.recursive {
        let deduplicator = if args.deduplicate {
            Some(Deduplicator::default())
        } else {
            None
        };

        let input_path = fs::canonicalize(&args.input).unwrap_or(args.input);

        let ignore_duplicates = args
            .ignore_duplicates
            .iter()
            .filter_map(|ignored_path| {
                let path = ignored_path
                    .canonicalize()
                    .map(Cow::Owned)
                    .unwrap_or(Cow::Borrowed(&**ignored_path));

                if !fs::exists(&path).unwrap_or_default() {
                    eprintln!(
                        "Specified to ignore {}, but it does not exist",
                        ignored_path.display()
                    );

                    return None;
                }

                let relative_path = match path {
                    Cow::Borrowed(path) => path.strip_prefix(&input_path).map(Cow::Borrowed),
                    Cow::Owned(path) => path
                        .strip_prefix(&input_path)
                        .map(|path| Cow::Owned(path.to_path_buf())),
                };

                relative_path
                    .inspect_err(|_| {
                        eprintln!(
                            "Specified to ignore {}, but it is not in the input folder",
                            ignored_path.display()
                        );
                    })
                    .ok()
            })
            .collect::<HashSet<_>>();

        let (failed_paths_sender, failed_paths) = mpsc::channel();
        let (warning_paths_sender, warning_paths) = mpsc::channel();

        let progress = MultiProgress::new();

        let walk = walk_tree(Err(input_path.clone()), |dir| {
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

            let input_file_name = input.strip_prefix(&input_path)?;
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

            let fingerprinter = deduplicator
                .as_ref()
                .filter(|_| !ignore_duplicates.contains(input_file_name))
                .map(|dedup| dedup.fingerprinter(input_file_name));
            let result = converter.convert_one(&input, &output, &progress, fingerprinter);

            match result {
                Ok(None) => progress.finish(),
                Ok(Some(warning)) => {
                    let _ = warning_paths_sender
                        .send((input_file_name.to_owned(), warning.to_string()));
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

        let warnings_once = Once::new();
        while let Ok((failed_path, err)) = warning_paths.try_recv() {
            if failed_path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_none_or(|ext| !lofty::file::EXTENSIONS.contains(&ext))
            {
                continue;
            }

            warnings_once.call_once(|| eprintln!("\nWarnings:"));

            let failed_path = failed_path.to_string_lossy();
            eprintln!("{failed_path}");
            eprintln!("\t{err}");
        }

        let failed_once = Once::new();
        while let Ok((failed_path, err)) = failed_paths.try_recv() {
            if failed_path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_none_or(|ext| !lofty::file::EXTENSIONS.contains(&ext))
            {
                continue;
            }

            failed_once.call_once(|| eprintln!("\nFailures:"));

            let failed_path = failed_path.to_string_lossy();
            eprintln!("{failed_path}");
            eprintln!("\t{err}");
        }
    } else {
        let progress = ProgressBar::no_length()
            .with_style(progress_style.clone())
            .with_finish(ProgressFinish::AndLeave);
        converter.convert_one(&args.input, &args.output, &progress, None)?;
        progress.finish();
    }

    Ok(())
}
