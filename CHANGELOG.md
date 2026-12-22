# Changelog

## 0.3.4 - 2026-12-22

- CLI JSON output includes the User-Agent needed to consume a resolved stream URL from an external r-dlp process.

## 0.3.3 - 2026-12-14

- Update Serde to 1.0.230 and refresh the Windows dependency lock.

## 0.3.2 - 2026-12-14

- Release builds reuse the same build steps as cache warming and run Rust code generation in parallel. Resolver behavior is unchanged.

## 0.3.1 - 2026-12-10

### Changed

- **Async resolver**: `Resolver` methods (`resolve`, `resolve_surround`, `surround_channels`, `resolve_video`, `warmup`, `verify`) are now async on tokio, and the blocking reqwest client is gone. `r-dlp serve` handles several requests at once, tagged by `req_id`, and a `cancel` request aborts one that is still running.
- `serve` announces itself with a ready line (version and capabilities) when it starts.
- Errors now carry a stable `GX-RDLP-NNN` code (`Error::code`), also returned in serve error replies.
- Release builds abort on panic and the Docker image no longer installs python3.
## 0.3.0 - 2026-12-09

### Added

- **Surround check (`Resolver::surround_channels`, `r-dlp serve` kind `surround`)**: answers how many channels the video's best 5.1 / 7.1 AAC-LC stream has (2 = stereo only) with one player call, no stream URL needed. `serve` now advertises `"capabilities":["audio","video","surround"]`. Glyph's spatial check uses it instead of a full yt-dlp dump, which took seconds per video.

### Fixed

- `resolve_surround` never found a 5.1 stream: the player client used for normal audio does not list multichannel streams. Surround lookups now ask as the Android VR client, which does.

## 0.2.5 - 2026-12-09

### Added

- **Surround streams (`Resolver::resolve_surround`, `resolve_surround_with_timeout`)**: resolves the video's multichannel AAC-LC stream (5.1 / 7.1) for spatial audio, and `Audio` now carries the stream's `channels` count. Ordinary resolution keeps picking mono / stereo formats, so a higher-bitrate 5.1 stream is never used for normal playback.

## 0.2.4 - 2026-12-02

### Added

- **Glyph error codes**: every error answer in `r-dlp serve` now carries a stable `code` field (`GX-RDLP-NNN`), and the CLI prints the code next to the message. The new `error_code()` helper maps resolver, network, JSON and argument failures to one of them, so the app and the companion can show the same short code the docs explain.

## 0.2.3 - 2026-11-22

### Added

- **H.264 MP4 video stream resolution**: added `Resolver::resolve_video`, the `--video [--max-height N] [--get-url]` CLI mode, and `{"kind":"video","max_height":...}` support in `r-dlp serve` (advertised via `"capabilities":["audio","video"]`), returning playable H.264 MP4 video streams and matching AAC audio in a single player call.

## 0.2.2 - 2026-11-14

### Fixed

- Videos behind YouTube's bot check play again. Since 0.1.1 the anonymous visitor bootstrap failed over HTTP/2 because the watch page sends more headers than the default limit allows.

### Changed

- The visitor bootstrap reads a 3 KB file instead of the 1.5 MB watch page first: the first bot-checked song resolves in about 0.2 s.

## 0.2.0 - 2026-10-23

### Security

- Release files are verified and signed together before publication. Concurrent builds cannot overwrite archives or checksums of a published release.

### Changed

- Releases are signed: `SHA256SUMS.txt` comes with `SHA256SUMS.txt.minisig`, a signature by the Glyph release key for this exact version. The Glyph companion installs r-dlp updates only with it.

## 0.1.1 - 2026-10-19

### Changed

- Faster connections to YouTube with HTTP/2 (HTTP/1.1 still works as a fallback).
- `serve --warmup` gets connections ready before the first request.
- A single eight-second time limit per song, so a stuck request never hangs.

## 0.1.0 - 2026-10-19

### Added

- The first release: a small, fast tool that finds the direct audio stream of a YouTube video, built to run inside the Glyph companion.
