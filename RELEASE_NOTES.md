# r-dlp 0.2.5 - Surround streams

- `Resolver::resolve_surround` finds the video's real 5.1 / 7.1 AAC-LC stream for Glyph's spatial audio, and `Audio` now reports the stream's `channels`.
- Normal resolution still returns only mono / stereo, so a 5.1 stream never replaces the ordinary audio.

