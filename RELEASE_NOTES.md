# r-dlp 0.3.0 - Fast surround check

- New `surround` request in `r-dlp serve` (and `Resolver::surround_channels`): tells in one quick player call whether a video has a real 5.1 / 7.1 stream. Glyph's spatial audio check uses it instead of yt-dlp, so it is many times faster.
- Fixed: `resolve_surround` now really finds 5.1 streams (they are only listed for the Android VR client).
