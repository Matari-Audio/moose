# moose-audio-io

Opt-in audio file decoder for [moose](https://github.com/Matari-Audio/moose).

Decodes common audio containers (WAV, FLAC, MP3, OGG Vorbis, AIFF) into planar `f32` channel buffers, with optional frame/channel limits and mono/interleaving helpers. Designed for off-audio-thread asset loading (never call on an audio render thread).

## Features

All format features are additive and enabled by default; disable defaults to pull only the containers you need:

| Feature | Container / Codec |
|---|---|
| `wav` (default) | RIFF WAVE (PCM 8/16/24/32-bit, IEEE float) |
| `flac` (default) | FLAC |
| `mp3` (default) | MPEG Layer 3 |
| `ogg` (default) | Ogg Vorbis |
| `aiff` (default) | AIFF / AIFC PCM |

## Usage

```rust,no_run
use moose_audio_io::{decode_bytes, decode_file};

let audio = decode_file("sample.wav")?;
let mono = audio.to_mono();
println!("{} Hz, {} ch, {} frames", audio.sample_rate, audio.num_channels(), mono.len());
# Ok::<(), moose_audio_io::AudioIoError>(())
```

Part of [moose](https://github.com/Matari-Audio/moose).
