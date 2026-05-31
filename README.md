# Pioneer-compatible wav file conversion

Convert one or more files to 24-bit wav, keeping metadata and audio compatibility with Pioneer CDJs/XDJs.

![Example image](./example.svg)

### Installation

```sh
env RUSTFLAGS='-Ctarget-cpu=native' cargo install --git https://github.com/eira-fransham/pioneer-wav.git
```

### Usage

```
Usage: wav-convert [OPTIONS] <INPUT> <OUTPUT>

Arguments:
  <INPUT>
          Input file or folder

  <OUTPUT>
          Output file or folder

Options:
      --deduplicate
          (Requires `--recursive`) Use AcoustID audio fingerprinting to deduplicate files

          Short files (< 8 seconds) cannot be reliably fingerprinted, and so are ignored

  -i, --ignore-duplicates <IGNORE_DUPLICATES>
          (Requires `--deduplicate`) Ignore some files for the purposes of audio fingerprinting

  -r, --recursive
          Descend into the input folder, and write the results to the output folder (keeping directory structure)

  -h, --help
          Print help (see a summary with '-h')
```

### Why does this exist?

Default conversion to wav with almost all software will use the `WAVE_FORMAT_EXTENSIBLE` tag for 24-bit
.wav, which CDJs refuse to load. This program will use `WAVE_FORMAT_PCM` instead, which supports 24-bit
but is missing out on some other features. In particular, CDJs will ignore ID3v2 tags for .wav files,
even though they can read them on other formats. This program will duplicate the ID3v2 tags to the RIFF
section, allowing the files to contain both. Applications that can read ID3v2 will show the full metadata,
including things like album art, but CDJs will still have enough information to read the track, album and
artist.

Since RIFF metadata doesn't support album art, this will have the unfortunate side-effect of meaning that
CDJs will be unable to display album art for files generated with this program.

### Why don't other tools do this?

Long story short, using `WAVE_FORMAT_EXTENSIBLE` is actually correct, it's Pioneer who's doing things wrong.
`WAVE_FORMAT_PCM` is really just for the truly bare-minimum wav file featureset, which means 16-bit only,
and even then `WAVE_FORMAT_EXTENSIBLE` is supported by 99% of software that can read wav files.

Some applications _do_ produce CDJ-compatible 24-bit wav files, but good luck figuring out which ones 
outside of pure trial and error. I only know that it happens because I have some 24-bit wav files that load 
just fine on CDJs, I don't actually know what software produced them.

### Why wav?

There are a few formats supported by CDJs. Most CDJs support flac, and if you only use flac-compatible
CDJs then this is probably your best option and this tool isn't for you. The other options supported on
every CDJ/XDJ are aiff (which is basically identical to wav), as well as the two lossy codecs: aac and mp3.

The issue with using aac/mp3 as a "lowest common denominator" format is that while CDJs will support 
CD-quality files without issue, they are extremely inconsistent about supporting files with higher quality.
While they will load and the audio will play, it's very common for beat jump to not work, hot cues to 
display incorrectly, and more. I've even seen the beat grid/bpm load incorrectly. In short, it's a lot
harder to ensure that generated files will actually work on CDJs, as even after testing some files, it's
possible that other models or even other files may break without warning. As wav has no variables to tweak,
it is far more reliable.

Additionally, converting between any combination of flac and 16-/24-bit wav will keep hot cues intact (so
long as you update the paths). With lossy codecs, Rekordbox and CDJs will offset hot cues etc incorrectly. 
Some tools (e.g. Lexicon) can fix this in theory, but in practice I have found it to be extremely 
inconsistent.
