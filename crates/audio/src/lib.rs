//! Audio: decoding (AAC/M4A, MP3, FLAC, Opus/WebM, Ogg/Vorbis; HLS with AES-128 later), output, queue,
//! crossfade and gapless, loudness normalisation, equaliser, spectrum. Behaviour from Android: docs/specs/audio.md.

pub mod cable;
pub mod decode;
pub mod dsp;
pub mod fmp4;
pub mod hls;
pub mod mixer;
pub mod oggopus;
pub mod output;
pub mod player;
pub mod priority;
pub mod resample;
pub mod source;
