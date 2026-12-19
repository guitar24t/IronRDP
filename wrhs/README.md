# WRHS branch

This branch of IronRDP is upstream `master` plus what WRHS (a remote desktop that runs IronRDP's web
client inside an end-to-end encrypted tunnel) needs and upstream does not have yet. Upstream's web
client already brings the graphics pipeline, H.264 decoded with WebCodecs (`gfxH264`), audio
playback through a callback, and the device-less RDPDR channel Windows needs before it sends sound.
On top of that, this branch adds:

- **Compressed sound** (`crates/ironrdp-web/src/audio.rs`): only the best kind of format the server
  offers is advertised. AAC when the page lists it with `audioCodecs(['aac'])`, handed over as
  `encoded` messages for the page to decode (about 100 kbit/s from Windows, where PCM is 1.4 Mbit/s);
  otherwise stereo MS or IMA ADPCM, decoded here into `wave` messages; PCM when the server offers
  neither. The callback may return the milliseconds of audio it has queued, which the Wave Confirm
  PDUs report so the server keeps sound in step with the picture, and the server's volume is asked
  for. See `web-client/iron-remote-desktop-rdp/README.md`, Audio playback.
- **YUV 4:2:0 to RGBA with WebAssembly SIMD** (`crates/ironrdp-egfx/src/decode.rs`): 16 pixels at a
  time, bit-exact with the per-pixel transform. Converting each H.264 picture took about 40 % of a
  browser client's time at 3840x2160.
- **Software H.264 decoding where the browser offers it** (`crates/ironrdp-web/src/h264/mod.rs`):
  each picture is copied out of WebCodecs into memory, and reading it back from a hardware decoder
  costs more (in Edge on Windows, 17 instead of 12 pictures per second at 3840x2160).
- `wrhs/build-web-package.sh`: builds `@devolutions/iron-remote-desktop-rdp` (one ES module with the
  WebAssembly inlined, and its type declarations) into `wrhs/dist`, with the release flags of
  `cargo xtask web build` and source paths remapped so the build is reproducible.
  `WASM_PACK_PROFILE=--profiling` keeps function names, for profiling only.
- `wrhs/test-server`: an RDP test server that streams an H.264 test pattern (colors converted with
  the MS-RDPEGFX transform) and a 440 Hz tone, in the format the client picks among what Windows
  offers (AAC as raw frames or, with `--aac-adts`, ADTS; MS ADPCM; PCM), for end-to-end tests of web
  clients.

Built with a stable Rust toolchain, wasm-pack 0.15.0 and Node.js 22 or later.

The branch before upstream had these (graphics pipeline with a page-supplied H.264 decoder, PCM
audio) is tagged `wrhs-2026-11`.
